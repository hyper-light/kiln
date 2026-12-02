//! Kiln-native segmented rotating write-ahead log (WAL) for per-session conversation Raft groups.
//!
//! Replaces the fixed 2 GiB single-file `hyper-log` cap with an unbounded, crash-safe,
//! append-only segmented log (`<wal_dir>/segments/wal-{id:020}.seg`) implementing
//! [`hyper_durable::LogStore`]:
//! - Single dedicated writer thread coalescing queued submissions across all shards into one
//!   framed `KWF1` write + one `sync_data()`.
//! - Atomic segment rotation on **size (`rotate_max_bytes`, default 2 GiB) OR age
//!   (`rotate_max_age`, default 24h), whichever comes first**, with `created_at_unix_ms`
//!   persisted in the 64-byte `KILNWAL1` segment header so age rotation survives restarts.
//! - Strictly immutable sealed segments with Raft suffix truncation decrementing superseded
//!   segment live counters so old segments reclaim naturally.
//! - O(live groups in segment) sparse-tail copy-forward GC emitting idempotent `RELOCATE_BATCH`
//!   frames (`RelocateGroupState`), advancing the durable `min_live_segment` watermark, and
//!   unlinking dead segments to return real disk space to the OS.
//! - Dynamically shared in-memory LRU read cache (`read_cache_bytes`, default 64 MiB) across all
//!   active groups plus per-handle `keep_after` retention.
//! - Strict cross-OS file handle discipline across Linux, macOS ARM64, and Windows: zero `mmap`,
//!   positioned `read_at`/`seek_read` on a bounded `SealedReaderCache` LRU (default 16 handles)
//!   strictly separated from the active writer handle, handle eviction before unlink, Windows
//!   `pending_unlinks` retry queue, and deterministic `shutdown()` dropping every handle before
//!   `.wal-owner.lock` is released.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::Waker;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hyper_durable::{EntryRef, Fault, Health, LogStore, Point, StoreView, Write};
use hyper_raft::StorageError;
use hyper_raft::proto::{Entry, EntryType, HardState};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

/// Process-wide monotonic count of durable conversation WAL flushes across all open WAL instances
/// (lock-free, zero-alloc progress witness for SWIM late-homework extensions).
static GLOBAL_WAL_FLUSHES: AtomicU64 = AtomicU64::new(0);

/// Monotonic count of durable conversation WAL flushes across the process (lock-free, zero-alloc).
#[allow(dead_code)] // Wired by K1 SWIM late-homework witness.
pub(crate) fn global_flushes() -> u64 {
    GLOBAL_WAL_FLUSHES.load(Ordering::Relaxed)
}

/// Segment file header magic (`KILNWAL1`, 8 bytes).
pub const SEGMENT_MAGIC: [u8; 8] = *b"KILNWAL1";
/// Current on-disk segment format version.
pub const SEGMENT_VERSION: u16 = 1;
/// Fixed size in bytes of the `KILNWAL1` segment header.
pub const SEGMENT_HEADER_LEN: u64 = 64;
/// Frame header magic (`KWF1`, 4 bytes).
pub const FRAME_MAGIC: [u8; 4] = *b"KWF1";
/// Fixed size in bytes of the `KWF1` frame header (28 bytes fields + 4 bytes `header_crc32`).
pub const FRAME_HEADER_LEN: u64 = 32;
/// Fixed size in bytes of the trailing `payload_crc32`.
pub const FRAME_TRAILER_LEN: u64 = 4;

/// Default maximum segment size before rotation (2 GiB).
pub const DEFAULT_ROTATE_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Minimum allowed segment rotation byte threshold (4 KiB).
pub const MIN_ROTATE_MAX_BYTES: u64 = 4096;
/// Default maximum active segment age before rotation (24 hours).
pub const DEFAULT_ROTATE_MAX_AGE: Duration = Duration::from_secs(86_400);
/// Default sparse segment live-percentage GC trigger (15%).
pub const DEFAULT_COMPACT_SPARSE_PERCENT: u8 = 15;
/// Default bounded LRU capacity of open read-only sealed segment handles.
pub const DEFAULT_MAX_OPEN_SEALED_READERS: usize = 16;
/// Default soft disk target in bytes (`0` = disabled, never stalls writes).
pub const DEFAULT_SOFT_DISK_TARGET_BYTES: u64 = 0;
/// Default dynamically shared in-memory LRU read cache budget (64 MiB).
pub const DEFAULT_READ_CACHE_BYTES: u64 = 64 * 1024 * 1024;

/// Number of pipelined `Ready` writes advertised via [`LogStore::depth`].
const PIPELINE_DEPTH: usize = 3;
/// Maximum in-flight writes admitted per group handle before [`LogStore::room`] returns false.
const MAX_GROUP_INFLIGHT: usize = 8;
/// Soft per-frame payload target for copy-forward GC relocation batches (2 MiB).
const RELOCATE_BATCH_TARGET_BYTES: usize = 2 * 1024 * 1024;
/// Maximum serialized payload size allowed for a single group write or coalesced frame (64 MiB).
const MAX_FRAME_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;
/// Bounded sliding-window chunk size for streaming mid-segment corruption scans during recovery.
const RECOVERY_SCAN_CHUNK_BYTES: usize = 64 * 1024;
/// Maximum retries when a concurrent reader races a sealed segment GC unlink.
const MAX_READ_RETRIES: usize = 8;

/// Normal write batch frame flag.
pub const FLAG_NORMAL: u32 = 0;
/// Sparse-tail copy-forward GC relocation batch flag.
pub const FLAG_RELOCATE_BATCH: u32 = 1 << 0;
/// Legacy `hyper-log` migration batch flag.
pub const FLAG_MIGRATION_BATCH: u32 = 1 << 1;
/// Clean segment seal frame flag.
pub const FLAG_SEAL_SEGMENT: u32 = 1 << 2;

/// Wall clock returning Unix epoch milliseconds (injectable for deterministic tests).
pub type WallClock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// Production wall clock backed by [`SystemTime::now`].
pub fn system_clock() -> WallClock {
    Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
    })
}

/// Programmatic configuration for [`ConvoWal`].
#[derive(Clone)]
pub struct WalConfig {
    /// Rotate active segment once adding the next frame exceeds this size (min 4096, default 2 GiB).
    pub rotate_max_bytes: u64,
    /// Rotate active segment once its age reaches this duration (min 1ms, default 24h).
    pub rotate_max_age: Duration,
    /// Copy-forward compact oldest sealed segment when live bytes <= this % of segment size (`1..=95`).
    pub compact_sparse_percent: u8,
    /// Maximum open sealed segment read handles cached simultaneously (`>= 1`, default 16).
    pub max_open_sealed_readers: usize,
    /// Optional soft disk target across all segments (`0` = disabled). Triggers aggressive sparse GC;
    /// NEVER stalls or refuses writes.
    pub soft_disk_target_bytes: u64,
    /// Dynamically shared in-memory LRU read cache across active groups (default 64 MiB).
    pub read_cache_bytes: u64,
    /// Clock returning Unix epoch milliseconds for segment age tracking.
    pub clock: WallClock,
}

impl std::fmt::Debug for WalConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WalConfig")
            .field("rotate_max_bytes", &self.rotate_max_bytes)
            .field("rotate_max_age", &self.rotate_max_age)
            .field("compact_sparse_percent", &self.compact_sparse_percent)
            .field("max_open_sealed_readers", &self.max_open_sealed_readers)
            .field("soft_disk_target_bytes", &self.soft_disk_target_bytes)
            .field("read_cache_bytes", &self.read_cache_bytes)
            .finish_non_exhaustive()
    }
}

impl Default for WalConfig {
    fn default() -> Self {
        Self {
            rotate_max_bytes: DEFAULT_ROTATE_MAX_BYTES,
            rotate_max_age: DEFAULT_ROTATE_MAX_AGE,
            compact_sparse_percent: DEFAULT_COMPACT_SPARSE_PERCENT,
            max_open_sealed_readers: DEFAULT_MAX_OPEN_SEALED_READERS,
            soft_disk_target_bytes: DEFAULT_SOFT_DISK_TARGET_BYTES,
            read_cache_bytes: DEFAULT_READ_CACHE_BYTES,
            clock: system_clock(),
        }
    }
}

impl WalConfig {
    /// Validate configuration bounds loudly.
    pub fn validate(&self) -> Result<(), WalError> {
        if self.rotate_max_bytes < MIN_ROTATE_MAX_BYTES {
            return Err(WalError::Config(format!(
                "rotate_max_bytes ({}) must be at least {MIN_ROTATE_MAX_BYTES}",
                self.rotate_max_bytes
            )));
        }
        if self.rotate_max_age < Duration::from_millis(1) {
            return Err(WalError::Config(format!(
                "rotate_max_age ({:?}) must be at least 1ms",
                self.rotate_max_age
            )));
        }
        if !(1..=95).contains(&self.compact_sparse_percent) {
            return Err(WalError::Config(format!(
                "compact_sparse_percent ({}) must be in 1..=95",
                self.compact_sparse_percent
            )));
        }
        if self.max_open_sealed_readers < 1 {
            return Err(WalError::Config("max_open_sealed_readers must be at least 1".to_owned()));
        }
        Ok(())
    }
}

/// Errors returned by [`ConvoWal`] operations and recovery.
#[derive(Debug, thiserror::Error)]
pub enum WalError {
    #[error("invalid conversation WAL configuration: {0}")]
    Config(String),
    #[error("conversation WAL is damaged: {0}")]
    Damaged(String),
    #[error("conversation WAL I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("conversation WAL group {0:032x} is already claimed")]
    Claimed(u128),
    #[error("conversation WAL group {0:032x} is damaged")]
    GroupDamaged(u128),
    #[error("conversation WAL is closed")]
    Closed,
    #[error("conversation WAL is fenced: {0}")]
    Fenced(String),
    #[error("conversation WAL codec error: {0}")]
    Codec(String),
}

/// Observable runtime statistics snapshot for a [`ConvoWal`] instance.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WalStats {
    pub segments: usize,
    pub active_segment_id: u64,
    pub min_live_segment_id: u64,
    pub total_bytes: u64,
    pub live_bytes: u64,
    pub groups: usize,
    pub open_sealed_readers: usize,
    pub read_cache_bytes: u64,
    pub read_cache_hits: u64,
    pub read_cache_misses: u64,
    pub rotations_size: u64,
    pub rotations_age: u64,
    pub flushes: u64,
    pub frames_written: u64,
    pub bytes_written: u64,
    pub gc_relocations: u64,
    pub gc_segments_deleted: u64,
    pub gc_bytes_reclaimed: u64,
    pub pending_unlinks: usize,
}

// ---------------------------------------------------------------------------
// On-disk wire structures (append-only postcard enum + fixed headers)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WirePoint {
    pub index: u64,
    pub term: u64,
}

impl From<Point> for WirePoint {
    fn from(p: Point) -> Self {
        Self { index: p.index, term: p.term }
    }
}

impl From<WirePoint> for Point {
    fn from(p: WirePoint) -> Self {
        Self { index: p.index, term: p.term }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WireHardState {
    pub term: u64,
    pub vote: u64,
    pub commit: u64,
    pub held_index: u64,
    pub held_term: u64,
}

impl From<HardState> for WireHardState {
    fn from(h: HardState) -> Self {
        Self { term: h.term, vote: h.vote, commit: h.commit, held_index: h.held_index, held_term: h.held_term }
    }
}

impl From<WireHardState> for HardState {
    fn from(h: WireHardState) -> Self {
        Self { term: h.term, vote: h.vote, commit: h.commit, held_index: h.held_index, held_term: h.held_term }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WireEntry {
    pub index: u64,
    pub term: u64,
    pub kind: u8,
    pub context: Vec<u8>,
    pub data: Vec<u8>,
}

impl WireEntry {
    pub(crate) fn from_raft(e: &Entry) -> Self {
        Self {
            index: e.index,
            term: e.term,
            kind: e.entry_type.byte(),
            context: e.context.clone(),
            data: e.data.clone(),
        }
    }

    pub(crate) fn to_raft(&self) -> Result<Entry, WalError> {
        let entry_type = EntryType::from_byte(self.kind)
            .ok_or_else(|| WalError::Codec(format!("invalid Raft entry_type byte {}", self.kind)))?;
        Ok(Entry {
            entry_type,
            term: self.term,
            index: self.index,
            data: self.data.clone(),
            context: self.context.clone(),
        })
    }

    fn approx_bytes(&self) -> u64 {
        let n = 16usize.saturating_add(self.context.len()).saturating_add(self.data.len());
        u64::try_from(n).unwrap_or(u64::MAX)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum WireHealth {
    #[default]
    Whole,
    Marked(WirePoint),
}

impl From<Health> for WireHealth {
    fn from(h: Health) -> Self {
        match h {
            Health::Whole => Self::Whole,
            Health::Marked(p) => Self::Marked(p.into()),
        }
    }
}

impl From<WireHealth> for Health {
    fn from(h: WireHealth) -> Self {
        match h {
            WireHealth::Whole => Self::Whole,
            WireHealth::Marked(p) => Self::Marked(p.into()),
        }
    }
}

/// Append-only WAL operation enum (postcard encodes by variant index: new variants MUST only be
/// added at the end).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum WalOp {
    SetStart {
        gid: u128,
        start: WirePoint,
    },
    AppendEntries {
        gid: u128,
        first: u64,
        entries: Vec<WireEntry>,
    },
    SetHardState {
        gid: u128,
        hard_state: WireHardState,
    },
    PutProposals {
        gid: u128,
        proposals: Vec<WireEntry>,
    },
    SetReleased {
        gid: u128,
        through: u64,
    },
    RemoveGroup {
        gid: u128,
    },
    RelocateGroupState {
        gid: u128,
        start: WirePoint,
        hard_state: Option<WireHardState>,
        proposals: Vec<WireEntry>,
        released: u64,
        health: WireHealth,
        relocate_state: bool,
        entries: Vec<WireEntry>,
    },
    SealSegment {
        segment_id: u64,
        next_segment_id: u64,
    },
    MarkDamaged {
        gid: u128,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SegmentHeader {
    version: u16,
    flags: u16,
    wal_id: u128,
    segment_id: u64,
    prev_segment_id: u64,
    created_at_unix_ms: i64,
    created_seq: u64,
}

impl SegmentHeader {
    fn encode(&self) -> [u8; 64] {
        let mut buf = [0u8; 64];
        if let Some(s) = buf.get_mut(0..8) { s.copy_from_slice(&SEGMENT_MAGIC); }
        if let Some(s) = buf.get_mut(8..10) { s.copy_from_slice(&self.version.to_le_bytes()); }
        if let Some(s) = buf.get_mut(10..12) { s.copy_from_slice(&self.flags.to_le_bytes()); }
        if let Some(s) = buf.get_mut(12..28) { s.copy_from_slice(&self.wal_id.to_le_bytes()); }
        if let Some(s) = buf.get_mut(28..36) { s.copy_from_slice(&self.segment_id.to_le_bytes()); }
        if let Some(s) = buf.get_mut(36..44) { s.copy_from_slice(&self.prev_segment_id.to_le_bytes()); }
        if let Some(s) = buf.get_mut(44..52) { s.copy_from_slice(&self.created_at_unix_ms.to_le_bytes()); }
        if let Some(s) = buf.get_mut(52..60) { s.copy_from_slice(&self.created_seq.to_le_bytes()); }
        let crc = buf.get(0..60).map_or(0, crc32fast::hash);
        if let Some(s) = buf.get_mut(60..64) { s.copy_from_slice(&crc.to_le_bytes()); }
        buf
    }

    fn decode(buf: &[u8]) -> Result<Self, WalError> {
        let raw = buf.get(0..64).ok_or_else(|| WalError::Damaged("truncated KILNWAL1 header".to_owned()))?;
        let magic = raw.get(0..8).ok_or_else(|| WalError::Damaged("missing header magic".to_owned()))?;
        if magic != SEGMENT_MAGIC {
            return Err(WalError::Damaged("invalid KILNWAL1 segment magic".to_owned()));
        }
        let body = raw.get(0..60).ok_or_else(|| WalError::Damaged("missing header body".to_owned()))?;
        let expected_crc = read_u32_le(raw, 60)?;
        let actual_crc = crc32fast::hash(body);
        if actual_crc != expected_crc {
            return Err(WalError::Damaged(format!(
                "KILNWAL1 header CRC mismatch (expected {expected_crc:#010x}, got {actual_crc:#010x})"
            )));
        }
        let version = read_u16_le(raw, 8)?;
        if version != SEGMENT_VERSION {
            return Err(WalError::Damaged(format!("unsupported KILNWAL1 segment version {version}")));
        }
        Ok(Self {
            version,
            flags: read_u16_le(raw, 10)?,
            wal_id: read_u128_le(raw, 12)?,
            segment_id: read_u64_le(raw, 28)?,
            prev_segment_id: read_u64_le(raw, 36)?,
            created_at_unix_ms: read_i64_le(raw, 44)?,
            created_seq: read_u64_le(raw, 52)?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FrameHeader {
    frame_len: u32,
    frame_seq: u64,
    min_live_segment: u64,
    flags: u32,
}

impl FrameHeader {
    fn encode(&self) -> [u8; 32] {
        let mut buf = [0u8; 32];
        if let Some(s) = buf.get_mut(0..4) { s.copy_from_slice(&FRAME_MAGIC); }
        if let Some(s) = buf.get_mut(4..8) { s.copy_from_slice(&self.frame_len.to_le_bytes()); }
        if let Some(s) = buf.get_mut(8..16) { s.copy_from_slice(&self.frame_seq.to_le_bytes()); }
        if let Some(s) = buf.get_mut(16..24) { s.copy_from_slice(&self.min_live_segment.to_le_bytes()); }
        if let Some(s) = buf.get_mut(24..28) { s.copy_from_slice(&self.flags.to_le_bytes()); }
        let crc = buf.get(0..28).map_or(0, crc32fast::hash);
        if let Some(s) = buf.get_mut(28..32) { s.copy_from_slice(&crc.to_le_bytes()); }
        buf
    }

    fn decode(buf: &[u8]) -> Result<Self, WalError> {
        let raw = buf.get(0..32).ok_or_else(|| WalError::Damaged("truncated KWF1 frame header".to_owned()))?;
        if raw.get(0..4) != Some(FRAME_MAGIC.as_slice()) {
            return Err(WalError::Damaged("invalid KWF1 frame magic".to_owned()));
        }
        let body = raw.get(0..28).ok_or_else(|| WalError::Damaged("missing KWF1 header body".to_owned()))?;
        let expected_crc = read_u32_le(raw, 28)?;
        let actual_crc = crc32fast::hash(body);
        if actual_crc != expected_crc {
            return Err(WalError::Damaged(format!(
                "KWF1 frame header CRC mismatch (expected {expected_crc:#010x}, got {actual_crc:#010x})"
            )));
        }
        Ok(Self {
            frame_len: read_u32_le(raw, 4)?,
            frame_seq: read_u64_le(raw, 8)?,
            min_live_segment: read_u64_le(raw, 16)?,
            flags: read_u32_le(raw, 24)?,
        })
    }

    fn total_len(&self) -> u64 {
        FRAME_HEADER_LEN
            .saturating_add(u64::from(self.frame_len))
            .saturating_add(FRAME_TRAILER_LEN)
    }
}

fn read_u16_le(buf: &[u8], at: usize) -> Result<u16, WalError> {
    let slice = buf.get(at..at.saturating_add(2)).ok_or_else(|| WalError::Damaged("short u16".to_owned()))?;
    let arr: [u8; 2] = slice.try_into().map_err(|_| WalError::Damaged("bad u16".to_owned()))?;
    Ok(u16::from_le_bytes(arr))
}

fn read_u32_le(buf: &[u8], at: usize) -> Result<u32, WalError> {
    let slice = buf.get(at..at.saturating_add(4)).ok_or_else(|| WalError::Damaged("short u32".to_owned()))?;
    let arr: [u8; 4] = slice.try_into().map_err(|_| WalError::Damaged("bad u32".to_owned()))?;
    Ok(u32::from_le_bytes(arr))
}

fn read_u64_le(buf: &[u8], at: usize) -> Result<u64, WalError> {
    let slice = buf.get(at..at.saturating_add(8)).ok_or_else(|| WalError::Damaged("short u64".to_owned()))?;
    let arr: [u8; 8] = slice.try_into().map_err(|_| WalError::Damaged("bad u64".to_owned()))?;
    Ok(u64::from_le_bytes(arr))
}

fn read_i64_le(buf: &[u8], at: usize) -> Result<i64, WalError> {
    let slice = buf.get(at..at.saturating_add(8)).ok_or_else(|| WalError::Damaged("short i64".to_owned()))?;
    let arr: [u8; 8] = slice.try_into().map_err(|_| WalError::Damaged("bad i64".to_owned()))?;
    Ok(i64::from_le_bytes(arr))
}

fn read_u128_le(buf: &[u8], at: usize) -> Result<u128, WalError> {
    let slice = buf.get(at..at.saturating_add(16)).ok_or_else(|| WalError::Damaged("short u128".to_owned()))?;
    let arr: [u8; 16] = slice.try_into().map_err(|_| WalError::Damaged("bad u128".to_owned()))?;
    Ok(u128::from_le_bytes(arr))
}

fn encode_frame(frame_seq: u64, min_live_segment: u64, flags: u32, ops: &[WalOp]) -> Result<(Vec<u8>, u32), WalError> {
    let payload = postcard::to_allocvec(ops).map_err(|e| WalError::Codec(format!("encoding WAL frame: {e}")))?;
    let frame_len = u32::try_from(payload.len())
        .map_err(|_| WalError::Codec("WAL frame payload exceeds u32::MAX".to_owned()))?;
    let hdr = FrameHeader { frame_len, frame_seq, min_live_segment, flags };
    let payload_crc = crc32fast::hash(&payload);
    let total = usize::try_from(hdr.total_len())
        .map_err(|_| WalError::Codec("WAL frame exceeds addressable memory".to_owned()))?;
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&hdr.encode());
    out.extend_from_slice(&payload);
    out.extend_from_slice(&payload_crc.to_le_bytes());
    Ok((out, frame_len))
}

fn serialized_ops_len(ops: &[WalOp]) -> Result<usize, WalError> {
    postcard::serialize_with_flavor(ops, postcard::ser_flavors::Size::default())
        .map_err(|e| WalError::Codec(format!("sizing WAL ops: {e}")))
}

fn decode_frame_from_parts(hdr: FrameHeader, payload_and_crc: &[u8]) -> Result<Vec<WalOp>, WalError> {
    let payload_len = usize::try_from(hdr.frame_len)
        .map_err(|_| WalError::Damaged("frame_len exceeds platform usize".to_owned()))?;
    let expected_len = payload_len
        .checked_add(usize::try_from(FRAME_TRAILER_LEN).unwrap_or(4))
        .ok_or_else(|| WalError::Damaged("frame payload+crc length overflow".to_owned()))?;
    if payload_and_crc.len() < expected_len {
        return Err(WalError::Damaged("truncated KWF1 frame payload".to_owned()));
    }
    let payload = payload_and_crc
        .get(0..payload_len)
        .ok_or_else(|| WalError::Damaged("missing KWF1 frame payload".to_owned()))?;
    let expected_crc = read_u32_le(payload_and_crc, payload_len)?;
    let actual_crc = crc32fast::hash(payload);
    if actual_crc != expected_crc {
        return Err(WalError::Damaged(format!(
            "KWF1 payload CRC mismatch at frame_seq {} (expected {expected_crc:#010x}, got {actual_crc:#010x})",
            hdr.frame_seq
        )));
    }
    postcard::from_bytes(payload)
        .map_err(|e| WalError::Damaged(format!("decoding KWF1 postcard payload at frame_seq {}: {e}", hdr.frame_seq)))
}

fn decode_frame_bytes(raw: &[u8]) -> Result<(FrameHeader, Vec<WalOp>), WalError> {
    let hdr = FrameHeader::decode(raw)?;
    let total = usize::try_from(hdr.total_len())
        .map_err(|_| WalError::Damaged("frame length exceeds platform usize".to_owned()))?;
    if raw.len() < total {
        return Err(WalError::Damaged("truncated KWF1 frame payload".to_owned()));
    }
    let payload_start = usize::try_from(FRAME_HEADER_LEN).unwrap_or(32);
    let tail = raw
        .get(payload_start..total)
        .ok_or_else(|| WalError::Damaged("missing KWF1 frame payload".to_owned()))?;
    let ops = decode_frame_from_parts(hdr, tail)?;
    Ok((hdr, ops))
}

// ---------------------------------------------------------------------------
// Cross-OS positioned file reads & directory helpers (zero mmap)
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn read_at_once(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::os::unix::fs::FileExt as _;
    file.read_at(buf, offset)
}

#[cfg(windows)]
fn read_at_once(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::os::windows::fs::FileExt as _;
    file.seek_read(buf, offset)
}

fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        let n = match read_at_once(file, buf, offset) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "unexpected EOF reading WAL segment"));
        }
        let Some(rest) = buf.get_mut(n..) else {
            return Err(io::Error::other("positioned read exceeded buffer length"));
        };
        buf = rest;
        offset = offset
            .checked_add(u64::try_from(n).unwrap_or(u64::MAX))
            .ok_or_else(|| io::Error::other("WAL read offset overflow"))?;
    }
    Ok(())
}

fn is_transient_unlink_error(err: &io::Error) -> bool {
    #[cfg(windows)]
    {
        err.kind() == io::ErrorKind::PermissionDenied || matches!(err.raw_os_error(), Some(5 | 32 | 33))
    }
    #[cfg(not(windows))]
    {
        err.kind() == io::ErrorKind::PermissionDenied
    }
}

/// Segment filename for `segment_id` (`wal-00000000000000000001.seg`).
pub fn segment_filename(segment_id: u64) -> String {
    format!("wal-{segment_id:020}.seg")
}

/// Full path of segment `segment_id` under `<wal_dir>/segments/`.
pub fn segment_path(segments_dir: &Path, segment_id: u64) -> PathBuf {
    segments_dir.join(segment_filename(segment_id))
}

fn parse_segment_id(name: &str) -> Option<u64> {
    let rest = name.strip_prefix("wal-")?.strip_suffix(".seg")?;
    if rest.len() != 20 || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse::<u64>().ok().filter(|&id| id > 0)
}

fn sync_dir_checked(dir: &Path) -> Result<(), WalError> {
    crate::blobs::chunks::sync_dir(dir).map_err(WalError::Io)
}

fn create_segment_file(segments_dir: &Path, header: SegmentHeader) -> Result<File, WalError> {
    let final_path = segment_path(segments_dir, header.segment_id);
    let tmp_path = segments_dir.join(format!("{}.tmp", segment_filename(header.segment_id)));
    {
        let mut tmp = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&tmp_path)?;
        tmp.write_all(&header.encode())?;
        tmp.sync_all()?;
        // Explicitly drop `tmp` before rename so Windows never hits ERROR_SHARING_VIOLATION.
    }
    std::fs::rename(&tmp_path, &final_path)?;
    sync_dir_checked(segments_dir)?;
    let mut file = OpenOptions::new().read(true).write(true).open(&final_path)?;
    file.seek(SeekFrom::Start(SEGMENT_HEADER_LEN))?;
    Ok(file)
}

// ---------------------------------------------------------------------------
// Bounded LRU SealedReaderCache (strictly separate from writer File handle)
// ---------------------------------------------------------------------------

struct SealedReaderCacheInner {
    max_open: usize,
    min_live_segment: u64,
    active_segment_id: u64,
    active_reader: Option<(u64, Arc<File>)>,
    sealed: VecDeque<(u64, Arc<File>)>,
}

struct SealedReaderCache {
    segments_dir: PathBuf,
    inner: Mutex<SealedReaderCacheInner>,
}

impl SealedReaderCache {
    fn new(segments_dir: PathBuf, max_open: usize, min_live_segment: u64, active_segment_id: u64) -> Self {
        Self {
            segments_dir,
            inner: Mutex::new(SealedReaderCacheInner {
                max_open: max_open.max(1),
                min_live_segment,
                active_segment_id,
                active_reader: None,
                sealed: VecDeque::new(),
            }),
        }
    }

    fn get_or_open(&self, seg_id: u64) -> io::Result<Arc<File>> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if seg_id < g.min_live_segment {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("WAL segment {seg_id} is below min_live_segment {}", g.min_live_segment),
            ));
        }
        if seg_id == g.active_segment_id {
            if let Some((cur_id, file)) = &g.active_reader
                && *cur_id == seg_id
            {
                return Ok(Arc::clone(file));
            }
            g.active_reader = None;
            let file = Arc::new(File::open(segment_path(&self.segments_dir, seg_id))?);
            g.active_reader = Some((seg_id, Arc::clone(&file)));
            return Ok(file);
        }
        if let Some(pos) = g.sealed.iter().position(|(id, _)| *id == seg_id)
            && let Some((id, file)) = g.sealed.remove(pos)
        {
            let cloned = Arc::clone(&file);
            g.sealed.push_back((id, file));
            return Ok(cloned);
        }
        // Evict LRU handle(s) BEFORE opening a new descriptor so open FDs never exceed `max_open`.
        while g.sealed.len() >= g.max_open {
            let _ = g.sealed.pop_front();
        }
        let file = Arc::new(File::open(segment_path(&self.segments_dir, seg_id))?);
        g.sealed.push_back((seg_id, Arc::clone(&file)));
        Ok(file)
    }

    fn on_rotate(&self, sealed_id: u64, next_active_id: u64) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if next_active_id > g.active_segment_id {
            g.active_segment_id = next_active_id;
        }
        if let Some((cur_id, _)) = &g.active_reader
            && (*cur_id == sealed_id || *cur_id != g.active_segment_id)
        {
            g.active_reader = None;
        }
    }

