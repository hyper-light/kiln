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
use std::io::{self, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::Waker;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hyper_durable::{EntryRef, Fault, Health, LogStore, Point, StoreView, Write};
use hyper_raft::StorageError;
use hyper_raft::proto::{Entry, EntryType, HardState};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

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

    fn encoded_bytes(&self) -> u64 {
        let n = hyper_raft::wire::ENTRY_FIXED_BYTES
            .saturating_add(self.context.len())
            .saturating_add(self.data.len());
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

fn decode_frame_bytes(raw: &[u8]) -> Result<(FrameHeader, Vec<WalOp>), WalError> {
    let hdr = FrameHeader::decode(raw)?;
    let total = usize::try_from(hdr.total_len())
        .map_err(|_| WalError::Damaged("frame length exceeds platform usize".to_owned()))?;
    if raw.len() < total {
        return Err(WalError::Damaged("truncated KWF1 frame payload".to_owned()));
    }
    let payload_start = usize::try_from(FRAME_HEADER_LEN).unwrap_or(32);
    let payload_end = payload_start
        .checked_add(usize::try_from(hdr.frame_len).map_err(|_| WalError::Damaged("frame_len overflow".to_owned()))?)
        .ok_or_else(|| WalError::Damaged("frame payload end overflow".to_owned()))?;
    let payload = raw
        .get(payload_start..payload_end)
        .ok_or_else(|| WalError::Damaged("missing KWF1 frame payload".to_owned()))?;
    let expected_crc = read_u32_le(raw, payload_end)?;
    let actual_crc = crc32fast::hash(payload);
    if actual_crc != expected_crc {
        return Err(WalError::Damaged(format!(
            "KWF1 payload CRC mismatch at frame_seq {} (expected {expected_crc:#010x}, got {actual_crc:#010x})",
            hdr.frame_seq
        )));
    }
    let ops: Vec<WalOp> = postcard::from_bytes(payload)
        .map_err(|e| WalError::Damaged(format!("decoding KWF1 postcard payload at frame_seq {}: {e}", hdr.frame_seq)))?;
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
    active_reader: Option<(u64, Arc<File>)>,
    sealed: VecDeque<(u64, Arc<File>)>,
}

struct SealedReaderCache {
    segments_dir: PathBuf,
    inner: Mutex<SealedReaderCacheInner>,
}

impl SealedReaderCache {
    fn new(segments_dir: PathBuf, max_open: usize) -> Self {
        Self {
            segments_dir,
            inner: Mutex::new(SealedReaderCacheInner {
                max_open: max_open.max(1),
                active_reader: None,
                sealed: VecDeque::new(),
            }),
        }
    }

    fn get_or_open(&self, seg_id: u64, active_id: u64) -> io::Result<Arc<File>> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if seg_id == active_id {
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

    fn on_rotate(&self, sealed_id: u64) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((cur_id, _)) = &g.active_reader
            && *cur_id == sealed_id
        {
            g.active_reader = None;
        }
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
    approx_bytes: u64,
    encoded_bytes: u64,
}

#[derive(Debug, Clone)]
struct SegmentMeta {
    segment_id: u64,
    size_bytes: u64,
    live_bytes: u64,
    live_records: u64,
    live_state_groups: u64,
    sealed: bool,
    touched_groups: BTreeSet<u128>,
}

#[derive(Debug, Clone)]
struct GroupIndex {
    start: Point,
    start_seg: u64,
    entries: BTreeMap<u64, EntryLoc>,
    hard_state: Option<HardState>,
    hard_state_seg: u64,
    proposals: BTreeMap<u64, (WireEntry, u64)>,
    released: u64,
    released_seg: u64,
    health: Health,
    health_seg: u64,
    damaged: bool,
    damaged_seg: u64,
    /// Current oldest segment holding any live metadata of this group (`0` = none).
    state_seg: u64,
    state_bytes: u64,
}

impl Default for GroupIndex {
    fn default() -> Self {
        Self {
            start: Point::default(),
            start_seg: 0,
            entries: BTreeMap::new(),
            hard_state: None,
            hard_state_seg: 0,
            proposals: BTreeMap::new(),
            released: 0,
            released_seg: 0,
            health: Health::Whole,
            health_seg: 0,
            damaged: false,
            damaged_seg: 0,
            state_seg: 0,
            state_bytes: 0,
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
        for &(_, pseg) in self.proposals.values() {
            if pseg > 0 && (min_seg == 0 || pseg < min_seg) {
                min_seg = pseg;
            }
        }
        min_seg
    }

    fn compute_state_bytes(&self) -> u64 {
        if self.min_meta_seg() == 0 {
            return 0;
        }
        let prop_bytes = self
            .proposals
            .values()
            .fold(0u64, |acc, (p, _)| acc.saturating_add(p.approx_bytes()));
        64u64.saturating_add(prop_bytes)
    }

    fn resolve_health(&mut self) {
        if let Health::Marked(mark) = self.health
            && (self.last() >= mark.index || self.last_term() > mark.term)
        {
            self.health = Health::Whole;
            self.health_seg = 0;
        }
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
            .filter_map(|(&idx, (w, _))| w.to_raft().ok().map(|e| (idx, e)))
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
            .find(|s| s.live_records > 0 || s.live_state_groups > 0 || s.segment_id == self.active_segment_id)
            .map_or(self.active_segment_id, |s| s.segment_id)
    }

    fn refresh_group_state_seg(&mut self, gid: u128) {
        let (old_seg, old_bytes, new_seg, new_bytes) = {
            let Some(g) = self.groups.get_mut(&gid) else { return };
            let old_seg = g.state_seg;
            let old_bytes = g.state_bytes;
            let new_seg = g.min_meta_seg();
            let new_bytes = g.compute_state_bytes();
            g.state_seg = new_seg;
            g.state_bytes = new_bytes;
            (old_seg, old_bytes, new_seg, new_bytes)
        };
        if old_seg == new_seg && old_bytes == new_bytes {
            return;
        }
        if old_seg > 0
            && let Some(seg) = self.segments.get_mut(&old_seg)
        {
            seg.live_state_groups = seg.live_state_groups.saturating_sub(1);
            seg.live_bytes = seg.live_bytes.saturating_sub(old_bytes);
        }
        if new_seg > 0
            && let Some(seg) = self.segments.get_mut(&new_seg)
        {
            seg.live_state_groups = seg.live_state_groups.saturating_add(1);
            seg.live_bytes = seg.live_bytes.saturating_add(new_bytes);
            seg.touched_groups.insert(gid);
        }
    }

    fn dec_entry_loc(&mut self, loc: EntryLoc) {
        if let Some(seg) = self.segments.get_mut(&loc.segment_id) {
            seg.live_records = seg.live_records.saturating_sub(1);
            seg.live_bytes = seg.live_bytes.saturating_sub(loc.approx_bytes);
        }
    }

    fn inc_entry_loc(&mut self, gid: u128, loc: EntryLoc) {
        if let Some(seg) = self.segments.get_mut(&loc.segment_id) {
            seg.live_records = seg.live_records.saturating_add(1);
            seg.live_bytes = seg.live_bytes.saturating_add(loc.approx_bytes);
            seg.touched_groups.insert(gid);
        }
    }

    /// Apply one decoded `WalOp` at `(segment_id, frame_offset, frame_len, op_index)` to the index.
    /// Used identically during both crash recovery replay and live writer commit.
    fn apply_op(
        &mut self,
        op: &WalOp,
        segment_id: u64,
        frame_offset: u64,
        frame_len: u32,
        op_index: u32,
        mut cache: Option<&mut SharedReadCache>,
    ) {
        match op {
            WalOp::SetStart { gid, start } => {
                let start_pt = Point::from(*start);
                let mut dropped = Vec::new();
                {
                    let g = self.groups.entry(*gid).or_default();
                    let keep_from = start_pt.index.saturating_add(1);
                    let kept = g.entries.split_off(&keep_from);
                    let old_entries = std::mem::replace(&mut g.entries, kept);
                    for (idx, loc) in old_entries {
                        dropped.push((idx, loc));
                    }
                    g.start = start_pt;
                    g.start_seg = if start_pt.index == 0 && start_pt.term == 0 { 0 } else { segment_id };
                    g.resolve_health();
                }
                for (idx, loc) in dropped {
                    self.dec_entry_loc(loc);
                    if let Some(ref mut c) = cache {
                        c.remove(*gid, idx);
                    }
                }
                self.refresh_group_state_seg(*gid);
            }
            WalOp::AppendEntries { gid, first, entries } => {
                let mut truncated = Vec::new();
                let mut added = Vec::with_capacity(entries.len());
                {
                    let g = self.groups.entry(*gid).or_default();
                    let removed = g.entries.split_off(first);
                    for (idx, loc) in removed {
                        truncated.push((idx, loc));
                    }
                    for (e_idx, e) in entries.iter().enumerate() {
                        let idx = first.saturating_add(u64::try_from(e_idx).unwrap_or(0));
                        let loc = EntryLoc {
                            segment_id,
                            frame_offset,
                            frame_len,
                            op_index,
                            entry_index: u32::try_from(e_idx).unwrap_or(u32::MAX),
                            term: e.term,
                            approx_bytes: e.approx_bytes(),
                            encoded_bytes: e.encoded_bytes(),
                        };
                        if let Some(prev) = g.entries.insert(idx, loc) {
                            truncated.push((idx, prev));
                        }
                        added.push((idx, loc, e));
                    }
                    g.resolve_health();
                }
                for (idx, loc) in truncated {
                    self.dec_entry_loc(loc);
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
                let g = self.groups.entry(*gid).or_default();
                g.hard_state = Some(hs);
                g.hard_state_seg = segment_id;
                self.refresh_group_state_seg(*gid);
            }
            WalOp::PutProposals { gid, proposals } => {
                let g = self.groups.entry(*gid).or_default();
                for p in proposals {
                    g.proposals.insert(p.index, (p.clone(), segment_id));
                }
                self.refresh_group_state_seg(*gid);
            }
            WalOp::SetReleased { gid, through } => {
                let g = self.groups.entry(*gid).or_default();
                let keep_from = through.saturating_add(1);
                g.proposals = g.proposals.split_off(&keep_from);
                if *through > g.released {
                    g.released = *through;
                }
                if g.released > 0 {
                    g.released_seg = segment_id;
                }
                self.refresh_group_state_seg(*gid);
            }
            WalOp::RemoveGroup { gid } => {
                if let Some(g) = self.groups.remove(gid) {
                    if g.state_seg > 0
                        && let Some(seg) = self.segments.get_mut(&g.state_seg)
                    {
                        seg.live_state_groups = seg.live_state_groups.saturating_sub(1);
                        seg.live_bytes = seg.live_bytes.saturating_sub(g.state_bytes);
                    }
                    for (idx, loc) in g.entries {
                        self.dec_entry_loc(loc);
                        if let Some(ref mut c) = cache {
                            c.remove(*gid, idx);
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
                let mut replaced = Vec::new();
                let mut added = Vec::with_capacity(entries.len());
                {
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
                        g.start = start_pt;
                        g.start_seg = if start_pt.index == 0 && start_pt.term == 0 { 0 } else { segment_id };
                        g.hard_state = hard_state.map(HardState::from);
                        g.hard_state_seg = if g.hard_state.is_some() { segment_id } else { 0 };
                        g.proposals.clear();
                        for p in proposals {
                            g.proposals.insert(p.index, (p.clone(), segment_id));
                        }
                        g.released = *released;
                        g.released_seg = if *released > 0 { segment_id } else { 0 };
                        g.health = Health::from(*health);
                        g.health_seg = if g.health != Health::Whole { segment_id } else { 0 };
                    }
                    for (e_idx, e) in entries.iter().enumerate() {
                        if e.index <= g.start.index {
                            continue;
                        }
                        let new_loc = EntryLoc {
                            segment_id,
                            frame_offset,
                            frame_len,
                            op_index,
                            entry_index: u32::try_from(e_idx).unwrap_or(u32::MAX),
                            term: e.term,
                            approx_bytes: e.approx_bytes(),
                            encoded_bytes: e.encoded_bytes(),
                        };
                        match g.entries.get(&e.index).copied() {
                            Some(existing) if existing.term == e.term => {
                                // Idempotent copy-forward: update location to newer segment without truncating suffixes.
                                g.entries.insert(e.index, new_loc);
                                replaced.push(existing);
                                added.push(new_loc);
                            }
                            Some(_) => {
                                // Newer suffix with different term already superseded this entry; leave it untouched.
                            }
                            None => {
                                // Earlier segment was already GC'd prior to replay; install relocated entry without truncating newer suffixes.
                                g.entries.insert(e.index, new_loc);
                                added.push(new_loc);
                            }
                        }
                    }
                    g.resolve_health();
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
                {
                    let g = self.groups.entry(*gid).or_default();
                    for (idx, loc) in std::mem::take(&mut g.entries) {
                        dropped.push((idx, loc));
                    }
                    g.start_seg = 0;
                    g.hard_state_seg = 0;
                    g.proposals.clear();
                    g.released_seg = 0;
                    g.health_seg = 0;
                    g.damaged = true;
                    g.damaged_seg = segment_id;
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
}

struct Ticket {
    state: Mutex<TicketState>,
    cond: Condvar,
}

impl Ticket {
    fn new(waker: Option<Waker>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(TicketState { result: None, waker }),
            cond: Condvar::new(),
        })
    }

    fn complete(&self, res: Result<(), Fault>) {
        let waker = {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if g.result.is_some() {
                return;
            }
            g.result = Some(res);
            g.waker.take()
        };
        self.cond.notify_all();
        if let Some(w) = waker {
            w.wake();
        }
    }

    fn poll(&self) -> Option<Result<(), Fault>> {
        let g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        g.result.clone()
    }

    fn wait(&self) -> Result<(), Fault> {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(ref res) = g.result {
                return res.clone();
            }
            g = self.cond.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }
}

enum WriterCmd {
    Write { gid: u128, write: OwnedWrite, ticket: Arc<Ticket> },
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
    shared: Arc<WalShared>,
    visible: VisibleState,
    pending: VecDeque<PendingWrite>,
    refused_behind: bool,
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
        // Wait for any in-flight tickets of this group to settle before releasing claim so a
        // subsequent `claim(gid)` observes every write accepted by this handle.
        for p in self.pending.drain(..) {
            let _ = p.ticket.wait();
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
        segments.insert(
            1,
            SegmentMeta {
                segment_id: 1,
                size_bytes: SEGMENT_HEADER_LEN,
                live_bytes: 0,
                live_records: 0,
                live_state_groups: 0,
                sealed: false,
                touched_groups: BTreeSet::new(),
            },
        );
        let core = WalCore {
            wal_id,
            active_segment_id: 1,
            next_frame_seq: 1,
            durable_min_live_segment: 1,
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

    // 3. Validate the active (highest) segment, truncating a torn EOF tail if present, and
    //    discover `durable_min_live_segment` from the latest valid frame.
    let active_path = segment_path(segments_dir, active_id);
    let (active_header, active_valid_end, active_last_min_live) =
        validate_and_repair_active_segment(&active_path, active_id)?;

    let mut durable_min_live = active_last_min_live;
    if durable_min_live == 0 {
        // Active segment has 0 frames yet (e.g. crash right after atomic rotation).
        // Inspect preceding segment(s) in descending order to find the latest durable watermark.
        for &seg_id in found_segments.iter().rev().skip(1) {
            let p = segment_path(segments_dir, seg_id);
            let (_, last_min) = scan_sealed_watermark(&p, seg_id, active_header.wal_id)?;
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

    // 5. Replay all segments in `[durable_min_live ..= active_id]` strictly in frame_seq order.
    let mut core = WalCore {
        wal_id: active_header.wal_id,
        active_segment_id: active_id,
        next_frame_seq: 1,
        durable_min_live_segment: durable_min_live,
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
    for seg_id in durable_min_live..=active_id {
        let path = segment_path(segments_dir, seg_id);
        let bytes = std::fs::read(&path)?;
        let hdr = SegmentHeader::decode(&bytes)?;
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
        let file_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        core.segments.insert(
            seg_id,
            SegmentMeta {
                segment_id: seg_id,
                size_bytes: file_len,
                live_bytes: 0,
                live_records: 0,
                live_state_groups: 0,
                sealed: seg_id < active_id,
                touched_groups: BTreeSet::new(),
            },
        );
        let mut offset = SEGMENT_HEADER_LEN;
        while offset < file_len {
            let off_usize = usize::try_from(offset)
                .map_err(|_| WalError::Damaged("segment offset exceeds usize".to_owned()))?;
            let slice = bytes
                .get(off_usize..)
                .ok_or_else(|| WalError::Damaged("offset past segment EOF".to_owned()))?;
            let (fhdr, ops) = decode_frame_bytes(slice)?;
            if fhdr.frame_seq <= last_seq {
                return Err(WalError::Damaged(format!(
                    "non-monotonic frame_seq {} after {} in segment {seg_id}",
                    fhdr.frame_seq, last_seq
                )));
            }
            last_seq = fhdr.frame_seq;
            core.durable_min_live_segment = core.durable_min_live_segment.max(fhdr.min_live_segment);
            for (op_idx, op) in ops.iter().enumerate() {
                core.apply_op(
                    op,
                    seg_id,
                    offset,
                    fhdr.frame_len,
                    u32::try_from(op_idx).unwrap_or(u32::MAX),
                    None,
                );
            }
            offset = offset
                .checked_add(fhdr.total_len())
                .ok_or_else(|| WalError::Damaged("frame offset overflow".to_owned()))?;
        }
    }

    core.next_frame_seq = last_seq.saturating_add(1);

    // 6. Verify every live non-damaged group has a contiguous index range `(start + 1)..=last`.
    for (&gid, g) in &core.groups {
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
                "group {gid:032x} has non-contiguous log after recovery (start={}, entries={}, last={expected_last})",
                g.start.index,
                g.entries.len()
            )));
        }
    }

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
        core.segments.insert(
            next_id,
            SegmentMeta {
                segment_id: next_id,
                size_bytes: SEGMENT_HEADER_LEN,
                live_bytes: 0,
                live_records: 0,
                live_state_groups: 0,
                sealed: false,
                touched_groups: BTreeSet::new(),
            },
        );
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

/// Inspect the active segment, truncating a torn EOF tail cleanly while rejecting mid-segment
/// corruption with [`WalError::Damaged`].
fn validate_and_repair_active_segment(path: &Path, expected_id: u64) -> Result<(SegmentHeader, u64, u64), WalError> {
    let bytes = std::fs::read(path)?;
    let hdr = SegmentHeader::decode(&bytes)?;
    if hdr.segment_id != expected_id {
        return Err(WalError::Damaged(format!(
            "active segment {} header claims id {}",
            path.display(),
            hdr.segment_id
        )));
    }
    let file_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let mut offset = SEGMENT_HEADER_LEN;
    let mut last_seq = 0u64;
    let mut last_min_live = 0u64;
    let mut truncate_to: Option<u64> = None;

    while offset < file_len {
        let remaining = file_len.saturating_sub(offset);
        let off_usize = usize::try_from(offset)
            .map_err(|_| WalError::Damaged("active segment offset overflow".to_owned()))?;
        if remaining < FRAME_HEADER_LEN {
            // Torn frame header at EOF.
            truncate_to = Some(offset);
            break;
        }
        let slice = bytes
            .get(off_usize..)
            .ok_or_else(|| WalError::Damaged("active segment slice out of bounds".to_owned()))?;
        let fhdr = match FrameHeader::decode(slice) {
            Ok(fh) => fh,
            Err(_) => {
                // Distinguish mid-log header bit-flip (another valid KWF1 frame follows) from
                // a torn frame header at EOF.
                if has_later_valid_frame(slice, last_seq) {
                    return Err(WalError::Damaged(format!(
                        "mid-log KWF1 frame header corruption at offset {offset} in active segment {expected_id}"
                    )));
                }
                truncate_to = Some(offset);
                break;
            }
        };
        if fhdr.frame_seq <= last_seq {
            return Err(WalError::Damaged(format!(
                "non-monotonic frame_seq {} in active segment {expected_id}",
                fhdr.frame_seq
            )));
        }
        let total = fhdr.total_len();
        let frame_end = offset
            .checked_add(total)
            .ok_or_else(|| WalError::Damaged("frame end overflow".to_owned()))?;
        if frame_end > file_len {
            // Torn payload/CRC at EOF.
            truncate_to = Some(offset);
            break;
        }
        let frame_end_usize = usize::try_from(frame_end)
            .map_err(|_| WalError::Damaged("frame end exceeds usize".to_owned()))?;
        let frame_slice = bytes
            .get(off_usize..frame_end_usize)
            .ok_or_else(|| WalError::Damaged("frame slice out of bounds".to_owned()))?;
        match decode_frame_bytes(frame_slice) {
            Ok((decoded_hdr, _)) => {
                last_seq = decoded_hdr.frame_seq;
                last_min_live = last_min_live.max(decoded_hdr.min_live_segment);
                offset = frame_end;
            }
            Err(err) => {
                if frame_end < file_len {
                    // There are bytes after this corrupted frame -> mid-log corruption!
                    return Err(err);
                }
                // Final frame at EOF had torn payload/CRC -> truncate cleanly.
                truncate_to = Some(offset);
                break;
            }
        }
    }

    if let Some(new_len) = truncate_to {
        let f = OpenOptions::new().write(true).open(path)?;
        f.set_len(new_len)?;
        f.sync_all()?;
        tracing::warn!(
            segment_id = expected_id,
            truncated_from = file_len,
            truncated_to = new_len,
            "truncated torn EOF tail in active conversation WAL segment"
        );
        return Ok((hdr, new_len, last_min_live));
    }
    Ok((hdr, file_len, last_min_live))
}

fn has_later_valid_frame(slice_from_bad: &[u8], last_seq: u64) -> bool {
    if slice_from_bad.len() <= 36 {
        return false;
    }
    let search = match slice_from_bad.get(1..) {
        Some(s) => s,
        None => return false,
    };
    for pos in 0..search.len() {
        let Some(cand) = search.get(pos..) else { break };
        if cand.len() < 36 {
            break;
        }
        if cand.get(0..4) == Some(FRAME_MAGIC.as_slice())
            && let Ok(fh) = FrameHeader::decode(cand)
            && fh.frame_seq > last_seq
            && let Ok(total) = usize::try_from(fh.total_len())
            && let Some(frame_bytes) = cand.get(..total)
            && decode_frame_bytes(frame_bytes).is_ok()
        {
            return true;
        }
    }
    false
}

fn scan_sealed_watermark(path: &Path, expected_id: u64, expected_wal_id: u128) -> Result<(SegmentHeader, u64), WalError> {
    let bytes = std::fs::read(path)?;
    let hdr = SegmentHeader::decode(&bytes)?;
    if hdr.segment_id != expected_id || hdr.wal_id != expected_wal_id {
        return Err(WalError::Damaged(format!(
            "sealed segment {} header mismatch",
            path.display()
        )));
    }
    let file_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let mut offset = SEGMENT_HEADER_LEN;
    let mut last_min = 0u64;
    while offset < file_len {
        let off_usize = usize::try_from(offset)
            .map_err(|_| WalError::Damaged("sealed offset overflow".to_owned()))?;
        let slice = bytes
            .get(off_usize..)
            .ok_or_else(|| WalError::Damaged("sealed slice out of bounds".to_owned()))?;
        let (fh, _) = decode_frame_bytes(slice)?;
        last_min = last_min.max(fh.min_live_segment);
        offset = offset
            .checked_add(fh.total_len())
            .ok_or_else(|| WalError::Damaged("sealed frame offset overflow".to_owned()))?;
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
        config.validate()?;
        let segments_dir = wal_dir.join("segments");
        let recovered = recover_or_create(&segments_dir, &config)?;
        let shared = Arc::new(WalShared {
            segments_dir: segments_dir.clone(),
            read_cache: Mutex::new(SharedReadCache::new(config.read_cache_bytes)),
            readers: SealedReaderCache::new(segments_dir, config.max_open_sealed_readers),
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
                    pending_unlinks: BTreeSet::new(),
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
            shared: Arc::clone(&self.shared),
            visible,
            pending: VecDeque::new(),
            refused_behind: false,
            fenced: false,
        })
    }

    /// Permanently remove all durable records of group `gid` from the WAL.
    pub fn remove_group(&self, gid: u128) -> Result<(), WalError> {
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
        let live_bytes = core.segments.values().fold(0u64, |acc, s| acc.saturating_add(s.live_bytes));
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

    fn publish_metrics(&self) {
        let core = self.core.read();
        let rc_used = self.read_cache.lock().unwrap_or_else(|e| e.into_inner()).used;
        let open_sealed = self.readers.open_sealed_count();
        let total_bytes = core.segments.values().fold(0u64, |acc, s| acc.saturating_add(s.size_bytes));
        let live_bytes = core.segments.values().fold(0u64, |acc, s| acc.saturating_add(s.live_bytes));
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
        let active_id = self.core.read().active_segment_id;
        let file = self.readers.get_or_open(seg_id, active_id)?;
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
        // 1. Check shared dynamically-bounded LRU read cache.
        {
            let mut rc = self.read_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(hit) = rc.get(gid, index, expected_term) {
                crate::metrics::convo_wal().read_cache_hits.inc();
                return Ok(hit);
            }
        }
        crate::metrics::convo_wal().read_cache_misses.inc();

        // 2. Lookup on-disk `EntryLoc` and read with bounded retry if racing concurrent GC unlink.
        for _ in 0..MAX_READ_RETRIES {
            let loc = {
                let core = self.core.read();
                let Some(g) = core.groups.get(&gid) else {
                    return Err(StorageError::Unavailable);
                };
                if g.damaged {
                    return Err(StorageError::Other("the group is damaged"));
                }
                if index <= g.start.index {
                    return Err(StorageError::Compacted);
                }
                match g.entries.get(&index).copied() {
                    Some(loc) => loc,
                    None => return Err(StorageError::Unavailable),
                }
            };
            if loc.term != expected_term {
                return Err(StorageError::Other("WAL entry term mismatch"));
            }

            let cache_hit = frame_cache
                .as_ref()
                .is_some_and(|(s, off, _)| *s == loc.segment_id && *off == loc.frame_offset);
            if !cache_hit {
                match self.read_frame_at(loc.segment_id, loc.frame_offset, loc.frame_len) {
                    Ok(ops) => {
                        *frame_cache = Some((loc.segment_id, loc.frame_offset, ops));
                    }
                    Err(WalError::Io(ref io_err)) if io_err.kind() == io::ErrorKind::NotFound => {
                        // Concurrent GC relocated this entry and unlinked the old segment; retry lookup.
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
            {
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
    pending_unlinks: BTreeSet<u64>,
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
        let max_batch_bytes = usize::try_from(self.shared.config.rotate_max_bytes).unwrap_or(usize::MAX);

        for cmd in batch.drain(..) {
            match cmd {
                WriterCmd::Write { gid, write, ticket } => {
                    let est = write.approx_payload_bytes();
                    if !write_group.is_empty()
                        && write_group_est_bytes.saturating_add(est) > max_batch_bytes
                    {
                        self.flush_coalesced_writes(&mut write_group);
                        write_group_est_bytes = 0;
                    }
                    write_group_est_bytes = write_group_est_bytes.saturating_add(est);
                    write_group.push(WriterCmd::Write { gid, write, ticket });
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
        // Validate every write against current + staged state before framing so an invalid write
        // from one group fails only that group without fencing or corrupting sibling groups.
        let mut ops: Vec<WalOp> = Vec::new();
        let mut accepted_tickets: Vec<Arc<Ticket>> = Vec::with_capacity(group.len());
        let mut group_shadow: HashMap<u128, (Point, u64, bool)> = HashMap::new();
        let mut failed_groups: HashSet<u128> = HashSet::new();
        {
            let core = self.shared.core.read();
            for cmd in group.drain(..) {
                match cmd {
                    WriterCmd::Write { gid, write, ticket } => {
                        if failed_groups.contains(&gid) {
                            ticket.complete(Err(Fault::Behind));
                            continue;
                        }
                        let (cur_start, cur_last, damaged) =
                            *group_shadow.entry(gid).or_insert_with(|| match core.groups.get(&gid) {
                                Some(g) => (g.start, g.last(), g.damaged),
                                None => (Point::default(), 0, false),
                            });
                        if damaged {
                            failed_groups.insert(gid);
                            ticket.complete(Err(Fault::Failed("the group is damaged")));
                            continue;
                        }
                        let eff_start = match write.start {
                            Some(s) if s.index < cur_start.index => {
                                failed_groups.insert(gid);
                                ticket.complete(Err(Fault::Failed("the start moves back")));
                                continue;
                            }
                            Some(s) => s,
                            None => cur_start,
                        };
                        let eff_last = cur_last.max(eff_start.index);
                        let next_last = if let Some((first, ref entries)) = write.entries {
                            if first <= eff_start.index || first > eff_last.saturating_add(1) {
                                failed_groups.insert(gid);
                                ticket.complete(Err(Fault::Failed(
                                    "entries that leave a gap or precede the start",
                                )));
                                continue;
                            }
                            first
                                .saturating_sub(1)
                                .saturating_add(u64::try_from(entries.len()).unwrap_or(0))
                        } else {
                            eff_last
                        };
                        group_shadow.insert(gid, (eff_start, next_last, false));
                        ops.extend(write.to_ops(gid));
                        accepted_tickets.push(ticket);
                    }
                    WriterCmd::RemoveGroup { gid, ticket } => {
                        group_shadow.insert(gid, (Point::default(), 0, false));
                        ops.push(WalOp::RemoveGroup { gid });
                        accepted_tickets.push(ticket);
                    }
                    WriterCmd::MarkDamaged { gid, ticket } => {
                        let entry = group_shadow.entry(gid).or_insert((Point::default(), 0, false));
                        entry.2 = true;
                        ops.push(WalOp::MarkDamaged { gid });
                        accepted_tickets.push(ticket);
                    }
                    other => complete_cmd(other, Err(Fault::Failed("unexpected command in write batch"))),
                }
            }
        }
        if accepted_tickets.is_empty() {
            return;
        }
        if ops.is_empty() {
            for t in accepted_tickets {
                t.complete(Ok(()));
            }
            return;
        }

        match self.append_and_commit_ops(&ops, FLAG_NORMAL) {
            Ok(()) => {
                for t in accepted_tickets {
                    t.complete(Ok(()));
                }
            }
            Err(why) => {
                self.fence(why);
                for t in accepted_tickets {
                    t.complete(Err(Fault::Failed("the device failed")));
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
        let age_ms = now_ms.saturating_sub(self.active_created_at_unix_ms);
        let max_age_ms = i64::try_from(self.shared.config.rotate_max_age.as_millis()).unwrap_or(i64::MAX);
        let size_trigger = self.active_offset.saturating_add(next_frame_total_bytes) > self.shared.config.rotate_max_bytes;
        let age_trigger = age_ms >= max_age_ms;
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

        // 2. Drop old active write handle and clear active reader before creating next segment.
        self.active_file = None;
        self.shared.readers.on_rotate(cur_id);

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
            core.bytes_written = core.bytes_written.saturating_add(seal_total);
            if reason == "size" {
                core.rotations_size = core.rotations_size.saturating_add(1);
            } else {
                core.rotations_age = core.rotations_age.saturating_add(1);
            }
            core.segments.insert(
                next_id,
                SegmentMeta {
                    segment_id: next_id,
                    size_bytes: SEGMENT_HEADER_LEN,
                    live_bytes: 0,
                    live_records: 0,
                    live_state_groups: 0,
                    sealed: false,
                    touched_groups: BTreeSet::new(),
                },
            );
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
        // advance the watermark directly in this frame!
        let stamped_min_live = self.preview_min_live_after(ops, active_id, min_live_after);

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

        // Commit in-memory index + shared LRU cache after durable fsync.
        {
            let mut core = self.shared.core.write();
            let mut rc = self.shared.read_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(seg) = core.segments.get_mut(&active_id) {
                seg.size_bytes = seg.size_bytes.saturating_add(frame_total);
            }
            for (op_idx, op) in ops.iter().enumerate() {
                core.apply_op(
                    op,
                    active_id,
                    frame_offset,
                    frame_len,
                    u32::try_from(op_idx).unwrap_or(u32::MAX),
                    Some(&mut rc),
                );
            }
            core.next_frame_seq = frame_seq.saturating_add(1);
            let actual_min = core.computed_min_live_segment();
            // Never advance `durable_min_live_segment` beyond what was actually stamped in this
            // fsynced frame OR what is actually live now.
            let durable = stamped_min_live.min(actual_min);
            core.durable_min_live_segment = core.durable_min_live_segment.max(durable);
            core.flushes = core.flushes.saturating_add(1);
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
        Ok(())
    }

    /// Preview whether applying `ops` clears the oldest sealed segment(s) completely so we can
    /// stamp the advanced `min_live_segment` watermark directly inside THIS fsynced frame.
    fn preview_min_live_after(&self, ops: &[WalOp], active_id: u64, current_min: u64) -> u64 {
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
                WalOp::SetStart { gid, start } => {
                    if let Some(g) = core.groups.get(gid) {
                        for (&idx, loc) in &g.entries {
                            if idx <= start.index && loc.segment_id < active_id && seen_entries.insert((*gid, idx)) {
                                *rec_delta.entry(loc.segment_id).or_default() += 1;
                            }
                        }
                    }
                }
                WalOp::AppendEntries { gid, first, .. } => {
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
            if rem_rec > 0 || rem_st > 0 {
                next_min = seg.segment_id;
                break;
            }
        }
        next_min.max(current_min)
    }

    fn unlink_dead_segments(&mut self) {
        let dead: Vec<(u64, u64)> = {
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
            removed
        };
        if dead.is_empty() {
            return;
        }
        let mut any_deleted = false;
        let mut deleted_count = 0u64;
        let mut reclaimed_bytes = 0u64;
        for (seg_id, size_bytes) in dead {
            // Evict cached read handle strictly BEFORE unlinking!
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
        if oldest.segment_id >= active_id || !oldest.sealed {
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
        // 3. Sparse-tail threshold on the oldest sealed segment itself:
        //    `live_bytes <= size_bytes * compact_sparse_percent / 100`.
        let pct = u128::from(self.shared.config.compact_sparse_percent);
        let is_sparse = u128::from(oldest.live_bytes).saturating_mul(100)
            <= u128::from(oldest.size_bytes).saturating_mul(pct);
        if is_sparse {
            return Some(oldest.segment_id);
        }

        // Compute aggregate sealed-segment utilization to detect head-of-line blocking where a live
        // oldest segment pins dead/compacted/truncated sealed segments behind it.
        let mut sealed_total_bytes = 0u64;
        let mut sealed_live_bytes = 0u64;
        let mut empty_sealed_bytes = 0u64;
        for seg in core.segments.values() {
            if seg.segment_id >= active_id || !seg.sealed {
                continue;
            }
            sealed_total_bytes = sealed_total_bytes.saturating_add(seg.size_bytes);
            sealed_live_bytes = sealed_live_bytes.saturating_add(seg.live_bytes);
            if seg.live_records == 0 && seg.live_state_groups == 0 {
                empty_sealed_bytes = empty_sealed_bytes.saturating_add(seg.size_bytes);
            }
        }

        // 4. Head-of-line unblocking: relocating `oldest` unlocks completely dead sealed segments
        //    behind it worth at least 2x its copy cost, or aggregate sealed utilization fell below
        //    `compact_sparse_percent`.
        if empty_sealed_bytes > 0
            && (empty_sealed_bytes >= oldest.live_bytes.saturating_mul(2)
                || u128::from(sealed_live_bytes).saturating_mul(100)
                    <= u128::from(sealed_total_bytes).saturating_mul(pct))
        {
            return Some(oldest.segment_id);
        }

        // 5. Soft disk target exceeded: aggressively copy-forward `oldest` whenever aggregate
        //    sealed space has >= 10% reclaimable dead bytes (stops cleanly once all sealed segments
        //    are densely live, so it never spins or stalls writes).
        let target = self.shared.config.soft_disk_target_bytes;
        if target > 0 {
            let total_disk: u64 = core.segments.values().fold(0u64, |acc, s| acc.saturating_add(s.size_bytes));
            let has_reclaimable = u128::from(sealed_live_bytes).saturating_mul(100)
                < u128::from(sealed_total_bytes).saturating_mul(90);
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
                    g.proposals.values().map(|(w, _)| w.clone()).collect()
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
                write: owned.clone(),
                ticket: Arc::clone(&ticket),
            })
            .map_err(|_| Fault::Failed("the log is closed"))?;
        self.pending.push_back(PendingWrite { write: owned, ticket });
        Ok(())
    }

    fn poll(&mut self) -> Option<Result<(), Fault>> {
        let front = self.pending.front()?;
        let res = front.ticket.poll()?;
        let done = self.pending.pop_front()?;
        if self.refused_behind {
            if self.pending.is_empty() {
                self.refused_behind = false;
            }
            return Some(Err(Fault::Behind));
        }
        match res {
            Ok(()) => {
                self.visible.apply(&done.write);
                Some(Ok(()))
            }
            Err(fault) => {
                if fault.changed_nothing() {
                    if !self.pending.is_empty() {
                        self.refused_behind = true;
                    }
                } else {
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
            let res = front.ticket.wait();
            if self.refused_behind {
                if self.pending.is_empty() {
                    self.refused_behind = false;
                }
                return Err(Fault::Behind);
            }
            match res {
                Ok(()) => self.visible.apply(&front.write),
                Err(fault) => {
                    if fault.changed_nothing() {
                        if !self.pending.is_empty() {
                            self.refused_behind = true;
                        }
                    } else {
                        self.fenced = true;
                    }
                    return Err(fault);
                }
            }
        }
        // Pre-validate synchronously for immediate feedback before round-trip.
        let owned = OwnedWrite::from_ref(write);
        self.shared.core.read().validate_write(self.gid, &owned)?;
        let ticket = Ticket::new(None);
        self.shared
            .enqueue(WriterCmd::Write {
                gid: self.gid,
                write: owned.clone(),
                ticket: Arc::clone(&ticket),
            })
            .map_err(|_| Fault::Failed("the log is closed"))?;
        let res = ticket.wait();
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
            rotate_max_age: Duration::from_millis(100),
            compact_sparse_percent: 15,
            max_open_sealed_readers: 4,
            soft_disk_target_bytes: 0,
            read_cache_bytes: 1 << 20,
            clock,
        };

        // 1. Fresh empty WAL must NOT rotate an idle empty segment even when clock advances past rotate_max_age.
        {
            let wal = ConvoWal::open(dir.path(), cfg.clone())?;
            clk.advance_ms(500);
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
        clk.advance_ms(200);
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
            approx_bytes: u64::try_from(framed.len()).unwrap_or(u64::MAX),
            encoded_bytes: u64::try_from(framed.len()).unwrap_or(u64::MAX),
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
}