    fn advance_min_live(&self, min_live: u64) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if min_live > g.min_live_segment {
            g.min_live_segment = min_live;
        }
        let floor = g.min_live_segment;
        if let Some((cur_id, _)) = &g.active_reader
            && *cur_id < floor
        {
            g.active_reader = None;
        }
        g.sealed.retain(|(id, _)| *id >= floor);
    }

    fn evict(&self, seg_id: u64) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cur_id, _)) = &g.active_reader
            && *cur_id == seg_id
        {
            g.active_reader = None;
        }
        if let Some(pos) = g.sealed.iter().position(|(id, _)| *id == seg_id) {
            let _ = g.sealed.remove(pos);
        }
    }

    fn clear_all(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.active_reader = None;
        g.sealed.clear();
    }

    fn open_sealed_count(&self) -> usize {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.sealed.len()
    }

    #[cfg(test)]
    fn active_reader_id(&self) -> Option<u64> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.active_reader.as_ref().map(|(id, _)| *id)
    }
}

// ---------------------------------------------------------------------------
// O(1) Dynamically Shared LRU Read Cache (zero unsafe)
// ---------------------------------------------------------------------------

struct LruNode {
    key: (u128, u64),
    term: u64,
    entry: Arc<Entry>,
    byte_len: u64,
    prev: Option<usize>,
    next: Option<usize>,
}

struct SharedReadCache {
    capacity: u64,
    used: u64,
    hits: u64,
    misses: u64,
    map: HashMap<(u128, u64), usize>,
    nodes: Vec<Option<LruNode>>,
    free: Vec<usize>,
    head: Option<usize>, // MRU
    tail: Option<usize>, // LRU
}

impl SharedReadCache {
    fn new(capacity: u64) -> Self {
        Self {
            capacity,
            used: 0,
            hits: 0,
            misses: 0,
            map: HashMap::new(),
            nodes: Vec::new(),
            free: Vec::new(),
            head: None,
            tail: None,
        }
    }

    fn detach(&mut self, idx: usize) {
        let (prev, next) = match self.nodes.get(idx).and_then(Option::as_ref) {
            Some(node) => (node.prev, node.next),
            None => return,
        };
        match prev {
            Some(p) => {
                if let Some(Some(pn)) = self.nodes.get_mut(p) {
                    pn.next = next;
                }
            }
            None => self.head = next,
        }
        match next {
            Some(n) => {
                if let Some(Some(nn)) = self.nodes.get_mut(n) {
                    nn.prev = prev;
                }
            }
            None => self.tail = prev,
        }
        if let Some(Some(node)) = self.nodes.get_mut(idx) {
            node.prev = None;
            node.next = None;
        }
    }

    fn attach_front(&mut self, idx: usize) {
        let old_head = self.head;
        if let Some(Some(node)) = self.nodes.get_mut(idx) {
            node.prev = None;
            node.next = old_head;
        }
        if let Some(h) = old_head {
            if let Some(Some(hn)) = self.nodes.get_mut(h) {
                hn.prev = Some(idx);
            }
        } else {
            self.tail = Some(idx);
        }
        self.head = Some(idx);
    }

    fn remove_node(&mut self, idx: usize) {
        self.detach(idx);
        if let Some(slot) = self.nodes.get_mut(idx)
            && let Some(node) = slot.take()
        {
            self.used = self.used.saturating_sub(node.byte_len);
            self.map.remove(&node.key);
            self.free.push(idx);
        }
    }

    fn get(&mut self, gid: u128, index: u64, expected_term: u64) -> Option<Arc<Entry>> {
        let Some(&idx) = self.map.get(&(gid, index)) else {
            self.misses = self.misses.saturating_add(1);
            return None;
        };
        let matched = self
            .nodes
            .get(idx)
            .and_then(Option::as_ref)
            .filter(|n| n.term == expected_term)
            .map(|n| Arc::clone(&n.entry));
        match matched {
            Some(entry) => {
                self.detach(idx);
                self.attach_front(idx);
                self.hits = self.hits.saturating_add(1);
                Some(entry)
            }
            None => {
                self.remove_node(idx);
                self.misses = self.misses.saturating_add(1);
                None
            }
        }
    }

    fn put(&mut self, gid: u128, index: u64, entry: Arc<Entry>) {
        let byte_len = entry_memory_bytes(&entry);
        if self.capacity == 0 || byte_len > self.capacity {
            self.remove(gid, index);
            return;
        }
        let key = (gid, index);
        if let Some(&idx) = self.map.get(&key) {
            self.detach(idx);
            if let Some(Some(node)) = self.nodes.get_mut(idx) {
                self.used = self.used.saturating_sub(node.byte_len);
                node.term = entry.term;
                node.entry = entry;
                node.byte_len = byte_len;
                self.used = self.used.saturating_add(byte_len);
            }
            self.attach_front(idx);
        } else {
            let node = LruNode { key, term: entry.term, entry, byte_len, prev: None, next: None };
            let idx = if let Some(slot_idx) = self.free.pop() {
                if let Some(slot) = self.nodes.get_mut(slot_idx) {
                    *slot = Some(node);
                }
                slot_idx
            } else {
                let slot_idx = self.nodes.len();
                self.nodes.push(Some(node));
                slot_idx
            };
            self.map.insert(key, idx);
            self.used = self.used.saturating_add(byte_len);
            self.attach_front(idx);
        }
        while self.used > self.capacity {
            let Some(lru) = self.tail else { break };
            self.remove_node(lru);
        }
    }

    fn remove(&mut self, gid: u128, index: u64) {
        if let Some(&idx) = self.map.get(&(gid, index)) {
            self.remove_node(idx);
        }
    }
}

fn entry_memory_bytes(e: &Entry) -> u64 {
    let n = 64usize.saturating_add(e.data.len()).saturating_add(e.context.len());
    u64::try_from(n).unwrap_or(u64::MAX)
}

// ---------------------------------------------------------------------------
// Core Index State (groups, segments, locations)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EntryLoc {
    segment_id: u64,
    frame_offset: u64,
    frame_len: u32,
    op_index: u32,
    entry_index: u32,
    term: u64,
    disk_bytes: u64,
}

#[derive(Debug, Clone)]
struct SegmentMeta {
    segment_id: u64,
    size_bytes: u64,
    /// Monotonic on-disk byte count of superseded/compacted/truncated/removed records & state
    /// belonging to this segment (`<= size_bytes`).
    dead_bytes: u64,
    live_records: u64,
    live_state_groups: u64,
    /// Entries in this segment pinned by unpolled writes on a live [`WalGroupHandle`].
    pinned_records: u64,
    sealed: bool,
    touched_groups: BTreeSet<u128>,
}

impl SegmentMeta {
    fn new(segment_id: u64, size_bytes: u64, sealed: bool) -> Self {
        Self {
            segment_id,
            size_bytes,
            dead_bytes: 0,
            live_records: 0,
            live_state_groups: 0,
            pinned_records: 0,
            sealed,
            touched_groups: BTreeSet::new(),
        }
    }

    fn live_disk_bytes(&self) -> u64 {
        if self.live_records == 0 && self.live_state_groups == 0 && self.pinned_records == 0 {
            return 0;
        }
        self.size_bytes.saturating_sub(self.dead_bytes.min(self.size_bytes))
    }
}

fn apportion_weights(total: u64, weights: &[u64]) -> Vec<u64> {
    let mut out = vec![0u64; weights.len()];
    let sum: u128 = weights.iter().fold(0u128, |acc, &w| acc.saturating_add(u128::from(w)));
    if sum == 0 || total == 0 {
        return out;
    }
    let mut assigned: u64 = 0;
    let mut last_nonzero: Option<usize> = None;
    for (idx, &w) in weights.iter().enumerate() {
        if w == 0 {
            continue;
        }
        let share = u64::try_from(u128::from(total).saturating_mul(u128::from(w)) / sum).unwrap_or(0);
        if let Some(slot) = out.get_mut(idx) {
            *slot = share;
        }
        assigned = assigned.saturating_add(share);
        last_nonzero = Some(idx);
    }
    if let Some(idx) = last_nonzero
        && let Some(slot) = out.get_mut(idx)
    {
        *slot = slot.saturating_add(total.saturating_sub(assigned));
    }
    out
}

fn wal_op_weight(op: &WalOp) -> u64 {
    match op {
        WalOp::SetStart { .. } => 24,
        WalOp::SetHardState { .. } => 48,
        WalOp::SetReleased { .. } => 16,
        WalOp::RemoveGroup { .. } => 16,
        WalOp::MarkDamaged { .. } => 16,
        WalOp::SealSegment { .. } => 0,
        WalOp::PutProposals { proposals, .. } => proposals
            .iter()
            .fold(0u64, |acc, p| acc.saturating_add(p.approx_bytes().max(1)))
            .max(16),
        WalOp::AppendEntries { entries, .. } => entries
            .iter()
            .fold(0u64, |acc, e| acc.saturating_add(e.approx_bytes().max(1)))
            .max(16),
        WalOp::RelocateGroupState { relocate_state, proposals, entries, .. } => {
            let state_w = if *relocate_state { 64u64 } else { 0u64 };
            let prop_w = proposals.iter().fold(0u64, |acc, p| acc.saturating_add(p.approx_bytes().max(1)));
            let entry_w = entries.iter().fold(0u64, |acc, e| acc.saturating_add(e.approx_bytes().max(1)));
            state_w.saturating_add(prop_w).saturating_add(entry_w).max(16)
        }
    }
}

fn apportion_frame_ops(ops: &[WalOp], frame_total: u64) -> Vec<u64> {
    let weights: Vec<u64> = ops.iter().map(wal_op_weight).collect();
    apportion_weights(frame_total, &weights)
}

#[derive(Debug, Clone)]
struct GroupIndex {
    start: Point,
    start_seg: u64,
    start_disk_bytes: u64,
    entries: BTreeMap<u64, EntryLoc>,
    /// Superseded/compacted entries pinned by unpolled writes of the claiming handle so
    /// `entries()` / `visit()` remain isolated until `LogStore::poll()` observes the write.
    pinned: HashMap<(u64, u64), Vec<EntryLoc>>,
    hard_state: Option<HardState>,
    hard_state_seg: u64,
    hard_state_disk_bytes: u64,
    proposals: BTreeMap<u64, (WireEntry, u64, u64)>,
    released: u64,
    released_seg: u64,
    released_disk_bytes: u64,
    health: Health,
    health_seg: u64,
    health_disk_bytes: u64,
    damaged: bool,
    damaged_seg: u64,
    damaged_disk_bytes: u64,
    /// Current oldest segment holding any live metadata of this group (`0` = none).
    state_seg: u64,
}

impl Default for GroupIndex {
    fn default() -> Self {
        Self {
            start: Point::default(),
            start_seg: 0,
            start_disk_bytes: 0,
            entries: BTreeMap::new(),
            pinned: HashMap::new(),
            hard_state: None,
            hard_state_seg: 0,
            hard_state_disk_bytes: 0,
            proposals: BTreeMap::new(),
            released: 0,
            released_seg: 0,
            released_disk_bytes: 0,
            health: Health::Whole,
            health_seg: 0,
            health_disk_bytes: 0,
            damaged: false,
            damaged_seg: 0,
            damaged_disk_bytes: 0,
            state_seg: 0,
        }
    }
}

impl GroupIndex {
    fn last(&self) -> u64 {
        self.entries.keys().next_back().copied().unwrap_or(self.start.index)
    }

    fn last_term(&self) -> u64 {
        self.entries.values().next_back().map_or(self.start.term, |loc| loc.term)
    }

    fn min_meta_seg(&self) -> u64 {
        let mut min_seg = 0u64;
        for seg in [
            self.start_seg,
            self.hard_state_seg,
            self.released_seg,
            self.health_seg,
            self.damaged_seg,
        ] {
            if seg > 0 && (min_seg == 0 || seg < min_seg) {
                min_seg = seg;
            }
        }
        for &(_, pseg, _) in self.proposals.values() {
            if pseg > 0 && (min_seg == 0 || pseg < min_seg) {
                min_seg = pseg;
            }
        }
        min_seg
    }

    fn resolve_health(&mut self) -> Option<(u64, u64)> {
        if let Health::Marked(mark) = self.health
            && (self.last() >= mark.index || self.last_term() > mark.term)
        {
            let dead = (self.health_seg, self.health_disk_bytes);
            self.health = Health::Whole;
            self.health_seg = 0;
            self.health_disk_bytes = 0;
            return Some(dead);
        }
        None
    }

    fn to_visible(&self) -> VisibleState {
        let mut runs: VecDeque<(u64, u64)> = VecDeque::new();
        for (&idx, loc) in &self.entries {
            if runs.back().is_none_or(|&(_, t)| t != loc.term) {
                runs.push_back((idx, loc.term));
            }
        }
        let proposals = self
            .proposals
            .iter()
            .filter_map(|(&idx, (w, _, _))| w.to_raft().ok().map(|e| (idx, e)))
            .collect();
        VisibleState {
            start: self.start,
            last: self.last(),
            runs,
            hard_state: self.hard_state.unwrap_or_default(),
            proposals,
            released: self.released,
            health: self.health,
            kept_after: None,
            kept: BTreeMap::new(),
            kept_bytes: 0,
        }
    }
}

struct WalCore {
    wal_id: u128,
    active_segment_id: u64,
    next_frame_seq: u64,
    durable_min_live_segment: u64,
    next_claim_gen: u64,
    segments: BTreeMap<u64, SegmentMeta>,
    groups: HashMap<u128, GroupIndex>,
    claimed: HashSet<u128>,
    fenced: Option<String>,
    closed: bool,
    rotations_size: u64,
    rotations_age: u64,
    flushes: u64,
    frames_written: u64,
    bytes_written: u64,
    gc_relocations: u64,
    gc_segments_deleted: u64,
    gc_bytes_reclaimed: u64,
    pending_unlinks_count: usize,
}

impl WalCore {
    fn computed_min_live_segment(&self) -> u64 {
        self.segments
            .values()
            .find(|s| {
                s.live_records > 0
                    || s.live_state_groups > 0
                    || s.pinned_records > 0
                    || s.segment_id == self.active_segment_id
            })
            .map_or(self.active_segment_id, |s| s.segment_id)
    }

    fn add_dead_bytes(&mut self, seg_id: u64, bytes: u64) {
        if seg_id == 0 || bytes == 0 {
            return;
        }
        if let Some(seg) = self.segments.get_mut(&seg_id) {
            seg.dead_bytes = seg.dead_bytes.saturating_add(bytes).min(seg.size_bytes);
        }
    }

    fn refresh_group_state_seg(&mut self, gid: u128) {
        let (old_seg, new_seg) = {
            let Some(g) = self.groups.get_mut(&gid) else { return };
            let old_seg = g.state_seg;
            let new_seg = g.min_meta_seg();
            g.state_seg = new_seg;
            (old_seg, new_seg)
        };
        if old_seg == new_seg {
            return;
        }
        if old_seg > 0
            && let Some(seg) = self.segments.get_mut(&old_seg)
        {
            seg.live_state_groups = seg.live_state_groups.saturating_sub(1);
        }
        if new_seg > 0
            && let Some(seg) = self.segments.get_mut(&new_seg)
        {
            seg.live_state_groups = seg.live_state_groups.saturating_add(1);
            seg.touched_groups.insert(gid);
        }
    }

    fn dec_entry_loc(&mut self, loc: EntryLoc) {
        if let Some(seg) = self.segments.get_mut(&loc.segment_id) {
            seg.live_records = seg.live_records.saturating_sub(1);
            seg.dead_bytes = seg.dead_bytes.saturating_add(loc.disk_bytes).min(seg.size_bytes);
        }
    }

    fn inc_entry_loc(&mut self, gid: u128, loc: EntryLoc) {
        if let Some(seg) = self.segments.get_mut(&loc.segment_id) {
            seg.live_records = seg.live_records.saturating_add(1);
            seg.touched_groups.insert(gid);
        }
    }

    fn pin_retired_entry(
        &mut self,
        gid: u128,
        idx: u64,
        loc: EntryLoc,
        pin_out: &mut Vec<(u64, u64, u64)>,
    ) {
        let g = self.groups.entry(gid).or_default();
        g.pinned.entry((idx, loc.term)).or_default().push(loc);
        if let Some(seg) = self.segments.get_mut(&loc.segment_id) {
            seg.pinned_records = seg.pinned_records.saturating_add(1);
        }
        pin_out.push((idx, loc.term, loc.segment_id));
    }

    /// Apply one decoded `WalOp` at `(segment_id, frame_offset, frame_len, op_index)` to the index.
    /// Used identically during both crash recovery replay and live writer commit.
    #[allow(clippy::too_many_arguments)]
    fn apply_op(
        &mut self,
        op: &WalOp,
        segment_id: u64,
        frame_offset: u64,
        frame_len: u32,
        op_index: u32,
        op_disk_bytes: u64,
        mut cache: Option<&mut SharedReadCache>,
        mut pin_out: Option<&mut Vec<(u64, u64, u64)>>,
    ) {
        match op {
            WalOp::SetStart { gid, start } => {
                let start_pt = Point::from(*start);
                let mut dropped = Vec::new();
                let (old_start, health_dead, immediate_dead) = {
                    let g = self.groups.entry(*gid).or_default();
                    let keep_from = start_pt.index.saturating_add(1);
                    let kept = g.entries.split_off(&keep_from);
                    let old_entries = std::mem::replace(&mut g.entries, kept);
                    for (idx, loc) in old_entries {
                        dropped.push((idx, loc));
                    }
                    let old_start = (g.start_seg, g.start_disk_bytes);
                    g.start = start_pt;
                    let immediate_dead = if start_pt.index == 0 && start_pt.term == 0 {
                        g.start_seg = 0;
                        g.start_disk_bytes = 0;
                        op_disk_bytes
                    } else {
                        g.start_seg = segment_id;
                        g.start_disk_bytes = op_disk_bytes;
                        0
                    };
                    let health_dead = g.resolve_health();
                    (old_start, health_dead, immediate_dead)
                };
                self.add_dead_bytes(old_start.0, old_start.1);
                self.add_dead_bytes(segment_id, immediate_dead);
                if let Some((hs, hb)) = health_dead {
                    self.add_dead_bytes(hs, hb);
                }
                for (idx, loc) in dropped {
                    self.dec_entry_loc(loc);
                    if let Some(ref mut pins) = pin_out {
                        self.pin_retired_entry(*gid, idx, loc, pins);
                    }
                    if let Some(ref mut c) = cache {
                        c.remove(*gid, idx);
                    }
                }
                self.refresh_group_state_seg(*gid);
            }
            WalOp::AppendEntries { gid, first, entries } => {
                let entry_weights: Vec<u64> = entries.iter().map(|e| e.approx_bytes().max(1)).collect();
                let entry_disk_bytes = apportion_weights(op_disk_bytes, &entry_weights);
                let mut truncated = Vec::new();
                let mut added = Vec::with_capacity(entries.len());
                let health_dead = {
                    let g = self.groups.entry(*gid).or_default();
                    let removed = g.entries.split_off(first);
                    for (idx, loc) in removed {
                        truncated.push((idx, loc));
                    }
                    for (e_idx, e) in entries.iter().enumerate() {
                        let idx = first.saturating_add(u64::try_from(e_idx).unwrap_or(0));
                        let disk_bytes = entry_disk_bytes.get(e_idx).copied().unwrap_or(0);
                        let loc = EntryLoc {
                            segment_id,
                            frame_offset,
                            frame_len,
                            op_index,
                            entry_index: u32::try_from(e_idx).unwrap_or(u32::MAX),
                            term: e.term,
                            disk_bytes,
                        };
                        if let Some(prev) = g.entries.insert(idx, loc) {
                            truncated.push((idx, prev));
                        }
                        added.push((idx, loc, e));
                    }
                    g.resolve_health()
                };
                if entries.is_empty() {
                    self.add_dead_bytes(segment_id, op_disk_bytes);
                }
                if let Some((hs, hb)) = health_dead {
                    self.add_dead_bytes(hs, hb);
                }
                for (idx, loc) in truncated {
                    self.dec_entry_loc(loc);
                    if let Some(ref mut pins) = pin_out {
                        self.pin_retired_entry(*gid, idx, loc, pins);
                    }
                    if let Some(ref mut c) = cache {
                        c.remove(*gid, idx);
                    }
                }
                for (idx, loc, e) in added {
                    self.inc_entry_loc(*gid, loc);
                    if let Some(ref mut c) = cache
                        && let Ok(raft_entry) = e.to_raft()
                    {
                        c.put(*gid, idx, Arc::new(raft_entry));
                    }
                }
                self.refresh_group_state_seg(*gid);
            }
            WalOp::SetHardState { gid, hard_state } => {
                let hs = HardState::from(*hard_state);
                let old_hs = {
                    let g = self.groups.entry(*gid).or_default();
                    let old = (g.hard_state_seg, g.hard_state_disk_bytes);
                    g.hard_state = Some(hs);
                    g.hard_state_seg = segment_id;
                    g.hard_state_disk_bytes = op_disk_bytes;
                    old
                };
                self.add_dead_bytes(old_hs.0, old_hs.1);
                self.refresh_group_state_seg(*gid);
            }
            WalOp::PutProposals { gid, proposals } => {
                if proposals.is_empty() {
                    self.add_dead_bytes(segment_id, op_disk_bytes);
                    return;
                }
                let weights: Vec<u64> = proposals.iter().map(|p| p.approx_bytes().max(1)).collect();
                let shares = apportion_weights(op_disk_bytes, &weights);
                let mut dead_props = Vec::new();
                {
                    let g = self.groups.entry(*gid).or_default();
                    for (idx, p) in proposals.iter().enumerate() {
                        let pb = shares.get(idx).copied().unwrap_or(0);
                        if let Some((_, old_seg, old_b)) = g.proposals.insert(p.index, (p.clone(), segment_id, pb)) {
                            dead_props.push((old_seg, old_b));
                        }
                    }
                }
                for (old_seg, old_b) in dead_props {
                    self.add_dead_bytes(old_seg, old_b);
                }
                self.refresh_group_state_seg(*gid);
            }
            WalOp::SetReleased { gid, through } => {
                let mut dead_props = Vec::new();
                let (old_rel, immediate_dead) = {
                    let g = self.groups.entry(*gid).or_default();
                    let keep_from = through.saturating_add(1);
                    let kept = g.proposals.split_off(&keep_from);
                    let dropped = std::mem::replace(&mut g.proposals, kept);
                    for (_, old_seg, old_b) in dropped.into_values() {
                        dead_props.push((old_seg, old_b));
                    }
                    if *through > g.released {
                        g.released = *through;
                    }
                    let old_rel = (g.released_seg, g.released_disk_bytes);
                    let immediate_dead = if g.released > 0 {
                        g.released_seg = segment_id;
                        g.released_disk_bytes = op_disk_bytes;
                        0
                    } else {
                        g.released_seg = 0;
                        g.released_disk_bytes = 0;
                        op_disk_bytes
                    };
                    (old_rel, immediate_dead)
                };
                for (old_seg, old_b) in dead_props {
                    self.add_dead_bytes(old_seg, old_b);
                }
                self.add_dead_bytes(old_rel.0, old_rel.1);
                self.add_dead_bytes(segment_id, immediate_dead);
                self.refresh_group_state_seg(*gid);
            }
            WalOp::RemoveGroup { gid } => {
                self.add_dead_bytes(segment_id, op_disk_bytes);
                if let Some(g) = self.groups.remove(gid) {
                    if g.state_seg > 0
                        && let Some(seg) = self.segments.get_mut(&g.state_seg)
                    {
                        seg.live_state_groups = seg.live_state_groups.saturating_sub(1);
                    }
                    for (seg, bytes) in [
                        (g.start_seg, g.start_disk_bytes),
                        (g.hard_state_seg, g.hard_state_disk_bytes),
                        (g.released_seg, g.released_disk_bytes),
                        (g.health_seg, g.health_disk_bytes),
                        (g.damaged_seg, g.damaged_disk_bytes),
                    ] {
                        self.add_dead_bytes(seg, bytes);
                    }
                    for (_, pseg, pb) in g.proposals.into_values() {
                        self.add_dead_bytes(pseg, pb);
                    }
                    for (idx, loc) in g.entries {
                        self.dec_entry_loc(loc);
                        if let Some(ref mut c) = cache {
                            c.remove(*gid, idx);
                        }
                    }
                    for locs in g.pinned.into_values() {
                        for loc in locs {
                            if let Some(seg) = self.segments.get_mut(&loc.segment_id) {
                                seg.pinned_records = seg.pinned_records.saturating_sub(1);
                            }
                        }
                    }
                }
            }
            WalOp::RelocateGroupState {
                gid,
                start,
                hard_state,
                proposals,
                released,
                health,
                relocate_state,
                entries,
            } => {
                let state_w = if *relocate_state { 64u64 } else { 0u64 };
                let mut weights: Vec<u64> = Vec::with_capacity(1 + proposals.len() + entries.len());
                weights.push(state_w);
                for p in proposals {
                    weights.push(if *relocate_state { p.approx_bytes().max(1) } else { 0 });
                }
                for e in entries {
                    weights.push(e.approx_bytes().max(1));
                }
                let shares = apportion_weights(op_disk_bytes, &weights);
                let state_share = shares.first().copied().unwrap_or(0);
                let prop_shares = shares.get(1..1 + proposals.len()).unwrap_or(&[]);
                let entry_shares = shares.get(1 + proposals.len()..).unwrap_or(&[]);

                let mut replaced = Vec::new();
                let mut added = Vec::with_capacity(entries.len());
                let mut dead_meta: Vec<(u64, u64)> = Vec::new();
                let mut dead_in_current = 0u64;
                let health_dead = {
                    let g = self.groups.entry(*gid).or_default();
                    if *relocate_state {
                        let start_pt = Point::from(*start);
                        // Drop any entries at or below relocated start.
                        let keep_from = start_pt.index.saturating_add(1);
                        let kept = g.entries.split_off(&keep_from);
                        let dropped = std::mem::replace(&mut g.entries, kept);
                        for (_, loc) in dropped {
                            replaced.push(loc);
                        }
                        dead_meta.push((g.start_seg, g.start_disk_bytes));
                        dead_meta.push((g.hard_state_seg, g.hard_state_disk_bytes));
                        dead_meta.push((g.released_seg, g.released_disk_bytes));
                        dead_meta.push((g.health_seg, g.health_disk_bytes));
                        dead_meta.push((g.damaged_seg, g.damaged_disk_bytes));
                        for (_, pseg, pb) in std::mem::take(&mut g.proposals).into_values() {
                            dead_meta.push((pseg, pb));
                        }

                        g.start = start_pt;
                        g.hard_state = hard_state.map(HardState::from);
                        g.released = *released;
                        g.health = Health::from(*health);
                        g.damaged = false;
                        g.damaged_seg = 0;
                        g.damaged_disk_bytes = 0;

                        let has_start = !(start_pt.index == 0 && start_pt.term == 0);
                        let has_hs = g.hard_state.is_some();
                        let has_rel = *released > 0;
                        let has_health = g.health != Health::Whole;
                        let slot_weights = [
                            u64::from(has_start),
                            u64::from(has_hs),
                            u64::from(has_rel),
                            u64::from(has_health),
                        ];
                        if slot_weights.iter().all(|&w| w == 0) {
                            g.start_seg = 0;
                            g.start_disk_bytes = 0;
                            g.hard_state_seg = 0;
                            g.hard_state_disk_bytes = 0;
                            g.released_seg = 0;
                            g.released_disk_bytes = 0;
                            g.health_seg = 0;
                            g.health_disk_bytes = 0;
                            dead_in_current = dead_in_current.saturating_add(state_share);
                        } else {
                            let slot_shares = apportion_weights(state_share, &slot_weights);
                            g.start_seg = if has_start { segment_id } else { 0 };
                            g.start_disk_bytes = slot_shares.first().copied().unwrap_or(0);
                            g.hard_state_seg = if has_hs { segment_id } else { 0 };
                            g.hard_state_disk_bytes = slot_shares.get(1).copied().unwrap_or(0);
                            g.released_seg = if has_rel { segment_id } else { 0 };
                            g.released_disk_bytes = slot_shares.get(2).copied().unwrap_or(0);
                            g.health_seg = if has_health { segment_id } else { 0 };
                            g.health_disk_bytes = slot_shares.get(3).copied().unwrap_or(0);
                        }
                        for (idx, p) in proposals.iter().enumerate() {
                            let pb = prop_shares.get(idx).copied().unwrap_or(0);
                            g.proposals.insert(p.index, (p.clone(), segment_id, pb));
                        }
                    }
                    for (e_idx, e) in entries.iter().enumerate() {
                        let eb = entry_shares.get(e_idx).copied().unwrap_or(0);
                        if e.index <= g.start.index {
                            dead_in_current = dead_in_current.saturating_add(eb);
                            continue;
                        }
                        let new_loc = EntryLoc {
                            segment_id,
                            frame_offset,
                            frame_len,
                            op_index,
                            entry_index: u32::try_from(e_idx).unwrap_or(u32::MAX),
                            term: e.term,
                            disk_bytes: eb,
                        };
                        match g.entries.get(&e.index).copied() {
                            Some(existing) if existing.term == e.term => {
                                // Idempotent copy-forward: update location to newer segment without truncating suffixes.
                                g.entries.insert(e.index, new_loc);
                                replaced.push(existing);
                                added.push(new_loc);
                            }
                            Some(_) => {
                                // Newer suffix with different term already superseded this entry; mark relocated copy dead.
                                dead_in_current = dead_in_current.saturating_add(eb);
                            }
                            None => {
                                // Earlier segment was already GC'd prior to replay; install relocated entry without truncating newer suffixes.
                                g.entries.insert(e.index, new_loc);
                                added.push(new_loc);
                            }
                        }
                    }
                    g.resolve_health()
                };
                for (old_seg, old_b) in dead_meta {
                    self.add_dead_bytes(old_seg, old_b);
                }
                self.add_dead_bytes(segment_id, dead_in_current);
                if let Some((hs, hb)) = health_dead {
                    self.add_dead_bytes(hs, hb);
                }
                for loc in replaced {
                    self.dec_entry_loc(loc);
                }
                for loc in added {
                    self.inc_entry_loc(*gid, loc);
                }
                self.refresh_group_state_seg(*gid);
            }
            WalOp::SealSegment { segment_id: sealed_id, .. } => {
                if let Some(seg) = self.segments.get_mut(sealed_id) {
                    seg.sealed = true;
                }
            }
            WalOp::MarkDamaged { gid } => {
                let mut dropped = Vec::new();
                let mut dead_meta: Vec<(u64, u64)> = Vec::new();
                {
                    let g = self.groups.entry(*gid).or_default();
                    for (idx, loc) in std::mem::take(&mut g.entries) {
                        dropped.push((idx, loc));
                    }
                    dead_meta.push((g.start_seg, g.start_disk_bytes));
                    dead_meta.push((g.hard_state_seg, g.hard_state_disk_bytes));
                    dead_meta.push((g.released_seg, g.released_disk_bytes));
                    dead_meta.push((g.health_seg, g.health_disk_bytes));
                    dead_meta.push((g.damaged_seg, g.damaged_disk_bytes));
                    for (_, pseg, pb) in std::mem::take(&mut g.proposals).into_values() {
                        dead_meta.push((pseg, pb));
                    }
                    g.start_seg = 0;
                    g.start_disk_bytes = 0;
                    g.hard_state_seg = 0;
                    g.hard_state_disk_bytes = 0;
                    g.released_seg = 0;
                    g.released_disk_bytes = 0;
                    g.health_seg = 0;
                    g.health_disk_bytes = 0;
                    g.damaged = true;
                    g.damaged_seg = segment_id;
                    g.damaged_disk_bytes = op_disk_bytes;
                }
                for (old_seg, old_b) in dead_meta {
                    self.add_dead_bytes(old_seg, old_b);
                }
                for (idx, loc) in dropped {
                    self.dec_entry_loc(loc);
                    if let Some(ref mut c) = cache {
                        c.remove(*gid, idx);
                    }
                }
                self.refresh_group_state_seg(*gid);
            }
        }
    }

    /// Verify every live non-damaged group has a contiguous index range `(start + 1)..=last`.
    fn verify_all_groups_contiguous(&self) -> Result<(), WalError> {
        for (&gid, g) in &self.groups {
            if g.damaged || g.entries.is_empty() {
                continue;
            }
            let expected_first = g.start.index.saturating_add(1);
            let expected_last = g.last();
            let expected_count = expected_last.saturating_sub(g.start.index);
            if g.entries.keys().next().copied() != Some(expected_first)
                || u64::try_from(g.entries.len()).unwrap_or(u64::MAX) != expected_count
            {
                return Err(WalError::Damaged(format!(
                    "group {gid:032x} has non-contiguous log (start={}, entries={}, last={expected_last})",
                    g.start.index,
                    g.entries.len()
                )));
            }
        }
        Ok(())
    }

    /// Validate that `write` can legally apply to `gid` right now.
    fn validate_write(&self, gid: u128, write: &OwnedWrite) -> Result<(), Fault> {
        let (cur_start, cur_last) = match self.groups.get(&gid) {
            Some(g) => {
                if g.damaged {
                    return Err(Fault::Failed("the group is damaged"));
                }
                (g.start, g.last())
            }
            None => (Point::default(), 0),
        };
        let eff_start = if let Some(s) = write.start {
            if s.index < cur_start.index {
                return Err(Fault::Failed("the start moves back"));
            }
            s
        } else {
            cur_start
        };
        let eff_last = cur_last.max(eff_start.index);
        if let Some((first, _)) = &write.entries
            && (*first <= eff_start.index || *first > eff_last.saturating_add(1))
        {
            return Err(Fault::Failed("entries that leave a gap or precede the start"));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Owned write & completion ticket
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct OwnedWrite {
    start: Option<Point>,
    entries: Option<(u64, Vec<Entry>)>,
    hard_state: Option<HardState>,
    proposals: Vec<Entry>,
    released: Option<u64>,
}

impl OwnedWrite {
    fn from_ref(write: &Write<'_>) -> Self {
        Self {
            start: write.start,
            entries: write.entries.map(|e| (e.first, e.entries.to_vec())),
            hard_state: write.hard_state,
            proposals: write.proposals.to_vec(),
            released: write.released,
        }
    }

    fn to_ops(&self, gid: u128) -> Vec<WalOp> {
        let mut ops = Vec::with_capacity(5);
        if let Some(start) = self.start {
            ops.push(WalOp::SetStart { gid, start: start.into() });
        }
        if let Some((first, entries)) = &self.entries {
            ops.push(WalOp::AppendEntries {
                gid,
                first: *first,
                entries: entries.iter().map(WireEntry::from_raft).collect(),
            });
        }
        if let Some(hard_state) = self.hard_state {
            ops.push(WalOp::SetHardState { gid, hard_state: hard_state.into() });
        }
        if let Some(through) = self.released {
            ops.push(WalOp::SetReleased { gid, through });
        }
        if !self.proposals.is_empty() {
            ops.push(WalOp::PutProposals {
                gid,
                proposals: self.proposals.iter().map(WireEntry::from_raft).collect(),
            });
        }
        ops
    }

    fn approx_payload_bytes(&self) -> usize {
        let mut n = 64usize;
        if let Some((_, entries)) = &self.entries {
            for e in entries {
                n = n.saturating_add(32).saturating_add(e.data.len()).saturating_add(e.context.len());
            }
        }
        for p in &self.proposals {
            n = n.saturating_add(32).saturating_add(p.data.len()).saturating_add(p.context.len());
        }
        n
    }
}

struct TicketState {
    result: Option<Result<(), Fault>>,
    waker: Option<Waker>,
    /// `(index, term, segment_id)` entries pinned by this write until observed by `poll()`/`write_now()`/`Drop`.
    retired_pins: Vec<(u64, u64, u64)>,
}

struct Ticket {
    state: Mutex<TicketState>,
    cond: Condvar,
}

impl Ticket {
    fn new(waker: Option<Waker>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(TicketState { result: None, waker, retired_pins: Vec::new() }),
            cond: Condvar::new(),
        })
    }

    fn complete(&self, res: Result<(), Fault>) {
        self.complete_with_pins(res, Vec::new());
    }

    fn complete_with_pins(&self, res: Result<(), Fault>, retired_pins: Vec<(u64, u64, u64)>) {
        let waker = {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if g.result.is_some() {
                return;
            }
            g.result = Some(res);
            g.retired_pins = retired_pins;
            g.waker.take()
        };
        self.cond.notify_all();
        if let Some(w) = waker {
            w.wake();
        }
    }

    fn poll_with_pins(&self) -> Option<(Result<(), Fault>, Vec<(u64, u64, u64)>)> {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let res = g.result.clone()?;
        let pins = std::mem::take(&mut g.retired_pins);
        Some((res, pins))
    }

    fn wait_with_pins(&self) -> (Result<(), Fault>, Vec<(u64, u64, u64)>) {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(ref res) = g.result {
                let res_cloned = res.clone();
                let pins = std::mem::take(&mut g.retired_pins);
                return (res_cloned, pins);
            }
            g = self.cond.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn wait(&self) -> Result<(), Fault> {
        self.wait_with_pins().0
    }
}

enum WriterCmd {
    Write { gid: u128, claim_gen: u64, write: OwnedWrite, ticket: Arc<Ticket> },
    RemoveGroup { gid: u128, ticket: Arc<Ticket> },
    MarkDamaged { gid: u128, ticket: Arc<Ticket> },
    MigrationBatch { ops: Vec<WalOp>, ticket: Arc<Ticket> },
    SyncAllAndDir { ticket: Arc<Ticket> },
    TickGc { ticket: Arc<Ticket> },
}

struct WriterQueue {
    cmds: VecDeque<WriterCmd>,
    shutdown: bool,
}

// ---------------------------------------------------------------------------
// Shared WAL object & single writer thread
// ---------------------------------------------------------------------------

struct WalShared {
    segments_dir: PathBuf,
    config: WalConfig,
    max_frame_payload_bytes: usize,
    core: RwLock<WalCore>,
    read_cache: Mutex<SharedReadCache>,
    readers: SealedReaderCache,
    queue: Mutex<WriterQueue>,
    queue_cond: Condvar,
    closed: AtomicBool,
}

/// Kiln-native segmented rotating conversation WAL.
pub struct ConvoWal {
    shared: Arc<WalShared>,
    shutdown_lock: Mutex<()>,
    writer_thread: Mutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for ConvoWal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConvoWal")
            .field("segments_dir", &self.shared.segments_dir)
            .field("stats", &self.stats())
            .finish()
    }
}

impl Drop for ConvoWal {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Per-group handle implementing [`hyper_durable::LogStore`].
pub struct WalGroupHandle {
    gid: u128,
    claim_gen: u64,
    shared: Arc<WalShared>,
    visible: VisibleState,
    pending: VecDeque<PendingWrite>,
    fenced: bool,
}

impl std::fmt::Debug for WalGroupHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WalGroupHandle")
            .field("gid", &format_args!("{:032x}", self.gid))
            .field("start", &self.visible.start)
            .field("last", &self.visible.last)
            .field("pending", &self.pending.len())
            .finish_non_exhaustive()
    }
}

impl Drop for WalGroupHandle {
    fn drop(&mut self) {
        // Wait for any in-flight tickets of this group to settle and release any read-isolation
        // pins before releasing claim so a subsequent `claim(gid)` observes every accepted write.
        for p in self.pending.drain(..) {
            let (_, pins) = p.ticket.wait_with_pins();
            self.shared.release_pins(self.gid, &pins);
        }
        self.shared.core.write().claimed.remove(&self.gid);
    }
}

struct PendingWrite {
    write: OwnedWrite,
    ticket: Arc<Ticket>,
}

/// Per-handle visible state matching answered writes strictly in `poll()` order.
struct VisibleState {
    start: Point,
    last: u64,
    runs: VecDeque<(u64, u64)>,
    hard_state: HardState,
    proposals: BTreeMap<u64, Entry>,
    released: u64,
    health: Health,
    kept_after: Option<u64>,
    kept: BTreeMap<u64, Arc<Entry>>,
    kept_bytes: u64,
}

impl VisibleState {
    fn last_term(&self) -> u64 {
        self.runs.back().map_or(self.start.term, |&(_, t)| t)
    }

    fn term_of(&self, index: u64) -> Option<u64> {
        if index == self.start.index {
            return Some(self.start.term);
        }
        if index <= self.start.index || index > self.last {
            return None;
        }
        let at = self.runs.partition_point(|&(first, _)| first <= index);
        self.runs.get(at.checked_sub(1)?).map(|&(_, t)| t)
    }

    fn keeps(&self, index: u64) -> bool {
        self.kept_after.is_some_and(|after| index > after)
    }

    fn evict_kept_through(&mut self, index: u64) {
        let keep_from = index.saturating_add(1);
        let retained = self.kept.split_off(&keep_from);
        let evicted = std::mem::replace(&mut self.kept, retained);
        for e in evicted.values() {
            self.kept_bytes = self.kept_bytes.saturating_sub(entry_kept_bytes(e));
        }
    }

    fn keep_after(&mut self, index: u64) {
        match self.kept_after {
            Some(prev) if index <= prev => {}
            _ => {
                self.kept_after = Some(index);
                self.evict_kept_through(index);
            }
        }
    }

    fn apply(&mut self, write: &OwnedWrite) {
        if let Some(start) = write.start {
            let first = start.index.saturating_add(1);
            self.evict_kept_through(start.index);
            self.last = self.last.max(start.index);
            while self.runs.get(1).is_some_and(|&(next, _)| next <= first) {
                let _ = self.runs.pop_front();
            }
            if let Some(run) = self.runs.front_mut() {
                run.0 = run.0.max(first);
            }
            if first > self.last {
                self.runs.clear();
            }
            self.start = start;
        }
        if let Some((first, entries)) = &write.entries {
            let end = first.saturating_sub(1);
            // Truncate kept entries >= first.
            let truncated = self.kept.split_off(first);
            for e in truncated.values() {
                self.kept_bytes = self.kept_bytes.saturating_sub(entry_kept_bytes(e));
            }
            self.last = self.last.min(end);
            while self.runs.back().is_some_and(|&(run, _)| run > end) {
                let _ = self.runs.pop_back();
            }
            for e in entries {
                self.last = self.last.saturating_add(1);
                if self.runs.back().is_none_or(|&(_, t)| t != e.term) {
                    self.runs.push_back((self.last, e.term));
                }
                if self.keeps(self.last) {
                    let arc = Arc::new(e.clone());
                    let b = entry_kept_bytes(&arc);
                    if let Some(old) = self.kept.insert(self.last, arc) {
                        self.kept_bytes = self.kept_bytes.saturating_sub(entry_kept_bytes(&old));
                    }
                    self.kept_bytes = self.kept_bytes.saturating_add(b);
                }
            }
        }
        if let Health::Marked(mark) = self.health
            && (self.last >= mark.index || self.last_term() > mark.term)
        {
            self.health = Health::Whole;
        }
        if let Some(hs) = write.hard_state {
            self.hard_state = hs;
        }
        if let Some(through) = write.released {
            let keep_from = through.saturating_add(1);
            self.proposals = self.proposals.split_off(&keep_from);
            self.released = self.released.max(through);
        }
        for p in &write.proposals {
            self.proposals.insert(p.index, p.clone());
        }
    }
}

fn entry_kept_bytes(e: &Entry) -> u64 {
    let n = e.data.len().saturating_add(e.context.len());
    u64::try_from(n).unwrap_or(u64::MAX)
}

// ---------------------------------------------------------------------------
// Crash recovery & startup
// ---------------------------------------------------------------------------

struct RecoveredWal {
    core: WalCore,
    active_file: File,
    active_offset: u64,
    active_created_at_unix_ms: i64,
}

fn recover_or_create(segments_dir: &Path, config: &WalConfig) -> Result<RecoveredWal, WalError> {
    std::fs::create_dir_all(segments_dir)?;

    // 1. Clean up any stray `*.seg.tmp` files left by an interrupted atomic rotation.
    let mut cleaned_tmp = false;
    let mut found_segments: Vec<u64> = Vec::new();
    for entry in std::fs::read_dir(segments_dir)? {
        let entry = entry?;
        let path = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else { continue };
        if name.ends_with(".seg.tmp") {
            let _ = std::fs::remove_file(&path);
            cleaned_tmp = true;
            continue;
        }
        if let Some(seg_id) = parse_segment_id(&name) {
            found_segments.push(seg_id);
        }
    }
    if cleaned_tmp {
        sync_dir_checked(segments_dir)?;
    }
    found_segments.sort_unstable();

    // 2. Fresh WAL: create segment 1 atomically.
    if found_segments.is_empty() {
        let now_ms = (config.clock)();
        let wal_id = new_wal_id();
        let hdr = SegmentHeader {
            version: SEGMENT_VERSION,
            flags: 0,
            wal_id,
            segment_id: 1,
            prev_segment_id: 0,
            created_at_unix_ms: now_ms,
            created_seq: 0,
        };
        let active_file = create_segment_file(segments_dir, hdr)?;
        let mut segments = BTreeMap::new();
        segments.insert(1, SegmentMeta::new(1, SEGMENT_HEADER_LEN, false));
        let core = WalCore {
            wal_id,
            active_segment_id: 1,
            next_frame_seq: 1,
            durable_min_live_segment: 1,
            next_claim_gen: 1,
            segments,
            groups: HashMap::new(),
            claimed: HashSet::new(),
            fenced: None,
            closed: false,
            rotations_size: 0,
            rotations_age: 0,
            flushes: 0,
            frames_written: 0,
            bytes_written: 0,
            gc_relocations: 0,
            gc_segments_deleted: 0,
            gc_bytes_reclaimed: 0,
            pending_unlinks_count: 0,
        };
        return Ok(RecoveredWal {
            core,
            active_file,
            active_offset: SEGMENT_HEADER_LEN,
            active_created_at_unix_ms: now_ms,
        });
    }

    let active_id = *found_segments
        .last()
        .ok_or_else(|| WalError::Damaged("no segments discovered".to_owned()))?;

    // 3. Probe the active (highest) segment header & tail watermark with O(1) bounded memory
    //    (reads only 32B frame headers + verifies the final complete frame; full validation,
    //    torn-EOF truncation, and replay happen in one streaming pass in step 5).
    let active_path = segment_path(segments_dir, active_id);
    let mut frame_buf: Vec<u8> = Vec::new();
    let (active_header, active_last_min_live) =
        probe_active_segment_watermark(&active_path, active_id, &mut frame_buf)?;

    let mut durable_min_live = active_last_min_live;
    if durable_min_live == 0 {
        // Active segment has 0 valid frames yet (e.g. crash right after atomic rotation).
        // Inspect preceding segment(s) in descending order to find the latest durable watermark.
        for &seg_id in found_segments.iter().rev().skip(1) {
            let p = segment_path(segments_dir, seg_id);
            let (_, last_min) = scan_sealed_watermark(&p, seg_id, active_header.wal_id, &mut frame_buf)?;
            if last_min > 0 {
                durable_min_live = last_min;
                break;
            }
        }
    }
    if durable_min_live == 0 {
        if active_header.prev_segment_id != 0 {
            return Err(WalError::Damaged(format!(
                "missing predecessor segment {} before empty active segment {active_id}",
                active_header.prev_segment_id
            )));
        }
        durable_min_live = active_id;
    }
    if durable_min_live > active_id {
        return Err(WalError::Damaged(format!(
            "durable_min_live_segment ({durable_min_live}) exceeds active_segment_id ({active_id})"
        )));
    }

    // 4. Verify complete segment continuity across `[durable_min_live ..= active_id]`.
    let present_set: HashSet<u64> = found_segments.iter().copied().collect();
    for expected_id in durable_min_live..=active_id {
        if !present_set.contains(&expected_id) {
            return Err(WalError::Damaged(format!(
                "missing live WAL segment {expected_id} inside [{durable_min_live}..={active_id}]"
            )));
        }
    }

    // 5. Stream-replay all segments in `[durable_min_live ..= active_id]` strictly in frame_seq
    //    order using a single reusable frame buffer, validating & repairing any torn EOF tail in
    //    the active segment in the same pass.
    let mut core = WalCore {
        wal_id: active_header.wal_id,
        active_segment_id: active_id,
        next_frame_seq: 1,
        durable_min_live_segment: durable_min_live,
        next_claim_gen: 1,
        segments: BTreeMap::new(),
        groups: HashMap::new(),
        claimed: HashSet::new(),
        fenced: None,
        closed: false,
        rotations_size: 0,
        rotations_age: 0,
        flushes: 0,
        frames_written: 0,
        bytes_written: 0,
        gc_relocations: 0,
        gc_segments_deleted: 0,
        gc_bytes_reclaimed: 0,
        pending_unlinks_count: 0,
    };

    let mut last_seq: u64 = 0;
    let mut active_valid_end: u64 = SEGMENT_HEADER_LEN;
    for seg_id in durable_min_live..=active_id {
        let is_active = seg_id == active_id;
        let path = segment_path(segments_dir, seg_id);
        let mut file = File::open(&path)?;
        let file_len = file.metadata()?.len();
        let hdr = read_segment_header_streaming(&file, file_len, &path)?;
        if hdr.segment_id != seg_id {
            return Err(WalError::Damaged(format!(
                "segment {} header claims segment_id {}",
                path.display(),
                hdr.segment_id
            )));
        }
        if hdr.wal_id != core.wal_id {
            return Err(WalError::Damaged(format!(
                "segment {seg_id} belongs to a different wal_id"
            )));
        }
        if seg_id > 1 && hdr.prev_segment_id != seg_id.saturating_sub(1) {
            return Err(WalError::Damaged(format!(
                "segment {seg_id} prev_segment_id ({}) != {}",
                hdr.prev_segment_id,
                seg_id.saturating_sub(1)
            )));
        }
        core.segments.insert(seg_id, SegmentMeta::new(seg_id, file_len, !is_active));

        file.seek(SeekFrom::Start(SEGMENT_HEADER_LEN))?;
        let mut reader = BufReader::with_capacity(RECOVERY_SCAN_CHUNK_BYTES, file);
        let mut offset = SEGMENT_HEADER_LEN;
        let mut truncate_to: Option<u64> = None;

        while offset < file_len {
            let remaining = file_len.saturating_sub(offset);
            if remaining < FRAME_HEADER_LEN {
                if is_active {
                    truncate_to = Some(offset);
                    break;
                }
                return Err(WalError::Damaged(format!(
                    "truncated KWF1 frame header at offset {offset} in sealed segment {seg_id}"
                )));
            }
            let mut fh_buf = [0u8; 32];
            reader.read_exact(&mut fh_buf)?;
            let fhdr = match FrameHeader::decode(&fh_buf) {
                Ok(fh) => fh,
                Err(err) => {
                    if !is_active {
                        return Err(err);
                    }
                    if has_later_valid_frame_in_file(reader.get_ref(), file_len, offset, last_seq)? {
                        return Err(WalError::Damaged(format!(
                            "mid-log KWF1 frame header corruption at offset {offset} in active segment {seg_id}"
                        )));
                    }
                    truncate_to = Some(offset);
                    break;
                }
            };
            if fhdr.frame_seq <= last_seq {
                return Err(WalError::Damaged(format!(
                    "non-monotonic frame_seq {} after {} in segment {seg_id}",
                    fhdr.frame_seq, last_seq
                )));
            }
            let total = fhdr.total_len();
            let frame_end = offset
                .checked_add(total)
                .ok_or_else(|| WalError::Damaged("frame offset overflow".to_owned()))?;
            if frame_end > file_len {
                if is_active {
                    truncate_to = Some(offset);
                    break;
                }
                return Err(WalError::Damaged(format!(
                    "truncated KWF1 frame payload at offset {offset} in sealed segment {seg_id}"
                )));
            }
            let body_len = usize::try_from(u64::from(fhdr.frame_len).saturating_add(FRAME_TRAILER_LEN))
                .map_err(|_| WalError::Damaged("frame length exceeds platform usize".to_owned()))?;
            frame_buf.resize(body_len, 0);
            reader.read_exact(&mut frame_buf)?;
            let ops = match decode_frame_from_parts(fhdr, &frame_buf) {
                Ok(ops) => ops,
                Err(err) => {
                    if !is_active || frame_end < file_len {
                        return Err(err);
                    }
                    truncate_to = Some(offset);
                    break;
                }
            };
            last_seq = fhdr.frame_seq;
            core.durable_min_live_segment = core.durable_min_live_segment.max(fhdr.min_live_segment);
            let op_shares = apportion_frame_ops(&ops, total);
            for (op_idx, op) in ops.iter().enumerate() {
                let op_bytes = op_shares.get(op_idx).copied().unwrap_or(0);
                core.apply_op(
                    op,
                    seg_id,
                    offset,
                    fhdr.frame_len,
                    u32::try_from(op_idx).unwrap_or(u32::MAX),
                    op_bytes,
                    None,
                    None,
                );
            }
            offset = frame_end;
        }
        drop(reader);

        if is_active {
            if let Some(new_len) = truncate_to {
                let f = OpenOptions::new().write(true).open(&path)?;
                f.set_len(new_len)?;
                f.sync_all()?;
                if let Some(seg) = core.segments.get_mut(&seg_id) {
                    seg.size_bytes = new_len;
                    seg.dead_bytes = seg.dead_bytes.min(new_len);
                }
                tracing::warn!(
                    segment_id = seg_id,
                    truncated_from = file_len,
                    truncated_to = new_len,
                    "truncated torn EOF tail in active conversation WAL segment"
                );
                active_valid_end = new_len;
            } else {
                active_valid_end = file_len;
            }
        }
    }

    core.next_frame_seq = last_seq.saturating_add(1);

    // 6. Verify every live non-damaged group has a contiguous index range `(start + 1)..=last`.
    core.verify_all_groups_contiguous()?;

    // 7. Finish deleting any segments strictly below `durable_min_live_segment` (crash mid-GC).
    let mut deleted_stale = false;
    for &seg_id in &found_segments {
        if seg_id < core.durable_min_live_segment {
            let p = segment_path(segments_dir, seg_id);
            match std::fs::remove_file(&p) {
                Ok(()) => deleted_stale = true,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(WalError::Io(e)),
            }
        }
    }
    if deleted_stale {
        sync_dir_checked(segments_dir)?;
    }

    // 8. If the recovered active segment already ended with `SealSegment` (crash right after seal
    //    before creating next segment), rotate immediately to `active_id + 1`.
    let active_already_sealed = core.segments.get(&active_id).is_some_and(|s| s.sealed);
    if active_already_sealed {
        let next_id = active_id.saturating_add(1);
        let now_ms = (config.clock)();
        let next_hdr = SegmentHeader {
            version: SEGMENT_VERSION,
            flags: 0,
            wal_id: core.wal_id,
            segment_id: next_id,
            prev_segment_id: active_id,
            created_at_unix_ms: now_ms,
            created_seq: core.next_frame_seq.saturating_sub(1),
        };
        let active_file = create_segment_file(segments_dir, next_hdr)?;
        core.active_segment_id = next_id;
        core.segments.insert(next_id, SegmentMeta::new(next_id, SEGMENT_HEADER_LEN, false));
        return Ok(RecoveredWal {
            core,
            active_file,
            active_offset: SEGMENT_HEADER_LEN,
            active_created_at_unix_ms: now_ms,
        });
    }

    let mut active_file = OpenOptions::new().read(true).write(true).open(&active_path)?;
    active_file.seek(SeekFrom::Start(active_valid_end))?;
    Ok(RecoveredWal {
        core,
        active_file,
        active_offset: active_valid_end,
        active_created_at_unix_ms: active_header.created_at_unix_ms,
    })
}

fn read_segment_header_streaming(file: &File, file_len: u64, path: &Path) -> Result<SegmentHeader, WalError> {
    if file_len < SEGMENT_HEADER_LEN {
        return Err(WalError::Damaged(format!("truncated KILNWAL1 header in {}", path.display())));
    }
    let mut hdr_buf = [0u8; 64];
    read_exact_at(file, &mut hdr_buf, 0)?;
    SegmentHeader::decode(&hdr_buf)
}

/// Probe the active segment header and latest durable `min_live_segment` watermark without reading
/// full segment payloads into memory (walks 32B frame headers and verifies only the final complete
/// frame). Full per-frame validation, torn-EOF truncation, and replay run in a single streaming
/// pass inside [`recover_or_create`].
fn probe_active_segment_watermark(
    path: &Path,
    expected_id: u64,
    frame_buf: &mut Vec<u8>,
) -> Result<(SegmentHeader, u64), WalError> {
    let file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let hdr = read_segment_header_streaming(&file, file_len, path)?;
    if hdr.segment_id != expected_id {
        return Err(WalError::Damaged(format!(
            "active segment {} header claims id {}",
            path.display(),
            hdr.segment_id
        )));
    }
    let mut offset = SEGMENT_HEADER_LEN;
    let mut last_seq = 0u64;
    let mut max_min_before_last = 0u64;
    let mut max_min_including_last = 0u64;
    let mut prev_complete: Option<(u64, FrameHeader)> = None;
    let mut last_complete: Option<(u64, FrameHeader)> = None;

    while offset < file_len {
        let remaining = file_len.saturating_sub(offset);
        if remaining < FRAME_HEADER_LEN {
            break;
        }
        let mut fh_buf = [0u8; 32];
        read_exact_at(&file, &mut fh_buf, offset)?;
        let fhdr = match FrameHeader::decode(&fh_buf) {
            Ok(fh) => fh,
            Err(_) => {
                if has_later_valid_frame_in_file(&file, file_len, offset, last_seq)? {
                    return Err(WalError::Damaged(format!(
                        "mid-log KWF1 frame header corruption at offset {offset} in active segment {expected_id}"
                    )));
                }
                break;
            }
        };
        if fhdr.frame_seq <= last_seq {
            return Err(WalError::Damaged(format!(
                "non-monotonic frame_seq {} in active segment {expected_id}",
                fhdr.frame_seq
            )));
        }
        let frame_end = offset
            .checked_add(fhdr.total_len())
            .ok_or_else(|| WalError::Damaged("frame end overflow".to_owned()))?;
        if frame_end > file_len {
            break;
        }
        prev_complete = last_complete;
        max_min_before_last = max_min_including_last;
        last_complete = Some((offset, fhdr));
        max_min_including_last = max_min_including_last.max(fhdr.min_live_segment);
        last_seq = fhdr.frame_seq;
        offset = frame_end;
    }

    let Some((last_off, last_fhdr)) = last_complete else {
        return Ok((hdr, 0));
    };
    let verify_frame = |off: u64, fhdr: FrameHeader, buf: &mut Vec<u8>| -> Result<(), WalError> {
        let body_len = usize::try_from(u64::from(fhdr.frame_len).saturating_add(FRAME_TRAILER_LEN))
            .map_err(|_| WalError::Damaged("frame length exceeds platform usize".to_owned()))?;
        buf.resize(body_len, 0);
        let body_off = off
            .checked_add(FRAME_HEADER_LEN)
            .ok_or_else(|| WalError::Damaged("frame body offset overflow".to_owned()))?;
        read_exact_at(&file, buf, body_off)?;
        let _ = decode_frame_from_parts(fhdr, buf)?;
        Ok(())
    };

    match verify_frame(last_off, last_fhdr, frame_buf) {
        Ok(()) => Ok((hdr, max_min_including_last)),
        Err(err) => {
            if last_off.saturating_add(last_fhdr.total_len()) < file_len {
                return Err(err);
            }
            // Final frame at EOF has torn payload/CRC; verify preceding complete frame if any.
            if let Some((prev_off, prev_fhdr)) = prev_complete {
                verify_frame(prev_off, prev_fhdr, frame_buf)?;
                Ok((hdr, max_min_before_last))
            } else {
                Ok((hdr, 0))
            }
        }
    }
}

/// Chunked O(1)-RAM sliding-window scan checking whether a valid `KWF1` frame follows a corrupted
/// header at `bad_offset` (distinguishing mid-log bit-flips from a torn EOF tail even across chunk
/// boundaries).
fn has_later_valid_frame_in_file(
    file: &File,
    file_len: u64,
    bad_offset: u64,
    last_seq: u64,
) -> Result<bool, WalError> {
    const MIN_FRAME_LEN: u64 = FRAME_HEADER_LEN + FRAME_TRAILER_LEN;
    if file_len.saturating_sub(bad_offset) <= MIN_FRAME_LEN {
        return Ok(false);
    }
    let overlap = usize::try_from(MIN_FRAME_LEN).unwrap_or(36);
    let mut window = vec![0u8; RECOVERY_SCAN_CHUNK_BYTES.saturating_add(overlap)];
    let mut verify_buf: Vec<u8> = Vec::new();
    let mut scan_pos = bad_offset.saturating_add(1);

    let window_len = window.len();
    while scan_pos < file_len {
        let avail = file_len.saturating_sub(scan_pos);
        if avail < MIN_FRAME_LEN {
            break;
        }
        let chunk_len = usize::try_from(avail.min(u64::try_from(window_len).unwrap_or(u64::MAX)))
            .unwrap_or(window_len);
        let Some(buf) = window.get_mut(..chunk_len) else {
            break;
        };
        read_exact_at(file, buf, scan_pos)?;
        let search_limit = if chunk_len == window_len {
            RECOVERY_SCAN_CHUNK_BYTES
        } else {
            chunk_len.saturating_sub(overlap.saturating_sub(1))
        };
        for pos in 0..search_limit {
            if buf.get(pos..pos.saturating_add(4)) != Some(FRAME_MAGIC.as_slice()) {
                continue;
            }
            let Some(hdr_slice) = buf.get(pos..pos.saturating_add(32)) else { continue };
            let Ok(fh) = FrameHeader::decode(hdr_slice) else { continue };
            if fh.frame_seq <= last_seq {
                continue;
            }
            let cand_off = scan_pos.saturating_add(u64::try_from(pos).unwrap_or(0));
            let Some(cand_end) = cand_off.checked_add(fh.total_len()) else { continue };
            if cand_end > file_len {
                continue;
            }
            let Ok(body_len) = usize::try_from(u64::from(fh.frame_len).saturating_add(FRAME_TRAILER_LEN)) else {
                continue;
            };
            verify_buf.resize(body_len, 0);
            let body_off = cand_off.saturating_add(FRAME_HEADER_LEN);
            if read_exact_at(file, &mut verify_buf, body_off).is_ok()
                && decode_frame_from_parts(fh, &verify_buf).is_ok()
            {
                return Ok(true);
            }
        }
        if scan_pos.saturating_add(u64::try_from(chunk_len).unwrap_or(0)) >= file_len {
            break;
        }
        scan_pos = scan_pos.saturating_add(u64::try_from(RECOVERY_SCAN_CHUNK_BYTES).unwrap_or(65_536));
    }
    Ok(false)
}

fn scan_sealed_watermark(
    path: &Path,
    expected_id: u64,
    expected_wal_id: u128,
    frame_buf: &mut Vec<u8>,
) -> Result<(SegmentHeader, u64), WalError> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let hdr = read_segment_header_streaming(&file, file_len, path)?;
    if hdr.segment_id != expected_id || hdr.wal_id != expected_wal_id {
        return Err(WalError::Damaged(format!(
            "sealed segment {} header mismatch",
            path.display()
        )));
    }
    file.seek(SeekFrom::Start(SEGMENT_HEADER_LEN))?;
    let mut reader = BufReader::with_capacity(RECOVERY_SCAN_CHUNK_BYTES, file);
    let mut offset = SEGMENT_HEADER_LEN;
    let mut last_min = 0u64;
    while offset < file_len {
        if file_len.saturating_sub(offset) < FRAME_HEADER_LEN {
            return Err(WalError::Damaged(format!(
                "truncated KWF1 frame header in sealed segment {expected_id}"
            )));
        }
        let mut fh_buf = [0u8; 32];
        reader.read_exact(&mut fh_buf)?;
        let fh = FrameHeader::decode(&fh_buf)?;
        let frame_end = offset
            .checked_add(fh.total_len())
            .ok_or_else(|| WalError::Damaged("sealed frame offset overflow".to_owned()))?;
        if frame_end > file_len {
            return Err(WalError::Damaged(format!(
                "truncated KWF1 frame payload in sealed segment {expected_id}"
            )));
        }
        let body_len = usize::try_from(u64::from(fh.frame_len).saturating_add(FRAME_TRAILER_LEN))
            .map_err(|_| WalError::Damaged("sealed frame exceeds platform usize".to_owned()))?;
        frame_buf.resize(body_len, 0);
        reader.read_exact(frame_buf)?;
        let _ = decode_frame_from_parts(fh, frame_buf)?;
        last_min = last_min.max(fh.min_live_segment);
        offset = frame_end;
    }
    Ok((hdr, last_min))
}

fn new_wal_id() -> u128 {
    let id = crate::util::new_v7();
    u128::from_be_bytes(*id.as_bytes())
}

// ---------------------------------------------------------------------------
// ConvoWal public & crate-internal API
// ---------------------------------------------------------------------------

impl ConvoWal {
    /// Open or create the segmented rotating WAL under `<wal_dir>/segments/`.
    pub fn open(wal_dir: &Path, config: WalConfig) -> Result<Arc<Self>, WalError> {
        Self::open_inner(wal_dir, config, MAX_FRAME_PAYLOAD_BYTES)
    }

    #[cfg(test)]
    fn open_with_max_frame_payload(
        wal_dir: &Path,
        config: WalConfig,
        max_frame_payload_bytes: usize,
    ) -> Result<Arc<Self>, WalError> {
        Self::open_inner(wal_dir, config, max_frame_payload_bytes)
    }

    fn open_inner(
        wal_dir: &Path,
        config: WalConfig,
        max_frame_payload_bytes: usize,
    ) -> Result<Arc<Self>, WalError> {
        config.validate()?;
        let segments_dir = wal_dir.join("segments");
        let recovered = recover_or_create(&segments_dir, &config)?;
        let initial_min_live = recovered.core.durable_min_live_segment;
        let initial_active_id = recovered.core.active_segment_id;
        let shared = Arc::new(WalShared {
            segments_dir: segments_dir.clone(),
            max_frame_payload_bytes,
            read_cache: Mutex::new(SharedReadCache::new(config.read_cache_bytes)),
            readers: SealedReaderCache::new(
                segments_dir,
                config.max_open_sealed_readers,
                initial_min_live,
                initial_active_id,
            ),
            config,
            core: RwLock::new(recovered.core),
            queue: Mutex::new(WriterQueue { cmds: VecDeque::new(), shutdown: false }),
            queue_cond: Condvar::new(),
            closed: AtomicBool::new(false),
        });
        shared.publish_metrics();

        let writer_shared = Arc::clone(&shared);
        let active_file = recovered.active_file;
        let active_offset = recovered.active_offset;
        let active_created_ms = recovered.active_created_at_unix_ms;
        let handle = thread::Builder::new()
            .name("kiln-convo-wal-writer".to_owned())
            .spawn(move || {
                let mut writer = WalWriter {
                    shared: writer_shared,
                    active_file: Some(active_file),
                    active_offset,
                    active_created_at_unix_ms: active_created_ms,
                    active_opened_at: Instant::now(),
                    pending_unlinks: BTreeSet::new(),
                    failed_handles: HashSet::new(),
                };
                writer.run();
            })?;

        Ok(Arc::new(Self {
            shared,
            shutdown_lock: Mutex::new(()),
            writer_thread: Mutex::new(Some(handle)),
        }))
    }

    /// Claim exclusive handle for Raft group `gid`.
    pub fn claim(&self, gid: u128) -> Result<WalGroupHandle, WalError> {
        if self.shared.closed.load(Ordering::Acquire) {
            return Err(WalError::Closed);
        }
        let mut core = self.shared.core.write();
        if self.shared.closed.load(Ordering::Acquire) || core.closed {
            return Err(WalError::Closed);
        }
        if let Some(ref why) = core.fenced {
            return Err(WalError::Fenced(why.clone()));
        }
        if let Some(g) = core.groups.get(&gid)
            && g.damaged
        {
            return Err(WalError::GroupDamaged(gid));
        }
        if !core.claimed.insert(gid) {
            return Err(WalError::Claimed(gid));
        }
        let claim_gen = core.next_claim_gen;
        core.next_claim_gen = core.next_claim_gen.saturating_add(1);
        let visible = core.groups.get(&gid).map_or_else(
            || VisibleState {
                start: Point::default(),
                last: 0,
                runs: VecDeque::new(),
                hard_state: HardState::default(),
                proposals: BTreeMap::new(),
                released: 0,
                health: Health::Whole,
                kept_after: None,
                kept: BTreeMap::new(),
                kept_bytes: 0,
            },
            GroupIndex::to_visible,
        );
        Ok(WalGroupHandle {
            gid,
            claim_gen,
            shared: Arc::clone(&self.shared),
            visible,
            pending: VecDeque::new(),
            fenced: false,
        })
    }

    /// Permanently remove all durable records of group `gid` from the WAL.
    /// Rejects removal while `gid` is actively claimed so live handles never race deletion.
    pub fn remove_group(&self, gid: u128) -> Result<(), WalError> {
        if self.shared.closed.load(Ordering::Acquire) {
            return Err(WalError::Closed);
        }
        {
            let core = self.shared.core.read();
            if core.closed {
                return Err(WalError::Closed);
            }
            if let Some(ref why) = core.fenced {
                return Err(WalError::Fenced(why.clone()));
            }
            if core.claimed.contains(&gid) {
                return Err(WalError::Claimed(gid));
            }
        }
        let ticket = Ticket::new(None);
        self.shared.enqueue(WriterCmd::RemoveGroup { gid, ticket: Arc::clone(&ticket) })?;
        ticket.wait().map_err(|f| WalError::Fenced(f.to_string()))
    }

    /// Durably mark group `gid` damaged.
    pub fn mark_damaged(&self, gid: u128) -> Result<(), WalError> {
        let ticket = Ticket::new(None);
        self.shared.enqueue(WriterCmd::MarkDamaged { gid, ticket: Arc::clone(&ticket) })?;
        ticket.wait().map_err(|f| WalError::Fenced(f.to_string()))
    }

    /// Verify every live non-damaged group has a contiguous `(start + 1)..=last` index range.
    pub(crate) fn verify_all_groups_contiguous(&self) -> Result<(), WalError> {
        self.shared.core.read().verify_all_groups_contiguous()
    }

    /// Write a legacy migration batch atomically with `FLAG_MIGRATION_BATCH` and `sync_data()`.
    pub(crate) fn write_migration_batch(&self, ops: Vec<WalOp>) -> Result<(), WalError> {
        if ops.is_empty() {
            return Ok(());
        }
        let ticket = Ticket::new(None);
        self.shared.enqueue(WriterCmd::MigrationBatch { ops, ticket: Arc::clone(&ticket) })?;
        ticket.wait().map_err(|f| WalError::Fenced(f.to_string()))
    }

    /// Flush active segment with `sync_all()` plus `sync_dir()` on both `<wal_dir>/segments` and
    /// `<wal_dir>` (used at the end of legacy migration before committing `MetaStore`).
    pub fn sync_all_and_dir(&self) -> Result<(), WalError> {
        let ticket = Ticket::new(None);
        self.shared.enqueue(WriterCmd::SyncAllAndDir { ticket: Arc::clone(&ticket) })?;
        ticket.wait().map_err(|f| WalError::Fenced(f.to_string()))
    }

    /// Trigger an explicit GC & pending-unlink sweep on the writer thread and wait for completion.
    pub fn tick_gc(&self) -> Result<(), WalError> {
        let ticket = Ticket::new(None);
        self.shared.enqueue(WriterCmd::TickGc { ticket: Arc::clone(&ticket) })?;
        ticket.wait().map_err(|f| WalError::Fenced(f.to_string()))
    }

    /// Snapshot current WAL statistics.
    pub fn stats(&self) -> WalStats {
        let core = self.shared.core.read();
        let (rc_bytes, rc_hits, rc_misses) = {
            let rc = self.shared.read_cache.lock().unwrap_or_else(|e| e.into_inner());
            (rc.used, rc.hits, rc.misses)
        };
        let total_bytes = core.segments.values().fold(0u64, |acc, s| acc.saturating_add(s.size_bytes));
        let live_bytes = core.segments.values().fold(0u64, |acc, s| acc.saturating_add(s.live_disk_bytes()));
        WalStats {
            segments: core.segments.len(),
            active_segment_id: core.active_segment_id,
            min_live_segment_id: core.durable_min_live_segment,
            total_bytes,
            live_bytes,
            groups: core.groups.len(),
            open_sealed_readers: self.shared.readers.open_sealed_count(),
            read_cache_bytes: rc_bytes,
            read_cache_hits: rc_hits,
            read_cache_misses: rc_misses,
            rotations_size: core.rotations_size,
            rotations_age: core.rotations_age,
            flushes: core.flushes,
            frames_written: core.frames_written,
            bytes_written: core.bytes_written,
            gc_relocations: core.gc_relocations,
            gc_segments_deleted: core.gc_segments_deleted,
            gc_bytes_reclaimed: core.gc_bytes_reclaimed,
            pending_unlinks: core.pending_unlinks_count,
        }
    }

    /// Join the writer thread, drop the active segment handle and all cached sealed reader handles,
    /// and flush any deferred unlinks. Safe to call multiple times; must run strictly before
    /// releasing `.wal-owner.lock` so directory moves succeed on Windows and Unix.
    pub fn shutdown(&self) {
        let _guard = self.shutdown_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.shared.closed.store(true, Ordering::Release);
        {
            let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.shutdown = true;
            self.shared.queue_cond.notify_all();
        }
        let handle = self.writer_thread.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(h) = handle {
            let _ = h.join();
        }
        self.shared.readers.clear_all();
        // Final unlink retry pass now that EVERY handle owned by ConvoWal has been dropped.
        let stale: Vec<u64> = {
            let mut core = self.shared.core.write();
            core.closed = true;
            let min_live = core.durable_min_live_segment;
            let mut ids = Vec::new();
            if let Ok(entries) = std::fs::read_dir(&self.shared.segments_dir) {
                for entry in entries.flatten() {
                    if let Some(name) = entry.file_name().to_str()
                        && let Some(id) = parse_segment_id(name)
                        && id < min_live
                    {
                        ids.push(id);
                    }
                }
            }
            core.pending_unlinks_count = 0;
            ids
        };
        let mut unlinked = false;
        for seg_id in stale {
            let p = segment_path(&self.shared.segments_dir, seg_id);
            if std::fs::remove_file(&p).is_ok() {
                unlinked = true;
            }
        }
        if unlinked {
            let _ = sync_dir_checked(&self.shared.segments_dir);
        }
        self.shared.publish_metrics();
    }
}

impl WalShared {
    fn enqueue(&self, cmd: WriterCmd) -> Result<(), WalError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(WalError::Closed);
        }
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.shutdown {
            return Err(WalError::Closed);
        }
        q.cmds.push_back(cmd);
        self.queue_cond.notify_one();
        Ok(())
    }

    fn release_pins(&self, gid: u128, pins: &[(u64, u64, u64)]) {
        if pins.is_empty() {
            return;
        }
        let mut core = self.core.write();
        let mut dec_segs: Vec<u64> = Vec::with_capacity(pins.len());
        if let Some(g) = core.groups.get_mut(&gid) {
            for &(idx, term, seg_id) in pins {
                if let Some(locs) = g.pinned.get_mut(&(idx, term))
                    && let Some(pos) = locs.iter().position(|l| l.segment_id == seg_id)
                {
                    locs.swap_remove(pos);
                    dec_segs.push(seg_id);
                    if locs.is_empty() {
                        g.pinned.remove(&(idx, term));
                    }
                }
            }
        }
        for seg_id in dec_segs {
            if let Some(seg) = core.segments.get_mut(&seg_id) {
                seg.pinned_records = seg.pinned_records.saturating_sub(1);
            }
        }
    }

    fn publish_metrics(&self) {
        let core = self.core.read();
        let rc_used = self.read_cache.lock().unwrap_or_else(|e| e.into_inner()).used;
        let open_sealed = self.readers.open_sealed_count();
        let total_bytes = core.segments.values().fold(0u64, |acc, s| acc.saturating_add(s.size_bytes));
        let live_bytes = core.segments.values().fold(0u64, |acc, s| acc.saturating_add(s.live_disk_bytes()));
        let m = crate::metrics::convo_wal();
        m.segments.set(i64::try_from(core.segments.len()).unwrap_or(i64::MAX));
        m.total_bytes.set(i64::try_from(total_bytes).unwrap_or(i64::MAX));
        m.live_bytes.set(i64::try_from(live_bytes).unwrap_or(i64::MAX));
        m.active_segment_id.set(i64::try_from(core.active_segment_id).unwrap_or(i64::MAX));
        m.min_live_segment_id.set(i64::try_from(core.durable_min_live_segment).unwrap_or(i64::MAX));
        m.groups.set(i64::try_from(core.groups.len()).unwrap_or(i64::MAX));
        m.open_sealed_readers.set(i64::try_from(open_sealed).unwrap_or(i64::MAX));
        m.read_cache_bytes.set(i64::try_from(rc_used).unwrap_or(i64::MAX));
    }

    fn read_frame_at(&self, seg_id: u64, frame_offset: u64, frame_len: u32) -> Result<Vec<WalOp>, WalError> {
        let file = self.readers.get_or_open(seg_id)?;
        let total_len = FRAME_HEADER_LEN
            .saturating_add(u64::from(frame_len))
            .saturating_add(FRAME_TRAILER_LEN);
        let total_usize = usize::try_from(total_len)
            .map_err(|_| WalError::Damaged("frame read exceeds usize".to_owned()))?;
        let mut buf = vec![0u8; total_usize];
        read_exact_at(&file, &mut buf, frame_offset)?;
        let (hdr, ops) = decode_frame_bytes(&buf)?;
        if hdr.frame_len != frame_len {
            return Err(WalError::Damaged(format!(
                "frame length mismatch at seg={seg_id} off={frame_offset}"
            )));
        }
        Ok(ops)
    }

    /// Read one entry of `(gid, index)` with expected `term` from shared LRU cache or disk,
    /// reusing `frame_cache` across contiguous reads from the same `(seg_id, frame_offset)`.
    fn read_entry(
        &self,
        gid: u128,
        index: u64,
        expected_term: u64,
        frame_cache: &mut Option<(u64, u64, Vec<WalOp>)>,
    ) -> Result<Arc<Entry>, StorageError> {
        self.read_entry_with(gid, index, expected_term, frame_cache, |seg_id, off, len| {
            self.read_frame_at(seg_id, off, len)
        })
    }

    fn read_entry_with<F>(
        &self,
        gid: u128,
        index: u64,
        expected_term: u64,
        frame_cache: &mut Option<(u64, u64, Vec<WalOp>)>,
        mut fetch_frame: F,
    ) -> Result<Arc<Entry>, StorageError>
    where
        F: FnMut(u64, u64, u32) -> Result<Vec<WalOp>, WalError>,
    {
        // 1. Check shared dynamically-bounded LRU read cache.
        {
            let mut rc = self.read_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(hit) = rc.get(gid, index, expected_term) {
                crate::metrics::convo_wal().read_cache_hits.inc();
                return Ok(hit);
            }
        }
        crate::metrics::convo_wal().read_cache_misses.inc();

        // 2. Lookup on-disk `EntryLoc` (checking live entries first, then unpolled read-isolation
        //    pins) and read with bounded retry if racing concurrent GC unlink.
        for _ in 0..MAX_READ_RETRIES {
            let (loc, from_pinned) = {
                let core = self.core.read();
                let Some(g) = core.groups.get(&gid) else {
                    return Err(StorageError::Unavailable);
                };
                if g.damaged {
                    return Err(StorageError::Other("the group is damaged"));
                }
                if let Some(&loc) = g.entries.get(&index)
                    && loc.term == expected_term
                {
                    (loc, false)
                } else if let Some(loc) = g.pinned.get(&(index, expected_term)).and_then(|v| v.last().copied()) {
                    (loc, true)
                } else if index <= g.start.index {
                    return Err(StorageError::Compacted);
                } else if g.entries.contains_key(&index) {
                    return Err(StorageError::Other("WAL entry term mismatch"));
                } else {
                    return Err(StorageError::Unavailable);
                }
            };

            let cache_hit = frame_cache
                .as_ref()
                .is_some_and(|(s, off, _)| *s == loc.segment_id && *off == loc.frame_offset);
            if !cache_hit {
                match fetch_frame(loc.segment_id, loc.frame_offset, loc.frame_len) {
                    Ok(ops) => {
                        *frame_cache = Some((loc.segment_id, loc.frame_offset, ops));
                    }
                    Err(WalError::Io(ref io_err))
                        if io_err.kind() == io::ErrorKind::NotFound || is_transient_unlink_error(io_err) =>
                    {
                        // Concurrent GC relocated this entry and is unlinking (or unlinked) the old
                        // segment; evict cached reader handle and retry lookup against `core`.
                        self.readers.evict(loc.segment_id);
                        if is_transient_unlink_error(io_err) {
                            thread::yield_now();
                        }
                        continue;
                    }
                    Err(_) => return Err(StorageError::Other("the log failed")),
                }
            }
            let Some((_, _, ops)) = frame_cache.as_ref() else {
                return Err(StorageError::Other("frame cache vanished"));
            };
            let op_idx = usize::try_from(loc.op_index).map_err(|_| StorageError::Other("bad op index"))?;
            let entry_idx = usize::try_from(loc.entry_index).map_err(|_| StorageError::Other("bad entry index"))?;
            let wire_entry = match ops.get(op_idx) {
                Some(WalOp::AppendEntries { entries, .. }) => entries.get(entry_idx),
                Some(WalOp::RelocateGroupState { entries, .. }) => entries.get(entry_idx),
                _ => None,
            }
            .ok_or(StorageError::Other("entry missing in decoded WAL frame"))?;
            let entry = wire_entry
                .to_raft()
                .map_err(|_| StorageError::Other("an entry does not decode"))?;
            if entry.term != expected_term || entry.index != index {
                return Err(StorageError::Other("decoded entry index/term mismatch"));
            }
            let arc = Arc::new(entry);
            if !from_pinned {
                let mut rc = self.read_cache.lock().unwrap_or_else(|e| e.into_inner());
                rc.put(gid, index, Arc::clone(&arc));
            }
            return Ok(arc);
        }
        Err(StorageError::Other("exceeded GC retry budget reading WAL entry"))
    }
}

// ---------------------------------------------------------------------------
// Dedicated WAL Writer Thread (amortized group commit, rotation, sparse GC)
// ---------------------------------------------------------------------------

struct WalWriter {
    shared: Arc<WalShared>,
    active_file: Option<File>,
    active_offset: u64,
    active_created_at_unix_ms: i64,
    active_opened_at: Instant,
    pending_unlinks: BTreeSet<u64>,
    /// Per-`(gid, claim_gen)` handles that suffered a `Fault::Failed` write; persists across
    /// batches so subsequent writes on the same handle are rejected with `Fault::Failed` and never
    /// written to disk.
    failed_handles: HashSet<(u128, u64)>,
}

impl WalWriter {
    fn run(&mut self) {
        let mut batch = Vec::new();
        loop {
            batch.clear();
            let shutting_down = {
                let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
                while q.cmds.is_empty() && !q.shutdown {
                    q = self.shared.queue_cond.wait(q).unwrap_or_else(|e| e.into_inner());
                }
                while let Some(cmd) = q.cmds.pop_front() {
                    batch.push(cmd);
                }
                q.shutdown
            };

            if !batch.is_empty() {
                self.process_batch(&mut batch);
            }

            // Retry any deferred unlinks (e.g. Windows sharing violations).
            self.retry_pending_unlinks();

            if shutting_down {
                // Drain any final commands that arrived right before shutdown flag flipped.
                loop {
                    batch.clear();
                    {
                        let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
                        while let Some(cmd) = q.cmds.pop_front() {
                            batch.push(cmd);
                        }
                    }
                    if batch.is_empty() {
                        break;
                    }
                    self.process_batch(&mut batch);
                }
                // Drop active write handle cleanly before exiting.
                self.active_file = None;
                self.retry_pending_unlinks();
                self.shared.core.write().pending_unlinks_count = self.pending_unlinks.len();
                self.shared.publish_metrics();
                return;
            }

            // When idle (no more commands queued), finish any eligible sparse-tail GC segments.
            let queue_empty = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner()).cmds.is_empty();
            if queue_empty {
                self.run_gc_pass(true);
            }
        }
    }

    fn fence(&mut self, reason: String) {
        tracing::error!(error = %reason, "conversation WAL fenced after I/O failure");
        let mut core = self.shared.core.write();
        if core.fenced.is_none() {
            core.fenced = Some(reason);
        }
    }

    fn is_fenced(&self) -> bool {
        self.shared.core.read().fenced.is_some()
    }

    fn process_batch(&mut self, batch: &mut Vec<WriterCmd>) {
        // Coalesce contiguous write/remove/mark commands into single framed KWF1 commits,
        // flushing around control commands (`MigrationBatch`, `SyncAllAndDir`, `TickGc`).
        let mut write_group: Vec<WriterCmd> = Vec::new();
        let mut write_group_est_bytes: usize = 0;
        let max_batch_bytes = usize::try_from(self.shared.config.rotate_max_bytes)
            .unwrap_or(usize::MAX)
            .min(self.shared.max_frame_payload_bytes);

        for cmd in batch.drain(..) {
            match cmd {
                WriterCmd::Write { gid, claim_gen, write, ticket } => {
                    let est = write.approx_payload_bytes();
                    if !write_group.is_empty()
                        && write_group_est_bytes.saturating_add(est) > max_batch_bytes
                    {
                        self.flush_coalesced_writes(&mut write_group);
                        write_group_est_bytes = 0;
                    }
                    write_group_est_bytes = write_group_est_bytes.saturating_add(est);
                    write_group.push(WriterCmd::Write { gid, claim_gen, write, ticket });
                }
                WriterCmd::RemoveGroup { gid, ticket } => {
                    write_group.push(WriterCmd::RemoveGroup { gid, ticket });
                }
                WriterCmd::MarkDamaged { gid, ticket } => {
                    write_group.push(WriterCmd::MarkDamaged { gid, ticket });
                }
                WriterCmd::MigrationBatch { ops, ticket } => {
                    if !write_group.is_empty() {
                        self.flush_coalesced_writes(&mut write_group);
                        write_group_est_bytes = 0;
                    }
                    self.flush_raw_ops(ops, FLAG_MIGRATION_BATCH, ticket);
                }
                WriterCmd::SyncAllAndDir { ticket } => {
                    if !write_group.is_empty() {
                        self.flush_coalesced_writes(&mut write_group);
                        write_group_est_bytes = 0;
                    }
                    let res = self.do_sync_all_and_dir();
                    ticket.complete(res);
                }
                WriterCmd::TickGc { ticket } => {
                    if !write_group.is_empty() {
                        self.flush_coalesced_writes(&mut write_group);
                        write_group_est_bytes = 0;
                    }
                    self.run_gc_pass(true);
                    self.retry_pending_unlinks();
                    ticket.complete(if self.is_fenced() {
                        Err(Fault::Failed("the log is fenced"))
                    } else {
                        Ok(())
                    });
                }
            }
        }
        if !write_group.is_empty() {
            self.flush_coalesced_writes(&mut write_group);
        }
        // Bounded GC step per write batch so GC progresses without starving incoming writes.
        self.run_gc_pass(false);
    }

    fn do_sync_all_and_dir(&mut self) -> Result<(), Fault> {
        if self.is_fenced() {
            return Err(Fault::Failed("the log is fenced"));
        }
        if let Some(ref file) = self.active_file
            && let Err(e) = file.sync_all()
        {
            self.fence(format!("sync_all failed: {e}"));
            return Err(Fault::Failed("the device failed"));
        }
        if let Err(e) = sync_dir_checked(&self.shared.segments_dir) {
            self.fence(format!("sync_dir(segments) failed: {e}"));
            return Err(Fault::Failed("the device failed"));
        }
        if let Some(parent) = self.shared.segments_dir.parent()
            && let Err(e) = sync_dir_checked(parent)
        {
            self.fence(format!("sync_dir(wal_dir) failed: {e}"));
            return Err(Fault::Failed("the device failed"));
        }
        Ok(())
    }

    fn flush_coalesced_writes(&mut self, group: &mut Vec<WriterCmd>) {
        if self.is_fenced() {
            for cmd in group.drain(..) {
                complete_cmd(cmd, Err(Fault::Failed("the log is fenced")));
            }
            return;
        }
        // Validate every write against current + staged state before framing so an invalid or
        // oversized write from one group fails ONLY that group handle (persisting refusal across
        // subsequent batches for that `(gid, claim_gen)`) without fencing sibling groups.
        let mut chunks: Vec<(Vec<WalOp>, Vec<AcceptedItem>)> = Vec::new();
        let mut cur_ops: Vec<WalOp> = Vec::new();
        let mut cur_items: Vec<AcceptedItem> = Vec::with_capacity(group.len());
        let mut cur_payload_bytes: usize = 0;
        let mut rejected: Vec<(Arc<Ticket>, Fault)> = Vec::new();
        let mut group_shadow: HashMap<u128, (Point, u64, bool)> = HashMap::new();
        let max_payload = self.shared.max_frame_payload_bytes;
        {
            let core = self.shared.core.read();
            for cmd in group.drain(..) {
                match cmd {
                    WriterCmd::Write { gid, claim_gen, write, ticket } => {
                        // Drop stale failed_handles entries for prior claims of `gid`.
                        if !self.failed_handles.is_empty() {
                            self.failed_handles.retain(|&(g, cgen)| g != gid || cgen == claim_gen);
                        }
                        if self.failed_handles.contains(&(gid, claim_gen)) {
                            rejected.push((
                                ticket,
                                Fault::Failed("the group handle is fenced after a prior write failure"),
                            ));
                            continue;
                        }
                        let (cur_start, cur_last, damaged) =
                            *group_shadow.entry(gid).or_insert_with(|| match core.groups.get(&gid) {
                                Some(g) => (g.start, g.last(), g.damaged),
                                None => (Point::default(), 0, false),
                            });
                        if damaged {
                            self.failed_handles.insert((gid, claim_gen));
                            rejected.push((ticket, Fault::Failed("the group is damaged")));
                            continue;
                        }
                        let eff_start = match write.start {
                            Some(s) if s.index < cur_start.index => {
                                self.failed_handles.insert((gid, claim_gen));
                                rejected.push((ticket, Fault::Failed("the start moves back")));
                                continue;
                            }
                            Some(s) => s,
                            None => cur_start,
                        };
                        let eff_last = cur_last.max(eff_start.index);
                        let next_last = if let Some((first, ref entries)) = write.entries {
                            if first <= eff_start.index || first > eff_last.saturating_add(1) {
                                self.failed_handles.insert((gid, claim_gen));
                                rejected.push((
                                    ticket,
                                    Fault::Failed("entries that leave a gap or precede the start"),
                                ));
                                continue;
                            }
                            first
                                .saturating_sub(1)
                                .saturating_add(u64::try_from(entries.len()).unwrap_or(0))
                        } else {
                            eff_last
                        };
                        let write_ops = write.to_ops(gid);
                        let op_bytes = match serialized_ops_len(&write_ops) {
                            Ok(n) if n <= max_payload && u32::try_from(n).is_ok() => n,
                            _ => {
                                self.failed_handles.insert((gid, claim_gen));
                                rejected.push((
                                    ticket,
                                    Fault::Failed("write exceeds maximum WAL frame size"),
                                ));
                                continue;
                            }
                        };
                        if !cur_ops.is_empty() && cur_payload_bytes.saturating_add(op_bytes) > max_payload {
                            chunks.push((std::mem::take(&mut cur_ops), std::mem::take(&mut cur_items)));
                            cur_payload_bytes = 0;
                        }
                        group_shadow.insert(gid, (eff_start, next_last, false));
                        let op_start = cur_ops.len();
                        cur_ops.extend(write_ops);
                        let op_end = cur_ops.len();
                        cur_payload_bytes = cur_payload_bytes.saturating_add(op_bytes);
                        cur_items.push(AcceptedItem {
                            op_start,
                            op_end,
                            pin_superseded: true,
                            ticket,
                        });
                    }
                    WriterCmd::RemoveGroup { gid, ticket } => {
                        if core.claimed.contains(&gid) {
                            rejected.push((
                                ticket,
                                Fault::Failed("cannot remove a currently claimed group"),
                            ));
                            continue;
                        }
                        self.failed_handles.retain(|&(g, _)| g != gid);
                        group_shadow.insert(gid, (Point::default(), 0, false));
                        let op_start = cur_ops.len();
                        cur_ops.push(WalOp::RemoveGroup { gid });
                        let op_end = cur_ops.len();
                        cur_payload_bytes = cur_payload_bytes.saturating_add(32);
                        cur_items.push(AcceptedItem {
                            op_start,
                            op_end,
                            pin_superseded: false,
                            ticket,
                        });
                    }
                    WriterCmd::MarkDamaged { gid, ticket } => {
                        self.failed_handles.retain(|&(g, _)| g != gid);
                        let entry = group_shadow.entry(gid).or_insert((Point::default(), 0, false));
                        entry.2 = true;
                        let op_start = cur_ops.len();
                        cur_ops.push(WalOp::MarkDamaged { gid });
                        let op_end = cur_ops.len();
                        cur_payload_bytes = cur_payload_bytes.saturating_add(32);
                        cur_items.push(AcceptedItem {
                            op_start,
                            op_end,
                            pin_superseded: false,
                            ticket,
                        });
                    }
                    other => {
                        // Complete unexpected commands after releasing `core` lock.
                        let t = match other {
                            WriterCmd::MigrationBatch { ticket, .. }
                            | WriterCmd::SyncAllAndDir { ticket }
                            | WriterCmd::TickGc { ticket }
                            | WriterCmd::Write { ticket, .. }
                            | WriterCmd::RemoveGroup { ticket, .. }
                            | WriterCmd::MarkDamaged { ticket, .. } => ticket,
                        };
                        rejected.push((t, Fault::Failed("unexpected command in write batch")));
                    }
                }
            }
        }
        // Complete rejected writes after dropping `core` lock.
        for (ticket, fault) in rejected {
            ticket.complete(Err(fault));
        }
        if !cur_items.is_empty() {
            chunks.push((cur_ops, cur_items));
        }
        for (ops, items) in chunks {
            if self.is_fenced() {
                for item in items {
                    item.ticket.complete(Err(Fault::Failed("the log is fenced")));
                }
                continue;
            }
            if ops.is_empty() {
                for item in items {
                    item.ticket.complete(Ok(()));
                }
                continue;
            }
            match self.append_and_commit_ops_with_items(&ops, FLAG_NORMAL, &items) {
                Ok(pins_per_item) => {
                    for (item, pins) in items.into_iter().zip(pins_per_item) {
                        item.ticket.complete_with_pins(Ok(()), pins);
                    }
                }
                Err(why) => {
                    self.fence(why);
                    for item in items {
                        item.ticket.complete(Err(Fault::Failed("the device failed")));
                    }
                }
            }
        }
    }

    fn flush_raw_ops(&mut self, ops: Vec<WalOp>, flags: u32, ticket: Arc<Ticket>) {
        if self.is_fenced() {
            ticket.complete(Err(Fault::Failed("the log is fenced")));
            return;
        }
        match self.append_and_commit_ops(&ops, flags) {
            Ok(()) => ticket.complete(Ok(())),
            Err(why) => {
                self.fence(why);
                ticket.complete(Err(Fault::Failed("the device failed")));
            }
        }
    }

    /// Rotate active segment if `active.offset > SEGMENT_HEADER_LEN` and either the next frame
    /// would exceed `rotate_max_bytes` OR the active segment's age reached `rotate_max_age`.
    fn maybe_rotate_before(&mut self, next_frame_total_bytes: u64) -> Result<(), String> {
        if self.active_offset <= SEGMENT_HEADER_LEN {
            // Never rotate an idle empty segment (and allow an oversized single frame into a fresh segment).
            return Ok(());
        }
        let now_ms = (self.shared.config.clock)();
        if now_ms < self.active_created_at_unix_ms {
            tracing::warn!(
                now_unix_ms = now_ms,
                segment_created_at_unix_ms = self.active_created_at_unix_ms,
                "conversation WAL observed backward wall-clock jump; falling back to monotonic segment age"
            );
        }
        let age_ms = now_ms.saturating_sub(self.active_created_at_unix_ms);
        let max_age_ms = i64::try_from(self.shared.config.rotate_max_age.as_millis()).unwrap_or(i64::MAX);
        let size_trigger = self.active_offset.saturating_add(next_frame_total_bytes) > self.shared.config.rotate_max_bytes;
        let age_trigger = age_ms >= max_age_ms || self.active_opened_at.elapsed() >= self.shared.config.rotate_max_age;
        if !size_trigger && !age_trigger {
            return Ok(());
        }
        self.rotate_now(if size_trigger { "size" } else { "age" }, now_ms)
    }

    fn rotate_now(&mut self, reason: &'static str, now_ms: i64) -> Result<(), String> {
        let (cur_id, wal_id, seal_seq, min_live) = {
            let core = self.shared.core.read();
            (
                core.active_segment_id,
                core.wal_id,
                core.next_frame_seq,
                core.computed_min_live_segment(),
            )
        };
        let next_id = cur_id.checked_add(1).ok_or_else(|| "segment_id overflow".to_owned())?;

        // 1. Append `SealSegment` + `sync_data()` to current active segment.
        let seal_ops = [WalOp::SealSegment { segment_id: cur_id, next_segment_id: next_id }];
        let (seal_bytes, _seal_len) =
            encode_frame(seal_seq, min_live, FLAG_SEAL_SEGMENT, &seal_ops).map_err(|e| e.to_string())?;
        let seal_total = u64::try_from(seal_bytes.len()).unwrap_or(u64::MAX);
        {
            let file = self.active_file.as_mut().ok_or_else(|| "missing active WAL file".to_owned())?;
            file.seek(SeekFrom::Start(self.active_offset))
                .map_err(|e| format!("seek before seal failed: {e}"))?;
            file.write_all(&seal_bytes)
                .map_err(|e| format!("write seal frame failed: {e}"))?;
            file.sync_data()
                .map_err(|e| format!("sync_data on seal failed: {e}"))?;
        }
        self.active_offset = self.active_offset.saturating_add(seal_total);

        // 2. Drop old active write handle and atomically advance reader cache's active_segment_id
        //    so `cur_id` is immediately treated as sealed and never cached as `active_reader`.
        self.active_file = None;
        self.shared.readers.on_rotate(cur_id, next_id);

        // 3. Create next segment atomically (write KILNWAL1 header -> sync_all -> rename -> sync_dir).
        let next_hdr = SegmentHeader {
            version: SEGMENT_VERSION,
            flags: 0,
            wal_id,
            segment_id: next_id,
            prev_segment_id: cur_id,
            created_at_unix_ms: now_ms,
            created_seq: seal_seq,
        };
        let next_file = create_segment_file(&self.shared.segments_dir, next_hdr).map_err(|e| e.to_string())?;

        // 4. Switch active handle & update metadata.
        self.active_file = Some(next_file);
        self.active_offset = SEGMENT_HEADER_LEN;
        self.active_created_at_unix_ms = now_ms;
        self.active_opened_at = Instant::now();

        {
            let mut core = self.shared.core.write();
            if let Some(cur_seg) = core.segments.get_mut(&cur_id) {
                cur_seg.size_bytes = cur_seg.size_bytes.saturating_add(seal_total);
                cur_seg.sealed = true;
            }
            core.next_frame_seq = seal_seq.saturating_add(1);
            core.durable_min_live_segment = core.durable_min_live_segment.max(min_live);
            core.active_segment_id = next_id;
            core.frames_written = core.frames_written.saturating_add(1);
            core.flushes = core.flushes.saturating_add(1);
            GLOBAL_WAL_FLUSHES.fetch_add(1, Ordering::Relaxed);
            core.bytes_written = core.bytes_written.saturating_add(seal_total);
            if reason == "size" {
                core.rotations_size = core.rotations_size.saturating_add(1);
            } else {
                core.rotations_age = core.rotations_age.saturating_add(1);
            }
            core.segments.insert(next_id, SegmentMeta::new(next_id, SEGMENT_HEADER_LEN, false));
        }
        let m = crate::metrics::convo_wal();
        m.rotations.inc(&[reason]);
        m.frames_written.inc();
        m.flushes.inc();
        m.bytes_written.add(seal_total.saturating_add(SEGMENT_HEADER_LEN));
        self.shared.publish_metrics();
        Ok(())
    }

    fn append_and_commit_ops(&mut self, ops: &[WalOp], flags: u32) -> Result<(), String> {
        let _ = self.append_and_commit_ops_with_items(ops, flags, &[])?;
        Ok(())
    }

    fn append_and_commit_ops_with_items(
        &mut self,
        ops: &[WalOp],
        flags: u32,
        items: &[AcceptedItem],
    ) -> Result<Vec<Vec<(u64, u64, u64)>>, String> {
        let payload = postcard::to_allocvec(ops).map_err(|e| format!("encoding WAL ops: {e}"))?;
        let frame_len = u32::try_from(payload.len())
            .map_err(|_| "WAL frame payload exceeds u32::MAX".to_owned())?;
        let frame_total = FRAME_HEADER_LEN
            .saturating_add(u64::from(frame_len))
            .saturating_add(FRAME_TRAILER_LEN);

        // Rotate BEFORE writing if size or age threshold reached.
        self.maybe_rotate_before(frame_total)?;

        let (active_id, frame_seq, min_live_after) = {
            let core = self.shared.core.read();
            let active_id = core.active_segment_id;
            let frame_seq = core.next_frame_seq;
            let min_live = core.computed_min_live_segment();
            (active_id, frame_seq, min_live)
        };

        // Compute exact post-frame `min_live_segment` if this is a relocation or removal that can
        // advance the watermark directly in this frame (accounting for unpolled read-isolation pins).
        let pins_superseded = items.iter().any(|i| i.pin_superseded);
        let stamped_min_live = self.preview_min_live_after(ops, active_id, min_live_after, pins_superseded);

        let hdr = FrameHeader {
            frame_len,
            frame_seq,
            min_live_segment: stamped_min_live,
            flags,
        };
        let payload_crc = crc32fast::hash(&payload);
        let frame_offset = self.active_offset;

        let began = Instant::now();
        {
            let file = self.active_file.as_mut().ok_or_else(|| "missing active WAL file".to_owned())?;
            file.seek(SeekFrom::Start(frame_offset))
                .map_err(|e| format!("seek before WAL frame write failed: {e}"))?;
            let total_usize = usize::try_from(frame_total).map_err(|_| "frame too large".to_owned())?;
            let mut framed = Vec::with_capacity(total_usize);
            framed.extend_from_slice(&hdr.encode());
            framed.extend_from_slice(&payload);
            framed.extend_from_slice(&payload_crc.to_le_bytes());
            file.write_all(&framed)
                .map_err(|e| format!("WAL frame write_all failed: {e}"))?;
            file.sync_data()
                .map_err(|e| format!("WAL frame sync_data failed: {e}"))?;
        }
        let elapsed = began.elapsed().as_secs_f64();
        self.active_offset = frame_offset.saturating_add(frame_total);

        let op_shares = apportion_frame_ops(ops, frame_total);
        let mut pins_per_item: Vec<Vec<(u64, u64, u64)>> = vec![Vec::new(); items.len()];

        // Commit in-memory index + shared LRU cache after durable fsync.
        {
            let mut core = self.shared.core.write();
            let mut rc = self.shared.read_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(seg) = core.segments.get_mut(&active_id) {
                seg.size_bytes = seg.size_bytes.saturating_add(frame_total);
            }
            if items.is_empty() {
                for (op_idx, op) in ops.iter().enumerate() {
                    let op_bytes = op_shares.get(op_idx).copied().unwrap_or(0);
                    core.apply_op(
                        op,
                        active_id,
                        frame_offset,
                        frame_len,
                        u32::try_from(op_idx).unwrap_or(u32::MAX),
                        op_bytes,
                        Some(&mut rc),
                        None,
                    );
                }
            } else {
                for (item_idx, item) in items.iter().enumerate() {
                    for op_idx in item.op_start..item.op_end {
                        let Some(op) = ops.get(op_idx) else { continue };
                        let op_bytes = op_shares.get(op_idx).copied().unwrap_or(0);
                        let pin_out = if item.pin_superseded {
                            pins_per_item.get_mut(item_idx)
                        } else {
                            None
                        };
                        core.apply_op(
                            op,
                            active_id,
                            frame_offset,
                            frame_len,
                            u32::try_from(op_idx).unwrap_or(u32::MAX),
                            op_bytes,
                            Some(&mut rc),
                            pin_out,
                        );
                    }
                }
            }
            core.next_frame_seq = frame_seq.saturating_add(1);
            let actual_min = core.computed_min_live_segment();
            // Never advance `durable_min_live_segment` beyond what was actually stamped in this
            // fsynced frame OR what is actually live (including unpolled pins) now.
            let durable = stamped_min_live.min(actual_min);
            core.durable_min_live_segment = core.durable_min_live_segment.max(durable);
            core.flushes = core.flushes.saturating_add(1);
            GLOBAL_WAL_FLUSHES.fetch_add(1, Ordering::Relaxed);
            core.frames_written = core.frames_written.saturating_add(1);
            core.bytes_written = core.bytes_written.saturating_add(frame_total);
            if flags & FLAG_RELOCATE_BATCH != 0 {
                core.gc_relocations = core.gc_relocations.saturating_add(1);
            }
        }

        let m = crate::metrics::convo_wal();
        m.flushes.inc();
        m.frames_written.inc();
        m.bytes_written.add(frame_total);
        m.flush_seconds.observe(elapsed);
        if flags & FLAG_RELOCATE_BATCH != 0 {
            m.gc_relocations.inc();
        }
        self.shared.publish_metrics();

        // Immediately unlink any sealed segments strictly below `durable_min_live_segment`.
        self.unlink_dead_segments();
        Ok(pins_per_item)
    }

    /// Preview whether applying `ops` clears the oldest sealed segment(s) completely so we can
    /// stamp the advanced `min_live_segment` watermark directly inside THIS fsynced frame.
    fn preview_min_live_after(
        &self,
        ops: &[WalOp],
        active_id: u64,
        current_min: u64,
        pins_superseded: bool,
    ) -> u64 {
        let core = self.shared.core.read();
        let Some(oldest) = core.segments.get(&current_min) else {
            return current_min;
        };
        if oldest.segment_id >= active_id {
            return current_min;
        }
        // Fast check: only bother computing exact delta when `ops` contains an op that can free
        // records or state in older segments.
        let can_free = ops.iter().any(|op| {
            matches!(
                op,
                WalOp::SetStart { .. }
                    | WalOp::AppendEntries { .. }
                    | WalOp::RemoveGroup { .. }
                    | WalOp::RelocateGroupState { .. }
                    | WalOp::MarkDamaged { .. }
            )
        });
        if !can_free {
            return current_min;
        }
        // Compute remaining `(live_records, live_state_groups)` per segment without double-counting
        // any `(gid, index)` or `gid` across multiple coalesced ops in the same frame.
        let mut rec_delta: HashMap<u64, u64> = HashMap::new();
        let mut st_delta: HashMap<u64, u64> = HashMap::new();
        let mut seen_groups: HashSet<u128> = HashSet::new();
        let mut seen_entries: HashSet<(u128, u64)> = HashSet::new();

        for op in ops {
            match op {
                WalOp::RemoveGroup { gid } => {
                    if let Some(g) = core.groups.get(gid) {
                        if g.state_seg > 0 && g.state_seg < active_id && seen_groups.insert(*gid) {
                            *st_delta.entry(g.state_seg).or_default() += 1;
                        }
                        for (&idx, loc) in &g.entries {
                            if loc.segment_id < active_id && seen_entries.insert((*gid, idx)) {
                                *rec_delta.entry(loc.segment_id).or_default() += 1;
                            }
                        }
                    }
                }
                WalOp::RelocateGroupState { gid, relocate_state, entries, .. } => {
                    if let Some(g) = core.groups.get(gid) {
                        if *relocate_state && g.state_seg > 0 && g.state_seg < active_id && seen_groups.insert(*gid) {
                            *st_delta.entry(g.state_seg).or_default() += 1;
                        }
                        for e in entries {
                            if let Some(loc) = g.entries.get(&e.index)
                                && loc.term == e.term
                                && loc.segment_id < active_id
                                && seen_entries.insert((*gid, e.index))
                            {
                                *rec_delta.entry(loc.segment_id).or_default() += 1;
                            }
                        }
                    }
                }
                WalOp::SetStart { gid, start } if !pins_superseded => {
                    if let Some(g) = core.groups.get(gid) {
                        for (&idx, loc) in &g.entries {
                            if idx <= start.index && loc.segment_id < active_id && seen_entries.insert((*gid, idx)) {
                                *rec_delta.entry(loc.segment_id).or_default() += 1;
                            }
                        }
                    }
                }
                WalOp::AppendEntries { gid, first, .. } if !pins_superseded => {
                    if let Some(g) = core.groups.get(gid) {
                        for (&idx, loc) in g.entries.range(*first..) {
                            if loc.segment_id < active_id && seen_entries.insert((*gid, idx)) {
                                *rec_delta.entry(loc.segment_id).or_default() += 1;
                            }
                        }
                    }
                }
                WalOp::MarkDamaged { gid } => {
                    if let Some(g) = core.groups.get(gid)
                        && g.damaged
                        && g.state_seg > 0
                        && g.state_seg == g.damaged_seg
                        && g.state_seg < active_id
                        && seen_groups.insert(*gid)
                    {
                        *st_delta.entry(g.state_seg).or_default() += 1;
                    }
                }
                _ => {}
            }
        }

        let mut next_min = active_id;
        for seg in core.segments.values() {
            if seg.segment_id == active_id {
                next_min = active_id;
                break;
            }
            let rem_rec = seg.live_records.saturating_sub(rec_delta.get(&seg.segment_id).copied().unwrap_or(0));
            let rem_st = seg.live_state_groups.saturating_sub(st_delta.get(&seg.segment_id).copied().unwrap_or(0));
            if rem_rec > 0 || rem_st > 0 || seg.pinned_records > 0 {
                next_min = seg.segment_id;
                break;
            }
        }
        next_min.max(current_min)
    }

    fn unlink_dead_segments(&mut self) {
        let (watermark, dead): (u64, Vec<(u64, u64)>) = {
            let mut core = self.shared.core.write();
            let watermark = core.durable_min_live_segment;
            let active_id = core.active_segment_id;
            let ids: Vec<u64> = core
                .segments
                .keys()
                .copied()
                .filter(|&id| id < watermark && id < active_id)
                .collect();
            let mut removed = Vec::with_capacity(ids.len());
            for id in ids {
                if let Some(meta) = core.segments.remove(&id) {
                    removed.push((id, meta.size_bytes));
                }
            }
            (watermark, removed)
        };
        // Atomically advance reader cache floor BEFORE unlinking so concurrent readers never
        // re-insert dead segments into `SealedReaderCache`.
        self.shared.readers.advance_min_live(watermark);
        if dead.is_empty() {
            return;
        }
        let mut any_deleted = false;
        let mut deleted_count = 0u64;
        let mut reclaimed_bytes = 0u64;
        for (seg_id, size_bytes) in dead {
            // Evict cached read handle strictly BEFORE AND AFTER unlinking.
            self.shared.readers.evict(seg_id);
            let p = segment_path(&self.shared.segments_dir, seg_id);
            match std::fs::remove_file(&p) {
                Ok(()) => {
                    any_deleted = true;
                    deleted_count = deleted_count.saturating_add(1);
                    reclaimed_bytes = reclaimed_bytes.saturating_add(size_bytes);
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) if is_transient_unlink_error(&e) => {
                    self.pending_unlinks.insert(seg_id);
                }
                Err(e) => {
                    tracing::warn!(segment_id = seg_id, error = %e, "failed to unlink dead WAL segment; queued for retry");
                    self.pending_unlinks.insert(seg_id);
                }
            }
            self.shared.readers.evict(seg_id);
        }
        if any_deleted {
            let _ = sync_dir_checked(&self.shared.segments_dir);
            {
                let mut core = self.shared.core.write();
                core.gc_segments_deleted = core.gc_segments_deleted.saturating_add(deleted_count);
                core.gc_bytes_reclaimed = core.gc_bytes_reclaimed.saturating_add(reclaimed_bytes);
                core.pending_unlinks_count = self.pending_unlinks.len();
            }
            let m = crate::metrics::convo_wal();
            m.gc_segments_deleted.add(deleted_count);
            m.gc_bytes_reclaimed.add(reclaimed_bytes);
            self.shared.publish_metrics();
        } else {
            self.shared.core.write().pending_unlinks_count = self.pending_unlinks.len();
        }
    }

    fn retry_pending_unlinks(&mut self) {
        if self.pending_unlinks.is_empty() {
            return;
        }
        let ids: Vec<u64> = self.pending_unlinks.iter().copied().collect();
        let mut any_deleted = false;
        for seg_id in ids {
            self.shared.readers.evict(seg_id);
            let p = segment_path(&self.shared.segments_dir, seg_id);
            let size = std::fs::metadata(&p).map_or(0, |m| m.len());
            match std::fs::remove_file(&p) {
                Ok(()) => {
                    self.pending_unlinks.remove(&seg_id);
                    any_deleted = true;
                    let mut core = self.shared.core.write();
                    core.gc_segments_deleted = core.gc_segments_deleted.saturating_add(1);
                    core.gc_bytes_reclaimed = core.gc_bytes_reclaimed.saturating_add(size);
                    let m = crate::metrics::convo_wal();
                    m.gc_segments_deleted.inc();
                    m.gc_bytes_reclaimed.add(size);
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    self.pending_unlinks.remove(&seg_id);
                }
                Err(_) => {}
            }
            self.shared.readers.evict(seg_id);
        }
        if any_deleted {
            let _ = sync_dir_checked(&self.shared.segments_dir);
        }
        self.shared.core.write().pending_unlinks_count = self.pending_unlinks.len();
    }

    /// Run sparse-tail copy-forward GC on the oldest sealed segment(s).
    /// When `drain_all` is false (during busy write batches), compacts at most 1 segment per tick
    /// so writes are never starved; when `drain_all` is true (idle or explicit `tick_gc`), drains
    /// all currently qualifying sealed segments.
    fn run_gc_pass(&mut self, drain_all: bool) {
        if self.is_fenced() {
            return;
        }
        self.unlink_dead_segments();
        let max_steps = if drain_all { 256 } else { 1 };
        for _ in 0..max_steps {
            let candidate = self.pick_gc_candidate();
            let Some(seg_id) = candidate else {
                break;
            };
            if let Err(why) = self.relocate_segment(seg_id) {
                self.fence(why);
                break;
            }
            if !drain_all {
                break;
            }
            // Yield back to incoming writes if new commands arrived while draining GC.
            let has_writes = !self.shared.queue.lock().unwrap_or_else(|e| e.into_inner()).cmds.is_empty();
            if has_writes {
                break;
            }
        }
    }

    fn pick_gc_candidate(&self) -> Option<u64> {
        let core = self.shared.core.read();
        let active_id = core.active_segment_id;
        let oldest = core.segments.values().next()?;
        if oldest.segment_id >= active_id || !oldest.sealed || oldest.pinned_records > 0 {
            return None;
        }
        // 1. Dead segment whose durable watermark just needs to advance (e.g. reopened with 0 live records):
        if oldest.live_records == 0 && oldest.live_state_groups == 0 {
            return Some(oldest.segment_id);
        }
        // 2. Metadata-only tail holding no log entries:
        if oldest.live_records == 0 && oldest.live_state_groups > 0 {
            return Some(oldest.segment_id);
        }
        // 3. Sparse-tail threshold on the oldest sealed segment itself using exact on-disk
        //    dead-byte accounting so 100%-live segments of small entries NEVER spin-relocate:
        //    `dead_bytes > 0 && live_disk_bytes <= size_bytes * compact_sparse_percent / 100`.
        let pct = u128::from(self.shared.config.compact_sparse_percent);
        let oldest_live_disk = oldest.live_disk_bytes();
        let is_sparse = oldest.dead_bytes > 0
            && u128::from(oldest_live_disk).saturating_mul(100)
                <= u128::from(oldest.size_bytes).saturating_mul(pct);
        if is_sparse {
            return Some(oldest.segment_id);
        }

        // Compute aggregate sealed-segment utilization to detect head-of-line blocking where a live
        // oldest segment pins dead/compacted/truncated sealed segments behind it.
        let mut sealed_total_bytes = 0u64;
        let mut sealed_live_disk_bytes = 0u64;
        let mut sealed_reclaimable_bytes = 0u64;
        let mut empty_sealed_bytes = 0u64;
        for seg in core.segments.values() {
            if seg.segment_id >= active_id || !seg.sealed {
                continue;
            }
            let live_disk = seg.live_disk_bytes();
            sealed_total_bytes = sealed_total_bytes.saturating_add(seg.size_bytes);
            sealed_live_disk_bytes = sealed_live_disk_bytes.saturating_add(live_disk);
            sealed_reclaimable_bytes =
                sealed_reclaimable_bytes.saturating_add(seg.size_bytes.saturating_sub(live_disk));
            if seg.live_records == 0 && seg.live_state_groups == 0 && seg.pinned_records == 0 {
                empty_sealed_bytes = empty_sealed_bytes.saturating_add(seg.size_bytes);
            }
        }

        // 4. Head-of-line unblocking: relocating `oldest` unlocks completely dead sealed segments
        //    behind it worth at least 2x its copy cost, or aggregate sealed utilization fell below
        //    `compact_sparse_percent`.
        if empty_sealed_bytes > 0
            && (empty_sealed_bytes >= oldest_live_disk.saturating_mul(2)
                || u128::from(sealed_live_disk_bytes).saturating_mul(100)
                    <= u128::from(sealed_total_bytes).saturating_mul(pct))
        {
            return Some(oldest.segment_id);
        }

        // 5. Soft disk target exceeded: aggressively copy-forward `oldest` ONLY when aggregate
        //    sealed space has genuinely dead/reclaimable bytes (>= 10% of sealed total). Stops
        //    cleanly with 0 relocations once all sealed segments are 100% live (`reclaimable == 0`).
        let target = self.shared.config.soft_disk_target_bytes;
        if target > 0 && sealed_reclaimable_bytes > 0 {
            let total_disk: u64 = core.segments.values().fold(0u64, |acc, s| acc.saturating_add(s.size_bytes));
            let has_reclaimable = u128::from(sealed_reclaimable_bytes).saturating_mul(100)
                >= u128::from(sealed_total_bytes).saturating_mul(10);
            if total_disk > target && has_reclaimable {
                return Some(oldest.segment_id);
            }
        }
        None
    }

    fn relocate_segment(&mut self, seg_id: u64) -> Result<(), String> {
        // Collect live groups & entries belonging to `seg_id` using the per-segment `touched_groups`
        // set so GC cost is strictly O(live groups in seg_id).
        struct GroupPlan {
            gid: u128,
            damaged: bool,
            relocate_state: bool,
            start: WirePoint,
            hard_state: Option<WireHardState>,
            proposals: Vec<WireEntry>,
            released: u64,
            health: WireHealth,
            locs: Vec<(u64, EntryLoc)>,
        }

        let plans: Vec<GroupPlan> = {
            let core = self.shared.core.read();
            let Some(seg) = core.segments.get(&seg_id) else {
                return Ok(());
            };
            let mut out = Vec::new();
            for &gid in &seg.touched_groups {
                let Some(g) = core.groups.get(&gid) else { continue };
                let locs: Vec<(u64, EntryLoc)> = g
                    .entries
                    .iter()
                    .filter(|(_, loc)| loc.segment_id == seg_id)
                    .map(|(&idx, &loc)| (idx, loc))
                    .collect();
                let relocate_state = g.state_seg == seg_id;
                if !relocate_state && locs.is_empty() {
                    continue;
                }
                if g.damaged && relocate_state {
                    out.push(GroupPlan {
                        gid,
                        damaged: true,
                        relocate_state: true,
                        start: g.start.into(),
                        hard_state: None,
                        proposals: Vec::new(),
                        released: 0,
                        health: WireHealth::Whole,
                        locs: Vec::new(),
                    });
                    continue;
                }
                let proposals = if relocate_state {
                    g.proposals.values().map(|(w, _, _)| w.clone()).collect()
                } else {
                    Vec::new()
                };
                out.push(GroupPlan {
                    gid,
                    damaged: false,
                    relocate_state,
                    start: g.start.into(),
                    hard_state: g.hard_state.map(WireHardState::from),
                    proposals,
                    released: g.released,
                    health: g.health.into(),
                    locs,
                });
            }
            out
        };

        if plans.is_empty() {
            // Segment already has zero live records & state; emit a lightweight watermark frame so
            // `durable_min_live_segment` advances past `seg_id` and unlinks it.
            let next_min = {
                let core = self.shared.core.read();
                core.computed_min_live_segment()
            };
            if next_min > seg_id {
                self.append_and_commit_ops(&[], FLAG_RELOCATE_BATCH)?;
            }
            return Ok(());
        }

        // Read payloads from `seg_id`, grouping by `frame_offset` so each frame in `seg_id` is
        // read from disk at most once!
        let mut frame_cache: Option<(u64, u64, Vec<WalOp>)> = None;
        let mut batch_ops: Vec<WalOp> = Vec::new();
        let mut batch_bytes: usize = 0;

        for plan in plans {
            if plan.damaged {
                batch_ops.push(WalOp::MarkDamaged { gid: plan.gid });
                batch_bytes = batch_bytes.saturating_add(32);
                continue;
            }
            if plan.locs.is_empty() {
                batch_ops.push(WalOp::RelocateGroupState {
                    gid: plan.gid,
                    start: plan.start,
                    hard_state: plan.hard_state,
                    proposals: plan.proposals,
                    released: plan.released,
                    health: plan.health,
                    relocate_state: plan.relocate_state,
                    entries: Vec::new(),
                });
                batch_bytes = batch_bytes.saturating_add(128);
                if batch_bytes >= RELOCATE_BATCH_TARGET_BYTES {
                    self.append_and_commit_ops(&batch_ops, FLAG_RELOCATE_BATCH)?;
                    batch_ops.clear();
                    batch_bytes = 0;
                }
                continue;
            }

            let mut chunk_entries: Vec<WireEntry> = Vec::new();
            let mut chunk_bytes: usize = 0;
            let mut first_chunk = true;
            for (idx, loc) in plan.locs {
                let entry = self
                    .shared
                    .read_entry(plan.gid, idx, loc.term, &mut frame_cache)
                    .map_err(|e| format!("GC reading entry ({:032x}, {idx}) from segment {seg_id}: {e:?}", plan.gid))?;
                let wire = WireEntry::from_raft(&entry);
                let sz = usize::try_from(wire.approx_bytes()).unwrap_or(usize::MAX);
                if !chunk_entries.is_empty() && chunk_bytes.saturating_add(sz) > RELOCATE_BATCH_TARGET_BYTES {
                    let op = WalOp::RelocateGroupState {
                        gid: plan.gid,
                        start: plan.start,
                        hard_state: if first_chunk { plan.hard_state } else { None },
                        proposals: if first_chunk { plan.proposals.clone() } else { Vec::new() },
                        released: plan.released,
                        health: plan.health,
                        relocate_state: first_chunk && plan.relocate_state,
                        entries: std::mem::take(&mut chunk_entries),
                    };
                    first_chunk = false;
                    batch_ops.push(op);
                    self.append_and_commit_ops(&batch_ops, FLAG_RELOCATE_BATCH)?;
                    batch_ops.clear();
                    batch_bytes = 0;
                    chunk_bytes = 0;
                }
                chunk_bytes = chunk_bytes.saturating_add(sz);
                chunk_entries.push(wire);
            }
            if !chunk_entries.is_empty() || (first_chunk && plan.relocate_state) {
                batch_ops.push(WalOp::RelocateGroupState {
                    gid: plan.gid,
                    start: plan.start,
                    hard_state: if first_chunk { plan.hard_state } else { None },
                    proposals: if first_chunk { plan.proposals } else { Vec::new() },
                    released: plan.released,
                    health: plan.health,
                    relocate_state: first_chunk && plan.relocate_state,
                    entries: chunk_entries,
                });
                batch_bytes = batch_bytes.saturating_add(chunk_bytes);
                if batch_bytes >= RELOCATE_BATCH_TARGET_BYTES {
                    self.append_and_commit_ops(&batch_ops, FLAG_RELOCATE_BATCH)?;
                    batch_ops.clear();
                    batch_bytes = 0;
                }
            }
        }
        if !batch_ops.is_empty() {
            self.append_and_commit_ops(&batch_ops, FLAG_RELOCATE_BATCH)?;
        }
        // Ensure dead segment is unlinked if `durable_min_live_segment` advanced past `seg_id`.
        self.unlink_dead_segments();
        Ok(())
    }
}

struct AcceptedItem {
    op_start: usize,
    op_end: usize,
    pin_superseded: bool,
    ticket: Arc<Ticket>,
}

fn complete_cmd(cmd: WriterCmd, res: Result<(), Fault>) {
    match cmd {
        WriterCmd::Write { ticket, .. }
        | WriterCmd::RemoveGroup { ticket, .. }
        | WriterCmd::MarkDamaged { ticket, .. }
        | WriterCmd::MigrationBatch { ticket, .. }
        | WriterCmd::SyncAllAndDir { ticket }
        | WriterCmd::TickGc { ticket } => ticket.complete(res),
    }
}

// ---------------------------------------------------------------------------
// hyper_durable::LogStore implementation for WalGroupHandle
// ---------------------------------------------------------------------------

impl LogStore for WalGroupHandle {
    type Hold = std::convert::Infallible;

    fn held(&self) -> Option<&Self::Hold> {
        None
    }

    fn release(&mut self, met: &Self::Hold) {
        match *met {}
    }

    fn depth(&self) -> usize {
        PIPELINE_DEPTH
    }

    fn view(&self) -> Result<StoreView, Fault> {
        if self.fenced {
            return Err(Fault::Failed("the log is fenced"));
        }
        Ok(StoreView {
            start: self.visible.start,
            last: self.visible.last,
            hard_state: self.visible.hard_state,
            health: self.visible.health,
        })
    }

    fn bounds(&self) -> Result<(Point, u64), StorageError> {
        Ok((self.visible.start, self.visible.last))
    }

    fn term(&self, index: u64) -> Result<u64, StorageError> {
        if index == self.visible.start.index {
            return Ok(self.visible.start.term);
        }
        if index < self.visible.start.index {
            return Err(StorageError::Compacted);
        }
        if index > self.visible.last {
            return Err(StorageError::Unavailable);
        }
        self.visible.term_of(index).ok_or(StorageError::Unavailable)
    }

    fn entries(
        &self,
        low: u64,
        high: u64,
        max_bytes: u64,
        into: &mut Vec<Entry>,
    ) -> Result<(), StorageError> {
        if low >= high {
            return Ok(());
        }
        if low <= self.visible.start.index {
            return Err(StorageError::Compacted);
        }
        if high > self.visible.last.saturating_add(1) {
            return Err(StorageError::Unavailable);
        }
        let mut total = 0u64;
        let mut frame_cache: Option<(u64, u64, Vec<WalOp>)> = None;
        for idx in low..high {
            let entry = if let Some(kept) = self.visible.kept.get(&idx) {
                Arc::clone(kept)
            } else {
                let expected_term = self.visible.term_of(idx).ok_or(StorageError::Unavailable)?;
                self.shared.read_entry(self.gid, idx, expected_term, &mut frame_cache)?
            };
            let encoded = EntryRef::of(&entry).encoded_bytes();
            total = total.saturating_add(encoded);
            if total > max_bytes && idx > low {
                break;
            }
            into.push((*entry).clone());
        }
        Ok(())
    }

    fn visit(
        &self,
        low: u64,
        high: u64,
        _page: u64,
        visit: &mut dyn FnMut(EntryRef<'_>) -> bool,
    ) -> Result<(), StorageError> {
        if low >= high {
            return Ok(());
        }
        if low <= self.visible.start.index {
            return Err(StorageError::Compacted);
        }
        if high > self.visible.last.saturating_add(1) {
            return Err(StorageError::Unavailable);
        }
        let mut frame_cache: Option<(u64, u64, Vec<WalOp>)> = None;
        for idx in low..high {
            let entry = if let Some(kept) = self.visible.kept.get(&idx) {
                Arc::clone(kept)
            } else {
                let expected_term = self.visible.term_of(idx).ok_or(StorageError::Unavailable)?;
                self.shared.read_entry(self.gid, idx, expected_term, &mut frame_cache)?
            };
            if visit(EntryRef::of(&entry)) {
                break;
            }
        }
        Ok(())
    }

    fn proposals(&self, into: &mut Vec<Entry>) -> Result<(), StorageError> {
        for p in self.visible.proposals.values() {
            into.push(p.clone());
        }
        Ok(())
    }

    fn released(&self) -> Result<u64, StorageError> {
        Ok(self.visible.released)
    }

    fn room(&self) -> bool {
        !self.fenced && !self.shared.closed.load(Ordering::Acquire) && self.pending.len() < MAX_GROUP_INFLIGHT
    }

    fn submit(&mut self, write: &Write<'_>, waker: &Waker) -> Result<(), Fault> {
        if self.fenced {
            return Err(Fault::Failed("the log is fenced"));
        }
        if self.shared.closed.load(Ordering::Acquire) {
            return Err(Fault::Failed("the log is closed"));
        }
        if !self.room() {
            return Err(Fault::Room("the group's write queue"));
        }
        let owned = OwnedWrite::from_ref(write);
        let ticket = Ticket::new(Some(waker.clone()));
        self.shared
            .enqueue(WriterCmd::Write {
                gid: self.gid,
                claim_gen: self.claim_gen,
                write: owned.clone(),
                ticket: Arc::clone(&ticket),
            })
            .map_err(|_| Fault::Failed("the log is closed"))?;
        self.pending.push_back(PendingWrite { write: owned, ticket });
        Ok(())
    }

    fn poll(&mut self) -> Option<Result<(), Fault>> {
        let front = self.pending.front()?;
        let (res, pins) = front.ticket.poll_with_pins()?;
        let done = self.pending.pop_front()?;
        self.shared.release_pins(self.gid, &pins);
        match res {
            Ok(()) => {
                self.visible.apply(&done.write);
                Some(Ok(()))
            }
            Err(fault) => {
                if !fault.changed_nothing() {
                    self.fenced = true;
                }
                Some(Err(fault))
            }
        }
    }

    fn write_now(&mut self, write: &Write<'_>) -> Result<(), Fault> {
        if self.fenced {
            return Err(Fault::Failed("the log is fenced"));
        }
        if self.shared.closed.load(Ordering::Acquire) {
            return Err(Fault::Failed("the log is closed"));
        }
        // Drain any earlier in-flight writes in strict order first.
        while let Some(front) = self.pending.pop_front() {
            let (res, pins) = front.ticket.wait_with_pins();
            self.shared.release_pins(self.gid, &pins);
            match res {
                Ok(()) => self.visible.apply(&front.write),
                Err(fault) => {
                    if !fault.changed_nothing() {
                        self.fenced = true;
                    }
                    return Err(fault);
                }
            }
        }
        // Pre-validate synchronously for immediate feedback before round-trip.
        let owned = OwnedWrite::from_ref(write);
        if let Err(fault) = self.shared.core.read().validate_write(self.gid, &owned) {
            if !fault.changed_nothing() {
                self.fenced = true;
            }
            return Err(fault);
        }
        let ticket = Ticket::new(None);
        self.shared
            .enqueue(WriterCmd::Write {
                gid: self.gid,
                claim_gen: self.claim_gen,
                write: owned.clone(),
                ticket: Arc::clone(&ticket),
            })
            .map_err(|_| Fault::Failed("the log is closed"))?;
        let (res, pins) = ticket.wait_with_pins();
        self.shared.release_pins(self.gid, &pins);
        match res {
            Ok(()) => {
                self.visible.apply(&owned);
                Ok(())
            }
            Err(fault) => {
                if !fault.changed_nothing() {
                    self.fenced = true;
                }
                Err(fault)
            }
        }
    }

    fn keep_after(&mut self, index: u64) {
        self.visible.keep_after(index);
    }

    fn kept_bytes(&self) -> u64 {
        self.visible.kept_bytes
    }
}

// ---------------------------------------------------------------------------
// Comprehensive unit & stress tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicI64;
    use std::task::Wake;

    use hyper_durable::Entries;

    use super::*;

    struct TestClock(Arc<AtomicI64>);

    impl TestClock {
        fn new(start_ms: i64) -> (Self, WallClock) {
            let v = Arc::new(AtomicI64::new(start_ms));
            let c = Arc::clone(&v);
            (Self(v), Arc::new(move || c.load(Ordering::SeqCst)))
        }

        fn advance_ms(&self, delta: i64) {
            self.0.fetch_add(delta, Ordering::SeqCst);
        }
    }

    struct FlagWake(AtomicBool);
    impl Wake for FlagWake {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::SeqCst);
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    fn noop_waker() -> Waker {
        Waker::from(Arc::new(FlagWake(AtomicBool::new(false))))
    }

    fn make_entry(index: u64, term: u64, payload: &[u8]) -> Entry {
        Entry {
            entry_type: EntryType::EntryNormal,
            term,
            index,
            data: payload.to_vec(),
            context: b"ctx".to_vec(),
        }
    }

    fn submit_and_wait(h: &mut WalGroupHandle, write: &Write<'_>) -> anyhow::Result<()> {
        let flag = Arc::new(FlagWake(AtomicBool::new(false)));
        let waker = Waker::from(Arc::clone(&flag));
        h.submit(write, &waker).map_err(|e| anyhow::anyhow!("submit failed: {e}"))?;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(res) = h.poll() {
                res.map_err(|e| anyhow::anyhow!("poll failed: {e}"))?;
                return Ok(());
            }
            anyhow::ensure!(Instant::now() < deadline, "timed out waiting for WAL write");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn rotation_by_size_and_age_persists_across_restart_and_handles_idle_and_oversized() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (clk, clock) = TestClock::new(1_700_000_000_000);
        let cfg = WalConfig {
            rotate_max_bytes: 4096,
            rotate_max_age: Duration::from_secs(5),
            compact_sparse_percent: 15,
            max_open_sealed_readers: 4,
            soft_disk_target_bytes: 0,
            read_cache_bytes: 1 << 20,
            clock,
        };

        // 1. Fresh empty WAL must NOT rotate an idle empty segment even when clock advances past rotate_max_age.
        {
            let wal = ConvoWal::open(dir.path(), cfg.clone())?;
            clk.advance_ms(6_000);
            wal.tick_gc()?;
            let st = wal.stats();
            anyhow::ensure!(st.active_segment_id == 1 && st.rotations_age == 0 && st.rotations_size == 0, "empty segment must never rotate: {st:?}");

            // Write 1 tiny entry -> lands in segment 1 (offset > HEADER_LEN).
            let mut h = wal.claim(1)?;
            let e1 = [make_entry(1, 1, b"first")];
            submit_and_wait(&mut h, &Write { entries: Some(Entries { first: 1, entries: &e1 }), ..Default::default() })?;
            anyhow::ensure!(wal.stats().active_segment_id == 1);
            drop(h);
            wal.shutdown();
        }

        // 2. Restart with clock advanced past `created_at_unix_ms + rotate_max_age`:
        //    persisted `created_at_unix_ms` must trigger an AGE rotation on the very next write!
        clk.advance_ms(6_000);
        {
            let wal = ConvoWal::open(dir.path(), cfg.clone())?;
            let mut h = wal.claim(1)?;
            let e2 = [make_entry(2, 1, b"after-age-restart")];
            submit_and_wait(&mut h, &Write { entries: Some(Entries { first: 2, entries: &e2 }), ..Default::default() })?;
            let st = wal.stats();
            anyhow::ensure!(st.active_segment_id == 2 && st.rotations_age == 1, "must rotate by persisted age across restart: {st:?}");

            // 3. Size rotation: write payloads exceeding 4 KiB -> rotates by size to segment 3+.
            let big = vec![b'x'; 2500];
            let e3 = [make_entry(3, 1, &big)];
            submit_and_wait(&mut h, &Write { entries: Some(Entries { first: 3, entries: &e3 }), ..Default::default() })?;
            let e4 = [make_entry(4, 1, &big)];
            submit_and_wait(&mut h, &Write { entries: Some(Entries { first: 4, entries: &e4 }), ..Default::default() })?;
            let st2 = wal.stats();
            anyhow::ensure!(st2.active_segment_id >= 3 && st2.rotations_size >= 1, "must rotate by size: {st2:?}");

            // 4. Oversized single Write (> rotate_max_bytes = 4096): rotates previous non-empty
            //    segment, writes the 10 KiB entry atomically into a fresh segment, then rotates on next write!
            let seg_before_oversized = st2.active_segment_id;
            let huge = vec![b'Z'; 10_000];
            let e5 = [make_entry(5, 1, &huge)];
            submit_and_wait(&mut h, &Write { entries: Some(Entries { first: 5, entries: &e5 }), ..Default::default() })?;
            let seg_of_oversized = wal.stats().active_segment_id;
            anyhow::ensure!(seg_of_oversized == seg_before_oversized + 1, "oversized write must start in fresh segment");
            let e6 = [make_entry(6, 1, b"after-oversized")];
            submit_and_wait(&mut h, &Write { entries: Some(Entries { first: 6, entries: &e6 }), ..Default::default() })?;
            anyhow::ensure!(wal.stats().active_segment_id == seg_of_oversized + 1, "next write after oversized must rotate");
            drop(h);
            wal.shutdown();
        }

        // 5. Reopen and verify all 6 entries (including the 10 KiB oversized entry) read back intact!
        let wal = ConvoWal::open(dir.path(), cfg)?;
        let h = wal.claim(1)?;
        let mut out = Vec::new();
        h.entries(1, 7, u64::MAX, &mut out).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        anyhow::ensure!(out.len() == 6);
        anyhow::ensure!(out.first().is_some_and(|e| e.data == b"first"));
        anyhow::ensure!(out.get(4).is_some_and(|e| e.data.len() == 10_000 && e.data.iter().all(|&b| b == b'Z')));
        anyhow::ensure!(out.get(5).is_some_and(|e| e.data == b"after-oversized"));
        drop(h);
        wal.shutdown();
        Ok(())
    }

    #[test]
    fn high_volume_1600_groups_and_100_plus_segments_zero_stalls_and_u64_offsets() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (_, clock) = TestClock::new(1_700_000_000_000);
        let cfg = WalConfig {
            rotate_max_bytes: 4096,
            rotate_max_age: Duration::from_secs(86_400),
            compact_sparse_percent: 15,
            max_open_sealed_readers: 8,
            soft_disk_target_bytes: 0,
            read_cache_bytes: 512 * 1024,
            clock,
        };
        let wal = ConvoWal::open(dir.path(), cfg.clone())?;
        let payload = vec![b'A'; 320];
        let total_groups: u128 = 1600;
        for gid in 1..=total_groups {
            let mut h = wal.claim(gid)?;
            let e = [make_entry(1, 1, &payload)];
            h.write_now(&Write {
                entries: Some(Entries { first: 1, entries: &e }),
                hard_state: Some(HardState { term: 1, vote: 1, commit: 1, ..Default::default() }),
                ..Default::default()
            })
            .map_err(|err| anyhow::anyhow!("group {gid} write failed: {err}"))?;
        }
        let st = wal.stats();
        anyhow::ensure!(st.groups == 1600, "all 1600 groups must be live: {st:?}");
        anyhow::ensure!(st.active_segment_id >= 100, "must rotate across 100+ segments: {st:?}");
        anyhow::ensure!(st.open_sealed_readers <= 8, "sealed readers bounded by max_open_sealed_readers: {st:?}");
        wal.shutdown();

        // Reopen and spot-check groups across early, middle, and late segments.
        let wal2 = ConvoWal::open(dir.path(), cfg)?;
        for gid in [1u128, 400, 800, 1200, 1600] {
            let h = wal2.claim(gid)?;
            let view = h.view().map_err(|e| anyhow::anyhow!("{e}"))?;
            anyhow::ensure!(view.last == 1 && view.hard_state.commit == 1);
            let mut entries = Vec::new();
            h.entries(1, 2, u64::MAX, &mut entries).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            anyhow::ensure!(entries.len() == 1 && entries.first().is_some_and(|e| e.data == payload));
        }
        anyhow::ensure!(wal2.stats().open_sealed_readers <= 8);
        wal2.shutdown();

        // Verify u64 offsets > u32::MAX work cleanly without 32-bit truncation in EntryLoc and
        // positioned frame reads/writes (on Unix sparse files avoid allocating 4 GiB on disk).
        let high_offset = u64::from(u32::MAX) + 4096;
        let ops = vec![WalOp::SetHardState {
            gid: 42,
            hard_state: WireHardState { term: 7, vote: 2, commit: 99, held_index: 0, held_term: 0 },
        }];
        let (framed, flen) = encode_frame(1, 1, FLAG_NORMAL, &ops)?;
        let high_loc = EntryLoc {
            segment_id: 1,
            frame_offset: high_offset,
            frame_len: flen,
            op_index: 0,
            entry_index: 0,
            term: 7,
            disk_bytes: u64::try_from(framed.len()).unwrap_or(u64::MAX),
        };
        anyhow::ensure!(high_loc.frame_offset > u64::from(u32::MAX), "EntryLoc must preserve u64 offsets > u32::MAX");
        #[cfg(unix)]
        {
            let sparse_path = dir.path().join("u64-offset.seg");
            {
                let mut f = OpenOptions::new().create(true).truncate(true).write(true).open(&sparse_path)?;
                f.seek(SeekFrom::Start(high_offset))?;
                f.write_all(&framed)?;
                f.sync_data()?;
            }
            let f = File::open(&sparse_path)?;
            let mut read_back = vec![0u8; framed.len()];
            read_exact_at(&f, &mut read_back, high_offset)?;
            let (fh, decoded) = decode_frame_bytes(&read_back)?;
            anyhow::ensure!(fh.frame_len == flen && decoded == ops, "u64 offset > u32::MAX frame must round-trip intact");
            drop(f);
            let _ = std::fs::remove_file(&sparse_path);
        }
        #[cfg(not(unix))]
        {
            let (fh, decoded) = decode_frame_bytes(&framed)?;
            anyhow::ensure!(fh.frame_len == flen && decoded == ops, "frame codec must round-trip intact");
        }
        Ok(())
    }

    #[test]
    fn sparse_tail_copy_forward_gc_reclaims_segments_and_preserves_idle_session_across_restart() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (_, clock) = TestClock::new(1_700_000_000_000);
        let cfg = WalConfig {
            rotate_max_bytes: 4096,
            rotate_max_age: Duration::from_secs(86_400),
            compact_sparse_percent: 15,
            max_open_sealed_readers: 8,
            soft_disk_target_bytes: 0,
            read_cache_bytes: 64 * 1024,
            clock,
        };
        let idle_gid = 1001u128;
        let busy_gid = 2002u128;

        {
            let wal = ConvoWal::open(dir.path(), cfg.clone())?;
            // 1. Write 1 idle session (with entry, hard_state, proposal, released, and Marked health!) in segment 1.
            let mut idle = wal.claim(idle_gid)?;
            let idle_e = [make_entry(1, 1, b"idle-forever-payload")];
            let idle_p = [make_entry(5, 1, b"idle-proposal")];
            idle.write_now(&Write {
                entries: Some(Entries { first: 1, entries: &idle_e }),
                hard_state: Some(HardState { term: 1, vote: 1, commit: 1, ..Default::default() }),
                proposals: &idle_p,
                released: Some(2),
                ..Default::default()
            })
            .map_err(|e| anyhow::anyhow!("{e}"))?;

            // 2. Drive a busy session rotating 20+ segments while compacting its log each step so
            //    old segments become sparse and GC copies the idle session forward and unlinks them!
            let mut busy = wal.claim(busy_gid)?;
            let chunk = vec![b'B'; 3500];
            for idx in 1..=25u64 {
                let e = [make_entry(idx, 2, &chunk)];
                busy.write_now(&Write {
                    entries: Some(Entries { first: idx, entries: &e }),
                    hard_state: Some(HardState { term: 2, vote: 1, commit: idx, ..Default::default() }),
                    ..Default::default()
                })
                .map_err(|err| anyhow::anyhow!("{err}"))?;
                if idx > 1 {
                    busy.write_now(&Write {
                        start: Some(Point { index: idx - 1, term: 2 }),
                        ..Default::default()
                    })
                    .map_err(|err| anyhow::anyhow!("{err}"))?;
                }
            }
            wal.tick_gc()?;
            let st = wal.stats();
            anyhow::ensure!(st.active_segment_id >= 20, "expected >= 20 segments rotated, got {st:?}");
            anyhow::ensure!(st.gc_relocations >= 1, "idle session must have been copy-forward relocated: {st:?}");
            anyhow::ensure!(st.gc_segments_deleted >= 15, "old sparse segments 1..19 must be deleted on disk: {st:?}");
            anyhow::ensure!(st.segments <= 5, "total segments on disk must stay small after GC: {st:?}");
            anyhow::ensure!(st.gc_bytes_reclaimed > 50_000, "real disk bytes must be reclaimed: {st:?}");
            anyhow::ensure!(!segment_path(&dir.path().join("segments"), 1).exists(), "segment 1 must be unlinked on disk");
            drop(idle);
            drop(busy);
            wal.shutdown();
        }

        // 3. Reopen from remaining segments only and verify BOTH idle session and busy session recovered completely!
        let wal = ConvoWal::open(dir.path(), cfg)?;
        let idle = wal.claim(idle_gid)?;
        let iv = idle.view().map_err(|e| anyhow::anyhow!("{e}"))?;
        anyhow::ensure!(iv.last == 1 && iv.hard_state.term == 1 && iv.hard_state.commit == 1);
        anyhow::ensure!(idle.released().map_err(|e| anyhow::anyhow!("{e:?}"))? == 2);
        let mut idle_entries = Vec::new();
        idle.entries(1, 2, u64::MAX, &mut idle_entries).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        anyhow::ensure!(idle_entries.first().is_some_and(|e| e.data == b"idle-forever-payload"));
        let mut idle_props = Vec::new();
        idle.proposals(&mut idle_props).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        anyhow::ensure!(idle_props.len() == 1 && idle_props.first().is_some_and(|p| p.index == 5 && p.data == b"idle-proposal"));

        let busy = wal.claim(busy_gid)?;
        let bv = busy.view().map_err(|e| anyhow::anyhow!("{e}"))?;
        anyhow::ensure!(bv.start == Point { index: 24, term: 2 } && bv.last == 25);
        let mut busy_entries = Vec::new();
        busy.entries(25, 26, u64::MAX, &mut busy_entries).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        anyhow::ensure!(busy_entries.len() == 1 && busy_entries.first().is_some_and(|e| e.data.len() == 3500));
        drop(idle);
        drop(busy);
        wal.shutdown();
        Ok(())
    }

    #[test]
    fn raft_suffix_truncation_across_multiple_sealed_segments_stays_immutable_and_reclaims() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (_, clock) = TestClock::new(1_700_000_000_000);
        let cfg = WalConfig {
            rotate_max_bytes: 4096,
            rotate_max_age: Duration::from_secs(86_400),
            compact_sparse_percent: 15,
            max_open_sealed_readers: 8,
            soft_disk_target_bytes: 0,
            read_cache_bytes: 16 * 1024,
            clock,
        };
        let gid = 77u128;
        let big_t1 = vec![b'1'; 3500];
        let big_t2 = vec![b'2'; 3500];

        {
            let wal = ConvoWal::open(dir.path(), cfg.clone())?;
            let mut h = wal.claim(gid)?;
            // Write 6 large entries in term 1 spanning 6 distinct segments.
            for idx in 1..=6u64 {
                let e = [make_entry(idx, 1, &big_t1)];
                h.write_now(&Write { entries: Some(Entries { first: idx, entries: &e }), ..Default::default() })
                    .map_err(|err| anyhow::anyhow!("{err}"))?;
            }
            let seg_after_t1 = wal.stats().active_segment_id;
            anyhow::ensure!(seg_after_t1 >= 6);
            // Snapshot exact raw bytes of sealed segment 2 to prove immutability.
            let seg2_path = segment_path(&dir.path().join("segments"), 2);
            let seg2_before = std::fs::read(&seg2_path)?;

            // Raft leader conflict: truncate from index 2 onward and replace with term 2 entries!
            let repl = [make_entry(2, 2, &big_t2), make_entry(3, 2, &big_t2)];
            h.write_now(&Write { entries: Some(Entries { first: 2, entries: &repl }), ..Default::default() })
                .map_err(|err| anyhow::anyhow!("{err}"))?;

            // If segment 2 still existed briefly before unlink, it was NEVER mutated in place;
            // and after GC, superseded sealed segments 2..=6 must be reclaimed!
            if seg2_path.exists() {
                let seg2_after = std::fs::read(&seg2_path)?;
                anyhow::ensure!(seg2_before == seg2_after, "sealed segment must remain strictly immutable");
            }
            wal.tick_gc()?;
            let st = wal.stats();
            anyhow::ensure!(st.gc_segments_deleted >= 4, "superseded sealed segments must reclaim after suffix truncation: {st:?}");
            drop(h);
            wal.shutdown();
        }

        // Reopen and verify exact truncated log: [1 (t=1), 2 (t=2), 3 (t=2)] and NO index 4..6!
        let wal = ConvoWal::open(dir.path(), cfg)?;
        let h = wal.claim(gid)?;
        let (start, last) = h.bounds().map_err(|e| anyhow::anyhow!("{e:?}"))?;
        anyhow::ensure!(start == Point::default() && last == 3, "truncated bounds mismatch: start={start:?} last={last}");
        anyhow::ensure!(h.term(1).map_err(|e| anyhow::anyhow!("{e:?}"))? == 1);
        anyhow::ensure!(h.term(2).map_err(|e| anyhow::anyhow!("{e:?}"))? == 2);
        anyhow::ensure!(h.term(3).map_err(|e| anyhow::anyhow!("{e:?}"))? == 2);
        anyhow::ensure!(matches!(h.term(4), Err(StorageError::Unavailable)));
        let mut out = Vec::new();
        h.entries(1, 4, u64::MAX, &mut out).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        anyhow::ensure!(out.len() == 3);
        anyhow::ensure!(out.first().is_some_and(|e| e.term == 1 && e.data == big_t1));
        anyhow::ensure!(out.get(1).is_some_and(|e| e.term == 2 && e.data == big_t2));
        anyhow::ensure!(out.get(2).is_some_and(|e| e.term == 2 && e.data == big_t2));
        drop(h);
        wal.shutdown();
        Ok(())
    }

    #[test]
    fn crash_recovery_matrix_torn_eof_corrupt_sealed_stray_tmp_missing_live_and_mid_gc() -> anyhow::Result<()> {
        let (_, clock) = TestClock::new(1_700_000_000_000);
        let mk_cfg = || WalConfig {
            rotate_max_bytes: 4096,
            rotate_max_age: Duration::from_secs(86_400),
            compact_sparse_percent: 15,
            max_open_sealed_readers: 4,
            soft_disk_target_bytes: 0,
            read_cache_bytes: 64 * 1024,
            clock: Arc::clone(&clock),
        };

        // 1. Torn active EOF tail (header, payload, and CRC) + stray `.seg.tmp` cleanup.
        for kind in ["torn_header", "torn_payload", "torn_crc"] {
            let dir = tempfile::tempdir()?;
            {
                let wal = ConvoWal::open(dir.path(), mk_cfg())?;
                let mut h = wal.claim(1)?;
                let e = [make_entry(1, 1, b"durable-entry")];
                h.write_now(&Write { entries: Some(Entries { first: 1, entries: &e }), ..Default::default() })
                    .map_err(|err| anyhow::anyhow!("{err}"))?;
                drop(h);
                wal.shutdown();
            }
            let segs = dir.path().join("segments");
            let active = segment_path(&segs, 1);
            let orig_len = std::fs::metadata(&active)?.len();
            let tmp_stray = segs.join("wal-00000000000000000002.seg.tmp");
            std::fs::write(&tmp_stray, b"partial tmp file")?;

            // Append simulated torn frame at EOF.
            let fake_ops = vec![WalOp::SetHardState {
                gid: 1,
                hard_state: WireHardState { term: 9, vote: 1, commit: 1, held_index: 0, held_term: 0 },
            }];
            let (mut framed, _) = encode_frame(2, 1, FLAG_NORMAL, &fake_ops)?;
            let mut f = OpenOptions::new().append(true).open(&active)?;
            match kind {
                "torn_header" => f.write_all(framed.get(..12).unwrap_or(&[]))?,
                "torn_payload" => f.write_all(framed.get(..framed.len().saturating_sub(6)).unwrap_or(&[]))?,
                _ => {
                    if let Some(last) = framed.last_mut() {
                        *last ^= 0xFF;
                    }
                    f.write_all(&framed)?;
                }
            }
            drop(f);

            let wal = ConvoWal::open(dir.path(), mk_cfg())?;
            anyhow::ensure!(!tmp_stray.exists(), "stray .seg.tmp must be cleaned up on startup");
            anyhow::ensure!(std::fs::metadata(&active)?.len() == orig_len, "{kind}: torn tail must truncate back to {orig_len}");
            let h = wal.claim(1)?;
            anyhow::ensure!(h.bounds().map_err(|e| anyhow::anyhow!("{e:?}"))?.1 == 1);
            anyhow::ensure!(h.view().map_err(|e| anyhow::anyhow!("{e}"))?.hard_state.term == 0, "{kind}: torn frame must not apply");
            drop(h);
            wal.shutdown();
        }

        // 2. Bit-flip in sealed segment -> MUST fail loudly with WalError::Damaged!
        {
            let dir = tempfile::tempdir()?;
            {
                let wal = ConvoWal::open(dir.path(), mk_cfg())?;
                let mut h = wal.claim(1)?;
                let chunk = vec![b'Q'; 3500];
                for i in 1..=3u64 {
                    let e = [make_entry(i, 1, &chunk)];
                    h.write_now(&Write { entries: Some(Entries { first: i, entries: &e }), ..Default::default() })
                        .map_err(|err| anyhow::anyhow!("{err}"))?;
                }
                drop(h);
                wal.shutdown();
            }
            let seg1 = segment_path(&dir.path().join("segments"), 1);
            let mut raw = std::fs::read(&seg1)?;
            if let Some(byte) = raw.get_mut(100) {
                *byte ^= 0x01;
            }
            std::fs::write(&seg1, raw)?;
            let err = ConvoWal::open(dir.path(), mk_cfg()).err();
            anyhow::ensure!(matches!(err, Some(WalError::Damaged(_))), "bit-flip in sealed segment must fail with Damaged, got {err:?}");
        }

        // 3. Missing live segment inside `[durable_min_live_segment ..= active_id]` -> WalError::Damaged!
        {
            let dir = tempfile::tempdir()?;
            {
                let wal = ConvoWal::open(dir.path(), mk_cfg())?;
                let mut h = wal.claim(1)?;
                let chunk = vec![b'M'; 3500];
                for i in 1..=3u64 {
                    let e = [make_entry(i, 1, &chunk)];
                    h.write_now(&Write { entries: Some(Entries { first: i, entries: &e }), ..Default::default() })
                        .map_err(|err| anyhow::anyhow!("{err}"))?;
                }
                drop(h);
                wal.shutdown();
            }
            std::fs::remove_file(segment_path(&dir.path().join("segments"), 2))?;
            let err = ConvoWal::open(dir.path(), mk_cfg()).err();
            anyhow::ensure!(matches!(err, Some(WalError::Damaged(_))), "missing live segment must fail with Damaged, got {err:?}");
        }

        // 4. Crash mid-GC completion: segment 1 is strictly below `durable_min_live_segment` (simulate
        //    crash before unlink completed by recreating stale segment 1 on disk) -> startup finishes
        //    deleting stale segment 1 cleanly!
        {
            let dir = tempfile::tempdir()?;
            let min_live = {
                let wal = ConvoWal::open(dir.path(), mk_cfg())?;
                let mut h = wal.claim(1)?;
                let chunk = vec![b'G'; 3500];
                for i in 1..=5u64 {
                    let e = [make_entry(i, 1, &chunk)];
                    h.write_now(&Write { entries: Some(Entries { first: i, entries: &e }), ..Default::default() })
                        .map_err(|err| anyhow::anyhow!("{err}"))?;
                    if i > 1 {
                        h.write_now(&Write { start: Some(Point { index: i - 1, term: 1 }), ..Default::default() })
                            .map_err(|err| anyhow::anyhow!("{err}"))?;
                    }
                }
                wal.tick_gc()?;
                let ml = wal.stats().min_live_segment_id;
                anyhow::ensure!(ml > 1, "expected min_live_segment > 1, got {ml}");
                drop(h);
                wal.shutdown();
                ml
            };
            let stale_seg1 = segment_path(&dir.path().join("segments"), 1);
            anyhow::ensure!(!stale_seg1.exists());
            // Plant a leftover pre-GC segment 1 (< durable_min_live_segment) simulating crash before unlink.
            std::fs::write(&stale_seg1, b"stale dead segment left before crash")?;
            let wal = ConvoWal::open(dir.path(), mk_cfg())?;
            anyhow::ensure!(!stale_seg1.exists(), "recovery must finish deleting segments < durable_min_live_segment ({min_live})");
            let h = wal.claim(1)?;
            anyhow::ensure!(h.bounds().map_err(|e| anyhow::anyhow!("{e:?}"))?.1 == 5);
            drop(h);
            wal.shutdown();
        }
        Ok(())
    }

    #[test]
    fn concurrent_readers_racing_gc_unlink_stay_bounded_under_max_open_sealed_readers() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (_, clock) = TestClock::new(1_700_000_000_000);
        let max_readers = 4usize;
        let cfg = WalConfig {
            rotate_max_bytes: 4096,
            rotate_max_age: Duration::from_secs(86_400),
            compact_sparse_percent: 25,
            max_open_sealed_readers: max_readers,
            soft_disk_target_bytes: 16 * 1024,
            read_cache_bytes: 0, // Force every read through SealedReaderCache + disk to stress FD & unlink race!
            clock,
        };
        let wal = ConvoWal::open(dir.path(), cfg)?;
        let reader_gid = 500u128;
        let churn_gid = 600u128;

        // Seed 12 entries across multiple sealed segments for `reader_gid`.
        {
            let mut h = wal.claim(reader_gid)?;
            let p = vec![b'R'; 1500];
            for i in 1..=12u64 {
                let e = [make_entry(i, 1, &p)];
                h.write_now(&Write { entries: Some(Entries { first: i, entries: &e }), ..Default::default() })
                    .map_err(|err| anyhow::anyhow!("{err}"))?;
            }
        }

        let stop = Arc::new(AtomicBool::new(false));
        let reader_err = Arc::new(Mutex::new(None::<String>));
        let mut reader_threads = Vec::new();
        for t in 0..4usize {
            let wal_r = Arc::clone(&wal);
            let stop_r = Arc::clone(&stop);
            let err_r = Arc::clone(&reader_err);
            reader_threads.push(thread::spawn(move || {
                let mut frame_cache = None;
                let mut iter = 0u64;
                while !stop_r.load(Ordering::Acquire) {
                    let idx = (iter % 12) + 1;
                    match wal_r.shared.read_entry(reader_gid, idx, 1, &mut frame_cache) {
                        Ok(e) => {
                            if e.index != idx || e.data.len() != 1500 {
                                *err_r.lock().unwrap_or_else(|e| e.into_inner()) =
                                    Some(format!("thread {t}: corrupted read at idx {idx}"));
                                break;
                            }
                        }
                        Err(e) => {
                            *err_r.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some(format!("thread {t}: read_entry failed at idx {idx}: {e:?}"));
                            break;
                        }
                    }
                    let open = wal_r.stats().open_sealed_readers;
                    if open > max_readers {
                        *err_r.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some(format!("open sealed readers {open} exceeded bound {max_readers}"));
                        break;
                    }
                    iter = iter.saturating_add(1);
                }
            }));
        }

        // Concurrently churn & compact `churn_gid` to force continuous rotations, copy-forward
        // relocations of `reader_gid`, and segment unlinks while readers hammer disk!
        {
            let mut churn = wal.claim(churn_gid)?;
            let p = vec![b'C'; 3500];
            for i in 1..=30u64 {
                let e = [make_entry(i, 1, &p)];
                churn
                    .write_now(&Write { entries: Some(Entries { first: i, entries: &e }), ..Default::default() })
                    .map_err(|err| anyhow::anyhow!("{err}"))?;
                if i > 1 {
                    churn
                        .write_now(&Write { start: Some(Point { index: i - 1, term: 1 }), ..Default::default() })
                        .map_err(|err| anyhow::anyhow!("{err}"))?;
                }
            }
            wal.tick_gc()?;
        }

        stop.store(true, Ordering::Release);
        for t in reader_threads {
            let _ = t.join();
        }
        if let Some(err) = reader_err.lock().unwrap_or_else(|e| e.into_inner()).take() {
            anyhow::bail!("concurrent reader failed: {err}");
        }
        let st = wal.stats();
        anyhow::ensure!(st.open_sealed_readers <= max_readers, "open FDs exceeded cap: {st:?}");
        anyhow::ensure!(st.gc_segments_deleted >= 10, "expected concurrent GC unlinks: {st:?}");
        wal.shutdown();
        anyhow::ensure!(wal.stats().open_sealed_readers == 0, "shutdown must drop all sealed reader handles");
        Ok(())
    }

    #[test]
    fn streaming_recovery_handles_torn_eof_chunk_boundary_corruption_empty_active_and_multi_frame() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (_, clock) = TestClock::new(1_700_000_000_000);
        let cfg = WalConfig {
            rotate_max_bytes: 512 * 1024,
            rotate_max_age: Duration::from_secs(86_400),
            compact_sparse_percent: 15,
            max_open_sealed_readers: 4,
            soft_disk_target_bytes: 0,
            read_cache_bytes: 0,
            clock: Arc::clone(&clock),
        };

        // 1. Write > 100 KiB of multi-frame entries into segment 1 (> 64 KiB recovery scan chunk).
        {
            let wal = ConvoWal::open(dir.path(), cfg.clone())?;
            let mut h = wal.claim(77)?;
            let payload = vec![b'S'; 4096];
            for i in 1..=26u64 {
                let e = [make_entry(i, 1, &payload)];
                h.write_now(&Write { entries: Some(Entries { first: i, entries: &e }), ..Default::default() })
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
            }
            drop(h);
            wal.shutdown();
        }

        // 2. Clean streaming recovery reads back all 26 entries intact.
        {
            let wal = ConvoWal::open(dir.path(), cfg.clone())?;
            let h = wal.claim(77)?;
            let mut out = Vec::new();
            h.entries(1, 27, u64::MAX, &mut out).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            anyhow::ensure!(out.len() == 26, "expected 26 entries after streaming recovery, got {}", out.len());
            drop(h);
            wal.shutdown();
        }

        // 3. Torn EOF tail on active segment is truncated cleanly by single-pass streaming recovery.
        let seg1 = segment_path(&dir.path().join("segments"), 1);
        let clean_len = std::fs::metadata(&seg1)?.len();
        anyhow::ensure!(clean_len > 90 * 1024, "expected >90 KiB active segment, got {clean_len}");
        {
            let mut f = OpenOptions::new().append(true).open(&seg1)?;
            f.write_all(b"KWF1torn-partial-tail")?;
            f.sync_all()?;
        }
        {
            let wal = ConvoWal::open(dir.path(), cfg.clone())?;
            let repaired_len = std::fs::metadata(&seg1)?.len();
            anyhow::ensure!(repaired_len == clean_len, "torn EOF tail must truncate back to {clean_len}, got {repaired_len}");
            let h = wal.claim(77)?;
            let mut out = Vec::new();
            h.entries(1, 27, u64::MAX, &mut out).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            anyhow::ensure!(out.len() == 26);
            drop(h);
            wal.shutdown();
        }

        // 4. Mid-segment header corruption at frame 1 with valid frames > 64 KiB later MUST be
        //    detected across chunk boundaries as WalError::Damaged (never silently truncated!).
        let backup = std::fs::read(&seg1)?;
        {
            let mut corrupted = backup.clone();
            // Flip magic/bytes at offset 64 (start of frame 1) AND corrupt > 66 KiB after offset 64
            // so the next valid frame lives in the SECOND 64 KiB sliding-window chunk!
            for b in corrupted.iter_mut().skip(64).take(68 * 1024) {
                *b ^= 0xFF;
            }
            std::fs::write(&seg1, &corrupted)?;
            let err = ConvoWal::open(dir.path(), cfg.clone());
            anyhow::ensure!(
                matches!(err, Err(WalError::Damaged(_))),
                "mid-segment corruption with valid frame >64 KiB later must fail as Damaged: {err:?}"
            );
            std::fs::write(&seg1, &backup)?;
        }

        // 5. Empty active segment after clean rotation recovers durable watermark via streaming
        //    `scan_sealed_watermark` on the sealed predecessor.
        let seg2 = segment_path(&dir.path().join("segments"), 2);
        {
            let wal = ConvoWal::open(dir.path(), cfg.clone())?;
            let wal_id = wal.shared.core.read().wal_id;
            let next_seq = wal.shared.core.read().next_frame_seq;
            wal.shutdown();
            let hdr2 = SegmentHeader {
                version: SEGMENT_VERSION,
                flags: 0,
                wal_id,
                segment_id: 2,
                prev_segment_id: 1,
                created_at_unix_ms: 1_700_000_000_000,
                created_seq: next_seq.saturating_sub(1),
            };
            let _ = create_segment_file(&dir.path().join("segments"), hdr2)?;
        }
        {
            let wal = ConvoWal::open(dir.path(), cfg)?;
            let st = wal.stats();
            anyhow::ensure!(st.active_segment_id == 2 && st.min_live_segment_id == 1, "empty active segment must recover watermark 1: {st:?}");
            let h = wal.claim(77)?;
            let mut out = Vec::new();
            h.entries(1, 27, u64::MAX, &mut out).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            anyhow::ensure!(out.len() == 26);
            drop(h);
            wal.shutdown();
        }
        let _ = seg2;
        Ok(())
    }

    #[test]
    fn gc_zero_relocation_spin_on_100_percent_live_small_entries() -> anyhow::Result<()> {
        for soft_target in [0u64, 64 * 1024] {
            let dir = tempfile::tempdir()?;
            let (_, clock) = TestClock::new(1_700_000_000_000);
            let cfg = WalConfig {
                rotate_max_bytes: 4096,
                rotate_max_age: Duration::from_secs(86_400),
                compact_sparse_percent: 25,
                max_open_sealed_readers: 8,
                soft_disk_target_bytes: soft_target,
                read_cache_bytes: 0,
                clock,
            };
            let total_entries = 1200u64;
            {
                let wal = ConvoWal::open(dir.path(), cfg.clone())?;
                let mut h = wal.claim(1)?;
                for i in 1..=total_entries {
                    let e = [make_entry(i, 1, b"tiny-16b-entry!")];
                    h.write_now(&Write { entries: Some(Entries { first: i, entries: &e }), ..Default::default() })
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                }
                let st_before = wal.stats();
                anyhow::ensure!(
                    st_before.segments >= 10 && st_before.total_bytes > 64 * 1024,
                    "expected >=10 sealed segments exceeding 64 KiB (soft_target={soft_target}): {st_before:?}"
                );
                let bytes_written_before = st_before.bytes_written;
                for _ in 0..5 {
                    wal.tick_gc()?;
                }
                let st_after = wal.stats();
                anyhow::ensure!(
                    st_after.gc_relocations == 0
                        && st_after.gc_segments_deleted == 0
                        && st_after.bytes_written == bytes_written_before,
                    "100%-live small-entry segments must perform ZERO GC relocations (soft_target={soft_target}): before={st_before:?} after={st_after:?}"
                );
                drop(h);
                wal.shutdown();
            }

            // Reopen from disk and verify recovered dead_bytes accounting STILL performs 0 relocations,
            // then compact 95% of entries and verify GC DOES reclaim dead segments cleanly.
            {
                let wal = ConvoWal::open(dir.path(), cfg)?;
                for _ in 0..3 {
                    wal.tick_gc()?;
                }
                let st_reopen = wal.stats();
                anyhow::ensure!(
                    st_reopen.gc_relocations == 0 && st_reopen.bytes_written == 0,
                    "recovered 100%-live small-entry segments must perform ZERO relocations (soft_target={soft_target}): {st_reopen:?}"
                );
                let mut h = wal.claim(1)?;
                h.write_now(&Write {
                    start: Some(Point { index: total_entries - 10, term: 1 }),
                    ..Default::default()
                })
                .map_err(|e| anyhow::anyhow!("{e}"))?;
                wal.tick_gc()?;
                let st_reclaimed = wal.stats();
                anyhow::ensure!(
                    st_reclaimed.gc_segments_deleted >= 5,
                    "compacted segments must reclaim cleanly (soft_target={soft_target}): {st_reclaimed:?}"
                );
                drop(h);
                wal.shutdown();
            }
        }
        Ok(())
    }

    #[test]
    fn unpolled_compaction_and_suffix_truncation_preserve_pre_poll_reads_and_block_gc_unlink() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (_, clock) = TestClock::new(1_700_000_000_000);
        let cfg = WalConfig {
            rotate_max_bytes: 4096,
            rotate_max_age: Duration::from_secs(86_400),
            compact_sparse_percent: 50,
            max_open_sealed_readers: 8,
            soft_disk_target_bytes: 0,
            read_cache_bytes: 0, // Force reads from disk so core/segment pinning is exercised directly!
            clock,
        };
        let wal = ConvoWal::open(dir.path(), cfg)?;
        let mut h = wal.claim(88)?;
        let waker = noop_waker();

        // Write 12 entries across multiple sealed segments so segment 1 is sealed.
        for i in 1..=12u64 {
            let payload = format!("t1-entry-{i:04}-{}", "A".repeat(900));
            let e = [make_entry(i, 1, payload.as_bytes())];
            h.write_now(&Write { entries: Some(Entries { first: i, entries: &e }), ..Default::default() })
                .map_err(|e| anyhow::anyhow!("{e}"))?;
        }
        let seg1_path = segment_path(&dir.path().join("segments"), 1);
        anyhow::ensure!(wal.stats().segments >= 3 && seg1_path.exists());

        // 1. Submit compaction (start=8, dropping all entries in segment 1) WITHOUT calling `poll()`.
        h.submit(&Write { start: Some(Point { index: 8, term: 1 }), ..Default::default() }, &waker)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        // Use `tick_gc()` as a writer-thread flush barrier AND active GC attempt while write is unpolled!
        wal.tick_gc()?;
        anyhow::ensure!(seg1_path.exists(), "GC must NOT unlink segment 1 while compaction write is unpolled");

        // Pre-poll `entries()` and `visit()` MUST still return entries 1..=12 at term 1 cleanly!
        let mut read_entries = Vec::new();
        h.entries(1, 13, u64::MAX, &mut read_entries).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        anyhow::ensure!(read_entries.len() == 12 && read_entries.first().is_some_and(|e| e.term == 1 && e.index == 1));
        let mut visited_count = 0usize;
        h.visit(1, 13, u64::MAX, &mut |er| {
            assert_eq!(er.term, 1);
            visited_count += 1;
            false
        })
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        anyhow::ensure!(visited_count == 12);

        // 2. Submit suffix truncation replacing 10..=12 with term 2 WITHOUT calling `poll()`.
        let e_t2 = [make_entry(10, 2, b"t2-replacement-10"), make_entry(11, 2, b"t2-replacement-11")];
        h.submit(&Write { entries: Some(Entries { first: 10, entries: &e_t2 }), ..Default::default() }, &waker)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        wal.tick_gc()?;

        // Still unpolled: entries 1..=12 MUST STILL read back as term 1!
        let mut read_before_poll2 = Vec::new();
        h.entries(10, 13, u64::MAX, &mut read_before_poll2).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        anyhow::ensure!(
            read_before_poll2.len() == 3 && read_before_poll2.iter().all(|e| e.term == 1),
            "unpolled suffix truncation must preserve pre-poll term-1 reads: {read_before_poll2:?}"
        );
        let mut visited_t1 = Vec::new();
        h.visit(10, 13, u64::MAX, &mut |er| {
            visited_t1.push((er.index, er.term));
            false
        })
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        anyhow::ensure!(visited_t1 == vec![(10, 1), (11, 1), (12, 1)]);

        // 3. Poll write #1 (compaction): now start=8 is visible, while suffix truncation is STILL unpolled!
        anyhow::ensure!(matches!(h.poll(), Some(Ok(()))));
        anyhow::ensure!(matches!(h.entries(1, 2, u64::MAX, &mut Vec::new()), Err(StorageError::Compacted)));
        let mut mid_read = Vec::new();
        h.entries(10, 13, u64::MAX, &mut mid_read).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        anyhow::ensure!(mid_read.len() == 3 && mid_read.iter().all(|e| e.term == 1));

        // 4. Poll write #2 (suffix truncation): now term-2 entries are visible AND GC reclaims segment 1!
        anyhow::ensure!(matches!(h.poll(), Some(Ok(()))));
        let mut final_read = Vec::new();
        h.entries(9, 12, u64::MAX, &mut final_read).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        anyhow::ensure!(
            final_read.len() == 3
                && final_read.first().is_some_and(|e| e.index == 9 && e.term == 1)
                && final_read.get(1).is_some_and(|e| e.index == 10 && e.term == 2 && e.data == b"t2-replacement-10")
                && final_read.get(2).is_some_and(|e| e.index == 11 && e.term == 2 && e.data == b"t2-replacement-11")
        );
        wal.tick_gc()?;
        anyhow::ensure!(!seg1_path.exists(), "segment 1 must reclaim cleanly once unpolled pins are released");
        drop(h);
        wal.shutdown();
        Ok(())
    }

    #[test]
    fn cross_batch_refusal_fences_handle_and_never_persists_later_writes() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (_, clock) = TestClock::new(1_700_000_000_000);
        let cfg = WalConfig {
            rotate_max_bytes: 64 * 1024,
            rotate_max_age: Duration::from_secs(86_400),
            compact_sparse_percent: 15,
            max_open_sealed_readers: 4,
            soft_disk_target_bytes: 0,
            read_cache_bytes: 0,
            clock,
        };
        let wal = ConvoWal::open(dir.path(), cfg.clone())?;
        let waker = noop_waker();

        {
            let mut h = wal.claim(55)?;
            let e1 = [make_entry(1, 1, b"entry-1")];
            h.write_now(&Write { entries: Some(Entries { first: 1, entries: &e1 }), ..Default::default() })
                .map_err(|e| anyhow::anyhow!("{e}"))?;

            // Batch 1: submit invalid Write #1 (gap: first=5 after last=1) and flush on writer thread
            // WITHOUT calling `poll()`!
            let e_gap = [make_entry(5, 1, b"gap-entry")];
            h.submit(&Write { entries: Some(Entries { first: 5, entries: &e_gap }), ..Default::default() }, &waker)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            wal.tick_gc()?; // Force Batch 1 to complete completely before Batch 2!

            // Batch 2: submit valid Write #2 (first=2) BEFORE polling Write #1's failure.
            let e2 = [make_entry(2, 1, b"must-not-persist")];
            h.submit(&Write { entries: Some(Entries { first: 2, entries: &e2 }), ..Default::default() }, &waker)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            wal.tick_gc()?; // Force Batch 2 to complete on writer thread!

            let r1 = h.poll();
            let r2 = h.poll();
            anyhow::ensure!(matches!(r1, Some(Err(Fault::Failed(_)))), "Write #1 must return Fault::Failed, got {r1:?}");
            anyhow::ensure!(
                matches!(r2, Some(Err(Fault::Failed(_)))),
                "Write #2 in Batch 2 behind Fault::Failed must return Fault::Failed (never Ok or Behind), got {r2:?}"
            );
            anyhow::ensure!(h.view().is_err(), "handle must be fenced after Fault::Failed");
        }

        // Re-claim on same WAL AND reopen from disk: prove Write #2 was NEVER persisted to disk,
        // and a newly claimed handle can write index 2 cleanly!
        {
            let mut h2 = wal.claim(55)?;
            let v = h2.view().map_err(|e| anyhow::anyhow!("{e}"))?;
            anyhow::ensure!(v.last == 1, "Write #2 must NOT have been persisted: {v:?}");
            let e2 = [make_entry(2, 1, b"entry-2-fresh-claim")];
            h2.write_now(&Write { entries: Some(Entries { first: 2, entries: &e2 }), ..Default::default() })
                .map_err(|e| anyhow::anyhow!("{e}"))?;
        }
        wal.shutdown();

        let wal2 = ConvoWal::open(dir.path(), cfg)?;
        let h3 = wal2.claim(55)?;
        let mut out = Vec::new();
        h3.entries(1, 3, u64::MAX, &mut out).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        anyhow::ensure!(
            out.len() == 2
                && out.first().is_some_and(|e| e.data == b"entry-1")
                && out.get(1).is_some_and(|e| e.data == b"entry-2-fresh-claim"),
            "unexpected entries after reopen: {out:?}"
        );
        drop(h3);
        wal2.shutdown();
        Ok(())
    }

    #[test]
    fn sealed_reader_cache_enforces_min_live_active_and_read_entry_retries_transient_unlink() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let segments_dir = dir.path().join("segments");
        std::fs::create_dir_all(&segments_dir)?;
        let wal_id = new_wal_id();
        for seg_id in 1..=4u64 {
            let hdr = SegmentHeader {
                version: SEGMENT_VERSION,
                flags: 0,
                wal_id,
                segment_id: seg_id,
                prev_segment_id: seg_id.saturating_sub(1),
                created_at_unix_ms: 1_700_000_000_000,
                created_seq: seg_id.saturating_sub(1),
            };
            let _ = create_segment_file(&segments_dir, hdr)?;
        }

        // 1. Verify SealedReaderCache enforces min_live_segment and active_segment_id atomically.
        let cache = SealedReaderCache::new(segments_dir, 4, 1, 3);
        let _ = cache.get_or_open(3)?;
        anyhow::ensure!(cache.active_reader_id() == Some(3) && cache.open_sealed_count() == 0);

        // Rotating 3 -> 4 must clear active_reader(3) and route subsequent reads of 3 to `sealed`.
        cache.on_rotate(3, 4);
        anyhow::ensure!(cache.active_reader_id().is_none());
        let _ = cache.get_or_open(3)?;
        anyhow::ensure!(
            cache.active_reader_id().is_none() && cache.open_sealed_count() == 1,
            "newly sealed segment 3 must NEVER land in active_reader"
        );

        // Advancing min_live to 3 must reject segment 2 with NotFound without caching it.
        cache.advance_min_live(3);
        let res = cache.get_or_open(2);
        anyhow::ensure!(
            matches!(res, Err(ref e) if e.kind() == io::ErrorKind::NotFound),
            "segment < min_live must be rejected with NotFound: {res:?}"
        );
        anyhow::ensure!(cache.open_sealed_count() == 1, "dead segment 2 must NOT be inserted into cache");

        // 2. Verify `read_entry_with` retries transient unlink errors (`PermissionDenied`) cleanly
        //    and fails cleanly if the error persists beyond MAX_READ_RETRIES.
        let dir2 = tempfile::tempdir()?;
        let (_, clock) = TestClock::new(1_700_000_000_000);
        let cfg = WalConfig {
            rotate_max_bytes: 64 * 1024,
            rotate_max_age: Duration::from_secs(86_400),
            compact_sparse_percent: 15,
            max_open_sealed_readers: 4,
            soft_disk_target_bytes: 0,
            read_cache_bytes: 0,
            clock,
        };
        let wal = ConvoWal::open(dir2.path(), cfg)?;
        let mut h = wal.claim(99)?;
        let e1 = [make_entry(1, 1, b"retry-target")];
        h.write_now(&Write { entries: Some(Entries { first: 1, entries: &e1 }), ..Default::default() })
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        let mut attempts = 0usize;
        let mut frame_cache = None;
        let entry = wal
            .shared
            .read_entry_with(99, 1, 1, &mut frame_cache, |seg_id, off, len| {
                attempts += 1;
                if attempts <= 3 {
                    return Err(WalError::Io(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "simulated Windows unlink sharing violation",
                    )));
                }
                wal.shared.read_frame_at(seg_id, off, len)
            })
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        anyhow::ensure!(attempts == 4 && entry.data == b"retry-target", "expected 3 retries then success, got attempts={attempts}");

        // Persistent PermissionDenied must fail cleanly after MAX_READ_RETRIES.
        let mut fail_attempts = 0usize;
        let mut frame_cache2 = None;
        let err = wal.shared.read_entry_with(99, 1, 1, &mut frame_cache2, |_, _, _| {
            fail_attempts += 1;
            Err(WalError::Io(io::Error::new(io::ErrorKind::PermissionDenied, "persistent denial")))
        });
        anyhow::ensure!(
            fail_attempts == MAX_READ_RETRIES && matches!(err, Err(StorageError::Other(_))),
            "persistent transient error must fail cleanly after {MAX_READ_RETRIES} retries: attempts={fail_attempts}, err={err:?}"
        );
        drop(h);
        wal.shutdown();
        Ok(())
    }

    #[test]
    fn backward_clock_monotonic_rotation_oversized_write_isolation_and_claimed_remove_guard() -> anyhow::Result<()> {
        // 1. Item #8: Backward wall-clock jump still triggers age rotation via monotonic Instant.
        {
            let dir = tempfile::tempdir()?;
            let (clk, clock) = TestClock::new(1_700_000_000_000);
            let cfg = WalConfig {
                rotate_max_bytes: 64 * 1024,
                rotate_max_age: Duration::from_millis(25),
                compact_sparse_percent: 15,
                max_open_sealed_readers: 4,
                soft_disk_target_bytes: 0,
                read_cache_bytes: 0,
                clock,
            };
            let wal = ConvoWal::open(dir.path(), cfg)?;
            let mut h = wal.claim(1)?;
            let e1 = [make_entry(1, 1, b"before-jump")];
            h.write_now(&Write { entries: Some(Entries { first: 1, entries: &e1 }), ..Default::default() })
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            // Jump wall clock backward by 1 hour!
            clk.advance_ms(-3_600_000);
            thread::sleep(Duration::from_millis(40));
            let e2 = [make_entry(2, 1, b"after-monotonic-age")];
            h.write_now(&Write { entries: Some(Entries { first: 2, entries: &e2 }), ..Default::default() })
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let st = wal.stats();
            anyhow::ensure!(
                st.active_segment_id >= 2 && st.rotations_age >= 1,
                "monotonic active_opened_at must rotate despite backward wall-clock jump: {st:?}"
            );
            drop(h);
            wal.shutdown();
        }

        // 2. Item #10 + Item #12: Oversized single write fails ONLY the offending group without
        //    fencing sibling groups, and `remove_group` rejects actively claimed groups.
        {
            let dir = tempfile::tempdir()?;
            let (_, clock) = TestClock::new(1_700_000_000_000);
            let cfg = WalConfig {
                rotate_max_bytes: 64 * 1024,
                rotate_max_age: Duration::from_secs(86_400),
                compact_sparse_percent: 15,
                max_open_sealed_readers: 4,
                soft_disk_target_bytes: 0,
                read_cache_bytes: 0,
                clock,
            };
            let wal = ConvoWal::open_with_max_frame_payload(dir.path(), cfg, 2048)?;
            let mut h_bad = wal.claim(10)?;
            let mut h_good = wal.claim(20)?;
            let waker = noop_waker();

            let huge_payload = vec![b'X'; 4096];
            let e_bad = [make_entry(1, 1, &huge_payload)];
            let e_good = [make_entry(1, 1, b"healthy-sibling")];
            h_bad
                .submit(&Write { entries: Some(Entries { first: 1, entries: &e_bad }), ..Default::default() }, &waker)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            h_good
                .submit(&Write { entries: Some(Entries { first: 1, entries: &e_good }), ..Default::default() }, &waker)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            wal.tick_gc()?;

            let r_bad = h_bad.poll();
            let r_good = h_good.poll();
            anyhow::ensure!(
                matches!(r_bad, Some(Err(Fault::Failed("write exceeds maximum WAL frame size")))),
                "oversized write must fail offending group with Fault::Failed, got {r_bad:?}"
            );
            anyhow::ensure!(
                matches!(r_good, Some(Ok(()))),
                "sibling group in same batch must commit cleanly, got {r_good:?}"
            );
            anyhow::ensure!(wal.shared.core.read().fenced.is_none(), "shared WAL must NOT be fenced by single-group oversized write");

            // Item #12: `remove_group` MUST reject while claimed and succeed after handle drop.
            let rem_claimed = wal.remove_group(20);
            anyhow::ensure!(
                matches!(rem_claimed, Err(WalError::Claimed(20))),
                "remove_group must reject claimed group 20, got {rem_claimed:?}"
            );
            drop(h_bad);
            drop(h_good);
            wal.remove_group(20)?;
            anyhow::ensure!(!wal.shared.core.read().groups.contains_key(&20));
            wal.shutdown();
        }
        Ok(())
    }

    #[test]
    fn k0_global_flushes_advances_on_durable_wal_writes_and_rotations() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (_, clock) = TestClock::new(1_700_000_000_000);
        let cfg = WalConfig {
            rotate_max_bytes: MIN_ROTATE_MAX_BYTES,
            rotate_max_age: Duration::from_secs(86_400),
            compact_sparse_percent: 15,
            max_open_sealed_readers: 4,
            soft_disk_target_bytes: 0,
            read_cache_bytes: 0,
            clock,
        };
        let before = global_flushes();
        let wal = ConvoWal::open(dir.path(), cfg)?;
        let mut h = wal.claim(77)?;
        let waker = noop_waker();
        let payload = vec![b'A'; 3000];
        for idx in 1..=3u64 {
            let e = [make_entry(idx, 1, &payload)];
            h.submit(&Write { entries: Some(Entries { first: idx, entries: &e }), ..Default::default() }, &waker)
                .map_err(|err| anyhow::anyhow!("{err}"))?;
            wal.tick_gc()?;
            anyhow::ensure!(matches!(h.poll(), Some(Ok(()))));
        }
        let stats = wal.stats();
        let delta = global_flushes().saturating_sub(before);
        anyhow::ensure!(
            delta >= stats.flushes && stats.flushes >= 4,
            "expected global_flushes delta ({delta}) >= wal flushes ({}) including rotation seal",
            stats.flushes
        );
        drop(h);
        wal.shutdown();
        Ok(())
    }
}
