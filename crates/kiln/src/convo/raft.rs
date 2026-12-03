//! Per-session/conversation Raft replication (`proto::feature::CONVO_RAFT`): every agent session
//! owns an independent `hyper-raft` consensus group backed by the mandatory durable segmented
//! rotating WAL (`<dir>/segments/wal-{id:020}.seg` via [`super::wal::ConvoWal`] implementing
//! [`hyper_durable::LogStore`]) whose **initial leader is the node where the session starts and
//! runs** (never necessarily the node whose UI opened it — e.g. opening the UI on `laptop-a:7070`
//! and starting a session on `laptop-b` elects `laptop-b` as that conversation's Raft leader).
//!
//! All conversation writes (`Row::Session`, `Event`, `Reset`, `Closed`, `Record`, `RecordReset`,
//! `Machine`, `Inbox`) proposed on the owning leader are split/chunked to fit the WAL frame budget,
//! persisted to `<dir>/segments/wal-*.seg`, committed through `hyper-raft`, and replicated across every
//! connected node in the fleet (over direct P2P `hyper-quic` links first, falling back to relayed
//! reach links and `LANE_CONVO`).
//!
//! Key durability & lifecycle invariants:
//! - **Per-error `hyper-durable` handling:** transient `Refused`, `Stalled`, `Budget`, and `Marked`
//!   keep rows queued (`Stalled` triggers immediate shard compaction + `resume()`); `Fenced`
//!   reopens the replica cleanly from durable state without losing queued proposals.
//! - **Exact, off-thread, chunked snapshots:** snapshots capture the exact committed frontier at
//!   `applied` (events from `seq == 0`, harness records, inbox rows, session/closed metadata —
//!   never leaking uncommitted future rows from `Store`), are built off the shared owner thread,
//!   and split across `<= sync::wire::PART` (512 KiB) frames on the wire.
//! - **Group lifecycle:** live sessions never evict (full shards auto-open new shards); closed
//!   sessions cleanly retire and release their WAL slot once durably replicated to every member.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::task::{Wake, Waker};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use base64::Engine as _;
use hyper_block::buf::Alignment;
use hyper_block::file::{CachingRequest, DeviceFile};
use hyper_durable::{
    Bytes, ENTRY_OVERHEAD, EntryRef, EvictionDecision, Fatal, LogStore as _, Output, Point,
    QuorumGuard, Replica, ReplicaError, Settings, ShrinkDecision, StateMachine,
};
use hyper_log::{Config as LogConfig, Facts, Log, QuarantineRecovery as LegacyQuarantineRecovery};
use hyper_raft::proto::{ConfChangeSingle, ConfChangeTransition, ConfChangeType, ConfChangeV2, ConfState, EntryType, Message, MessageType};
use hyper_raft::wire::Record as _;
use kiln_seams::Spawn as _;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::Digest as _;

use super::rows::{EventRow, InboxRow, RecordRow, Row};
use super::store::Store;
use crate::sync::disk::{BLOCK as WAL_BLOCK, CACHE_BYTES as WAL_CACHE_BYTES, CADENCE_BYTES, CADENCE_ENTRIES, DISK as SHARD_DISK_BYTES, GROUPS as SYNC_GROUPS, UNCOMMITTED_BYTES, UNCOMMITTED_ENTRIES};
use crate::sync::group::{APPEND as APPEND_MAX, Conf, MESSAGE as MESSAGE_MAX, PUMP_MAX as DRIVE_STEPS_MAX, SERVER as SERVER_ID_VAL, save_atomic};
use crate::sync::wire::{Joiner as WireJoiner, PART as WIRE_PART_MAX};

/// Stable Raft member id for the central server node (`1`, matching `sync::group::SERVER`).
pub const SERVER_ID: u64 = SERVER_ID_VAL;
/// Largest single WAL entry payload (`sync::group::MESSAGE`, matching kiln's frame ceiling).
const LARGEST_ENTRY: usize = MESSAGE_MAX;
/// Safe upper bound on one Raft entry's serialized bytes (leaves `ENTRY_OVERHEAD` + one WAL
/// transfer block `sync::disk::BLOCK` for Raft/hyper-log framing inside one segment frame).
const ENTRY_DATA_MAX: usize = LARGEST_ENTRY - ENTRY_OVERHEAD - WAL_BLOCK;
/// Exact maximum serialized byte length of the `WireEntry::Part` JSON envelope excluding `chunk_b64`:
/// `{"chunk_id":18446744073709551615,"part":4294967295,"total":4294967295,"chunk_b64":""}` = 85 bytes.
const CHUNK_ENVELOPE_MAX: usize = 85;
/// Maximum raw bytes per legacy JSON `WirePart` chunk (exact RFC 4648 base64 3:4 inverse).
const CHUNK_RAW_MAX: usize = ((ENTRY_DATA_MAX - CHUNK_ENVELOPE_MAX) / 4) * 3;
/// Compact binary `convo-raft-v3` WAL entry magic prefix: `[b"KCE3", postcard(BinConvoEntry)..]`.
const ENTRY_V3_MAGIC: [u8; 4] = *b"KCE3";
/// Compact binary `convo-raft-v3` multi-part chunk magic prefix:
/// `[b"KCP3", chunk_id_be(8), part_be(4), total_be(4), raw_bytes..]`.
const CHUNK_V3_MAGIC: [u8; 4] = *b"KCP3";
const CHUNK_V3_HDR: usize = 4 + size_of::<u64>() + size_of::<u32>() + size_of::<u32>();
/// Maximum raw entry bytes per `KCP3` binary chunk (zero base64 inflation).
const CHUNK_V3_RAW_MAX: usize = ENTRY_DATA_MAX - CHUNK_V3_HDR;
/// A test's bound on its own waits, so a regression fails rather than hangs the suite: no
/// behaviour under test. The manager's own waits are told, never timed.
#[cfg(test)]
const TEST_WAIT: Duration = Duration::from_secs(6);
/// A test's bound on a wait that ends once what it waits for happens: a hang's alone, never a pace (84e73a54d).
#[cfg(test)]
const HANG: Duration = Duration::from_secs(300);
/// The pause between a test's polls of what it drives: the test's pacing, no behaviour under test.
#[cfg(test)]
pub(crate) const TEST_POLL: Duration = Duration::from_millis(100);

/// RFC 6298 §2.1's retransmission timeout before a path has a round trip measured: "Until a round-trip time (RTT)
/// measurement has been made for a segment sent between the sender and receiver, the sender SHOULD set RTO <- 1
/// second". A repair request to a peer whose path the liveness stream hasn't measured yet counts as lost after it.
const RTO_UNMEASURED: Duration = Duration::from_secs(1);
/// Stateful decorrelated-jitter backoff bounds for retrying failed terminal-group restorations.
const TERMINAL_RETRY_BASE: Duration = Duration::from_secs(2);
const TERMINAL_RETRY_CAP: Duration = Duration::from_secs(300);
/// Compactable WAL byte threshold triggering compaction on opt-in stateless witnesses
/// (`Replica::compaction_due` always returns `false` on witnesses).
const WITNESS_COMPACT_BYTES: u64 = APPEND_MAX;

/// Groups held per `hyper-log` WAL shard (`convo-raft-NNN.log`): `sync::disk::GROUPS^2 = 1024`.
/// At 1024 groups/shard, `hyper-log`'s persist area is ~100 KiB and 10k concurrent live sessions
/// span 10 shards cleanly without ever evicting a live session; closed sessions retire and free slots.
const SHARD_GROUPS: usize = SYNC_GROUPS * SYNC_GROUPS;
/// Fixed log identifier prefix for `convo-raft-NNN.log` (low 32 bits carry the shard number).
const LOG_ID_BASE: u128 = u128::from_be_bytes(*b"kiln-convo-r0000");
/// The fewest voters a fault-tolerant group has: 2f + 1 with f = 1, the smallest ensemble that
/// survives a failure, as ZooKeeper sizes its ensembles. A session's group promotes to its
/// policy's [`Policy::voters`]; a fleet's name charter, and a sealed one, name at least this many.
const MIN_VOTERS: usize = 3;
/// Wire chunk magic prefix for oversized Raft messages (e.g. multi-MiB `MsgSnapshot`) split across
/// `<= sync::wire::PART` frames: `4 magic + 8 id + 4 part + 4 parts` = 20-byte header.
const WIRE_CHUNK_MAGIC: [u8; 4] = *b"KRC1";
const WIRE_CHUNK_HDR: usize = 20;

type LegacyConvoLog = Log<DeviceFile>;
type ConvoStore = super::wal::WalGroupHandle;
type SessionReplica = Replica<ConvoStore, ConvoMachine, Bytes>;

static NEXT_CHUNK_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_COMMIT_TAG: AtomicU64 = AtomicU64::new(1);

/// CP-T3.2. Only the elected member can originate a request in its term. A restarted
/// process campaigns in a new term before issuing another sequence number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct CommitTag {
    member: u64,
    term: u64,
    sequence: u64,
}

impl CommitTag {
    fn new(member: u64, term: u64) -> Self {
        Self { member, term, sequence: NEXT_COMMIT_TAG.fetch_add(1, Ordering::Relaxed) }
    }

    fn context(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(24);
        out.extend_from_slice(&self.member.to_le_bytes());
        out.extend_from_slice(&self.term.to_le_bytes());
        out.extend_from_slice(&self.sequence.to_le_bytes());
        out
    }

    fn from_entry(bytes: &[u8], term: u64) -> Option<Self> {
        let (member, rest) = bytes.split_first_chunk::<8>()?;
        let (issued, rest) = rest.split_first_chunk::<8>()?;
        let sequence: [u8; 8] = rest.try_into().ok()?;
        (u64::from_le_bytes(*issued) == term).then_some(Self {
            member: u64::from_le_bytes(*member),
            term,
            sequence: u64::from_le_bytes(sequence),
        })
    }
}

type ApplyReceipt = (CommitTag, bool, u64);

/// Replication and failover policy for a node's conversation Raft [`Manager`].
///
/// Automatic multi-voter failover is **on by default** (`auto_failover: true`): on fleets with
/// `>= 2f + 1` (default 3) eligible executor peers, sessions promote caught-up peers to a
/// fault-tolerant odd voter quorum (`Policy::voters()`) with automatic election and ownership
/// takeover; 1-node fleets stay 1 voter and 2-node fleets stay 1 voter + 1 learner so a single
/// offline peer never stalls the sole survivor. Disable explicitly with `KILN_CONVO_FAILOVER=0`
/// (or `Policy { auto_failover: false, .. }`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
    #[serde(default = "default_auto_failover")]
    pub auto_failover: bool,
    /// The failures f a session's group survives under automatic failover: it promotes 2f + 1
    /// voters ([`Policy::voters`]), as a ZooKeeper ensemble is sized. Configured (`faults` in
    /// `session-policy.json`, or `KILN_CONVO_FAULTS`), 1 when not, and committed with the session
    /// so every replica of it counts the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub faults: Option<u32>,
}

const fn default_auto_failover() -> bool {
    true
}

impl Default for Policy {
    fn default() -> Self {
        Self { auto_failover: true, faults: None }
    }
}

impl Policy {
    pub fn from_env() -> Self {
        let auto_failover = std::env::var("KILN_CONVO_FAILOVER")
            .ok()
            .is_none_or(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off"));
        let faults = std::env::var("KILN_CONVO_FAULTS").ok().and_then(|v| v.trim().parse().ok());
        Self { auto_failover, faults }
    }

    /// The voters a session's group promotes to under automatic failover: 2f + 1, at least
    /// [`MIN_VOTERS`].
    pub fn voters(&self) -> usize {
        usize::try_from(self.faults.unwrap_or(1)).unwrap_or(usize::MAX).saturating_mul(2).saturating_add(1).max(MIN_VOTERS)
    }
}

#[derive(Default)]
struct AdmissionState {
    closing: bool,
    queued_bytes: usize,
    incoming: usize,
}

fn reserve_admission(admission: &Mutex<AdmissionState>, bytes: usize) -> Result<(), &'static str> {
    let mut st = admission.lock();
    if st.closing {
        return Err("conversation Raft WAL manager is shutting down");
    }
    if st.queued_bytes.saturating_add(bytes) > crate::memory::room::share() {
        return Err("conversation Raft proposal queue full");
    }
    st.queued_bytes = st.queued_bytes.saturating_add(bytes);
    Ok(())
}

fn release_admission(admission: &Mutex<AdmissionState>, bytes: usize) {
    if bytes > 0 {
        let mut st = admission.lock();
        st.queued_bytes = st.queued_bytes.saturating_sub(bytes);
    }
}

/// Snapshot of process-wide conversation Raft durability & lifecycle counters (also exposed as
/// `kiln_convo_raft_*` Prometheus metrics, on `/healthz/server`, and on `/api/convo/raft`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stats {
    pub dropped_proposals: u64,
    pub corrupt_entries: u64,
    pub reopened_replicas: u64,
    pub retired_groups: u64,
    pub stalled_events: u64,
    pub snapshots_built: u64,
}

/// Current conversation Raft counters backed by [`crate::metrics::convo_raft`].
pub fn stats() -> Stats {
    let m = crate::metrics::convo_raft();
    Stats {
        dropped_proposals: m.dropped_proposals.get(),
        corrupt_entries: m.corrupt_entries.get(),
        reopened_replicas: m.reopened_replicas.get(),
        retired_groups: m.retired_groups.get(),
        stalled_events: m.stalled_events.get(),
        snapshots_built: m.snapshots_built.get(),
    }
}

/// Count of conversation Raft proposals dropped (non-voter refusal, encode error, or unflushable shutdown).
pub fn dropped_proposals() -> u64 {
    crate::metrics::convo_raft().dropped_proposals.get()
}

/// Count of committed conversation Raft WAL entries that failed to decode or reassemble.
pub fn corrupt_entries() -> u64 {
    crate::metrics::convo_raft().corrupt_entries.get()
}

/// Count of fenced conversation Raft replicas reopened from durable state.
pub fn reopened_replicas() -> u64 {
    crate::metrics::convo_raft().reopened_replicas.get()
}

/// Count of closed conversation Raft groups retired and removed from WAL once replicated.
pub fn retired_groups() -> u64 {
    crate::metrics::convo_raft().retired_groups.get()
}

fn wal_lock(path: &Path) -> anyhow::Result<std::fs::File> {
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path)?;
    lock.try_lock().with_context(|| format!("conversation WAL lock is held at {}", path.display()))?;
    Ok(lock)
}

/// Move a closed conversation Raft WAL directory (`convo-raft`) cleanly from `from` to `to`
/// during a blue/green upgrade handover or rollback. Never silently skips when `to` already
/// exists: sets the stale destination aside with a warning and propagates any I/O error.
pub fn move_wal_dir(from: &Path, to: &Path) -> anyhow::Result<()> {
    move_wal_dir_checked(from, to, false)
}

/// [`move_wal_dir`], failing explicitly if `require_source` is true and `from` does not exist
/// (used on rollback so a missing/deleted WAL is never silently replaced with an empty log).
pub fn move_wal_dir_checked(from: &Path, to: &Path, require_source: bool) -> anyhow::Result<()> {
    if from == to { anyhow::ensure!(!require_source || from.is_dir(), "required WAL directory is absent"); return Ok(()); }
    #[derive(Serialize, Deserialize)]
    struct Move {
        from: PathBuf,
        to: PathBuf,
        generation: String,
        aside: PathBuf,
        complete: bool,
    }
    let source_dir = from.parent().context("WAL source has no parent")?;
    let target_dir = to.parent().context("WAL destination has no parent")?;
    std::fs::create_dir_all(target_dir)?;
    anyhow::ensure!(source_dir.is_dir() || !require_source, "missing WAL source directory {}", source_dir.display());
    let mut lock_paths = BTreeSet::new();
    for path in [from, to] {
        if let Some(dir) = path.parent().filter(|parent| parent.is_dir()) {
            lock_paths.insert(std::fs::canonicalize(dir)?.join(path.file_name().context("invalid WAL path")?).with_extension("move-lock"));
        }
    }
    let _locks = lock_paths.into_iter().map(|path| wal_lock(&path)).collect::<anyhow::Result<Vec<_>>>()?;
    let _owners = [from, to].into_iter().filter(|dir| dir.is_dir()).map(|dir| wal_lock(&dir.join(".wal-owner.lock"))).collect::<anyhow::Result<Vec<_>>>()?;
    let receipt = to.with_extension("incoming.json");
    let old: Option<Move> = match std::fs::read(&receipt) {
        Ok(bytes) => Some(serde_json::from_slice(&bytes).context("invalid WAL move journal")?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    let write = |record: &Move| save_atomic(&receipt, &serde_json::to_vec(record)?);
    let marker = |dir: &Path| dir.join(".wal-generation");
    if !from.try_exists()? {
        if let Some(mut record) = old {
            anyhow::ensure!(record.from == from && record.to == to && std::fs::read_to_string(marker(to))? == record.generation, "WAL move journal disagrees with destination generation");
            if !record.complete {
                crate::blobs::chunks::sync_dir(source_dir)?;
                crate::blobs::chunks::sync_dir(target_dir)?;
                record.complete = true;
                write(&record)?;
            }
            return Ok(());
        }
        anyhow::ensure!(!require_source, "required conversation WAL source {} is missing", from.display());
        return Ok(());
    }
    let generation = match std::fs::read_to_string(marker(from)) {
        Ok(id) => id,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let id = crate::util::new_id();
            save_atomic(&marker(from), id.as_bytes())?;
            id
        }
        Err(e) => return Err(e.into()),
    };
    let mut record = if let Some(old) = old.filter(|r| !r.complete) {
        anyhow::ensure!(old.from == from && old.to == to && old.generation == generation, "an unfinished WAL move names a different source generation");
        old
    } else {
        let record = Move { from: from.to_owned(), to: to.to_owned(), generation, aside: to.with_extension(format!("set-aside-{}", crate::util::new_id())), complete: false };
        write(&record)?;
        record
    };
    if to.try_exists()? {
        anyhow::ensure!(!record.aside.try_exists()?, "WAL destination changed while a move was incomplete");
        std::fs::rename(to, &record.aside)?;
        crate::blobs::chunks::sync_dir(target_dir)?;
    }
    std::fs::rename(from, to).with_context(|| format!("moving conversation WAL {} to {}", from.display(), to.display()))?;
    crate::blobs::chunks::sync_dir(target_dir)?;
    crate::blobs::chunks::sync_dir(source_dir)?;
    record.complete = true;
    write(&record)?;
    Ok(())
}

/// Persistent unique Raft node name for a `kiln server` installation (`<wal_dir>/node-id`).
/// Gives every full server its own deterministic member ID (`>= 2`) so starting multiple full
/// servers on different nodes never collides on member ID 1.
pub fn server_node_name(wal_dir: &Path) -> anyhow::Result<String> {
    std::fs::create_dir_all(wal_dir).with_context(|| format!("creating {}", wal_dir.display()))?;
    let path = wal_dir.join("node-id");
    use std::io::Write as _;
    let read = || -> anyhow::Result<String> {
        let raw = std::fs::read_to_string(&path)?;
        let name = raw.trim();
        anyhow::ensure!(!name.is_empty(), "empty conversation Raft node identity");
        Ok(name.to_owned())
    };
    match read() {
        Ok(name) => return Ok(name),
        Err(e) if e.downcast_ref::<std::io::Error>().is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) => {}
        Err(e) => return Err(e),
    }
    // Install once across concurrent starts. Preserve all UUID bits across hosts.
    let name = format!("server-{}", crate::util::new_id());
    let mut tmp = tempfile::NamedTempFile::new_in(wal_dir)?;
    tmp.write_all(name.as_bytes())?;
    tmp.as_file().sync_all()?;
    match tmp.persist_noclobber(&path) {
        Ok(_) => { crate::blobs::chunks::sync_dir(wal_dir)?; Ok(name) }
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => read(),
        Err(e) => Err(e.error.into()),
    }
}

/// Deterministic Raft node ID for a kiln node name (`"server"` -> `1`, every runner -> `>= 2`),
/// matching `crate::store::group::member_of` so every node in the fleet computes the exact same id.
pub fn node_id(name: &str) -> u64 {
    if name == "server" {
        return SERVER_ID;
    }
    crate::store::group::member_of(name)
}

/// Deterministic non-zero 128-bit `hyper-log` group id for `session`.
pub(crate) fn group_id(session: &str) -> u128 {
    let digest = sha2::Sha256::digest(session.as_bytes());
    let bytes = digest.as_slice().first_chunk::<16>().copied().unwrap_or([0; 16]);
    u128::from_be_bytes(bytes).max(1)
}

/// Deterministic shard worker index for `session` across `shards` (`>= 1`) worker threads, using
/// 64-bit FNV-1a over UTF-8 bytes so routing is O(session.len()), allocation-free, and uniform.
fn shard_of(session: &str, shards: usize) -> usize {
    const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0100_0000_01b3;
    let count = shards.max(1);
    if count == 1 {
        return 0;
    }
    let mut hash = FNV_OFFSET_BASIS;
    for &b in session.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    usize::try_from(hash % u64::try_from(count).unwrap_or(1)).unwrap_or(0)
}

fn shard_log_id(shard: u32) -> u128 {
    LOG_ID_BASE ^ u128::from(shard)
}

fn shard_path(dir: &Path, shard: u32) -> PathBuf {
    dir.join(format!("convo-raft-{shard:03}.log"))
}

/// CP-T3.2. The committed native package a specific successor may activate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoveIntent {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    leadership_only: bool,
    #[serde(default)]
    cancel: bool,
    #[serde(default)]
    ready: bool,
    epoch: u64,
    target: String,
    digest: String,
}

/// A durable vote for exactly one founding operation under this session id. The immutable
/// electorate includes disconnected enrolled replicas; a majority of one common roster intersects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Genesis {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    charter: Option<[u8; 32]>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    witnesses: Vec<u64>,
    index: u64,
    digest: [u8; 32],
    members: Vec<u64>,
}

impl Genesis {
    fn majority(&self, witnesses: &[u64]) -> bool {
        witnesses.len() > self.members.len() / 2 && witnesses.windows(2).all(|w| w.first() < w.last())
            && witnesses.iter().all(|id| self.members.binary_search(id).is_ok())
    }
}

/// One entry committed to a conversation's Raft log.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConvoEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    process_loss: Option<Box<super::custody::Certificate>>,
    /// Authenticated process incarnation selected for this new execution epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_run: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    reaffirm: bool,
    /// A seal carries its full electorate for a replica that received the new charter
    /// after the provisional opening bytes were committed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    seal_voters: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    genesis_charter: Option<[u8; 32]>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    genesis_members: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seal: Option<[u8; 32]>,
    // False creates a provisional identity. True publishes it after the founder has
    // verified remote durability; every replica can then answer start-status requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    opening: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native_move: Option<MoveIntent>,
    pub session: String,
    pub leader: String,
    #[serde(default)]
    pub epoch: u64,
    pub rows: Vec<Row>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<Policy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_from: Option<u64>,
}

/// Externally-tagged postcard mirror of [`Policy`] (no `skip_serializing_if`, which non-self-describing
/// binary codecs cannot reconstruct).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct BinPolicy {
    auto_failover: bool,
    faults: Option<u32>,
}

impl From<Policy> for BinPolicy {
    fn from(p: Policy) -> Self {
        Self { auto_failover: p.auto_failover, faults: p.faults }
    }
}

impl From<BinPolicy> for Policy {
    fn from(p: BinPolicy) -> Self {
        Self { auto_failover: p.auto_failover, faults: p.faults }
    }
}

#[derive(Serialize)]
struct BinMoveIntentRef<'a> {
    leadership_only: bool,
    cancel: bool,
    ready: bool,
    epoch: u64,
    target: &'a str,
    digest: &'a str,
}

#[derive(Deserialize)]
struct BinMoveIntent {
    leadership_only: bool,
    cancel: bool,
    ready: bool,
    epoch: u64,
    target: String,
    digest: String,
}

impl<'a> From<&'a MoveIntent> for BinMoveIntentRef<'a> {
    fn from(m: &'a MoveIntent) -> Self {
        Self { leadership_only: m.leadership_only, cancel: m.cancel, ready: m.ready, epoch: m.epoch, target: &m.target, digest: &m.digest }
    }
}

impl From<BinMoveIntent> for MoveIntent {
    fn from(m: BinMoveIntent) -> Self {
        Self { leadership_only: m.leadership_only, cancel: m.cancel, ready: m.ready, epoch: m.epoch, target: m.target, digest: m.digest }
    }
}

#[derive(Serialize)]
struct BinEventRowRef<'a> {
    session: &'a str,
    id: &'a str,
    seq: u64,
    at: i64,
    parent: Option<&'a str>,
    by: Option<&'a str>,
    kind: &'a str,
    level: Option<&'a str>,
    tool: Option<&'a str>,
    status: Option<&'a str>,
    text: &'a str,
    body: &'a str,
}

#[derive(Deserialize)]
struct BinEventRow {
    session: String,
    id: String,
    seq: u64,
    at: i64,
    parent: Option<String>,
    by: Option<String>,
    kind: String,
    level: Option<String>,
    tool: Option<String>,
    status: Option<String>,
    text: String,
    body: String,
}

impl<'a> From<&'a EventRow> for BinEventRowRef<'a> {
    fn from(e: &'a EventRow) -> Self {
        Self {
            session: &e.session,
            id: &e.id,
            seq: e.seq,
            at: e.at,
            parent: e.parent.as_deref(),
            by: e.by.as_deref(),
            kind: &e.kind,
            level: e.level.as_deref(),
            tool: e.tool.as_deref(),
            status: e.status.as_deref(),
            text: &e.text,
            body: &e.body,
        }
    }
}

impl From<BinEventRow> for EventRow {
    fn from(e: BinEventRow) -> Self {
        Self {
            session: e.session,
            id: e.id,
            seq: e.seq,
            at: e.at,
            parent: e.parent,
            by: e.by,
            kind: e.kind,
            level: e.level,
            tool: e.tool,
            status: e.status,
            text: e.text,
            body: e.body,
        }
    }
}

#[derive(Serialize)]
struct BinRecordRowRef<'a> {
    session: &'a str,
    source: &'a str,
    n: u64,
    end: u64,
    line: &'a str,
    kept: Option<&'a [u8]>,
}

#[derive(Deserialize)]
struct BinRecordRow {
    session: String,
    source: String,
    n: u64,
    end: u64,
    line: String,
    kept: Option<Vec<u8>>,
}

#[derive(Serialize)]
struct BinInboxRowRef<'a> {
    session: &'a str,
    family: &'a str,
    key: &'a [u8],
    value: Option<&'a [u8]>,
}

#[derive(Deserialize)]
struct BinInboxRow {
    session: String,
    family: String,
    key: Vec<u8>,
    value: Option<Vec<u8>>,
}

/// Externally-tagged postcard mirror of [`Row`] storing raw bytes for `RecordRow::kept` and
/// `InboxRow::{key, value}` (zero base64 inflation, append-only variant indices).
#[derive(Serialize)]
enum BinRowRef<'a> {
    Session {
        session: &'a str,
        info: Option<&'a str>,
        meta: Option<&'a str>,
        state: Option<&'a str>,
        changes: Option<&'a str>,
        epoch: Option<u64>,
        open: bool,
        at: i64,
    },
    Event(BinEventRowRef<'a>),
    Reset { session: &'a str, from: Option<u64>, at: i64 },
    Closed { session: &'a str, at: i64 },
    Record(BinRecordRowRef<'a>),
    RecordReset { session: &'a str, source: &'a str, at: i64 },
    Machine { session: &'a str, machine: &'a str },
    Inbox(BinInboxRowRef<'a>),
}

#[derive(Deserialize)]
enum BinRow {
    Session {
        session: String,
        info: Option<String>,
        meta: Option<String>,
        state: Option<String>,
        changes: Option<String>,
        epoch: Option<u64>,
        open: bool,
        at: i64,
    },
    Event(Box<BinEventRow>),
    Reset { session: String, from: Option<u64>, at: i64 },
    Closed { session: String, at: i64 },
    Record(Box<BinRecordRow>),
    RecordReset { session: String, source: String, at: i64 },
    Machine { session: String, machine: String },
    Inbox(Box<BinInboxRow>),
}

impl<'a> From<&'a Row> for BinRowRef<'a> {
    fn from(row: &'a Row) -> Self {
        match row {
            Row::Session { session, info, meta, state, changes, epoch, open, at } => Self::Session {
                session,
                info: info.as_deref(),
                meta: meta.as_deref(),
                state: state.as_deref(),
                changes: changes.as_deref(),
                epoch: *epoch,
                open: *open,
                at: *at,
            },
            Row::Event(e) => Self::Event(BinEventRowRef::from(e.as_ref())),
            Row::Reset { session, from, at } => Self::Reset { session, from: *from, at: *at },
            Row::Closed { session, at } => Self::Closed { session, at: *at },
            Row::Record(r) => Self::Record(BinRecordRowRef {
                session: &r.session,
                source: &r.source,
                n: r.n,
                end: r.end,
                line: &r.line,
                kept: r.kept.as_deref(),
            }),
            Row::RecordReset { session, source, at } => Self::RecordReset { session, source, at: *at },
            Row::Machine { session, machine } => Self::Machine { session, machine },
            Row::Inbox(i) => Self::Inbox(BinInboxRowRef {
                session: &i.session,
                family: &i.family,
                key: &i.key,
                value: i.value.as_deref(),
            }),
        }
    }
}

impl From<BinRow> for Row {
    fn from(row: BinRow) -> Self {
        match row {
            BinRow::Session { session, info, meta, state, changes, epoch, open, at } => Self::Session { session, info, meta, state, changes, epoch, open, at },
            BinRow::Event(e) => Self::Event(Box::new((*e).into())),
            BinRow::Reset { session, from, at } => Self::Reset { session, from, at },
            BinRow::Closed { session, at } => Self::Closed { session, at },
            BinRow::Record(r) => Self::Record(Box::new(RecordRow {
                session: r.session,
                source: r.source,
                n: r.n,
                end: r.end,
                line: r.line,
                kept: r.kept,
            })),
            BinRow::RecordReset { session, source, at } => Self::RecordReset { session, source, at },
            BinRow::Machine { session, machine } => Self::Machine { session, machine },
            BinRow::Inbox(i) => Self::Inbox(Box::new(InboxRow {
                session: i.session,
                family: i.family,
                key: i.key,
                value: i.value,
            })),
        }
    }
}

/// Externally-tagged postcard mirror of [`ConvoEntry`] serialized behind [`ENTRY_V3_MAGIC`] (`KCE3`).
#[derive(Serialize)]
struct BinConvoEntryRef<'a> {
    process_loss: Option<&'a super::custody::Certificate>,
    owner_run: Option<u64>,
    reaffirm: bool,
    seal_voters: &'a [u64],
    genesis_charter: Option<[u8; 32]>,
    genesis_members: &'a [u64],
    seal: Option<[u8; 32]>,
    opening: Option<bool>,
    native_move: Option<BinMoveIntentRef<'a>>,
    session: &'a str,
    leader: &'a str,
    epoch: u64,
    rows: Vec<BinRowRef<'a>>,
    policy: Option<BinPolicy>,
    claim_from: Option<u64>,
}

#[derive(Deserialize)]
struct BinConvoEntry {
    process_loss: Option<Box<super::custody::Certificate>>,
    owner_run: Option<u64>,
    reaffirm: bool,
    seal_voters: Vec<u64>,
    genesis_charter: Option<[u8; 32]>,
    genesis_members: Vec<u64>,
    seal: Option<[u8; 32]>,
    opening: Option<bool>,
    native_move: Option<BinMoveIntent>,
    session: String,
    leader: String,
    epoch: u64,
    rows: Vec<BinRow>,
    policy: Option<BinPolicy>,
    claim_from: Option<u64>,
}

impl<'a> From<&'a ConvoEntry> for BinConvoEntryRef<'a> {
    fn from(ce: &'a ConvoEntry) -> Self {
        Self {
            process_loss: ce.process_loss.as_deref(),
            owner_run: ce.owner_run,
            reaffirm: ce.reaffirm,
            seal_voters: &ce.seal_voters,
            genesis_charter: ce.genesis_charter,
            genesis_members: &ce.genesis_members,
            seal: ce.seal,
            opening: ce.opening,
            native_move: ce.native_move.as_ref().map(BinMoveIntentRef::from),
            session: &ce.session,
            leader: &ce.leader,
            epoch: ce.epoch,
            rows: ce.rows.iter().map(BinRowRef::from).collect(),
            policy: ce.policy.map(BinPolicy::from),
            claim_from: ce.claim_from,
        }
    }
}

impl From<BinConvoEntry> for ConvoEntry {
    fn from(ce: BinConvoEntry) -> Self {
        Self {
            process_loss: ce.process_loss,
            owner_run: ce.owner_run,
            reaffirm: ce.reaffirm,
            seal_voters: ce.seal_voters,
            genesis_charter: ce.genesis_charter,
            genesis_members: ce.genesis_members,
            seal: ce.seal,
            opening: ce.opening,
            native_move: ce.native_move.map(MoveIntent::from),
            session: ce.session,
            leader: ce.leader,
            epoch: ce.epoch,
            rows: ce.rows.into_iter().map(Row::from).collect(),
            policy: ce.policy.map(Policy::from),
            claim_from: ce.claim_from,
        }
    }
}

fn is_v3_entry(bytes: &[u8]) -> bool {
    bytes.starts_with(&ENTRY_V3_MAGIC) || bytes.starts_with(&CHUNK_V3_MAGIC)
}

fn measure_convo_entry_v3(entry: &ConvoEntry) -> anyhow::Result<usize> {
    let bin = BinConvoEntryRef::from(entry);
    let body = postcard::experimental::serialized_size(&bin).map_err(|e| anyhow::anyhow!("measuring KCE3 entry size: {e}"))?;
    ENTRY_V3_MAGIC.len().checked_add(body).context("KCE3 entry size overflow")
}

fn encode_convo_entry_v3(entry: &ConvoEntry) -> anyhow::Result<Vec<u8>> {
    let bin = BinConvoEntryRef::from(entry);
    let body = postcard::experimental::serialized_size(&bin).map_err(|e| anyhow::anyhow!("measuring KCE3 entry size: {e}"))?;
    let total = ENTRY_V3_MAGIC.len().checked_add(body).context("KCE3 entry size overflow")?;
    let mut out = Vec::new();
    out.try_reserve_exact(total)?;
    out.extend_from_slice(&ENTRY_V3_MAGIC);
    postcard::to_extend(&bin, out).map_err(|e| anyhow::anyhow!("encoding KCE3 entry: {e}"))
}

fn encode_convo_entry(entry: &ConvoEntry, v3: bool) -> anyhow::Result<Vec<u8>> {
    if v3 {
        encode_convo_entry_v3(entry)
    } else {
        serde_json::to_vec(entry).map_err(Into::into)
    }
}

fn decode_convo_entry(bytes: &[u8]) -> anyhow::Result<ConvoEntry> {
    if let Some(body) = bytes.strip_prefix(&ENTRY_V3_MAGIC) {
        let (bin, rest) = postcard::take_from_bytes::<BinConvoEntry>(body).map_err(|e| anyhow::anyhow!("decoding KCE3 entry: {e}"))?;
        anyhow::ensure!(rest.is_empty(), "trailing bytes in KCE3 entry");
        return Ok(bin.into());
    }
    serde_json::from_slice::<ConvoEntry>(bytes).map_err(Into::into)
}

fn decode_kcp3_part(bytes: &[u8]) -> Option<(u64, u32, u32, &[u8])> {
    let rest = bytes.strip_prefix(&CHUNK_V3_MAGIC)?;
    let (id_b, rest) = rest.split_first_chunk::<8>()?;
    let (part_b, rest) = rest.split_first_chunk::<4>()?;
    let (total_b, payload) = rest.split_first_chunk::<4>()?;
    Some((u64::from_be_bytes(*id_b), u32::from_be_bytes(*part_b), u32::from_be_bytes(*total_b), payload))
}

fn decode_entry_basis(bytes: &[u8]) -> anyhow::Result<(Vec<u64>, Option<[u8; 32]>)> {
    if let Some(body) = bytes.strip_prefix(&ENTRY_V3_MAGIC) {
        let (bin, rest) = postcard::take_from_bytes::<BinConvoEntry>(body).map_err(|e| anyhow::anyhow!("decoding KCE3 founding basis: {e}"))?;
        anyhow::ensure!(rest.is_empty(), "trailing bytes in KCE3 founding basis");
        return Ok((bin.genesis_members, bin.genesis_charter));
    }
    #[derive(Deserialize)]
    struct Basis {
        genesis_members: Vec<u64>,
        #[serde(default)]
        genesis_charter: Option<[u8; 32]>,
    }
    let basis: Basis = serde_json::from_slice(bytes)?;
    Ok((basis.genesis_members, basis.genesis_charter))
}

/// Inspect an unchunked founding frame and return `(epoch, sha256(frame))` iff it is a valid
/// sole-member unchartered opening entry for `(my_id, me)` whose publication seal (`opening: Some(true)`)
/// can be safely pipelined into the same Raft WAL flush right behind the opening entry.
fn sole_member_opening_seal_info(frame: &[u8], my_id: u64, me: &str, session: &str) -> Option<(u64, [u8; 32])> {
    let ce = decode_convo_entry(frame).ok()?;
    if ce.opening == Some(false)
        && ce.genesis_charter.is_none()
        && ce.genesis_members.as_slice() == [my_id]
        && ce.leader == me
        && ce.session == session
    {
        Some((ce.epoch, sha2::Sha256::digest(frame).into()))
    } else {
        None
    }
}

/// The enrollment authority signs one immutable witness set. The small local pin and
/// freeze move with this node's WAL. Enrollment owns the signed, potentially large history.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct NamePin {
    /// A migrated registrar may never forget that pre-existing holders must be consulted.
    #[serde(default)]
    needs_inventory: bool,
    registrar: Option<String>,
    frozen: bool,
    charter: Option<[u8; 32]>,
    /// Provisional slots present at the original registrar's atomic cutoff. The
    /// authenticated selected node is known even before its last WAL part arrives.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pending: BTreeMap<String, FrozenOrigin>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FrozenOrigin {
    selected: String,
    digest: Option<[u8;32]>,
}

struct NameCharter {
    digest: [u8; 32],
    voters: Vec<u64>,
    reserved: Arc<BTreeSet<String>>,
}

#[derive(Default)]
struct NameAdmission {
    required: bool,
    freezing: bool,
    pin: NamePin,
    active: Option<Arc<NameCharter>>,
    historical: Option<Arc<BTreeSet<String>>>,
}

impl NameAdmission {
    fn registrar_can_grant(&self, session: &str) -> bool {
        !self.pin.needs_inventory || self.historical.as_ref().is_some_and(|ids| !ids.contains(session))
    }

    fn certified(&self, session: &str, genesis: &Genesis, published: bool) -> bool {
        if !self.required { return true; }
        if let Some(charter) = &self.active {
            if genesis.charter == Some(charter.digest) {
                return genesis.members == charter.voters && !charter.reserved.contains(session);
            }
            // An original registrar witness can finish an operation across the cutoff
            // only for an id captured in its durable historical reservation set.
            if !charter.reserved.contains(session) { return false; }
        } else if self.pin.charter.is_some() || (self.pin.frozen && !published && !self.pin.pending.contains_key(session)) {
            return false;
        }
        genesis.charter.is_none() && self.pin.registrar.as_ref().is_some_and(|r| genesis.members.as_slice() == [node_id(r)])
    }
}

enum NameChange {
    Registrar(String),
    Freeze,
    Inventory,
    Historical { incomplete: bool, reserved: Arc<BTreeSet<String>> },
    Require([u8;32]),
    Install(Arc<NameCharter>),
}

/// Wire representation stored inside a single WAL/Raft entry. Normal entries encode directly as
/// `ConvoEntry` JSON (`Whole`); any single row whose encoded `ConvoEntry` exceeds `ENTRY_DATA_MAX`
/// is split into ordered `Part` chunks so arbitrarily large tool outputs never drop.
#[derive(Serialize, Deserialize)]
struct WirePart<'a> {
    chunk_id: u64,
    part: u32,
    total: u32,
    #[serde(borrow)]
    chunk_b64: std::borrow::Cow<'a, str>,
}

mod b64_bytes {
    use base64::Engine as _;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(&base64::display::Base64Display::new(v, &base64::engine::general_purpose::STANDARD))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<std::sync::Arc<Vec<u8>>, D::Error> {
        base64::engine::general_purpose::STANDARD.decode(String::deserialize(d)?).map(std::sync::Arc::new).map_err(serde::de::Error::custom)
    }
}

/// Partially reassembled oversized `ConvoEntry` awaiting remaining `WireEntry::Part` entries.
/// Tracks the Raft `term` of part 0 so any chunk stranded by a leader crash or step-down is
/// deterministically discarded on every replica the instant a new term commits its no-op entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct InFlightPart {
    #[serde(default)]
    term: u64,
    next_part: u32,
    total: u32,
    // A pinned checkpoint shares its immutable prefix with the live decoder.
    #[serde(with = "b64_bytes")]
    bytes: Arc<Vec<u8>>,
}

/// Committed session metadata as of `ConvoMachine::applied` (mirrors SQL `SESSION_UPSERT` COALESCE
/// semantics so snapshots never read uncommitted future metadata from `Store`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct AppliedSession {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    info: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    meta: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    changes: Option<String>,
    #[serde(default)]
    updated_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    closed_at: Option<i64>,
}

/// Snapshot payload transferred when a late-joining peer is behind the compacted Raft log.
/// Carries the FULL committed state at `at` (session metadata, closed marker, every event from
/// `seq == 0`, every harness record source/line, and every inbox family row) so the peer can
/// resume directly without missing history or applying out-of-order rows.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct ConvoImage {
    #[serde(default,skip_serializing_if="Option::is_none")]
    configuration: Option<Conf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    genesis: Option<Genesis>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    founding_index: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native_move: Option<MoveIntent>,
    /// CP-T3.2. The last hand-over given up, so a member that catches up later learns it too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    abandoned_move: Option<MoveIntent>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    in_flight_parts: BTreeMap<u64, InFlightPart>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_run: Option<u64>,
    #[serde(default)]
    owner_term: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    policy: Option<Policy>,
    session: String,
    leader: String,
    epoch: u64,
    rows: Vec<Row>,
}

/// Persisted shard + WAL group id mapping kept in `<dir>/sessions.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct SessionSlot {
    shard: u32,
    gid: u128,
}

fn default_true() -> bool {
    true
}

/// A terminal image's durable consensus identity. It can reconstitute a compacted
/// WAL slot so a member enrolled after closure can still catch up.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct TerminalGroup {
    session: String,
    index: u64,
    term: u64,
    hard: Vec<u8>,
    members: Vec<u64>,
    #[serde(default = "default_true")]
    can_serve_late: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    genesis: Option<[u8; 32]>,
    /// Unreachable or forgotten/removed peers that had not confirmed `close_idx` before retirement:
    /// preserved so any returning stale RPC receives `KRT1` (and triggers terminal restore when
    /// eligible) without re-spawning or committing divergent entries.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    unconfirmed_members: Vec<u64>,
}

impl TerminalGroup {
    fn recognizes(&self, peer: u64) -> bool {
        self.members.contains(&peer) || self.unconfirmed_members.contains(&peer)
    }
}

fn krt1_context(genesis: Option<[u8; 32]>) -> Vec<u8> {
    let mut ctx = Vec::with_capacity(4 + usize::from(genesis.is_some()) * 32);
    ctx.extend_from_slice(b"KRT1");
    if let Some(d) = genesis {
        ctx.extend_from_slice(&d);
    }
    ctx
}

fn is_krt1_context(ctx: &[u8]) -> bool {
    ctx == b"KRT1" || (ctx.len() == 36 && ctx.starts_with(b"KRT1"))
}

/// Non-retired follower/learner probe asking voters or a `TerminalGroup` for commit heartbeat +
/// `KRT1` confirmation. Kept distinct from `KRT1` terminal notices so two retired `TerminalGroup`s
/// can never ping-pong notices at each other.
fn krtq_context(genesis: Option<[u8; 32]>) -> Vec<u8> {
    let mut ctx = Vec::with_capacity(4 + usize::from(genesis.is_some()) * 32);
    ctx.extend_from_slice(b"KRTQ");
    if let Some(d) = genesis {
        ctx.extend_from_slice(&d);
    }
    ctx
}

fn is_krtq_context(ctx: &[u8]) -> bool {
    ctx == b"KRTQ" || (ctx.len() == 36 && ctx.starts_with(b"KRTQ"))
}

fn retry_wait_ns(rto: Duration, shift: u32, gid: u128) -> u64 {
    let base = if rto.is_zero() { RTO_UNMEASURED } else { rto };
    let delay = base.saturating_mul(1u32 << shift.min(6));
    // Deterministic SplitMix64 draw seeded from `(gid, shift)` so concurrent retries across
    // groups spread across `[0.5 * delay, 1.0 * delay]` without introducing unit-test flakiness.
    let mut x = (gid as u64)
        ^ ((gid >> 64) as u64)
        ^ u64::from(shift).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    let spread = hyper_timing::backoff::spread(delay, x);
    u64::try_from(spread.as_nanos()).unwrap_or(u64::MAX)
}

fn kcl1_context(at: i64, genesis: Option<[u8; 32]>) -> Vec<u8> {
    let mut ctx = Vec::with_capacity(12 + usize::from(genesis.is_some()) * 32);
    ctx.extend_from_slice(b"KCL1");
    ctx.extend_from_slice(&at.to_be_bytes());
    if let Some(d) = genesis {
        ctx.extend_from_slice(&d);
    }
    ctx
}

fn parse_kcl1_context(ctx: &[u8]) -> Option<(i64, Option<[u8; 32]>)> {
    if !ctx.starts_with(b"KCL1") || (ctx.len() != 12 && ctx.len() != 44) {
        return None;
    }
    let at_bytes: [u8; 8] = ctx.get(4..12)?.try_into().ok()?;
    let at = i64::from_be_bytes(at_bytes);
    let genesis = if ctx.len() == 44 {
        let g: [u8; 32] = ctx.get(12..44)?.try_into().ok()?;
        Some(g)
    } else {
        None
    };
    Some((at, genesis))
}

fn liveness_path_rto(liveness: &crate::liveness::Shared, peer: u64) -> Duration {
    liveness
        .with(|l| {
            let granularity = u64::try_from(l.granularity()?.as_nanos()).unwrap_or(u64::MAX);
            let tail = l.round_trip(peer)?.tail_ns(granularity)?;
            Some(Duration::from_nanos(tail).saturating_add(l.flush_mean().unwrap_or(Duration::ZERO)))
        })
        .flatten()
        .unwrap_or(RTO_UNMEASURED)
}

/// Durable per-session state machine checkpoint kept in `meta.db` beside `segments/wal-*.seg` so
/// restarts recover exact `(durable_point, configuration, epoch, leader_name, applied_session,
/// closed_at_index)` both before and after WAL compaction. Holds lightweight metadata only —
/// conversation rows live durably in `Store` (fsynced before advancing `durable`).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SavedConvo {
    #[serde(default,skip_serializing_if="Option::is_none")]
    electorate_origin: Option<Arc<(u64,Conf)>>,
    /// Validated on this member under its original, authenticated namespace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    verified_genesis: Option<[u8;32]>,
    #[serde(default)]
    name_vote: Option<[u8;32]>,
    #[serde(default)]
    legacy_authorized: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    genesis: Option<Genesis>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    founding_index: Option<u64>,
    #[serde(default)]
    founding_barrier: FoundingBarrier,
    #[serde(default)]
    projected: Option<(u64, u64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native_move: Option<MoveIntent>,
    /// CP-T3.2. The last hand-over given up, so a member that catches up later learns it too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    abandoned_move: Option<MoveIntent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_run: Option<u64>,
    #[serde(default)]
    owner_term: u64,
    #[serde(default)]
    recovery_image: Option<SavedImage>,
    #[serde(default)]
    chunked_through: u64,
    #[serde(default)]
    v3_through: u64,
    #[serde(default)]
    founded: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    policy: Option<Policy>,
    session: String,
    leader_name: String,
    epoch: u64,
    index: u64,
    term: u64,
    conf: Conf,
    #[serde(default)]
    applied_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    closed_at_index: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    applied_session: Option<AppliedSession>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    in_flight_parts: BTreeMap<u64, InFlightPart>,
    /// Members removed via F-02 `RemoveNode` (persisted append-only so restarts before retirement
    /// still preserve them in `TerminalGroup::unconfirmed_members`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    removed_members: Vec<u64>,
    /// True when this checkpoint belongs to an opt-in stateless witness replica (skips SQLite
    /// projection recovery and refuses non-witness promotion without a full `install`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    witness: bool,
}

struct SnapshotJob {
    message: Message,
    session: String,
    to_name: String,
    path: PathBuf,
    id: u64,
    total: u32,
}

impl SnapshotJob {
    fn stage(self) -> anyhow::Result<SnapshotSend> {
        let Self { message, session, to_name, path, id, total } = self;
        let index = message.snapshot.as_deref().and_then(|s| s.metadata.as_ref()).context("snapshot has no index")?.index;
        let term = message.term;
        let to_id = message.to;
        let bytes = message.encode_to_vec();
        drop(message);
        let source = SnapshotSource::new(bytes, &path)?;
        Ok(SnapshotSend { session, to_name, to_id, index, term, id, part: 0, total, source })
    }
}

struct SnapshotSend {
    session: String,
    to_id: u64,
    to_name: String,
    source: SnapshotSource,
    index: u64,
    term: u64,
    id: u64,
    part: u32,
    total: u32,
}

/// Keep at most one frame per waiting peer in memory. Larger Raft envelopes are
/// spooled beside the WAL and their anonymous file is reclaimed on cancel or crash.
enum SnapshotSource {
    Frame(Vec<u8>),
    Spool { file: std::fs::File, len: usize, checksums: Vec<u32> },
}

impl SnapshotSource {
    fn new(bytes: Vec<u8>, state_path: &Path) -> anyhow::Result<Self> {
        use std::io::Write as _;
        if bytes.len() <= WIRE_PART_MAX { return Ok(Self::Frame(bytes)); }
        let dir = state_path.parent().context("conversation state has no directory")?;
        let len = bytes.len();
        anyhow::ensure!(crate::observe::disk_free(dir).is_some_and(|free| free >= u64::try_from(len).unwrap_or(u64::MAX)), "insufficient disk space for outgoing snapshot");
        let mut file = tempfile::tempfile_in(dir)?;
        // CP-T3.2. Keep the same per-spilled-buffer CRC as harness::spill. The
        // authenticated wire carries the original bytes and needs no new format.
        let frames = bytes.chunks(WIRE_PART_MAX - WIRE_CHUNK_HDR);
        let mut checksums = Vec::new();
        checksums.try_reserve_exact(frames.len())?;
        for frame in frames { checksums.push(crc32fast::hash(frame)); file.write_all(frame)?; }
        Ok(Self::Spool { file, len, checksums })
    }
}

impl SnapshotSend {
    /// Only materialize the next disk frame after its exact queue credit is available.
    fn has_credit(&self, queue: &crate::memory::queue::Sender<Outgoing>) -> bool {
        let held = queue.held();
        if held == 0 { return true; }
        let bytes = match &self.source {
            SnapshotSource::Frame(bytes) => bytes.capacity(),
            SnapshotSource::Spool { len, .. } => {
                let stride = WIRE_PART_MAX - WIRE_CHUNK_HDR;
                let start = usize::try_from(self.part).unwrap_or(usize::MAX).saturating_mul(stride);
                len.saturating_sub(start).min(stride).saturating_add(WIRE_CHUNK_HDR)
            }
        };
        let weight = size_of::<Outgoing>().saturating_add(self.session.len()).saturating_add(self.to_name.len()).saturating_add(bytes);
        held.saturating_add(weight) <= queue.bound()
    }

    fn frame(&mut self) -> anyhow::Result<Outgoing> {
        use std::io::{Read as _, Seek as _};
        let bytes = match &mut self.source {
            SnapshotSource::Frame(bytes) => std::mem::take(bytes),
            SnapshotSource::Spool { file, len, checksums } => {
                let size = WIRE_PART_MAX - WIRE_CHUNK_HDR;
                let start = usize::try_from(self.part)?.checked_mul(size).context("snapshot offset overflow")?;
                let take = len.checked_sub(start).context("invalid snapshot offset")?.min(size);
                let mut out = Vec::with_capacity(WIRE_CHUNK_HDR + take);
                out.extend_from_slice(&WIRE_CHUNK_MAGIC);
                out.extend_from_slice(&self.id.to_be_bytes());
                out.extend_from_slice(&self.part.to_be_bytes());
                out.extend_from_slice(&self.total.to_be_bytes());
                out.resize(WIRE_CHUNK_HDR + take, 0);
                file.seek(std::io::SeekFrom::Start(u64::try_from(start)?))?;
                let payload = out.get_mut(WIRE_CHUNK_HDR..).context("snapshot frame has no payload")?;
                file.read_exact(payload)?;
                anyhow::ensure!(checksums.get(usize::try_from(self.part)?) == Some(&crc32fast::hash(payload)), "outgoing snapshot spool checksum mismatch");
                out
            }
        };
        Ok(Outgoing { session: self.session.clone(), to_id: self.to_id, to_name: self.to_name.clone(), bytes, is_snapshot: true, snapshot_last: self.part + 1 == self.total })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SavedImage { index: u64, term: u64, digest: String, #[serde(default)] content_named: bool }

impl SavedImage {
    fn path(&self, state: &Path) -> PathBuf {
        if self.content_named { state.with_extension(format!("image-{}-{}-{}", self.index, self.term, self.digest)) }
        else { state.with_extension(format!("image-{}-{}", self.index, self.term)) }
    }
}

/// An outgoing Raft message produced by a session's Raft group for a specific peer node.
#[derive(Debug, Clone)]
pub struct Outgoing {
    pub session: String,
    pub to_id: u64,
    pub to_name: String,
    pub bytes: Vec<u8>,
    /// True for `MsgSnapshot` frames (including split `KRC1` snapshot chunks) so transport reports
    /// real enqueue/delivery status back to Raft via [`Manager::report_snapshot`].
    pub is_snapshot: bool,
    /// True on the final frame of a snapshot bundle (single-frame or last `KRC1` chunk) so
    /// transport reports `report_snapshot(..., true)` only once every frame was actually sent.
    pub snapshot_last: bool,
}

impl crate::memory::queue::Weigh for Outgoing {
    fn weight(&self) -> usize {
        size_of::<Self>().saturating_add(self.session.capacity()).saturating_add(self.to_name.capacity()).saturating_add(self.bytes.capacity())
    }
}

/// Ownership transition emitted by [`Manager::failover_events`] when a session's Raft group changes
/// leadership (e.g. automatic election after leader crash, or returning old leader stepping down).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailoverEvent {
    /// This node won a Raft election for a live session previously owned by `previous_leader`,
    /// claimed `new_epoch` durably in Raft, and must now resume harness + inbox execution locally.
    Claimed {
        session: String,
        new_epoch: u64,
        previous_leader: String,
        term: u64,
    },
    /// This node lost Raft leadership for `session` to `new_leader` at `new_epoch` and must fence
    /// its stale local harness + inbox so it cannot act under the superseded ownership epoch.
    LostLeadership {
        session: String,
        new_epoch: u64,
        new_leader: String,
        term: u64,
    },
}

/// Typed error returned when a commit/open cannot be confirmed by the required quorum or
/// remote copy holders (e.g. single-copy peer temporarily offline). Classified explicitly by
/// `agent::drive_session_ownership` so recovery parks event-driven instead of retry-storming.
#[derive(Debug, Clone)]
pub(crate) struct Unconfirmable(pub(crate) String);

impl std::fmt::Display for Unconfirmable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unconfirmable {}

/// Read-only on-disk anti-resurrection check covering conversation Raft's durable close layers:
/// `archive/<gid>.json` (retired terminal group) and `pending-closes.json` (durable close intent).
pub(crate) fn has_durable_close_on_disk(wal_dir: &Path, session: &str) -> bool {
    let archive = wal_dir.join("archive").join(format!("{:032x}.json", group_id(session)));
    if archive.is_file() {
        return true;
    }
    let pending = wal_dir.join("pending-closes.json");
    if let Ok(bytes) = std::fs::read(&pending)
        && let Ok(map) = serde_json::from_slice::<BTreeMap<String, i64>>(&bytes)
        && map.contains_key(session)
    {
        return true;
    }
    false
}

/// Public view of one session's Raft group (exposed on `/healthz/server` and `/api/convo/raft`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupStatus {
    /// A healthy provider remains on its committed execution node during disk handover.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub execution_held: bool,
    /// This local unpublished origin cannot acquire enough votes for the requested name.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub name_conflict: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflicting_start_request: Option<String>,
    /// Durable session identity is known, but its WAL or projection cannot yet authorize work.
    #[serde(default)]
    pub recovering: bool,
    /// Present only for the committed destination and its exact new custody epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_move_digest: Option<String>,
    #[serde(default)]
    pub native_move_ready: bool,
    /// CP-T3.2. The hand-over its old leader gave up at this epoch: whoever waits on it is told.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abandoned_move: Option<AbandonedMove>,
    #[serde(default)]
    pub founded: bool,
    /// Bugbash #15: true once `Row::Closed` has been applied to this conversation's Raft state
    /// machine (strictly monotonic; closed groups never accept new work or failover claims).
    #[serde(default)]
    pub closed: bool,
    pub session: String,
    pub node: String,
    pub node_id: u64,
    pub is_leader: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Last committed execution owner in the Raft log (even while a restarted owner's
    /// term-reclaim `propose_claim` is still in flight and `owner` is temporarily `None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub committed_owner: Option<String>,
    /// Previous committed execution owner before the latest epoch takeover (used to detect
    /// same-machine re-election so `Carry::Native` succeeds in place).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_owner: Option<String>,
    pub leader_id: u64,
    pub leader_name: Option<String>,
    pub term: u64,
    pub applied: u64,
    pub epoch: u64,
    pub voters: Vec<u64>,
    pub learners: Vec<u64>,
    /// True when this local replica is an opt-in stateless witness voter.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub witness: bool,
    /// True while [`hyper_raft::FlappingDetector`] observes rapid term/leader churn (telemetry only).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub flapping: bool,
    /// Physical peer IDs currently flagged [`hyper_liveness::GroupState::Wedged`] by [`GroupHealth`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wedged_peers: Vec<u64>,
}

/// CP-T3.2. A hand-over its old leader gave up: the epoch it was asked at, its target and the
/// staged package's digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbandonedMove {
    pub epoch: u64,
    pub target: String,
    pub digest: String,
}

/// Read every inbox family row for `session` from `store` — BOTH live rows (`value: Some(..)`)
/// and delete tombstones (`value: None`), ordered oldest-first by `rev` — so the session's leader
/// replicates both accepted-message custody AND delivery cleanup through Raft for zero-duplication
/// failover (delivered pending rows are deleted on followers instead of re-delivering).
pub fn session_inbox_rows(store: &Store, session: &str) -> anyhow::Result<Vec<Row>> {
    let entries = store.inbox_session_all(session)?;
    let mut rows = Vec::with_capacity(entries.len());
    for (family, key, value) in entries {
        rows.push(Row::Inbox(Box::new(InboxRow {
            session: session.to_owned(),
            family,
            key,
            value,
        })));
    }
    Ok(rows)
}

/// Exact committed frontier handed to an off-thread snapshot worker so snapshots are built off the
/// shared `"kiln-convo-raft"` owner thread and reflect the EXACT state at `at` (never leaking
/// uncommitted rows written ahead to `Store`).
struct SnapshotSpec {
    genesis: Option<Genesis>,
    founding_index: Option<u64>,
    native_move: Option<MoveIntent>,
    abandoned_move: Option<MoveIntent>,
    in_flight_parts: BTreeMap<u64, InFlightPart>,
    owner_run: Option<u64>,
    owner_term: u64,
    policy: Option<Policy>,
    session: String,
    store: Store,
    leader_name: String,
    epoch: u64,
    at: Point,
    conf: ConfState,
    applied_session: Option<AppliedSession>,
}

fn build_snapshot_bytes(spec: SnapshotSpec, committed: Receiver<anyhow::Result<Vec<Row>>>) -> Result<Vec<u8>, String> {
    let mut rows = committed.recv().map_err(|_| "pinned conversation snapshot reader stopped")?.map_err(|e| format!("reading committed snapshot: {e:#}"))?;
    let original = rows.len();
    let additional = 1 + usize::from(spec.applied_session.is_some()) + usize::from(spec.applied_session.as_ref().is_some_and(|s| s.closed_at.is_some())) + usize::from(!spec.leader_name.is_empty());
    rows.try_reserve_exact(additional).map_err(|e| e.to_string())?;
    let snap_at = spec.applied_session.as_ref().map_or(0, |s| s.updated_at);
    // Clear any stale pre-snapshot events on the installing replica before replaying the exact
    // committed timeline at `spec.at`.
    rows.push(Row::Reset { session: spec.session.clone(), from: None, at: snap_at });
    if let Some(sess) = spec.applied_session {
        rows.push(Row::Session {
            session: spec.session.clone(),
            info: sess.info,
            meta: sess.meta,
            state: sess.state,
            changes: sess.changes,
            epoch: Some(spec.epoch),
            open: sess.closed_at.is_none(),
            at: sess.updated_at,
        });
        if let Some(at) = sess.closed_at {
            rows.push(Row::Closed { session: spec.session.clone(), at });
        }
    }
    let header = rows.len() - original;
    rows.rotate_right(header);
    if !spec.leader_name.is_empty() {
        rows.push(Row::Machine { session: spec.session.clone(), machine: spec.leader_name.clone() });
    }
    let img = ConvoImage { configuration:Some(Conf::from(&spec.conf)), genesis: spec.genesis, founding_index: spec.founding_index, native_move: spec.native_move, abandoned_move: spec.abandoned_move, in_flight_parts: spec.in_flight_parts, owner_run:spec.owner_run, owner_term: spec.owner_term, policy: spec.policy, session: spec.session, leader: spec.leader_name, epoch: spec.epoch, rows };
    // Large images run through an off-owner counting writer once to reserve their exact
    // wire size. Escaped event bodies and partial-command base64 cannot double the allocation.
    let estimate = img.rows.iter().map(Row::bytes).fold(0usize, usize::saturating_add);
    let size = if estimate > WIRE_PART_MAX || !img.in_flight_parts.is_empty() { crate::memory::queue::json_bytes(&img) } else { estimate };
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(size).map_err(|e| e.to_string())?;
    serde_json::to_writer(&mut bytes, &img).map_err(|e| format!("conversation Raft snapshot failed to encode: {e}"))?;
    Ok(bytes)
}

/// Whether `row` is a `Row::Session` whose `info.target` explicitly names a different runner than
/// the transport-authenticated `authenticated_leader` (enforced both on group creation AND on apply
/// so an entry-less heartbeat can never bypass custody isolation).
fn info_violates_sender_custody(info: Option<&str>, authenticated_leader: &str) -> bool {
    if authenticated_leader.is_empty() { return true; }
    #[derive(Deserialize)]
    struct Target<'a> { #[serde(borrow)] target: std::borrow::Cow<'a, str> }
    let Some(target) = info.and_then(|raw| serde_json::from_str::<Target<'_>>(raw).ok()) else { return false; };
    let node = target.target.strip_prefix("agent:").unwrap_or(&target.target).trim();
    !node.is_empty() && node != "local" && node != authenticated_leader
}

fn row_violates_sender_custody(row: &Row, authenticated_leader: &str) -> bool {
    let info = if let Row::Session { info, .. } = row { info.as_deref() } else { None };
    info_violates_sender_custody(info, authenticated_leader)
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn valid_row(row: &Row, session: &str, leader: &str, epoch: u64) -> bool {
    row.session() == session && !row_violates_sender_custody(row, leader) &&
        !matches!(row, Row::Inbox(inbox) if (crate::harness::inbox::FAMILIES.whose)(&inbox.family, &inbox.key) != Some(session.as_bytes())) &&
        !matches!(row, Row::Session { epoch: Some(sent), .. } if *sent != epoch)
}


/// Per-session state machine backed by this node's local Turso conversation [`Store`] and a tiny
/// metadata checkpoint stored in `meta.db` beside `segments/wal-*.seg`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
enum FoundingBarrier {
    #[default]
    Local,
    RemoteCopy,
    VotingFleet,
}

struct ConvoMachine {
    electorate_origin: Arc<(u64,Conf)>,
    local_id: u64,
    verified_genesis: Option<[u8;32]>,
    name_vote: Option<[u8;32]>,
    legacy_authorized: bool,
    names: Arc<parking_lot::RwLock<NameAdmission>>,
    genesis: Option<Genesis>,
    founding_index: Option<u64>,
    // Local founding promise persisted before the WAL slot is published. A restart without
    // peer discovery cannot turn a promised remote receipt into a local-only receipt.
    founding_barrier: FoundingBarrier,
    projected: Option<(u64, u64)>,
    native_move: Option<MoveIntent>,
    /// CP-T3.2. The last hand-over given up, so a member that catches up later learns it too.
    abandoned_move: Option<MoveIntent>,
    owner_run: Option<u64>,
    owner_term: u64,
    recovery_image: Option<SavedImage>,
    recovery_rows: Option<Vec<Row>>,
    chunked_through: u64,
    v3_through: u64,
    founded: bool,
    policy: Option<Policy>,
    session: String,
    /// Authenticated leader name for this Raft group (bound to the Raft group's transport-verified
    /// leader rather than an unverified string inside an entry).
    leader_name: String,
    /// Previous committed execution owner prior to the latest epoch takeover (in-memory).
    previous_owner: Option<String>,
    epoch: u64,
    /// Raft applied index at which `Row::Closed` was applied (monotonic; never cleared).
    closed_at_index: Option<u64>,
    store: Option<Store>,
    applied: Point,
    durable: Point,
    configuration: ConfState,
    gid: u128,
    meta: Arc<MetaStore>,
    state_file: PathBuf,
    /// Actual cumulative bytes applied (real size signal for `hyper-durable` compaction ratio).
    applied_bytes: u64,
    applied_session: Option<AppliedSession>,
    /// Multi-part chunks currently being reassembled for single rows exceeding `ENTRY_DATA_MAX`.
    in_flight_parts: BTreeMap<u64, InFlightPart>,
    /// Members removed via `ConfChangeType::RemoveNode` (persisted in `SavedConvo`).
    removed_members: BTreeSet<u64>,
    /// Pre-built snapshot image produced off the shared owner thread, swapped in O(1) inside `image()`.
    prepared_image: Option<(Point, ConfState, Vec<u8>)>,
    /// Verified on-disk `recovery_image` floor (`(wal_start, Point)`) recorded when
    /// `recover_projection` accepts a SQLite projection ahead of `self.applied` on a compacted
    /// WAL (`holds == true`). Used lazily in `ConvoMachine::image()` only while SQLite remains
    /// ahead of `self.applied` (`projected > applied`), avoiding RAM pinning across idle reopened
    /// groups (Amphora §7.6).
    reopen_fallback: Option<(u64, Point)>,
    /// Explicit opt-in stateless witness flag (`SavedConvo::witness`). Kept strictly `false` on
    /// non-executing server voters (`local_exec = false`) so local UI reads and `KGW2` stay intact.
    witness: bool,
    #[cfg(test)]
    fail_next_persist: Arc<AtomicBool>,
}

impl ConvoMachine {
    fn published(&self) -> bool {
        self.founded && self.founding_index.is_none() && self.genesis.as_ref().map_or(self.legacy_authorized, |g|
            self.verified_genesis == Some(g.digest) || (g.majority(&g.witnesses) && self.names.read().certified(&self.session, g, true)))
    }

    fn may_publish(&self, g: &Genesis) -> bool { self.names.read().certified(&self.session, g, self.founding_index.is_none()) }

    // This durable, local vote never rides in images. A joined or repaired member can
    // acknowledge the winning log without voting for two different origins of the same id.
    fn record_name_vote(&mut self) -> Result<(), Fatal> {
        // An unsealed original-registrar candidate absent from its signed cutoff never
        // received that registrar's vote. Keep the exact opening bytes and selected node.
        // The new immutable electorate can now safely vote for that same digest.
        if self.founding_index.is_some() && let Some(g) = self.genesis.as_mut().filter(|g| g.charter.is_none()) {
            let n = self.names.read();
            if let Some(next) = n.active.as_ref() && !next.reserved.contains(&self.session)
                && n.pin.registrar.as_ref().is_some_and(|r| g.members.as_slice() == [node_id(r)]) {
                g.charter = Some(next.digest);
                g.members.clone_from(&next.voters);
                drop(n);
                self.save_checkpoint()?;
            }
        }
        let Some(g) = self.genesis.as_ref() else { return Ok(()) };
        if self.founding_index.is_none() {
            // Once sealed, this exact session can keep running if the fleet directory
            // or historical-name cache becomes unavailable. New sessions still need it.
            if self.verified_genesis != Some(g.digest) && g.majority(&g.witnesses) {
                let n = self.names.read();
                if n.required && n.certified(&self.session, g, true) {
                    self.verified_genesis = Some(g.digest);
                    drop(n);
                    return self.save_checkpoint();
                }
            }
            return Ok(());
        }
        if self.name_vote.is_some() || g.members.binary_search(&self.local_id).is_err() { return Ok(()); }
        let n = self.names.read();
        if !n.certified(&self.session, g, false) { return Ok(()); }
        if n.required && g.charter.is_none() && !n.pin.frozen && !n.registrar_can_grant(&self.session) { return Ok(()); }
        if n.required && n.pin.frozen && g.charter.is_none() {
            let allowed = n.pin.pending.get(&self.session).is_some_and(|slot|
                slot.selected == self.leader_name && slot.digest.is_none_or(|old| old == g.digest));
            if !allowed { return Ok(()); }
        }
        self.name_vote = Some(g.digest);
        drop(n);
        self.save_checkpoint()
    }
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn open(session: String, gid: u128, meta: Arc<MetaStore>, names: Arc<parking_lot::RwLock<NameAdmission>>, local_id: u64, opening: Option<(String, ConfState)>, store: Option<Store>, state_file: PathBuf) -> anyhow::Result<Self> {
        Self::open_with_witness(session, gid, meta, names, local_id, opening, store, state_file, false)
    }

    #[allow(clippy::too_many_arguments)]
    fn open_with_witness(session: String, gid: u128, meta: Arc<MetaStore>, names: Arc<parking_lot::RwLock<NameAdmission>>, local_id: u64, opening: Option<(String, ConfState)>, store: Option<Store>, state_file: PathBuf, witness: bool) -> anyhow::Result<Self> {
        let names_required = names.read().required;
        Self::open_with_required(session, gid, meta, names, names_required, local_id, opening, None, true, store, state_file, witness)
    }

    #[allow(clippy::too_many_arguments)]
    fn open_with_required(
        session: String,
        gid: u128,
        meta: Arc<MetaStore>,
        names: Arc<parking_lot::RwLock<NameAdmission>>,
        names_required: bool,
        local_id: u64,
        opening: Option<(String, ConfState)>,
        founding: Option<FoundingBarrier>,
        persist_initial: bool,
        store: Option<Store>,
        state_file: PathBuf,
        witness: bool,
    ) -> anyhow::Result<Self> {
        if let Some(raw) = meta.load_checkpoint_bytes(gid, &state_file)? {
            let saved: SavedConvo = serde_json::from_slice(&raw).with_context(|| format!("decoding checkpoint for {session} ({gid:032x})"))?;
            let at = Point { index: saved.index, term: saved.term };
            anyhow::ensure!(saved.session == session, "conversation checkpoint names a different session");
            anyhow::ensure!(saved.recovery_image.as_ref().is_none_or(|image| valid_digest(&image.digest)), "invalid conversation recovery-image digest");
            // Never allow silently promoting a stateless witness checkpoint into a full
            // SQLite-backed non-witness replica without a full `StateMachine::install`.
            anyhow::ensure!(!saved.witness || witness, "refusing to reopen stateless witness checkpoint for {session} as non-witness without full snapshot install");
            let is_witness = saved.witness || witness;
            if !is_witness {
                store.as_ref().context("conversation store unavailable")?.begin_raft_projection(&session, at.index)?;
            }
            return Ok(Self {
                electorate_origin: saved.electorate_origin.unwrap_or_else(|| Arc::new((saved.index, saved.conf.clone()))),
                local_id,
                name_vote: saved.name_vote,
                verified_genesis: saved.verified_genesis,
                legacy_authorized: saved.legacy_authorized.unwrap_or(saved.genesis.is_none() && saved.founded.unwrap_or(saved.index != 0)),
                names,
                genesis: saved.genesis,
                founding_barrier: saved.founding_barrier,
                founding_index: saved.founding_index,
                projected: if is_witness { None } else { saved.projected },
                native_move: saved.native_move,
                abandoned_move: saved.abandoned_move,
                owner_run: saved.owner_run,
                owner_term: saved.owner_term,
                recovery_image: saved.recovery_image,
                recovery_rows: None,
                chunked_through: saved.chunked_through,
                v3_through: saved.v3_through,
                founded: saved.founded.unwrap_or(saved.applied_bytes != 0 && saved.in_flight_parts.is_empty()),
                policy: saved.policy,
                session,
                leader_name: saved.leader_name,
                previous_owner: None,
                epoch: saved.epoch,
                closed_at_index: saved.closed_at_index,
                store,
                applied: at,
                durable: at,
                configuration: (&saved.conf).into(),
                gid,
                meta,
                state_file,
                applied_bytes: saved.applied_bytes,
                applied_session: saved.applied_session,

                in_flight_parts: saved.in_flight_parts,
                removed_members: saved.removed_members.into_iter().collect(),
                prepared_image: None,
                reopen_fallback: None,
                witness: is_witness,
                #[cfg(test)]
                fail_next_persist: Arc::new(AtomicBool::new(false)),
            });
        }
        let (default_leader, initial_conf) = opening.with_context(|| format!("saved conversation {session} is missing its ownership checkpoint"))?;
        if !witness {
            store.as_ref().context("conversation store unavailable")?.begin_raft_projection(&session, 0)?;
        }
        let mut machine = Self {
            electorate_origin: Arc::new((0, Conf::from(&initial_conf))),
            local_id,
            name_vote: None,
            verified_genesis: None,
            legacy_authorized: !names_required,
            names,
            genesis: None,
            founding_barrier: founding.unwrap_or(FoundingBarrier::Local),
            founding_index: None,
            projected: if witness { None } else { Some((0, 0)) },
            native_move: None,
            abandoned_move: None,
            owner_run: None,
            owner_term: 0,
            recovery_image: None,
            recovery_rows: None,
            chunked_through: 0,
            v3_through: 0,
            founded: false,
            policy: None,
            session,
            leader_name: default_leader,
            previous_owner: None,
            epoch: 0,
            closed_at_index: None,
            store,
            applied: Point::default(),
            durable: Point::default(),
            configuration: initial_conf,
            gid,
            meta,
            state_file,
            applied_bytes: 0,
            applied_session: None,

            in_flight_parts: BTreeMap::new(),
            removed_members: BTreeSet::new(),
            prepared_image: None,
            reopen_fallback: None,
            witness,
            #[cfg(test)]
            fail_next_persist: Arc::new(AtomicBool::new(false)),
        };
        if persist_initial {
            // Persist initial configuration at Point(0, 0) so uncompacted crash recovery knows the
            // exact initial ConfState before replaying committed entries from segments/wal-*.seg.
            machine.save_checkpoint().map_err(|e| anyhow::anyhow!("{e}"))?;
        }
        Ok(machine)
    }

    fn same_opening(&self, left: &Genesis, right: &Genesis) -> bool {
        if left.digest != right.digest { return false; }
        if left.charter == right.charter && left.members == right.members { return true; }
        let (old, new) = if left.charter.is_none() { (left, right) } else { (right, left) };
        let n = self.names.read();
        old.charter.is_none() && new.charter.is_some() && n.pin.registrar.as_ref().is_some_and(|r| old.members.as_slice() == [node_id(r)])
            && ((n.pin.charter == new.charter && self.verified_genesis == Some(new.digest)) || n.certified(&self.session, new, false))
    }

    fn retained_owner_run(&self, img: &ConvoImage) -> Option<u64> {
        (img.epoch == self.epoch
            && img.leader == self.leader_name
            && img.genesis.as_ref().map(|g| g.digest) == self.genesis.as_ref().map(|g| g.digest))
        .then_some(self.owner_run)
        .flatten()
    }

    fn validate_image(&self, img: &ConvoImage, at: Point, replacing_provisional: bool) -> Result<(), Fatal> {
        if (self.founded && self.genesis.is_none() && img.genesis.is_some()) || (!replacing_provisional && self.genesis.as_ref().is_some_and(|prior| !img.genesis.as_ref().is_some_and(|g| self.same_opening(prior, g)))) || img.genesis.as_ref().is_some_and(|g| (img.founding_index.is_none() && !g.majority(&g.witnesses)) || g.index == 0 || g.index > at.index || g.members.is_empty() || !g.members.windows(2).all(|ids| ids.first() < ids.last())) { return Err(Fatal("snapshot conflicts with the durable session genesis")); }
        if img.owner_run==Some(0) || self.retained_owner_run(img).zip(img.owner_run).is_some_and(|(ours,theirs)|ours!=theirs) {
            return Err(Fatal("snapshot conflicts with the committed execution incarnation"));
        }
        if at.index < self.applied.index || (at.index == self.applied.index && at.term != self.applied.term) || img.founding_index.is_some_and(|i| i > at.index) || img.owner_term > at.term || img.epoch < self.epoch || img.session != self.session || img.leader.is_empty() || img.rows.iter().any(|r| !valid_row(r, &self.session, &img.leader, img.epoch)) {
            return Err(Fatal("invalid conversation snapshot frontier or custody"));
        }
        Ok(())
    }

    fn install_decoded(&mut self, img: ConvoImage, image: &[u8], at: Point, configuration: &ConfState, repair: bool) -> Result<(), Fatal> {
        if img.configuration.as_ref().is_some_and(|c|ConfState::from(c)!=*configuration) {return Err(Fatal("snapshot data and Raft electorates differ"));}
        self.electorate_origin=Arc::new((at.index,Conf::from(configuration)));
        self.owner_run=img.owner_run.or_else(||self.retained_owner_run(&img));
        self.applied = at;
        self.configuration = configuration.clone();
        self.applied_bytes = u64::try_from(image.len()).unwrap_or(0);
        self.in_flight_parts = img.in_flight_parts;
        self.applied_session = None;
        self.closed_at_index = None;
        self.chunked_through = if self.in_flight_parts.is_empty() { 0 } else { at.index };
        self.v3_through = if self.in_flight_parts.values().any(|p| p.bytes.starts_with(&ENTRY_V3_MAGIC)) { at.index } else { 0 };
        self.owner_term = img.owner_term;
        self.epoch = img.epoch;
        self.founded = true;
        self.genesis = img.genesis;
        self.founding_index = img.founding_index;
        self.native_move = img.native_move;
        self.abandoned_move = img.abandoned_move;
        self.policy = img.policy;
        self.leader_name = img.leader;
        let owned_rows = img.rows;
        for row in &owned_rows { self.record_frontier(row); }
        // Atomically wipe stale events, record sources, and deleted inbox keys before replaying the
        // exact snapshot rows in one SQLite transaction (`docs/durable.md` I8).
        let store = self.store.as_ref().ok_or(Fatal("conversation store unavailable during snapshot install"))?;
        let origin = self.genesis.as_ref().map(|g| g.digest);
        let replaced = store.replace_raft_rows_with_origin(&self.session, at.index, at.term, owned_rows, self.epoch, origin, repair);
        if let Err(e) = replaced {
            tracing::error!(session = %self.session, error = %format!("{e:#}"), "atomic conversation Raft snapshot install failed");
            return Err(Fatal("conversation Raft snapshot store replace failed"));
        }
        // `docs/durable.md` I8: snapshot state must be durable before returning.
        self.witness = false;
        self.projected = Some((at.index, at.term));
        // Rewriting a verified repair also replaces a damaged file at the same hash path.
        let previous = if repair { self.recovery_image.take() } else { None };
        self.remember_image(image, at)?;
        if let Some(previous) = previous {
            let old = previous.path(&self.state_file);
            if self.recovery_image.as_ref().is_some_and(|current| current.path(&self.state_file) != old) { let _ = std::fs::remove_file(old); }
        }
        Ok(())
    }

    /// Keep the image that justifies WAL truncation beside its checkpoint. The pointer is durable
    /// before the old image is unlinked, so either side of a crash has a complete baseline.
    fn remember_image(&mut self, bytes: &[u8], at: Point) -> Result<(), Fatal> {
        let saved = SavedImage { content_named: true, index: at.index, term: at.term, digest: hex::encode(sha2::Sha256::digest(bytes)) };
        if self.recovery_image.as_ref().is_some_and(|old| old.index > at.index || (old.index == at.index && old.term == at.term && old.digest == saved.digest && old.path(&self.state_file).is_file())) { return Ok(()); }
        let path = saved.path(&self.state_file);
        save_atomic(&path, bytes).map_err(|_| Fatal("saving conversation recovery image failed"))?;
        let old = self.recovery_image.replace(saved);
        self.reopen_fallback = None;
        self.save_checkpoint()?;
        if let Some(old) = old && old.path(&self.state_file) != path {
            let _ = std::fs::remove_file(old.path(&self.state_file));
        }
        Ok(())
    }

    /// CP-T3.2. A durable peer snapshot can repair a compacted projection with no surviving
    /// local image. Preserve vote, term and fast-track promises, and never discard a suffix
    /// beyond the replacement's frontier. The checked wire envelope is a restartable journal.
    fn repair_from(&mut self, log: &mut ConvoStore, msg: &Message, local: u64, journal: &Path, record: bool) -> anyhow::Result<()> {
        let (at, image) = self.check_repair(log, msg, local)?;
        let hard = log.view()?.hard_state;
        let snap = msg.snapshot.as_deref().context("repair has no snapshot")?;
        let conf = snap.metadata.as_ref().and_then(|meta| meta.conf_state.as_ref()).context("repair configuration disappeared")?;
        if record { save_atomic(journal, &msg.encode_to_vec())?; }
        self.install_decoded(image, &snap.data, at, conf, true).map_err(|e| anyhow::anyhow!("{e}"))?;
        let new_hard = hyper_raft::proto::HardState { term: msg.term, vote: if msg.term == hard.term { hard.vote } else { 0 }, commit: at.index, ..hard };
        log.write_now(&hyper_durable::Write { start: Some(at), hard_state: Some(new_hard), ..Default::default() })?;
        std::fs::remove_file(journal)?;
        if let Some(dir) = journal.parent() { crate::blobs::chunks::sync_dir(dir)?; }
        Ok(())
    }

    fn check_repair(&self, log: &ConvoStore, msg: &Message, local: u64) -> anyhow::Result<(Point, ConvoImage)> {
        let hard = log.view()?.hard_state;
        let snap = msg.snapshot.as_deref().context("repair has no snapshot")?;
        let meta = snap.metadata.as_ref().context("repair has no metadata")?;
        let conf = meta.conf_state.as_ref().context("repair has no configuration")?;
        let image: ConvoImage = serde_json::from_slice(&snap.data)?;
        let replacing = self.founding_index.is_some() && image.founding_index.is_none() && self.genesis.as_ref().zip(image.genesis.as_ref()).is_some_and(|(ours, theirs)| {
            ours.digest != theirs.digest && ours.members == theirs.members && ours.charter == theirs.charter && self.names.read().certified(&self.session, theirs, true) && theirs.majority(&theirs.witnesses) && msg.context.strip_prefix(b"KGS1") == Some(theirs.digest.as_slice())
        });
        let prior_voter = replacing || self.configuration.voters.contains(&msg.from) || self.configuration.voters_outgoing.contains(&msg.from);
        let member = conf.voters.iter().chain(&conf.learners).chain(&conf.voters_outgoing).chain(&conf.learners_next).any(|id| *id == local);
        let source = conf.voters.contains(&msg.from) || conf.voters_outgoing.contains(&msg.from);
        anyhow::ensure!(msg.msg_type == MessageType::MsgSnapshot && msg.to == local && source && member && prior_voter && msg.term >= hard.term && meta.term <= msg.term, "repair snapshot is outside the session's voting configuration or term");
        let (base, last) = log.bounds().map_err(|e| anyhow::anyhow!("reading repair WAL bounds: {e:?}"))?;
        anyhow::ensure!(meta.index >= last.max(hard.commit).max(hard.held_index).max(self.applied.index).max(base.index) && meta.index > 0, "repair does not cover the durable session suffix");
        if meta.index == hard.commit { anyhow::ensure!(log.term(meta.index).ok() == Some(meta.term), "repair conflicts with a committed WAL term"); }
        let at = Point { index: meta.index, term: meta.term };
        self.validate_image(&image, at, replacing).map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok((at, image))
    }

    /// Read, SHA-256 verify, decode, and validate an on-disk `recovery_image` along with its
    /// exact historical `ConfState` at `saved.index`.
    fn load_verified_recovery_image(&self, saved: &SavedImage) -> Option<(ConfState, Vec<u8>)> {
        let path = saved.path(&self.state_file);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) => {
                tracing::warn!(session = %self.session, path = %path.display(), error = %err, "cannot read conversation recovery image");
                return None;
            }
        };
        if hex::encode(sha2::Sha256::digest(&bytes)) != saved.digest {
            tracing::warn!(session = %self.session, path = %path.display(), index = saved.index, "conversation recovery image digest mismatch");
            return None;
        }
        let image: ConvoImage = match serde_json::from_slice(&bytes) {
            Ok(image) => image,
            Err(err) => {
                tracing::warn!(session = %self.session, path = %path.display(), error = %err, "conversation recovery image failed to decode");
                return None;
            }
        };
        if image.session != self.session
            || image.leader.is_empty()
            || !image.rows.iter().all(|r| r.session() == self.session)
            || !self.genesis.as_ref().is_none_or(|prior| image.genesis.as_ref().is_some_and(|g| self.same_opening(prior, g)))
        {
            tracing::warn!(session = %self.session, path = %path.display(), index = saved.index, "conversation recovery image failed identity/genesis check");
            return None;
        }
        let conf = image
            .configuration
            .as_ref()
            .map(ConfState::from)
            .or_else(|| (saved.index == self.applied.index && saved.term == self.applied.term).then(|| self.configuration.clone()))
            .or_else(|| (self.electorate_origin.0 == saved.index).then(|| ConfState::from(&self.electorate_origin.1)));
        let Some(conf) = conf else {
            tracing::warn!(session = %self.session, index = saved.index, applied = self.applied.index, "conversation recovery image lacks historical configuration");
            return None;
        };
        if saved.index == self.applied.index && saved.term == self.applied.term && conf != self.configuration {
            tracing::warn!(session = %self.session, index = saved.index, "conversation recovery image configuration conflicts with checkpoint");
            return None;
        }
        Some((conf, bytes))
    }

    /// Verify that the on-disk `recovery_image` covers a compacted WAL (`wal_start`) and passes
    /// SHA-256, identity/genesis, and historical `ConfState` checks, without retaining snapshot
    /// bytes in RAM across idle reopened groups (Amphora §7.6 lazy imaging).
    fn verified_reopen_image(&self, log: &ConvoStore, wal_start: u64) -> Option<Point> {
        // Mirror `hyper_durable::replica::repair_at_open`'s `holds` check: if `self.applied` is
        // not held by the WAL, `Replica::open` advances `view.start` to `self.applied`, so an
        // older `recovery_image` (`saved.index < self.applied.index`) would violate
        // `StateMachine::image()`'s `snapshot.index >= view.start.index` invariant.
        if self.applied.index > 0 && log.term(self.applied.index).ok() != Some(self.applied.term) {
            return None;
        }
        let saved = self.recovery_image.as_ref()?;
        if saved.index < wal_start
            || saved.index > self.applied.index
            || log.term(saved.index).ok() != Some(saved.term)
        {
            return None;
        }
        let _ = self.load_verified_recovery_image(saved)?;
        Some(Point { index: saved.index, term: saved.term })
    }

    /// A legacy checkpoint or a replacement database has no authoritative row baseline. Validate
    /// the complete retained history before replacing any visible rows or advancing its frontier.
    fn recover_projection(&mut self, log: &ConvoStore) -> anyhow::Result<()> {
        if self.witness {
            return Ok(());
        }
        let store = self.store.clone().context("conversation store unavailable")?;
        let target = self.applied;
        let durable = log.view().map_err(|e| anyhow::anyhow!("reading durable conversation hard state: {e}"))?;
        if let Some((index, term)) = store.raft_projection_frontier(&self.session)?
            && store.raft_projection_origin(&self.session)? == self.genesis.as_ref().map(|g| g.digest) {
            // Two concurrent provisional roots can occupy the same Raft point. A copied
            // database belongs to this WAL only if the founding bytes match as well.
            let exact = self.projected == Some((index, term));
            // Applying can flush to SQLite before the lightweight checkpoint is replaced. A
            // later projection is reusable only if the WAL independently proves its commitment.
            let ahead = index >= target.index && index <= durable.hard_state.commit.max(durable.start.index) && log.term(index).ok() == Some(term);
            if exact || ahead {
                if durable.start.index == 0 || index <= target.index {
                    return Ok(());
                }
                if let Some(fallback) = self.verified_reopen_image(log, durable.start.index) {
                    self.reopen_fallback = Some((durable.start.index, fallback));
                    return Ok(());
                }
                tracing::warn!(
                    session = %self.session,
                    wal_start = durable.start.index,
                    checkpoint = target.index,
                    projected = index,
                    "conversation projection is ahead of compacted checkpoint without a usable recovery image; rebuilding projection"
                );
            }
        }
        let (base, last) = log.bounds().map_err(|e| anyhow::anyhow!("reading WAL bounds: {e:?}"))?;
        anyhow::ensure!(target.index >= base.index && target.index <= last, "checkpoint is outside retained WAL bounds");
        let current_configuration=self.configuration.clone();
        let previous_run=self.owner_run.map(|run|(self.epoch,self.leader_name.clone(),self.genesis.as_ref().map(|g|g.digest),run));
        self.owner_run=None;
        let mut historical_configuration=None;
        self.applied_session = None;
        self.closed_at_index = None;
        self.in_flight_parts.clear();
        self.founded = false;
        self.founding_index = None;
        self.native_move = None;
        self.abandoned_move = None;
        self.epoch = 0;
        self.policy = None;
        self.applied_bytes = 0;
        let (start, rows) = if let Some(saved) = &self.recovery_image {
            anyhow::ensure!(saved.index >= base.index && saved.index <= target.index && log.term(saved.index).ok() == Some(saved.term), "invalid conversation recovery image frontier");
            let bytes = std::fs::read(saved.path(&self.state_file))?;
            anyhow::ensure!(hex::encode(sha2::Sha256::digest(&bytes)) == saved.digest, "corrupt conversation recovery image");
            let image: ConvoImage = serde_json::from_slice(&bytes)?;
            anyhow::ensure!(image.session == self.session && !image.leader.is_empty() && image.rows.iter().all(|r| r.session() == self.session), "conversation recovery image belongs to another session");
            historical_configuration=image.configuration.as_ref().map(ConfState::from);
            self.applied = Point { index: saved.index, term: saved.term };
            self.founded = true;
            self.owner_run=image.owner_run.or_else(||previous_run.as_ref().filter(|(epoch,owner,origin,_)|
                *epoch==image.epoch && owner==&image.leader && *origin==image.genesis.as_ref().map(|g|g.digest)).map(|(_,_,_,run)|*run));
            self.epoch = image.epoch;
            self.leader_name = image.leader;
            anyhow::ensure!(self.genesis.as_ref().is_none_or(|prior| image.genesis.as_ref().is_some_and(|g| self.same_opening(prior, g))), "recovery image has divergent session genesis");
            self.genesis = image.genesis;
            self.founding_index = image.founding_index;
            self.native_move = image.native_move;
            self.abandoned_move = image.abandoned_move;
            self.policy = image.policy;
            self.in_flight_parts = image.in_flight_parts;
            self.owner_term = image.owner_term;
            self.applied_bytes = u64::try_from(bytes.len())?;
            for row in &image.rows { self.record_frontier(row); }
            (self.applied.index, image.rows)
        } else {
            anyhow::ensure!(base.index == 0, "compacted legacy WAL has no verified recovery image");
            self.applied = Point::default();
            (0, Vec::new())
        };
        // Restore the electorate independently of the checkpoint at the end of the
        // replay. A later configuration must never decide a historical process claim.
        let origin=self.electorate_origin.clone();
        if origin.0==start {historical_configuration=Some(ConfState::from(&origin.1));}
        self.configuration=historical_configuration.unwrap_or_default();
        self.recovery_rows = Some(rows);
        let mut expected = start;
        let mut error = None;
        let mut discard = Vec::new();
        if start < target.index {
            log.visit(start.checked_add(1).context("WAL index overflow")?, target.index.checked_add(1).context("WAL index overflow")?, APPEND_MAX, &mut |entry| {
                if expected.checked_add(1) != Some(entry.index) { error = Some(Fatal("noncontiguous conversation WAL")); return true; }
                expected = entry.index;
                error=self.apply(&entry,&mut discard).err();
                if origin.0==entry.index {
                    self.configuration=ConfState::from(&origin.1);
                } else if error.is_none() && !self.configuration.voters.is_empty() && entry.kind!=EntryType::EntryNormal {
                    error=self.replay_configuration(&entry).err();
                }
                discard.clear();
                error.is_some()
            }).map_err(|e| anyhow::anyhow!("reading conversation WAL: {e:?}"))?;
        }
        anyhow::ensure!(error.is_none() && expected == target.index && self.applied == target && self.configuration==current_configuration, "conversation WAL failed checkpoint verification: {error:?}");
        let rows = self.recovery_rows.take().context("missing recovery rows")?;
        store.replace_raft_rows_with_origin(&self.session, target.index, target.term, rows, self.epoch, self.genesis.as_ref().map(|g| g.digest), true)?;
        self.projected = Some((target.index, target.term));
        self.save_checkpoint().map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(())
    }

    fn replay_configuration(&mut self, entry: &EntryRef<'_>) -> Result<(), Fatal> {
        use hyper_raft::proto::{ConfChange, Plan, joint};
        let change = match entry.kind {
            EntryType::EntryConfChange if entry.data.is_empty() => joint(&ConfChange::default()),
            EntryType::EntryConfChange => joint(
                &ConfChange::decode(entry.data)
                    .map_err(|_| Fatal("invalid legacy WAL configuration entry"))?,
            ),
            EntryType::EntryConfChangeV2 if entry.data.is_empty() => ConfChangeV2::default(),
            EntryType::EntryConfChangeV2 => ConfChangeV2::decode(entry.data)
                .map_err(|_| Fatal("invalid WAL configuration entry"))?,
            EntryType::EntryNormal => return Ok(()),
        };
        let adjusted = (|| {
            let before = hyper_raft::Configuration::from_conf_state(&self.configuration)?;
            Plan::of(&change)?
                .apply(&before)?
                .configuration
                .to_conf_state()
        })()
        .map_err(|_| Fatal("invalid reconstructed conversation electorate"))?;
        self.record_conf_change_removals(&change);
        self.configuration = adjusted;
        Ok(())
    }

    fn record_conf_change_removals(&mut self, change: &ConfChangeV2) {
        for single in &change.changes {
            match single.change_type {
                ConfChangeType::RemoveNode => {
                    self.removed_members.insert(single.node_id);
                }
                ConfChangeType::AddNode | ConfChangeType::AddLearnerNode => {
                    self.removed_members.remove(&single.node_id);
                }
            }
        }
    }

    fn snapshot_spec(&self) -> anyhow::Result<SnapshotSpec> {
        let store = self.store.clone().context("conversation snapshot needs the store")?;
        Ok(SnapshotSpec {
            genesis: self.genesis.clone(),
            founding_index: self.founding_index,
            native_move: self.native_move.clone(),
            abandoned_move: self.abandoned_move.clone(),
            in_flight_parts: self.in_flight_parts.clone(),
            owner_run:self.owner_run, owner_term: self.owner_term,
            policy: self.policy,
            session: self.session.clone(),
            store,
            leader_name: self.leader_name.clone(),
            epoch: self.epoch,
            at: self.applied,
            conf: self.configuration.clone(),
            applied_session: self.applied_session.clone(),

        })
    }

    fn encode_checkpoint(&self) -> Result<Vec<u8>, Fatal> {
        let saved = SavedConvo {
            electorate_origin: Some(self.electorate_origin.clone()),
            name_vote: self.name_vote,
            verified_genesis: self.verified_genesis,
            legacy_authorized: Some(self.legacy_authorized),
            genesis: self.genesis.clone(),
            founding_index: self.founding_index,
            founding_barrier: self.founding_barrier,
            projected: self.projected,
            native_move: self.native_move.clone(),
            abandoned_move: self.abandoned_move.clone(),
            owner_run: self.owner_run,
            owner_term: self.owner_term,
            recovery_image: self.recovery_image.clone(),
            chunked_through: self.chunked_through,
            v3_through: self.v3_through,
            founded: Some(self.founded),
            policy: self.policy,
            session: self.session.clone(),
            leader_name: self.leader_name.clone(),
            epoch: self.epoch,
            index: self.applied.index,
            term: self.applied.term,
            conf: (&self.configuration).into(),
            applied_bytes: self.applied_bytes,
            closed_at_index: self.closed_at_index,
            applied_session: self.applied_session.clone(),

            in_flight_parts: self.in_flight_parts.clone(),
            removed_members: self.removed_members.iter().copied().collect(),
            witness: self.witness,
        };
        serde_json::to_vec(&saved).map_err(|_| Fatal("conversation Raft checkpoint failed to encode"))
    }

    fn save_checkpoint(&mut self) -> Result<(), Fatal> {
        #[cfg(test)]
        if self.fail_next_persist.swap(false, Ordering::AcqRel) {
            return Err(Fatal("injected transient store sync failure"));
        }
        let bytes = self.encode_checkpoint()?;
        self.meta
            .save_checkpoint(self.gid, &self.session, &bytes)
            .map_err(|_| Fatal("conversation Raft checkpoint failed to save"))?;
        self.durable = self.applied;
        Ok(())
    }

    fn record_frontier(&mut self, row: &Row) {
        match row {
            Row::Session { info, meta, state, changes, at, .. } => {
                // Bugbash #15: monotonic close — never clear `closed_at` or `closed_at_index`
                // on `Row::Session { open: true }` or any subsequent session row.
                let s = self.applied_session.get_or_insert_with(AppliedSession::default);
                if info.is_some() {
                    s.info.clone_from(info);
                }
                if meta.is_some() {
                    s.meta.clone_from(meta);
                }
                if state.is_some() {
                    s.state.clone_from(state);
                }
                if changes.is_some() {
                    s.changes.clone_from(changes);
                }
                s.updated_at = s.updated_at.max(*at);
            }
            Row::Closed { at, .. } => {
                let s = self.applied_session.get_or_insert_with(AppliedSession::default);
                s.closed_at = Some(s.closed_at.map_or(*at, |prev| prev.min(*at)));
                if self.closed_at_index.is_none() {
                    self.closed_at_index = Some(self.applied.index);
                }
            }
            _ => {}
        }
    }

    fn apply_rows(&mut self, mut entry: ConvoEntry, source_bytes: &[u8]) -> Result<bool, Fatal> {
        // Bugbash #15: once `closed_at_index` is set, reject any subsequent non-close entry so
        // post-close `Row::Session { open: true }`, failover claims, or replays cannot mutate or resurrect.
        if self.closed_at_index.is_some() && !entry.rows.iter().all(|r| matches!(r, Row::Closed { .. })) {
            return Ok(false);
        }
        if ((!entry.seal_voters.is_empty() || entry.seal.is_some()) && entry.opening != Some(true)) || (!entry.genesis_members.is_empty() && entry.opening.is_none()) || entry.session != self.session || entry.leader.is_empty() || entry.epoch < self.epoch {
            return Ok(false);
        }
        // Configuration entries may have committed between collecting attestations
        // and applying this claim. Validate against this exact log position as well.
        if let Some(proof)=&entry.process_loss {
            if self.configuration.voters.is_empty() {return Err(Fatal("a custody certificate needs its original Raft electorate"));}
            let q=proof.query;
            if entry.claim_from!=Some(self.epoch) || self.epoch.checked_add(1)!=Some(entry.epoch) || !self.published()
                || !self.policy.unwrap_or_default().auto_failover || q.epoch!=self.epoch || q.term!=self.applied.term || q.owner!=node_id(&self.leader_name)
                || q.origin!=self.genesis.as_ref().map(|g|g.digest) || self.owner_run.is_some_and(|run|run!=q.run) || entry.owner_run!=Some(q.leader_run)
                || !proof.covers(&self.configuration,node_id(&entry.leader)) {return Ok(false);}
        }
        // Vote, heartbeat and catch-up transport identities can differ from the historical
        // owner of these rows. Derive ownership only from the committed log.
        let is_close_only = !entry.rows.is_empty()
            && entry.rows.iter().all(|r| matches!(r, Row::Closed { .. }))
            && entry.claim_from.is_none()
            && entry.opening.is_none()
            && !entry.reaffirm
            && entry.native_move.is_none();
        let is_leadership_only_cancel = entry.rows.is_empty()
            && entry.claim_from.is_none()
            && entry.opening.is_none()
            && !entry.reaffirm
            && entry.native_move.as_ref().is_some_and(|m| {
                m.leadership_only && m.cancel && !m.ready && m.digest.is_empty() && m.epoch == self.epoch
            })
            && self.native_move.as_ref().is_some_and(|m| {
                m.leadership_only && !m.cancel && !m.ready && m.epoch == self.epoch
            });
        // Explicit recovery move initiated by an elected Raft leader in leadership limbo
        // (`owner_term != applied.term`, e.g. original owner crashed/restarted while another
        // voter won leadership with `auto_failover == false`): commits a staged `MoveIntent`
        // without altering `leader_name`, `owner_term`, or `epoch` until the target claims `E+1`.
        // Forbidden whenever an active `leadership_only` transfer holds incumbent execution.
        let active_leadership_hold = self.native_move.as_ref().is_some_and(|m| {
            m.leadership_only && !m.cancel && !m.ready && m.epoch == self.epoch
        });
        let is_recovery_move = entry.rows.is_empty()
            && entry.claim_from.is_none()
            && entry.opening.is_none()
            && !entry.reaffirm
            && self.owner_term != self.applied.term
            && !active_leadership_hold
            && entry.native_move.as_ref().is_some_and(|m| {
                !m.leadership_only && !m.cancel && !m.ready && m.epoch == self.epoch && !m.target.is_empty() && valid_digest(&m.digest)
            });
        // Cancellation/abandonment of a failed recovery `MoveIntent` by the limbo leader so a
        // failed recovery target never permanently wedges `self.native_move` (Blocker #7). Also
        // idempotent if `drive_all` already auto-abandoned the exact same recovery move just
        // before an explicit `cancel_move` applied.
        let is_recovery_move_cancel = entry.rows.is_empty()
            && entry.claim_from.is_none()
            && entry.opening.is_none()
            && !entry.reaffirm
            && self.owner_term != self.applied.term
            && !active_leadership_hold
            && entry.native_move.as_ref().is_some_and(|m| {
                !m.leadership_only
                    && m.cancel
                    && !m.ready
                    && m.epoch == self.epoch
                    && !m.target.is_empty()
                    && valid_digest(&m.digest)
                    && match self.native_move.as_ref() {
                        Some(prior) => !prior.leadership_only && !prior.cancel && !prior.ready && prior.epoch == self.epoch,
                        None => self.abandoned_move.as_ref().is_some_and(|a| {
                            !a.leadership_only && a.epoch == m.epoch && a.target == m.target && a.digest == m.digest
                        }),
                    }
            });
        if self.founded {
            let valid_owner = self.leader_name == entry.leader && self.epoch == entry.epoch;
            let valid_leadership_cancel = is_leadership_only_cancel
                && self.epoch == entry.epoch
                && (self.leader_name == entry.leader
                    || self.native_move.as_ref().is_some_and(|m| m.target == entry.leader));
            let valid_recovery_move = (is_recovery_move || is_recovery_move_cancel) && self.epoch == entry.epoch;
            let next_epoch = self.epoch.checked_add(1) == Some(entry.epoch);
            // Older leaders emitted the same claim rows before the optional claim_from field.
            let legacy_claim = entry.claim_from.is_none() && entry.rows.iter().any(|row| matches!(row, Row::Machine { machine, .. } if *machine == entry.leader));
            if !valid_owner && !is_close_only && !valid_leadership_cancel && !valid_recovery_move && !(next_epoch && (entry.claim_from == Some(self.epoch) || legacy_claim)) { return Ok(false); }
            if entry.claim_from.is_some_and(|previous| previous != self.epoch || !next_epoch) { return Ok(false); }
        } else if entry.claim_from.is_some() {
            return Ok(false);
        }
        if entry.rows.iter().any(|r| !valid_row(r, &self.session, &entry.leader, entry.epoch)) {
            return Ok(false);
        }
        if entry.owner_run==Some(0) || entry.owner_run.is_some() && self.founded && self.epoch==entry.epoch {return Ok(false);}
        if entry.reaffirm {
            if !self.founded || self.epoch != entry.epoch || self.leader_name != entry.leader
                || !entry.rows.is_empty() || entry.claim_from.is_some() || entry.opening.is_some()
                || entry.native_move.is_some() || entry.policy.is_some() { return Ok(false); }
            self.owner_term = self.applied.term;
            return Ok(true);
        }
        if entry.opening == Some(true) {
            if self.genesis.as_ref().map(|g| g.digest) != entry.seal { return Ok(false); }
            if !self.founded || self.owner_term != self.applied.term || self.epoch != entry.epoch || self.leader_name != entry.leader || !entry.rows.is_empty() || entry.native_move.is_some() { return Ok(false); }
            if let Some(g) = &mut self.genesis {
                if !entry.seal_voters.is_empty() {
                    let Some(charter) = entry.genesis_charter else { return Ok(false); };
                    if entry.seal_voters.len() < MIN_VOTERS || !entry.seal_voters.windows(2).all(|p| p.first() < p.last())
                        || g.charter.is_some_and(|old| old != charter || g.members != entry.seal_voters) { return Ok(false); }
                    if g.charter.is_none() {
                        // The sealed command is self-contained when the directory arrives
                        // later. Publication still checks the locally verified certificate.
                        let n = self.names.read();
                        if n.active.as_ref().is_some_and(|c| c.digest != charter || c.voters != entry.seal_voters || c.reserved.contains(&self.session)) { return Ok(false); }
                        if n.pin.registrar.as_ref().is_some_and(|r| g.members.as_slice() != [node_id(r)]) { return Ok(false); }
                    }
                    if entry.genesis_members.len() <= entry.seal_voters.len()/2
                        || !entry.genesis_members.windows(2).all(|w| w.first() < w.last())
                        || !entry.genesis_members.iter().all(|id| entry.seal_voters.binary_search(id).is_ok()) { return Ok(false); }
                    g.charter = Some(charter);
                    g.members = entry.seal_voters;
                }
                if !g.majority(&entry.genesis_members) { return Ok(false); }
                if self.recovery_rows.is_none()
                    && g.members.as_slice() == [self.local_id]
                    && entry.genesis_members.as_slice() == [self.local_id]
                    && self.names.read().required
                    && self.name_vote != Some(g.digest)
                {
                    // Guard pipelined sole-member publication seals: never seal unless
                    // `record_name_vote()` actually granted and persisted this node's vote.
                    return Ok(false);
                }
                g.witnesses = entry.genesis_members;
            }
            self.founding_index = None;
            if self.recovery_rows.is_none() { self.record_name_vote()?; }
            return Ok(true);
        }
        if self.founded && entry.opening == Some(false) { return Ok(false); }
        let takeover = self.founded && self.epoch < entry.epoch;
        if let Some(intent) = entry.native_move {
            let owner_term_ok = self.owner_term == self.applied.term || is_leadership_only_cancel || is_recovery_move || is_recovery_move_cancel;
            if !self.founded || !owner_term_ok || self.epoch != entry.epoch || !entry.rows.is_empty() || !(valid_digest(&intent.digest) && !intent.leadership_only || intent.leadership_only && intent.digest.is_empty() && !intent.ready) { return Ok(false); }
            if intent.cancel {
                if intent.ready || self.epoch != intent.epoch || self.native_move.as_ref().is_some_and(|m| m.digest != intent.digest || m.target != intent.target || m.leadership_only != intent.leadership_only) { return Ok(false); }
                self.native_move = None;
                if !intent.leadership_only {
                    self.abandoned_move = Some(intent);
                }
                return Ok(true);
            }
            if intent.ready {
                if intent.epoch.checked_add(1) != Some(self.epoch) || intent.target != self.leader_name || !self.native_move.as_ref().is_some_and(|m| m.target == intent.target && m.epoch == intent.epoch && m.digest == intent.digest) { return Ok(false); }
            } else if self.epoch != intent.epoch || intent.target.is_empty()
                || self.native_move.as_ref().is_some_and(|prior| !prior.ready && (prior.digest != intent.digest || prior.target != intent.target || prior.epoch != intent.epoch || prior.leadership_only != intent.leadership_only)) {
                return Ok(false);
            }
            if self.abandoned_move.as_ref().is_some_and(|a| !intent.ready && a.target == intent.target && a.digest == intent.digest) { self.abandoned_move = None; }
            self.native_move = Some(intent);
            if is_recovery_move {
                // Keep `leader_name`, `owner_term`, and `epoch` untouched until the target commits its `E -> E+1` claim.
                return Ok(true);
            }
        } else if takeover && self.native_move.as_ref().is_some_and(|m| m.leadership_only || m.epoch != self.epoch || m.target != entry.leader) {
            self.native_move = None;
        }
        let opening = !self.founded && !entry.genesis_members.is_empty();
        if opening {
            if entry.opening != Some(false) || !entry.genesis_members.windows(2).all(|w| w.first() < w.last()) { return Ok(false); }
            let genesis = Genesis { charter: entry.genesis_charter, witnesses: Vec::new(), index: self.applied.index, digest: sha2::Sha256::digest(source_bytes).into(), members: entry.genesis_members };
            if let Some(prior) = &self.genesis {
                if prior.digest != genesis.digest || (prior.members != genesis.members && !(prior.charter.is_some() && genesis.charter.is_none())) {
                    return Err(Fatal("committed history conflicts with prior session genesis"));
                }
            } else { self.genesis = Some(genesis); }
        }
        let custody_changed = !self.founded || takeover;
        if custody_changed { self.owner_run=entry.owner_run; self.owner_term = self.applied.term; }

        if !self.founded {
            self.policy = entry.policy;
            self.founding_index = (entry.opening == Some(false)).then_some(self.applied.index);
            self.founded = true;
        }
        if !is_close_only {
            if takeover {
                self.previous_owner = Some(self.leader_name.clone());
            }
            self.epoch = entry.epoch;
            self.leader_name.clone_from(&entry.leader);
        }
        for row in &entry.rows {
            self.record_frontier(row);
        }
        entry.rows.retain(|row| !matches!(row, Row::Machine { .. }));
        if custody_changed { entry.rows.push(Row::Machine { session: self.session.clone(), machine: entry.leader }); }
        // An empty quorum barrier certifies the durable row transactions applied before it.
        if entry.rows.is_empty() { return Ok(true); }
        self.projected = Some((self.applied.index, self.applied.term));
        if let Some(history) = &mut self.recovery_rows {
            history.append(&mut entry.rows);
            return Ok(true);
        }
        let store = self.store.as_ref().ok_or(Fatal("conversation store unavailable during apply"))?;
        let applied = if custody_changed && !takeover {
            store.replace_raft_rows_with_origin(&self.session, self.applied.index, self.applied.term, entry.rows, self.epoch, self.genesis.as_ref().map(|g| g.digest), false)
        } else if takeover {
            store.apply_raft_claim_rows(&self.session, self.applied.index, self.applied.term, self.epoch, entry.rows)
        } else {
            store.apply_raft_rows(&self.session, self.applied.index, self.applied.term, entry.rows)
        };
        applied.map_err(|err| {
            tracing::error!(session = %self.session, index = self.applied.index, error = %err, "conversation Raft projection failed");
            Fatal("conversation Raft projection failed")
        })?;
        if opening { self.record_name_vote()?; if self.durable != self.applied { self.save_checkpoint()?; } }
        Ok(true)
    }

}

impl StateMachine for ConvoMachine {
    type Answer = ApplyReceipt;

    fn apply(&mut self, entry: &EntryRef<'_>, answers: &mut Vec<ApplyReceipt>) -> Result<(), Fatal> {
        self.applied = Point { index: entry.index, term: entry.term };
        // Deterministically purge any partial multi-chunk entry stranded from an earlier Raft term
        // (e.g. a leader crashed mid-chunk) the instant any entry (including a new leader's empty
        // no-op) commits in a strictly higher term, so compaction and retirement never stay wedged.
        if !self.in_flight_parts.is_empty() {
            let before = self.in_flight_parts.len();
            self.in_flight_parts.retain(|_, p| p.term >= entry.term);
            let purged = before.saturating_sub(self.in_flight_parts.len());
            if purged > 0 {
                crate::metrics::convo_raft().dropped_proposals.add(u64::try_from(purged).unwrap_or(u64::MAX));
                tracing::warn!(session = %self.session, term = entry.term, purged, "purged incomplete multi-part Raft chunks stranded from earlier term");
            }
        }
        if entry.kind != EntryType::EntryNormal || entry.data.is_empty() {
            return Ok(());
        }
        let commit_tag = CommitTag::from_entry(entry.context, entry.term);
        self.applied_bytes = self.applied_bytes.saturating_add(u64::try_from(entry.data.len()).unwrap_or(0));
        // Compact binary `convo-raft-v3` whole entry (`KCE3`).
        if entry.data.starts_with(&ENTRY_V3_MAGIC) {
            self.v3_through = entry.index;
            match decode_convo_entry(entry.data) {
                Ok(whole) => {
                    let accepted = self.apply_rows(whole, entry.data)?;
                    if let Some(tag) = commit_tag {
                        answers.push((tag, accepted, entry.index));
                    }
                    return Ok(());
                }
                Err(e) => {
                    crate::metrics::convo_raft().corrupt_entries.inc();
                    tracing::error!(session = %self.session, index = entry.index, term = entry.term, error = %e, "committed KCE3 conversation Raft entry failed to decode");
                    return Err(Fatal("committed KCE3 conversation Raft entry failed to decode"));
                }
            }
        }
        // Compact binary `convo-raft-v3` raw multi-part chunk (`KCP3`).
        if entry.data.starts_with(&CHUNK_V3_MAGIC) {
            self.chunked_through = entry.index;
            self.v3_through = entry.index;
            let Some((chunk_id, part, total, payload)) = decode_kcp3_part(entry.data) else {
                crate::metrics::convo_raft().corrupt_entries.inc();
                tracing::error!(session = %self.session, index = entry.index, "truncated KCP3 conversation Raft chunk header");
                return Err(Fatal("truncated KCP3 conversation Raft chunk header"));
            };
            if total == 0 || part >= total {
                crate::metrics::convo_raft().corrupt_entries.inc();
                tracing::error!(session = %self.session, index = entry.index, chunk_id, part, total, "invalid KCP3 conversation Raft chunk header");
                return Err(Fatal("invalid KCP3 conversation Raft chunk header"));
            }
            let state = self.in_flight_parts.entry(chunk_id).or_insert_with(|| InFlightPart { term: entry.term, next_part: 0, total, bytes: Arc::default() });
            if state.next_part != part || state.total != total {
                crate::metrics::convo_raft().corrupt_entries.inc();
                tracing::error!(session = %self.session, index = entry.index, chunk_id, expected = state.next_part, got = part, total, "out-of-order KCP3 conversation Raft chunk");
                return Err(Fatal("out-of-order KCP3 conversation Raft chunk"));
            }
            let bytes = Arc::make_mut(&mut state.bytes);
            bytes.try_reserve(payload.len()).map_err(|_| Fatal("cannot reserve KCP3 conversation command bytes"))?;
            bytes.extend_from_slice(payload);
            state.next_part = state.next_part.saturating_add(1);
            if state.next_part == state.total {
                let completed = self.in_flight_parts.remove(&chunk_id).unwrap_or_default();
                match decode_convo_entry(&completed.bytes) {
                    Ok(ce) => {
                        let accepted = self.apply_rows(ce, &completed.bytes)?;
                        if let Some(tag) = commit_tag {
                            answers.push((tag, accepted, entry.index));
                        }
                    }
                    Err(e) => {
                        crate::metrics::convo_raft().corrupt_entries.inc();
                        tracing::error!(session = %self.session, index = entry.index, chunk_id, error = %e, "reassembled KCP3 conversation Raft chunk failed to decode");
                        return Err(Fatal("reassembled KCP3 conversation Raft chunk failed to decode"));
                    }
                }
            }
            return Ok(());
        }
        // Legacy JSON whole entry (rolling-upgrade & replay compatibility).
        // A legacy fragment may place chunk_id after other fields.
        if !entry.data.starts_with(br#"{"chunk_id":"#)
            && let Ok(whole) = serde_json::from_slice::<ConvoEntry>(entry.data)
        {
            let accepted = self.apply_rows(whole, entry.data)?;
            if let Some(tag) = commit_tag {
                answers.push((tag, accepted, entry.index));
            }
            return Ok(());
        }
        match serde_json::from_slice::<WirePart<'_>>(entry.data) {
            Ok(WirePart { chunk_id, part, total, chunk_b64 }) => {
                self.chunked_through = entry.index;
                if total == 0 || part >= total {
                    crate::metrics::convo_raft().corrupt_entries.inc();
                    tracing::error!(session = %self.session, index = entry.index, chunk_id, part, total, "invalid conversation Raft chunk header");
                    return Err(Fatal("invalid conversation Raft chunk header"));
                }
                let state = self.in_flight_parts.entry(chunk_id).or_insert_with(|| InFlightPart { term: entry.term, next_part: 0, total, bytes: Arc::default() });
                if state.next_part != part || state.total != total {
                    crate::metrics::convo_raft().corrupt_entries.inc();
                    tracing::error!(session = %self.session, index = entry.index, chunk_id, expected = state.next_part, got = part, total, "out-of-order conversation Raft chunk");
                    return Err(Fatal("out-of-order conversation Raft chunk"));
                }
                // Decode into the growing command. Fallible reservation covers the codec's
                // conservative bound and avoids copying a second WAL-sized temporary.
                let bytes = Arc::make_mut(&mut state.bytes);
                let prior = bytes.len();
                bytes.try_reserve(base64::decoded_len_estimate(chunk_b64.len())).map_err(|_| Fatal("cannot reserve conversation command bytes"))?;
                if let Err(e) = base64::engine::general_purpose::STANDARD.decode_vec(chunk_b64.as_bytes(), bytes) {
                    bytes.truncate(prior);
                    crate::metrics::convo_raft().corrupt_entries.inc();
                    tracing::error!(session = %self.session, index = entry.index, chunk_id, part, error = %e, "conversation Raft chunk base64 decode failed");
                    return Err(Fatal("conversation Raft chunk base64 decode failed"));
                }
                state.next_part = state.next_part.saturating_add(1);
                if state.next_part == state.total {
                    let completed = self.in_flight_parts.remove(&chunk_id).unwrap_or_default();
                    match decode_convo_entry(&completed.bytes) {
                        Ok(ce) => {
                            let accepted = self.apply_rows(ce, &completed.bytes)?;
                            if let Some(tag) = commit_tag {
                                answers.push((tag, accepted, entry.index));
                            }
                        }
                        Err(e) => {
                            crate::metrics::convo_raft().corrupt_entries.inc();
                            tracing::error!(session = %self.session, index = entry.index, chunk_id, error = %e, "reassembled conversation Raft chunk failed to decode");
                            return Err(Fatal("reassembled conversation Raft chunk failed to decode"));
                        }
                    }
                }
                Ok(())
            }
            Err(e) => {
                crate::metrics::convo_raft().corrupt_entries.inc();
                tracing::error!(session = %self.session, index = entry.index, term = entry.term, error = %e, "committed conversation Raft entry failed to decode");
                Err(Fatal("committed conversation Raft entry failed to decode"))
            }
        }
    }

    fn apply_change(&mut self, at: Point, change: &ConfChangeV2, configuration: &ConfState) -> Result<(), Fatal> {
        self.applied = at;
        self.record_conf_change_removals(change);
        self.configuration = configuration.clone();
        Ok(())
    }

    fn durable(&self) -> Point {
        self.durable
    }

    fn configuration(&self) -> &ConfState {
        &self.configuration
    }

    fn acts_at_start(&self, entry: &EntryRef<'_>) -> bool {
        // The projection is visible to readers and an executor as soon as SQLite commits.
        !entry.data.is_empty()
    }

    fn image(&mut self, into: &mut Vec<u8>) -> Result<(Point, ConfState), Fatal> {
        if self.witness {
            return Err(Fatal("witness conversation replica has no user-state snapshot"));
        }
        if let Some((at, conf, bytes)) = self.prepared_image.take() {
            self.remember_image(&bytes, at)?;
            if into.is_empty() {
                *into = bytes;
            } else {
                into.extend_from_slice(&bytes);
            }
            return Ok((at, conf));
        }
        if let Some(saved) = &self.recovery_image
            && saved.index == self.applied.index
            && saved.term == self.applied.term
            && let Some((conf, bytes)) = self.load_verified_recovery_image(saved)
        {
            if into.is_empty() {
                *into = bytes;
            } else {
                into.extend_from_slice(&bytes);
            }
            return Ok((self.applied, conf));
        }
        // Amphora §7.6 lazy fallback: after a compacted crash-reopen whose SQLite projection is
        // strictly ahead of `self.applied` (`projected > applied`), `pin_raft_snapshot` at
        // `self.applied` cannot read an older point. Serve the verified on-disk `recovery_image`
        // (`wal_start <= saved.index <= self.applied.index`) only while SQLite remains ahead; once
        // replay catches up (`projected <= applied`), build a fresh snapshot at `self.applied`.
        if let Some((wal_start, fallback)) = self.reopen_fallback
            && let Some(saved) = &self.recovery_image
            && saved.index >= wal_start
            && saved.index <= self.applied.index
            && saved.index == fallback.index
            && saved.term == fallback.term
            && self.store.as_ref().is_some_and(|store| {
                store
                    .raft_projection_frontier(&self.session)
                    .ok()
                    .flatten()
                    .is_some_and(|(projected, _)| projected > self.applied.index)
            })
            && let Some((conf, bytes)) = self.load_verified_recovery_image(saved)
        {
            if into.is_empty() {
                *into = bytes;
            } else {
                into.extend_from_slice(&bytes);
            }
            return Ok((fallback, conf));
        }
        // Fallback when called outside off-thread preparation: build from exact committed frontier.
        let spec = self.snapshot_spec().map_err(|err| {
            tracing::error!(session = %self.session, at = self.applied.index, error = %format!("{err:#}"), "pinning conversation snapshot failed");
            Fatal("pinning conversation snapshot failed")
        })?;
        let rows = spec.store.pin_raft_snapshot(&spec.session, spec.at.index).map_err(|err| {
            tracing::error!(session = %self.session, at = self.applied.index, error = %format!("{err:#}"), "pinning conversation snapshot failed");
            Fatal("pinning conversation snapshot failed")
        })?;
        let bytes = build_snapshot_bytes(spec, rows).map_err(|why| {
            tracing::error!(session = %self.session, %why, "synchronous conversation Raft snapshot build failed");
            Fatal("conversation Raft snapshot build failed")
        })?;
        self.remember_image(&bytes, self.applied)?;
        if into.is_empty() {
            *into = bytes;
        } else {
            into.extend_from_slice(&bytes);
        }
        Ok((self.applied, self.configuration.clone()))
    }

    fn image_bytes(&self) -> Option<u64> {
        // Floor at one append window (`APPEND_MAX`) so tiny idle sessions don't look 0-byte and
        // trigger continuous no-progress snapshot builds on every entry.
        Some(self.applied_bytes.max(APPEND_MAX))
    }

    fn install(&mut self, image: &[u8], at: Point, configuration: &ConfState) -> Result<(), Fatal> {
        let img = serde_json::from_slice(image).map_err(|_| Fatal("conversation Raft snapshot failed to decode"))?;
        self.validate_image(&img, at, false)?;
        self.install_decoded(img, image, at, configuration, false)
    }

    fn install_configuration(&mut self, at: Point, configuration: &ConfState) -> Result<(), Fatal> {
        self.witness = true;
        self.applied = at;
        self.configuration = configuration.clone();
        self.electorate_origin = Arc::new((at.index, Conf::from(configuration)));
        self.in_flight_parts.clear();
        self.prepared_image = None;
        self.reopen_fallback = None;
        self.save_checkpoint()
    }

    fn persist(&mut self) -> Result<(), Fatal> {
        self.save_checkpoint()
    }
}

/// A queued Raft proposal storing the complete encoded `ConvoEntry` JSON (`whole`) so any
/// oversized single row (`whole.len() > ENTRY_DATA_MAX`) is lazily split into `WireEntry::Part`
/// frames bound to the current Raft term. If the replica is fenced or changes term mid-chunk,
/// `chunks` resets to `None` so the entire row is re-proposed from part 0 under a fresh `chunk_id`
/// in the new term (instead of stranding orphan later parts after term-change purge!).
#[derive(Debug, Clone)]
struct PendingProposal {
    whole: Vec<u8>,
    chunks: Option<ChunkCursor>,
    raw_no_chunk: bool,
    /// Optional commit-confirmation tag attached to `EntryRef::context` (on the final chunk if split)
    /// so `propose_sync` and failover ownership claims wait for true WAL + quorum commit + apply.
    commit_tag: Option<CommitTag>,
    /// Bytes reserved in `Manager::admission`, released ONLY when this proposal leaves
    /// `SessionGroup::pending_proposals` (proposed to Raft, rejected, or dropped on step-down/shutdown).
    reserved_bytes: usize,
    /// When this proposal carries a `leadership_only` non-cancel `MoveIntent`, records
    /// `(from_epoch, target_id)` so `Input::CancelTransfer` can prune unsent proposals cleanly.
    leadership_transfer: Option<(u64, u64)>,
}

#[derive(Debug, Clone)]
struct ChunkCursor {
    term: u64,
    id: u64,
    part: u32,
    total: u32,
    v3: bool,
}

impl PendingProposal {
    fn from_entry(whole: Vec<u8>) -> Self {
        Self { whole, chunks: None, raw_no_chunk: false, commit_tag: None, reserved_bytes: 0, leadership_transfer: None }
    }

    #[cfg(test)]
    fn raw(bytes: Vec<u8>) -> Self {
        Self { whole: bytes, chunks: None, raw_no_chunk: true, commit_tag: None, reserved_bytes: 0, leadership_transfer: None }
    }

    fn is_v3(&self) -> bool {
        !self.raw_no_chunk && self.whole.starts_with(&ENTRY_V3_MAGIC)
    }

    /// Re-encode a queued `KCE3` entry into legacy JSON when a non-v3 peer joined the group before
    /// the proposal entered Raft.
    fn downgrade_to_json(&mut self) -> anyhow::Result<()> {
        if !self.is_v3() {
            return Ok(());
        }
        let ce = decode_convo_entry(&self.whole)?;
        self.whole = serde_json::to_vec(&ce)?;
        self.chunks = None;
        Ok(())
    }

    fn needs_chunking(&self) -> bool {
        !self.raw_no_chunk && self.whole.len() > ENTRY_DATA_MAX
    }

    fn reset_chunks(&mut self) {
        self.chunks = None;
    }

    /// Return the next WAL-sized frame to propose in `term` (generating a fresh `chunk_id` if this
    /// oversized entry hasn't been chunked for `term` yet), plus the `commit_tag` ONLY on the final frame.
    /// Uses raw binary `KCP3` chunks when `use_v3_chunks` is true, or legacy base64 JSON `WirePart`
    /// chunks for mixed v2/v3 groups.
    fn next_frame(&mut self, term: u64, use_v3_chunks: bool) -> anyhow::Result<(Vec<u8>, Option<CommitTag>)> {
        if !self.needs_chunking() {
            return Ok((self.whole.clone(), self.commit_tag));
        }
        if self.chunks.as_ref().is_none_or(|cursor| cursor.term != term || cursor.v3 != use_v3_chunks) {
            let stride = if use_v3_chunks { CHUNK_V3_RAW_MAX } else { CHUNK_RAW_MAX };
            let total = u32::try_from(self.whole.len().div_ceil(stride))?;
            self.chunks = Some(ChunkCursor {
                term,
                id: NEXT_CHUNK_ID.fetch_add(1, Ordering::Relaxed),
                part: 0,
                total,
                v3: use_v3_chunks,
            });
        }
        let cursor = self.chunks.as_ref().context("missing WAL chunk cursor")?;
        let stride = if cursor.v3 { CHUNK_V3_RAW_MAX } else { CHUNK_RAW_MAX };
        let start = usize::try_from(cursor.part)?.checked_mul(stride).context("WAL chunk offset overflow")?;
        let slice = self.whole.get(start..start.saturating_add(stride).min(self.whole.len())).context("invalid WAL chunk offset")?;
        let bytes = if cursor.v3 {
            let mut out = Vec::new();
            out.try_reserve_exact(CHUNK_V3_HDR.saturating_add(slice.len()))?;
            out.extend_from_slice(&CHUNK_V3_MAGIC);
            out.extend_from_slice(&cursor.id.to_be_bytes());
            out.extend_from_slice(&cursor.part.to_be_bytes());
            out.extend_from_slice(&cursor.total.to_be_bytes());
            out.extend_from_slice(slice);
            out
        } else {
            #[derive(Serialize)]
            struct Chunk<'a> {
                chunk_id: u64,
                part: u32,
                total: u32,
                #[serde(serialize_with = "b64_bytes::serialize")]
                chunk_b64: &'a [u8],
            }
            let frame = Chunk { chunk_id: cursor.id, part: cursor.part, total: cursor.total, chunk_b64: slice };
            let mut out = Vec::new();
            out.try_reserve_exact(base64::encoded_len(slice.len(), true).context("chunk size overflow")?.saturating_add(CHUNK_ENVELOPE_MAX))?;
            serde_json::to_writer(&mut out, &frame)?;
            out
        };
        anyhow::ensure!(bytes.len() <= ENTRY_DATA_MAX, "encoded WAL chunk exceeds entry bound");
        Ok((bytes, (cursor.part + 1 == cursor.total).then_some(self.commit_tag).flatten()))
    }

    fn advance(&mut self) -> bool {
        if let Some(cursor) = &mut self.chunks {
            cursor.part += 1;
            return cursor.part == cursor.total;
        }
        true
    }
}

/// Split an encoded Raft `Message` into wire frames `<= WIRE_PART_MAX` (`sync::wire::PART` = 512 KiB)
/// so arbitrarily large full-history `MsgSnapshot` frames traverse `LANE_CONVO` and direct `hyper-quic`
/// cleanly. Frames already `<= WIRE_PART_MAX` go unmodified for full append-only wire compatibility.
fn encode_wire_frames(msg_id: u64, bytes: Vec<u8>) -> Vec<Vec<u8>> {
    if bytes.len() <= WIRE_PART_MAX {
        return vec![bytes];
    }
    let payload_max = WIRE_PART_MAX.saturating_sub(WIRE_CHUNK_HDR);
    let total = u32::try_from(bytes.len().div_ceil(payload_max)).unwrap_or(u32::MAX);
    bytes
        .chunks(payload_max)
        .enumerate()
        .map(|(i, chunk)| {
            let part = u32::try_from(i).unwrap_or(u32::MAX);
            encode_wire_part(msg_id, part, total, chunk)
        })
        .collect()
}

fn encode_wire_part(id: u64, part: u32, total: u32, chunk: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(WIRE_CHUNK_HDR + chunk.len());
    frame.extend_from_slice(&WIRE_CHUNK_MAGIC);
    frame.extend_from_slice(&id.to_be_bytes());
    frame.extend_from_slice(&part.to_be_bytes());
    frame.extend_from_slice(&total.to_be_bytes());
    frame.extend_from_slice(chunk);
    frame
}

fn legacy_wal_config(align: Alignment, max_groups: usize) -> anyhow::Result<LogConfig> {
    let cache_bytes = WAL_CACHE_BYTES.min(u64::try_from(max_groups).unwrap_or(1).saturating_mul(APPEND_MAX));
    LogConfig::derive(&Facts {
        align,
        sealed: false,
        largest_entry: LARGEST_ENTRY,
        disk_bytes: SHARD_DISK_BYTES,
        max_groups,
        cadence_entries: CADENCE_ENTRIES,
        cadence_bytes: CADENCE_BYTES,
        uncommitted_entries: UNCOMMITTED_ENTRIES,
        uncommitted_bytes: UNCOMMITTED_BYTES,
        cache_bytes,
    })
    .map_err(|e| anyhow::anyhow!("legacy conversation Raft WAL settings: {e:?}"))
}

fn open_legacy_wal_shard_existing(dir: &Path, shard: u32, max_groups: usize) -> anyhow::Result<(LegacyConvoLog, LegacyQuarantineRecovery)> {
    let path = shard_path(dir, shard);
    let align = Alignment::new(WAL_BLOCK).map_err(|e| anyhow::anyhow!("WAL block alignment: {e:?}"))?;
    let file = DeviceFile::open(&path, true, CachingRequest::PreferDirect, align)
        .map_err(|e| anyhow::anyhow!("opening legacy {}: {e:?}", path.display()))?;
    let cfg = legacy_wal_config(file.layout_block(), max_groups)?;
    let log_id = shard_log_id(shard);
    Log::open_quarantining(file, cfg, log_id)
        .map_err(|e| anyhow::anyhow!("opening legacy conversation Raft WAL at {}: {e:?}", path.display()))
}

#[cfg(test)]
fn create_legacy_wal_shard_for_test(dir: &Path, shard: u32, max_groups: usize) -> anyhow::Result<LegacyConvoLog> {
    let path = shard_path(dir, shard);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let align = Alignment::new(WAL_BLOCK).map_err(|e| anyhow::anyhow!("WAL block alignment: {e:?}"))?;
    let file = DeviceFile::open(&path, true, CachingRequest::PreferDirect, align)
        .map_err(|e| anyhow::anyhow!("creating legacy {}: {e:?}", path.display()))?;
    let cfg = legacy_wal_config(file.layout_block(), max_groups)?;
    Log::create(file, cfg, shard_log_id(shard))
        .map_err(|e| anyhow::anyhow!("creating legacy conversation Raft WAL at {}: {e:?}", path.display()))
}

fn discover_legacy_wal_shards(dir: &Path) -> anyhow::Result<Vec<(u32, PathBuf)>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else { continue };
        let Some(rest) = name.strip_prefix("convo-raft-").and_then(|s| s.strip_suffix(".log")) else {
            continue;
        };
        if !rest.is_empty()
            && rest.bytes().all(|b| b.is_ascii_digit())
            && let Ok(shard) = rest.parse::<u32>()
        {
            out.push((shard, entry.path()));
        }
    }
    out.sort_unstable_by_key(|(s, _)| *s);
    Ok(out)
}

fn migrate_legacy_hyper_logs(
    dir: &Path,
    legacy_files: &[(u32, PathBuf)],
    wal_config: &super::wal::WalConfig,
    legacy_max_groups: usize,
    meta: &MetaStore,
) -> anyhow::Result<Arc<super::wal::ConvoWal>> {
    // Query authoritative `(shard -> live gids)` from `session_slots` BEFORE reading legacy
    // `convo-raft-NNN.log` shards so orphaned/stale copies left on other shards never overwrite
    // or corrupt a live group's Raft log.
    let authoritative_slots = meta.all_slots()?;
    let mut live_by_shard: HashMap<u32, HashSet<u128>> = HashMap::new();
    for slot in authoritative_slots.values() {
        live_by_shard.entry(slot.shard).or_default().insert(slot.gid);
    }

    // Wipe any partial `segments/` left by an interrupted prior migration attempt.
    let segments_dir = dir.join("segments");
    if segments_dir.try_exists()? {
        std::fs::remove_dir_all(&segments_dir)
            .with_context(|| format!("wiping partial segmented WAL directory {}", segments_dir.display()))?;
        crate::blobs::chunks::sync_dir(dir)?;
    }

    let wal = super::wal::ConvoWal::open(dir, wal_config.clone())
        .with_context(|| format!("opening segmented conversation WAL in {} for legacy migration", dir.display()))?;

    let mut migrated_groups = 0usize;
    let mut skipped_orphans = 0usize;
    let migrate_res = (|| -> anyhow::Result<()> {
        for (shard, path) in legacy_files {
            let file_len = std::fs::metadata(path).map_or(0, |m| m.len());
            if file_len == 0 {
                continue;
            }
            let Some(live_gids) = live_by_shard.get(shard).filter(|s| !s.is_empty()) else {
                tracing::warn!(
                    shard,
                    path = %path.display(),
                    "skipping legacy convo WAL shard with no authoritative entries in session_slots"
                );
                continue;
            };
            let (log, qr) = match open_legacy_wal_shard_existing(dir, *shard, legacy_max_groups) {
                Ok(v) => v,
                Err(_) if legacy_max_groups != SHARD_GROUPS => open_legacy_wal_shard_existing(dir, *shard, SHARD_GROUPS)?,
                Err(e) => return Err(e),
            };
            if qr.transient_reads > 0 || !qr.quarantined.is_empty() {
                tracing::warn!(
                    shard,
                    transient_reads = qr.transient_reads,
                    quarantined = ?qr.quarantined,
                    "legacy conversation Raft WAL shard opened with quarantine recovery"
                );
            }
            let recovery = qr.recovery;

            let damaged_set: HashSet<u128> = recovery.damaged.iter().copied().collect();
            let mut live_damaged_ops: Vec<super::wal::WalOp> = Vec::new();
            for &gid in &recovery.damaged {
                if live_gids.contains(&gid) {
                    live_damaged_ops.push(super::wal::WalOp::MarkDamaged { gid });
                } else {
                    skipped_orphans = skipped_orphans.saturating_add(1);
                    tracing::warn!(
                        shard,
                        gid = %format_args!("{gid:032x}"),
                        "skipping orphaned damaged group in legacy convo WAL shard not present in session_slots"
                    );
                }
            }
            if !live_damaged_ops.is_empty() {
                wal.write_migration_batch(live_damaged_ops)
                    .map_err(|e| anyhow::anyhow!("migrating damaged groups from shard {shard}: {e}"))?;
            }

            let groups = log
                .groups()
                .map_err(|e| anyhow::anyhow!("listing legacy WAL shard {shard} groups: {e:?}"))?;
            for gid in groups {
                if !live_gids.contains(&gid) {
                    skipped_orphans = skipped_orphans.saturating_add(1);
                    tracing::warn!(
                        shard,
                        gid = %format_args!("{gid:032x}"),
                        "skipping orphaned group in legacy convo WAL shard not present in session_slots"
                    );
                    continue;
                }
                if damaged_set.contains(&gid) {
                    continue;
                }
                let Some(view) = log
                    .view(gid)
                    .map_err(|e| anyhow::anyhow!("reading legacy WAL view for {gid:032x} in shard {shard}: {e:?}"))?
                else {
                    continue;
                };
                let start = super::wal::WirePoint { index: view.start.index, term: view.start.term };
                let hard_state = view.hard_state.map(|h| super::wal::WireHardState {
                    term: h.term,
                    vote: h.vote,
                    commit: h.commit,
                    held_index: h.held.map_or(0, |p| p.index),
                    held_term: h.held.map_or(0, |p| p.term),
                });
                let mut proposals = Vec::with_capacity(view.proposals.len());
                for p in &view.proposals {
                    let decoded = hyper_durable::decode_entry(p.index, p.term, &p.bytes).ok_or_else(|| {
                        anyhow::anyhow!("decoding legacy proposal at index {} for {gid:032x}", p.index)
                    })?;
                    proposals.push(super::wal::WireEntry {
                        index: decoded.index,
                        term: decoded.term,
                        kind: decoded.kind.byte(),
                        context: decoded.context.to_vec(),
                        data: decoded.data.to_vec(),
                    });
                }
                let health = match view.uncertain {
                    Some(mark) => super::wal::WireHealth::Marked(super::wal::WirePoint {
                        index: mark.index,
                        term: mark.term,
                    }),
                    None => super::wal::WireHealth::Whole,
                };
                let released = view.released;
                let mut cursor = view.start.index.saturating_add(1);
                if cursor > view.last {
                    wal.write_migration_batch(vec![super::wal::WalOp::RelocateGroupState {
                        gid,
                        start,
                        hard_state,
                        proposals,
                        released,
                        health,
                        relocate_state: true,
                        entries: Vec::new(),
                    }])
                    .map_err(|e| anyhow::anyhow!("migrating legacy state-only group {gid:032x}: {e}"))?;
                } else {
                    let mut first_chunk = true;
                    while cursor <= view.last {
                        let page_entries = log
                            .entries(gid, cursor, view.last.saturating_add(1), 2 << 20)
                            .map_err(|e| {
                                anyhow::anyhow!(
                                    "reading legacy WAL entries [{cursor}..={}] for {gid:032x}: {e:?}",
                                    view.last
                                )
                            })?;
                        anyhow::ensure!(
                            !page_entries.is_empty(),
                            "legacy WAL shard {shard} returned empty page at index {cursor} for {gid:032x}"
                        );
                        let mut wire_entries = Vec::with_capacity(page_entries.len());
                        for (offset, e) in page_entries.iter().enumerate() {
                            let idx = cursor.saturating_add(u64::try_from(offset).unwrap_or(0));
                            let decoded = hyper_durable::decode_entry(idx, e.term, &e.bytes).ok_or_else(|| {
                                anyhow::anyhow!("decoding legacy entry at index {idx} for {gid:032x}")
                            })?;
                            wire_entries.push(super::wal::WireEntry {
                                index: decoded.index,
                                term: decoded.term,
                                kind: decoded.kind.byte(),
                                context: decoded.context.to_vec(),
                                data: decoded.data.to_vec(),
                            });
                        }
                        cursor = cursor.saturating_add(u64::try_from(wire_entries.len()).unwrap_or(0));
                        wal.write_migration_batch(vec![super::wal::WalOp::RelocateGroupState {
                            gid,
                            start,
                            hard_state: if first_chunk { hard_state } else { None },
                            proposals: if first_chunk { std::mem::take(&mut proposals) } else { Vec::new() },
                            released,
                            health,
                            relocate_state: first_chunk,
                            entries: wire_entries,
                        }])
                        .map_err(|e| anyhow::anyhow!("migrating legacy group {gid:032x} chunk: {e}"))?;
                        first_chunk = false;
                    }
                }
                migrated_groups = migrated_groups.saturating_add(1);
            }
            // Explicitly drop legacy `hyper_log::Log` handle (stopping its threads and closing its
            // OS file descriptor) strictly BEFORE unlinking any legacy `.log` files!
            drop(log);
        }
        // Validate strict log contiguity across EVERY migrated group BEFORE committing
        // `meta.commit_wal_migration()` or unlinking legacy `.log` files!
        wal.verify_all_groups_contiguous()
            .map_err(|e| anyhow::anyhow!("migrated segmented WAL failed contiguity check: {e}"))?;
        wal.sync_all_and_dir()
            .map_err(|e| anyhow::anyhow!("syncing migrated segmented WAL: {e}"))?;
        Ok(())
    })();

    if let Err(e) = migrate_res {
        wal.shutdown();
        return Err(e);
    }

    // Atomically flip `session_slots.shard = 0` and `meta_kv['wal_format'] = 'segmented-v1'`.
    if let Err(e) = meta.commit_wal_migration() {
        wal.shutdown();
        return Err(e);
    }

    // All legacy `hyper_log` handles are already dropped and metadata committed: unlink legacy `.log` files.
    let mut unlinked = false;
    for (_, path) in legacy_files {
        match std::fs::remove_file(path) {
            Ok(()) => unlinked = true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "could not unlink migrated legacy convo WAL file");
            }
        }
    }
    if unlinked {
        crate::blobs::chunks::sync_dir(dir)?;
    }
    tracing::info!(
        dir = %dir.display(),
        legacy_shards = legacy_files.len(),
        migrated_groups,
        skipped_orphans,
        "migrated legacy hyper-log conversation WAL shards to segmented-v1"
    );
    Ok(wal)
}

pub(crate) fn raft_settings(id: u64, depth: usize) -> anyhow::Result<Settings> {
    let mut settings = crate::sync::group::settings(id, depth)?;
    settings.core.pre_vote = true;
    settings.core.check_quorum = true;
    settings.core.forbid_even_quorum_shrink = true;
    settings.elections = hyper_raft::Elections::Suspicion;
    settings.disk = hyper_durable::Disk::Apart;
    Ok(settings)
}

fn raft_settings_with_witness(id: u64, depth: usize, witness: bool) -> anyhow::Result<Settings> {
    let mut settings = raft_settings(id, depth)?;
    settings.core.witness = witness;
    Ok(settings)
}

fn conf_change(member: u64, change_type: ConfChangeType) -> ConfChangeV2 {
    ConfChangeV2 { transition: ConfChangeTransition::Auto, changes: vec![ConfChangeSingle { change_type, node_id: member }], context: Vec::new() }
}

/// Generational arena handle addressing one replica inside a shard's [`ShardArenas`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ArenaHandle {
    bank: u32,
    handle: hyper_durable::Handle,
}

/// Waker passed to `hyper-durable::Owner` / `hyper-log` so WAL flush completions immediately wake
/// the owning shard thread with the exact `(bank, slot)` ready to drive.
struct ArenaWake {
    bank: u32,
    slot: u32,
    tx: Sender<Input>,
    pending: AtomicBool,
}

impl ArenaWake {
    fn new(bank: u32, slot: u32, tx: &Sender<Input>) -> Arc<Self> {
        Arc::new(Self { bank, slot, tx: tx.clone(), pending: AtomicBool::new(false) })
    }
}

impl Wake for ArenaWake {
    fn wake(self: Arc<Self>) { self.wake_by_ref(); }
    fn wake_by_ref(self: &Arc<Self>) {
        if !self.pending.swap(true, Ordering::AcqRel) {
            let _ = self.tx.send(Input::ArenaWake(self.bank, self.slot));
        }
    }
}

struct ArenaBank {
    owner: hyper_durable::Owner<ConvoStore, ConvoMachine, Bytes>,
    wake_states: Vec<Arc<ArenaWake>>,
    wakers: Vec<Waker>,
    sessions: Vec<Option<String>>,
}

impl ArenaBank {
    fn new(bank: u32, cap: usize, tx: &Sender<Input>) -> Self {
        let mut wake_states = Vec::with_capacity(cap);
        let mut owner_wakers = Vec::with_capacity(cap);
        let mut wakers = Vec::with_capacity(cap);
        for i in 0..cap {
            let slot = u32::try_from(i).unwrap_or(u32::MAX);
            let wake = ArenaWake::new(bank, slot, tx);
            let waker = Waker::from(Arc::clone(&wake));
            owner_wakers.push(waker.clone());
            wakers.push(waker);
            wake_states.push(wake);
        }
        Self {
            owner: hyper_durable::Owner::new(owner_wakers),
            wake_states,
            wakers,
            sessions: vec![None; cap],
        }
    }
}

/// Sharded collection of `hyper_durable::Owner` DRR arenas growing geometrically from
/// [`crate::sync::disk::GROUPS`] up to [`SHARD_GROUPS`] per bank so idle nodes reserve minimal
/// memory while busy shards scale to arbitrary active sessions with O(1) handle lookup.
struct ShardArenas {
    banks: Vec<ArenaBank>,
    tx: Sender<Input>,
    cursor: usize,
}

impl ShardArenas {
    fn new(tx: Sender<Input>) -> Self {
        Self { banks: Vec::new(), tx, cursor: 0 }
    }

    fn bank_capacity(index: usize) -> usize {
        crate::sync::disk::GROUPS
            .saturating_mul(1usize << index.min(5))
            .clamp(1, SHARD_GROUPS)
    }

    fn insert(&mut self, session: String, mut replica: SessionReplica) -> anyhow::Result<ArenaHandle> {
        for (idx, bank) in self.banks.iter_mut().enumerate() {
            match bank.owner.insert(replica) {
                Ok(handle) => {
                    if let Some(slot) = bank.sessions.get_mut(handle.slot()) {
                        *slot = Some(session);
                    }
                    let bank_id = u32::try_from(idx).context("arena bank index overflow")?;
                    return Ok(ArenaHandle { bank: bank_id, handle });
                }
                Err(hyper_durable::Full(returned)) => {
                    replica = *returned;
                }
            }
        }
        let idx = self.banks.len();
        let bank_id = u32::try_from(idx).context("arena bank index overflow")?;
        let mut bank = ArenaBank::new(bank_id, Self::bank_capacity(idx), &self.tx);
        let handle = bank
            .owner
            .insert(replica)
            .map_err(|_| anyhow::anyhow!("fresh DRR arena bank refused replica insertion"))?;
        if let Some(slot) = bank.sessions.get_mut(handle.slot()) {
            *slot = Some(session);
        }
        self.banks.push(bank);
        Ok(ArenaHandle { bank: bank_id, handle })
    }

    fn remove(&mut self, handle: ArenaHandle) -> Option<SessionReplica> {
        let bank = self.banks.get_mut(usize::try_from(handle.bank).ok()?)?;
        let replica = bank.owner.remove(handle.handle)?;
        if let Some(slot) = bank.sessions.get_mut(handle.handle.slot()) {
            *slot = None;
        }
        Some(replica)
    }

    fn get(&self, handle: ArenaHandle) -> Option<&SessionReplica> {
        let bank = self.banks.get(usize::try_from(handle.bank).ok()?)?;
        bank.owner.get(handle.handle)
    }

    fn get_mut(&mut self, handle: ArenaHandle) -> Option<&mut SessionReplica> {
        let bank = self.banks.get_mut(usize::try_from(handle.bank).ok()?)?;
        bank.owner.get_mut(handle.handle)
    }

    fn waker(&self, handle: ArenaHandle) -> Option<&Waker> {
        let bank = self.banks.get(usize::try_from(handle.bank).ok()?)?;
        bank.wakers.get(handle.handle.slot())
    }

    fn schedule(&mut self, handle: ArenaHandle) {
        if let Some(bank) = usize::try_from(handle.bank).ok().and_then(|i| self.banks.get_mut(i)) {
            bank.owner.schedule(handle.handle);
        }
    }

    fn clear_wake_pending(&self, bank_id: u32, slot: u32) -> Option<&str> {
        let bank = self.banks.get(usize::try_from(bank_id).ok()?)?;
        let idx = usize::try_from(slot).ok()?;
        if let Some(wake) = bank.wake_states.get(idx) {
            wake.pending.store(false, Ordering::Release);
        }
        bank.sessions.get(idx).and_then(Option::as_deref)
    }

    fn woken(&mut self, bank_id: u32, slot: u32) {
        if let (Some(bank), Ok(idx)) = (
            usize::try_from(bank_id).ok().and_then(|i| self.banks.get_mut(i)),
            usize::try_from(slot),
        ) {
            bank.owner.woken(idx);
        }
    }

    fn has_work(&self) -> bool {
        self.banks.iter().any(|b| b.owner.has_work())
    }

    /// Drive one fair DRR quantum (`hyper_durable::Owner::turn`) across all non-empty banks in
    /// round-robin bank order.
    fn turn(
        &mut self,
        now: u64,
        out: &mut Output<ApplyReceipt>,
        mut each: impl FnMut(String, Result<hyper_durable::Driven, ReplicaError>, &mut Output<ApplyReceipt>),
    ) -> usize {
        let n = self.banks.len();
        if n == 0 {
            return 0;
        }
        let start = self.cursor % n;
        self.cursor = (start + 1) % n;
        let mut total = 0usize;
        for offset in 0..n {
            let idx = (start + offset) % n;
            let Some(bank) = self.banks.get_mut(idx) else { continue };
            if !bank.owner.has_work() {
                continue;
            }
            let sessions = &bank.sessions;
            total = total.saturating_add(bank.owner.turn(now, out, |handle, outcome, output| {
                if let Some(session) = sessions.get(handle.slot()).and_then(Option::as_deref) {
                    each(session.to_owned(), outcome, output);
                }
            }));
        }
        total
    }
}

struct WalPoolState {
    session_slots: BTreeMap<String, SessionSlot>,
    terminal: BTreeMap<String, TerminalGroup>,
    pending_closes: BTreeMap<String, i64>,
}

/// Monotonic progress key for comparing a `meta.db` checkpoint against a legacy `state/<gid>.json`
/// checkpoint after a rollback + re-upgrade so newer progress is never overwritten or dropped.
fn checkpoint_progress(s: &SavedConvo) -> (u64, u64, u64, u8, u8, u8, u8) {
    (
        s.index,
        s.term,
        s.epoch,
        u8::from(s.closed_at_index.is_some()),
        u8::from(s.founding_index.is_none()),
        u8::from(s.verified_genesis.is_some()),
        u8::from(s.name_vote.is_some()),
    )
}

fn legacy_file_stamp(path: &Path) -> Option<String> {
    let md = std::fs::metadata(path).ok()?;
    let mtime_ns = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    Some(format!("{}:{mtime_ns}", md.len()))
}

/// Atomic durable SQLite metadata store (`<dir>/meta.db`) holding per-session WAL slot mappings
/// (`session_slots`) and Raft group checkpoints (`checkpoints`) in O(1) WAL-mode transactions.
/// Replaces the per-session O(N) `sessions.json` rewrite + `state/<gid>.json` temp-file/rename/sync_dir
/// storm while transparently importing legacy `sessions.json` and `state/<gid>.json` files on upgrade
/// and rollback/re-upgrade.
struct MetaStore {
    conn: Mutex<Option<rusqlite::Connection>>,
}

impl MetaStore {
    fn open(dir: &Path) -> anyhow::Result<Self> {
        use rusqlite::OptionalExtension as _;
        let path = dir.join("meta.db");
        let conn = rusqlite::Connection::open(&path).with_context(|| format!("opening {}", path.display()))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             PRAGMA fullfsync = ON;
             PRAGMA temp_store = MEMORY;
             PRAGMA busy_timeout = 5000;
             CREATE TABLE IF NOT EXISTS session_slots (
                 session TEXT PRIMARY KEY,
                 shard INTEGER NOT NULL,
                 gid BLOB NOT NULL
             );
             CREATE TABLE IF NOT EXISTS checkpoints (
                 gid BLOB PRIMARY KEY,
                 session TEXT NOT NULL,
                 data BLOB NOT NULL
             );
             CREATE TABLE IF NOT EXISTS meta_kv (
                 k TEXT PRIMARY KEY,
                 v TEXT NOT NULL
             );",
        )
        .with_context(|| format!("initializing {}", path.display()))?;

        let legacy_index = dir.join("sessions.json");
        let prev_sessions_stamp: Option<String> = conn
            .query_row("SELECT v FROM meta_kv WHERE k = 'legacy_sessions_stamp'", [], |r| r.get(0))
            .optional()?;
        let cur_sessions_stamp = legacy_file_stamp(&legacy_index);
        let sessions_changed = cur_sessions_stamp.is_some() && cur_sessions_stamp != prev_sessions_stamp;
        let legacy_slots: Option<BTreeMap<String, SessionSlot>> = if sessions_changed {
            match std::fs::read(&legacy_index) {
                Ok(b) => Some(serde_json::from_slice(&b).with_context(|| format!("decoding legacy conversation Raft index {}", legacy_index.display()))?),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(anyhow::Error::from(e).context(format!("reading {}", legacy_index.display()))),
            }
        } else {
            None
        };

        // Scan any legacy `state/<gid>.json` files on startup (empty on fresh `meta.db` installs)
        // so both initial upgrade and rollback -> re-upgrade import whichever checkpoint has higher
        // monotonic progress instead of resurrecting older state.
        let mut legacy_checkpoints: Vec<(u128, SavedConvo, Vec<u8>)> = Vec::new();
        let state_dir = dir.join("state");
        if let Ok(entries) = std::fs::read_dir(&state_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension().is_none_or(|e| e != "json") {
                    continue;
                }
                let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else { continue };
                if stem.len() != 32 {
                    continue;
                }
                let Ok(gid) = u128::from_str_radix(stem, 16) else { continue };
                let Ok(bytes) = std::fs::read(&p) else { continue };
                // Only migrate parseable legacy checkpoints; leave corrupt files on disk so
                // `load_checkpoint_bytes` fallback surfaces the error honestly.
                if let Ok(saved) = serde_json::from_slice::<SavedConvo>(&bytes) {
                    legacy_checkpoints.push((gid, saved, bytes));
                }
            }
        }

        if legacy_slots.is_some() || !legacy_checkpoints.is_empty() {
            conn.execute_batch("BEGIN IMMEDIATE")?;
            let migrate_res = (|| -> anyhow::Result<()> {
                {
                    if let Some(ref slots) = legacy_slots {
                        let mut st_slot = conn.prepare_cached("INSERT OR IGNORE INTO session_slots (session, shard, gid) VALUES (?1, ?2, ?3)")?;
                        for (session, slot) in slots {
                            st_slot.execute(rusqlite::params![session, i64::from(slot.shard), slot.gid.to_be_bytes().as_slice()])?;
                        }
                        if prev_sessions_stamp.is_some() {
                            // Re-upgrade after rollback: drop any slot retired by the older binary
                            // (absent from the newer `sessions.json` AND archived under `archive/`).
                            let existing_sessions: Vec<(String, Vec<u8>)> = {
                                let mut q = conn.prepare_cached("SELECT session, gid FROM session_slots")?;
                                let rows = q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?)))?;
                                let mut out = Vec::new();
                                for r in rows {
                                    out.push(r?);
                                }
                                out
                            };
                            let mut del = conn.prepare_cached("DELETE FROM session_slots WHERE session = ?1")?;
                            for (session, gid_bytes) in existing_sessions {
                                if !slots.contains_key(&session)
                                    && let Ok(arr) = <[u8; 16]>::try_from(gid_bytes)
                                {
                                    let gid = u128::from_be_bytes(arr);
                                    if dir.join("archive").join(format!("{gid:032x}.json")).exists() {
                                        del.execute(rusqlite::params![session])?;
                                    }
                                }
                            }
                        }
                        if let Some(ref stamp) = cur_sessions_stamp {
                            conn.execute("INSERT OR REPLACE INTO meta_kv (k, v) VALUES ('legacy_sessions_stamp', ?1)", [stamp])?;
                        }
                    }
                    let mut st_get = conn.prepare_cached("SELECT data FROM checkpoints WHERE gid = ?1")?;
                    let mut st_put = conn.prepare_cached(
                        "INSERT INTO checkpoints (gid, session, data) VALUES (?1, ?2, ?3) ON CONFLICT(gid) DO UPDATE SET session = excluded.session, data = excluded.data",
                    )?;
                    for (gid, legacy_saved, data) in &legacy_checkpoints {
                        let gid_bytes = gid.to_be_bytes();
                        let existing: Option<Vec<u8>> = st_get.query_row([gid_bytes.as_slice()], |r| r.get(0)).optional()?;
                        let should_write = match existing.and_then(|raw| serde_json::from_slice::<SavedConvo>(&raw).ok()) {
                            Some(cur) => checkpoint_progress(legacy_saved) > checkpoint_progress(&cur),
                            None => true,
                        };
                        if should_write {
                            st_put.execute(rusqlite::params![gid_bytes.as_slice(), &legacy_saved.session, data.as_slice()])?;
                        }
                    }
                }
                conn.execute_batch("COMMIT")?;
                Ok(())
            })();
            if let Err(e) = migrate_res {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(e);
            }
        }
        Ok(Self { conn: Mutex::new(Some(conn)) })
    }

    /// Checkpoint-truncate and close the underlying SQLite connection so Windows directory moves
    /// (`move_wal_dir_checked`) never hit `ERROR_SHARING_VIOLATION` and Unix never moves an
    /// uncheckpointed `meta.db-wal`.
    fn close(&self) {
        if let Some(conn) = self.conn.lock().take() {
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
            drop(conn);
        }
    }

    fn kv_get(&self, key: &str) -> anyhow::Result<Option<String>> {
        use rusqlite::OptionalExtension as _;
        let guard = self.conn.lock();
        let conn = guard.as_ref().context("conversation Raft metadata store is closed")?;
        let val = conn
            .prepare_cached("SELECT v FROM meta_kv WHERE k = ?1")?
            .query_row([key], |r| r.get(0))
            .optional()?;
        Ok(val)
    }

    fn commit_wal_migration(&self) -> anyhow::Result<()> {
        let guard = self.conn.lock();
        let conn = guard.as_ref().context("conversation Raft metadata store is closed")?;
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let res = (|| -> anyhow::Result<()> {
            conn.execute("UPDATE session_slots SET shard = 0", [])?;
            conn.execute(
                "INSERT OR REPLACE INTO meta_kv (k, v) VALUES ('wal_format', 'segmented-v1')",
                [],
            )?;
            conn.execute_batch("COMMIT")?;
            Ok(())
        })();
        if let Err(e) = res {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(e);
        }
        Ok(())
    }

    fn all_slots(&self) -> anyhow::Result<BTreeMap<String, SessionSlot>> {
        let guard = self.conn.lock();
        let conn = guard.as_ref().context("conversation Raft metadata store is closed")?;
        let mut stmt = conn.prepare_cached("SELECT session, shard, gid FROM session_slots")?;
        let mut out = BTreeMap::new();
        let rows = stmt.query_map([], |r| {
            let session: String = r.get(0)?;
            let shard: i64 = r.get(1)?;
            let gid_bytes: Vec<u8> = r.get(2)?;
            Ok((session, shard, gid_bytes))
        })?;
        for row in rows {
            let (session, shard_i64, gid_bytes) = row?;
            let shard = u32::try_from(shard_i64).context("invalid WAL shard id in meta.db")?;
            let gid_arr: [u8; 16] = gid_bytes.try_into().map_err(|_| anyhow::anyhow!("invalid WAL gid length in meta.db"))?;
            out.insert(session, SessionSlot { shard, gid: u128::from_be_bytes(gid_arr) });
        }
        Ok(out)
    }

    fn commit_new_group(&self, session: &str, slot: SessionSlot, checkpoint: &[u8]) -> anyhow::Result<()> {
        let guard = self.conn.lock();
        let conn = guard.as_ref().context("conversation Raft metadata store is closed")?;
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let res = (|| -> anyhow::Result<()> {
            let gid_bytes = slot.gid.to_be_bytes();
            conn.prepare_cached("INSERT OR REPLACE INTO session_slots (session, shard, gid) VALUES (?1, ?2, ?3)")?
                .execute(rusqlite::params![session, i64::from(slot.shard), gid_bytes.as_slice()])?;
            conn.prepare_cached("INSERT INTO checkpoints (gid, session, data) VALUES (?1, ?2, ?3) ON CONFLICT(gid) DO UPDATE SET session = excluded.session, data = excluded.data")?
                .execute(rusqlite::params![gid_bytes.as_slice(), session, checkpoint])?;
            conn.execute_batch("COMMIT")?;
            Ok(())
        })();
        if let Err(e) = res {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(e);
        }
        Ok(())
    }

    fn record_slot(&self, session: &str, slot: SessionSlot) -> anyhow::Result<()> {
        let guard = self.conn.lock();
        let conn = guard.as_ref().context("conversation Raft metadata store is closed")?;
        let gid_bytes = slot.gid.to_be_bytes();
        conn.prepare_cached("INSERT OR REPLACE INTO session_slots (session, shard, gid) VALUES (?1, ?2, ?3)")?
            .execute(rusqlite::params![session, i64::from(slot.shard), gid_bytes.as_slice()])?;
        Ok(())
    }

    fn remove_slot(&self, session: &str) -> anyhow::Result<()> {
        let guard = self.conn.lock();
        let conn = guard.as_ref().context("conversation Raft metadata store is closed")?;
        conn.prepare_cached("DELETE FROM session_slots WHERE session = ?1")?
            .execute(rusqlite::params![session])?;
        Ok(())
    }

    fn save_checkpoint(&self, gid: u128, session: &str, bytes: &[u8]) -> anyhow::Result<()> {
        let guard = self.conn.lock();
        let conn = guard.as_ref().context("conversation Raft metadata store is closed")?;
        let gid_bytes = gid.to_be_bytes();
        conn.prepare_cached("INSERT INTO checkpoints (gid, session, data) VALUES (?1, ?2, ?3) ON CONFLICT(gid) DO UPDATE SET session = excluded.session, data = excluded.data")?
            .execute(rusqlite::params![gid_bytes.as_slice(), session, bytes])?;
        Ok(())
    }

    fn save_checkpoints_batch(&self, batch: &[(u128, &str, &[u8])]) -> anyhow::Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        let guard = self.conn.lock();
        let conn = guard.as_ref().context("conversation Raft metadata store is closed")?;
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let res = (|| -> anyhow::Result<()> {
            {
                let mut stmt = conn.prepare_cached(
                    "INSERT INTO checkpoints (gid, session, data) VALUES (?1, ?2, ?3) ON CONFLICT(gid) DO UPDATE SET session = excluded.session, data = excluded.data",
                )?;
                for (gid, session, bytes) in batch {
                    let gid_bytes = gid.to_be_bytes();
                    stmt.execute(rusqlite::params![gid_bytes.as_slice(), *session, *bytes])?;
                }
            }
            conn.execute_batch("COMMIT")?;
            Ok(())
        })();
        if let Err(e) = res {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(e);
        }
        Ok(())
    }

    fn load_checkpoint_bytes(&self, gid: u128, legacy_path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
        use rusqlite::OptionalExtension as _;
        let gid_bytes = gid.to_be_bytes();
        let found: Option<Vec<u8>> = {
            let guard = self.conn.lock();
            let conn = guard.as_ref().context("conversation Raft metadata store is closed")?;
            conn.prepare_cached("SELECT data FROM checkpoints WHERE gid = ?1")?
                .query_row([gid_bytes.as_slice()], |r| r.get(0))
                .optional()?
        };
        let legacy: Option<Vec<u8>> = match std::fs::read(legacy_path) {
            Ok(raw) => Some(raw),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(anyhow::Error::from(e).context(format!("reading {}", legacy_path.display()))),
        };
        match (found, legacy) {
            (Some(meta_raw), Some(legacy_raw)) => {
                match (serde_json::from_slice::<SavedConvo>(&meta_raw), serde_json::from_slice::<SavedConvo>(&legacy_raw)) {
                    (Ok(meta_saved), Ok(legacy_saved)) if checkpoint_progress(&legacy_saved) > checkpoint_progress(&meta_saved) => Ok(Some(legacy_raw)),
                    (Err(_), Ok(_)) => Ok(Some(legacy_raw)),
                    _ => Ok(Some(meta_raw)),
                }
            }
            (Some(meta_raw), None) => Ok(Some(meta_raw)),
            (None, Some(legacy_raw)) => Ok(Some(legacy_raw)),
            (None, None) => Ok(None),
        }
    }
}

impl Drop for MetaStore {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.get_mut().take() {
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }
    }
}

/// Cold-path segmented WAL pool shared across conversation Raft shard worker threads.
/// Never locked on hot `Step`/`Propose`/`Drive` paths: only touched on group open, reopen,
/// retirement, terminal restore, and namespace inventory/freeze.
struct WalPool {
    dir: PathBuf,
    wal: Arc<super::wal::ConvoWal>,
    meta: Arc<MetaStore>,
    state: Mutex<WalPoolState>,
}

impl WalPool {
    fn open(
        dir: PathBuf,
        wal_config: super::wal::WalConfig,
        legacy_max_groups: usize,
    ) -> anyhow::Result<(Arc<Self>, BTreeMap<String, SessionSlot>)> {
        std::fs::create_dir_all(dir.join("state")).with_context(|| format!("creating {}", dir.join("state").display()))?;
        let archive_dir = dir.join("archive");
        std::fs::create_dir_all(&archive_dir)?;
        std::fs::create_dir_all(dir.join("incoming"))?;
        crate::blobs::chunks::sync_dir(&dir)?;
        let meta = Arc::new(MetaStore::open(&dir)?);

        let wal_format = meta.kv_get("wal_format")?;
        let legacy_files = discover_legacy_wal_shards(&dir)?;
        let wal = if wal_format.as_deref() != Some("segmented-v1") && !legacy_files.is_empty() {
            migrate_legacy_hyper_logs(&dir, &legacy_files, &wal_config, legacy_max_groups, &meta)?
        } else {
            if wal_format.as_deref() == Some("segmented-v1") && !legacy_files.is_empty() {
                // Prior migration committed meta_kv before unlinking legacy `.log` files: finish cleanup.
                let mut unlinked = false;
                for (_, path) in &legacy_files {
                    match std::fs::remove_file(path) {
                        Ok(()) => unlinked = true,
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => {
                            tracing::warn!(path = %path.display(), error = %e, "could not unlink leftover legacy convo WAL file");
                        }
                    }
                }
                if unlinked {
                    crate::blobs::chunks::sync_dir(&dir)?;
                }
            }
            let wal = super::wal::ConvoWal::open(&dir, wal_config)
                .with_context(|| format!("opening segmented conversation WAL in {}", dir.display()))?;
            if wal_format.as_deref() != Some("segmented-v1")
                && let Err(e) = meta.commit_wal_migration()
            {
                wal.shutdown();
                return Err(e);
            }
            wal
        };

        let persisted_slots = meta.all_slots()?;
        let mut terminal = BTreeMap::new();
        for entry in std::fs::read_dir(&archive_dir)? {
            let path = entry?.path();
            if path.extension().is_none_or(|e| e != "json") { continue; }
            let record = std::fs::read(&path).and_then(|bytes| serde_json::from_slice::<TerminalGroup>(&bytes).map_err(std::io::Error::other));
            match record {
                Ok(record) if path.file_stem().and_then(|s| s.to_str()) == Some(&format!("{:032x}", group_id(&record.session))) => {
                    if !persisted_slots.contains_key(&record.session) { terminal.insert(record.session.clone(), record); }
                }
                _ => tracing::warn!(path = %path.display(), "terminal conversation record cannot be verified; its session remains fenced"),
            }
        }
        let pending_closes_path = dir.join("pending-closes.json");
        let mut pending_closes: BTreeMap<String, i64> = match std::fs::read(&pending_closes_path) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
                tracing::warn!(error = %e, path = %pending_closes_path.display(), "unreadable conversation Raft pending-closes index; ignoring");
                BTreeMap::new()
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => {
                tracing::warn!(error = %e, path = %pending_closes_path.display(), "could not read conversation Raft pending-closes index");
                BTreeMap::new()
            }
        };
        pending_closes.retain(|s, _| !terminal.contains_key(s));
        let pool = Arc::new(Self {
            dir,
            wal,
            meta,
            state: Mutex::new(WalPoolState {
                session_slots: persisted_slots.clone(),
                terminal,
                pending_closes,
            }),
        });
        Ok((pool, persisted_slots))
    }

    fn save_pending_closes_locked(&self, pending: &BTreeMap<String, i64>) -> anyhow::Result<()> {
        let path = self.dir.join("pending-closes.json");
        let bytes = serde_json::to_vec(pending).context("encoding conversation Raft pending-closes index")?;
        save_atomic(&path, &bytes).with_context(|| format!("saving {}", path.display()))
    }

    fn record_pending_close(&self, session: &str, at: i64) {
        let mut st = self.state.lock();
        if st.terminal.contains_key(session) {
            return;
        }
        let prev = st.pending_closes.get(session).copied();
        let next = prev.map_or(at, |p| p.min(at));
        if prev == Some(next) {
            return;
        }
        st.pending_closes.insert(session.to_owned(), next);
        if let Err(e) = self.save_pending_closes_locked(&st.pending_closes) {
            tracing::warn!(%session, error = %format!("{e:#}"), "persisting pending conversation Raft close failed");
        }
    }

    fn clear_pending_close(&self, session: &str) {
        let mut st = self.state.lock();
        if st.pending_closes.remove(session).is_some()
            && let Err(e) = self.save_pending_closes_locked(&st.pending_closes)
        {
            tracing::warn!(%session, error = %format!("{e:#}"), "pruning pending conversation Raft close failed");
        }
    }

    fn has_pending_close(&self, session: &str) -> bool {
        self.state.lock().pending_closes.contains_key(session)
    }

    fn pending_closes_for_shard(&self, shard_idx: usize, num_shards: usize) -> BTreeMap<String, i64> {
        self.state
            .lock()
            .pending_closes
            .iter()
            .filter(|(s, _)| shard_of(s, num_shards) == shard_idx)
            .map(|(s, at)| (s.clone(), *at))
            .collect()
    }

    fn state_path(&self, gid: u128) -> PathBuf {
        self.dir.join("state").join(format!("{gid:032x}.json"))
    }

    fn archive_path(&self, session: &str) -> PathBuf {
        self.dir.join("archive").join(format!("{:032x}.json", group_id(session)))
    }

    fn claim_new_group(&self, session: &str) -> anyhow::Result<(SessionSlot, ConvoStore)> {
        let gid = group_id(session);
        let gs = self
            .wal
            .claim(gid)
            .map_err(|e| anyhow::anyhow!("claiming segmented WAL group {gid:032x} for {session}: {e}"))?;
        Ok((SessionSlot { shard: 0, gid }, gs))
    }

    fn claim_existing(&self, session: &str, slot: SessionSlot) -> anyhow::Result<ConvoStore> {
        let gs = self
            .wal
            .claim(slot.gid)
            .map_err(|e| anyhow::anyhow!("claiming segmented WAL group {:032x} for {session}: {e}", slot.gid))?;
        self.state.lock().session_slots.insert(session.to_owned(), SessionSlot { shard: 0, gid: slot.gid });
        Ok(gs)
    }

    fn claim_for_repair(&self, gid: u128) -> anyhow::Result<ConvoStore> {
        self.wal
            .claim(gid)
            .map_err(|e| anyhow::anyhow!("claiming repair WAL group {gid:032x}: {e}"))
    }

    fn remove_group(&self, gid: u128) -> anyhow::Result<()> {
        self.wal
            .remove_group(gid)
            .map_err(|e| anyhow::anyhow!("removing WAL group {gid:032x}: {e}"))
    }

    fn release_claim(&self, _wal_shard: u32) {}

    fn wal_stats(&self) -> super::wal::WalStats {
        self.wal.stats()
    }

    fn meta(&self) -> Arc<MetaStore> {
        Arc::clone(&self.meta)
    }

    fn load_checkpoint_bytes(&self, gid: u128) -> anyhow::Result<Vec<u8>> {
        let legacy = self.state_path(gid);
        self.meta
            .load_checkpoint_bytes(gid, &legacy)?
            .with_context(|| format!("missing conversation Raft checkpoint {gid:032x}"))
    }

    fn commit_new_group(&self, session: &str, slot: SessionSlot, checkpoint: &[u8]) -> anyhow::Result<()> {
        let mut st = self.state.lock();
        let prev = st.session_slots.insert(session.to_owned(), slot);
        if let Err(e) = self.meta.commit_new_group(session, slot, checkpoint) {
            match prev {
                Some(old) => { st.session_slots.insert(session.to_owned(), old); }
                None => { st.session_slots.remove(session); }
            }
            return Err(e);
        }
        Ok(())
    }

    fn record_slot(&self, session: &str, slot: SessionSlot) -> anyhow::Result<()> {
        let mut st = self.state.lock();
        let prev = st.session_slots.insert(session.to_owned(), slot);
        if let Err(e) = self.meta.record_slot(session, slot) {
            match prev {
                Some(old) => { st.session_slots.insert(session.to_owned(), old); }
                None => { st.session_slots.remove(session); }
            }
            return Err(e);
        }
        Ok(())
    }

    fn commit_retirement(&self, session: &str, slot: SessionSlot, record: TerminalGroup) -> anyhow::Result<()> {
        let mut st = self.state.lock();
        st.session_slots.remove(session);
        if let Err(e) = self.meta.remove_slot(session) {
            st.session_slots.insert(session.to_owned(), slot);
            return Err(e);
        }
        st.terminal.insert(session.to_owned(), record);
        if st.pending_closes.remove(session).is_some()
            && let Err(e) = self.save_pending_closes_locked(&st.pending_closes)
        {
            tracing::warn!(%session, error = %format!("{e:#}"), "pruning retired pending conversation Raft close failed");
        }
        Ok(())
    }

    fn slot_of(&self, session: &str) -> Option<SessionSlot> {
        self.state.lock().session_slots.get(session).copied()
    }

    fn has_slot(&self, session: &str) -> bool {
        self.state.lock().session_slots.contains_key(session)
    }

    fn has_terminal(&self, session: &str) -> bool {
        self.state.lock().terminal.contains_key(session)
    }

    fn terminal_get(&self, session: &str) -> Option<TerminalGroup> {
        self.state.lock().terminal.get(session).cloned()
    }

    fn terminal_remove(&self, session: &str) {
        self.state.lock().terminal.remove(session);
    }

    fn terminal_missing_member_for_shard(&self, member: u64, shard_idx: usize, num_shards: usize) -> Vec<String> {
        self.state
            .lock()
            .terminal
            .iter()
            .filter(|(session, group)| group.can_serve_late && shard_of(session, num_shards) == shard_idx && !group.members.contains(&member))
            .map(|(session, _)| session.clone())
            .collect()
    }

    fn sessions_on_wal_shard(&self, wal_shard: u32, shard_idx: usize, num_shards: usize) -> Vec<String> {
        self.state
            .lock()
            .session_slots
            .iter()
            .filter(|(s, slot)| slot.shard == wal_shard && shard_of(s, num_shards) == shard_idx)
            .map(|(s, _)| s.clone())
            .collect()
    }

    fn all_slots(&self) -> BTreeMap<String, SessionSlot> {
        self.state.lock().session_slots.clone()
    }

    fn inventory(&self) -> Vec<String> {
        let st = self.state.lock();
        st.session_slots.keys().chain(st.terminal.keys()).cloned().collect()
    }

    #[cfg(test)]
    fn wal_shard_count(&self) -> usize {
        self.wal.stats().segments
    }

    fn close_all(&self) {
        self.wal.shutdown();
        self.meta.close();
    }
}

struct SnapshotBudgetState {
    in_flight: usize,
    bytes: usize,
}

/// Process-wide snapshot worker and memory budget shared across all Raft shards so simultaneous
/// compactions or snapshot transfers across shards cannot exceed available parallelism or room.
struct SnapshotBudget {
    max_workers: usize,
    state: Mutex<SnapshotBudgetState>,
}

impl SnapshotBudget {
    fn new() -> Self {
        Self {
            max_workers: thread::available_parallelism().map(usize::from).unwrap_or(1),
            state: Mutex::new(SnapshotBudgetState { in_flight: 0, bytes: 0 }),
        }
    }

    fn try_acquire(&self, charge: usize, force: bool) -> bool {
        let mut st = self.state.lock();
        if !force && st.in_flight >= self.max_workers {
            return false;
        }
        if !force && st.in_flight != 0 && charge.saturating_add(st.bytes) > crate::memory::room::share() {
            return false;
        }
        st.in_flight = st.in_flight.saturating_add(1);
        st.bytes = st.bytes.saturating_add(charge);
        true
    }

    fn release(&self, charge: usize) {
        let mut st = self.state.lock();
        st.in_flight = st.in_flight.saturating_sub(1);
        st.bytes = st.bytes.saturating_sub(charge);
    }
}

struct OutputWake(Sender<Input>);
impl Wake for OutputWake { fn wake(self: Arc<Self>) { let _ = self.0.send(Input::OutputReady); } }

enum TransferTarget {
    Named(String),
    Id(u64),
    BestVoter,
}

#[derive(Debug)]
struct TransferAccepted {
    target_id: u64,
    target_name: String,
    from_epoch: u64,
    from_term: u64,
    timeout: Duration,
}

enum Input {
    OutputReady,
    NodeEvidence,
    ArenaWake(u32, u32),
    ResumeWalShard(u32),
    NamesUpdated(Sender<()>),
    CollectUnfounded(Sender<Vec<(String, Option<FrozenOrigin>)>>),
    Shutdown,
    SetStore(Store),
    RegisterPeers(Vec<String>),
    RegisterMembers(Vec<(String, bool, Option<bool>, bool)>),
    SetPeerV2(String, bool),
    SetPeerV3(u64, bool),
    SetPeerExecutor(String, bool),
    SetPeerWitness(u64, bool),
    PeerUnreachable(String),
    ForgetPeer(String),
    ReportSnapshot {
        session: String,
        peer_name: String,
        arrived: bool,
    },
    OpenLeader {
        policy: Policy,
        session: String,
        epoch: u64,
        encoded: Vec<PendingProposal>,
        bytes: usize,
        reply: Option<Sender<anyhow::Result<GroupStatus>>>,
    },
    Propose {
        session: String,
        epoch: u64,
        encoded: Vec<PendingProposal>,
        bytes: usize,
        leadership_only_cancel: bool,
        recovery_move: bool,
        reply: Option<Sender<anyhow::Result<()>>>,
    },
    TriggerReopen {
        session: String,
        reply: Option<futures::channel::oneshot::Sender<()>>,
    },
    Close {
        session: String,
        at: i64,
    },
    Transfer {
        digest: Option<String>,
        epoch: Option<u64>,
        session: String,
        target: TransferTarget,
        reply: futures::channel::oneshot::Sender<anyhow::Result<TransferAccepted>>,
    },
    CancelTransfer {
        session: String,
        target_id: u64,
        from_epoch: u64,
    },
    Step {
        from_node: String,
        session: String,
        bytes: Vec<u8>,
    },
    IncomingSnapshot { from: String, session: String, peer_version: u64, charge: usize, message: Option<Box<Message>> },
    SnapshotStaged { session: String, peer: u64, charge: usize, generation: ArenaHandle, result: Result<SnapshotSend, String> },
    SnapshotPinned { session: String, generation: ArenaHandle },
    SnapshotReady {
        charge: usize,
        generation: ArenaHandle,
        session: String,
        at: Point,
        conf: ConfState,
        keep: u64,
        result: Result<Vec<u8>, String>,
    },
    #[cfg(test)]
    ProcessRefusal(String, u64, Sender<bool>),
    #[cfg(test)]
    NextTimer(Sender<Option<u64>>),
    #[cfg(test)]
    DriveDue,
    FlushWait(Sender<bool>),
    #[cfg(test)]
    ForceCompact {
        session: String,
        keep: u64,
        reply: Sender<anyhow::Result<()>>,
    },
    #[cfg(test)]
    InjectRawProposal {
        session: String,
        raw: Vec<u8>,
        reply: Sender<anyhow::Result<()>>,
    },
    #[cfg(test)]
    FailNextPersist {
        session: String,
        reply: Sender<anyhow::Result<()>>,
    },
    #[cfg(test)]
    SnapshotState {
        session: String,
        reply: Sender<(u32, bool, usize)>,
    },
    #[cfg(test)]
    PeerProgress {
        session: String,
        peer: u64,
        reply: Sender<Option<(hyper_raft::progress::ProgressState, bool)>>,
    },
}

struct OpenWaiter {
    reply: Sender<anyhow::Result<GroupStatus>>,
    admission: Arc<Mutex<AdmissionState>>,
}

impl Drop for OpenWaiter {
    fn drop(&mut self) { release_admission(&self.admission, size_of::<Self>()); }
}

#[derive(Clone, Copy)]
struct ObservedBefore {
    applied: u64,
    term: u64,
    leader: u64,
    epoch: u64,
    owned_before: bool,
    voters_len: usize,
    learners_len: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PendingConf {
    AddLearners(Vec<u64>),
    PromoteVoters(Vec<u64>),
    RemoveNodes(Vec<u64>),
    /// Atomic `N -> N` (e.g. `3 -> 3`) voter swap: demote `demote` to learner AND promote
    /// `promote` to voter in one joint configuration change.
    SwapVoter { demote: u64, promote: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct InFlightChange {
    kind: PendingConf,
    started_at: Instant,
}

impl InFlightChange {
    fn is_done(&self, conf: &ConfState) -> bool {
        if !conf.voters_outgoing.is_empty() {
            return false;
        }
        match &self.kind {
            PendingConf::AddLearners(ids) => {
                ids.iter().all(|id| conf.learners.contains(id) || conf.learners_next.contains(id) || conf.voters.contains(id))
            }
            PendingConf::PromoteVoters(ids) => ids.iter().all(|id| conf.voters.contains(id)),
            PendingConf::RemoveNodes(ids) => {
                ids.iter().all(|id| !conf.learners.contains(id) && !conf.learners_next.contains(id) && !conf.voters.contains(id))
            }
            PendingConf::SwapVoter { demote, promote } => {
                !conf.voters.contains(demote) && conf.voters.contains(promote)
            }
        }
    }

    fn counts_as_joined(&self) -> bool {
        !matches!(self.kind, PendingConf::RemoveNodes(_))
    }
}

struct SessionGroup {
    handle: ArenaHandle,
    membership: super::liveness::Membership,
    /// Partition-safe eviction limiter + no-even-cliff configuration guard.
    quorum_guard: QuorumGuard,
    /// Earliest monotonic `liveness.now_ns()` when eviction budget next allows a voter eviction.
    eviction_retry_ns: Option<u64>,
    // Process failure and storage handover are deliberately independent.
    indexed_membership: u64,
    local_disk_slow: bool,
    handed_over: u64,
    more: bool,
    deferred_wake: bool,
    before_drive: Option<ObservedBefore>,
    process_round: Option<Box<super::custody::Round>>,
    process_watch: Option<Box<super::custody::Watch>>,
    reaffirm_term: Option<u64>,
    abandon_term: Option<u64>,
    /// Cancelled `leadership_only` transfer `(from_epoch, target_id)` fenced against in-flight
    /// queued `MoveIntent` entries applying after `Input::CancelTransfer` (Blocker #7).
    cancelled_leadership_transfers: BTreeSet<(u64, u64)>,
    held_owner: Option<u64>,
    lost_owner: Option<u64>,
    deadline: Option<Instant>,
    rejected_witnesses: BTreeSet<u64>,
    genesis_witnesses: BTreeSet<u64>,
    sealing_term: Option<u64>,
    founding_epoch: Option<u64>,
    publication_term: Option<u64>,
    blocked_proof: usize,
    sent_proof: Option<(u64, u64, u64, bool)>,
    peer_commit: (u64, u64),
    founding_voter_commits: BTreeMap<u64, (u64, u64)>,
    applied_waiters: VecDeque<(CommitTag, u64, usize)>,
    bookkeeping_term: u64,
    // A sent v2/v3 suffix can still be in WAL flight before machine.{chunked,v3}_through advances.
    v2_suffix: bool,
    v3_suffix: bool,
    wanted_learners: BTreeSet<u64>,
    /// Peers removed from this group via `ConfChangeType::RemoveNode` so `TerminalGroup` keeps
    /// recognizing them for anti-resurrection `KRT1` replies after retirement.
    removed_members: BTreeSet<u64>,
    /// In-flight membership change (supports multi-member batches and atomic voter swaps).
    changing: Option<InFlightChange>,
    /// Queued proposals awaiting leader election, WAL window, or stall recovery (oversized rows
    /// are lazily chunked per Raft term and reset cleanly on term change or `reopen_fenced`).
    pending_proposals: VecDeque<PendingProposal>,
    /// Callers waiting in `propose_sync` for true WAL + Raft quorum commit + state machine apply,
    /// keyed by the 8-byte `commit_tag` attached to `EntryRef::context`.
    credits: HashMap<CommitTag, usize>,
    commit_waiters: HashMap<CommitTag, Sender<anyhow::Result<()>>>,
    /// Pending automatic failover ownership claim `(claim_tag, new_epoch, term, previous_leader)`
    /// awaiting true Raft quorum commit + apply BEFORE `FailoverEvent::Claimed` is emitted.
    pending_claim: Option<(CommitTag, u64, u64, String)>,
    open_waiters: Vec<OpenWaiter>,
    /// True while a background `SHARE_FS` snapshot job is building this group's snapshot image.
    snapshot_building: bool,
    snapshot_pinning: bool,
    snapshot_failures: u32,
    /// After a failed build or compaction, the applied index and compactable bytes it failed at:
    /// none is tried again until the log grows by the cadence that makes a compaction due
    /// (`sync::disk::due`), a caller proposes to it while it's stalled, this node's disk verdict
    /// changes, or the store is replaced. A failure is retried no more often than a group
    /// compacts, and nothing is timed.
    snapshot_held: Option<(u64, u64)>,
    /// Whether this node was the Raft leader on the previous drive pass (drives automatic failover
    /// `Claimed` and returning-leader `LostLeadership` transitions).
    was_leader: bool,
    /// Applied index when last reopened from a fence; once `applied > reopened_at_index`, reopen
    /// backoff resets cleanly.
    reopened_at_index: Option<u64>,
    #[cfg(test)]
    compact_waiters: Vec<Sender<anyhow::Result<()>>>,
    /// Set on groups reopened from WAL so we wait until committed WAL entries finish replaying
    /// before checking whether this node is still the sole voter and campaigning.
    needs_restart_campaign: bool,
    /// F-02: Set when a closed multi-voter group is restored from its terminal archive to catch up
    /// a returning/late member; stays armed (without blocking `flush()`) until `membership.timed()`
    /// becomes true, then triggers `replica.campaign()` if no leader has emerged yet.
    needs_terminal_campaign: bool,
    /// Authenticated `KRT1` `(term, commit)` received from a voting leader/member so followers
    /// retire once `closed_at_index` commits and applies locally instead of campaigning forever.
    retire_noticed: Option<(u64, u64)>,
    /// Peers that have already confirmed terminal retirement via `KRT1` (counted as caught up).
    retired_peers: BTreeSet<u64>,
    /// Whether the leader has already issued an immediate commit heartbeat after applying close.
    retire_beat_sent: bool,
    /// Next retry deadline (`liveness.now_ns()`) for commit heartbeat / follower `KRT1` retirement probe.
    retire_retry: Option<u64>,
    /// Backoff exponent for follower/learner `KRT1` retirement probes.
    retire_probe_attempts: u32,
    /// Durable close intent awaiting Raft commit (prevents failover claim/resurrection before commit).
    pending_close: Option<i64>,
    /// Raft term in which this leader already proposed `Row::Closed` for `pending_close`.
    close_proposed_term: Option<u64>,
    /// Next retry deadline (`liveness.now_ns()`) for forwarding `KCL1` close intent to voters.
    close_forward_retry: Option<u64>,
    /// Backoff exponent for `KCL1` close forwards.
    close_forward_attempts: u32,
    compacted: u64,
    compacting: bool,
    writes_out: usize,
}

/// Fast lock-protected read snapshot refreshed by each shard thread after its drive pass, so
/// HTTP/routing reads (`leader_of`, `status`, `all_status`, `summary`) never block on disk I/O.
#[derive(Default)]
struct Shared {
    start_holds: std::sync::Weak<crate::frontdoor::start_outbox::Outbox>,
    needs_roster: bool,
    peer_gen: u64,
    enrolled: BTreeSet<u64>,
    v3_peers: BTreeSet<u64>,
    wanted_learners: HashMap<String, BTreeSet<u64>>,
    active_transfers: HashSet<String>,
    custody: Option<CustodyChanges>,
    store: Option<Store>,
    statuses: BTreeMap<String, GroupStatus>,
    changed: Arc<crate::rt::Changed>,
    /// Maintained incrementally on dirty updates so `summary()` and metrics never scan all groups.
    leading_count: usize,
    #[cfg(test)]
    shard_count: usize,
    #[cfg(test)]
    wire_chunks_sent: u64,
    /// Writes that became durable, summed over the node's groups: a test's measure of progress.
    #[cfg(test)]
    durable_writes: u64,
}

#[derive(Default)]
struct CustodyChanges {
    ids: HashSet<String>,
    bytes: usize,
    rescan: bool,
}

impl Shared {
    fn note_custody(&mut self, id: &str) {
        let Some(changes) = &mut self.custody else { return };
        if changes.rescan || changes.ids.contains(id) { return; }
        let bytes = changes.bytes.saturating_add(size_of::<String>()).saturating_add(id.len());
        if bytes > crate::memory::room::share() {
            *changes = CustodyChanges { rescan: true, ..Default::default() };
        } else {
            changes.ids.insert(id.to_owned());
            changes.bytes = bytes;
        }
    }
}

#[derive(Default)]
struct RecoveryWork {
    founding_epoch: Option<u64>,
    wanted_learners: BTreeSet<u64>,
    pending: VecDeque<PendingProposal>,
    credits: HashMap<CommitTag, usize>,
    commit_waiters: HashMap<CommitTag, Sender<anyhow::Result<()>>>,
    open_waiters: Vec<OpenWaiter>,
    #[cfg(test)]
    compact_waiters: Vec<Sender<anyhow::Result<()>>>,
}

fn send_process_evidence(
    out: &crate::memory::queue::Sender<Outgoing>,
    session: &str,
    from: u64,
    to: u64,
    name: &str,
    term: u64,
    frame: super::custody::Wire,
) -> usize {
    use crate::memory::queue::Weigh as _;
    let Ok(context) = frame.context() else {
        return 0;
    };
    let mut m = hyper_raft::proto::message(to, MessageType::MsgHeartbeatResponse);
    m.from = from;
    m.term = term;
    m.context = context;
    out.try_send(Outgoing {
        session: session.to_owned(),
        to_id: to,
        to_name: name.to_owned(),
        bytes: m.encode_to_vec(),
        is_snapshot: false,
        snapshot_last: false,
    })
    .err()
    .map_or(0, |e| e.into_inner().weight())
}

impl SessionGroup {
    /// CP-T3.2. The next execution epoch starts only when this exact claim is applied.
    fn propose_claim(
        &mut self,
        replica: &SessionReplica,
        session: &str,
        me: &str,
        member: u64,
        process_loss: Option<super::custody::Certificate>,
        use_v3: bool,
    ) -> bool {
        let machine = replica.machine();
        let Some(next) = machine.epoch.checked_add(1) else {
            return false;
        };
        let term = replica.term();
        if let Some((_, epoch, pending_term, _)) = self.pending_claim.as_ref() {
            return *epoch == next && *pending_term == term;
        }
        let rows = build_failover_claim_rows(session, me, next, machine.applied_session.as_ref());
        if !rows.iter().all(|r| valid_row(r, session, me, next)) {
            return false;
        }
        let entry = ConvoEntry {
            process_loss: process_loss.map(Box::new),
            owner_run: self
                .membership
                .shared
                .with(|l| l.observed_run(member))
                .flatten(),
            reaffirm: false,
            seal_voters: Vec::new(),
            genesis_charter: None,
            genesis_members: Vec::new(),
            seal: None,
            opening: None,
            session: session.to_owned(),
            leader: me.to_owned(),
            epoch: next,
            rows,
            policy: None,
            claim_from: Some(machine.epoch),
            native_move: None,
        };
        let Ok(bytes) = encode_convo_entry(&entry, use_v3) else {
            return false;
        };
        let tag = CommitTag::new(member, term);
        let mut proposal = PendingProposal::from_entry(bytes);
        proposal.commit_tag = Some(tag);
        self.pending_claim = Some((tag, next, term, machine.leader_name.clone()));
        self.pending_proposals.push_front(proposal);
        true
    }

    fn ownership_command(
        &mut self,
        replica: &SessionReplica,
        session: &str,
        owner: &str,
        reaffirm: bool,
        native_move: Option<MoveIntent>,
        use_v3: bool,
    ) -> anyhow::Result<()> {
        let leadership_transfer = native_move
            .as_ref()
            .filter(|m| m.leadership_only && !m.cancel && !m.ready)
            .map(|m| (m.epoch, node_id(&m.target)));
        let entry = ConvoEntry {
            process_loss: None,
            owner_run: None,
            reaffirm,
            seal_voters: Vec::new(),
            genesis_charter: None,
            genesis_members: Vec::new(),
            seal: None,
            opening: None,
            session: session.to_owned(),
            leader: owner.to_owned(),
            epoch: replica.machine().epoch,
            rows: Vec::new(),
            policy: None,
            claim_from: None,
            native_move,
        };
        let mut pending = PendingProposal::from_entry(encode_convo_entry(&entry, use_v3)?);
        pending.leadership_transfer = leadership_transfer;
        self.pending_proposals.push_front(pending);
        Ok(())
    }

    fn process_verdict(&self, replica: &SessionReplica, owner: u64) -> Option<(u64, bool)> {
        self.membership
            .shared
            .with(|l| {
                let seen = l.observed_run(owner)?;
                // A later authenticated boot is positive proof the committed execution
                // incarnation ended. Unmarked legacy epochs require a common observed run.
                let run = replica.machine().owner_run.unwrap_or(seen);
                Some((
                    run,
                    seen > run
                        || seen == run
                            && (l.stopped(owner)
                                || l.trust(owner) == Some(hyper_timing::Trust::Suspected)),
                ))
            })
            .flatten()
    }

    fn matches_process_query(&self, replica: &SessionReplica, q: super::custody::Query) -> bool {
        let machine = replica.machine();
        replica.term() == q.term
            && machine.published()
            && machine.epoch == q.epoch
            && node_id(&machine.leader_name) == q.owner
            && machine.genesis.as_ref().map(|g| g.digest) == q.origin
            && machine.owner_run.is_none_or(|run| run == q.run)
            && machine.policy.unwrap_or_default().auto_failover
    }

    /// A watcher only speaks while its current leader is trying to take a different
    /// process's custody. A negative answer parks until the underlying verdict changes.
    fn answer_process_watch(
        &mut self,
        replica: &SessionReplica,
        session: &str,
        peers: &BTreeMap<u64, String>,
        out: &crate::memory::queue::Sender<Outgoing>,
    ) {
        let Some(watch) = self.process_watch.as_ref() else {
            return;
        };
        let leader = watch.leader;
        let q = watch.query;
        if replica.leader() != leader
            || self
                .membership
                .shared
                .with(|l| l.observed_run(leader))
                .flatten()
                != Some(q.leader_run)
            || !self.matches_process_query(replica, q)
            || !super::custody::voters(replica.configuration()).any(|v| v == replica.id())
        {
            self.process_watch = None;
            return;
        }
        let lost =
            replica.id() != q.owner && self.process_verdict(replica, q.owner) == Some((q.run, true));
        let Some(watch) = self.process_watch.as_mut() else {
            return;
        };
        if watch.answered == Some(lost) {
            return;
        }
        let version = watch.serial.saturating_add(1);
        if let Some(name) = peers.get(&leader) {
            let Some(run) = self
                .membership
                .shared
                .with(|l| l.observed_run(replica.id()))
                .flatten()
            else {
                return;
            };
            let blocked = send_process_evidence(
                out,
                session,
                replica.id(),
                leader,
                name,
                q.term,
                super::custody::Wire::Answer {
                    query: q,
                    witness_run: run,
                    serial: version,
                    lost,
                },
            );
            if blocked == 0 {
                watch.answered = Some(lost);
                watch.serial = version;
            } else {
                self.blocked_proof = self.blocked_proof.max(blocked);
            }
        }
    }

    fn corroborated_loss(
        &mut self,
        replica: &SessionReplica,
        session: &str,
        owner: u64,
        run: u64,
        peers: &BTreeMap<u64, String>,
        out: &crate::memory::queue::Sender<Outgoing>,
    ) -> bool {
        use super::custody::{Query, Round, Wire, voters};
        let Some(election) = self.membership.election() else {
            self.process_round = None;
            return false;
        };
        let local = replica.id();
        let term = replica.term();
        let epoch = replica.machine().epoch;
        let origin = replica.machine().genesis.as_ref().map(|g| g.digest);
        let conf = replica.configuration();
        let now = self.membership.shared.now_ns();
        let Some(leader_run) = self
            .membership
            .shared
            .with(|l| l.observed_run(local))
            .flatten()
        else {
            self.process_round = None;
            return false;
        };
        let new = self.process_round.as_ref().is_none_or(|r| {
            r.query.leader_run != leader_run
                || r.voters != conf.voters
                || r.outgoing != conf.voters_outgoing
                || (
                    r.query.owner,
                    r.query.epoch,
                    r.query.run,
                    r.query.term,
                    r.query.origin,
                ) != (owner, epoch, run, term, origin)
        });
        let expired = self
            .process_round
            .as_ref()
            .is_some_and(|r| r.retry.is_some_and(|t| now >= t));
        if new || expired {
            let freshness = self
                .membership
                .shared
                .with(|l| l.report(owner).and_then(|p| p.freshness))
                .flatten()
                .unwrap_or(election);
            let measured = u64::try_from(election.max(freshness).as_nanos()).unwrap_or(u64::MAX);
            let previous = self.process_round.as_deref().filter(|_| !new);
            let servicing = previous.map_or(0, |r| r.servicing);
            let window = measured.saturating_add(servicing);
            // Only retransmission backs off after a missing response. Freshness grows
            // from actual answer time and the detector; silence cannot extend a vote.
            let backoff = previous
                .filter(|r| r.asked.iter().any(|id| !r.answers.contains_key(id)))
                .map_or(window, |r| window.max(r.backoff.saturating_mul(2)));
            let q = Query {
                owner,
                run,
                epoch,
                term,
                leader_run,
                origin,
                nonce: CommitTag::new(local, term).sequence,
            };
            self.process_round = Some(Box::new(Round {
                query: q,
                voters: conf.voters.clone(),
                outgoing: conf.voters_outgoing.clone(),
                started: now,
                window,
                backoff,
                servicing,
                retry: Some(now.saturating_add(backoff)),
                asked: BTreeSet::new(),
                answers: BTreeMap::new(),
            }));
        }
        let Some(round) = &mut self.process_round else {
            return false;
        };
        let conf = replica.configuration();
        if round.confirmed(conf, local, now) {
            return true;
        }
        if !round.possible(conf) {
            round.retry = None;
        }
        for to in voters(conf).filter(|p| *p != local && *p != owner) {
            if round.asked.contains(&to) {
                continue;
            }
            if let Some(name) = peers.get(&to) {
                let blocked = send_process_evidence(
                    out,
                    session,
                    local,
                    to,
                    name,
                    term,
                    Wire::Check(round.query),
                );
                if blocked == 0 {
                    round.asked.insert(to);
                } else {
                    self.blocked_proof = self.blocked_proof.max(blocked);
                }
            }
        }
        false
    }

    fn has_process_quorum(&self, replica: &SessionReplica, local: u64) -> bool {
        let c = replica.configuration();
        self.membership.shared.with(|l| {
            let majority = |voters: &[u64]| voters.is_empty() || voters.iter().filter(|&&v|
                v == local || matches!(l.trust(v), Some(hyper_timing::Trust::Trusted { .. }))).count() > voters.len() / 2;
            majority(&c.voters) && majority(&c.voters_outgoing)
        }) == Some(true)
    }

    fn conflicting_names(&self, replica: &SessionReplica) -> bool {
        let m = replica.machine();
        m.founding_index.is_some() && m.genesis.as_ref().is_some_and(|g|
            self.rejected_witnesses.len() > g.members.len().saturating_sub(g.members.len() / 2 + 1))
    }

    fn genesis_quorum(&self, replica: &SessionReplica, member: u64) -> bool {
        let machine = replica.machine();
        let Some(g) = machine.genesis.as_ref().filter(|_| machine.founding_index.is_some()) else { return true };
        if !machine.may_publish(g) { return false; }
        let own = usize::from(g.members.binary_search(&member).is_ok() && machine.name_vote == Some(g.digest) && machine.durable.index >= g.index);
        own + self.genesis_witnesses.len() > g.members.len() / 2
    }

    /// Whether a snapshot may be built: none failed, or the log grew by a compaction's cadence since.
    fn snapshot_free(&self, replica: &SessionReplica) -> bool {
        self.snapshot_held.is_none_or(|(index, bytes)| replica.applied().index.saturating_sub(index) >= CADENCE_ENTRIES / 2
            || replica.compactable_bytes().saturating_sub(bytes) >= CADENCE_BYTES / 2)
    }

    /// Whether a caller waits on this group's open or commit.
    fn waits(&self) -> bool { !self.open_waiters.is_empty() || !self.applied_waiters.is_empty() }

    fn receipt_frontier(&self, replica: &SessionReplica) -> u64 {
        let conf = replica.configuration();
        if replica.machine().founding_barrier == FoundingBarrier::VotingFleet { return 0; }
        if replica.machine().founding_barrier == FoundingBarrier::Local && (conf.voters.len() > 1 || (conf.learners.is_empty() && self.wanted_learners.is_empty())) {
            return replica.durable_commit();
        }
        if self.peer_commit.0 == replica.term() { replica.durable_commit().min(self.peer_commit.1) } else { 0 }
    }
}

struct DrivenItem {
    session: String,
    outcome: Result<hyper_durable::Driven, ReplicaError>,
    messages: Vec<Message>,
    answers: Vec<ApplyReceipt>,
}

struct ShardOwner {
    shard_idx: usize,
    num_shards: usize,
    liveness: Arc<crate::liveness::Shared>,
    _subscription: crate::liveness::Subscription,
    evidence: Arc<Mutex<super::liveness::Inbox>>,
    evidence_buf: Vec<crate::liveness::Event>,
    by_peer: HashMap<u64, BTreeSet<String>>,
    deadlines: BTreeSet<(Instant, String)>,
    names: Arc<parking_lot::RwLock<NameAdmission>>,
    me: String,
    my_id: u64,
    wal_pool: Arc<WalPool>,
    snapshot_budget: Arc<SnapshotBudget>,
    local_snapshots_in_flight: usize,
    store: Option<Store>,
    peers: BTreeMap<u64, String>,
    announced: BTreeSet<u64>,
    /// Peers verified to advertise `proto::feature::CONVO_RAFT_V2` (`KRC1` chunked wire snapshots
    /// and `WireEntry::Part` oversized entries).
    v2_peers: BTreeSet<u64>,
    /// Peers verified to advertise `proto::feature::CONVO_RAFT_V3` (`KCE3` binary postcard log
    /// entries and `KCP3` raw binary chunk framing).
    v3_peers: BTreeSet<u64>,
    // Explicit false differs from disconnected or never negotiated. Only a live
    // capability withdrawal can demote a voter in the committed configuration.
    executors: BTreeMap<u64, bool>,
    local_exec: bool,
    /// Explicit opt-in stateless witness mode for this node (`false` on non-executing servers!).
    witness: bool,
    /// External peer-role metadata for non-electable stateless witness voters.
    witness_peers: BTreeSet<u64>,
    /// Peers currently reported unreachable so closed-session retirement never wedges on dead nodes.
    unreachable_peers: BTreeSet<u64>,
    /// Peers definitively removed from fleet enrollment (`Manager::forget_member`): `reconcile_learners`
    /// removes them via `ConfChangeType::RemoveNode` and `retire_closed_groups` never blocks on them.
    forgotten_peers: BTreeSet<u64>,
    /// Reopen attempts of each fenced group since it last committed cleanly: one fenced again
    /// before that is held rather than reopened in a loop.
    reopen_attempts: HashMap<String, u32>,
    /// Groups whose reopen failed, held until an event that could change that: a repair from a
    /// peer, a peer trusted again or restarted, a caller asking for the session, this node's
    /// disk verdict, or a new store (`release_reopens`). Nothing is timed.
    reopen_held: HashSet<String>,
    recovering: HashMap<String, RecoveryWork>,
    repair_requests: HashMap<String, (u64, u64, Instant)>,
    terminal_pending: BTreeSet<String>,
    /// Stateful decorrelated-jitter retry schedule `(prev_delay, next_try)` for terminal restores.
    terminal_retry: BTreeMap<String, (Duration, Instant)>,
    arenas: ShardArenas,
    groups: HashMap<String, SessionGroup>,
    /// Sessions whose `GroupStatus` changed since the last `publish_shared` (O(dirty) lock hold).
    dirty_sessions: HashSet<String>,
    /// Sessions retired/removed since the last `publish_shared`.
    removed_sessions: Vec<String>,
    /// Atomic shutdown flag + queued proposal byte reservation shared with callers.
    admission: Arc<Mutex<AdmissionState>>,
    transfers: HashMap<String, (u64, Option<String>)>,
    flush_waiters: Vec<Sender<bool>>,
    open_answers: Vec<(Sender<anyhow::Result<GroupStatus>>, anyhow::Result<GroupStatus>)>,
    commit_answers: Vec<(Sender<anyhow::Result<()>>, anyhow::Result<()>)>,
    output_place: Arc<crate::memory::queue::Place>,
    output_waker: Waker,
    waiting_output: BTreeMap<String, usize>,
    snapshot_sends: VecDeque<SnapshotSend>,
    snapshot_acks: HashMap<(String, u64), (u64, u64, Instant)>,
    wire_generation: HashMap<u64, u64>,
    wire_joiner: WireJoiner,
    next_wire_id: u64,
    #[cfg(test)]
    wire_chunks_delta: u64,
    #[cfg(test)]
    durable_writes_delta: u64,
    out_tx: crate::memory::queue::Sender<Outgoing>,
    failover_tx: crate::memory::queue::Sender<FailoverEvent>,
    shared: Arc<Mutex<Shared>>,
    tx: Sender<Input>,
    all_shard_txs: Vec<Sender<Input>>,
    woken_slots: Vec<(u32, u32)>,
    scheduled: HashSet<String>,
    closed: HashSet<String>,
    pending_closes: BTreeMap<String, i64>,
}

fn changing_wake_deadline(
    changing: Option<&InFlightChange>,
    election: Option<Duration>,
) -> Option<Instant> {
    let c = changing?;
    let span = election.unwrap_or(super::liveness::FALLBACK_ELECTION_SPAN);
    c.started_at.checked_add(span)
}

impl ShardOwner {
    #[allow(clippy::too_many_arguments)]
    fn open(
        shard_idx: usize,
        num_shards: usize,
        persisted_slots: Vec<(String, SessionSlot)>,
        wal_pool: Arc<WalPool>,
        snapshot_budget: Arc<SnapshotBudget>,
        names: Arc<parking_lot::RwLock<NameAdmission>>,
        liveness: Arc<crate::liveness::Shared>,
        me: String,
        my_id: u64,
        local_exec: bool,
        witness: bool,
        store: Option<Store>,
        out_tx: crate::memory::queue::Sender<Outgoing>,
        failover_tx: crate::memory::queue::Sender<FailoverEvent>,
        admission: Arc<Mutex<AdmissionState>>,
        shared: Arc<Mutex<Shared>>,
        tx: Sender<Input>,
        all_shard_txs: Vec<Sender<Input>>,
    ) -> anyhow::Result<Self> {
        let mut peers = BTreeMap::new();
        peers.insert(my_id, me.clone());
        let node_tx = tx.clone();
        let evidence: Arc<Mutex<super::liveness::Inbox>> = Arc::default();
        let pending = evidence.clone();
        let subscription = liveness.subscribe(Arc::new(move |ev| {
            if pending.lock().push(ev) { let _ = node_tx.send(Input::NodeEvidence); }
        }));
        let output_waker = Waker::from(Arc::new(OutputWake(tx.clone())));
        let incoming_dir = wal_pool.dir.join("incoming");
        let arenas = ShardArenas::new(tx.clone());
        let pending_closes = wal_pool.pending_closes_for_shard(shard_idx, num_shards);
        let mut owner = Self {
            shard_idx,
            num_shards,
            output_waker,
            output_place: crate::memory::queue::Place::new(),
            waiting_output: BTreeMap::new(),
            liveness,
            _subscription: subscription,
            evidence,
            evidence_buf: Vec::new(),
            by_peer: HashMap::new(),
            deadlines: BTreeSet::new(),
            names,
            me,
            my_id,
            wal_pool,
            snapshot_budget,
            local_snapshots_in_flight: 0,
            store,
            peers,
            announced: BTreeSet::new(),
            v2_peers: BTreeSet::from([my_id]),
            v3_peers: BTreeSet::from([my_id]),
            executors: BTreeMap::from([(my_id, local_exec && !witness)]),
            local_exec: local_exec && !witness,
            witness,
            witness_peers: BTreeSet::new(),
            unreachable_peers: BTreeSet::new(),
            forgotten_peers: BTreeSet::new(),
            reopen_attempts: HashMap::new(),
            reopen_held: HashSet::new(),
            recovering: HashMap::new(),
            repair_requests: HashMap::new(),
            terminal_pending: BTreeSet::new(),
            terminal_retry: BTreeMap::new(),
            arenas,
            groups: HashMap::new(),
            dirty_sessions: HashSet::new(),
            removed_sessions: Vec::new(),
            admission,
            transfers: HashMap::new(),
            flush_waiters: Vec::new(),
            open_answers: Vec::new(),
            commit_answers: Vec::new(),
            snapshot_sends: VecDeque::new(),
            snapshot_acks: HashMap::new(),
            wire_generation: HashMap::new(),
            wire_joiner: WireJoiner::staged_untimed(incoming_dir),
            next_wire_id: crate::util::new_v7().as_u64_pair().1,
            #[cfg(test)]
            wire_chunks_delta: 0,
            #[cfg(test)]
            durable_writes_delta: 0,
            out_tx,
            failover_tx,
            shared,
            tx,
            all_shard_txs,
            woken_slots: Vec::new(),
            scheduled: HashSet::new(),
            closed: HashSet::new(),
            pending_closes,
        };
        // Reopen every conversation Raft group assigned to this shard so crash/restart
        // recovers all committed WAL entries and resumes leadership automatically.
        for (session, slot) in persisted_slots {
            if let Err(e) = owner.reopen_persisted(&session, slot) {
                owner.dirty_sessions.insert(session.clone());
                owner.recovering.insert(session.clone(), RecoveryWork::default());
                owner.reopen_attempts.insert(session.clone(), 1);
                owner.reopen_held.insert(session.clone());
                tracing::error!(%session, shard = slot.shard, gid = slot.gid, error = %format!("{e:#}"), "reopening persisted conversation Raft group failed; slot preserved in meta.db");
            }
        }
        owner.drive_all();
        owner.publish_shared();
        Ok(owner)
    }

    fn state_path(&self, gid: u128) -> PathBuf {
        self.wal_pool.state_path(gid)
    }

    fn archive_path(&self, session: &str) -> PathBuf {
        self.wal_pool.archive_path(session)
    }

    fn group_all_v3(&self, sg: &SessionGroup, replica: &SessionReplica) -> bool {
        let conf = replica.configuration();
        conf.voters
            .iter()
            .chain(conf.learners.iter())
            .chain(&conf.voters_outgoing)
            .chain(&conf.learners_next)
            .all(|id| *id == self.my_id || self.v3_peers.contains(id))
            && sg
                .wanted_learners
                .iter()
                .filter(|id| !self.unreachable_peers.contains(id))
                .all(|id| *id == self.my_id || self.v3_peers.contains(id))
    }

    fn sync_peer_witnesses(replica: &mut SessionReplica, witness_peers: &BTreeSet<u64>) {
        if witness_peers.is_empty() {
            return;
        }
        let conf = replica.configuration().clone();
        for &peer in witness_peers {
            if conf.voters.contains(&peer) || conf.voters_outgoing.contains(&peer) {
                let _ = replica.set_peer_witness(peer, true);
            }
        }
    }

    fn reopen_persisted(&mut self, session: &str, slot: SessionSlot) -> anyhow::Result<()> {
        let state_file = self.state_path(slot.gid);
        let mut group_store = self.wal_pool.claim_existing(session, slot)?;
        let witness_peers = self.witness_peers.clone();
        let opened = (|| -> anyhow::Result<(SessionReplica, bool, bool, u64)> {
            let depth = group_store.depth();
            let mut machine = ConvoMachine::open_with_witness(
                session.to_owned(),
                slot.gid,
                self.wal_pool.meta(),
                self.names.clone(),
                self.my_id,
                None,
                self.store.clone(),
                state_file,
                self.witness,
            )?;
            let journal = machine.state_file.with_extension("peer-repair");
            let repair = if !machine.witness && journal.try_exists()? {
                let repair = Message::decode(&std::fs::read(&journal)?).map_err(|e| anyhow::anyhow!("invalid session repair journal: {e:?}"))?;
                machine.repair_from(&mut group_store, &repair, self.my_id, &journal, false)?;
                Some(repair)
            } else { None };
            machine.recover_projection(&group_store)?;
            let (base, last) = group_store.bounds().map_err(|e| anyhow::anyhow!("conversation WAL bounds: {e:?}"))?;
            let mut v2_suffix = machine.chunked_through > base.index;
            let mut v3_suffix = machine.v3_through > base.index;
            if (!v2_suffix || !v3_suffix) && last > machine.applied.index {
                group_store.visit(machine.applied.index.saturating_add(1), last.checked_add(1).context("WAL index overflow")?, APPEND_MAX, &mut |entry| {
                    if entry.data.starts_with(br#"{"chunk_id":"#) { v2_suffix = true; }
                    if is_v3_entry(entry.data) { v3_suffix = true; }
                    v2_suffix && v3_suffix
                }).map_err(|e| anyhow::anyhow!("reading unapplied WAL suffix: {e:?}"))?;
            }
            let replica_witness = machine.witness || self.witness;
            let mut replica = Replica::open(&raft_settings_with_witness(self.my_id, depth, replica_witness)?, group_store, machine, Bytes::new(u64::try_from(crate::memory::room::share()).unwrap_or(u64::MAX)))
                .map_err(|e| anyhow::anyhow!("reopening Raft group for {session}: {e:?}"))?;
            Self::sync_peer_witnesses(&mut replica, &witness_peers);
            if let Some(mut snapshot) = repair {
                // The journal restored the WAL. The reopened follower still needs the
                // authenticated leader frame to recognize it and acknowledge that WAL.
                snapshot.context.clear();
                replica.step(snapshot).context("acknowledging restored session snapshot")?;
            }
            let compacted = replica.log().bounds().map_or(0, |(b, _)| b.index);
            Ok((replica, v2_suffix, v3_suffix, compacted))
        })();
        let (replica, v2_suffix, v3_suffix, compacted) = match opened {
            Ok(v) => v,
            Err(e) => {
                self.wal_pool.release_claim(slot.shard);
                return Err(e);
            }
        };
        let handed_over = replica.handed_over();
        let reopened_closed = replica.machine().closed_at_index.is_some();
        let restored_removed = replica.machine().removed_members.clone();
        let handle = match self.arenas.insert(session.to_owned(), replica) {
            Ok(h) => h,
            Err(e) => {
                self.wal_pool.release_claim(slot.shard);
                return Err(e);
            }
        };
        if reopened_closed {
            self.closed.insert(session.to_owned());
        }
        self.repair_requests.remove(session);
        let recovered = self.recovering.remove(session).unwrap_or_default();
        let needs_terminal_campaign = reopened_closed && !recovered.wanted_learners.is_empty();
        self.dirty_sessions.insert(session.to_owned());
        self.scheduled.insert(session.to_owned());
        self.groups.insert(
            session.to_owned(),
            SessionGroup {
                handle,
                membership: super::liveness::Membership::new(self.liveness.clone(), slot.gid, None, self.local_exec),
                quorum_guard: super::liveness::default_quorum_guard(),
                eviction_retry_ns: None,
                indexed_membership: 0,
                local_disk_slow: false,
                handed_over,
                more: false,
                deferred_wake: false,
                before_drive: None,
                process_round: None,
                process_watch: None,
                reaffirm_term: None,
                abandon_term: None,
                cancelled_leadership_transfers: BTreeSet::new(),
                held_owner: None,
                lost_owner: None,
                deadline: None,
                rejected_witnesses: BTreeSet::new(),
                genesis_witnesses: BTreeSet::new(),
                sealing_term: None,
                founding_epoch: recovered.founding_epoch,
                publication_term: None,
                blocked_proof: 0,
                sent_proof: None,
                peer_commit: (0, 0),
                founding_voter_commits: BTreeMap::new(),
                applied_waiters: VecDeque::new(),
                bookkeeping_term: 0,
                v2_suffix,
                v3_suffix,
                wanted_learners: recovered.wanted_learners,
                removed_members: restored_removed,
                changing: None,
                pending_proposals: recovered.pending,
                credits: recovered.credits,
                commit_waiters: recovered.commit_waiters,
                pending_claim: None,
                open_waiters: recovered.open_waiters,
                snapshot_building: false,
                snapshot_pinning: false,
                snapshot_failures: 0,
                snapshot_held: None,
                was_leader: false,
                reopened_at_index: Some(compacted),
                #[cfg(test)]
                compact_waiters: recovered.compact_waiters,
                needs_restart_campaign: true,
                needs_terminal_campaign,
                retire_noticed: None,
                retired_peers: BTreeSet::new(),
                retire_beat_sent: false,
                retire_retry: None,
                retire_probe_attempts: 0,
                pending_close: self.pending_closes.get(session).copied(),
                close_proposed_term: None,
                close_forward_retry: None,
                close_forward_attempts: 0,
                compacted,
                compacting: false,
                writes_out: 0,
            },
        );
        self.link_group(session, true)?;
        if self.pending_closes.contains_key(session) {
            self.scheduled.insert(session.to_owned());
        }
        Ok(())
    }

    /// Reopen a fenced replica from its durable WAL + checkpoint (`docs/durable.md` §4.3),
    /// preserving queued proposals, commit waiters, learner targets, and open waiters. Resets any
    /// partial chunk state on queued oversized rows so the entire row is re-proposed under a fresh
    /// `chunk_id` in the new term (preventing collision with term-change orphan chunk purging).
    fn reopen_fenced(&mut self, session: &str) {
        self.dirty_sessions.insert(session.to_owned());
        let Some(slot) = self.wal_pool.slot_of(session) else { return };
        self.unlink_group(session);
        // Fenced again before it committed cleanly since its last reopen: that reopen failed too.
        let mut again = false;
        if let Some(mut old) = self.groups.remove(session) {
            again = self.reopen_attempts.contains_key(session);
            let old_replica = self.arenas.remove(old.handle);
            if old.was_leader {
                let (new_epoch, term) = old_replica.as_ref().map_or((0, 0), |r| (r.machine().epoch, r.term()));
                let _ = self.failover_tx.try_send(FailoverEvent::LostLeadership { session: session.to_owned(), new_epoch, new_leader: String::new(), term });
            }
            drop(old_replica);
            for p in &mut old.pending_proposals { p.reset_chunks(); }
            for (tag, _, charge) in old.applied_waiters {
                release_admission(&self.admission, charge);
                if let Some(tx) = old.commit_waiters.remove(&tag) { let _ = tx.send(Err(anyhow::anyhow!("replication proof interrupted by WAL recovery"))); }
            }
            self.recovering.insert(session.to_owned(), RecoveryWork {
                founding_epoch: old.founding_epoch,
                wanted_learners: old.wanted_learners,
                pending: old.pending_proposals,
                credits: old.credits,
                commit_waiters: old.commit_waiters,
                open_waiters: old.open_waiters,
                #[cfg(test)]
                compact_waiters: old.compact_waiters,
            });
            self.dirty_sessions.insert(session.to_owned());
            self.wal_pool.release_claim(slot.shard);
        }
        if !self.recovering.contains_key(session) || self.reopen_held.contains(session) { return; }
        let attempts = self.reopen_attempts.get(session).map_or(0, |n| *n).saturating_add(1);
        self.reopen_attempts.insert(session.to_owned(), attempts);
        let attempt = if again { Err(anyhow::anyhow!("fenced again before committing cleanly after its last reopen")) } else { self.reopen_persisted(session, slot) };
        match attempt {
            Ok(()) => { crate::metrics::convo_raft().reopened_replicas.inc(); }
            Err(err) => {
                self.reopen_held.insert(session.to_owned());
                self.answer_recovery_waiters(session);
                if let Err(e) = self.probe_saved_voters(session, slot) { tracing::debug!(%session, %e, "session repair discovery deferred"); }
                tracing::warn!(%session, error = %err, attempts, "conversation WAL reopen failed; it waits for a repair, a peer's return, a caller, its disk or a new store");
            }
        }
    }

    /// An event that could change a failed reopen's outcome: each held group is tried once more.
    fn release_reopens(&mut self) {
        for session in std::mem::take(&mut self.reopen_held) { self.reopen_fenced(&session); }
    }

    /// Whoever waits on a group whose reopen failed is told now. What they asked for stays queued
    /// for when it reopens, so whether it commits is decided then.
    fn answer_recovery_waiters(&mut self, session: &str) {
        let Some(work) = self.recovering.get_mut(session) else { return };
        for waiter in work.open_waiters.drain(..) {
            self.open_answers.push((waiter.reply.clone(), Err(anyhow::anyhow!("session {session}'s WAL is being repaired; its ownership isn't confirmed"))));
        }
        for (_, tx) in work.commit_waiters.drain() {
            let _ = tx.send(Err(anyhow::anyhow!("session {session}'s WAL is being repaired; whether this commits is decided once it reopens")));
        }
    }

    /// Compacts a stateless witness replica directly via [`Replica::compact`] (calling
    /// [`ConvoMachine::install_configuration`] and advancing the WAL start without building a
    /// SQLite snapshot on `SHARE_FS`).
    fn compact_witness_group(&mut self, session: &str, keep: u64) {
        let now = self.now_ns();
        let mut fenced = false;
        let mut compacted_ok = false;
        let mut compact_res: anyhow::Result<()> = Ok(());
        if let Some(sg) = self.groups.get_mut(session) {
            let handle = sg.handle;
            let waker = self.arenas.waker(handle).cloned();
            if let Some(replica) = self.arenas.get_mut(handle) {
                let outcome = match waker.as_ref() {
                    Some(w) => replica.compact(keep, now, w),
                    None => Err(ReplicaError::Marked),
                };
                match outcome {
                    Ok(true) => {
                        sg.compacting = true;
                        sg.snapshot_failures = 0;
                        sg.snapshot_held = None;
                        compacted_ok = true;
                        self.scheduled.insert(session.to_owned());
                    }
                    Ok(false) => {
                        sg.snapshot_failures = 0;
                        sg.snapshot_held = None;
                    }
                    Err(ReplicaError::Fenced(cause)) => {
                        tracing::error!(%session, %cause, "witness conversation Raft replica fenced during compact");
                        fenced = true;
                        compact_res = Err(anyhow::anyhow!("witness fenced during compact: {cause}"));
                    }
                    Err(e) => {
                        sg.snapshot_failures = sg.snapshot_failures.saturating_add(1);
                        sg.snapshot_held = Some((replica.applied().index, replica.compactable_bytes()));
                        tracing::warn!(%session, error = %e, failures = sg.snapshot_failures, "witness conversation Raft compact deferred");
                        compact_res = Err(anyhow::anyhow!("witness compact deferred: {e}"));
                    }
                }
            }
            #[cfg(test)]
            for tx in sg.compact_waiters.drain(..) {
                let res = match &compact_res {
                    Ok(()) => Ok(()),
                    Err(e) => Err(anyhow::anyhow!("{e:#}")),
                };
                let _ = tx.send(res);
            }
            let _ = compact_res;
        }
        if compacted_ok
            && let Some(slot) = self.wal_pool.slot_of(session)
        {
            self.broadcast_resume_wal_shard(slot.shard);
        }
        if fenced {
            self.reopen_fenced(session);
        }
    }

    /// Submit a snapshot build for `session` onto the shared `SHARE_FS` blocking pool so shard
    /// worker threads never block on SQLite reads or encoding while other sessions heartbeat/commit,
    /// bounded globally by [`SnapshotBudget`].
    fn spawn_snapshot_build(&mut self, session: &str, keep: u64, force: bool) {
        let Some(sg) = self.groups.get_mut(session) else { return };
        if sg.snapshot_building || sg.more { return; }
        let handle = sg.handle;
        let Some(replica) = self.arenas.get(handle) else { return };
        if replica.is_witness() {
            self.compact_witness_group(session, keep);
            return;
        }
        // SQLite rows and their encoded image coexist. Use this group's measured encoded state
        // size and process headroom; one oversized group can still progress on its own.
        let charge = usize::try_from(replica.machine().applied_bytes).unwrap_or(usize::MAX).saturating_mul(2);
        if !self.snapshot_budget.try_acquire(charge, force) { return; }
        sg.snapshot_building = true;
        sg.snapshot_pinning = true;
        self.local_snapshots_in_flight = self.local_snapshots_in_flight.saturating_add(1);
        let generation = handle;
        let spec = match replica.machine().snapshot_spec() {
            Ok(spec) => spec,
            Err(err) => {
                let at = replica.applied();
                let conf = replica.configuration().clone();
                self.on_snapshot_ready(session, generation, at, conf, keep, charge, Err(format!("pinning snapshot: {err:#}")));
                return;
            }
        };
        let tx = self.tx.clone();
        let name = session.to_owned();
        let task = Box::pin(async move {
            let at = spec.at;
            let conf = spec.conf.clone();
            let tx_pin = tx.clone();
            let name_pin = name.clone();
            let result = match crate::rt::blocking_in(crate::rt::SHARE_FS, move || {
                let pinned = spec.store.pin_raft_snapshot(&spec.session, spec.at.index).map_err(|e| format!("pinning snapshot: {e:#}"));
                if tx_pin.send(Input::SnapshotPinned { session: name_pin, generation }).is_err() {
                    return Err("conversation Raft shard stopped before snapshot pin".to_owned());
                }
                pinned.and_then(|rows| build_snapshot_bytes(spec, rows))
            }).await {
                Ok(res) => res,
                Err(e) => {
                    let _ = tx.send(Input::SnapshotPinned { session: name.clone(), generation });
                    Err(format!("snapshot blocking pool refused job: {e:#}"))
                }
            };
            let _ = tx.send(Input::SnapshotReady { session: name, generation, at, conf, keep, charge, result });
        });
        if let Err(e) = crate::rt::RtSpawn.spawn_boxed(task) {
            self.snapshot_budget.release(charge);
            self.local_snapshots_in_flight = self.local_snapshots_in_flight.saturating_sub(1);
            tracing::error!(%session, error = %e, "submitting SHARE_FS snapshot build failed");
            if let Some(sg) = self.groups.get_mut(session) {
                sg.snapshot_building = false;
                sg.snapshot_pinning = false;
                sg.snapshot_failures = sg.snapshot_failures.saturating_add(1);
                if let Some(replica) = self.arenas.get(sg.handle) {
                    sg.snapshot_held = Some((replica.applied().index, replica.compactable_bytes()));
                }
                #[cfg(test)]
                for tx in sg.compact_waiters.drain(..) {
                    let _ = tx.send(Err(anyhow::anyhow!("snapshot task refused: {e}")));
                }
            }
        }
    }

    fn stage_snapshot(&mut self, job: SnapshotJob) {
        let Some(sg) = self.groups.get(&job.session) else { return };
        let handle = sg.handle;
        let charge = job.message.encoded_len().saturating_mul(2);
        let peer = job.message.to;
        if !self.snapshot_budget.try_acquire(charge, false) {
            if let Some(replica) = self.arenas.get_mut(handle) {
                let _ = replica.report_snapshot(peer, false);
            }
            return;
        }
        self.local_snapshots_in_flight = self.local_snapshots_in_flight.saturating_add(1);
        let session = job.session.clone();
        let generation = handle;
        let tx = self.tx.clone();
        // The wire codec requires a contiguous envelope. Keep its allocation, checksum and
        // spool I/O on the shared SHARE_FS blocking pool off the shard worker thread.
        let task = Box::pin(async move {
            let result = match crate::rt::blocking_in(crate::rt::SHARE_FS, move || {
                job.stage().map_err(|e| format!("{e:#}"))
            }).await {
                Ok(res) => res,
                Err(e) => Err(format!("snapshot wire blocking pool: {e:#}")),
            };
            let _ = tx.send(Input::SnapshotStaged { session, peer, generation, charge, result });
        });
        if let Err(e) = crate::rt::RtSpawn.spawn_boxed(task) {
            self.snapshot_budget.release(charge);
            self.local_snapshots_in_flight = self.local_snapshots_in_flight.saturating_sub(1);
            tracing::warn!(%e, "submitting SHARE_FS snapshot wire job failed");
            if let Some(replica) = self.arenas.get_mut(handle) {
                let _ = replica.report_snapshot(peer, false);
            }
        }
    }

    /// Free room on WAL shard `wal_shard` by resuming every stalled group on this worker shard
    /// backed by that WAL shard after a compaction or group retirement frees log segments.
    fn resume_wal_shard_local(&mut self, wal_shard: u32) {
        let sessions = self.wal_pool.sessions_on_wal_shard(wal_shard, self.shard_idx, self.num_shards);
        for s in sessions {
            if let Some(sg) = self.groups.get(&s)
                && let Some(replica) = self.arenas.get_mut(sg.handle)
                && replica.is_stalled()
            {
                replica.resume();
                self.scheduled.insert(s);
            }
        }
    }

    fn broadcast_resume_wal_shard(&mut self, wal_shard: u32) {
        self.resume_wal_shard_local(wal_shard);
        for (idx, tx) in self.all_shard_txs.iter().enumerate() {
            if idx != self.shard_idx {
                let _ = tx.send(Input::ResumeWalShard(wal_shard));
            }
        }
    }

    fn restore_terminal(&mut self, session: &str) -> anyhow::Result<()> {
        if self.wal_pool.has_slot(session) || self.witness { self.terminal_retry.remove(session); return Ok(()); }
        let record = self.wal_pool.terminal_get(session).context("missing terminal record")?;
        let saved: SavedConvo = serde_json::from_slice(&self.wal_pool.load_checkpoint_bytes(group_id(session))?)?;
        let anchor = saved.recovery_image.context("terminal session lacks recovery image")?;
        anyhow::ensure!(saved.session == session && saved.closed_at_index.is_some() && (saved.index, saved.term) == (record.index, record.term) && (anchor.index, anchor.term) == (record.index, record.term), "terminal checkpoint does not match archive");
        let hard = hyper_raft::proto::HardState::decode(&record.hard).map_err(|e| anyhow::anyhow!("decoding terminal Raft hard state: {e:?}"))?;
        anyhow::ensure!(hard.commit == record.index && hard.term >= record.term, "invalid terminal hard state");
        let (slot, mut log) = self.wal_pool.claim_new_group(session)?;
        let restored = (|| -> anyhow::Result<()> {
            let view = log.view()?;
            let at = Point { index: record.index, term: record.term };
            if view.last == 0 {
                log.write_now(&hyper_durable::Write { start: Some(at), hard_state: Some(hard), ..Default::default() })?;
            } else {
                anyhow::ensure!(view.last == record.index && log.term(view.last).ok() == Some(record.term) && view.hard_state == hard, "unexpected existing WAL at terminal restore");
            }
            Ok(())
        })();
        drop(log);
        self.wal_pool.release_claim(slot.shard);
        restored?;
        self.wal_pool.record_slot(session, slot)?;
        self.recovering.entry(session.to_owned()).or_default().wanted_learners.extend(
            self.peers
                .keys()
                .copied()
                .filter(|id| !record.members.contains(id) && !self.forgotten_peers.contains(id) && !self.unreachable_peers.contains(id)),
        );
        if let Err(e) = self.reopen_persisted(session, slot) {
            self.reopen_attempts.insert(session.to_owned(), 1);
            self.reopen_held.insert(session.to_owned());
            return Err(e);
        }
        self.wal_pool.terminal_remove(session);
        self.terminal_retry.remove(session);
        Ok(())
    }

    /// Retire a closed conversation Raft group once every member holds the close entry durably:
    /// preserves its terminal image, checkpoint and vote before freeing the active WAL slot.
    fn retire_group(&mut self, session: &str) {
        let Some(slot) = self.wal_pool.slot_of(session) else { return };
        let Some(group) = self.groups.get(session) else { return };
        let Some(replica) = self.arenas.get(group.handle) else { return };
        let at = replica.applied();
        let Ok(view) = replica.log().view() else { return };
        if view.last != at.index || view.hard_state.commit != at.index || view.health != hyper_durable::Health::Whole { return; }
        let conf = replica.configuration();
        let was_leader = replica.is_leader();
        let term = replica.term();
        let genesis = replica.machine().genesis.as_ref().map(|g| g.digest);
        let close_commit = replica.machine().closed_at_index.unwrap_or(at.index).max(at.index);
        let notify_peers: Vec<(u64, String, bool)> = if was_leader {
            let tracker = replica.core().raft.tracker();
            conf.voters
                .iter()
                .chain(&conf.learners)
                .copied()
                .filter(|&id| id != self.my_id)
                .filter_map(|id| {
                    let name = self.peers.get(&id)?.clone();
                    let matched = tracker.get(id).map_or(0, |p| p.matched).min(at.index);
                    // Only emit a commit `MsgHeartbeat` to peers whose Raft progress tracker proves
                    // they replicated this leader's log through `at.index`; lagging peers get only
                    // `KRT1` so `handle_heartbeat` can never commit divergent entries or fence.
                    let send_hb = at.index > 0 && matched >= at.index;
                    Some((id, name, send_hb))
                })
                .collect()
        } else {
            Vec::new()
        };
        let (members, unconfirmed_members): (Vec<u64>, Vec<u64>) = if was_leader {
            let tracker = replica.core().raft.tracker();
            let mut confirmed = Vec::new();
            let mut unconfirmed = BTreeSet::new();
            for id in conf.voters.iter().chain(&conf.learners).copied() {
                if id == self.my_id
                    || group.retired_peers.contains(&id)
                    || tracker.get(id).is_some_and(|p| p.committed_index >= close_commit)
                {
                    confirmed.push(id);
                } else {
                    unconfirmed.insert(id);
                }
            }
            for id in group.removed_members.iter().chain(&replica.machine().removed_members).copied() {
                if !confirmed.contains(&id) {
                    unconfirmed.insert(id);
                }
            }
            (confirmed, unconfirmed.into_iter().collect())
        } else {
            let mut confirmed = Vec::new();
            let mut unconfirmed = BTreeSet::new();
            for id in conf.voters.iter().chain(&conf.learners).copied() {
                if id == self.my_id
                    || group.retired_peers.contains(&id)
                    || (!self.unreachable_peers.contains(&id)
                        && !self.forgotten_peers.contains(&id)
                        && !group.membership.lost(id))
                {
                    confirmed.push(id);
                } else {
                    unconfirmed.insert(id);
                }
            }
            for id in group.removed_members.iter().chain(&replica.machine().removed_members).copied() {
                if !confirmed.contains(&id) {
                    unconfirmed.insert(id);
                }
            }
            (confirmed, unconfirmed.into_iter().collect())
        };
        let record = TerminalGroup {
            session: session.to_owned(),
            index: at.index,
            term: at.term,
            hard: view.hard_state.encode_to_vec(),
            members,
            can_serve_late: !replica.is_witness() && (was_leader || conf.voters.contains(&self.my_id)),
            genesis,
            unconfirmed_members,
        };
        // Durability barrier: before retiring and removing the Raft WAL group, force an
        // F_FULLFSYNC Turso commit + passive checkpoint on `Row::Closed` so no prior
        // `SyncMode::Normal` projection frames or close tombstones can be lost on power failure.
        if let Some(store) = &self.store {
            let (proj_idx, proj_term) = replica.machine().projected.unwrap_or((at.index, at.term));
            let closed_at = replica.machine().applied_session.as_ref().and_then(|s| s.closed_at).unwrap_or(0);
            if let Err(e) = store.apply_raft_rows(session, proj_idx, proj_term, vec![Row::Closed { session: session.to_owned(), at: closed_at }]) {
                tracing::warn!(%session, %e, "deferring closed-group retirement because durable Turso close barrier failed");
                self.closed.insert(session.to_owned());
                return;
            }
        }
        let archive = self.archive_path(session);
        if let Err(e) = serde_json::to_vec(&record).map_err(std::io::Error::other).and_then(|bytes| save_atomic(&archive, &bytes)) {
            tracing::warn!(%session, %e, "saving terminal conversation archive failed");
            self.closed.insert(session.to_owned());
            return;
        }
        if let Err(e) = self.wal_pool.commit_retirement(session, slot, record) {
            tracing::warn!(%session, %e, "saving terminal WAL slot release failed");
            self.closed.insert(session.to_owned());
            return;
        }
        // Broadcast authenticated `KRT1` retirement notice (and commit `MsgHeartbeat` ONLY for
        // peers whose `matched >= at.index`) before dropping the leader group so caught-up
        // followers commit `Row::Closed` and retire cleanly without endangering lagging peers.
        let krt1_ctx = krt1_context(genesis);
        for (peer_id, peer_name, send_hb) in notify_peers {
            if send_hb {
                let mut hb = hyper_raft::proto::message(peer_id, MessageType::MsgHeartbeat);
                hb.from = self.my_id;
                hb.term = term;
                hb.commit = at.index;
                let _ = self.out_tx.try_send(Outgoing {
                    session: session.to_owned(),
                    to_id: peer_id,
                    to_name: peer_name.clone(),
                    bytes: hb.encode_to_vec(),
                    is_snapshot: false,
                    snapshot_last: false,
                });
            }
            let mut notice = hyper_raft::proto::message(peer_id, MessageType::MsgHeartbeatResponse);
            notice.from = self.my_id;
            notice.term = term;
            notice.index = at.index;
            notice.commit = close_commit;
            notice.context.clone_from(&krt1_ctx);
            let _ = self.out_tx.try_send(Outgoing {
                session: session.to_owned(),
                to_id: peer_id,
                to_name: peer_name,
                bytes: notice.encode_to_vec(),
                is_snapshot: false,
                snapshot_last: false,
            });
        }
        self.unlink_group(session);
        let Some(old) = self.groups.remove(session) else { return };
        for (_, tx) in old.commit_waiters {
            let _ = tx.send(Err(anyhow::anyhow!("session Raft group {session} retired before commit")));
        }
        let old_replica = self.arenas.remove(old.handle);
        drop(old_replica);
        if let Err(e) = self.wal_pool.remove_group(slot.gid) {
            tracing::warn!(%session, shard = slot.shard, gid = slot.gid, error = %e, "removing retired conversation WAL group failed");
        }
        self.wal_pool.release_claim(slot.shard);
        if self.transfers.remove(session).is_some() {
            let mut sh = self.shared.lock();
            sh.active_transfers.remove(session);
            sh.changed.notify();
        }
        self.closed.remove(session);
        self.pending_closes.remove(session);
        self.reopen_attempts.remove(session);
        self.reopen_held.remove(session);
        self.dirty_sessions.remove(session);
        self.removed_sessions.push(session.to_owned());
        crate::metrics::convo_raft().retired_groups.inc();
        self.broadcast_resume_wal_shard(slot.shard);
    }

    fn send_terminal_retirement_notice(
        &self,
        session: &str,
        to_id: u64,
        to_name: &str,
        req_term: u64,
        verified_commit_hb: bool,
        record: &TerminalGroup,
    ) {
        let term = req_term.max(record.term);
        if verified_commit_hb && record.index > 0 {
            let mut hb = hyper_raft::proto::message(to_id, MessageType::MsgHeartbeat);
            hb.from = self.my_id;
            hb.term = term;
            hb.commit = record.index;
            let _ = self.out_tx.try_send(Outgoing {
                session: session.to_owned(),
                to_id,
                to_name: to_name.to_owned(),
                bytes: hb.encode_to_vec(),
                is_snapshot: false,
                snapshot_last: false,
            });
        }
        let mut notice = hyper_raft::proto::message(to_id, MessageType::MsgHeartbeatResponse);
        notice.from = self.my_id;
        notice.term = term;
        notice.index = record.index;
        notice.commit = record.index;
        notice.context = krt1_context(record.genesis);
        let _ = self.out_tx.try_send(Outgoing {
            session: session.to_owned(),
            to_id,
            to_name: to_name.to_owned(),
            bytes: notice.encode_to_vec(),
            is_snapshot: false,
            snapshot_last: false,
        });
    }

    fn retire_closed_groups(&mut self) {
        let mut to_retire = Vec::new();
        let mut to_archive = Vec::new();
        let mut wake_sessions = Vec::new();
        let now_ns = self.liveness.now_ns();
        // Bugbash #15: retain deferred sessions instead of leaking them via `std::mem::take`!
        let candidates = std::mem::take(&mut self.closed);
        let mut deferred = BTreeSet::new();
        for session in candidates {
            let Some(sg) = self.groups.get_mut(&session) else { continue };
            let handle = sg.handle;
            let Some(replica) = self.arenas.get_mut(handle) else { continue };
            let close_idx = if let Some(close_idx) = replica.machine().closed_at_index {
                close_idx
            } else if replica.is_witness()
                && let Some((noticed_term, commit)) = sg.retire_noticed
                && noticed_term >= replica.term()
                && replica.durable_commit() >= commit
                && commit > 0
            {
                commit
            } else {
                // Follower/learner received an authenticated `KRT1` before `MsgHeartbeat` advanced
                // commit (e.g., dropped commit heartbeat): probe reachable voters so the active
                // leader beats or a `TerminalGroup` verifies `(index, log_term)` before advancing commit.
                if !replica.is_leader() && sg.retire_noticed.is_some() && replica.fenced().is_none() {
                    if sg.retire_retry.is_none_or(|at| now_ns >= at) {
                        let conf = replica.configuration();
                        let leader = replica.leader();
                        let targets: Vec<(u64, String)> = if leader != 0 && leader != self.my_id && !self.unreachable_peers.contains(&leader) {
                            self.peers.get(&leader).map(|n| vec![(leader, n.clone())]).unwrap_or_default()
                        } else {
                            conf.voters
                                .iter()
                                .copied()
                                .filter(|&id| id != self.my_id && !self.unreachable_peers.contains(&id))
                                .filter_map(|id| self.peers.get(&id).map(|n| (id, n.clone())))
                                .collect()
                        };
                        let last_idx = replica.core().raft.log().last_index().unwrap_or(0);
                        let last_log_term = replica.core().raft.log().term(last_idx).unwrap_or(0);
                        let commit = replica.durable_commit();
                        let term = replica.term();
                        let ctx = krtq_context(replica.machine().genesis.as_ref().map(|g| g.digest));
                        let mut max_rto = Duration::ZERO;
                        for (pid, pname) in &targets {
                            let mut probe = hyper_raft::proto::message(*pid, MessageType::MsgHeartbeatResponse);
                            probe.from = self.my_id;
                            probe.term = term;
                            probe.index = last_idx;
                            probe.log_term = last_log_term;
                            probe.commit = commit;
                            probe.context.clone_from(&ctx);
                            let _ = self.out_tx.try_send(Outgoing {
                                session: session.clone(),
                                to_id: *pid,
                                to_name: pname.clone(),
                                bytes: probe.encode_to_vec(),
                                is_snapshot: false,
                                snapshot_last: false,
                            });
                            max_rto = max_rto.max(liveness_path_rto(&self.liveness, *pid));
                        }
                        if !targets.is_empty() {
                            let shift = sg.retire_probe_attempts.min(6);
                            sg.retire_probe_attempts = sg.retire_probe_attempts.saturating_add(1);
                            let wait_ns = retry_wait_ns(max_rto, shift, replica.machine().gid);
                            sg.retire_retry = Some(now_ns.saturating_add(wait_ns));
                            wake_sessions.push(session.clone());
                        } else {
                            sg.retire_retry = None;
                        }
                    }
                    deferred.insert(session);
                }
                continue;
            };
            // Only block retirement on `wanted_learners` while leading or electing after terminal
            // restore (`leader() == 0`); once another elected leader takes over, it owns catching
            // up remaining members and will only emit `KRT1` in its term after they commit close.
            let has_reachable_wanted_learner = (replica.is_leader() || replica.leader() == 0)
                && sg
                    .wanted_learners
                    .iter()
                    .any(|id| !self.unreachable_peers.contains(id) && !self.forgotten_peers.contains(id));
            if replica.fenced().is_some()
                || !replica.machine().in_flight_parts.is_empty()
                || sg.writes_out > 0
                || sg.snapshot_building || sg.compacting || sg.changing.is_some() || has_reachable_wanted_learner
                || !replica.configuration().voters_outgoing.is_empty()
                || !sg.pending_proposals.is_empty()
                || !sg.credits.is_empty()
                || !sg.commit_waiters.is_empty()
                || sg.pending_claim.is_some()
                || !sg.open_waiters.is_empty()
            {
                deferred.insert(session);
                continue;
            }
            if replica.durable_commit() < close_idx || replica.applied().index < close_idx {
                deferred.insert(session);
                continue;
            }
            // Never remove the WAL while final rows still await SQLite commit: force a checkpoint
            // sync past `close_idx` first and abort retirement if SQLite failed/lost a batch!
            if !replica.is_witness()
                && replica.machine().durable.index < close_idx
                && let Err(cause) = replica.machine_mut().save_checkpoint()
            {
                tracing::warn!(%session, %cause, "deferring closed-group retirement because SQLite checkpoint has not synced past close");
                deferred.insert(session);
                continue;
            }
            let target_idx = replica.applied().index.max(close_idx);
            let ready_to_retire = if replica.is_leader() {
                let conf = replica.configuration();
                let tracker = replica.core().raft.tracker();
                // F-02: Require durable `close_idx`/`target_idx` commit on a **voter majority**
                // PLUS **all currently reachable active members** (never wedging fleet-wide
                // retirement forever on a forgotten, dead, or unreachable peer; compact
                // `KRT1`/archive/Turso tombstones immediately retire any returning stale peer).
                let quorum = (conf.voters.len().max(1) / 2).saturating_add(1);
                let mut committed_voters = usize::from(conf.voters.contains(&self.my_id));
                let mut all_reachable_committed = true;
                let mut reachable_unconfirmed_rto: Option<Duration> = None;
                for &id in &conf.voters {
                    if id == self.my_id {
                        continue;
                    }
                    let committed = sg.retired_peers.contains(&id)
                        || tracker.get(id).is_some_and(|p| p.committed_index >= target_idx);
                    if committed {
                        committed_voters = committed_voters.saturating_add(1);
                    } else if !self.unreachable_peers.contains(&id)
                        && !self.forgotten_peers.contains(&id)
                        && !sg.membership.lost(id)
                    {
                        all_reachable_committed = false;
                        let rto = liveness_path_rto(&self.liveness, id);
                        reachable_unconfirmed_rto = Some(reachable_unconfirmed_rto.map_or(rto, |cur| cur.max(rto)));
                    }
                }
                for &id in &conf.learners {
                    if id == self.my_id {
                        continue;
                    }
                    let committed = sg.retired_peers.contains(&id)
                        || tracker.get(id).is_some_and(|p| p.committed_index >= target_idx);
                    if !committed
                        && !self.unreachable_peers.contains(&id)
                        && !self.forgotten_peers.contains(&id)
                        && !sg.membership.lost(id)
                    {
                        all_reachable_committed = false;
                        let rto = liveness_path_rto(&self.liveness, id);
                        reachable_unconfirmed_rto = Some(reachable_unconfirmed_rto.map_or(rto, |cur| cur.max(rto)));
                    }
                }
                if committed_voters >= quorum && all_reachable_committed {
                    sg.retire_retry = None;
                    true
                } else {
                    if let Some(rto) = reachable_unconfirmed_rto {
                        if !sg.retire_beat_sent || sg.retire_retry.is_some_and(|at| now_ns >= at) {
                            let _ = replica.beat();
                            sg.retire_beat_sent = true;
                            let wait_ns = retry_wait_ns(rto, 0, replica.machine().gid);
                            sg.retire_retry = Some(now_ns.saturating_add(wait_ns));
                            self.scheduled.insert(session.clone());
                            wake_sessions.push(session.clone());
                        }
                    } else {
                        sg.retire_retry = None;
                    }
                    false
                }
            } else if sg
                .retire_noticed
                .is_some_and(|(noticed_term, commit)| noticed_term >= replica.term() && commit >= close_idx)
            {
                // Followers & learners retire once `closed_at_index` is durably committed and
                // applied locally AND an authenticated voter/leader `KRT1` confirms >= `close_idx`
                // in at least the current term.
                sg.retire_retry = None;
                true
            } else {
                // Committed & applied `Row::Closed` locally, waiting on `KRT1` (which may have
                // dropped over UDP or hit a full `out_tx`): probe reachable voters with bounded
                // RFC 6298 RTO backoff so learners (which never campaign) and followers retire cleanly.
                if sg.retire_retry.is_none_or(|at| now_ns >= at) {
                    let conf = replica.configuration();
                    let leader = replica.leader();
                    let targets: Vec<(u64, String)> = if leader != 0 && leader != self.my_id && !self.unreachable_peers.contains(&leader) {
                        self.peers.get(&leader).map(|n| vec![(leader, n.clone())]).unwrap_or_default()
                    } else {
                        conf.voters
                            .iter()
                            .copied()
                            .filter(|&id| id != self.my_id && !self.unreachable_peers.contains(&id))
                            .filter_map(|id| self.peers.get(&id).map(|n| (id, n.clone())))
                            .collect()
                    };
                    let last_idx = replica.core().raft.log().last_index().unwrap_or(target_idx);
                    let last_log_term = replica.core().raft.log().term(last_idx).unwrap_or(0);
                    let commit = replica.durable_commit();
                    let term = replica.term();
                    let ctx = krtq_context(replica.machine().genesis.as_ref().map(|g| g.digest));
                    let mut max_rto = Duration::ZERO;
                    for (pid, pname) in &targets {
                        let mut probe = hyper_raft::proto::message(*pid, MessageType::MsgHeartbeatResponse);
                        probe.from = self.my_id;
                        probe.term = term;
                        probe.index = last_idx;
                        probe.log_term = last_log_term;
                        probe.commit = commit;
                        probe.context.clone_from(&ctx);
                        let _ = self.out_tx.try_send(Outgoing {
                            session: session.clone(),
                            to_id: *pid,
                            to_name: pname.clone(),
                            bytes: probe.encode_to_vec(),
                            is_snapshot: false,
                            snapshot_last: false,
                        });
                        max_rto = max_rto.max(liveness_path_rto(&self.liveness, *pid));
                    }
                    if !targets.is_empty() {
                        let shift = sg.retire_probe_attempts.min(6);
                        sg.retire_probe_attempts = sg.retire_probe_attempts.saturating_add(1);
                        let wait_ns = retry_wait_ns(max_rto, shift, replica.machine().gid);
                        sg.retire_retry = Some(now_ns.saturating_add(wait_ns));
                        wake_sessions.push(session.clone());
                    } else {
                        sg.retire_retry = None;
                    }
                }
                false
            };
            if ready_to_retire {
                if replica.is_witness() || replica.machine().recovery_image.as_ref().is_some_and(|image| image.index == replica.applied().index) {
                    to_retire.push(session);
                } else {
                    if sg.snapshot_free(replica) {
                        to_archive.push(session.clone());
                    }
                    deferred.insert(session);
                }
            } else {
                deferred.insert(session);
            }
        }
        self.closed.extend(deferred);
        for s in wake_sessions {
            self.next_group_wake(&s);
        }
        for s in to_archive { self.spawn_snapshot_build(&s, 0, false); }
        for s in to_retire {
            self.retire_group(&s);
        }
    }

    fn run(mut self, rx: Receiver<Input>) {
        let mut drive_time = Duration::ZERO;
        loop {
            let next = self.next_deadline();
            let received = match next {
                Some(at) => rx.recv_timeout(at.saturating_duration_since(Instant::now())),
                None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match received {
                Ok(input) if !matches!(input, Input::Shutdown) => {
                    if !self.handle(input) { self.drain_before_shutdown(&rx); return; }
                }
                Ok(_) | Err(RecvTimeoutError::Disconnected) => { self.drain_before_shutdown(&rx); return; }
                Err(RecvTimeoutError::Timeout) => {}
            }
            let until = Instant::now() + drive_time;
            let until = next.map_or(until, |at| at.min(until));
            while Instant::now() < until {
                let Ok(input) = rx.try_recv() else { break };
                if !self.handle(input) { self.drain_before_shutdown(&rx); return; }
            }
            self.on_deadline();
            let driving = Instant::now();
            if let Some(session) = self.terminal_pending.pop_first() && let Err(e) = self.restore_terminal(&session) {
                let prev = self.terminal_retry.get(&session).map_or(TERMINAL_RETRY_BASE, |(delay, _)| *delay);
                let delay = hyper_timing::backoff::decorrelated_jitter(TERMINAL_RETRY_BASE, prev, TERMINAL_RETRY_CAP, rand::random());
                self.terminal_retry.insert(session.clone(), (delay, Instant::now() + delay));
                tracing::warn!(%session, %e, retry_in = ?delay, "restoring terminal conversation for new member failed");
            }
            self.drive_all();
            self.retire_closed_groups();
            drive_time = driving.elapsed();
            self.publish_shared();
            self.notify_flush_waiters();
        }
    }

    /// Derive the shutdown drain time bound strictly from measured RFC 6298 path RTOs, local disk
    /// flush mean, and measured election windows (never an arbitrary magic constant).
    fn shutdown_drain_bound(&self) -> Duration {
        let flush_bound = self
            .liveness
            .with(|l| l.flush_mean().map(|m| m.saturating_mul(2)))
            .flatten()
            .unwrap_or(RTO_UNMEASURED);
        let mut max_rto = flush_bound;
        let mut max_election: Option<Duration> = None;
        for (session, sg) in &self.groups {
            let Some(replica) = self.arenas.get(sg.handle) else { continue };
            let active_work = sg.writes_out > 0
                || (replica.is_leader() && !sg.pending_proposals.is_empty())
                || self.transfers.contains_key(session);
            if !active_work {
                continue;
            }
            if let Some(e) = sg.membership.election() {
                max_election = Some(max_election.map_or(e, |cur| cur.max(e)));
            }
            for peer in replica.peers() {
                if !self.unreachable_peers.contains(&peer) {
                    max_rto = max_rto.max(self.path_rto(peer));
                }
            }
            if let Some((target_id, _)) = self.transfers.get(session)
                && !self.unreachable_peers.contains(target_id)
            {
                max_rto = max_rto.max(self.path_rto(*target_id));
            }
        }
        if !self.transfers.is_empty() {
            // 4 transfer protocol rounds (MoveIntent + TimeoutNow + Vote + Claim) plus one election window.
            max_election.unwrap_or(max_rto).saturating_add(max_rto.saturating_mul(4))
        } else {
            // One flush + replication RTT + one RFC 6298 retransmit.
            max_rto.saturating_mul(2)
        }
    }

    fn reject_shutdown_input(&mut self, input: Input) {
        match input {
            Input::Propose { bytes, reply, .. } => {
                release_admission(&self.admission, bytes);
                crate::metrics::convo_raft().dropped_proposals.inc();
                if let Some(r) = reply {
                    let _ = r.send(Err(anyhow::anyhow!("conversation Raft is shutting down")));
                }
            }
            Input::OpenLeader { bytes, reply, .. } => {
                release_admission(&self.admission, bytes);
                crate::metrics::convo_raft().dropped_proposals.inc();
                if let Some(r) = reply {
                    let _ = r.send(Err(anyhow::anyhow!("conversation Raft is shutting down")));
                }
            }
            Input::FlushWait(reply) => {
                let _ = reply.send(false);
            }
            Input::NamesUpdated(reply) => {
                let _ = reply.send(());
            }
            Input::CollectUnfounded(reply) => {
                let _ = reply.send(Vec::new());
            }
            _ => {}
        }
    }

    /// Flush already-queued proposals, in-flight WAL writes, and graceful leadership transfers
    /// before closing this shard's replicas. Rejects late new proposals once shutdown begins,
    /// bounds waiting by RFC 6298 path RTO + election window, and breaks immediately on peer
    /// disconnect, closed transport (`out_tx.is_closed()`), or `unconfirmable` quorum loss.
    fn drain_before_shutdown(&mut self, rx: &Receiver<Input>) {
        // Absorb any already-buffered transfer/wake/completion messages, rejecting late proposals.
        while let Ok(input) = rx.try_recv() {
            match input {
                Input::Propose { .. } | Input::OpenLeader { .. } => self.reject_shutdown_input(input),
                Input::Shutdown => {}
                other => {
                    let _ = self.handle(other);
                }
            }
        }
        let mut deadline = Instant::now() + self.shutdown_drain_bound();
        loop {
            self.drive_all();
            self.publish_shared();
            self.notify_flush_waiters();
            if self.liveness.with(|l| l.own_disk_slow()) == Some(true) {
                break;
            }
            let out_closed = self.out_tx.is_closed();
            let mut has_progressable_work = false;
            for (session, sg) in &self.groups {
                let Some(replica) = self.arenas.get(sg.handle) else { continue };
                if replica.fenced().is_some() {
                    continue;
                }
                if sg.writes_out > 0 {
                    has_progressable_work = true;
                    break;
                }
                if !replica.is_leader() {
                    continue;
                }
                let conf = replica.configuration();
                let multi_node = conf.voters.len() > 1 || !conf.learners.is_empty();
                let blocked = unconfirmable(sg, replica, self.my_id, &self.peers, &self.executors, &self.witness_peers, &self.unreachable_peers).is_some();
                let stalled_idle = replica.is_stalled() && !sg.compacting && !sg.snapshot_building;
                if !sg.pending_proposals.is_empty() && (!multi_node || !out_closed) && !blocked && !stalled_idle {
                    has_progressable_work = true;
                    break;
                }
                if let Some((target_id, _)) = self.transfers.get(session)
                    && !out_closed
                    && !self.unreachable_peers.contains(target_id)
                    && self.executors.get(target_id) == Some(&true)
                    && !sg.membership.refuses_lead(*target_id)
                    && !blocked
                    && !stalled_idle
                {
                    has_progressable_work = true;
                    break;
                }
            }
            if !has_progressable_work {
                break;
            }
            let now = Instant::now();
            let Some(remaining) = deadline.checked_duration_since(now) else {
                break;
            };
            if remaining.is_zero() {
                break;
            }
            // Wait only on real future timers (never `Instant::now()` from `arenas.has_work()` right
            // after `drive_all()` already ran) so shutdown drain never busy-spins on `Duration::ZERO`.
            let timer_wait = self
                .deadlines
                .first()
                .map(|d| d.0)
                .into_iter()
                .chain(self.terminal_retry.values().map(|(_, at)| *at))
                .chain(self.snapshot_acks.values().map(|(_, _, due)| *due))
                .min()
                .map(|at| at.saturating_duration_since(now));
            if timer_wait == Some(Duration::ZERO) {
                self.on_deadline();
                if let Ok(input) = rx.try_recv() {
                    match input {
                        Input::Propose { .. } | Input::OpenLeader { .. } => self.reject_shutdown_input(input),
                        Input::Shutdown => {}
                        other => {
                            let is_transfer = matches!(other, Input::Transfer { .. });
                            let _ = self.handle(other);
                            if is_transfer {
                                deadline = deadline.max(Instant::now() + self.shutdown_drain_bound());
                            }
                        }
                    }
                }
                continue;
            }
            let wait = timer_wait.map_or(remaining, |w| w.min(remaining));
            match rx.recv_timeout(wait) {
                Ok(i @ (Input::Propose { .. } | Input::OpenLeader { .. })) => self.reject_shutdown_input(i),
                Ok(Input::Shutdown) => {}
                Ok(input) => {
                    let is_transfer = matches!(input, Input::Transfer { .. });
                    let _ = self.handle(input);
                    if is_transfer {
                        deadline = deadline.max(Instant::now() + self.shutdown_drain_bound());
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    self.on_deadline();
                    if Instant::now() >= deadline {
                        break;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        // Persist any durably committed applied progress in one transaction per shard before
        // closing replicas so clean restarts keep `SavedConvo.index` synchronized with SQLite
        // (`docs/durable.md` I8) with a single `F_FULLFSYNC`.
        if self.liveness.with(|l| l.own_disk_slow()) != Some(true) {
            let mut pending: Vec<(ArenaHandle, u128, String, Vec<u8>)> = Vec::new();
            for (session, sg) in &self.groups {
                if let Some(replica) = self.arenas.get(sg.handle)
                    && replica.fenced().is_none()
                {
                    let durable_commit = replica.durable_commit();
                    let machine = replica.machine();
                    if machine.durable != machine.applied && machine.applied.index <= durable_commit {
                        match machine.encode_checkpoint() {
                            Ok(bytes) => pending.push((sg.handle, machine.gid, session.clone(), bytes)),
                            Err(err) => {
                                tracing::warn!(%session, applied = machine.applied.index, %err, "encoding conversation Raft checkpoint on shutdown failed");
                            }
                        }
                    }
                }
            }
            if !pending.is_empty() {
                let refs: Vec<(u128, &str, &[u8])> =
                    pending.iter().map(|(_, gid, s, b)| (*gid, s.as_str(), b.as_slice())).collect();
                match self.wal_pool.meta().save_checkpoints_batch(&refs) {
                    Ok(()) => {
                        for (handle, _, _, _) in pending {
                            if let Some(replica) = self.arenas.get_mut(handle) {
                                let machine = replica.machine_mut();
                                machine.durable = machine.applied;
                            }
                        }
                    }
                    Err(err) => {
                        tracing::warn!(count = pending.len(), error = %format!("{err:#}"), "persisting batched conversation Raft checkpoints on shutdown failed");
                    }
                }
            }
        }
        // Fail any remaining waiters cleanly and release all admission credits before exiting.
        for (session, sg) in &mut self.groups {
            if !sg.pending_proposals.is_empty() {
                let n = u64::try_from(sg.pending_proposals.len()).unwrap_or(u64::MAX);
                let released: usize = sg.pending_proposals.drain(..).map(|p| p.reserved_bytes).sum();
                release_admission(&self.admission, released);
                crate::metrics::convo_raft().dropped_proposals.add(n);
                tracing::warn!(%session, queued = n, "conversation Raft shut down with unproposed entries still queued");
            }
            for (_, tx) in sg.commit_waiters.drain() {
                let _ = tx.send(Err(anyhow::anyhow!("conversation Raft shut down before commit for {session}")));
            }
            for waiter in sg.open_waiters.drain(..) {
                let _ = waiter.reply.send(Err(anyhow::anyhow!("conversation Raft shut down before opening {session}")));
            }
            release_admission(&self.admission, sg.applied_waiters.drain(..).map(|(_, _, bytes)| bytes).sum());
            release_admission(&self.admission, sg.credits.drain().map(|(_, bytes)| bytes).sum());
            sg.pending_claim = None;
        }
        for (session, mut work) in self.recovering.drain() {
            release_admission(&self.admission, work.pending.drain(..).map(|p| p.reserved_bytes).sum());
            release_admission(&self.admission, work.credits.drain().map(|(_, bytes)| bytes).sum());
            for (_, tx) in work.commit_waiters.drain() {
                let _ = tx.send(Err(anyhow::anyhow!("conversation Raft shut down during recovery for {session}")));
            }
            for waiter in work.open_waiters.drain(..) {
                let _ = waiter.reply.send(Err(anyhow::anyhow!("conversation Raft shut down during recovery for {session}")));
            }
        }
        for (tx, answer) in self.open_answers.drain(..) { let _ = tx.send(answer); }
        for (tx, answer) in self.commit_answers.drain(..) { let _ = tx.send(answer); }
        for tx in self.flush_waiters.drain(..) { let _ = tx.send(false); }
        if !self.transfers.is_empty() {
            let mut sh = self.shared.lock();
            for session in self.transfers.keys() {
                sh.active_transfers.remove(session);
            }
            sh.changed.notify();
            self.transfers.clear();
        }
    }

    /// Custody check before lazily creating a peer-led replica for an unknown `session`:
    /// 1. Refuses stray non-replication frames.
    /// 2. Refuses a peer originating a session whose `Row::Session` `info.target` explicitly names
    ///    a different runner (prevents third-party session impersonation).
    /// 3. Refuses overwriting a session this node's own `Store` already owns locally unless the
    ///    incoming Raft frame carries a strictly higher epoch.
    fn peer_may_initiate(&self, session: &str, from_node: &str, msg: &Message) -> bool {
        if !matches!(
            msg.msg_type,
            MessageType::MsgAppend | MessageType::MsgHeartbeat | MessageType::MsgSnapshot | MessageType::MsgRequestVote | MessageType::MsgRequestPreVote
        ) {
            return false;
        }
        // Reject any peer trying to initiate a group whose initial `Row::Session.info.target`
        // explicitly names a DIFFERENT runner than authenticated `from_node`.
        // Borrow the routing fields and skip event text, transcripts, attachments and
        // inbox values entirely. Their single full decode belongs to committed apply.
        #[derive(Deserialize)]
        struct Scope<'a> {
            #[serde(borrow)] session: std::borrow::Cow<'a, str>,
            #[serde(borrow)] leader: std::borrow::Cow<'a, str>,
            #[serde(default)] epoch: u64,
            #[serde(borrow)] rows: Vec<RowScope<'a>>,
        }
        #[derive(Deserialize)]
        struct RowScope<'a> {
            #[serde(borrow)] r: std::borrow::Cow<'a, str>,
            #[serde(borrow)] session: std::borrow::Cow<'a, str>,
            #[serde(borrow, default)] info: Option<std::borrow::Cow<'a, str>>,
            #[serde(default)] epoch: Option<u64>,
            #[serde(borrow, default)] family: Option<std::borrow::Cow<'a, str>>,
            #[serde(borrow, default)] key: Option<std::borrow::Cow<'a, str>>,
        }
        let mut incoming_epoch = None;
        for entry in &msg.entries {
            if entry.entry_type != EntryType::EntryNormal || entry.data.is_empty() { continue; }
            if entry.data.starts_with(&CHUNK_V3_MAGIC) {
                if decode_kcp3_part(&entry.data).is_none_or(|(_, part, total, _)| total == 0 || part >= total) {
                    return false;
                }
                continue;
            }
            if entry.data.starts_with(&ENTRY_V3_MAGIC) {
                let Ok(ce) = decode_convo_entry(&entry.data) else { return false; };
                if ce.session != session || ce.leader.is_empty() || (entry.term == msg.term && ce.leader != from_node) { return false; }
                for row in &ce.rows {
                    if !valid_row(row, session, &ce.leader, ce.epoch) { return false; }
                }
                incoming_epoch = Some(incoming_epoch.map_or(ce.epoch, |epoch: u64| epoch.max(ce.epoch)));
                continue;
            }
            let Ok(ce) = serde_json::from_slice::<Scope<'_>>(&entry.data) else {
                if !serde_json::from_slice::<WirePart<'_>>(&entry.data).is_ok_and(|p| p.total > 0 && p.part < p.total) { return false; }
                continue;
            };
            if ce.session != session || ce.leader.is_empty() || (entry.term == msg.term && ce.leader != from_node) { return false; }
            for row in ce.rows {
                if row.session != session { return false; }
                match row.r.as_ref() {
                    "session" if row.epoch.is_some_and(|sent| sent != ce.epoch) || info_violates_sender_custody(row.info.as_deref(), &ce.leader) => return false,
                    "inbox" => {
                        let (Some(family), Some(key)) = (row.family, row.key) else { return false; };
                        let Ok(key) = base64::engine::general_purpose::STANDARD.decode(key.as_bytes()) else { return false; };
                        if (crate::harness::inbox::FAMILIES.whose)(&family, &key) != Some(session.as_bytes()) { return false; }
                    }
                    "session" | "event" | "reset" | "closed" | "record" | "record_reset" | "machine" => {}
                    _ => return false,
                }
            }
            incoming_epoch = Some(incoming_epoch.map_or(ce.epoch, |epoch: u64| epoch.max(ce.epoch)));
        }
        if self.witness {
            return true;
        }
        let Some(store) = &self.store else { return false; };
        // Bugbash #15: NEVER spawn a Raft group for an already-closed session on incoming RPCs.
        if store.is_closed(session).unwrap_or(false) {
            return false;
        }
        let kept = match store.kept(session, 0) {
            Ok(Some(kept)) => kept,
            Ok(None) => return true,
            Err(_) => return false,
        };
        if kept.closed_at.is_some() {
            return false;
        }
        let info_target = kept
            .info
            .as_deref()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
            .and_then(|v| v.get("target").and_then(serde_json::Value::as_str).map(str::to_owned));
        let owned_locally = info_target
            .as_deref()
            .map(|t| t.strip_prefix("agent:").unwrap_or(t))
            .is_some_and(|t| t == self.me || t == "local");
        if !owned_locally || from_node == self.me {
            return true;
        }
        let local_epoch = kept
            .state
            .as_deref()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
            .and_then(|v| v.get("epoch").and_then(serde_json::Value::as_u64))
            .unwrap_or(0);
        // Serde skips row bodies, partial commands and native data in a snapshot at admission.
        // The state machine verifies its complete contents at installation.
        #[derive(Deserialize)]
        struct SnapshotEpoch<'a> { session: &'a str, epoch: u64 }
        let incoming_epoch = incoming_epoch.or_else(|| {
            let image = serde_json::from_slice::<SnapshotEpoch<'_>>(&msg.snapshot.as_ref()?.data).ok()?;
            (image.session == session).then_some(image.epoch)
        }).unwrap_or(0);
        incoming_epoch > local_epoch
    }

    #[allow(clippy::too_many_arguments)]
    fn on_snapshot_ready(&mut self, session: &str, generation: ArenaHandle, at: Point, conf: ConfState, keep: u64, charge: usize, result: Result<Vec<u8>, String>) {
        self.snapshot_budget.release(charge);
        self.local_snapshots_in_flight = self.local_snapshots_in_flight.saturating_sub(1);
        let now = self.now_ns();
        let mut fenced = false;
        let mut compacted_ok = false;
        let mut compact_res: anyhow::Result<()> = Ok(());
        if let Some(sg) = self.groups.get_mut(session) && sg.handle == generation {
            let handle = sg.handle;
            sg.snapshot_building = false;
            sg.snapshot_pinning = false;
            if sg.deferred_wake {
                sg.deferred_wake = false;
                self.scheduled.insert(session.to_owned());
            }
            let waker = self.arenas.waker(handle).cloned();
            if let Some(replica) = self.arenas.get_mut(handle) {
                match result {
                    Ok(bytes) => {
                        crate::metrics::convo_raft().snapshots_built.inc();
                        replica.machine_mut().prepared_image = Some((at, conf, bytes));
                        // Never advance log start past `at.index` even if new entries applied while
                        // the background pool read Store (`snapshot_index >= log_start` invariant).
                        let effective_keep = replica.applied().index.saturating_sub(at.index).max(keep);
                        let compact_outcome = match waker.as_ref() {
                            Some(w) => replica.compact(effective_keep, now, w),
                            None => Err(ReplicaError::Marked),
                        };
                        match compact_outcome {
                            Ok(true) => {
                                sg.compacting = true;
                                sg.snapshot_failures = 0;
                                sg.snapshot_held = None;
                                compacted_ok = true;
                            }
                            Ok(false) => {
                                // Compaction was skipped (already at start or moving): discard unused
                                // prepared image so a later compact builds fresh instead of reusing stale bytes.
                                replica.machine_mut().prepared_image = None;
                                sg.snapshot_failures = 0;
                                sg.snapshot_held = None;
                            }
                            Err(ReplicaError::Fenced(cause)) => {
                                replica.machine_mut().prepared_image = None;
                                tracing::error!(%session, %cause, "conversation Raft replica fenced during compact");
                                fenced = true;
                                compact_res = Err(anyhow::anyhow!("fenced during compact: {cause}"));
                            }
                            Err(e) => {
                                replica.machine_mut().prepared_image = None;
                                sg.snapshot_failures = sg.snapshot_failures.saturating_add(1);
                                sg.snapshot_held = Some((replica.applied().index, replica.compactable_bytes()));
                                tracing::warn!(%session, error = %e, failures = sg.snapshot_failures, "conversation Raft compact deferred with backoff");
                                compact_res = Err(anyhow::anyhow!("compact deferred: {e}"));
                            }
                        }
                    }
                    Err(why) => {
                        sg.snapshot_failures = sg.snapshot_failures.saturating_add(1);
                        sg.snapshot_held = Some((replica.applied().index, replica.compactable_bytes()));
                        tracing::warn!(%session, %why, failures = sg.snapshot_failures, "off-thread conversation Raft snapshot deferred with backoff");
                        compact_res = Err(anyhow::anyhow!(why));
                    }
                }
            }
            #[cfg(test)]
            for tx in sg.compact_waiters.drain(..) {
                let res = match &compact_res {
                    Ok(()) => Ok(()),
                    Err(e) => Err(anyhow::anyhow!("{e:#}")),
                };
                let _ = tx.send(res);
            }
            let _ = compact_res;
        }
        if compacted_ok
            && let Some(slot) = self.wal_pool.slot_of(session)
        {
            self.broadcast_resume_wal_shard(slot.shard);
        }
        if fenced {
            self.reopen_fenced(session);
        }
    }

    fn resolve_transfer_target(&self, sg: &SessionGroup, replica: &SessionReplica, target: &TransferTarget) -> anyhow::Result<(u64, String, bool)> {
        match target {
            TransferTarget::Named(name) => {
                let id = node_id(name);
                let local = *name == self.me;
                let eligible = if local {
                    self.local_exec
                } else {
                    self.peers.get(&id) == Some(name)
                        && !self.unreachable_peers.contains(&id)
                        && self.executors.get(&id) == Some(&true)
                        && !self.witness_peers.contains(&id)
                };
                anyhow::ensure!(eligible, "transfer target {name} is not an eligible reachable executor");
                Ok((id, name.clone(), local))
            }
            TransferTarget::Id(id) => {
                anyhow::ensure!(*id != self.my_id, "target peer {id} is already the leader");
                let name = self.peers.get(id).cloned().ok_or_else(|| anyhow::anyhow!("unknown transfer target peer {id}"))?;
                let liveness_ok = !sg.membership.has_detector() || sg.membership.can_receive_lead(*id);
                anyhow::ensure!(
                    !self.unreachable_peers.contains(id)
                        && self.executors.get(id) == Some(&true)
                        && !self.witness_peers.contains(id)
                        && !sg.membership.refuses_lead(*id)
                        && liveness_ok,
                    "target peer {name} ({id}) is not an eligible reachable trusted executor"
                );
                Ok((*id, name, false))
            }
            TransferTarget::BestVoter => {
                let conf = replica.configuration();
                let has_detector = sg.membership.has_detector();
                let mut candidates = BTreeSet::new();
                candidates.extend(conf.voters.iter().copied());
                candidates.extend(conf.learners.iter().copied());
                candidates.extend(self.peers.keys().copied());
                let best = candidates
                    .into_iter()
                    .filter(|id| {
                        *id != self.my_id
                            && self.peers.contains_key(id)
                            && !self.unreachable_peers.contains(id)
                            && self.executors.get(id) == Some(&true)
                            && !self.witness_peers.contains(id)
                            && !sg.membership.refuses_lead(*id)
                            && (!has_detector || sg.membership.can_receive_lead(*id))
                    })
                    .min_by_key(|id| {
                        (
                            !conf.voters.contains(id),
                            !replica.caught_up(*id),
                            self.path_rto(*id),
                            *id,
                        )
                    })
                    .ok_or_else(|| anyhow::anyhow!("no eligible peer available to take leadership"))?;
                let name = self.peers.get(&best).cloned().ok_or_else(|| anyhow::anyhow!("selected transfer peer {best} disappeared"))?;
                Ok((best, name, false))
            }
        }
    }

    /// Returns `false` when `Input::Shutdown` requests a clean stop.
    fn handle(&mut self, input: Input) -> bool {
        match &input {
            Input::OpenLeader { session, .. } | Input::Propose { session, .. } => {
                self.scheduled.insert(session.clone());
                // A caller asking for the session is an event that could change a failed reopen,
                // or a failed snapshot that leaves its log stalled.
                if let Some(sg) = self.groups.get_mut(session)
                    && self.arenas.get(sg.handle).is_some_and(Replica::is_stalled)
                {
                    sg.snapshot_held = None;
                }
                if self.reopen_held.remove(session) { let session = session.clone(); self.reopen_fenced(&session); }
            }
            Input::Step { session, .. }
            | Input::ReportSnapshot { session, .. }
            | Input::Transfer { session, .. }
            | Input::CancelTransfer { session, .. }
            | Input::SnapshotReady { session, .. } => {
                self.scheduled.insert(session.clone());
            }
            #[cfg(test)]
            Input::ForceCompact { session, .. } | Input::InjectRawProposal { session, .. } => { self.scheduled.insert(session.clone()); }
            _ => {}
        }
        match input {
            Input::ArenaWake(bank, slot) => {
                if self.arenas.clear_wake_pending(bank, slot).is_some() {
                    self.woken_slots.push((bank, slot));
                }
            }
            Input::ResumeWalShard(wal_shard) => {
                self.resume_wal_shard_local(wal_shard);
            }
            Input::NamesUpdated(reply) => {
                for sg in self.groups.values_mut() {
                    sg.sealing_term = None;
                }
                self.scheduled.extend(self.groups.keys().cloned());
                self.dirty_sessions.extend(self.groups.keys().cloned());
                let _ = reply.send(());
            }
            Input::CollectUnfounded(reply) => {
                let mut origins = Vec::with_capacity(self.groups.len());
                for (session, sg) in &self.groups {
                    let Some(replica) = self.arenas.get(sg.handle) else { continue };
                    if replica.fenced().is_some() { continue; }
                    let m = replica.machine();
                    let origin = (!m.founded || m.founding_index.is_some()).then(|| FrozenOrigin {
                        selected: m.leader_name.clone(),
                        digest: m.genesis.as_ref().map(|g| g.digest),
                    });
                    origins.push((session.clone(), origin));
                }
                let _ = reply.send(origins);
            }
            Input::Shutdown => return false,
            Input::SetStore(store) => {
                if self.store.as_ref().is_some_and(|old| std::ptr::eq(old.id(), store.id())) { return true; }
                self.store = Some(store.clone());
                self.shared.lock().store = Some(store);
                let sessions: Vec<_> = self.groups.keys().cloned().collect();
                for session in sessions {
                    self.reopen_attempts.remove(&session);
                    self.reopen_fenced(&session);
                }
                for sg in self.groups.values_mut() { sg.snapshot_held = None; }
                self.release_reopens();
            }
            Input::RegisterMembers(members) => {
                let mut names = Vec::with_capacity(members.len());
                let mut features_changed = false;
                for (name, v2, v3, executor) in members {
                    if name.is_empty() || name == self.me { continue; }
                    let id = node_id(&name);
                    if v2 {
                        features_changed |= self.v2_peers.insert(id);
                    } else if self.v2_peers.remove(&id) {
                        features_changed = true;
                        self.wire_joiner.forget_prefix(&format!("{id}:"));
                        *self.wire_generation.entry(id).or_default() += 1;
                        self.snapshot_sends.retain(|send| send.to_id != id || send.total == 1);
                    }
                    if let Some(has_v3) = v3 {
                        features_changed |= if has_v3 {
                            self.v3_peers.insert(id)
                        } else {
                            self.v3_peers.remove(&id)
                        };
                    }
                    features_changed |= self.executors.insert(id, executor) != Some(executor);
                    names.push(name);
                }
                if features_changed { self.scheduled.extend(self.groups.keys().cloned()); }
                self.handle(Input::RegisterPeers(names));
            }
            Input::RegisterPeers(names) => {
                let mut arrivals = Vec::new();
                for name in names {
                    if name.is_empty() || name == self.me { continue; }
                    let id = node_id(&name);
                    if self.shared.lock().enrolled.contains(&id) {
                        self.forgotten_peers.remove(&id);
                    }
                    let new = self.announced.insert(id);
                    let returned = self.unreachable_peers.remove(&id);
                    if (new || returned) && !self.forgotten_peers.contains(&id) {
                        self.terminal_pending.extend(self.wal_pool.terminal_missing_member_for_shard(id, self.shard_idx, self.num_shards));
                    }
                    if new || returned { arrivals.push(id); self.peers.insert(id, name); }
                }
                if !arrivals.is_empty() {
                    self.release_reopens();
                    for (session, sg) in &mut self.groups {
                        let Some(replica) = self.arenas.get_mut(sg.handle) else { continue };
                        if let Some(w) = &mut sg.process_watch && arrivals.contains(&w.leader) { w.answered = None; self.scheduled.insert(session.clone()); }
                        if let Some(r) = &mut sg.process_round && arrivals.iter().any(|id| r.asked.contains(id)) { r.retry = Some(self.liveness.now_ns()); self.scheduled.insert(session.clone()); }
                        if replica.is_leader() {
                            // Unpause only a paused Probe whose MsgAppend was suppressed by
                            // `emit_raft_messages` while this peer was in `unreachable_peers` or
                            // not yet announced in `peers`, never downgrading an active Replicate
                            // peer back to Probe, then beat immediately.
                            for &pid in &arrivals {
                                if replica.peers().any(|p| p == pid)
                                    && replica
                                        .core()
                                        .raft
                                        .tracker()
                                        .get(pid)
                                        .is_some_and(|p| p.state == hyper_raft::progress::ProgressState::Probe && p.paused)
                                {
                                    let _ = replica.report_unreachable(pid);
                                }
                            }
                            if replica.peers().any(|p| arrivals.contains(&p)) {
                                let _ = replica.beat();
                            }
                        }
                        let conf = replica.configuration();
                        if replica.is_leader() || conf.voters.as_slice() == [self.my_id] || replica.machine().closed_at_index.is_some() {
                            sg.wanted_learners.extend(arrivals.iter().copied().filter(|id| !conf.learners.contains(id) && !conf.voters.contains(id) && !self.forgotten_peers.contains(id)));
                            self.scheduled.insert(session.clone());
                        }
                        if replica.machine().closed_at_index.is_some() || sg.retire_noticed.is_some() {
                            sg.retire_retry = None;
                            sg.retire_probe_attempts = 0;
                            self.closed.insert(session.clone());
                            self.scheduled.insert(session.clone());
                        }
                        if sg.pending_close.is_some() {
                            sg.close_forward_retry = None;
                            sg.close_forward_attempts = 0;
                            self.scheduled.insert(session.clone());
                        }
                    }
                    // Wake custody/outbox drivers parked on `Unconfirmable` / `NoMemberRemains`
                    // immediately when peers join or reconnect (F-07: zero 5m blackout!).
                    let mut sh = self.shared.lock();
                    sh.peer_gen = sh.peer_gen.saturating_add(1);
                    sh.changed.notify();
                }
            }
            Input::SetPeerV2(peer_name, supported) => {
                let peer = node_id(&peer_name);
                let changed = if supported { self.v2_peers.insert(peer) } else { self.v2_peers.remove(&peer) };
                if changed {
                    if !supported {
                        self.wire_joiner.forget_prefix(&format!("{peer}:"));
                        *self.wire_generation.entry(peer).or_default() += 1;
                        self.snapshot_sends.retain(|send| send.to_id != peer || send.total == 1);
                    }
                    self.scheduled.extend(self.groups.keys().cloned());
                }
            }
            Input::SetPeerV3(peer, supported) => {
                if peer == self.my_id { return true; }
                let changed = if supported { self.v3_peers.insert(peer) } else { self.v3_peers.remove(&peer) };
                if changed {
                    self.scheduled.extend(self.groups.keys().cloned());
                }
            }
            Input::SetPeerExecutor(peer_name, supported) => {
                let peer = node_id(&peer_name);
                if peer != self.my_id && self.executors.insert(peer, supported) != Some(supported) { self.scheduled.extend(self.groups.keys().cloned()); }
            }
            Input::SetPeerWitness(peer, supported) => {
                if peer == self.my_id { return true; }
                let changed = if supported { self.witness_peers.insert(peer) } else { self.witness_peers.remove(&peer) };
                if changed {
                    for (session, sg) in &self.groups {
                        if let Some(replica) = self.arenas.get_mut(sg.handle) {
                            let _ = replica.set_peer_witness(peer, supported);
                            self.scheduled.insert(session.clone());
                        }
                    }
                }
            }
            Input::PeerUnreachable(peer_name) => {
                let pid = node_id(&peer_name);
                if !self.unreachable_peers.insert(pid) { return true; }
                self.wire_joiner.forget_prefix(&format!("{pid}:"));
                *self.wire_generation.entry(pid).or_default() += 1;
                self.v2_peers.remove(&pid);
                if pid != self.my_id { self.v3_peers.remove(&pid); }
                self.snapshot_sends.retain(|send| send.to_id != pid);
                self.snapshots_lost_to(pid);
                for id in self.by_peer.get(&pid).into_iter().flatten() {
                    if let Some(sg) = self.groups.get(id)
                        && let Some(replica) = self.arenas.get_mut(sg.handle)
                    {
                        let _ = replica.report_unreachable(pid);
                        self.scheduled.insert(id.clone());
                    }
                }
                self.scheduled.extend(self.transfers.iter().filter(|(_, (target, _))| *target == pid).map(|(id, _)| id.clone()));
                self.scheduled.extend(self.groups.iter().filter(|(_, sg)| sg.waits()).map(|(id, _)| id.clone()));
                for (session, sg) in &self.groups {
                    if self.arenas.get(sg.handle).is_some_and(|r| r.machine().closed_at_index.is_some()) {
                        self.closed.insert(session.clone());
                        self.scheduled.insert(session.clone());
                    }
                }
            }
            Input::ForgetPeer(peer_name) => {
                let pid = node_id(&peer_name);
                if pid == self.my_id {
                    return true;
                }
                self.forgotten_peers.insert(pid);
                for (session, sg) in &mut self.groups {
                    sg.wanted_learners.remove(&pid);
                    let Some(replica) = self.arenas.get(sg.handle) else { continue };
                    let conf = replica.configuration();
                    if conf.learners.contains(&pid) || conf.voters.contains(&pid) {
                        self.scheduled.insert(session.clone());
                    }
                    if replica.machine().closed_at_index.is_some() {
                        self.closed.insert(session.clone());
                        self.scheduled.insert(session.clone());
                    }
                }
            }
            Input::ReportSnapshot { session, peer_name, arrived } => {
                let pid = node_id(&peer_name);
                if !arrived {
                    self.snapshot_sends.retain(|send| send.session != session || send.to_id != pid);
                    self.snapshot_acks.remove(&(session.clone(), pid));
                }
                if let Some(sg) = self.groups.get(&session)
                    && let Some(replica) = self.arenas.get_mut(sg.handle)
                    && let Err(ReplicaError::Fenced(_)) = replica.report_snapshot(pid, arrived)
                {
                    self.reopen_fenced(&session);
                }
            }
            Input::OpenLeader { policy, session, epoch, encoded, bytes, reply } => {
                if let Err(e) = self.ensure_leader_group(&session, epoch, policy, encoded, bytes, reply) {
                    tracing::warn!(%session, error = %format!("{e:#}"), "open_leader failed");
                }
            }
            Input::TriggerReopen { session, reply } => {
                self.reopen_held.remove(&session);
                self.reopen_attempts.remove(&session);
                if self.recovering.contains_key(&session) || self.groups.get(&session).is_some_and(|sg| self.arenas.get(sg.handle).is_some_and(|r| r.fenced().is_some())) {
                    self.reopen_fenced(&session);
                } else if let Some(sg) = self.groups.get_mut(&session)
                    && self.arenas.get(sg.handle).is_some_and(Replica::is_stalled)
                {
                    sg.snapshot_held = None;
                }
                self.scheduled.insert(session.clone());
                self.dirty_sessions.insert(session);
                self.shared.lock().changed.notify();
                if let Some(r) = reply {
                    let _ = r.send(());
                }
            }
            Input::Propose { session, epoch, mut encoded, bytes, leadership_only_cancel, recovery_move, reply } => {
                if encoded.is_empty() {
                    release_admission(&self.admission, bytes);
                    if let Some(r) = reply {
                        let _ = r.send(Ok(()));
                    }
                    return true;
                }
                // Never silently create a brand-new singleton Raft group in `Propose`: only
                // `OpenLeader` (`start_leader`/`open_leader`) creates a leader group, so a retired
                // or foreign session can never split-brain into an unintended singleton leader.
                let my_id = self.my_id;
                let err = if let Some(sg) = self.groups.get_mut(&session)
                    && let Some(replica) = self.arenas.get(sg.handle)
                {
                    let current_epoch = replica.machine().epoch;
                    let machine = replica.machine();
                    let authorized_leadership_cancel = leadership_only_cancel
                        && !sg.local_disk_slow
                        && machine.published()
                        && replica.is_leader()
                        && sg.pending_claim.is_none()
                        && machine.native_move.as_ref().is_some_and(|m| {
                            m.leadership_only
                                && !m.cancel
                                && !m.ready
                                && m.epoch == current_epoch
                                && (machine.leader_name == self.me || m.target == self.me)
                        });
                    let execution_held = is_execution_held(my_id, sg, replica);
                    let active_leadership_hold = machine.native_move.as_ref().is_some_and(|m| {
                        m.leadership_only && !m.cancel && !m.ready && m.epoch == current_epoch
                    });
                    let authorized_recovery_move = recovery_move
                        && !sg.local_disk_slow
                        && !execution_held
                        && !active_leadership_hold
                        && machine.published()
                        && machine.closed_at_index.is_none()
                        && replica.is_leader()
                        && sg.pending_claim.is_none()
                        && machine.owner_term != replica.term();
                    let authorized = authorized_leadership_cancel
                        || authorized_recovery_move
                        || (!sg.local_disk_slow && machine.published() && replica.is_leader() && machine.owner_term == replica.term() && sg.pending_claim.is_none() && machine.leader_name == self.me);
                    if epoch != current_epoch {
                        release_admission(&self.admission, bytes);
                        crate::metrics::convo_raft().dropped_proposals.inc();
                        tracing::warn!(%session, node = %self.me, sent_epoch = epoch, current_epoch, "refused conversation Raft proposal under superseded ownership epoch");
                        Some(anyhow::anyhow!("stale ownership epoch {epoch} for session {session} (current={current_epoch})"))
                    } else if !authorized {
                        release_admission(&self.admission, bytes);
                        crate::metrics::convo_raft().dropped_proposals.inc();
                        tracing::warn!(%session, node = %self.me, leader = replica.leader(), entries = encoded.len(), "refused conversation Raft proposal on non-leader replica");
                        Some(anyhow::anyhow!("node {} is not leader/voter for session {session}", self.me))
                    } else {
                        // Attach a commit-confirmation tag when `reply` is present (`propose_sync`)
                        // so the caller waits until true WAL + Raft quorum commit + apply rather
                        // than returning on in-memory queue admission!
                        if let Some(r) = reply {
                            let tag = CommitTag::new(my_id, replica.term());
                            if let Some(last) = encoded.last_mut() {
                                last.commit_tag = Some(tag);
                            }
                            sg.commit_waiters.insert(tag, r);
                        }
                        // Keep `bytes` reserved in `self.admission` across `sg.pending_proposals`
                        // until each item actually leaves the queue (proposed to Raft or dropped).
                        let mut accounted = 0usize;
                        let total_items = encoded.len();
                        for (i, mut item) in encoded.drain(..).enumerate() {
                            let share = if i + 1 == total_items { bytes.saturating_sub(accounted) } else { item.whole.len().min(bytes.saturating_sub(accounted)) };
                            accounted = accounted.saturating_add(share);
                            item.reserved_bytes = share;
                            sg.pending_proposals.push_back(item);
                        }
                        self.dirty_sessions.insert(session.clone());
                        return true;
                    }
                } else {
                    release_admission(&self.admission, bytes);
                    crate::metrics::convo_raft().dropped_proposals.inc();
                    Some(anyhow::anyhow!("session Raft group {session} does not exist"))
                };
                if let (Some(r), Some(e)) = (reply, err) {
                    let _ = r.send(Err(e));
                }
            }
            Input::Close { session, at } => {
                if self.wal_pool.has_terminal(&session) {
                    self.pending_closes.remove(&session);
                    self.wal_pool.clear_pending_close(&session);
                    return true;
                }
                let tracked = self.groups.contains_key(&session)
                    || self.recovering.contains_key(&session)
                    || self.wal_pool.has_slot(&session);
                if !tracked {
                    return true;
                }
                self.wal_pool.record_pending_close(&session, at);
                self.pending_closes
                    .entry(session.clone())
                    .and_modify(|prev| *prev = (*prev).min(at))
                    .or_insert(at);
                if let Some(store) = &self.store {
                    store.put(vec![Row::Closed { session: session.clone(), at }]);
                }
                if let Some(sg) = self.groups.get_mut(&session) {
                    sg.pending_close = Some(sg.pending_close.map_or(at, |p| p.min(at)));
                    sg.close_forward_retry = None;
                    sg.close_forward_attempts = 0;
                    self.scheduled.insert(session.clone());
                    self.dirty_sessions.insert(session);
                }
            }
            Input::Transfer { session, target, epoch, digest, reply } => {
                let res = (|| -> anyhow::Result<TransferAccepted> {
                    let sg = self.groups.get(&session).ok_or_else(|| anyhow::anyhow!("session Raft group {session} does not exist"))?;
                    let handle = sg.handle;
                    let replica = self.arenas.get(handle).ok_or_else(|| anyhow::anyhow!("session Raft replica {session} is unavailable"))?;
                    let (target_id, target_name, local) = self.resolve_transfer_target(sg, replica, &target)?;
                    let machine = replica.machine();
                    let effective_epoch = epoch.unwrap_or(machine.epoch);
                    let manifest = digest.as_ref().is_none_or(|d| machine.native_move.as_ref().is_some_and(|m| !m.leadership_only && !m.cancel && !m.ready && m.epoch == effective_epoch && m.target == target_name && m.digest == *d));
                    let recovery_limbo = digest.is_some()
                        && manifest
                        && !is_execution_held(self.my_id, sg, replica)
                        && machine.closed_at_index.is_none()
                        && machine.owner_term != replica.term();
                    let owns = !sg.local_disk_slow
                        && manifest
                        && machine.epoch == effective_epoch
                        && replica.is_leader()
                        && machine.published()
                        && (recovery_limbo || (machine.owner_term == replica.term() && machine.leader_name == self.me));
                    anyhow::ensure!(owns, "node {} does not hold active leadership for session {session} at epoch {effective_epoch}", self.me);
                    let from_term = replica.term();
                    let is_voter = replica.configuration().voters.contains(&target_id);
                    let use_v3 = self.group_all_v3(sg, replica);
                    let rto = self.path_rto(target_id);
                    let flush_bound = self
                        .liveness
                        .with(|l| l.flush_mean().map(|m| m.saturating_mul(2)))
                        .flatten()
                        .unwrap_or(RTO_UNMEASURED);
                    let round_bound = rto.saturating_add(flush_bound);
                    let election = sg.membership.election().unwrap_or(round_bound);
                    // 4 durable protocol rounds (MoveIntent + TimeoutNow + Vote + Claim), plus 4
                    // rounds (AddLearner + replicate + joint enter + joint leave) when target is
                    // not yet a voter; each round pays both network RTO and local/peer WAL flush.
                    let protocol_rounds = 4u32 + if is_voter { 0 } else { 4 };
                    let timeout = election
                        .saturating_add(round_bound.saturating_mul(protocol_rounds))
                        .max(RTO_UNMEASURED.saturating_mul(2));
                    let accepted = TransferAccepted { target_id, target_name: target_name.clone(), from_epoch: effective_epoch, from_term, timeout };
                    if local && digest.is_some() {
                        // An in-place recovery retains its elected node but replaces its execution epoch.
                        let sg_mut = self.groups.get_mut(&session).ok_or_else(|| anyhow::anyhow!("session {session} vanished"))?;
                        let replica = self.arenas.get(handle).ok_or_else(|| anyhow::anyhow!("replica {session} vanished"))?;
                        anyhow::ensure!(sg_mut.propose_claim(replica, &session, &self.me, self.my_id, None, use_v3), "failed to propose in-place recovery claim for {session}");
                        self.scheduled.insert(session.clone());
                        self.dirty_sessions.insert(session);
                        return Ok(accepted);
                    }
                    anyhow::ensure!(!local, "cannot transfer leadership of session {session} to self");
                    if let Some(prior) = self.transfers.get(&session) {
                        anyhow::ensure!(prior == &(target_id, digest), "another leadership transfer is already in progress for session {session}");
                        self.shared.lock().active_transfers.insert(session.clone());
                        return Ok(accepted);
                    }
                    let need_intent = digest.is_none() && !machine.native_move.as_ref().is_some_and(|m| m.leadership_only && m.epoch == effective_epoch && m.target == target_name);
                    if need_intent {
                        anyhow::ensure!(machine.native_move.is_none(), "another native move is already in progress for session {session}");
                        let intent = MoveIntent { leadership_only: true, cancel: false, ready: false, epoch: effective_epoch, target: target_name, digest: String::new() };
                        let sg_mut = self.groups.get_mut(&session).ok_or_else(|| anyhow::anyhow!("session {session} vanished"))?;
                        let replica = self.arenas.get(handle).ok_or_else(|| anyhow::anyhow!("replica {session} vanished"))?;
                        sg_mut.ownership_command(replica, &session, &self.me, false, Some(intent), use_v3)?;
                    }
                    if let Some(sg_mut) = self.groups.get_mut(&session) {
                        sg_mut.wanted_learners.insert(target_id);
                        sg_mut.abandon_term = None;
                        if digest.is_none() {
                            sg_mut.cancelled_leadership_transfers.remove(&(effective_epoch, target_id));
                        }
                    }
                    self.transfers.insert(session.clone(), (target_id, digest));
                    self.shared.lock().active_transfers.insert(session.clone());
                    self.scheduled.insert(session.clone());
                    self.dirty_sessions.insert(session);
                    Ok(accepted)
                })();
                let _ = reply.send(res);
            }
            Input::CancelTransfer { session, target_id, from_epoch } => {
                if self.transfers.get(&session).is_some_and(|(t, d)| *t == target_id && d.is_none()) {
                    self.transfers.remove(&session);
                    let mut sh = self.shared.lock();
                    sh.active_transfers.remove(&session);
                    sh.changed.notify();
                }
                // Blocker #7: fence any in-flight queued `leadership_only` `MoveIntent` for
                // `(from_epoch, target_id)` and prune unsent copies from `pending_proposals` so
                // `drive_all` never executes a cancelled transfer once it applies.
                if let Some(sg_mut) = self.groups.get_mut(&session) {
                    sg_mut.cancelled_leadership_transfers.insert((from_epoch, target_id));
                    sg_mut.pending_proposals.retain(|p| p.leadership_transfer != Some((from_epoch, target_id)));
                }
                let cancel_cmd = self.groups.get(&session).and_then(|sg| {
                    let replica = self.arenas.get(sg.handle)?;
                    let machine = replica.machine();
                    let intent = machine.native_move.as_ref().filter(|m| {
                        m.leadership_only
                            && !m.cancel
                            && !m.ready
                            && m.epoch == from_epoch
                            && machine.epoch == from_epoch
                            && node_id(&m.target) == target_id
                    })?;
                    let owns = !sg.local_disk_slow
                        && replica.is_leader()
                        && sg.pending_claim.is_none()
                        && ((machine.owner_term == replica.term() && machine.leader_name == self.me)
                            || intent.target == self.me);
                    owns.then(|| (sg.handle, replica.term(), self.group_all_v3(sg, replica), intent.target.clone()))
                });
                if let Some((handle, term, use_v3, target_name)) = cancel_cmd
                    && let Some(sg_mut) = self.groups.get_mut(&session)
                    && let Some(replica) = self.arenas.get(handle)
                {
                    let cancel = MoveIntent {
                        leadership_only: true,
                        cancel: true,
                        ready: false,
                        epoch: from_epoch,
                        target: target_name,
                        digest: String::new(),
                    };
                    if sg_mut.ownership_command(replica, &session, &self.me, false, Some(cancel), use_v3).is_ok() {
                        sg_mut.abandon_term = Some(term);
                        self.scheduled.insert(session.clone());
                        self.dirty_sessions.insert(session);
                    }
                }
            }
            Input::Step { from_node, session, bytes } => {
                {
                    let mut admission = self.admission.lock();
                    admission.incoming = admission.incoming.saturating_sub(bytes.capacity().saturating_add(session.len()).saturating_add(from_node.len()).saturating_add(size_of::<Input>()));
                }
                // Reassemble chunked wire frames (`KRC1`, e.g. multi-MiB full-history MsgSnapshot).
                let is_krc1 = bytes.len() >= WIRE_CHUNK_HDR && bytes.get(..4) == Some(WIRE_CHUNK_MAGIC.as_slice());
                if is_krc1 {
                    let peer = node_id(&from_node);
                    if !self.v2_peers.contains(&peer) { return true; }
                    let id = bytes.get(4..12).and_then(|s| s.try_into().ok()).map(u64::from_be_bytes).unwrap_or(0);
                    let part = bytes.get(12..16).and_then(|s| s.try_into().ok()).map(u32::from_be_bytes).unwrap_or(0);
                    let parts = bytes.get(16..20).and_then(|s| s.try_into().ok()).map(u32::from_be_bytes).unwrap_or(0);
                    let key = format!("{peer}:{session}");
                    if let Some(complete) = self.wire_joiner.add_frame(&key, id, part, parts, bytes, WIRE_CHUNK_HDR) {
                        let charge = complete.encoded_bytes().saturating_mul(2);
                        if !self.snapshot_budget.try_acquire(charge, false) { return true; }
                        self.local_snapshots_in_flight = self.local_snapshots_in_flight.saturating_add(1);
                        let peer_version = self.wire_generation.get(&peer).copied().unwrap_or(0);
                        let tx = self.tx.clone();
                        let task = Box::pin(async move {
                            let message = crate::rt::blocking_in(crate::rt::SHARE_FS, move || {
                                complete.finish().and_then(|bytes| Message::decode(&bytes).ok()).map(Box::new)
                            }).await.ok().flatten();
                            let _ = tx.send(Input::IncomingSnapshot { from: from_node, session, peer_version, charge, message });
                        });
                        if let Err(e) = crate::rt::RtSpawn.spawn_boxed(task) {
                            self.snapshot_budget.release(charge);
                            self.local_snapshots_in_flight = self.local_snapshots_in_flight.saturating_sub(1);
                            tracing::warn!(%e, "submitting SHARE_FS incoming snapshot reader failed");
                        }
                    }
                } else if let Ok(message) = Message::decode(&bytes) {
                    self.step_message(from_node, session, message);
                }
            }
            Input::IncomingSnapshot { from, session, peer_version, charge, message } => {
                self.snapshot_budget.release(charge);
                self.local_snapshots_in_flight = self.local_snapshots_in_flight.saturating_sub(1);
                let peer = node_id(&from);
                if self.wire_generation.get(&peer).copied().unwrap_or(0) == peer_version && self.v2_peers.contains(&peer) && let Some(msg) = message {
                    self.scheduled.insert(session.clone());
                    self.step_message(from, session, *msg);
                }
            }
            Input::SnapshotStaged { session, peer, generation, charge, result } => {
                self.snapshot_budget.release(charge);
                self.local_snapshots_in_flight = self.local_snapshots_in_flight.saturating_sub(1);
                if let Some(sg) = self.groups.get(&session) && sg.handle == generation
                    && let Some(replica) = self.arenas.get_mut(sg.handle)
                {
                    match result {
                        Ok(send) if replica.is_leader() && replica.term() == send.term && !self.unreachable_peers.contains(&peer) && (send.total == 1 || self.v2_peers.contains(&peer)) => {
                            self.snapshot_sends.retain(|prior| prior.session != session || prior.to_id != peer);
                            self.snapshot_sends.push_back(send);
                        }
                        Ok(_) => { let _ = replica.report_snapshot(peer, false); }
                        Err(error) => {
                            tracing::warn!(%session, %peer, %error, "staging snapshot transfer failed");
                            let _ = replica.report_snapshot(peer, false);
                            self.scheduled.insert(session);
                        }
                    }
                }
            }
            Input::SnapshotPinned { session, generation } => {
                if let Some(sg) = self.groups.get_mut(&session) && sg.handle == generation {
                    sg.snapshot_pinning = false;
                    sg.deferred_wake = false;
                    self.scheduled.insert(session);
                }
            }
            Input::SnapshotReady { session, generation, at, conf, keep, charge, result } => {
                self.on_snapshot_ready(&session, generation, at, conf, keep, charge, result);
            }
            #[cfg(test)]
            Input::ProcessRefusal(session, peer, tx) => {
                let refused = self.groups.get(&session).and_then(|sg| sg.process_round.as_ref()).and_then(|r| r.answers.get(&peer)).is_some_and(|v| !v.lost);
                let _ = tx.send(refused);
            }
            #[cfg(test)]
            Input::NextTimer(reply) => {
                let next = self.groups.values().flat_map(|g| {
                    let replica_deadline = self.arenas.get(g.handle).and_then(Replica::deadline);
                    [replica_deadline, g.process_round.as_ref().and_then(|r| r.retry), g.retire_retry, g.close_forward_retry, g.eviction_retry_ns]
                }).flatten().min();
                let _ = reply.send(next);
            }
            #[cfg(test)]
            Input::DriveDue => {
                self.on_deadline();
                let now = self.now_ns();
                for (id, g) in &self.groups {
                    let replica_deadline = self.arenas.get(g.handle).and_then(Replica::deadline);
                    if [replica_deadline, g.process_round.as_ref().and_then(|r| r.retry), g.retire_retry, g.close_forward_retry, g.eviction_retry_ns].into_iter().flatten().any(|at| at <= now) {
                        self.scheduled.insert(id.clone());
                    }
                    if g.retire_retry.is_some_and(|at| at <= now) {
                        self.closed.insert(id.clone());
                    }
                }
            }
            Input::OutputReady => self.scheduled.extend(std::mem::take(&mut self.waiting_output).into_keys()),
            Input::NodeEvidence => {
                let mut events = std::mem::take(&mut self.evidence_buf);
                self.evidence.lock().take(&mut events);
                for ev in events.drain(..) { self.node_evidence(ev); }
                self.evidence_buf = events;
            }
            Input::FlushWait(reply) => {
                self.flush_waiters.push(reply);
            }
            #[cfg(test)]
            Input::ForceCompact { session, keep, reply } => {
                if let Some(sg) = self.groups.get_mut(&session) {
                    sg.compact_waiters.push(reply);
                    self.spawn_snapshot_build(&session, keep, true);
                } else {
                    let _ = reply.send(Err(anyhow::anyhow!("missing group {session}")));
                }
            }
            #[cfg(test)]
            Input::InjectRawProposal { session, raw, reply } => {
                let res = match self.groups.get_mut(&session) {
                    Some(sg) => {
                        sg.pending_proposals.push_back(PendingProposal::raw(raw));
                        self.dirty_sessions.insert(session.clone());
                        Ok(())
                    }
                    None => Err(anyhow::anyhow!("missing group {session}")),
                };
                let _ = reply.send(res);
            }
            #[cfg(test)]
            Input::FailNextPersist { session, reply } => {
                let res = match self.groups.get(&session).and_then(|sg| self.arenas.get(sg.handle)) {
                    Some(replica) => {
                        replica.machine().fail_next_persist.store(true, Ordering::Release);
                        Ok(())
                    }
                    None => Err(anyhow::anyhow!("missing group {session}")),
                };
                let _ = reply.send(res);
            }
            #[cfg(test)]
            Input::SnapshotState { session, reply } => {
                let st = self.groups.get(&session).map_or((0, false, 0), |sg| {
                    let (held, parts) = self.arenas.get(sg.handle).map_or((false, 0), |replica| {
                        (!sg.snapshot_free(replica), replica.machine().in_flight_parts.len())
                    });
                    (sg.snapshot_failures, held, parts)
                });
                let _ = reply.send(st);
            }
            #[cfg(test)]
            Input::PeerProgress { session, peer, reply } => {
                let prog = self
                    .groups
                    .get(&session)
                    .and_then(|sg| self.arenas.get(sg.handle))
                    .and_then(|replica| replica.core().raft.tracker().get(peer))
                    .map(|p| (p.state, p.paused));
                let _ = reply.send(prog);
            }
        }
        true
    }

    /// A fenced member has no running replica to subscribe to its leader's detector.
    /// Ask its saved voters for a Raft probe on the existing bounded repair retry.
    fn probe_saved_voters(&self, session: &str, slot: SessionSlot) -> anyhow::Result<()> {
        #[derive(Deserialize)]
        struct SavedMembership {
            session: String,
            conf: Conf,
        }
        let checkpoint: SavedMembership =
            serde_json::from_slice(&self.wal_pool.load_checkpoint_bytes(slot.gid)?)?;
        anyhow::ensure!(checkpoint.session == session, "mismatched repair checkpoint");
        let conf = ConfState::from(&checkpoint.conf);
        for &id in conf
            .voters
            .iter()
            .chain(conf.voters_outgoing.iter().filter(|p| !conf.voters.contains(p)))
        {
            if id == self.my_id || self.unreachable_peers.contains(&id) {
                continue;
            }
            if let Some(to) = self.peers.get(&id) {
                let mut probe = hyper_raft::proto::message(id, MessageType::MsgHeartbeatResponse);
                probe.from = self.my_id;
                probe.context = b"KGP1".to_vec();
                let _ = self.out_tx.try_send(Outgoing {
                    session: session.to_owned(),
                    to_id: id,
                    to_name: to.clone(),
                    bytes: probe.encode_to_vec(),
                    is_snapshot: false,
                    snapshot_last: false,
                });
            }
        }
        Ok(())
    }

    fn receive_repair(&mut self, session: &str, from: &str, msg: &Message) -> anyhow::Result<()> {
        let slot = self.wal_pool.slot_of(session).context("missing durable repair slot")?;
        if !(matches!(msg.msg_type, MessageType::MsgAppend | MessageType::MsgHeartbeat | MessageType::MsgSnapshot)
            || msg.msg_type == MessageType::MsgHeartbeatResponse && msg.context == b"KGP2") { return Ok(()); }
        let requesting = msg.msg_type != MessageType::MsgSnapshot;
        if requesting && self.repair_outstanding(session, msg.from, msg.term) { return Ok(()); }
        let state = self.state_path(slot.gid);
        let saved: SavedConvo = serde_json::from_slice(&self.wal_pool.load_checkpoint_bytes(slot.gid)?)?;
        let conf = ConfState::from(&saved.conf);
        anyhow::ensure!(saved.session == session && (conf.voters.contains(&msg.from) || conf.voters_outgoing.contains(&msg.from)), "peer is not a saved session voter");
        let mut log = self.wal_pool.claim_for_repair(slot.gid)?;
        let view = log.view()?;
        anyhow::ensure!(msg.term >= view.hard_state.term, "stale repair sender term");
        if requesting {
            let mut request = hyper_raft::proto::message(msg.from, MessageType::MsgAppendResponse);
            request.from = self.my_id;
            request.term = msg.term;
            request.index = view.hard_state.commit;
            request.reject = true;
            request.reject_hint = view.last;
            request.request_snapshot = view.last.max(view.hard_state.held_index).max(saved.index).max(1);
            request.log_term = log.term(view.last).map_err(|e| anyhow::anyhow!("reading repair term: {e:?}"))?;
            if self.out_tx.try_send(Outgoing { session: session.to_owned(), to_id: msg.from, to_name: from.to_owned(), bytes: request.encode_to_vec(), is_snapshot: false, snapshot_last: false }).is_ok() {
                self.repair_requests.insert(session.to_owned(), (msg.from, msg.term, Instant::now()));
            }
        } else {
            let journal = state.with_extension("peer-repair");
            let mut machine = ConvoMachine::open_with_witness(session.to_owned(), slot.gid, self.wal_pool.meta(), self.names.clone(), self.my_id, None, self.store.clone(), state, self.witness)?;
            machine.repair_from(&mut log, msg, self.my_id, &journal, true)?;
            drop(log);
            self.reopen_attempts.remove(session);
            self.reopen_held.remove(session);
            self.reopen_fenced(session);
        }
        Ok(())
    }

    /// A minority's rejected, unpublished bootstrap can adopt the winner. Both electorates
    /// must match, the winner's image must include its majority certificate, and its WAL
    /// frontier must cover every promise already made by this replica.
    fn reconcile_genesis(&mut self, session: &str, from: &str, msg: &Message) -> anyhow::Result<()> {
        let outstanding = self.repair_outstanding(session, msg.from, msg.term);
        let sg = self.groups.get_mut(session).context("missing provisional group")?;
        let replica = self.arenas.get(sg.handle).context("missing provisional replica")?;
        let machine = replica.machine();
        if machine.founding_index.is_none() || machine.genesis.is_none()
            || !msg.context.starts_with(b"KGS1") || msg.term < replica.term() { return Ok(()); }
        match msg.msg_type {
            MessageType::MsgAppend | MessageType::MsgHeartbeat | MessageType::MsgHeartbeatResponse => {
                if outstanding { return Ok(()); }
                let log = replica.log();
                let view = log.view()?;
                let mut request = hyper_raft::proto::message(msg.from, MessageType::MsgAppendResponse);
                request.from = self.my_id;
                request.term = msg.term;
                request.index = msg.index.max(msg.commit).max(view.last);
                request.reject = true;
                request.reject_hint = view.last;
                request.request_snapshot = view.last.max(view.hard_state.held_index).max(machine.applied.index).max(1);
                request.log_term = log.term(view.last).map_err(|e| anyhow::anyhow!("reading provisional WAL: {e:?}"))?;
                if self.out_tx.try_send(Outgoing { session: session.to_owned(), to_id: msg.from, to_name: from.to_owned(), bytes: request.encode_to_vec(), is_snapshot: false, snapshot_last: false }).is_ok() {
                    self.repair_requests.insert(session.to_owned(), (msg.from, msg.term, Instant::now()));
                }
            }
            MessageType::MsgSnapshot => {
                machine.check_repair(replica.log(), msg, self.my_id)?;
                save_atomic(&machine.state_file.with_extension("peer-repair"), &msg.encode_to_vec())?;
                for waiter in sg.open_waiters.drain(..) {
                    let _ = waiter.reply.send(Err(anyhow::anyhow!("session {session} was founded by {from}; read its committed session status")));
                }
                for (_, tx) in sg.commit_waiters.drain() { let _ = tx.send(Err(anyhow::anyhow!("session id belongs to another genesis"))); }
                release_admission(&self.admission, sg.pending_proposals.drain(..).map(|p| p.reserved_bytes).sum());
                release_admission(&self.admission, sg.credits.drain().map(|(_, charge)| charge).sum());
                sg.founding_epoch = None;
                self.reopen_attempts.remove(session);
                self.reopen_held.remove(session);
                self.reopen_fenced(session);
            }
            _ => {}
        }
        Ok(())
    }

    fn step_message(&mut self, from_node: String, session: String, mut msg: Message) {
        // Authenticate Raft sender id against the transport-verified `from_node` identity
        // so a peer cannot spoof another runner's Raft member id or leader identity.
        let expected_id = node_id(&from_node);
        if from_node.is_empty() || expected_id == self.my_id || msg.to != self.my_id || msg.from == 0 || msg.from != expected_id {
            tracing::warn!(%session, from = %from_node, msg_from = msg.from, expected = expected_id, "refused convo Raft message whose sender id disagreed with authenticated peer");
            return;
        }
        if msg.context.starts_with(super::custody::MARKER) {
            use super::custody::{Wire, Watch, voters};
            if msg.msg_type != MessageType::MsgHeartbeatResponse { return; }
            let Some(sg) = self.groups.get_mut(&session) else { return };
            let Some(replica) = self.arenas.get(sg.handle) else { return };
            let Some(frame) = Wire::read(&msg.context) else { return };
            let q = match frame { Wire::Check(q) | Wire::Answer { query: q, .. } => q };
            if msg.term != q.term || !sg.matches_process_query(replica, q) || !voters(replica.configuration()).any(|v| v == expected_id) { return; }
            match frame {
                Wire::Check(_) if replica.leader() == expected_id && sg.membership.shared.with(|l| l.observed_run(expected_id)).flatten() == Some(q.leader_run) && voters(replica.configuration()).any(|v| v == self.my_id) => {
                    if let Some(w) = &mut sg.process_watch && w.leader == expected_id && w.query.term == q.term {
                        if w.query.nonce > q.nonce { return; }
                        if w.query == q { w.answered = None; } else { **w = Watch { leader: expected_id, query: q, answered: None, serial: 0 }; }
                    } else { sg.process_watch = Some(Box::new(Watch { leader: expected_id, query: q, answered: None, serial: 0 })); }
                }
                Wire::Answer { witness_run, serial, lost, .. } if replica.is_leader() && expected_id != q.owner => {
                    if sg.membership.shared.with(|l| l.observed_run(expected_id)).flatten() != Some(witness_run) { return; }
                    let conf = replica.configuration();
                    let Some(r) = &mut sg.process_round else { return };
                    if r.query != q || !r.asked.contains(&expected_id) || r.voters != conf.voters || r.outgoing != conf.voters_outgoing { return; }
                    r.answer(conf, expected_id, witness_run, serial, lost, sg.membership.shared.now_ns());
                }
                _ => return,
            }
            self.scheduled.insert(session);
            return;
        }
        if msg.msg_type == MessageType::MsgHeartbeatResponse && msg.term == 0 && msg.context == b"KGI1" {
            if let Some(sg) = self.groups.get(&session)
                && let Some(replica) = self.arenas.get(sg.handle)
                && replica.is_leader() && replica.machine().published()
                && replica.peers().any(|p| p == expected_id) && let Some(g) = replica.machine().genesis.as_ref()
            {
                let mut m = hyper_raft::proto::message(expected_id, MessageType::MsgHeartbeatResponse);
                m.from = self.my_id;
                m.term = replica.term();
                m.context = b"KGS1".to_vec();
                m.context.extend_from_slice(&g.digest);
                let _ = self.out_tx.try_send(Outgoing { session, to_id: expected_id, to_name: from_node, bytes: m.encode_to_vec(), is_snapshot: false, snapshot_last: false });
            }
            return;
        }
        if msg.msg_type == MessageType::MsgHeartbeatResponse && msg.term == 0 && msg.context == b"KGP1" {
            if let Some(sg) = self.groups.get(&session)
                && let Some(replica) = self.arenas.get(sg.handle)
                && replica.is_leader() && replica.peers().any(|p| p == expected_id)
            {
                // An application repair answer only names the actual term. Neither
                // discovery frame enters a Raft core or generates group-wide traffic.
                let mut answer = hyper_raft::proto::message(expected_id, MessageType::MsgHeartbeatResponse);
                answer.from = self.my_id;
                answer.term = replica.term();
                answer.context = b"KGP2".to_vec();
                let _ = self.out_tx.try_send(Outgoing { session, to_id: expected_id, to_name: from_node, bytes: answer.encode_to_vec(), is_snapshot: false, snapshot_last: false });
            }
            return;
        }
        if msg.msg_type == MessageType::MsgHeartbeatResponse && msg.context == b"KGP2" {
            if self.recovering.contains_key(&session) { let _ = self.receive_repair(&session, &from_node, &msg); }
            return;
        }
        // Authenticated `KRT1` terminal retirement notice (one-way, never echoed by `TerminalGroup`)
        // or `KRTQ` live follower/learner retirement probe (answered by leader beat or `TerminalGroup`).
        if msg.msg_type == MessageType::MsgHeartbeatResponse
            && (is_krt1_context(&msg.context) || is_krtq_context(&msg.context))
        {
            let is_probe = is_krtq_context(&msg.context);
            if let Some(sg) = self.groups.get_mut(&session)
                && let Some(replica) = self.arenas.get_mut(sg.handle)
            {
                let conf = replica.configuration();
                let is_voter = conf.voters.contains(&expected_id);
                let is_member = is_voter || conf.learners.contains(&expected_id);
                let genesis_ok = match &replica.machine().genesis {
                    Some(g) => msg.context.len() == 36 && msg.context.get(4..) == Some(g.digest.as_slice()),
                    None => true,
                };
                if !is_member || msg.term < replica.term() || !genesis_ok {
                    return;
                }
                let is_leader = replica.is_leader();
                let close_idx = replica.machine().closed_at_index;
                if is_leader {
                    if let Some(c) = close_idx {
                        let target = if is_probe { replica.applied().index.max(c) } else { c };
                        if msg.commit >= target {
                            sg.retired_peers.insert(expected_id);
                        } else if is_probe {
                            // Live follower/learner probed before receiving commit advance: beat immediately.
                            let _ = replica.beat();
                        }
                        self.closed.insert(session.clone());
                    }
                } else if !is_probe && is_voter && msg.commit > 0 && close_idx.is_none_or(|idx| msg.commit >= idx) {
                    if close_idx.is_some_and(|idx| msg.commit >= idx) {
                        sg.retired_peers.insert(expected_id);
                    }
                    sg.retire_noticed = Some(sg.retire_noticed.map_or(
                        (msg.term, msg.commit),
                        |(prev_term, prev_commit)| (prev_term.max(msg.term), prev_commit.max(msg.commit)),
                    ));
                    // Insert unconditionally so even when `close_idx == None` (dropped commit
                    // heartbeat), `retire_closed_groups` actively probes for commit advance.
                    self.closed.insert(session.clone());
                }
                self.scheduled.insert(session);
            } else if is_probe
                && let Some(record) = self.wal_pool.terminal_get(&session).filter(|r| r.recognizes(expected_id))
            {
                // Raft Log Matching guarantees identical log prefix through `record.index` ONLY
                // when BOTH `msg.index == record.index` AND `msg.log_term == record.term`. Never
                // emit a synthetic commit `MsgHeartbeat` otherwise, and trigger terminal restore
                // whenever either index or term differs (e.g. a partitioned former leader holding
                // divergent uncommitted entries at the same or higher index with an older term).
                let log_matches_terminal = msg.index == record.index && msg.log_term == record.term;
                if record.can_serve_late
                    && !log_matches_terminal
                    && !record.members.contains(&expected_id)
                    && !self.forgotten_peers.contains(&expected_id)
                    && !self.unreachable_peers.contains(&expected_id)
                {
                    self.terminal_pending.insert(session.clone());
                }
                let verified_commit_hb = log_matches_terminal && msg.index > msg.commit && record.index > 0;
                self.send_terminal_retirement_notice(&session, expected_id, &from_node, msg.term, verified_commit_hb, &record);
            }
            return;
        }
        // Authenticated `KCL1` close-intent forward from a group member (voter or learner):
        // records a durable pending close before any failover claim can resurrect the session.
        if msg.msg_type == MessageType::MsgHeartbeatResponse
            && let Some((close_at, genesis_opt)) = parse_kcl1_context(&msg.context)
        {
            if let Some(sg) = self.groups.get_mut(&session)
                && let Some(replica) = self.arenas.get(sg.handle)
            {
                let conf = replica.configuration();
                let is_member = conf.voters.contains(&expected_id) || conf.learners.contains(&expected_id);
                let genesis_ok = match (&replica.machine().genesis, genesis_opt) {
                    (Some(g), Some(d)) => g.digest == d,
                    (Some(_), None) | (None, _) => true,
                };
                if !is_member || !genesis_ok {
                    return;
                }
                if replica.machine().closed_at_index.is_none() {
                    let first_pending = sg.pending_close.is_none();
                    self.wal_pool.record_pending_close(&session, close_at);
                    self.pending_closes
                        .entry(session.clone())
                        .and_modify(|prev| *prev = (*prev).min(close_at))
                        .or_insert(close_at);
                    sg.pending_close = Some(sg.pending_close.map_or(close_at, |p| p.min(close_at)));
                    if first_pending {
                        sg.close_forward_retry = None;
                        sg.close_forward_attempts = 0;
                        if let Some(store) = &self.store {
                            store.put(vec![Row::Closed { session: session.clone(), at: close_at }]);
                        }
                        self.dirty_sessions.insert(session.clone());
                        self.scheduled.insert(session);
                    }
                }
            } else if let Some(record) = self.wal_pool.terminal_get(&session).filter(|r| r.recognizes(expected_id)) {
                self.send_terminal_retirement_notice(&session, expected_id, &from_node, msg.term, false, &record);
            }
            return;
        }
        if self.executors.get(&expected_id) == Some(&false)
            && matches!(msg.msg_type, MessageType::MsgRequestVote | MessageType::MsgRequestPreVote)
        {
            if !self.groups.contains_key(&session)
                && let Some(record) = self.wal_pool.terminal_get(&session).filter(|r| r.recognizes(expected_id))
            {
                self.send_terminal_retirement_notice(&session, expected_id, &from_node, msg.term, false, &record);
            }
            return;
        }
        if msg.msg_type == MessageType::MsgTimeoutNow
            && self.groups.get(&session).is_none_or(|g| {
                self.arenas.get(g.handle).is_none_or(|r| r.configuration().voters.as_slice() != [self.my_id] && !g.membership.timed())
            })
        { return; }
        if !self.local_exec && matches!(msg.msg_type, MessageType::MsgTimeoutNow | MessageType::MsgRequestVoteResponse | MessageType::MsgRequestPreVoteResponse) { return; }
        if msg.msg_type == MessageType::MsgAppendResponse && !msg.held && !msg.reject {
            let key = (session.clone(), expected_id);
            if self.snapshot_acks.get(&key).is_some_and(|(idx, term, _)| msg.term == *term && msg.index >= *idx) { self.snapshot_acks.remove(&key); }
        }
        if let std::collections::btree_map::Entry::Vacant(entry) = self.peers.entry(expected_id) {
            entry.insert(from_node.clone());
            self.shared.lock().enrolled.insert(expected_id);
        }
        if self.unreachable_peers.contains(&expected_id) {
            self.handle(Input::RegisterPeers(vec![from_node.clone()]));
        }
        if !self.groups.contains_key(&session) {
            if self.admission.lock().closing {
                return;
            }
            if self.recovering.contains_key(&session) {
                if let Err(e) = self.receive_repair(&session, &from_node, &msg) { tracing::debug!(%session, %e, "session replica still needs a verified repair image"); }
                return;
            }
            if !self.peer_may_initiate(&session, &from_node, &msg) {
                // Reply with authenticated `KRT1` retired notice ONLY when this node holds a durable
                // `TerminalGroup` archive listing `expected_id` as a member — and never reply to
                // an already-retired peer's own final commit heartbeat (`commit >= record.index`).
                // Never emit a synthetic commit `MsgHeartbeat` here (only verified `KRTQ` probes
                // carrying matching `(index, log_term)` may advance a peer's commit safely).
                let terminal = self.wal_pool.terminal_get(&session);
                let already_terminal_hb = msg.msg_type == MessageType::MsgHeartbeat
                    && terminal.as_ref().is_some_and(|r| msg.commit >= r.index);
                if !already_terminal_hb
                    && let Some(record) = terminal.as_ref().filter(|r| r.recognizes(expected_id))
                {
                    let log_matches_terminal = msg.index == record.index && msg.log_term == record.term;
                    if record.can_serve_late
                        && !log_matches_terminal
                        && !record.members.contains(&expected_id)
                        && !self.forgotten_peers.contains(&expected_id)
                        && !self.unreachable_peers.contains(&expected_id)
                    {
                        self.terminal_pending.insert(session.clone());
                    }
                    self.send_terminal_retirement_notice(&session, expected_id, &from_node, msg.term, false, record);
                }
                tracing::warn!(%session, from = %from_node, msg_type = ?msg.msg_type, retired = terminal.is_some(), "refused unsolicited convo Raft group creation violating local custody");
                return;
            }
            {
                let n = self.names.read();
                if n.freezing || (n.required && n.pin.frozen && n.active.is_none() && n.pin.registrar.as_deref() == Some(&self.me) && !n.pin.pending.contains_key(&session)) {
                    tracing::debug!(%session, from = %from_node, "deferring peer convo Raft group creation while name registrar is freezing/frozen");
                    return;
                }
            }
            let conf = ConfState { voters: vec![expected_id], learners: vec![self.my_id], ..ConfState::default() };
            if let Err(e) = self.create_group(&session, conf, from_node.clone(), None) {
                tracing::error!(%session, from = %from_node, error = %format!("{e:#}"), "opening follower WAL group failed");
                return;
            }
        }
        if msg.context.len() == 36
            && msg.context.starts_with(b"KGS1")
            && self.groups.get(&session).is_some_and(|sg| {
                self.arenas.get(sg.handle).is_some_and(|r| r.machine().genesis.as_ref().is_some_and(|g| msg.context.get(4..) != Some(g.digest.as_slice())))
            })
        {
            if let Err(e) = self.reconcile_genesis(&session, &from_node, &msg) { tracing::debug!(%session, %e, "waiting for a certified session genesis"); }
            return;
        }
        let mut fenced = false;
        let mut stalled = false;
        if let Some(sg) = self.groups.get_mut(&session)
            && let Some(replica) = self.arenas.get_mut(sg.handle)
        {
            let machine = replica.machine();
            if msg.context.len() == 36 && msg.context.starts_with(b"KGX2") {
                if let Some(g) = &machine.genesis && machine.founding_index.is_some() && replica.is_leader()
                    && msg.msg_type == MessageType::MsgHeartbeatResponse && msg.term == replica.term()
                    && msg.context.get(4..) == Some(g.digest.as_slice()) && g.members.binary_search(&expected_id).is_ok()
                    && sg.rejected_witnesses.insert(expected_id) && sg.conflicting_names(replica)
                {
                    self.dirty_sessions.insert(session.clone());
                    // The refusal can have been sent before its winning name was
                    // sealed. Ask the voters which refused for the published root.
                    for &peer in &sg.rejected_witnesses {
                        if let Some(name) = self.peers.get(&peer) {
                            let mut q = hyper_raft::proto::message(peer, MessageType::MsgHeartbeatResponse);
                            q.from = self.my_id;
                            q.context = b"KGI1".to_vec();
                            let _ = self.out_tx.try_send(Outgoing { session: session.clone(), to_id: peer, to_name: name.clone(), bytes: q.encode_to_vec(), is_snapshot: false, snapshot_last: false });
                        }
                    }
                }
                return;
            }
            // A one-time voter can positively refuse an impossible candidate. Keep this
            // response outside Raft progress: it reports only the separate namespace vote.
            if msg.context.len() == 36 && msg.context.starts_with(b"KGR1") && matches!(msg.msg_type, MessageType::MsgHeartbeat | MessageType::MsgAppend)
                && machine.name_vote.is_some_and(|ours| msg.context.get(4..) != Some(ours.as_slice()))
            {
                // The winner's original publication beat can be lost while a rival
                // is partitioned. Answer its actual request with the sealed digest as
                // well as the refusal. Only a certified snapshot can replace its WAL.
                if let Some(g) = machine.genesis.as_ref()
                    && machine.published() && replica.is_leader() && replica.peers().any(|p| p == expected_id)
                {
                    let mut published = hyper_raft::proto::message(msg.from, MessageType::MsgHeartbeatResponse);
                    published.from = self.my_id;
                    published.term = replica.term();
                    published.context = Vec::with_capacity(4 + g.digest.len());
                    published.context.extend_from_slice(b"KGS1");
                    published.context.extend_from_slice(&g.digest);
                    let _ = self.out_tx.try_send(Outgoing { session: session.clone(), to_id: expected_id, to_name: from_node.clone(), bytes: published.encode_to_vec(), is_snapshot: false, snapshot_last: false });
                }
                let mut refusal = hyper_raft::proto::message(msg.from, MessageType::MsgHeartbeatResponse);
                refusal.from = self.my_id;
                refusal.term = msg.term;
                refusal.context = msg.context;
                if let Some(marker) = refusal.context.get_mut(..4) { marker.copy_from_slice(b"KGX2"); }
                let _ = self.out_tx.try_send(Outgoing { session: session.clone(), to_id: expected_id, to_name: from_node.clone(), bytes: refusal.encode_to_vec(), is_snapshot: false, snapshot_last: false });
                return;
            }
            let mut attested = machine.genesis.is_none();
            // Request and durable witness use different markers. An older peer echoing a
            // heartbeat challenge cannot accidentally vote for a genesis it has never applied.
            if msg.context.len() == 36 && (msg.context.starts_with(b"KGR1") || msg.context.starts_with(b"KGW2") || msg.context.starts_with(b"KGA2") || msg.context.starts_with(b"KGW1") || msg.context.starts_with(b"KGS1")) {
                if replica.machine().founded && replica.machine().genesis.is_none() { return; }
                if let Some(g) = &replica.machine().genesis {
                    if msg.context.get(4..) != Some(g.digest.as_slice()) { return; }
                    let witness = msg.context.starts_with(b"KGW2") || (!replica.machine().names.read().required && msg.context.starts_with(b"KGW1"));
                    attested = witness || msg.context.starts_with(b"KGA2");
                    if witness && !msg.reject && msg.commit >= g.index && msg.term == replica.term()
                        && matches!(msg.msg_type, MessageType::MsgAppendResponse | MessageType::MsgHeartbeatResponse)
                        && replica.machine().founding_index.is_some() && g.members.binary_search(&expected_id).is_ok()
                    {
                        sg.genesis_witnesses.insert(expected_id);
                    }
                }
                msg.context.clear();
            }
            // A new leader may never have compacted. Its storage returns
            // SnapshotTemporarilyUnavailable until an exact image is prepared.
            let conf = replica.configuration();
            if msg.msg_type == MessageType::MsgAppendResponse && msg.reject && msg.request_snapshot > 0
                && replica.is_leader() && msg.term == replica.term() && replica.applied().index >= msg.request_snapshot
                && (conf.learners.contains(&expected_id) || conf.voters.contains(&expected_id))
                && replica.machine().recovery_image.as_ref().is_none_or(|img| img.index < msg.request_snapshot)
                && sg.snapshot_free(replica)
            {
                stalled = true;
            }
            let before_role = (replica.term(), replica.leader(), replica.is_leader());
            // The core's commit field is the follower's WAL-durable frontier. Even if its
            // separate match index is only a held promise, the durable commit is exact.
            let peer_commit = (attested && replica.is_leader() && replica.term() == msg.term && !msg.reject
                && matches!(msg.msg_type, MessageType::MsgAppendResponse | MessageType::MsgHeartbeatResponse)
                && (replica.configuration().learners.contains(&expected_id) || replica.configuration().voters.contains(&expected_id)))
                .then_some((msg.term, msg.commit));
            match replica.step(msg) {
                Ok(()) => if let Some(frontier) = peer_commit {
                    sg.peer_commit = sg.peer_commit.max(frontier);
                    if replica.machine().founding_barrier == FoundingBarrier::VotingFleet && replica.configuration().voters.contains(&expected_id) {
                        let commit = sg.founding_voter_commits.entry(expected_id).or_default();
                        *commit = (*commit).max(frontier);
                    }
                },
                Err(ReplicaError::Fenced(cause)) => {
                    tracing::error!(%session, from = %from_node, %cause, "convo Raft replica fenced on step; reopening");
                    fenced = true;
                }
                Err(ReplicaError::Stalled) => {
                    crate::metrics::convo_raft().stalled_events.inc();
                    stalled = true;
                }
                Err(e) => {
                    tracing::debug!(%session, from = %from_node, "convo Raft step refused: {e:?}");
                }
            }
            if before_role != (replica.term(), replica.leader(), replica.is_leader()) {
                self.dirty_sessions.insert(session.clone());
            }
            // Do NOT overwrite `machine().leader_name` here before `drive_all`: if this
            // step just elected THIS node via `MsgRequestVoteResp`, `drive_all` needs the
            // previous `leader_name` intact to detect failover takeover and emit `Claimed`!
        }
        if fenced {
            self.reopen_fenced(&session);
        } else if stalled {
            self.spawn_snapshot_build(&session, 0, false);
        }
    }

    fn ensure_leader_group(&mut self, session: &str, epoch: u64, policy: Policy, encoded: Vec<PendingProposal>, bytes: usize, reply: Option<Sender<anyhow::Result<GroupStatus>>>) -> anyhow::Result<()> {
        let waiter = if let Some(reply) = reply {
            if let Err(reason) = reserve_admission(&self.admission, size_of::<OpenWaiter>()) {
                release_admission(&self.admission, bytes);
                let _ = reply.send(Err(anyhow::anyhow!(reason)));
                anyhow::bail!(reason);
            }
            Some(OpenWaiter { reply, admission: self.admission.clone() })
        } else { None };
        let existing = self.groups.contains_key(session);
        let result = (|| -> anyhow::Result<()> {
            anyhow::ensure!(self.local_exec && !self.witness, "this node has no session host");
            let already_founded = self.groups.get(session).is_some_and(|sg| {
                sg.founding_epoch.is_some() || self.arenas.get(sg.handle).is_some_and(|r| r.machine().founded)
            });
            if !already_founded {
                // The namespace can freeze while encoding a large opening operation.
                // Reject its obsolete basis before creating a slot or applying any rows.
                let first = encoded.first().context("founding proposal has no data")?;
                let n = self.names.read();
                if n.required {
                    anyhow::ensure!(!n.freezing || existing, "session name is freezing; retry");
                    let (genesis_members, genesis_charter) = decode_entry_basis(&first.whole)?;
                    let historic = n.active.as_ref().is_some_and(|c| c.reserved.contains(session));
                    if let Some(c) = &n.active && !historic {
                        anyhow::ensure!(genesis_charter == Some(c.digest) && genesis_members == c.voters, "the name charter changed while creating {session}; retry");
                    } else {
                        let registrar = n.pin.registrar.as_ref().context("authenticated name registrar unavailable")?;
                        anyhow::ensure!(genesis_charter.is_none() && genesis_members.as_slice() == [node_id(registrar)], "the name authority changed while creating {session}; retry against its original WAL");
                        anyhow::ensure!(!n.pin.frozen || existing, "session name is frozen; recover its original WAL and selected node");
                        if !n.pin.frozen && registrar == &self.me {
                            anyhow::ensure!(n.registrar_can_grant(session), "session name awaits verified pre-upgrade history; reconnect its original holder or recover its WAL");
                        }
                        if n.pin.frozen && registrar == &self.me {
                            let pending = n.pin.pending.get(session).context("historic session has no unfinished founding reservation; restore its original WAL")?;
                            anyhow::ensure!(pending.selected == self.me && pending.digest.is_none_or(|d| d == <[u8; 32]>::from(sha2::Sha256::digest(&first.whole))), "recover the exact original founding operation for {session}");
                        }
                    }
                }
            }
            if !existing {
                if encoded.iter().any(PendingProposal::needs_chunking) {
                    anyhow::ensure!(
                        self.peers.keys().all(|id| *id == self.my_id || self.unreachable_peers.contains(id) || self.v2_peers.contains(id) || self.v3_peers.contains(id)),
                        "a connected fleet member cannot receive the founding history for {session}"
                    );
                }
                anyhow::ensure!(!self.wal_pool.has_terminal(session), "session {session} is already closed");
                anyhow::ensure!(!self.store.as_ref().context("conversation store unavailable")?.raft_projection_frontier(session)?.is_some_and(|(index, _)| index != 0), "session {session} has prior committed history but no active WAL slot");
                let conf = ConfState { voters: vec![self.my_id], ..ConfState::default() };
                let mut connected = self.peers.keys().filter(|id| **id != self.my_id);
                let eligible = connected.clone().filter(|id| self.executors.get(id) == Some(&true) || self.witness_peers.contains(id)).count();
                let barrier = if policy.auto_failover && eligible.saturating_add(1) >= policy.voters() {
                    FoundingBarrier::VotingFleet
                } else if connected.next().is_some() { FoundingBarrier::RemoteCopy } else { FoundingBarrier::Local };
                self.create_group(session, conf, self.me.clone(), Some(barrier))?;
            }
            let sg = self.groups.get(session).context("missing session group after open")?;
            let replica = self.arenas.get(sg.handle).context("missing session replica after open")?;
            anyhow::ensure!(!sg.local_disk_slow, "selected node cannot confirm custody while its WAL is stalled");
            if existing {
                anyhow::ensure!(!sg.conflicting_names(replica), "conflicting starts for session {session} have incompatible durable name votes; inspect the session status or use another id");
                anyhow::ensure!(replica.machine().leader_name == self.me && (
                    (!replica.machine().founded && replica.configuration().voters.as_slice() == [self.my_id] && sg.founding_epoch.is_none_or(|claimed| claimed == epoch)) ||
                    (replica.is_leader() && replica.machine().owner_term == replica.term() && replica.machine().founded && replica.machine().epoch == epoch && sg.pending_claim.is_none())
                ), "session {session} already records selected node {}; inspect its committed session status", replica.machine().leader_name);
            }
            Ok(())
        })();
        if let Err(err) = result {
            release_admission(&self.admission, bytes);
            if let Some(waiter) = waiter { let _ = waiter.reply.send(Err(anyhow::anyhow!("{err:#}"))); }
            return Err(err);
        }
        let sg = self.groups.get_mut(session).context("session lost during open")?;
        let founded = self.arenas.get(sg.handle).is_some_and(|r| r.machine().founded);
        if founded || sg.founding_epoch.is_some() {
            release_admission(&self.admission, bytes);
        } else {
            sg.founding_epoch = Some(epoch);
            sg.pending_proposals.extend(encoded);
        }
        if let Some(waiter) = waiter { sg.open_waiters.push(waiter); }
        Ok(())
    }

    fn create_group(&mut self, session: &str, conf: ConfState, default_leader: String, founding: Option<FoundingBarrier>) -> anyhow::Result<()> {
        // Release `names.read()` before any disk I/O: `NameChange::Freeze` sets `n.freezing = true`
        // and then drains every shard thread via `Input::CollectUnfounded`, so any `create_group`
        // already executing on this shard thread finishes committing its slot before `CollectUnfounded`
        // runs on this shard, and any subsequent `create_group` sees `n.freezing == true`.
        let names_required = {
            let names_guard = self.names.read();
            anyhow::ensure!(!names_guard.freezing, "session name is freezing; retry");
            names_guard.required
        };
        anyhow::ensure!(!self.archive_path(session).try_exists()?, "session {session} is already closed or its archive needs recovery");
        anyhow::ensure!(!self.wal_pool.has_slot(session), "session {session} already has a durable WAL slot awaiting recovery");
        let (slot, group_store) = self.wal_pool.claim_new_group(session)?;
        let built = (|| -> anyhow::Result<(SessionReplica, u64, BTreeSet<u64>, Vec<u8>)> {
            let depth = group_store.depth();
            let state_file = self.state_path(slot.gid);
            // Pass `founding` directly and defer initial checkpoint persistence so slot + initial
            // checkpoint (with `founding_barrier`) commit atomically in ONE `meta.db` transaction.
            let machine = ConvoMachine::open_with_required(
                session.to_owned(),
                slot.gid,
                self.wal_pool.meta(),
                self.names.clone(),
                names_required,
                self.my_id,
                Some((default_leader, conf)),
                founding,
                false,
                self.store.clone(),
                state_file,
                self.witness,
            )?;
            let initial_checkpoint = machine.encode_checkpoint().map_err(|e| anyhow::anyhow!("{e}"))?;
            let mut replica = Replica::open(&raft_settings_with_witness(self.my_id, depth, self.witness)?, group_store, machine, Bytes::new(u64::try_from(crate::memory::room::share()).unwrap_or(u64::MAX)))
                .map_err(|e| anyhow::anyhow!("opening WAL Raft group for {session}: {e:?}"))?;
            Self::sync_peer_witnesses(&mut replica, &self.witness_peers);
            let compacted = replica.log().bounds().map_or(0, |(base, _)| base.index);
            let wanted_learners = if founding.is_some() {
                anyhow::ensure!(self.local_exec && replica.configuration().voters.as_slice() == [self.my_id], "selected founder must be its group's executable sole voter");
                replica.campaign()?;
                self.peers
                    .keys()
                    .copied()
                    .filter(|id| *id != self.my_id && !self.forgotten_peers.contains(id))
                    .collect()
            } else {
                BTreeSet::new()
            };
            Ok((replica, compacted, wanted_learners, initial_checkpoint))
        })();
        let (replica, compacted, wanted_learners, initial_checkpoint) = match built {
            Ok(v) => v,
            Err(e) => {
                self.wal_pool.release_claim(slot.shard);
                return Err(e);
            }
        };
        if let Err(e) = self.wal_pool.commit_new_group(session, slot, &initial_checkpoint) {
            drop(replica);
            self.wal_pool.release_claim(slot.shard);
            return Err(e);
        }
        let handed_over = replica.handed_over();
        let reopened_closed = replica.machine().closed_at_index.is_some();
        let restored_removed = replica.machine().removed_members.clone();
        let handle = match self.arenas.insert(session.to_owned(), replica) {
            Ok(h) => h,
            Err(e) => {
                self.wal_pool.release_claim(slot.shard);
                return Err(e);
            }
        };
        if reopened_closed {
            self.closed.insert(session.to_owned());
        }
        self.dirty_sessions.insert(session.to_owned());
        self.scheduled.insert(session.to_owned());
        self.groups.insert(
            session.to_owned(),
            SessionGroup {
                handle,
                membership: super::liveness::Membership::new(self.liveness.clone(), slot.gid, None, self.local_exec),
                indexed_membership: 0,
                local_disk_slow: false,
                handed_over,
                more: false,
                deferred_wake: false,
                before_drive: None,
                process_round: None,
                process_watch: None,
                reaffirm_term: None,
                abandon_term: None,
                cancelled_leadership_transfers: BTreeSet::new(),
                held_owner: None,
                lost_owner: None,
                deadline: None,
                rejected_witnesses: BTreeSet::new(),
                genesis_witnesses: BTreeSet::new(),
                sealing_term: None,
                founding_epoch: None,
                publication_term: None,
                blocked_proof: 0,
                sent_proof: None,
                peer_commit: (0, 0),
                founding_voter_commits: BTreeMap::new(),
                applied_waiters: VecDeque::new(),
                bookkeeping_term: 0,
                v2_suffix: false,
                v3_suffix: false,
                wanted_learners,
                removed_members: restored_removed,
                changing: None,
                quorum_guard: super::liveness::default_quorum_guard(),
                eviction_retry_ns: None,
                pending_proposals: VecDeque::new(),
                credits: HashMap::new(),
                commit_waiters: HashMap::new(),
                pending_claim: None,
                open_waiters: Vec::new(),
                snapshot_building: false,
                snapshot_pinning: false,
                snapshot_failures: 0,
                snapshot_held: None,
                was_leader: false,
                reopened_at_index: None,
                #[cfg(test)]
                compact_waiters: Vec::new(),
                needs_restart_campaign: false,
                needs_terminal_campaign: false,
                retire_noticed: None,
                retired_peers: BTreeSet::new(),
                retire_beat_sent: false,
                retire_retry: None,
                retire_probe_attempts: 0,
                pending_close: self.pending_closes.get(session).copied(),
                close_proposed_term: None,
                close_forward_retry: None,
                close_forward_attempts: 0,
                compacted,
                compacting: false,
                writes_out: 0,
            },
        );
        self.link_group(session, true)?;
        if self.pending_closes.contains_key(session) {
            self.scheduled.insert(session.to_owned());
        }
        Ok(())
    }

    fn next_deadline(&self) -> Option<Instant> {
        if !self.terminal_pending.is_empty() || !self.scheduled.is_empty() || !self.woken_slots.is_empty() || self.arenas.has_work() {
            return Some(Instant::now());
        }
        self.deadlines.first().map(|d| d.0).into_iter()
            .chain(self.terminal_retry.values().map(|(_, at)| *at))
            .chain(self.snapshot_acks.values().map(|(_, _, due)| *due)).min()
    }

    fn on_deadline(&mut self) {
        let now = Instant::now();
        let clock = self.liveness.now_ns();
        while self.deadlines.first().is_some_and(|d| d.0 <= now) {
            let Some((at, id)) = self.deadlines.pop_first() else { break; };
            if let Some(sg) = self.groups.get_mut(&id) && sg.deadline == Some(at) {
                sg.deadline = None;
                if sg.retire_retry.is_some_and(|t| t <= clock) {
                    self.closed.insert(id.clone());
                }
                self.scheduled.insert(id);
            }
        }
        self.terminal_pending.extend(self.terminal_retry.iter().filter(|(_, (_, at))| now >= *at).map(|(s, _)| s.clone()));
        self.snapshot_acks.retain(|(session, peer), (_, term, due)| {
            let Some(sg) = self.groups.get(session) else { return false; };
            let Some(replica) = self.arenas.get_mut(sg.handle) else { return false; };
            if replica.term() != *term || !replica.is_leader() { return false; }
            if now < *due { return true; }
            let _ = replica.report_snapshot(*peer, false);
            self.scheduled.insert(session.clone());
            false
        });
    }

    fn next_group_wake(&mut self, session: &str) {
        let Some(sg) = self.groups.get_mut(session) else { return };
        let Some(replica) = self.arenas.get(sg.handle) else { return };
        let now = Instant::now();
        let clock = self.liveness.now_ns();
        let due = (!sg.snapshot_pinning && replica.fenced().is_none()).then(|| replica.deadline()).flatten().and_then(|at| now.checked_add(Duration::from_nanos(at.saturating_sub(clock))))
            .into_iter()
            .chain(sg.process_round.as_ref().filter(|_| !sg.snapshot_pinning && replica.fenced().is_none()).and_then(|r| r.retry).and_then(|t| now.checked_add(Duration::from_nanos(t.saturating_sub(clock)))))
            .chain(sg.retire_retry.filter(|_| replica.fenced().is_none()).and_then(|t| now.checked_add(Duration::from_nanos(t.saturating_sub(clock)))))
            .chain(sg.close_forward_retry.filter(|_| replica.fenced().is_none()).and_then(|t| now.checked_add(Duration::from_nanos(t.saturating_sub(clock)))))
            .chain(sg.eviction_retry_ns.filter(|_| replica.fenced().is_none()).and_then(|t| now.checked_add(Duration::from_nanos(t.saturating_sub(clock)))))
            .chain(changing_wake_deadline(sg.changing.as_ref(), sg.membership.election()).filter(|_| replica.fenced().is_none() && replica.is_leader()).map(|t| t.max(now))).min();
        if due == sg.deadline { return; }
        if let Some(old) = sg.deadline.take() { self.deadlines.remove(&(old, session.to_owned())); }
        if let Some(at) = due { self.deadlines.insert((at, session.to_owned())); sg.deadline = Some(at); }
    }

    fn link_group(&mut self, session: &str, force: bool) -> anyhow::Result<()> {
        let Some(sg) = self.groups.get_mut(session) else { return Ok(()); };
        let Some(replica) = self.arenas.get_mut(sg.handle) else { return Ok(()); };
        sg.membership.reconcile(replica, force)?;
        if force {
            sg.local_disk_slow = self.liveness.with(|l| l.own_disk_slow()) == Some(true);
            let owner = node_id(&replica.machine().leader_name);
            if owner != self.my_id {
                let process_lost = self.liveness.with(|l| l.stopped(owner) || l.trust(owner) == Some(hyper_timing::Trust::Suspected)) == Some(true);
                sg.lost_owner = process_lost.then_some(owner);
                if process_lost { sg.held_owner = None; }
                else if replica.disk_is_slow(owner) { sg.held_owner = Some(owner); }
            }
        }
        if sg.indexed_membership != sg.membership.revision {
            Self::sync_peer_witnesses(replica, &self.witness_peers);
            sg.indexed_membership = sg.membership.revision;
            self.by_peer.retain(|peer, ids| {
                if !sg.membership.peers.iter().any(|p| p.1 == *peer) { ids.remove(session); }
                !ids.is_empty()
            });
            for &(_, id) in &sg.membership.peers { self.by_peer.entry(id).or_default().insert(session.to_owned()); }
        } else if force {
            Self::sync_peer_witnesses(replica, &self.witness_peers);
        }
        Ok(())
    }

    fn unlink_group(&mut self, session: &str) {
        if let Some(sg) = self.groups.get(session) {
            if let Some(at) = sg.deadline { self.deadlines.remove(&(at, session.to_owned())); }
            for &(_, peer) in &sg.membership.peers {
                if let Some(set) = self.by_peer.get_mut(&peer) { set.remove(session); if set.is_empty() { self.by_peer.remove(&peer); } }
            }
        }
    }

    /// Every snapshot outstanding to `peer`, failed: it became unreachable, or was suspected, stopped or restarted, so
    /// no acknowledgement of what was sent it is waited for. Its group sends one again as its core asks.
    fn snapshots_lost_to(&mut self, peer: u64) {
        let lost: Vec<String> = self.snapshot_acks.keys().filter(|(_, to)| *to == peer).map(|(session, _)| session.clone()).collect();
        for session in lost {
            self.snapshot_acks.remove(&(session.clone(), peer));
            if let Some(sg) = self.groups.get(&session)
                && let Some(replica) = self.arenas.get_mut(sg.handle)
            {
                if let Err(ReplicaError::Fenced(_)) = replica.report_snapshot(peer, false) {
                    self.reopen_fenced(&session);
                    continue;
                }
                self.scheduled.insert(session);
            }
        }
    }

    /// The retransmission timeout of the path to `peer`: RFC 6298's `SRTT + max(G, 4·RTTVAR)` over the round trips the
    /// node's liveness stream measured to it (`ExchangeRtt::tail_ns`, RFC 9002 §5.3's estimate), plus the node's mean
    /// flush, as an answer leaves only once what it answers is durable; [`RTO_UNMEASURED`] before any is measured.
    fn path_rto(&self, peer: u64) -> Duration {
        liveness_path_rto(&self.liveness, peer)
    }

    /// A repair request to `peer` in `term`, sent at `sent`, still outstanding: not answered (reopening clears it), its
    /// term current (the key holds it), its peer not suspected, stopped or restarted since (`node_evidence` clears
    /// those), and younger than the path's measured retransmission timeout, past which one lost on a live peer is asked
    /// again on that peer's next message. No timer: it's judged as the next message comes.
    fn repair_outstanding(&self, session: &str, peer: u64, term: u64) -> bool {
        self.repair_requests.get(session).is_some_and(|(asked, at, sent)| *asked == peer && *at == term && sent.elapsed() < self.path_rto(peer))
    }

    fn node_evidence(&mut self, event: crate::liveness::Event) {
        use crate::liveness::Event;
        // A peer suspected, stopped or restarted: what was asked of it, or was on its way from it, is no longer waited
        // for, so the next message asks again and a partial message of its run goes.
        if let Event::Change(c) = &event
            && matches!(c, hyper_liveness::Change::Suspected(_) | hyper_liveness::Change::Stopped { .. } | hyper_liveness::Change::Restarted { .. })
        {
            let peer = c.peer();
            self.repair_requests.retain(|_, (asked, _, _)| *asked != peer);
            if !matches!(c, hyper_liveness::Change::Suspected(_)) {
                self.wire_joiner.forget_prefix(&format!("{peer}:"));
            }
            self.snapshots_lost_to(peer);
        }
        if let Event::Change(c) = &event {
            let peer = c.peer();
            self.scheduled.extend(self.transfers.iter().filter(|(_, (target, _))| *target == peer).map(|(id, _)| id.clone()));
            self.scheduled.extend(self.groups.iter().filter(|(_, sg)| sg.waits()).map(|(id, _)| id.clone()));
            if matches!(c, hyper_liveness::Change::Trusted { .. } | hyper_liveness::Change::Restarted { .. }) {
                self.release_reopens();
                let mut sh = self.shared.lock();
                sh.peer_gen = sh.peer_gen.saturating_add(1);
                sh.changed.notify();
            }
        }
        if matches!(event, Event::LocalDisk) {
            for sg in self.groups.values_mut() { sg.snapshot_held = None; }
            self.release_reopens();
        }
        if let Event::Timing(peer) = event {
            for id in self.by_peer.get(&peer).into_iter().flatten() {
                let Some(sg) = self.groups.get_mut(id) else { continue };
                let Some(replica) = self.arenas.get_mut(sg.handle) else { continue };
                let previous = sg.membership.election();
                if let Err(e) = sg.membership.measure(replica) {
                    tracing::debug!(session = %id, %e, "waiting for measured session timing");
                }
                // The first measurement can release an unarmed election or retry.
                // Recalibration leaves ordinary idle groups parked.
                let next = sg.membership.election();
                if let Some(span) = next {
                    sg.quorum_guard
                        .limiter_mut()
                        .set_window(span.saturating_mul(super::liveness::EVICTION_WINDOW_MULTIPLIER));
                }
                if sg.membership.has_pending_health() {
                    let changes = sg.membership.poll_group_health(replica);
                    if !changes.is_empty() {
                        self.dirty_sessions.insert(id.clone());
                    }
                }
                if (previous != next && (previous.is_none() || next.is_none() || sg.changing.is_some()))
                    || (sg.needs_terminal_campaign && next.is_some())
                {
                    self.scheduled.insert(id.clone());
                }
            }
            return;
        }
        let peer = match event {
            Event::Change(c) => Some(c.peer()),
            _ => None,
        };
        let ids: Vec<_> = match peer {
            Some(p) => self.by_peer.get(&p).into_iter().flatten().cloned().collect(),
            None => self.groups.keys().cloned().collect(),
        };
        for id in ids {
            if matches!(event, Event::Ready)
                && let Err(e) = self.link_group(&id, true)
            {
                tracing::warn!(session = %id, %e, "unable to attach session to node liveness");
                continue;
            }
            let Some(sg) = self.groups.get_mut(&id) else { continue };
            let Some(replica) = self.arenas.get_mut(sg.handle) else { continue };
            let owner = node_id(&replica.machine().leader_name);
            match event {
                Event::Change(c) => {
                    if matches!(c, hyper_liveness::Change::Stopped { .. } | hyper_liveness::Change::Restarted { .. } | hyper_liveness::Change::Suspected(_))
                        && sg.process_round.as_ref().is_some_and(|r| r.answers.contains_key(&c.peer())) { sg.process_round = None; }
                    if let Err(e) = sg.membership.belief(replica, c) {
                        tracing::warn!(session = %id, %e, "session refused detector verdict");
                    }
                    if c.peer() == owner {
                        match c {
                            hyper_liveness::Change::Suspected(_)
                            | hyper_liveness::Change::Stopped { .. }
                            | hyper_liveness::Change::Restarted { .. } => {
                                sg.lost_owner = Some(owner);
                                sg.held_owner = None;
                            }
                            hyper_liveness::Change::Trusted { .. } => sg.lost_owner = None,
                            hyper_liveness::Change::DiskSlow { .. } if sg.lost_owner != Some(owner) => sg.held_owner = Some(owner),
                            _ => {}
                        }
                    }
                }
                Event::Timing(_) => continue,
                Event::LocalDisk => {
                    sg.local_disk_slow = self.liveness.with(|l| l.own_disk_slow()) == Some(true);
                    if sg.local_disk_slow
                        && owner == self.my_id
                        && replica.is_leader()
                        && replica.machine().owner_term == replica.term()
                    {
                        sg.held_owner = Some(owner);
                    }
                }
                Event::Ready => {}
            }
            if sg.held_owner == Some(owner) && owner == self.my_id && !replica.is_leader() && !sg.has_process_quorum(replica, self.my_id) {
                sg.held_owner = None;
            }
            self.dirty_sessions.insert(id.clone());
            self.scheduled.insert(id);
        }
    }

    fn now_ns(&self) -> u64 { self.liveness.now_ns() }

    #[allow(clippy::too_many_arguments)]
    fn run_drr_turns(
        &mut self,
        now: u64,
        output: &mut Output<ApplyReceipt>,
        turn_items: &mut Vec<DrivenItem>,
        touched: &mut HashSet<String>,
        fenced_sessions: &mut Vec<String>,
        snapshot_requests: &mut Vec<(String, u64)>,
        failovers: &mut Vec<FailoverEvent>,
        snap_bundles: &mut Vec<SnapshotJob>,
        failed_snapshots: &mut Vec<(String, u64)>,
    ) {
        for _ in 0..DRIVE_STEPS_MAX {
            if !self.arenas.has_work() {
                break;
            }
            turn_items.clear();
            self.arenas.turn(now, output, |session, outcome, out| {
                turn_items.push(DrivenItem {
                    session,
                    outcome,
                    messages: std::mem::take(&mut out.messages),
                    answers: std::mem::take(&mut out.answers),
                });
            });
            for mut item in turn_items.drain(..) {
                touched.insert(item.session.clone());
                let Some(sg) = self.groups.get_mut(&item.session) else { continue };
                let handle = sg.handle;
                let Some(replica) = self.arenas.get_mut(handle) else { continue };
                match item.outcome {
                    Ok(driven) => {
                        sg.more = driven.more;
                        #[cfg(test)]
                        if driven.flushed.is_some() {
                            self.durable_writes_delta = self.durable_writes_delta.wrapping_add(1);
                        }
                        let prior = replica.machine();
                        if replica.handed_over() != sg.handed_over
                            && replica.is_leader()
                            && prior.owner_term == replica.term()
                            && node_id(&prior.leader_name) == replica.id()
                        {
                            // Per-log disk patience can expire before the node's next poll. Remember
                            // the incumbent before publishing the new log leader on an arriving vote.
                            sg.held_owner = Some(replica.id());
                        }
                        sg.handed_over = replica.handed_over();
                        sg.membership.io(&driven);
                        if let Err(error) = sg.membership.reconcile(replica, false) {
                            tracing::warn!(session = %item.session, %error, "applying session detector membership failed");
                        }
                        sg.writes_out = driven.out;
                        let _chunks = emit_raft_messages(
                            &item.session,
                            replica,
                            item.messages,
                            &self.peers,
                            &self.unreachable_peers,
                            &self.v2_peers,
                            &self.v3_peers,
                            self.local_exec,
                            &self.out_tx,
                            snap_bundles,
                            failed_snapshots,
                            &mut self.next_wire_id,
                        );
                        #[cfg(test)]
                        {
                            self.wire_chunks_delta = self.wire_chunks_delta.saturating_add(_chunks);
                        }
                        settle_committed_tags(&item.session, sg, replica, &mut item.answers, failovers, &self.admission);
                        // In quiet groups there may be no core response after the vote record or the
                        // commit itself is flushed. Send the proof once when it becomes available.
                        let machine = replica.machine();
                        let leader = replica.leader();
                        let durable = replica.durable_commit();
                        if leader != 0
                            && !replica.is_leader()
                            && (machine.founding_index.is_some() || replica.configuration().voters.len() == 1)
                            && let Some(g) = machine.genesis.as_ref()
                            && durable >= g.index
                            && machine.durable.index >= g.index
                            && machine.may_publish(g)
                            && let Some(to) = self.peers.get(&leader)
                        {
                            let witness = machine.name_vote == Some(g.digest);
                            let point = (leader, replica.term(), durable, witness);
                            if sg.sent_proof != Some(point) {
                                let mut ack = hyper_raft::proto::message(leader, MessageType::MsgHeartbeatResponse);
                                ack.from = replica.id();
                                ack.term = replica.term();
                                ack.commit = durable;
                                ack.context = Vec::with_capacity(36);
                                ack.context.extend_from_slice(if witness { b"KGW2" } else { b"KGA2" });
                                ack.context.extend_from_slice(&g.digest);
                                match self.out_tx.try_send(Outgoing {
                                    session: item.session.clone(),
                                    to_id: leader,
                                    to_name: to.clone(),
                                    bytes: ack.encode_to_vec(),
                                    is_snapshot: false,
                                    snapshot_last: false,
                                }) {
                                    Ok(()) => sg.sent_proof = Some(point),
                                    Err(e) => {
                                        use crate::memory::queue::Weigh;
                                        sg.blocked_proof = e.into_inner().weight();
                                    }
                                }
                            }
                        }
                        // The final append can leave before the seal applies. Announce its digest
                        // once per leader term so a rival provisional founder can request its image.
                        if replica.is_leader() && replica.machine().published() && sg.publication_term != Some(replica.term()) {
                            sg.publication_term = Some(replica.term());
                            match replica.beat() {
                                Ok(()) => self.arenas.schedule(handle),
                                Err(ReplicaError::Fenced(cause)) => {
                                    tracing::error!(session = %item.session, %cause, "conversation Raft replica fenced on publication beat");
                                    fenced_sessions.push(item.session);
                                }
                                Err(_) => {}
                            }
                        }
                    }
                    Err(ReplicaError::Fenced(cause)) => {
                        sg.more = false;
                        settle_committed_tags(&item.session, sg, replica, &mut item.answers, failovers, &self.admission);
                        tracing::error!(session = %item.session, %cause, "conversation Raft replica fenced during drive; scheduling reopen");
                        fenced_sessions.push(item.session);
                    }
                    Err(ReplicaError::Stalled) => {
                        sg.more = false;
                        settle_committed_tags(&item.session, sg, replica, &mut item.answers, failovers, &self.admission);
                        crate::metrics::convo_raft().stalled_events.inc();
                        if !sg.snapshot_building && sg.snapshot_free(replica) {
                            snapshot_requests.push((item.session, 0));
                        }
                    }
                    Err(e) => {
                        sg.more = false;
                        settle_committed_tags(&item.session, sg, replica, &mut item.answers, failovers, &self.admission);
                        tracing::warn!(session = %item.session, error = %e, "conversation Raft drive stopped");
                    }
                }
            }
        }
    }

    fn drive_all(&mut self) {
        let now = self.now_ns();
        let mut snap_bundles = Vec::new();
        let mut failed_snapshots: Vec<(String, u64)> = Vec::new();
        let mut finished_transfers = Vec::new();
        let mut fenced_sessions = Vec::new();
        let mut cleared_backoff = Vec::new();
        let mut snapshot_requests: Vec<(String, u64)> = Vec::new();
        let mut failovers: Vec<FailoverEvent> = Vec::new();
        let mut output: Output<ApplyReceipt> = Output::default();
        let mut turn_items: Vec<DrivenItem> = Vec::new();
        let mut touched: HashSet<String> = HashSet::new();

        // Snapshot observed baselines for any replica already queued from a previous `more` turn.
        for (session, sg) in &mut self.groups {
            if sg.more && sg.before_drive.is_none()
                && let Some(replica) = self.arenas.get(sg.handle)
            {
                let conf = replica.configuration();
                sg.before_drive = Some(ObservedBefore {
                    applied: replica.applied().index,
                    term: replica.term(),
                    leader: replica.leader(),
                    epoch: replica.machine().epoch,
                    owned_before: replica.machine().founded && replica.machine().leader_name == self.me,
                    voters_len: conf.voters.len(),
                    learners_len: conf.learners.len(),
                });
                sg.blocked_proof = 0;
                touched.insert(session.clone());
            }
        }

        // Enqueue woken WAL slots into `ShardArenas` while pausing groups whose snapshot pin is in flight.
        for (bank, slot) in std::mem::take(&mut self.woken_slots) {
            let Some(session) = self.arenas.clear_wake_pending(bank, slot).map(str::to_owned) else { continue };
            let Some(sg) = self.groups.get_mut(&session) else { continue };
            if sg.snapshot_pinning {
                sg.deferred_wake = true;
                continue;
            }
            let handle = sg.handle;
            let Some(replica) = self.arenas.get_mut(handle) else { continue };
            if replica.fenced().is_some() || replica.machine_mut().record_name_vote().is_err() {
                fenced_sessions.push(session);
                continue;
            }
            if sg.before_drive.is_none() {
                let conf = replica.configuration();
                sg.before_drive = Some(ObservedBefore {
                    applied: replica.applied().index,
                    term: replica.term(),
                    leader: replica.leader(),
                    epoch: replica.machine().epoch,
                    owned_before: replica.machine().founded && replica.machine().leader_name == self.me,
                    voters_len: conf.voters.len(),
                    learners_len: conf.learners.len(),
                });
            }
            sg.blocked_proof = 0;
            touched.insert(session);
            self.arenas.woken(bank, slot);
        }

        let mut scheduled = std::mem::take(&mut self.scheduled);
        for session in &scheduled {
            let Some(sg) = self.groups.get_mut(session) else { continue };
            sg.blocked_proof = 0;
            // Pause this group's applies only until the read transaction has pinned its view.
            if sg.snapshot_pinning {
                sg.deferred_wake = true;
                continue;
            }
            let handle = sg.handle;
            let Some(replica) = self.arenas.get_mut(handle) else { continue };
            // A fenced replica is reopened, or held after a failed reopen (`reopen_fenced`).
            if replica.fenced().is_some() || replica.machine_mut().record_name_vote().is_err() {
                fenced_sessions.push(session.clone());
                continue;
            }
            if sg.before_drive.is_none() {
                let conf = replica.configuration();
                sg.before_drive = Some(ObservedBefore {
                    applied: replica.applied().index,
                    term: replica.term(),
                    leader: replica.leader(),
                    epoch: replica.machine().epoch,
                    owned_before: replica.machine().founded && replica.machine().leader_name == self.me,
                    voters_len: conf.voters.len(),
                    learners_len: conf.learners.len(),
                });
            }
            touched.insert(session.clone());
            self.arenas.schedule(handle);
        }

        // Phase 1: Fair DRR turns via `hyper_durable::Owner::turn`.
        self.run_drr_turns(
            now,
            &mut output,
            &mut turn_items,
            &mut touched,
            &mut fenced_sessions,
            &mut snapshot_requests,
            &mut failovers,
            &mut snap_bundles,
            &mut failed_snapshots,
        );

        let fenced_set: HashSet<String> = fenced_sessions.iter().cloned().collect();
        let mut follow_up_handles: Vec<ArenaHandle> = Vec::new();
        let touched_list: Vec<String> = touched.iter().cloned().collect();

        // Phase 2: Post-turn state transitions, proposals, membership reconciliation, failover & transfers.
        for session in &touched_list {
            if fenced_set.contains(session) {
                continue;
            }
            let Some(sg_ref) = self.groups.get(session) else { continue };
            if sg_ref.snapshot_pinning {
                continue;
            }
            let handle = sg_ref.handle;
            let Some(replica_ref) = self.arenas.get(handle) else { continue };
            if replica_ref.fenced().is_some() {
                fenced_sessions.push(session.clone());
                continue;
            }
            let all_v3_initial = self.group_all_v3(sg_ref, replica_ref);
            let Some(sg) = self.groups.get_mut(session) else { continue };
            let Some(replica) = self.arenas.get_mut(handle) else { continue };
            let before = sg.before_drive.unwrap_or_else(|| {
                let conf = replica.configuration();
                ObservedBefore {
                    applied: replica.applied().index,
                    term: replica.term(),
                    leader: replica.leader(),
                    epoch: replica.machine().epoch,
                    owned_before: replica.machine().founded && replica.machine().leader_name == self.me,
                    voters_len: conf.voters.len(),
                    learners_len: conf.learners.len(),
                }
            });

            // Clear reopen backoff once a reopened replica commits new entries cleanly.
            if sg.reopened_at_index.is_some_and(|idx| replica.applied().index > idx) {
                sg.reopened_at_index = None;
                cleared_backoff.push(session.clone());
            }
            let mut mutated = false;
            // Only campaign a reopened group AFTER committed WAL entries finish replaying so
            // any committed leadership transfer / conf change in `segments/wal-*.seg` is honored.
            if sg.needs_restart_campaign && sg.writes_out == 0 {
                sg.needs_restart_campaign = false;
                if self.local_exec
                    && !replica.is_leader()
                    && replica.configuration().voters.as_slice() == [self.my_id]
                {
                    let _ = replica.campaign();
                    mutated = true;
                }
            }
            // F-02: A closed multi-voter group restored from its compact terminal archive to catch
            // up a returning/late member may attach fresh liveness pairs (`!membership.timed()`).
            // Keep `needs_terminal_campaign` armed (without blocking `flush()`) until liveness
            // timing arrives, then immediately campaign if no leader has emerged yet.
            if sg.needs_terminal_campaign && sg.writes_out == 0 {
                let has_reachable_target = sg
                    .wanted_learners
                    .iter()
                    .any(|id| !self.unreachable_peers.contains(id) && !self.forgotten_peers.contains(id));
                if replica.is_leader()
                    || replica.leader() != 0
                    || replica.machine().closed_at_index.is_none()
                    || !has_reachable_target
                    || !self.local_exec
                    || !replica.configuration().voters.contains(&self.my_id)
                {
                    sg.needs_terminal_campaign = false;
                } else if sg.membership.timed() {
                    sg.needs_terminal_campaign = false;
                    let _ = replica.campaign();
                    mutated = true;
                }
            }
            // Automatic failover ownership takeover (commit-before-claim!) & stale-leader fencing.
            let lid = replica.leader();
            let term = replica.term();
            if replica.machine().owner_term == term && replica.machine().epoch != before.epoch {
                sg.held_owner = None;
                sg.lost_owner = None;
            }
            if sg.bookkeeping_term != term {
                sg.bookkeeping_term = term;
                sg.credits.retain(|tag, bytes| {
                    if tag.term == term { return true; }
                    release_admission(&self.admission, *bytes);
                    false
                });
                sg.commit_waiters.retain(|tag, tx| {
                    if tag.term == term { return true; }
                    let _ = tx.send(Err(anyhow::anyhow!("leadership term changed before confirming {session}")));
                    false
                });
                sg.pending_proposals.retain(|item| {
                    if item.commit_tag.is_none_or(|tag| tag.term == term) { return true; }
                    release_admission(&self.admission, item.reserved_bytes);
                    false
                });
            }
            sg.answer_process_watch(replica, session, &self.peers, &self.out_tx);
            if sg.process_round.as_ref().is_some_and(|r| {
                sg.local_disk_slow
                    || !replica.is_leader()
                    || !sg.matches_process_query(replica, r.query)
                    || replica.machine().closed_at_index.is_some()
                    || replica.machine().owner_term == replica.term()
                    || sg.pending_claim.is_some()
            }) {
                sg.process_round = None;
            }
            if replica.is_leader() {
                sg.was_leader = true;
                if sg.local_disk_slow {
                    mutated |= sg.membership.yield_stalled_log(replica, |peer| self.executors.get(&peer) == Some(&true) && !self.witness_peers.contains(&peer)).unwrap_or(false);
                }
                if !sg.local_disk_slow
                    && sg.pending_claim.is_none()
                    && sg.pending_close.is_none()
                    && replica.machine().owner_term != replica.term()
                    && replica.machine().founded
                    && replica.machine().closed_at_index.is_none()
                {
                    let machine = replica.machine();
                    let owner = node_id(&machine.leader_name);
                    let leadership_held_here = machine
                        .native_move
                        .as_ref()
                        .is_some_and(|m| m.leadership_only && !m.cancel && m.epoch == machine.epoch && m.target == self.me);
                    let requested = machine
                        .native_move
                        .as_ref()
                        .is_some_and(|m| !m.leadership_only && !m.ready && !m.cancel && m.epoch == machine.epoch && m.target == self.me);
                    let disk = replica.disk_is_slow(owner);
                    let remembered_loss = sg.lost_owner == Some(owner);
                    let automatic = machine.published() && machine.policy.unwrap_or_default().auto_failover;
                    let observed = sg.process_verdict(replica, owner);
                    let lost = observed.is_some_and(|(_, lost)| lost);
                    let confirmed = if !requested && owner != self.my_id && automatic && let Some((run, true)) = observed {
                        sg.corroborated_loss(replica, session, owner, run, &self.peers, &self.out_tx)
                    } else {
                        sg.process_round = None;
                        false
                    };
                    if requested || confirmed {
                        sg.wanted_learners.extend(self.peers.keys().copied().filter(|id| *id != self.my_id));
                        let proof = sg.process_round.as_ref().filter(|_| confirmed).map(|r| r.certificate(self.my_id));
                        if sg.propose_claim(replica, session, &self.me, self.my_id, proof, all_v3_initial) {
                            tracing::info!(%session, new_leader = %self.me, previous_owner = owner, term, requested, remembered_loss, ?observed, disk_slow = disk, "proposed transfer of session execution");
                        }
                    } else if owner == self.my_id {
                        // Once quorum loss or restart fenced the old provider, a fresh
                        // execution epoch is required even when the same node wins again.
                        if sg.held_owner != Some(owner) || lost || remembered_loss {
                            sg.propose_claim(replica, session, &self.me, self.my_id, None, all_v3_initial);
                        } else if sg.reaffirm_term != Some(term) && sg.ownership_command(replica, session, &self.me, true, None, all_v3_initial).is_ok() {
                            sg.reaffirm_term = Some(term);
                        }
                    } else if !lost {
                        sg.held_owner = Some(owner);
                        // Keep Raft leadership on this target when an intentional leadership-only
                        // drain moved it here (do not immediately bounce lead back to the draining
                        // owner, and never claim execution ownership).
                        if !leadership_held_here
                            && !disk
                            && self.executors.get(&owner) == Some(&true)
                            && sg.membership.can_receive_lead(owner)
                            && replica.applied().term == term
                            && replica.caught_up(owner)
                            && replica.configuration().voters.contains(&owner)
                        {
                            mutated |= replica.transfer(owner).is_ok();
                        }
                    } else if !automatic
                        && !leadership_held_here
                        && !disk
                        && self.executors.get(&owner) == Some(&true)
                        && sg.membership.can_receive_lead(owner)
                        && replica.applied().term == term
                        && replica.caught_up(owner)
                        && replica.configuration().voters.contains(&owner)
                    {
                        // Original owner restarted (`seen > run`) while `auto_failover == false`:
                        // never leave the group in permanent `s.owner == None` leadership limbo!
                        // Hand Raft leadership back without setting `held_owner` so the restarted
                        // owner immediately commits a fresh `E -> E+1` execution claim.
                        mutated |= replica.transfer(owner).is_ok();
                    }
                }
            } else if sg.was_leader && lid != self.my_id {
                // Step down detection covers BOTH seeing a new leader (`lid != my_id`) AND losing
                // quorum while partitioned (`check_quorum` steps the isolated leader down to follower
                // with `lid == 0` so its harness is fenced immediately instead of accepting work!).
                sg.was_leader = false;
                sg.changing = None;
                if !replica.machine().founded { sg.founding_epoch = None; }
                sg.pending_claim = None;
                let new_leader = if lid != 0 {
                    self.peers.get(&lid).cloned().unwrap_or_else(|| replica.machine().leader_name.clone())
                } else {
                    String::new()
                };
                let new_epoch = replica.machine().epoch;
                if !sg.pending_proposals.is_empty() {
                    let dropped = u64::try_from(sg.pending_proposals.len()).unwrap_or(u64::MAX);
                    let released: usize = sg.pending_proposals.drain(..).map(|p| p.reserved_bytes).sum();
                    release_admission(&self.admission, released);
                    crate::metrics::convo_raft().dropped_proposals.add(dropped);
                }
                release_admission(&self.admission, sg.credits.drain().map(|(_, bytes)| bytes).sum());
                for (_, tx) in sg.commit_waiters.drain() {
                    let _ = tx.send(Err(anyhow::anyhow!("lost Raft leadership before commit for {session}")));
                }
                tracing::info!(%session, %new_leader, new_epoch, term = replica.term(), "stepped down from conversation Raft leadership; fencing stale local ownership");
                failovers.push(FailoverEvent::LostLeadership {
                    session: session.clone(),
                    new_epoch,
                    new_leader,
                    term: replica.term(),
                });
            }

            // Drive durable pending close intents before normal proposals: if this node is Raft
            // leader (even without owning execution!), propose `Row::Closed` directly; if follower
            // or learner, forward `KCL1` to all reachable voters so the eventual leader commits
            // close BEFORE any failover claim can resurrect the session.
            if let Some(close_at) = sg.pending_close {
                if replica.machine().closed_at_index.is_some() {
                    sg.pending_close = None;
                    sg.close_proposed_term = None;
                    sg.close_forward_retry = None;
                    sg.close_forward_attempts = 0;
                    self.pending_closes.remove(session);
                    self.wal_pool.clear_pending_close(session);
                } else if replica.is_leader() && !sg.local_disk_slow && replica.machine().founded {
                    sg.close_forward_retry = None;
                    sg.close_forward_attempts = 0;
                    if sg.close_proposed_term != Some(term) {
                        let conf = replica.configuration();
                        let use_v3 = conf
                            .voters
                            .iter()
                            .chain(conf.learners.iter())
                            .chain(&conf.voters_outgoing)
                            .chain(&conf.learners_next)
                            .all(|id| *id == self.my_id || self.v3_peers.contains(id));
                        let entry = ConvoEntry {
                            process_loss: None,
                            owner_run: None,
                            reaffirm: false,
                            seal_voters: Vec::new(),
                            genesis_charter: None,
                            genesis_members: Vec::new(),
                            seal: None,
                            opening: None,
                            session: session.to_owned(),
                            leader: self.me.clone(),
                            epoch: replica.machine().epoch,
                            rows: vec![Row::Closed { session: session.to_owned(), at: close_at }],
                            policy: None,
                            claim_from: None,
                            native_move: None,
                        };
                        if let Ok(frame) = encode_convo_entry(&entry, use_v3) {
                            let frame_is_v3 = is_v3_entry(&frame);
                            match replica.propose(Vec::new(), frame) {
                                Ok(()) => {
                                    sg.close_proposed_term = Some(term);
                                    sg.v3_suffix |= frame_is_v3;
                                    mutated = true;
                                }
                                Err(ReplicaError::Fenced(cause)) => {
                                    tracing::error!(%session, %cause, "conversation Raft replica fenced on pending close propose");
                                    fenced_sessions.push(session.clone());
                                    continue;
                                }
                                Err(_) => {}
                            }
                        }
                    }
                } else if !replica.is_leader() {
                    let now_ns = self.liveness.now_ns();
                    if sg.close_forward_retry.is_none_or(|at| now_ns >= at) {
                        let conf = replica.configuration();
                        let ctx = kcl1_context(close_at, replica.machine().genesis.as_ref().map(|g| g.digest));
                        let mut max_rto = Duration::ZERO;
                        let mut sent = false;
                        for &pid in &conf.voters {
                            if pid == self.my_id || self.unreachable_peers.contains(&pid) {
                                continue;
                            }
                            let Some(pname) = self.peers.get(&pid) else { continue };
                            let mut fwd = hyper_raft::proto::message(pid, MessageType::MsgHeartbeatResponse);
                            fwd.from = self.my_id;
                            fwd.term = term;
                            fwd.context.clone_from(&ctx);
                            let _ = self.out_tx.try_send(Outgoing {
                                session: session.to_owned(),
                                to_id: pid,
                                to_name: pname.clone(),
                                bytes: fwd.encode_to_vec(),
                                is_snapshot: false,
                                snapshot_last: false,
                            });
                            max_rto = max_rto.max(liveness_path_rto(&self.liveness, pid));
                            sent = true;
                        }
                        if sent {
                            let shift = sg.close_forward_attempts.min(6);
                            sg.close_forward_attempts = sg.close_forward_attempts.saturating_add(1);
                            let wait_ns = retry_wait_ns(max_rto, shift, replica.machine().gid);
                            sg.close_forward_retry = Some(now_ns.saturating_add(wait_ns));
                        } else {
                            sg.close_forward_retry = None;
                        }
                    }
                }
            }

            let mut hit_fenced = false;
            if replica.is_leader() {
                let term = replica.term();
                let conf = replica.configuration();
                let all_members_v2 = conf
                    .voters
                    .iter()
                    .chain(conf.learners.iter())
                    .chain(&conf.voters_outgoing)
                    .chain(&conf.learners_next)
                    .all(|id| *id == self.my_id || self.v2_peers.contains(id));
                let all_members_v3 = conf
                    .voters
                    .iter()
                    .chain(conf.learners.iter())
                    .chain(&conf.voters_outgoing)
                    .chain(&conf.learners_next)
                    .all(|id| *id == self.my_id || self.v3_peers.contains(id))
                    && sg
                        .wanted_learners
                        .iter()
                        .filter(|id| !self.unreachable_peers.contains(id))
                        .all(|id| *id == self.my_id || self.v3_peers.contains(id));

                while let Some(item) = sg.pending_proposals.front_mut() {
                    if item.reserved_bytes != 0 && item.commit_tag.is_none() {
                        item.commit_tag = Some(CommitTag::new(self.my_id, term));
                    }
                    if item.is_v3() && !all_members_v3
                        && let Err(e) = item.downgrade_to_json()
                    {
                        tracing::error!(%session, error = %format!("{e:#}"), "downgrading KCE3 proposal to legacy JSON failed");
                        if let Some(popped) = sg.pending_proposals.pop_front() {
                            release_admission(&self.admission, popped.reserved_bytes);
                            if let Some(tag) = popped.commit_tag
                                && let Some(tx) = sg.commit_waiters.remove(&tag)
                            {
                                let _ = tx.send(Err(e));
                            }
                        }
                        crate::metrics::convo_raft().dropped_proposals.inc();
                        continue;
                    }
                    if item.needs_chunking() && !(all_members_v3 || all_members_v2) {
                        tracing::warn!(%session, "refusing oversized chunked row because a member does not advertise convo-raft-v2 or convo-raft-v3");
                        if let Some(popped) = sg.pending_proposals.pop_front() {
                            release_admission(&self.admission, popped.reserved_bytes);
                            if let Some(tag) = popped.commit_tag
                                && let Some(tx) = sg.commit_waiters.remove(&tag)
                            {
                                let _ = tx.send(Err(anyhow::anyhow!("a peer in session {session} does not speak convo-raft-v2; refusing oversized WireEntry::Part")));
                            }
                        }
                        crate::metrics::convo_raft().dropped_proposals.inc();
                        continue;
                    }
                    let use_v3_chunks = all_members_v3;
                    let (frame, frame_tag) = match item.next_frame(term, use_v3_chunks) {
                        Ok(frame) => frame,
                        Err(e) => {
                            tracing::error!(%session, error = %format!("{e:#}"), "encoding queued Raft proposal chunk failed");
                            if let Some(popped) = sg.pending_proposals.pop_front() {
                                release_admission(&self.admission, popped.reserved_bytes);
                                if let Some(tag) = popped.commit_tag
                                    && let Some(tx) = sg.commit_waiters.remove(&tag)
                                {
                                    let _ = tx.send(Err(e));
                                }
                            }
                            crate::metrics::convo_raft().dropped_proposals.inc();
                            continue;
                        }
                    };
                    let frame_is_v3 = is_v3_entry(&frame);
                    let frame_is_v2_chunk = !use_v3_chunks && item.needs_chunking();
                    let pipelined_seal = if !replica.machine().founded
                        && sg.sealing_term != Some(term)
                        && !item.raw_no_chunk
                        && !item.needs_chunking()
                        && replica.configuration().voters.as_slice() == [self.my_id]
                        && self.peers.len() <= 1
                        && {
                            let n = self.names.read();
                            !n.required
                                || (n.active.is_none()
                                    && !n.freezing
                                    && n.pin.registrar.as_deref() == Some(self.me.as_str())
                                    && ((!n.pin.frozen && n.registrar_can_grant(session))
                                        || (n.pin.frozen && n.pin.pending.get(session).is_some_and(|p| p.selected == self.me))))
                        }
                    {
                        sole_member_opening_seal_info(&frame, self.my_id, &self.me, session)
                    } else {
                        None
                    };
                    let ctx = frame_tag.map_or_else(Vec::new, CommitTag::context);
                    match replica.propose(ctx, frame) {
                        Ok(()) => {
                            sg.v2_suffix |= frame_is_v2_chunk;
                            sg.v3_suffix |= frame_is_v3;
                            if item.advance() && let Some(popped) = sg.pending_proposals.pop_front()
                                && let Some(tag) = popped.commit_tag && popped.reserved_bytes != 0
                            {
                                sg.credits.insert(tag, popped.reserved_bytes);
                            }
                            if let Some((seal_epoch, seal_digest)) = pipelined_seal {
                                // Sole-member standalone session: pipeline the publication seal
                                // (`opening: Some(true)`) right behind `opening: Some(false)` so
                                // both entries commit in ONE WAL flush instead of two serial rounds.
                                let publication = ConvoEntry {
                                    process_loss: None,
                                    owner_run: None,
                                    reaffirm: false,
                                    seal_voters: Vec::new(),
                                    genesis_charter: None,
                                    genesis_members: vec![self.my_id],
                                    seal: Some(seal_digest),
                                    opening: Some(true),
                                    session: session.clone(),
                                    leader: self.me.clone(),
                                    epoch: seal_epoch,
                                    rows: Vec::new(),
                                    policy: None,
                                    claim_from: None,
                                    native_move: None,
                                };
                                if let Ok(seal_frame) = encode_convo_entry(&publication, all_members_v3) {
                                    let seal_is_v3 = is_v3_entry(&seal_frame);
                                    let seal_ctx = CommitTag::new(self.my_id, term).context();
                                    match replica.propose(seal_ctx, seal_frame) {
                                        Ok(()) => {
                                            sg.sealing_term = Some(term);
                                            sg.v3_suffix |= seal_is_v3;
                                        }
                                        Err(ReplicaError::Fenced(cause)) => {
                                            tracing::error!(%session, %cause, "conversation Raft replica fenced on pipelined publication seal");
                                            hit_fenced = true;
                                            break;
                                        }
                                        Err(_) => {}
                                    }
                                }
                            }
                            mutated = true;
                        }
                        Err(ReplicaError::Refused(_) | ReplicaError::Budget(_) | ReplicaError::Marked) => break,
                        Err(ReplicaError::Stalled) => {
                            crate::metrics::convo_raft().stalled_events.inc();
                            if !sg.snapshot_building && sg.snapshot_free(replica) {
                                snapshot_requests.push((session.clone(), 0));
                            }
                            break;
                        }
                        Err(ReplicaError::Fenced(cause)) => {
                            tracing::error!(%session, %cause, "conversation Raft replica fenced on propose; reopening with queued rows preserved");
                            hit_fenced = true;
                            break;
                        }
                    }
                }
                if hit_fenced {
                    fenced_sessions.push(session.clone());
                    continue;
                }
                let failover = replica.machine().policy.unwrap_or_default().auto_failover && sg.genesis_quorum(replica, self.my_id);
                let (proposed_change, learner_joined) = reconcile_learners(sg, replica, &self.peers, &self.unreachable_peers, &self.forgotten_peers, &self.v2_peers, &self.v3_peers, &self.executors, &self.witness_peers, failover);
                if proposed_change {
                    mutated = true;
                }
                if learner_joined {
                    let _ = replica.beat();
                    mutated = true;
                }
                // If any reachable member (enrolled voter/learner/outgoing OR wanted learner) does
                // not speak v3 while an uncompacted v3 suffix exists in the WAL, compact down to a
                // compatible JSON snapshot so an enrolled peer rolled back to v2 catches up cleanly
                // instead of stalling at `emit_raft_messages`.
                let needs_v3 = sg.v3_suffix || replica.machine().v3_through > sg.compacted;
                let has_reachable_non_v3 = {
                    let conf = replica.configuration();
                    conf.voters
                        .iter()
                        .chain(conf.learners.iter())
                        .chain(&conf.voters_outgoing)
                        .chain(&conf.learners_next)
                        .chain(sg.wanted_learners.iter())
                        .any(|m| *m != self.my_id && !self.unreachable_peers.contains(m) && !self.v3_peers.contains(m))
                };
                if needs_v3
                    && !replica.is_witness()
                    && !sg.compacting
                    && !sg.snapshot_building
                    && sg.snapshot_free(replica)
                    && replica.machine().in_flight_parts.is_empty()
                    && replica.applied().index > sg.compacted
                    && sg.pending_proposals.is_empty()
                    && sg.writes_out == 0
                    && has_reachable_non_v3
                {
                    snapshot_requests.push((session.clone(), 0));
                }

                // CP-T3.2 + Blocker #7: give up a hand-over (native move, recovery move, or
                // leadership-only transfer) once an event shows its target can't take the lead OR
                // when an in-flight `leadership_only` intent applies after `Input::CancelTransfer`,
                // so `machine.native_move` never wedges and cancelled transfers never execute.
                let machine = replica.machine();
                let current_epoch = machine.epoch;
                sg.cancelled_leadership_transfers.retain(|(e, _)| *e >= current_epoch);
                if machine.native_move.is_none() {
                    sg.abandon_term = None;
                }
                let execution_held = is_execution_held(self.my_id, sg, replica);
                let pending = machine.native_move.clone().filter(|m| !m.cancel && !m.ready && m.epoch == machine.epoch);
                if let Some(m) = pending
                    && sg.abandon_term != Some(term)
                    && sg.pending_claim.is_none()
                    && !sg.local_disk_slow
                {
                    let target = node_id(&m.target);
                    let cancelled_leadership = m.leadership_only && sg.cancelled_leadership_transfers.contains(&(m.epoch, target));
                    let can_cancel_owner = machine.leader_name == self.me && machine.owner_term == term;
                    let can_cancel_recovery = !m.leadership_only && machine.owner_term != term && !execution_held && machine.closed_at_index.is_none();
                    let can_cancel_target_leadership = cancelled_leadership && m.target == self.me;
                    if (can_cancel_owner || can_cancel_recovery || can_cancel_target_leadership)
                        && (cancelled_leadership || m.target != self.me)
                    {
                        let why = if cancelled_leadership {
                            Some("its leadership transfer was cancelled before apply")
                        } else if self.peers.get(&target) != Some(&m.target) {
                            Some("it left the fleet")
                        } else if self.unreachable_peers.contains(&target) {
                            Some("it can't be reached")
                        } else if self.executors.get(&target) != Some(&true) {
                            Some("it hosts no sessions")
                        } else if sg.membership.refuses_lead(target) {
                            Some("the detector suspects it, saw it stop, or finds its disk slow")
                        } else {
                            None
                        };
                        if let Some(why) = why {
                            let given_up = MoveIntent { leadership_only: m.leadership_only, cancel: true, ready: false, epoch: m.epoch, target: m.target.clone(), digest: m.digest };
                            if sg.ownership_command(replica, session, &self.me, false, Some(given_up), all_members_v3).is_ok() {
                                sg.abandon_term = Some(term);
                                mutated = true;
                                finished_transfers.push(session.clone());
                                tracing::info!(%session, target = %m.target, why, leadership_only = m.leadership_only, "gave up the session's hand-over");
                            }
                        }
                    }
                }
                // The committed move survives a source restart or a timeout-now that
                // arrived before the destination could measure its first election.
                if !self.transfers.contains_key(session)
                    && sg.abandon_term != Some(term)
                    && let Some(intent) = replica.machine().native_move.as_ref()
                    && intent.epoch == replica.machine().epoch && !intent.cancel && !intent.ready
                    && intent.target != self.me
                    && !(intent.leadership_only && sg.cancelled_leadership_transfers.contains(&(intent.epoch, node_id(&intent.target))))
                    && ((replica.machine().leader_name == self.me && replica.machine().owner_term == term)
                        || (!intent.leadership_only && replica.machine().owner_term != term && !execution_held && replica.machine().closed_at_index.is_none()))
                {
                    let target = node_id(&intent.target);
                    if self.peers.get(&target) == Some(&intent.target)
                        && !self.unreachable_peers.contains(&target)
                        && self.executors.get(&target) == Some(&true)
                        && !sg.membership.refuses_lead(target)
                    {
                        sg.wanted_learners.insert(target);
                        self.transfers.insert(session.clone(), (target, (!intent.leadership_only).then(|| intent.digest.clone())));
                        self.shared.lock().active_transfers.insert(session.clone());
                    }
                }
                let transferring = self.transfers.get(session).and_then(|(node, digest)| {
                    let stale_digest = digest.as_ref().is_some_and(|d| replica.machine().native_move.as_ref().is_none_or(|m| &m.digest != d));
                    let target_ineligible = digest.is_none()
                        && (self.unreachable_peers.contains(node)
                            || self.executors.get(node) != Some(&true)
                            || sg.membership.refuses_lead(*node));
                    if stale_digest || target_ineligible {
                        finished_transfers.push(session.clone());
                        None
                    } else if digest.is_some()
                        || replica.machine().native_move.as_ref().is_some_and(|m| {
                            m.leadership_only && m.epoch == replica.machine().epoch && node_id(&m.target) == *node
                        })
                    {
                        Some(*node)
                    } else {
                        None
                    }
                });
                if let Some(target_id) = transferring
                    && !self.unreachable_peers.contains(&target_id)
                    && self.executors.get(&target_id) == Some(&true)
                    && !self.witness_peers.contains(&target_id)
                    && (!sg.membership.has_detector() || sg.membership.can_receive_lead(target_id))
                    && replica.caught_up(target_id)
                {
                    if replica.configuration().voters.contains(&target_id) {
                        // Raft suppresses duplicates while this transfer is in flight.
                        // Its measured deadline reopens the attempt on a lost packet.
                        if replica.transfer(target_id).is_ok() { mutated = true; }
                    } else if sg.changing.is_none()
                        && replica.configuration().voters_outgoing.is_empty()
                        && !replica.core().raft.has_pending_conf()
                        && replica.configuration().learners.contains(&target_id)
                        && replica.change(Vec::new(), &conf_change(target_id, ConfChangeType::AddNode)).is_ok()
                    {
                        sg.changing = Some(InFlightChange { kind: PendingConf::PromoteVoters(vec![target_id]), started_at: Instant::now() });
                        mutated = true;
                    }
                }
            }
            if mutated {
                follow_up_handles.push(handle);
            }
        }

        // Phase 3: Immediately drive any replicas mutated during Phase 2 so proposals, conf changes,
        // campaigns, and transfers flush to WAL and emit wire messages in the same pass.
        if !follow_up_handles.is_empty() {
            for handle in follow_up_handles {
                self.arenas.schedule(handle);
            }
            self.run_drr_turns(
                now,
                &mut output,
                &mut turn_items,
                &mut touched,
                &mut fenced_sessions,
                &mut snapshot_requests,
                &mut failovers,
                &mut snap_bundles,
                &mut failed_snapshots,
            );
        }

        let fenced_set: HashSet<String> = fenced_sessions.iter().cloned().collect();
        let all_touched: Vec<String> = touched.iter().cloned().collect();

        // Phase 4: Compaction checks, founding barriers, publication seals, waiter answers, and dirty tracking.
        for session in &all_touched {
            if fenced_set.contains(session) {
                continue;
            }
            let Some(sg_ref) = self.groups.get(session) else { continue };
            let handle = sg_ref.handle;
            let Some(replica_ref) = self.arenas.get(handle) else { continue };
            if replica_ref.fenced().is_some() {
                fenced_sessions.push(session.clone());
                continue;
            }
            let all_members_v3 = self.group_all_v3(sg_ref, replica_ref);
            let Some(sg) = self.groups.get_mut(session) else { continue };
            let Some(replica) = self.arenas.get_mut(handle) else { continue };
            let before = sg.before_drive.take().unwrap_or_else(|| {
                let conf = replica.configuration();
                ObservedBefore {
                    applied: replica.applied().index,
                    term: replica.term(),
                    leader: replica.leader(),
                    epoch: replica.machine().epoch,
                    owned_before: replica.machine().founded && replica.machine().leader_name == self.me,
                    voters_len: conf.voters.len(),
                    learners_len: conf.learners.len(),
                }
            });

            if sg.compacting && sg.writes_out == 0 {
                let mut v2_cleared = false;
                let mut v3_cleared = false;
                if let Ok((base, last)) = replica.log().bounds() {
                    sg.compacted = base.index;
                    if sg.credits.is_empty() && replica.applied().index >= last {
                        if sg.v2_suffix && replica.machine().chunked_through <= base.index {
                            sg.v2_suffix = false;
                            v2_cleared = true;
                        }
                        if sg.v3_suffix && replica.machine().v3_through <= base.index {
                            sg.v3_suffix = false;
                            v3_cleared = true;
                        }
                    }
                }
                sg.compacting = false;
                if (v2_cleared || v3_cleared) && replica.is_leader() {
                    // Unpause reachable legacy peers whose append probes were dropped before
                    // compaction cleared the incompatible v2/v3 log suffix so they immediately
                    // receive the compacted snapshot.
                    let legacy_peers: Vec<u64> = replica
                        .peers()
                        .filter(|p| {
                            *p != self.my_id
                                && !self.unreachable_peers.contains(p)
                                && ((v2_cleared && !self.v2_peers.contains(p)) || (v3_cleared && !self.v3_peers.contains(p)))
                        })
                        .collect();
                    if !legacy_peers.is_empty() {
                        for pid in legacy_peers {
                            let _ = replica.report_unreachable(pid);
                        }
                        let _ = replica.beat();
                        self.scheduled.insert(session.clone());
                    }
                }
            }
            // Schedule compaction when WAL retention reaches cadence AND compacting will advance
            // `sg.compacted`. Stateless witnesses cannot rely on `compaction_due` (which returns
            // `false` on witnesses): trigger directly on stall, compactable bytes, or applied span.
            if replica.is_witness() {
                if !sg.compacting
                    && !sg.snapshot_building
                    && sg.snapshot_free(replica)
                    && replica.applied().index > sg.compacted
                    && (replica.is_stalled()
                        || replica.compactable_bytes() >= WITNESS_COMPACT_BYTES
                        || replica.applied().index.saturating_sub(sg.compacted) >= CADENCE_ENTRIES / 2)
                {
                    snapshot_requests.push((session.clone(), 0));
                }
            } else if !sg.compacting
                && !sg.snapshot_building
                && sg.snapshot_free(replica)
                && replica.machine().in_flight_parts.is_empty()
                && crate::sync::disk::due(replica, sg.compacted)
                && replica.applied().index > sg.compacted
                && (replica.is_stalled() || (sg.pending_proposals.is_empty() && sg.writes_out == 0))
            {
                let keep = crate::sync::disk::keep(replica, sg.compacted);
                let can_advance = replica.is_stalled() || replica.applied().index.saturating_sub(keep) > sg.compacted;
                if can_advance {
                    snapshot_requests.push((session.clone(), keep));
                }
            }
            if let Some(span) = sg.membership.election() {
                sg.quorum_guard
                    .limiter_mut()
                    .set_window(span.saturating_mul(super::liveness::EVICTION_WINDOW_MULTIPLIER));
            }
            let lid = replica.leader();
            if !replica.is_leader() {
                sg.changing = None;
            }
            let flapping_changed = sg.membership.observe_flapping(replica.term(), lid);
            let health_changes = sg.membership.poll_group_health(replica);
            if self.transfers.get(session).is_some_and(|(t, _)| lid == *t || !replica.is_leader()) {
                finished_transfers.push(session.clone());
            }
            if before.owned_before && replica.machine().leader_name != self.me && replica.machine().epoch > before.epoch {
                failovers.push(FailoverEvent::LostLeadership {
                    session: session.clone(),
                    new_epoch: replica.machine().epoch,
                    new_leader: replica.machine().leader_name.clone(),
                    term: replica.term(),
                });
            }
            // Mark session dirty for incremental `publish_shared()` only if observable status changed.
            let (voters_len, learners_len) = {
                let conf = replica.configuration();
                (conf.voters.len(), conf.learners.len())
            };
            if voters_len != before.voters_len {
                Self::sync_peer_witnesses(replica, &self.witness_peers);
            }
            if replica.applied().index != before.applied
                || replica.term() != before.term
                || lid != before.leader
                || replica.machine().epoch != before.epoch
                || voters_len != before.voters_len
                || learners_len != before.learners_len
                || flapping_changed.is_some()
                || !health_changes.is_empty()
            {
                self.dirty_sessions.insert(session.clone());
            }
            if replica.machine().closed_at_index.is_some() || sg.retire_noticed.is_some() { self.closed.insert(session.clone()); } else { self.closed.remove(session); }
            // Answer any `open_leader` waiters once election + initial rows are durably flushed to WAL.
            let founding_barrier = replica.machine().founding_barrier;
            let voters = replica.configuration().voters.len();
            let formed = match founding_barrier {
                FoundingBarrier::VotingFleet => voters >= replica.machine().policy.unwrap_or_default().voters(),
                FoundingBarrier::RemoteCopy => voters > 1,
                FoundingBarrier::Local => false,
            };
            // The final configuration is applied locally after leaving joint consensus. An
            // enrolled incoming majority must confirm its durable commit through that point;
            // an offline/partitioned third voter can catch up when it returns.
            let known = formed && replica.configuration().voters_outgoing.is_empty() && (replica.configuration_known() || {
                let through = replica.applied().index;
                let term = replica.term();
                replica.is_leader() && replica.machine().genesis.as_ref().is_some_and(|g| !g.members.is_empty())
                    && replica.configuration().voters.iter().filter(|member| {
                        if **member == self.my_id { replica.durable_commit() >= through }
                        else { sg.founding_voter_commits.get(*member).is_some_and(|(t, index)| *t == term && *index >= through) }
                    }).count() > voters / 2
            });
            if known {
                replica.machine_mut().founding_barrier = FoundingBarrier::Local;
                if replica.machine_mut().save_checkpoint().is_err() {
                    replica.machine_mut().founding_barrier = founding_barrier;
                    fenced_sessions.push(session.clone());
                    continue;
                }
                sg.founding_voter_commits.clear();
            }
            let replicated = sg.receipt_frontier(replica);
            let machine = replica.machine();
            if sg.genesis_quorum(replica, self.my_id)
                && replica.is_leader()
                && machine.owner_term == replica.term()
                && machine.leader_name == self.me
                && machine.founding_index.is_some_and(|at| at <= replicated)
                && sg.sealing_term != Some(replica.term())
            {
                let mut witnesses = sg.genesis_witnesses.clone();
                if machine.genesis.as_ref().is_some_and(|g| machine.name_vote == Some(g.digest) && g.members.binary_search(&self.my_id).is_ok()) { witnesses.insert(self.my_id); }
                let publication = ConvoEntry {
                    process_loss: None,
                    owner_run: None,
                    reaffirm: false,
                    seal_voters: machine.genesis.as_ref().filter(|g| g.charter.is_some()).map(|g| g.members.clone()).unwrap_or_default(),
                    genesis_charter: machine.genesis.as_ref().and_then(|g| g.charter),
                    genesis_members: witnesses.into_iter().collect(),
                    seal: machine.genesis.as_ref().map(|g| g.digest),
                    opening: Some(true),
                    session: session.clone(),
                    leader: self.me.clone(),
                    epoch: machine.epoch,
                    rows: Vec::new(),
                    policy: None,
                    claim_from: None,
                    native_move: None,
                };
                if let Ok(encoded) = encode_convo_entry(&publication, all_members_v3) {
                    let mut proof = PendingProposal::from_entry(encoded);
                    proof.commit_tag = Some(CommitTag::new(self.my_id, replica.term()));
                    sg.pending_proposals.push_front(proof);
                    sg.sealing_term = Some(replica.term());
                    self.scheduled.insert(session.clone());
                }
            }
            let published = machine.published();
            // Applies arrive in log-index order. A delayed cross-machine receipt retains its
            // original admission credit; a partition cannot build an uncharged waiter list.
            let blocked = unconfirmable(sg, replica, self.my_id, &self.peers, &self.executors, &self.witness_peers, &self.unreachable_peers);
            while let Some(&(tag, index, charge)) = sg.applied_waiters.front() {
                let current = replica.is_leader() && tag.term == replica.term();
                let success = published && current && index <= replicated;
                if !success && current && sg.commit_waiters.contains_key(&tag) && blocked.is_none() { break; }
                sg.applied_waiters.pop_front();
                release_admission(&self.admission, charge);
                if let Some(tx) = sg.commit_waiters.remove(&tag) {
                    let answer = if success {
                        Ok(())
                    } else if let Some(why) = blocked {
                        Err(anyhow::Error::new(Unconfirmable(format!("no durable replication confirmation for {session}: {why}"))))
                    } else {
                        Err(anyhow::anyhow!("no durable replication confirmation for {session}"))
                    };
                    self.commit_answers.push((tx, answer));
                }
            }
            if !sg.open_waiters.is_empty() {
                let ready = !sg.local_disk_slow
                    && published
                    && replicated >= replica.applied().index
                    && replica.is_leader()
                    && replica.machine().owner_term == replica.term()
                    && replica.machine().founded
                    && replica.machine().leader_name == self.me
                    && sg.pending_claim.is_none()
                    && sg.pending_proposals.is_empty()
                    && sg.writes_out == 0;
                let conflict = sg.conflicting_names(replica);
                let taken = replica.machine().founded && replica.machine().leader_name != self.me;
                if ready || conflict || taken || blocked.is_some() {
                    let st = group_status(session, &self.me, self.my_id, sg, replica, &self.peers);
                    for waiter in sg.open_waiters.drain(..) {
                        let historical = !published && machine.genesis.as_ref().is_some_and(|g| g.charter.is_none()) && machine.names.read().active.as_ref().is_some_and(|c| c.reserved.contains(session));
                        let answer = if ready { Ok(st.clone()) } else if conflict {
                            Err(anyhow::anyhow!("conflicting starts for session {session} have incompatible durable name votes; inspect its session status or use another id"))
                        } else if historical {
                            Err(anyhow::anyhow!("reserved session {session} has no completed proof; reconnect the original registrar and selected node, or restore their original WAL checkpoints"))
                        } else if taken {
                            Err(anyhow::anyhow!("{} took ownership of session {session} first", replica.machine().leader_name))
                        } else {
                            Err(anyhow::anyhow!("session ownership can't be confirmed: {} (leader {}, term {}, applied {}, epoch {}, founded {})", blocked.unwrap_or_default(), st.leader_id, st.term, st.applied, st.epoch, replica.machine().founded))
                        };
                        self.open_answers.push((waiter.reply.clone(), answer));
                    }
                }
            }
        }
        for id in &all_touched {
            if let Some(weight) = self.groups.get(id).map(|g| g.blocked_proof).filter(|n| *n > 0) { self.waiting_output.insert(id.clone(), weight); }
            if let Err(e) = self.link_group(id, false) { tracing::warn!(session = %id, %e, "session liveness membership deferred"); }
            self.next_group_wake(id);
        }
        scheduled.clear();
        if scheduled.capacity() > self.scheduled.capacity() {
            scheduled.extend(self.scheduled.drain());
            self.scheduled = scheduled;
        }
        for s in cleared_backoff {
            self.reopen_attempts.remove(&s);
        }
        if !finished_transfers.is_empty() {
            let mut sh = self.shared.lock();
            for s in finished_transfers {
                self.transfers.remove(&s);
                sh.active_transfers.remove(&s);
            }
            sh.changed.notify();
        }
        for (session, to_id) in failed_snapshots {
            if let Some(sg) = self.groups.get(&session)
                && let Some(replica) = self.arenas.get_mut(sg.handle)
                && let Err(ReplicaError::Fenced(_)) = replica.report_snapshot(to_id, false)
            {
                fenced_sessions.push(session);
            }
        }
        for s in fenced_sessions {
            self.reopen_fenced(&s);
        }
        for (s, keep) in snapshot_requests {
            self.spawn_snapshot_build(&s, keep, false);
        }
        for ev in failovers {
            let _ = self.failover_tx.try_send(ev);
        }
        for job in snap_bundles { self.stage_snapshot(job); }
        // Emit frames round-robin under the transport queue's byte credit. No whole-image fit
        // requirement. A durable append response from the receiver completes the Raft transfer.
        while let Some(mut send) = self.snapshot_sends.pop_front() {
            let Some(sg) = self.groups.get(&send.session) else { continue };
            let handle = sg.handle;
            let Some(replica) = self.arenas.get_mut(handle) else { continue };
            if !replica.is_leader() || replica.term() != send.term { continue; }
            if !send.has_credit(&self.out_tx) { self.snapshot_sends.push_front(send); break; }
            let frame = match send.frame() {
                Ok(frame) => frame,
                Err(e) => {
                    tracing::warn!(session = %send.session, peer = send.to_id, %e, "reading staged conversation snapshot failed");
                    let _ = replica.report_snapshot(send.to_id, false);
                    continue;
                }
            };
            if let Err(rejected) = self.out_tx.try_send(frame) {
                if let SnapshotSource::Frame(bytes) = &mut send.source { *bytes = rejected.into_inner().bytes; }
                self.snapshot_sends.push_front(send);
                break;
            }
            send.part += 1;
            if send.part < send.total {
                self.snapshot_sends.push_back(send);
            } else {
                // Overdue past the path's measured retransmission timeout for each part and its acknowledgement: what
                // a snapshot lost on a live peer, with no event saying so, is judged by. Every other end is an event.
                let due = Instant::now() + self.path_rto(send.to_id).saturating_mul(send.total.saturating_add(1));
                self.snapshot_acks.insert((send.session, send.to_id), (send.index, send.term, due));
            }
        }
        if (!self.snapshot_sends.is_empty() || !self.waiting_output.is_empty()) && !self.out_tx.is_closed() {
            self.out_tx.room().on_release(&self.output_place, &self.output_waker);
            let held = self.out_tx.held();
            if self.snapshot_sends.front().is_some_and(|send| send.has_credit(&self.out_tx))
                || self.waiting_output.values().any(|n| held == 0 || held.saturating_add(*n) <= self.out_tx.bound())
            {
                self.output_waker.wake_by_ref();
            }
        }
    }

    fn publish_shared(&mut self) {
        if self.dirty_sessions.is_empty() && self.removed_sessions.is_empty() {
            #[cfg(test)]
            if self.wire_chunks_delta != 0 || self.durable_writes_delta != 0 {
                let mut sh = self.shared.lock();
                sh.shard_count = self.wal_pool.wal_shard_count();
                sh.wire_chunks_sent = sh.wire_chunks_sent.saturating_add(self.wire_chunks_delta);
                sh.durable_writes = sh.durable_writes.wrapping_add(self.durable_writes_delta);
                self.wire_chunks_delta = 0;
                self.durable_writes_delta = 0;
            }
            return;
        }
        let mut sh = self.shared.lock();
        let mut custody_changed = !self.removed_sessions.is_empty();
        for s in self.removed_sessions.drain(..) {
            sh.note_custody(&s);
            sh.wanted_learners.remove(&s);
            if sh.statuses.remove(&s).is_some_and(|old| old.is_leader) {
                sh.leading_count = sh.leading_count.saturating_sub(1);
            }
        }
        for session in self.dirty_sessions.drain() {
            if let Some(sg) = self.groups.get(&session) {
                if sg.wanted_learners.is_empty() {
                    sh.wanted_learners.remove(&session);
                } else {
                    sh.wanted_learners.insert(session.clone(), sg.wanted_learners.clone());
                }
            } else {
                sh.wanted_learners.remove(&session);
            }
            let status = self
                .groups
                .get(&session)
                .and_then(|sg| self.arenas.get(sg.handle).map(|replica| group_status(&session, &self.me, self.my_id, sg, replica, &self.peers)))
                .or_else(|| {
                    self.recovering.contains_key(&session).then(|| {
                        let last = sh.statuses.get(&session);
                        GroupStatus {
                            execution_held: false,
                            name_conflict: false,
                            conflicting_start_request: None,
                            recovering: true,
                            founded: last.is_some_and(|s| s.founded),
                            closed: last.is_some_and(|s| s.closed),
                            session: session.clone(),
                            node: self.me.clone(),
                            node_id: self.my_id,
                            native_move_ready: false,
                            native_move_digest: None,
                            abandoned_move: None,
                            is_leader: false,
                            owner: None,
                            committed_owner: last.and_then(|s| s.committed_owner.clone()),
                            previous_owner: last.and_then(|s| s.previous_owner.clone()),
                            leader_id: 0,
                            leader_name: None,
                            term: last.map_or(0, |s| s.term),
                            epoch: last.map_or(0, |s| s.epoch),
                            applied: last.map_or(0, |s| s.applied),
                            voters: Vec::new(),
                            learners: Vec::new(),
                            witness: self.witness,
                            flapping: false,
                            wedged_peers: Vec::new(),
                        }
                    })
                });
            if let Some(st) = status {
                let new_lead = st.is_leader;
                let old = sh.statuses.get(&session);
                if st.founded && !old.is_some_and(|s| s.founded) && let Some(holds) = sh.start_holds.upgrade() { holds.founded(&session); }
                if old.is_none_or(|old| old.recovering != st.recovering || old.founded != st.founded || old.closed != st.closed || old.name_conflict != st.name_conflict || old.execution_held != st.execution_held || old.native_move_digest != st.native_move_digest || old.native_move_ready != st.native_move_ready || old.abandoned_move != st.abandoned_move || old.owner != st.owner || old.committed_owner != st.committed_owner || old.is_leader != st.is_leader || old.term != st.term || old.epoch != st.epoch || old.leader_id != st.leader_id || old.leader_name != st.leader_name || old.witness != st.witness || old.flapping != st.flapping || old.wedged_peers != st.wedged_peers) {
                    custody_changed = true;
                    sh.note_custody(&session);
                }
                let old_lead = sh.statuses.insert(session, st).is_some_and(|old| old.is_leader);
                if new_lead && !old_lead {
                    sh.leading_count = sh.leading_count.saturating_add(1);
                } else if !new_lead && old_lead {
                    sh.leading_count = sh.leading_count.saturating_sub(1);
                }
            } else if let Some(old) = sh.statuses.remove(&session) {
                sh.note_custody(&session);
                custody_changed = true;
                if old.is_leader { sh.leading_count = sh.leading_count.saturating_sub(1); }
            }
        }
        #[cfg(test)]
        {
            sh.shard_count = self.wal_pool.wal_shard_count();
            sh.wire_chunks_sent = sh.wire_chunks_sent.saturating_add(self.wire_chunks_delta);
            sh.durable_writes = sh.durable_writes.wrapping_add(self.durable_writes_delta);
            self.wire_chunks_delta = 0;
            self.durable_writes_delta = 0;
        }
        if custody_changed { sh.changed.notify(); }
        let m = crate::metrics::convo_raft();
        m.groups.set(i64::try_from(sh.statuses.len()).unwrap_or(i64::MAX));
        m.leading.set(i64::try_from(sh.leading_count).unwrap_or(i64::MAX));
    }

    fn notify_flush_waiters(&mut self) {
        // Open must return after the public status can authorize the caller's next operation.
        for (tx, answer) in self.open_answers.drain(..) { let _ = tx.send(answer); }
        for (tx, answer) in self.commit_answers.drain(..) { let _ = tx.send(answer); }
        if self.flush_waiters.is_empty() {
            return;
        }
        let idle = self.local_snapshots_in_flight == 0
            && self.terminal_pending.is_empty()
            && self.scheduled.is_empty()
            && self.woken_slots.is_empty()
            && !self.arenas.has_work()
            && self.groups.values().all(|sg| !sg.needs_restart_campaign && !sg.snapshot_building && !sg.compacting && sg.writes_out == 0 && sg.pending_proposals.is_empty());
        let unhealthy = !self.recovering.is_empty() || self.groups.values().any(|sg| self.arenas.get(sg.handle).is_none_or(|r| r.fenced().is_some()));
        if idle || unhealthy {
            for tx in self.flush_waiters.drain(..) {
                let _ = tx.send(idle && !unhealthy);
            }
        }
    }
}

/// Build the authoritative Raft claim rows proposed by a node immediately after winning an
/// automatic failover election for `session`, advancing `epoch` and updating `info.target` to the
/// new owning node.
fn build_failover_claim_rows(session: &str, new_leader: &str, new_epoch: u64, prev: Option<&AppliedSession>) -> Vec<Row> {
    let target = if new_leader == "server" { "local".to_owned() } else { format!("agent:{new_leader}") };
    let info = prev.and_then(|s| s.info.as_deref()).map(|raw| {
        if let Ok(mut v) = serde_json::from_str::<serde_json::Value>(raw) {
            if let Some(obj) = v.as_object_mut() {
                obj.insert("target".into(), serde_json::Value::String(target.clone()));
                obj.insert("epoch".into(), serde_json::Value::Number(new_epoch.into()));
            }
            serde_json::to_string(&v).unwrap_or_else(|_| raw.to_owned())
        } else {
            raw.to_owned()
        }
    });
    let state = prev.and_then(|s| s.state.as_deref()).map(|raw| {
        if let Ok(mut v) = serde_json::from_str::<serde_json::Value>(raw) {
            if let Some(obj) = v.as_object_mut() {
                obj.insert("epoch".into(), serde_json::Value::Number(new_epoch.into()));
            }
            serde_json::to_string(&v).unwrap_or_else(|_| raw.to_owned())
        } else {
            raw.to_owned()
        }
    });
    vec![
        Row::Session {
            session: session.to_owned(),
            info,
            meta: prev.and_then(|s| s.meta.clone()),
            state,
            changes: prev.and_then(|s| s.changes.clone()),
            epoch: Some(new_epoch),
            open: true,
            at: crate::util::now_ms(),
        },
        Row::Machine { session: session.to_owned(), machine: new_leader.to_owned() },
    ]
}

/// Manages all per-session/conversation `hyper-raft` groups on this node across
/// `N = usize::from(crate::rt::profile().shards).max(1)` DRR shard worker threads, backed by
/// the mandatory durable segmented rotating WAL (`<dir>/segments/wal-{id:020}.seg`).
pub struct Manager {
    live: Arc<crate::liveness::Shared>,
    names: Arc<parking_lot::RwLock<NameAdmission>>,
    name_op_lock: Mutex<()>,
    executable: bool,
    me: String,
    my_id: u64,
    policy: Policy,
    dir: PathBuf,
    wal_pool: Arc<WalPool>,
    shards: Vec<Sender<Input>>,
    admission: Arc<Mutex<AdmissionState>>,
    /// Serializes concurrent `Manager::shutdown()` callers so a second caller never closes
    /// `wal_pool` or releases `.wal-owner.lock` before all shard threads have joined.
    /// Never acquired by shard worker threads.
    shutdown_lock: Mutex<()>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    // Released ONLY after every shard worker thread has joined and `wal_pool.close_all()`
    // has shut down `ConvoWal` and closed every `segments/wal-*.seg` file descriptor.
    wal_lock: Mutex<Option<std::fs::File>>,
    shared: Arc<Mutex<Shared>>,
    out_rx: crate::memory::queue::Receiver<Outgoing>,
    failover_rx: crate::memory::queue::Receiver<FailoverEvent>,
}

impl Drop for Manager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Single unified per-node conversation Raft manager (eliminates the legacy server vs runner
/// dual-global split so every peer node runs one symmetric `convo::raft::Manager`).
static NODE_GLOBAL: arc_swap::ArcSwapOption<Manager> = arc_swap::ArcSwapOption::const_empty();

/// Publish this peer node's unified conversation Raft manager.
pub fn set_global(manager: Option<Arc<Manager>>) {
    NODE_GLOBAL.store(manager);
}

/// Active conversation Raft manager for this peer node, if started.
pub fn global() -> Option<Arc<Manager>> {
    NODE_GLOBAL.load_full()
}

struct ClearFreezing<'a>(&'a parking_lot::RwLock<NameAdmission>);
impl Drop for ClearFreezing<'_> {
    fn drop(&mut self) {
        self.0.write().freezing = false;
    }
}

impl Manager {
    /// Open (or create) a WAL-backed conversation Raft manager for node `me` in `dir`
    /// (`<dir>/segments/wal-*.seg`), backed by its local conversation `store`, with default policy
    /// (automatic multi-voter failover enabled on fleets with `>= 3` eligible executors).
    pub fn open(me: impl Into<String>, dir: &Path, store: Option<Store>) -> anyhow::Result<Arc<Self>> {
        Self::open_with_policy(me, dir, store, Policy::default())
    }

    fn default_worker_shards() -> usize {
        #[cfg(test)]
        {
            2
        }
        #[cfg(not(test))]
        {
            usize::from(crate::rt::profile().shards).max(1)
        }
    }

    /// Open (or create) a WAL-backed conversation Raft manager with an explicit replication and
    /// failover [`Policy`].
    pub fn open_with_policy(me: impl Into<String>, dir: &Path, store: Option<Store>, policy: Policy) -> anyhow::Result<Arc<Self>> {
        Self::open_with_options(me, dir, store, SHARD_GROUPS, policy, true, false, !cfg!(test), Self::default_worker_shards(), super::wal::WalConfig::default())
    }

    pub fn open_for_host(me: impl Into<String>, dir: &Path, store: Option<Store>, policy: Policy, executable: bool) -> anyhow::Result<Arc<Self>> {
        Self::open_for_host_with_wal(me, dir, store, policy, executable, super::wal::WalConfig::default())
    }

    /// Open (or create) a host conversation Raft manager with explicit segmented WAL settings.
    pub fn open_for_host_with_wal(
        me: impl Into<String>,
        dir: &Path,
        store: Option<Store>,
        policy: Policy,
        executable: bool,
        wal_config: super::wal::WalConfig,
    ) -> anyhow::Result<Arc<Self>> {
        Self::open_with_options(me, dir, store, SHARD_GROUPS, policy, executable, false, true, Self::default_worker_shards(), wal_config)
    }

    /// Open (or create) an explicit opt-in stateless conversation Raft witness node.
    ///
    /// A witness persists full Raft WAL entries and votes in quorums, never campaigns or leads,
    /// never opens or projects into a local conversation SQLite store (`store: None`), and
    /// compacts its WAL via [`hyper_durable::StateMachine::install_configuration`].
    ///
    /// Note: non-executing server voters (`open_for_host(..., executable: false)`) stay
    /// non-witness so they continue serving local UI reads and `KGW2` attestations.
    pub fn open_witness(me: impl Into<String>, dir: &Path, policy: Policy) -> anyhow::Result<Arc<Self>> {
        Self::open_witness_with_wal(me, dir, policy, super::wal::WalConfig::default())
    }

    /// Open (or create) an explicit opt-in stateless conversation Raft witness with custom WAL config.
    pub fn open_witness_with_wal(
        me: impl Into<String>,
        dir: &Path,
        policy: Policy,
        wal_config: super::wal::WalConfig,
    ) -> anyhow::Result<Arc<Self>> {
        Self::open_with_options(me, dir, None, SHARD_GROUPS, policy, false, true, true, Self::default_worker_shards(), wal_config)
    }

    #[cfg(test)]
    fn open_witness_for_test(me: impl Into<String>, dir: &Path, policy: Policy) -> anyhow::Result<Arc<Self>> {
        Self::open_with_options(me, dir, None, SHARD_GROUPS, policy, false, true, false, Self::default_worker_shards(), super::wal::WalConfig::default())
    }

    #[cfg(test)]
    fn open_with_wal_config(me: impl Into<String>, dir: &Path, store: Option<Store>, wal_config: super::wal::WalConfig) -> anyhow::Result<Arc<Self>> {
        Self::open_with_options(me, dir, store, SHARD_GROUPS, Policy::default(), true, false, false, Self::default_worker_shards(), wal_config)
    }

    #[cfg(test)]
    fn open_with_worker_shards(me: impl Into<String>, dir: &Path, store: Option<Store>, worker_shards: usize) -> anyhow::Result<Arc<Self>> {
        Self::open_with_options(me, dir, store, SHARD_GROUPS, Policy::default(), true, false, false, worker_shards.max(1), super::wal::WalConfig::default())
    }

    /// Runtime statistics snapshot for the underlying segmented conversation WAL.
    pub fn wal_stats(&self) -> super::wal::WalStats {
        self.wal_pool.wal_stats()
    }

    #[allow(clippy::too_many_arguments)]
    fn open_with_options(
        me: impl Into<String>,
        dir: &Path,
        store: Option<Store>,
        legacy_shard_groups: usize,
        policy: Policy,
        executable: bool,
        witness: bool,
        require_names: bool,
        num_shards: usize,
        wal_config: super::wal::WalConfig,
    ) -> anyhow::Result<Arc<Self>> {
        anyhow::ensure!(witness || store.is_some(), "conversation Raft requires an open conversation store");
        let executable = executable && !witness;
        let me = me.into();
        let my_id = node_id(&me);
        let dir = dir.to_path_buf();
        let num_shards = num_shards.max(1);

        let parent = dir.parent().context("WAL directory has no parent")?;
        std::fs::create_dir_all(parent)?;
        let handover = wal_lock(&dir.with_extension("move-lock"))?;
        std::fs::create_dir_all(&dir)?;
        let owner_lock = wal_lock(&dir.join(".wal-owner.lock"))?;
        drop(handover);

        let names = Arc::new(parking_lot::RwLock::new(NameAdmission { required: require_names, ..Default::default() }));
        match std::fs::read(dir.join("name-admission.json")) {
            Ok(raw) => {
                let mut n = names.write();
                n.pin = serde_json::from_slice(&raw)?;
                n.required = true;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }

        let (wal_pool, persisted_slots) = WalPool::open(dir.clone(), wal_config, legacy_shard_groups)?;
        let snapshot_budget = Arc::new(SnapshotBudget::new());

        let (out_tx, out_rx) = crate::memory::queue::bounded(&crate::memory::owners::CHANNELS, crate::memory::room::share());
        crate::memory::room::server().follow_input(out_tx.room());
        let (failover_tx, failover_rx) = crate::memory::queue::unbounded(&crate::memory::owners::CHANNELS);
        let admission = Arc::new(Mutex::new(AdmissionState::default()));

        #[cfg(not(test))]
        let live = crate::liveness::Shared::get(my_id);
        #[cfg(test)]
        let live = if require_names {
            // A real host started inside a test still shares its authenticated UDP
            // service with the database group. Only simulated same-name fleets isolate.
            crate::liveness::Shared::get(my_id)
        } else {
            let stream = crate::liveness::Shared::isolated(my_id);
            stream.initialize_for_test(hyper_liveness::Settings { local: my_id, run: 1, max_peers: crate::sync::group::MEMBERS, history: hyper_timing::Exposure::new(), resolution: Duration::from_nanos(1) })?;
            stream
        };

        let shared = Arc::new(Mutex::new(Shared {
            store: store.clone(),
            v3_peers: BTreeSet::from([my_id]),
            ..Shared::default()
        }));

        let mut per_shard_slots: Vec<Vec<(String, SessionSlot)>> = vec![Vec::new(); num_shards];
        for (session, slot) in persisted_slots {
            let idx = shard_of(&session, num_shards);
            if let Some(bucket) = per_shard_slots.get_mut(idx) {
                bucket.push((session, slot));
            }
        }

        let mut shards = Vec::with_capacity(num_shards);
        let mut rxs = Vec::with_capacity(num_shards);
        for _ in 0..num_shards {
            let (tx, rx) = mpsc::channel::<Input>();
            shards.push(tx);
            rxs.push(rx);
        }

        let mut handles = Vec::with_capacity(num_shards);
        let mut ready_rxs = Vec::with_capacity(num_shards);
        let mut spawn_err: Option<anyhow::Error> = None;

        for (shard_idx, (rx, shard_slots)) in rxs.into_iter().zip(per_shard_slots).enumerate() {
            let (ready_tx, ready_rx) = mpsc::channel::<anyhow::Result<()>>();
            let Some(tx) = shards.get(shard_idx).cloned() else { continue };
            let all_shard_txs = shards.clone();
            let (wal_t, snap_t, names_t, live_t, me_t, store_t, out_t, fail_t, adm_t, sh_t) = (
                Arc::clone(&wal_pool),
                Arc::clone(&snapshot_budget),
                Arc::clone(&names),
                Arc::clone(&live),
                me.clone(),
                store.clone(),
                out_tx.clone(),
                failover_tx.clone(),
                Arc::clone(&admission),
                Arc::clone(&shared),
            );
            match thread::Builder::new()
                .name(format!("kiln-convo-raft-{shard_idx}"))
                .spawn(move || {
                    match ShardOwner::open(
                        shard_idx,
                        num_shards,
                        shard_slots,
                        wal_t,
                        snap_t,
                        names_t,
                        live_t,
                        me_t,
                        my_id,
                        executable,
                        witness,
                        store_t,
                        out_t,
                        fail_t,
                        adm_t,
                        sh_t,
                        tx,
                        all_shard_txs,
                    ) {
                        Ok(owner) => {
                            let _ = ready_tx.send(Ok(()));
                            owner.run(rx);
                        }
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                        }
                    }
                }) {
                Ok(handle) => {
                    handles.push(handle);
                    ready_rxs.push(ready_rx);
                }
                Err(e) => {
                    spawn_err = Some(anyhow::Error::from(e).context(format!("spawning kiln-convo-raft-{shard_idx} shard thread")));
                    break;
                }
            }
        }

        let mut open_err = spawn_err;
        for (idx, ready_rx) in ready_rxs.into_iter().enumerate() {
            match ready_rx.recv() {
                Ok(Ok(())) => {}
                Ok(Err(e)) => { if open_err.is_none() { open_err = Some(e); } }
                Err(_) => {
                    if open_err.is_none() {
                        open_err = Some(anyhow::anyhow!("kiln-convo-raft-{idx} shard thread exited during open"));
                    }
                }
            }
        }
        if let Some(err) = open_err {
            for tx in &shards {
                let _ = tx.send(Input::Shutdown);
            }
            for handle in handles {
                let _ = handle.join();
            }
            wal_pool.close_all();
            drop(owner_lock);
            return Err(err);
        }

        Ok(Arc::new(Self {
            live,
            names,
            name_op_lock: Mutex::new(()),
            executable,
            me,
            my_id,
            policy,
            dir,
            wal_pool,
            shards,
            admission,
            shutdown_lock: Mutex::new(()),
            threads: Mutex::new(handles),
            wal_lock: Mutex::new(Some(owner_lock)),
            shared,
            out_rx,
            failover_rx,
        }))
    }

    fn shard_tx(&self, session: &str) -> anyhow::Result<&Sender<Input>> {
        let idx = shard_of(session, self.shards.len());
        self.shards
            .get(idx)
            .or_else(|| self.shards.first())
            .ok_or_else(|| anyhow::anyhow!("conversation Raft has no active shards"))
    }

    fn broadcast(&self, mut make: impl FnMut() -> Input) {
        for tx in &self.shards {
            let _ = tx.send(make());
        }
    }

    /// Whether automatic multi-voter failover is enabled for new sessions opened on this node.
    pub fn auto_failover(&self) -> bool {
        self.policy.auto_failover
    }

    /// Record that `peer_name` advertised `proto::feature::CONVO_RAFT_V2` (`KRC1` chunked wire
    /// frames and `WireEntry::Part` oversized WAL entries).
    pub fn mark_peer_v2(&self, peer_name: &str) {
        self.set_peer_v2(peer_name, true);
    }

    pub fn set_peer_executor(&self, peer_name: &str, supported: bool) {
        self.broadcast(|| Input::SetPeerExecutor(peer_name.to_owned(), supported));
    }

    /// Record whether peer `peer_name` is an opted-in stateless Raft witness so leaders never
    /// transfer leadership to it and re-apply `Replica::set_peer_witness` across open/reconfig.
    pub fn set_peer_witness(&self, peer_name: &str, witness: bool) {
        if !peer_name.is_empty() {
            let id = node_id(peer_name);
            if id != self.my_id {
                self.broadcast(|| Input::SetPeerWitness(id, witness));
            }
        }
    }

    pub fn set_peer_v2(&self, peer_name: &str, supported: bool) {
        if !peer_name.is_empty() {
            self.broadcast(|| Input::SetPeerV2(peer_name.to_owned(), supported));
        }
    }

    /// Record whether peer `peer_id` advertises `proto::feature::CONVO_RAFT_V3` (`KCE3` binary
    /// postcard log entries and `KCP3` raw binary chunk framing). Groups use v3 encoding whenever
    /// all active members speak v3 and fall back cleanly to legacy JSON for mixed-version groups.
    pub fn set_peer_v3(&self, peer_id: u64, v3: bool) {
        if peer_id == 0 || (peer_id == self.my_id && !v3) {
            return;
        }
        {
            let mut sh = self.shared.lock();
            if v3 {
                sh.v3_peers.insert(peer_id);
            } else {
                sh.v3_peers.remove(&peer_id);
            }
        }
        self.broadcast(|| Input::SetPeerV3(peer_id, v3));
    }

    fn session_uses_v3(&self, session: &str, founding: bool) -> bool {
        if founding {
            let n = self.names.read();
            if n.pin.frozen && n.pin.pending.contains_key(session) {
                // Preserved pre-freeze founding digest was computed over JSON; keep JSON encoding
                // so `ensure_leader_group` matches `pending.digest` verbatim.
                return false;
            }
        }
        let sh = self.shared.lock();
        let wanted_v3 = sh
            .wanted_learners
            .get(session)
            .is_none_or(|w| w.iter().all(|id| *id == self.my_id || sh.v3_peers.contains(id)));
        if founding {
            let enrolled_v3 = sh.enrolled.iter().all(|id| *id == self.my_id || sh.v3_peers.contains(id));
            let existing_v3 = sh.statuses.get(session).is_none_or(|st| {
                st.voters
                    .iter()
                    .chain(&st.learners)
                    .all(|id| *id == self.my_id || sh.v3_peers.contains(id))
            });
            enrolled_v3 && existing_v3 && wanted_v3
        } else {
            wanted_v3
                && sh.statuses.get(session).is_some_and(|st| {
                    st.voters
                        .iter()
                        .chain(&st.learners)
                        .all(|id| *id == self.my_id || sh.v3_peers.contains(id))
                })
        }
    }

    /// Cleanly stop all `kiln-convo-raft-*` shard worker threads (closing admission first,
    /// draining already-queued proposals and transfers under an RTO-bounded deadline, joining
    /// every shard thread, shutting down `ConvoWal` and closing all `segments/wal-*.seg` files,
    /// and ONLY THEN releasing `.wal-owner.lock`). Idempotent and serialized across concurrent
    /// callers; also called on [`Drop`].
    pub fn shutdown(&self) {
        let _shutdown_guard = self.shutdown_lock.lock();
        {
            let mut admission = self.admission.lock();
            if !admission.closing {
                admission.closing = true;
                for tx in &self.shards {
                    let _ = tx.send(Input::Shutdown);
                }
            }
        }
        let handles = std::mem::take(&mut *self.threads.lock());
        for handle in handles {
            let _ = handle.join();
        }
        // Close every `ConvoLog` file handle BEFORE releasing `.wal-owner.lock`.
        self.wal_pool.close_all();
        let _ = self.wal_lock.lock().take();
    }

    pub(crate) fn observe_start_holds(&self, holds: &Arc<crate::frontdoor::start_outbox::Outbox>) {
        self.shared.lock().start_holds = Arc::downgrade(holds);
    }

    /// Listen before reading status so a concurrent custody change wakes every subscriber.
    pub fn changed(&self) -> Arc<crate::rt::Changed> { self.shared.lock().changed.clone() }

    /// Atomically subscribe the single local execution driver and return its initial sessions.
    pub fn watch_custody(&self) -> Vec<String> {
        let mut sh = self.shared.lock();
        sh.custody = Some(CustodyChanges::default());
        sh.statuses.keys().cloned().collect()
    }

    /// Coalesced changes including retirements. A subscriber that exceeded its resource share
    /// takes a fresh baseline; the independent multi-reader status notification remains available.
    pub fn take_custody_changes(&self) -> Option<Vec<String>> {
        let mut sh = self.shared.lock();
        let changes = sh.custody.as_mut()?;
        if changes.rescan { return None; }
        changes.bytes = 0;
        Some(changes.ids.drain().collect())
    }

    /// Ownership transition events (`Claimed` on failover election win, `LostLeadership` on step-down).
    pub fn failover_events(&self) -> crate::memory::queue::Receiver<FailoverEvent> {
        self.failover_rx.clone()
    }

    /// Monotonic peer-arrival / peer-trust generation counter used by `drive_session_ownership`
    /// to wake sessions parked on `Unconfirmable` / transient backoff immediately on peer reconnect.
    pub fn peer_generation(&self) -> u64 {
        self.shared.lock().peer_gen
    }

    /// This node's name and Raft member id.
    pub(crate) fn node_name(&self) -> &str { &self.me }

    pub fn identity(&self) -> (String, u64) {
        (self.me.clone(), self.my_id)
    }

    /// Attach or replace the backing conversation store (e.g. after deferred handover store open).
    pub fn set_store(&self, store: Store) {
        self.broadcast(|| Input::SetStore(store.clone()));
    }

    /// Outgoing Raft frames ready to be delivered to peer nodes (over direct `hyper-quic` or relayed reach).
    pub fn outgoing(&self) -> crate::memory::queue::Receiver<Outgoing> {
        self.out_rx.clone()
    }

    /// Whether this node's conversation Raft manager can execute sessions and campaign for
    /// leadership (a non-executable voter can still vote for a remote candidate).
    pub fn can_execute(&self) -> bool { self.executable }

    fn notify_shards_names_updated(&self) -> anyhow::Result<()> {
        let mut rxs = Vec::with_capacity(self.shards.len());
        for tx in &self.shards {
            let (ack_tx, ack_rx) = mpsc::channel();
            tx.send(Input::NamesUpdated(ack_tx)).map_err(|_| anyhow::anyhow!("session WAL stopped"))?;
            rxs.push(ack_rx);
        }
        for rx in rxs {
            rx.recv().context("session WAL stopped during namespace handoff")?;
        }
        Ok(())
    }

    fn change_names(&self, change: NameChange) -> anyhow::Result<Vec<String>> {
        let _op_guard = self.name_op_lock.lock();
        if matches!(change, NameChange::Inventory) {
            anyhow::ensure!(self.names.read().pin.registrar.is_some(), "bind the authenticated name registrar before exporting historical names");
            return Ok(self.wal_pool.inventory());
        }
        if matches!(change, NameChange::Freeze) {
            let mut pin = {
                let mut n = self.names.write();
                anyhow::ensure!(!n.pin.needs_inventory || n.historical.is_some(), "all holders must supply their pre-upgrade names before the registrar delegates");
                anyhow::ensure!(n.pin.registrar.as_deref() == Some(&self.me), "only the original name registrar may freeze its namespace");
                if n.pin.frozen {
                    return Ok(self.wal_pool.inventory());
                }
                n.freezing = true;
                n.pin.clone()
            };
            let _clear_freezing = ClearFreezing(&self.names);
            let mut rxs = Vec::with_capacity(self.shards.len());
            for tx in &self.shards {
                let (reply_tx, reply_rx) = mpsc::channel();
                tx.send(Input::CollectUnfounded(reply_tx)).map_err(|_| anyhow::anyhow!("session WAL stopped"))?;
                rxs.push(reply_rx);
            }
            let mut active_origins: HashMap<String, Option<FrozenOrigin>> = HashMap::new();
            for rx in rxs {
                for (session, origin) in rx.recv().context("session WAL stopped during namespace freeze")? {
                    active_origins.insert(session, origin);
                }
            }
            for (session, slot) in self.wal_pool.all_slots() {
                let origin = if let Some(found) = active_origins.get(&session) {
                    found.clone()
                } else {
                    let saved: SavedConvo = serde_json::from_slice(&self.wal_pool.load_checkpoint_bytes(slot.gid)?)
                        .with_context(|| format!("restore the original WAL checkpoint for {session} before delegating names"))?;
                    anyhow::ensure!(saved.session == session, "the frozen slot for {session} belongs to another history");
                    (!saved.founded.unwrap_or(saved.index > 0) || saved.founding_index.is_some()).then(|| FrozenOrigin {
                        selected: saved.leader_name,
                        digest: saved.genesis.map(|g| g.digest),
                    })
                };
                if let Some(origin) = origin {
                    anyhow::ensure!(!origin.selected.is_empty(), "recover the original selected node for {session} before delegating names");
                    pin.pending.insert(session, origin);
                }
            }
            pin.frozen = true;
            save_atomic(&self.dir.join("name-admission.json"), &serde_json::to_vec(&pin)?)?;
            {
                let mut n = self.names.write();
                n.pin = pin;
                n.required = true;
                n.freezing = false;
            }
            drop(_clear_freezing);
            self.notify_shards_names_updated()?;
            return Ok(self.wal_pool.inventory());
        }

        let mut n = self.names.write();
        let mut pin = n.pin.clone();
        let mut charter = None;
        let mut historical = None;
        match change {
            NameChange::Registrar(name) => {
                anyhow::ensure!(!name.is_empty() && pin.registrar.as_ref().is_none_or(|known| *known == name), "another fleet name registrar is already pinned");
                pin.registrar = Some(name);
            }
            NameChange::Historical { incomplete, reserved } => {
                pin.needs_inventory = true;
                historical = Some((!incomplete).then_some(reserved));
            }
            NameChange::Require(digest) => {
                anyhow::ensure!(pin.registrar.as_deref() != Some(&self.me) || pin.frozen, "the original registrar must capture its unfinished slots before binding its charter");
                anyhow::ensure!(pin.registrar.is_some() && pin.charter.is_none_or(|old| old == digest), "the fleet charter lacks a positive handoff from its pinned authority");
                pin.frozen = true;
                pin.charter = Some(digest);
            }
            NameChange::Install(next) => {
                anyhow::ensure!(pin.registrar.is_some() && pin.charter.is_none_or(|old| old == next.digest), "the original registrar and immutable charter must match");
                anyhow::ensure!(pin.registrar.as_deref() != Some(&self.me) || pin.frozen, "registrar has not durably frozen its earlier namespace");
                if let Some(old) = &n.active {
                    anyhow::ensure!(old.digest == next.digest && old.voters == next.voters && old.reserved == next.reserved, "conflicting certified namespace charter");
                }
                pin.charter = Some(next.digest);
                pin.frozen = true;
                charter = Some(next);
            }
            NameChange::Inventory | NameChange::Freeze => return Ok(self.wal_pool.inventory()),
        }
        if pin != n.pin { save_atomic(&self.dir.join("name-admission.json"), &serde_json::to_vec(&pin)?)?; }
        n.pin = pin;
        n.required = true;
        if let Some(charter) = charter { n.active = Some(charter); }
        if let Some(historical) = historical { n.historical = historical; }
        drop(n);
        self.notify_shards_names_updated()?;
        Ok(Vec::new())
    }

    pub fn set_name_registrar(&self, name: &str) -> anyhow::Result<()> {
        if self.names.read().pin.registrar.as_deref() == Some(name) { return Ok(()); }
        self.change_names(NameChange::Registrar(name.to_owned())).map(drop)
    }

    /// Includes live, fenced, parked and archived identities. The owner serializes the
    /// snapshot with new slot creation after the older unrestricted registrar is fenced.
    pub fn historical_name_inventory(&self) -> anyhow::Result<Vec<String>> { self.change_names(NameChange::Inventory) }

    pub fn guard_legacy_names(&self, incomplete: bool, reserved: impl Into<Arc<BTreeSet<String>>>) -> anyhow::Result<()> {
        self.change_names(NameChange::Historical { incomplete, reserved: reserved.into() }).map(drop)
    }

    pub fn freeze_name_registrar(&self) -> anyhow::Result<Vec<String>> { self.change_names(NameChange::Freeze) }

    pub fn require_name_charter(&self, digest: [u8; 32]) -> anyhow::Result<()> {
        if self.names.read().pin.charter == Some(digest) { return Ok(()); }
        self.change_names(NameChange::Require(digest)).map(drop)
    }

    pub fn name_charter_digest(&self) -> Option<[u8; 32]> { self.names.read().active.as_ref().map(|c| c.digest) }

    pub fn install_name_charter(&self, digest: [u8; 32], voters: Vec<String>, reserved: impl Into<Arc<BTreeSet<String>>>) -> anyhow::Result<()> {
        let mut ids: Vec<_> = voters.iter().map(|n| node_id(n)).collect();
        ids.sort_unstable();
        ids.dedup();
        anyhow::ensure!(ids.len() == voters.len() && ids.len() >= MIN_VOTERS && voters.iter().all(|n| !n.is_empty()), "fleet charter has no distinct fault-tolerant electorate");
        self.change_names(NameChange::Install(Arc::new(NameCharter { digest, voters: ids, reserved: reserved.into() }))).map(drop)
    }

    pub fn require_fleet_roster(&self) { self.shared.lock().needs_roster = true; }

    /// Members enrolled but offline still count in a newly opened session's electorate.
    pub fn note_enrolled<'a>(&self, names: impl IntoIterator<Item = &'a str>) {
        self.shared.lock().enrolled.extend(names.into_iter().filter(|name| !name.is_empty()).map(node_id));
    }

    /// Definitive enrollment removal: removes forgotten learners via `ConfChangeType::RemoveNode`
    /// in `reconcile_learners` and unblocks closed-session retirement without wedging on dead nodes.
    pub fn forget_member(&self, peer: &str) {
        let pid = node_id(peer);
        self.shared.lock().enrolled.remove(&pid);
        if pid != self.my_id {
            self.broadcast(|| Input::ForgetPeer(peer.to_owned()));
        }
        self.peer_unreachable(peer);
        self.set_peer_executor(peer, false);
    }

    pub fn register_members(&self, members: Vec<(String, bool, bool)>) {
        if !members.is_empty() {
            self.note_enrolled(members.iter().map(|(name, _, _)| name.as_str()));
            let payload: Vec<(String, bool, Option<bool>, bool)> = members
                .into_iter()
                .map(|(name, v2, executor)| (name, v2, None, executor))
                .collect();
            self.broadcast(|| Input::RegisterMembers(payload.clone()));
        }
    }

    /// Atomically register connected peers together with their `v2`, `v3`, and `executor` flags so
    /// reconnecting v3 peers never pass through an intermediate non-v3 window that triggers a
    /// fleet-wide snapshot compaction storm.
    pub fn register_members_v3(&self, members: Vec<(String, bool, bool, bool)>) {
        if !members.is_empty() {
            {
                let mut sh = self.shared.lock();
                for (name, _, v3, _) in &members {
                    if name.is_empty() { continue; }
                    let id = node_id(name);
                    sh.enrolled.insert(id);
                    if id != self.my_id {
                        if *v3 {
                            sh.v3_peers.insert(id);
                        } else {
                            sh.v3_peers.remove(&id);
                        }
                    }
                }
            }
            let payload: Vec<(String, bool, Option<bool>, bool)> = members
                .into_iter()
                .map(|(name, v2, v3, executor)| (name, v2, Some(v3), executor))
                .collect();
            self.broadcast(|| Input::RegisterMembers(payload.clone()));
        }
    }

    pub fn register_peers<I, S>(&self, peer_names: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let names: Vec<String> = peer_names.into_iter().map(Into::into).collect();
        self.note_enrolled(names.iter().map(String::as_str));
        self.broadcast(|| Input::RegisterPeers(names.clone()));
    }

    /// Mark a peer temporarily unreachable in every active Raft group.
    pub fn peer_unreachable(&self, peer_name: &str) {
        let pid = node_id(peer_name);
        if pid != self.my_id {
            self.shared.lock().v3_peers.remove(&pid);
        }
        self.broadcast(|| Input::PeerUnreachable(peer_name.to_owned()));
    }

    /// Report whether a snapshot frame bundle for `session` to `peer_name` was accepted by transport.
    pub fn report_snapshot(&self, session: &str, peer_name: &str, arrived: bool) {
        // hyper-raft leaves Snapshot on the follower's durable append response at its install index.
        if arrived { return; }
        if let Ok(tx) = self.shard_tx(session) {
            let _ = tx.send(Input::ReportSnapshot {
                session: session.to_owned(),
                peer_name: peer_name.to_owned(),
                arrived,
            });
        }
    }

    /// Count serialized bytes without retaining them. Reserve the command and its frame scratch
    /// before allocating either. The final send and shutdown marker use the same short lock.
    fn enqueue(&self, session: &str, epoch: u64, rows: Vec<Row>, founding: bool, native_move: Option<MoveIntent>, input: impl FnOnce(Vec<PendingProposal>, usize) -> Input) -> anyhow::Result<()> {
        anyhow::ensure!(rows.iter().all(|row| valid_row(row, session, &self.me, epoch)), "invalid session or ownership in proposal for {session}");
        anyhow::ensure!(super::inbox::session_ok(session.as_bytes()).is_some(), "invalid conversation session id");
        let (genesis_members, genesis_charter) = if founding {
            let n = self.names.read();
            let shared = self.shared.lock();
            let exists = shared.statuses.contains_key(session);
            if let Some(charter) = &n.active {
                if charter.reserved.contains(session) {
                    anyhow::ensure!(exists, "session id was reserved before the fleet charter; recover its original WAL and selected node");
                    let registrar = n.pin.registrar.as_ref().context("original name registrar unavailable for reserved session")?;
                    (vec![node_id(registrar)], None)
                } else { (charter.voters.clone(), Some(charter.digest)) }
            } else if n.required {
                anyhow::ensure!((!n.pin.frozen && !n.freezing) || exists, "fleet name charter is frozen pending verified handoff");
                let registrar = n.pin.registrar.as_ref().context("authenticated fleet name registrar is unavailable")?;
                (vec![node_id(registrar)], None)
            } else {
                anyhow::ensure!(!shared.needs_roster || exists || shared.enrolled.iter().any(|id| *id != self.my_id), "joined fleet membership has not arrived");
                let mut members = shared.enrolled.clone();
                members.insert(self.my_id);
                (members.into_iter().collect(), None)
            }
        } else { (Vec::new(), None) };
        let use_v3 = self.session_uses_v3(session, founding);
        let owner_run = if founding { self.live.with(|l| l.observed_run(self.my_id)).flatten() } else { None };
        let entry = ConvoEntry { process_loss: None, owner_run, reaffirm: false, seal_voters: Vec::new(), genesis_charter, genesis_members, seal: None, opening: founding.then_some(false), session: session.to_owned(), leader: self.me.clone(), epoch, rows, policy: founding.then_some(self.policy), claim_from: None, native_move };
        let raw = if use_v3 { measure_convo_entry_v3(&entry)? } else { crate::memory::queue::json_bytes(&entry) };
        let scratch = if raw > ENTRY_DATA_MAX { ENTRY_DATA_MAX.saturating_mul(2) } else { raw };
        let overhead = size_of::<PendingProposal>() + size_of::<(CommitTag, u64, Instant, usize)>() + size_of::<Sender<anyhow::Result<()>>>();
        let charge = raw.checked_add(scratch).and_then(|n| n.checked_add(overhead)).context("proposal size overflow")?;
        reserve_admission(&self.admission, charge).map_err(anyhow::Error::msg)?;
        let result = (|| -> anyhow::Result<()> {
            let bytes = if use_v3 {
                encode_convo_entry_v3(&entry)?
            } else {
                let mut bytes = Vec::new();
                bytes.try_reserve_exact(raw)?;
                serde_json::to_writer(&mut bytes, &entry)?;
                bytes
            };
            let mut proposal = PendingProposal::from_entry(bytes);
            proposal.reserved_bytes = charge;
            let message = input(vec![proposal], charge);
            let tx = self.shard_tx(session)?;
            let admission = self.admission.lock();
            anyhow::ensure!(!admission.closing, "conversation Raft WAL manager is shutting down");
            tx.send(message).map_err(|_| anyhow::anyhow!("conversation Raft WAL manager stopped"))?;
            Ok(())
        })();
        if result.is_err() {
            release_admission(&self.admission, charge);
            crate::metrics::convo_raft().dropped_proposals.inc();
        }
        result
    }

    /// Non-blocking start (or leadership takeover) of `session`'s WAL-backed Raft group on THIS
    /// node — safe to call from async `hyper-rt` shards without blocking on WAL fsync.
    pub fn start_leader(self: &Arc<Self>, session: &str, epoch: u64, initial_rows: Vec<Row>) {
        let (manager, session) = (self.clone(), session.to_owned());
        crate::rt::spawn(async move {
            let id = session.clone();
            match crate::rt::blocking_in(crate::rt::SHARE_SESSION, move || manager.open_leader(&id, epoch, initial_rows)).await {
                Ok(Ok(_)) => {}
                result => tracing::warn!(%session, ?result, "unable to commit conversation founding operation"),
            }
        });
    }

    /// Start (or take leadership of) `session`'s Raft group on THIS node — called on the runner
    /// where the session is actually started/opened. Persists the election and `initial_rows` to
    /// `segments/wal-*.seg`, elects THIS node as the session's initial Raft leader, and replicates to
    /// all known connected fleet peers.
    pub fn open_leader(&self, session: &str, epoch: u64, initial_rows: Vec<Row>) -> anyhow::Result<GroupStatus> {
        self.open_leader_with_seed(session, epoch, initial_rows, Vec::new())
    }

    pub fn open_leader_with_seed(&self, session: &str, epoch: u64, mut initial_rows: Vec<Row>, fresh_inbox_rows: Vec<Row>) -> anyhow::Result<GroupStatus> {
        if self.status(session).is_none_or(|status| !status.founded) {
            let mut history = self.store().context("conversation store unavailable")?.founding_rows(session, epoch, &self.me)?;
            if !history.is_empty() {
                history.append(&mut initial_rows);
                initial_rows = history;
            } else { initial_rows.extend(fresh_inbox_rows); }
        }
        let (reply_tx, reply_rx) = mpsc::channel();
        self.enqueue(session, epoch, initial_rows, true, None, |encoded, bytes| Input::OpenLeader { policy: self.policy, session: session.to_owned(), epoch, encoded, bytes, reply: Some(reply_tx) })?;
        reply_rx.recv().map_err(|_| anyhow::anyhow!("the conversation Raft owner stopped before opening {session}"))?
    }

    /// Propose new conversation rows for `session` on its leader (split up front to WAL entry
    /// bounds and queued for persistence to `segments/wal-*.seg`). Returns an immediate error if
    /// shutting down, over queued memory bound, stale ownership epoch, non-leader/non-voter, or
    /// encoding fails.
    pub fn propose(&self, session: &str, epoch: u64, rows: Vec<Row>) -> anyhow::Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        {
            let shared = self.shared.lock();
            let st = shared.statuses.get(session).ok_or_else(|| anyhow::anyhow!("session {session} has no available Raft owner"))?;
            if epoch != st.epoch {
                crate::metrics::convo_raft().dropped_proposals.inc();
                anyhow::bail!("stale ownership epoch {epoch} for session {session} (current={})", st.epoch);
            }
            if !st.is_leader || st.owner.as_deref() != Some(self.me.as_str()) {
                crate::metrics::convo_raft().dropped_proposals.inc();
                anyhow::bail!("node {} is not leader/voter for session {session} (leader={:?})", self.me, st.leader_name);
            }
        }
        self.enqueue(session, epoch, rows, false, None, |encoded, bytes| Input::Propose { session: session.to_owned(), epoch, encoded, bytes, leadership_only_cancel: false, recovery_move: false, reply: None })
    }

    /// Synchronous variant of [`Manager::propose`] that waits for **true WAL persistence + Raft
    /// quorum commit + state machine apply** (via `StateMachine::Answer` commit tag), returning
    /// `Err` if this node is not leader/voter, epoch is stale, leadership is lost before commit,
    /// or the commit times out.
    pub fn propose_sync(&self, session: &str, epoch: u64, rows: Vec<Row>) -> anyhow::Result<()> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.enqueue(session, epoch, rows, false, None, |encoded, bytes| Input::Propose { session: session.to_owned(), epoch, encoded, bytes, leadership_only_cancel: false, recovery_move: false, reply: Some(reply_tx) })?;
        reply_rx.recv().map_err(|_| anyhow::anyhow!("the conversation Raft owner stopped before committing for {session}"))?
    }

    /// Durably submit a terminal `Row::Closed` intent for a Raft-managed session.
    /// If this node leads the group, proposes `Row::Closed` directly (even if execution ownership
    /// belonged to an offline peer); otherwise persists a durable pending-close intent and forwards
    /// `KCL1` to all reachable voters so whichever node leads commits close BEFORE any failover
    /// claim can resurrect the session.
    pub fn propose_close(&self, session: &str, at: i64) -> anyhow::Result<()> {
        anyhow::ensure!(super::inbox::session_ok(session.as_bytes()).is_some(), "invalid conversation session id");
        let tx = self.shard_tx(session)?;
        let admission = self.admission.lock();
        anyhow::ensure!(!admission.closing, "conversation Raft WAL manager is shutting down");
        tx.send(Input::Close { session: session.to_owned(), at })
            .map_err(|_| anyhow::anyhow!("conversation Raft WAL manager stopped"))?;
        Ok(())
    }

    /// True when `session` is closed, has a durable pending close intent, or is already retired
    /// in `TerminalGroup`.
    pub fn is_closed_or_terminal(&self, session: &str) -> bool {
        self.wal_pool.has_terminal(session)
            || self.wal_pool.has_pending_close(session)
            || self.shared.lock().statuses.get(session).is_some_and(|s| s.closed)
    }

    /// Explicitly retry reopening a fenced or held conversation Raft group (e.g. on manual Restart).
    pub fn trigger_reopen(&self, session: &str) {
        if let Ok(tx) = self.shard_tx(session) {
            let _ = tx.send(Input::TriggerReopen { session: session.to_owned(), reply: None });
        }
    }

    /// Explicitly retry reopening a fenced or held conversation Raft group and await bounded shard
    /// acknowledgement (plus leaving `recovering` when possible) before continuing (Blockers #6/#7).
    pub async fn trigger_reopen_and_wait(&self, session: &str, max_wait: Duration) {
        let Ok(tx) = self.shard_tx(session) else { return };
        let changed = self.changed();
        let (reply_tx, reply_rx) = futures::channel::oneshot::channel();
        if tx.send(Input::TriggerReopen { session: session.to_owned(), reply: Some(reply_tx) }).is_err() {
            return;
        }
        let _ = crate::rt::timeout(max_wait, async {
            let _ = reply_rx.await;
            loop {
                let notice = changed.listen();
                if self.with_status(session, |s| s.recovering) != Some(true) {
                    return;
                }
                notice.await;
            }
        })
        .await;
    }

    /// Commit the staged destination's exact bytes before it can be elected to activate them.
    /// Also supports an elected Raft leader in leadership limbo (`owner == None`, `owner_term != term`)
    /// so explicit Restart / recovery moves cleanly break limbo and advance `E -> E+1`.
    pub fn move_to(&self, session: &str, target: &str, epoch: u64, digest: String) -> anyhow::Result<()> {
        anyhow::ensure!(valid_digest(&digest), "invalid native move checksum");
        if self.status(session).is_some_and(|s| epoch.checked_add(1) == Some(s.epoch) && s.owner.as_deref() == Some(target) && s.native_move_digest.as_ref() == Some(&digest)) { return Ok(()); }
        let intent = MoveIntent { leadership_only: false, cancel: false, ready: false, epoch, target: target.to_owned(), digest: digest.clone() };
        self.commit_move_intent_inner(session, epoch, intent, true)?;
        anyhow::ensure!(self.request_transfer(session, target, epoch, Some(digest)), "native move no longer owns this session or target is unreachable");
        Ok(())
    }

    pub fn cancel_move(&self, session: &str, epoch: u64, target: &str, digest: String) -> anyhow::Result<()> {
        let leadership_only = digest.is_empty();
        let intent = MoveIntent { leadership_only, cancel: true, epoch, ready: false, target: target.to_owned(), digest };
        self.commit_move_intent_inner(session, epoch, intent, !leadership_only)
    }

    pub fn confirm_native_activation(&self, session: &str, epoch: u64, digest: String) -> anyhow::Result<()> {
        let previous = epoch.checked_sub(1).context("invalid destination epoch")?;
        self.commit_move_intent(session, epoch, MoveIntent { leadership_only: false, cancel: false, epoch: previous, ready: true, target: self.me.clone(), digest })
    }

    fn commit_move_intent(&self, session: &str, epoch: u64, intent: MoveIntent) -> anyhow::Result<()> {
        self.commit_move_intent_inner(session, epoch, intent, false)
    }

    fn commit_move_intent_inner(&self, session: &str, epoch: u64, intent: MoveIntent, recovery_move: bool) -> anyhow::Result<()> {
        let leadership_only_cancel = intent.leadership_only && intent.cancel && !intent.ready;
        let (tx, rx) = mpsc::channel();
        self.enqueue(session, epoch, Vec::new(), false, Some(intent), |encoded, bytes| Input::Propose { session: session.to_owned(), epoch, encoded, bytes, leadership_only_cancel, recovery_move, reply: Some(tx) })?;
        rx.recv().context("native move has not committed")?
    }

    /// Transfer Raft leadership of `session` to peer `to` (or to the best caught-up eligible voter
    /// when `to` is `None`). Promotes a learner target to voter if needed, triggers Raft leadership
    /// transfer (`Input::Transfer`), and waits event-driven with a derived RFC 6298 RTO + election
    /// timeout for leadership to step down / hand off. On timeout, error, or caller cancellation,
    /// commits a `leadership_only` cancel `MoveIntent` so `machine.native_move` never stays wedged.
    pub async fn transfer_leadership(&self, session: &str, to: Option<u64>) -> anyhow::Result<()> {
        struct CancelGuard {
            tx: Sender<Input>,
            session: String,
            target_id: u64,
            from_epoch: u64,
            armed: bool,
        }
        impl Drop for CancelGuard {
            fn drop(&mut self) {
                if self.armed {
                    let _ = self.tx.send(Input::CancelTransfer {
                        session: std::mem::take(&mut self.session),
                        target_id: self.target_id,
                        from_epoch: self.from_epoch,
                    });
                }
            }
        }

        let (reply_tx, reply_rx) = futures::channel::oneshot::channel();
        let target = match to {
            Some(id) => TransferTarget::Id(id),
            None => TransferTarget::BestVoter,
        };
        let tx = self.shard_tx(session)?.clone();
        tx.send(Input::Transfer {
            session: session.to_owned(),
            target,
            epoch: None,
            digest: None,
            reply: reply_tx,
        })
        .map_err(|_| anyhow::anyhow!("conversation Raft shard stopped before transferring {session}"))?;
        let accepted = reply_rx
            .await
            .map_err(|_| anyhow::anyhow!("conversation Raft shard closed before accepting transfer for {session}"))??;
        let mut cancel_guard = CancelGuard {
            tx,
            session: session.to_owned(),
            target_id: accepted.target_id,
            from_epoch: accepted.from_epoch,
            armed: true,
        };
        let explicit_target = to.is_some();
        let changed = self.changed();
        let wait = async {
            loop {
                let notice = changed.listen();
                let st = self
                    .status(session)
                    .ok_or_else(|| anyhow::anyhow!("session Raft group {session} disappeared during leadership transfer"))?;
                if !st.is_leader {
                    if st.leader_id == accepted.target_id && (st.term > accepted.from_term || st.epoch > accepted.from_epoch) {
                        return Ok(());
                    }
                    if st.leader_id != 0 && st.leader_id != accepted.target_id {
                        if explicit_target {
                            anyhow::bail!(
                                "leadership transfer for {session} to {} lost to different leader {}",
                                accepted.target_name,
                                st.leader_id
                            );
                        }
                        if st.term > accepted.from_term || st.epoch > accepted.from_epoch {
                            return Ok(());
                        }
                    }
                    // When `st.leader_id == 0` (stepped down mid-election or lost quorum), keep
                    // watching until the new leader elects or the derived timeout fires.
                }
                if st.is_leader && st.term > accepted.from_term {
                    anyhow::bail!(
                        "leadership transfer for {session} to {} did not complete before term advanced",
                        accepted.target_name
                    );
                }
                if st.is_leader && !self.shared.lock().active_transfers.contains(session) {
                    anyhow::bail!(
                        "leadership transfer for {session} to {} was aborted because target became ineligible",
                        accepted.target_name
                    );
                }
                notice.await;
            }
        };
        match crate::rt::timeout(accepted.timeout, wait).await {
            Ok(Ok(())) => {
                cancel_guard.armed = false;
                Ok(())
            }
            Ok(Err(e)) => Err(e),
            Err(_) => anyhow::bail!(
                "leadership transfer for {session} to {} timed out after {:?}",
                accepted.target_name,
                accepted.timeout
            ),
        }
    }

    #[cfg(test)]
    fn transfer_at(&self, session: &str, target_node: &str, epoch: u64) -> bool {
        self.request_transfer(session, target_node, epoch, None)
    }

    fn request_transfer(&self, session: &str, target_node: &str, epoch: u64, digest: Option<String>) -> bool {
        let Ok(tx) = self.shard_tx(session) else { return false; };
        let (reply_tx, reply_rx) = futures::channel::oneshot::channel();
        if tx
            .send(Input::Transfer {
                epoch: Some(epoch),
                digest,
                session: session.to_owned(),
                target: TransferTarget::Named(target_node.to_owned()),
                reply: reply_tx,
            })
            .is_err()
        {
            return false;
        }
        futures::executor::block_on(reply_rx).ok().and_then(Result::ok).is_some()
    }

    pub async fn begin_move(self: &Arc<Self>, session: &str, target: &str, epoch: u64, digest: &str) -> anyhow::Result<()> {
        let (mgr, id, target, digest) = (self.clone(), session.to_owned(), target.to_owned(), digest.to_owned());
        crate::rt::blocking_in(crate::rt::SHARE_SESSION, move || mgr.move_to(&id, &target, epoch, digest)).await?
    }

    /// Explicitly recover a session from leadership limbo (`s.owner == None`) or a held reopen,
    /// awaiting shard acknowledgement of `TriggerReopen`, then staging the recovery move intent
    /// and transferring/claiming `E -> E+1` on `target` (Blocker #7).
    pub async fn begin_recovery_move(self: &Arc<Self>, session: &str, target: &str, epoch: u64, digest: &str) -> anyhow::Result<()> {
        if self.with_status(session, |s| s.recovering) == Some(true) {
            self.trigger_reopen_and_wait(session, Duration::from_secs(5)).await;
        }
        let (mgr, id, target, digest) = (self.clone(), session.to_owned(), target.to_owned(), digest.to_owned());
        crate::rt::blocking_in(crate::rt::SHARE_SESSION, move || mgr.move_to(&id, &target, epoch, digest)).await?
    }

    /// Observe the destination's activation without taking a blocking place it may itself
    /// need to commit that activation (including an in-place resume on this machine).
    /// CP-T3.2. Told, never timed: it ends on the destination's activation, another owner's
    /// claim, or the old leader's committed word that it gave the hand-over up.
    pub async fn wait_moved(&self, session: &str, target: &str, old_epoch: u64, digest: &str) -> anyhow::Result<()> {
        let next = old_epoch.checked_add(1).context("session epoch overflow")?;
        let changed = self.changed();
        async {
            loop {
                let notice = changed.listen();
                let status = self.status(session).context("session Raft group disappeared during transfer")?;
                let arrived = status.epoch == next && status.owner.as_deref() == Some(target) && status.leader_id == node_id(target) && status.native_move_digest.as_deref() == Some(digest);
                if arrived && status.native_move_ready { return Ok(()); }
                anyhow::ensure!(arrived || status.epoch <= old_epoch || status.owner.is_none(), "another Raft owner claimed session {session} during transfer");
                let given_up = status.epoch == old_epoch && status.abandoned_move.as_ref().is_some_and(|a| a.epoch == old_epoch && a.target == target && a.digest == digest);
                anyhow::ensure!(!given_up, "its old leader gave the hand-over up");
                notice.await;
            }
        }.await.with_context(|| format!("session {session} has not confirmed ownership on {target}"))
    }

    /// Deliver an incoming Raft message for `session` from transport-authenticated `from_node`.
    pub fn step(&self, from_node: &str, session: &str, bytes: &[u8]) -> anyhow::Result<()> {
        anyhow::ensure!(bytes.len() <= WIRE_PART_MAX, "oversized conversation Raft frame");
        self.step_owned(from_node, session, bytes.to_vec())
    }

    pub fn step_owned(&self, from_node: &str, session: &str, bytes: Vec<u8>) -> anyhow::Result<()> {
        anyhow::ensure!(!from_node.is_empty() && super::inbox::session_ok(session.as_bytes()).is_some() && bytes.len() <= WIRE_PART_MAX, "invalid conversation Raft frame");
        let charge = bytes.capacity().saturating_add(from_node.len()).saturating_add(session.len()).saturating_add(size_of::<Input>());
        let tx = self.shard_tx(session)?;
        let mut admission = self.admission.lock();
        // Allow incoming Raft replies (`AppendResponse`, `RequestVote`, etc.) while shard threads
        // are draining during shutdown so in-flight commits and leadership transfers can complete;
        // once shard threads exit and drop `rx`, `tx.send` fails cleanly, and `step_message` refuses
        // creating new groups while `closing` is set.
        anyhow::ensure!(admission.incoming.saturating_add(charge) <= crate::memory::room::share(), "conversation Raft receiver is unavailable or full");
        tx.send(Input::Step { from_node: from_node.to_owned(), session: session.to_owned(), bytes }).map_err(|_| anyhow::anyhow!("conversation Raft WAL manager stopped"))?;
        admission.incoming += charge;
        Ok(())
    }

    /// Test harness only. Drive work whose actual deadline has arrived on the injected clock.
    #[cfg(test)]
    pub fn drive_due(&self) {
        self.broadcast(|| Input::DriveDue);
    }

    #[cfg(test)]
    fn next_timer(&self, timeout: Duration) -> anyhow::Result<Option<u64>> {
        let deadline = Instant::now() + timeout;
        let mut rxs = Vec::with_capacity(self.shards.len());
        for tx in &self.shards {
            let (ask, answer) = mpsc::channel();
            tx.send(Input::NextTimer(ask)).map_err(|_| anyhow::anyhow!("Raft timer shard stopped"))?;
            rxs.push(answer);
        }
        let mut next: Option<u64> = None;
        for rx in rxs {
            let rem = deadline.saturating_duration_since(Instant::now());
            if let Some(t) = rx.recv_timeout(rem)? {
                next = Some(next.map_or(t, |old| old.min(t)));
            }
        }
        Ok(next)
    }

    /// Wait until all currently submitted WAL writes and off-thread snapshots across all shards finish.
    pub fn flush(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut rxs = Vec::with_capacity(self.shards.len());
        for tx in &self.shards {
            let (reply_tx, reply_rx) = mpsc::channel();
            if tx.send(Input::FlushWait(reply_tx)).is_err() {
                return false;
            }
            rxs.push(reply_rx);
        }
        for rx in rxs {
            let rem = deadline.saturating_duration_since(Instant::now());
            if !rx.recv_timeout(rem).unwrap_or(false) {
                return false;
            }
        }
        true
    }

    /// Known Raft leader node name for `session`, derived strictly from active groups (never stale).
    pub fn leader_of(&self, session: &str) -> Option<String> {
        self.shared.lock().statuses.get(session).and_then(|st| st.leader_name.clone())
    }

    /// Detailed Raft status for one `session`.
    pub(crate) fn with_status<T>(&self, session: &str, select: impl FnOnce(&GroupStatus) -> T) -> Option<T> {
        self.shared.lock().statuses.get(session).map(select)
    }

    /// Local custody without copying the complete voter and learner sets for every message.
    pub(crate) fn owned_epoch(&self, session: &str) -> Option<u64> {
        self.with_status(session, |s| (s.founded && !s.recovering && !s.execution_held && s.is_leader && s.owner.as_deref() == Some(s.node.as_str())).then_some(s.epoch)).flatten()
    }

    pub fn status(&self, session: &str) -> Option<GroupStatus> {
        self.shared.lock().statuses.get(session).cloned()
    }

    /// Detailed Raft status for every active session on this node (sorted by session id).
    pub fn all_status(&self) -> Vec<GroupStatus> {
        self.shared.lock().statuses.values().cloned().collect()
    }

    /// Summary counts `(total_groups, leading_groups, following_groups)` for `/healthz/server` in O(1).
    pub fn summary(&self) -> (usize, usize, usize) {
        let sh = self.shared.lock();
        let total = sh.statuses.len();
        let leading = sh.leading_count;
        (total, leading, total.saturating_sub(leading))
    }

    /// Backing local conversation store (holds both locally led sessions and Raft-replicated peer sessions).
    pub fn store(&self) -> Option<Store> {
        self.shared.lock().store.clone()
    }

    #[cfg(test)]
    fn force_compact(&self, session: &str, keep: u64) -> anyhow::Result<()> {
        let (tx, rx) = mpsc::channel();
        self.shard_tx(session)?
            .send(Input::ForceCompact { session: session.to_owned(), keep, reply: tx })
            .map_err(|_| anyhow::anyhow!("manager stopped"))?;
        rx.recv().map_err(|_| anyhow::anyhow!("force_compact: manager stopped"))?
    }

    #[cfg(test)]
    fn inject_raw_proposal(&self, session: &str, raw: Vec<u8>) -> anyhow::Result<()> {
        let (tx, rx) = mpsc::channel();
        self.shard_tx(session)?
            .send(Input::InjectRawProposal { session: session.to_owned(), raw, reply: tx })
            .map_err(|_| anyhow::anyhow!("manager stopped"))?;
        rx.recv().map_err(|_| anyhow::anyhow!("inject_raw_proposal: manager stopped"))?
    }

    #[cfg(test)]
    fn fail_next_persist(&self, session: &str) -> anyhow::Result<()> {
        let (tx, rx) = mpsc::channel();
        self.shard_tx(session)?
            .send(Input::FailNextPersist { session: session.to_owned(), reply: tx })
            .map_err(|_| anyhow::anyhow!("manager stopped"))?;
        rx.recv().map_err(|_| anyhow::anyhow!("fail_next_persist: manager stopped"))?
    }

    /// Test harness only. Writes of this node's groups that became durable so far.
    #[cfg(test)]
    fn durable_writes(&self) -> u64 { self.shared.lock().durable_writes }

    /// Test harness only. Sessions whose group is fenced or reopening.
    #[cfg(test)]
    fn recovering(&self) -> Vec<String> { self.shared.lock().statuses.values().filter(|s| s.recovering).map(|s| s.session.clone()).collect() }

    #[cfg(test)]
    fn snapshot_state(&self, session: &str) -> anyhow::Result<(u32, bool, usize)> {
        let (tx, rx) = mpsc::channel();
        self.shard_tx(session)?
            .send(Input::SnapshotState { session: session.to_owned(), reply: tx })
            .map_err(|_| anyhow::anyhow!("manager stopped"))?;
        rx.recv().map_err(|_| anyhow::anyhow!("snapshot_state: manager stopped"))
    }

    #[cfg(test)]
    fn peer_progress(&self, session: &str, peer_name: &str) -> anyhow::Result<Option<(hyper_raft::progress::ProgressState, bool)>> {
        let (tx, rx) = mpsc::channel();
        self.shard_tx(session)?
            .send(Input::PeerProgress { session: session.to_owned(), peer: node_id(peer_name), reply: tx })
            .map_err(|_| anyhow::anyhow!("manager stopped"))?;
        rx.recv().map_err(|_| anyhow::anyhow!("peer_progress: manager stopped"))
    }
}

/// Why an open or commit at this group can no longer be confirmed by the members it needs, by
/// the detector's verdicts and the fleet's reports so far; `None` while it still can be. Each
/// verdict that changes it drives the group again (`ShardOwner::node_evidence`), so no waiter is
/// timed.
fn unconfirmable(sg: &SessionGroup, replica: &SessionReplica, me: u64, peers: &BTreeMap<u64, String>, executors: &BTreeMap<u64, bool>, witness_peers: &BTreeSet<u64>, unreachable: &BTreeSet<u64>) -> Option<&'static str> {
    if sg.local_disk_slow { return Some("this node's WAL is judged slow"); }
    let able = |p: &u64| *p != me && !unreachable.contains(p) && !sg.membership.lost(*p);
    let conf = replica.configuration();
    let machine = replica.machine();
    if conf.voters.len() > 1 && conf.voters.iter().filter(|v| **v == me || able(v)).count() <= conf.voters.len() / 2 {
        return Some("too few of its voters remain for a quorum");
    }
    let copies = || conf.voters.iter().chain(&conf.learners).chain(&sg.wanted_learners).any(able);
    match machine.founding_barrier {
        // As `reconcile_learners` promotes: reachable executors (and opted-in stateless witnesses),
        // and in a founding group with enrolled `g.members` even when one member is temporarily
        // partitioned/unreachable, so long as a majority can answer.
        FoundingBarrier::VotingFleet if machine.founded => {
            let target = machine.policy.unwrap_or_default().voters();
            let live = peers.keys().chain(&conf.voters).chain(&conf.learners).filter(|p| able(p) && (executors.get(*p) == Some(&true) || witness_peers.contains(*p))).collect::<BTreeSet<_>>();
            let enrolled = machine.genesis.as_ref().filter(|g| !g.members.is_empty() && machine.founding_index.is_some())
                .map_or(0, |g| g.members.iter().filter(|m| **m != me && !live.contains(m) && (executors.get(*m) == Some(&true) || witness_peers.contains(*m))).count());
            if live.len().saturating_add(enrolled).saturating_add(1) < target || live.len().saturating_add(1) <= target / 2 {
                return Some("too few executors remain to form its voters");
            }
        }
        FoundingBarrier::RemoteCopy if !copies() => return Some("no member remains to hold its copy"),
        FoundingBarrier::Local if conf.voters.len() <= 1 && !(conf.learners.is_empty() && sg.wanted_learners.is_empty()) && !copies() => return Some("no member remains to hold its copy"),
        _ => {}
    }
    if !machine.published() && let Some(g) = machine.genesis.as_ref().filter(|_| machine.founding_index.is_some()) {
        let witnesses = g.members.iter().filter(|m| **m == me || sg.genesis_witnesses.contains(*m) || (able(m) && !sg.rejected_witnesses.contains(*m))).count();
        if witnesses <= g.members.len() / 2 { return Some("too few of its name's voters remain to witness it"); }
    }
    None
}

fn settle_committed_tags(session: &str, sg: &mut SessionGroup, replica: &SessionReplica, committed_tags: &mut Vec<ApplyReceipt>, failovers: &mut Vec<FailoverEvent>, admission: &Mutex<AdmissionState>) {
    for (tag, accepted, index) in committed_tags.drain(..) {
        let charge = sg.credits.remove(&tag).unwrap_or(0);
        if accepted && sg.commit_waiters.contains_key(&tag) {
            sg.applied_waiters.push_back((tag, index, charge));
        } else {
            release_admission(admission, charge);
            if let Some(tx) = sg.commit_waiters.remove(&tag) {
                let _ = tx.send(Err(anyhow::anyhow!("session {session} rejected the committed operation at its ownership fence")));
            }
        }
        if sg.pending_claim.as_ref().is_some_and(|(ct, ..)| *ct == tag)
            && let Some((_, new_epoch, term, prev_leader)) = sg.pending_claim.take()
            && accepted && term == replica.term() && replica.is_leader()
        {
            tracing::info!(%session, previous_leader = %prev_leader, new_epoch, term, "committed automatic conversation Raft failover ownership claim");
            failovers.push(FailoverEvent::Claimed {
                session: session.to_owned(),
                new_epoch,
                previous_leader: prev_leader,
                term,
            });
        }
    }
}

/// Reconcile Raft group membership in two safe phases:
/// 1. Add newly discovered fleet peers as learners (`AddLearnerNode`) so they catch up without
///    disrupting commit quorum.
/// 2. When `auto_failover` is enabled (on by default), promote caught-up executors in one joint
///    change to `2f + 1` voters (3 on `>= 3` eligible peers; 1 voter on 1- or 2-node fleets so a
///    single offline peer never stalls a 2-node fleet). Enrolled founding members (`g.members`)
///    can be included even while temporarily partitioned when a majority already holds the log.
///
/// Returns `(proposed_conf_change, member_just_committed)`.
#[allow(clippy::too_many_arguments)]
fn reconcile_learners(
    sg: &mut SessionGroup,
    replica: &mut SessionReplica,
    peers: &BTreeMap<u64, String>,
    unreachable_peers: &BTreeSet<u64>,
    forgotten_peers: &BTreeSet<u64>,
    v2_peers: &BTreeSet<u64>,
    v3_peers: &BTreeSet<u64>,
    executors: &BTreeMap<u64, bool>,
    witness_peers: &BTreeSet<u64>,
    auto_failover: bool,
) -> (bool, bool) {
    if !replica.is_leader() {
        return (false, false);
    }
    if let Some(span) = sg.membership.election() {
        sg.quorum_guard
            .limiter_mut()
            .set_window(span.saturating_mul(super::liveness::EVICTION_WINDOW_MULTIPLIER));
    }
    let mut joined = false;
    if let Some(change) = &sg.changing {
        let done = change.is_done(replica.configuration());
        let span = sg
            .membership
            .election()
            .unwrap_or(super::liveness::FALLBACK_ELECTION_SPAN);
        if !done && change.started_at.elapsed() < span {
            return (false, false);
        }
        joined = done && change.counts_as_joined();
        sg.changing = None;
    }
    if replica.core().raft.has_pending_conf() {
        return (false, joined);
    }
    // Demote/replace any voter whose executor capability was explicitly withdrawn (excluding
    // opted-in stateless witness voters) or that was forgotten.
    // Under `forbid_even_quorum_shrink: true`, NEVER shrink 3 -> 2: either propose ONE atomic
    // `3 -> 3` swap `[AddLearnerNode(member), AddNode(replacement)]` gated by `QuorumGuard`,
    // or hold at 3 and FALL THROUGH so F-02 forgotten-learner removal and Phase 1
    // `wanted_learners` enrollment still run and a 4th replacement can join and catch up!
    let demote_plan = {
        let conf = replica.configuration();
        if conf.voters_outgoing.is_empty() && conf.voters.len() > 1 {
            conf.voters.iter().copied().find(|m| {
                *m != replica.id()
                    && ((executors.get(m) == Some(&false) && !witness_peers.contains(m))
                        || forgotten_peers.contains(m))
            }).map(|member| {
                let fleet: BTreeSet<u64> = peers
                    .keys()
                    .copied()
                    .chain(conf.voters.iter().copied())
                    .chain(conf.learners.iter().copied())
                    .chain(sg.wanted_learners.iter().copied())
                    .collect();
                let (suspect_voters, suspect_peers) =
                    sg.membership.suspect_counts(conf.voters.iter().copied(), replica.id(), fleet);
                let replacement = conf.learners.iter().copied().find(|m| {
                    (executors.get(m) == Some(&true) || witness_peers.contains(m))
                        && !unreachable_peers.contains(m)
                        && !forgotten_peers.contains(m)
                        && replica.caught_up(*m)
                });
                (member, conf.voters.len(), suspect_voters, suspect_peers, replacement)
            })
        } else {
            None
        }
    };
    if let Some((member, voter_count, suspect_voters, suspect_peers, replacement)) = demote_plan {
        let now_ns = sg.membership.shared.now_ns();
        if let Some(replacement) = replacement {
            match sg.quorum_guard.check_eviction(now_ns, voter_count, suspect_voters, suspect_peers) {
                EvictionDecision::Allow => {
                    let reconfigure = ConfChangeV2 {
                        transition: ConfChangeTransition::Auto,
                        changes: vec![
                            ConfChangeSingle { change_type: ConfChangeType::AddLearnerNode, node_id: member },
                            ConfChangeSingle { change_type: ConfChangeType::AddNode, node_id: replacement },
                        ],
                        context: Vec::new(),
                    };
                    if replica.change(Vec::new(), &reconfigure).is_ok() {
                        let _ = sg.quorum_guard.try_evict(now_ns, voter_count, suspect_voters, suspect_peers);
                        sg.eviction_retry_ns = None;
                        sg.changing = Some(InFlightChange {
                            kind: PendingConf::SwapVoter { demote: member, promote: replacement },
                            started_at: Instant::now(),
                        });
                        return (true, joined);
                    }
                }
                EvictionDecision::FrozenSystemic => {
                    sg.eviction_retry_ns = None;
                    tracing::warn!(
                        member,
                        replacement,
                        voters = voter_count,
                        suspect_voters,
                        suspect_peers,
                        "quorum guard froze conversation Raft voter swap due to systemic suspects; holding at {} voters",
                        voter_count
                    );
                }
                EvictionDecision::FrozenBudget => {
                    sg.eviction_retry_ns = sg.quorum_guard.limiter().next_budget_ns();
                    tracing::warn!(
                        member,
                        replacement,
                        voters = voter_count,
                        next_budget_ns = ?sg.eviction_retry_ns,
                        "quorum guard froze conversation Raft voter swap due to eviction rate budget; holding at {} voters",
                        voter_count
                    );
                }
            }
        } else if sg.quorum_guard.check_shrink(voter_count, voter_count.saturating_sub(1), false)
            == ShrinkDecision::Allow
        {
            match sg.quorum_guard.check_eviction(now_ns, voter_count, suspect_voters, suspect_peers) {
                EvictionDecision::Allow => {
                    let reconfigure = ConfChangeV2 {
                        transition: ConfChangeTransition::Implicit,
                        changes: vec![ConfChangeSingle { change_type: ConfChangeType::AddLearnerNode, node_id: member }],
                        context: Vec::new(),
                    };
                    if replica.change(Vec::new(), &reconfigure).is_ok() {
                        let _ = sg.quorum_guard.try_evict(now_ns, voter_count, suspect_voters, suspect_peers);
                        sg.eviction_retry_ns = None;
                        sg.changing = Some(InFlightChange {
                            kind: PendingConf::AddLearners(vec![member]),
                            started_at: Instant::now(),
                        });
                        return (true, joined);
                    }
                }
                EvictionDecision::FrozenSystemic => {
                    sg.eviction_retry_ns = None;
                    tracing::warn!(
                        member,
                        voters = voter_count,
                        suspect_voters,
                        suspect_peers,
                        "quorum guard froze conversation Raft voter demotion due to systemic suspects"
                    );
                }
                EvictionDecision::FrozenBudget => {
                    sg.eviction_retry_ns = sg.quorum_guard.limiter().next_budget_ns();
                    tracing::warn!(
                        member,
                        voters = voter_count,
                        next_budget_ns = ?sg.eviction_retry_ns,
                        "quorum guard froze conversation Raft voter demotion due to eviction rate budget"
                    );
                }
            }
        } else {
            tracing::debug!(
                member,
                voters = voter_count,
                "holding conversation Raft quorum at {} voters until a caught-up replacement learner is ready",
                voter_count
            );
        }
        // Always fall through when holding/frozen so F-02 forgotten-learner removal and
        // Phase 1 `wanted_learners` enrollment still run and new replacements can catch up.
    }
    let conf = replica.configuration();
    // F-02: Remove forgotten peers lingering in `conf.learners` via `ConfChangeType::RemoveNode`
    // instead of leaving dead peers in the configuration forever.
    if conf.voters_outgoing.is_empty() {
        let learners_to_remove: Vec<u64> = conf
            .learners
            .iter()
            .copied()
            .filter(|m| forgotten_peers.contains(m))
            .collect();
        if let Some(&first) = learners_to_remove.first() {
            let batch = ConfChangeV2 {
                transition: ConfChangeTransition::Auto,
                changes: learners_to_remove
                    .iter()
                    .map(|&node_id| ConfChangeSingle { change_type: ConfChangeType::RemoveNode, node_id })
                    .collect(),
                context: Vec::new(),
            };
            if replica.change(Vec::new(), &batch).is_ok() {
                sg.removed_members.extend(learners_to_remove.iter().copied());
                sg.changing = Some(InFlightChange {
                    kind: PendingConf::RemoveNodes(learners_to_remove),
                    started_at: Instant::now(),
                });
                return (true, joined);
            }
            if learners_to_remove.len() > 1
                && replica.change(Vec::new(), &conf_change(first, ConfChangeType::RemoveNode)).is_ok()
            {
                sg.removed_members.insert(first);
                sg.changing = Some(InFlightChange {
                    kind: PendingConf::RemoveNodes(vec![first]),
                    started_at: Instant::now(),
                });
                return (true, joined);
            }
            return (false, joined);
        }
    }
    // Phase 1: add all eligible missing peers as learners in ONE `ConfChangeV2` batch
    // (a single learner uses `Transition::Simple`; 2+ learners use `ConfChangeTransition::Auto`
    // auto-leaving joint consensus so all peers start replicating immediately in one round instead
    // of N serial single-learner additions; falls back to single-learner add if refused).
    let needs_v2 = sg.v2_suffix || replica.machine().chunked_through > sg.compacted || sg.pending_proposals.iter().any(PendingProposal::needs_chunking);
    let needs_v3 = sg.v3_suffix || replica.machine().v3_through > sg.compacted;
    sg.wanted_learners.retain(|m| !conf.learners.contains(m) && !conf.voters.contains(m) && !forgotten_peers.contains(m));
    if conf.voters_outgoing.is_empty() {
        let learners_to_add: Vec<u64> = sg
            .wanted_learners
            .iter()
            .copied()
            .filter(|m| (!needs_v2 || v2_peers.contains(m)) && (!needs_v3 || v3_peers.contains(m)) && !unreachable_peers.contains(m) && !forgotten_peers.contains(m))
            .collect();
        if let Some(&first) = learners_to_add.first() {
            let batch = ConfChangeV2 {
                transition: ConfChangeTransition::Auto,
                changes: learners_to_add
                    .iter()
                    .map(|&node_id| ConfChangeSingle { change_type: ConfChangeType::AddLearnerNode, node_id })
                    .collect(),
                context: Vec::new(),
            };
            if replica.change(Vec::new(), &batch).is_ok() {
                sg.changing = Some(InFlightChange {
                    kind: PendingConf::AddLearners(learners_to_add),
                    started_at: Instant::now(),
                });
                return (true, joined);
            }
            if learners_to_add.len() > 1
                && replica.change(Vec::new(), &conf_change(first, ConfChangeType::AddLearnerNode)).is_ok()
            {
                sg.changing = Some(InFlightChange {
                    kind: PendingConf::AddLearners(vec![first]),
                    started_at: Instant::now(),
                });
                return (true, joined);
            }
            return (false, joined);
        }
    }
    // Phase 2: promote caught-up reachable learners to voters to establish a fault-tolerant
    // odd quorum (`2f + 1`, `Policy::voters`), so leader failure automatically triggers failover.
    // Prioritize executable learners ahead of opted-in stateless witness tie-breakers.
    let target = replica.machine().policy.unwrap_or_default().voters();
    if auto_failover && conf.voters_outgoing.is_empty() && conf.voters.len() < target {
        let needed = target - conf.voters.len();
        let exec_ready = |m: &u64| {
            executors.get(m) == Some(&true)
                && !witness_peers.contains(m)
                && !unreachable_peers.contains(m)
                && !forgotten_peers.contains(m)
                && replica.caught_up(*m)
        };
        let witness_ready = |m: &u64| {
            witness_peers.contains(m)
                && !unreachable_peers.contains(m)
                && !forgotten_peers.contains(m)
                && replica.caught_up(*m)
        };
        let learners: Vec<u64> = conf
            .learners
            .iter()
            .copied()
            .filter(exec_ready)
            .chain(conf.learners.iter().copied().filter(witness_ready))
            .take(needed)
            .collect();
        let machine = replica.machine();
        // The caller has already checked the founding quorum's durable witnesses.
        // Raft must also be able to commit under the incoming session voter configuration.
        let current = conf.voters.iter().filter(|v| **v == replica.leader() || (!unreachable_peers.contains(v) && !forgotten_peers.contains(v) && replica.caught_up(**v))).count();
        let mut candidates = learners.clone();
        if candidates.len() < needed
            && let Some(g) = machine.genesis.as_ref().filter(|g| {
                !g.members.is_empty() && machine.founding_index.is_some() && current + learners.len() > target / 2
            })
        {
            for &v in &g.members {
                if candidates.len() >= needed {
                    break;
                }
                if !conf.voters.contains(&v)
                    && !candidates.contains(&v)
                    && !forgotten_peers.contains(&v)
                    && (executors.get(&v) == Some(&true) || witness_peers.contains(&v))
                    && (!needs_v2 || unreachable_peers.contains(&v) || v2_peers.contains(&v))
                    && (!needs_v3 || unreachable_peers.contains(&v) || v3_peers.contains(&v))
                {
                    candidates.push(v);
                }
            }
        }
        if candidates.len() == needed {
            let changes = candidates.iter().map(|&node_id| ConfChangeSingle { change_type: ConfChangeType::AddNode, node_id }).collect();
            let change = ConfChangeV2 { transition: ConfChangeTransition::Auto, changes, context: Vec::new() };
            if replica.change(Vec::new(), &change).is_ok() {
                sg.changing = Some(InFlightChange {
                    kind: PendingConf::PromoteVoters(candidates),
                    started_at: Instant::now(),
                });
                return (true, joined);
            }
        }
    }
    (false, joined)
}

#[allow(clippy::too_many_arguments)]
fn emit_raft_messages(
    session: &str,
    replica: &SessionReplica,
    messages: Vec<Message>,
    peers: &BTreeMap<u64, String>,
    unreachable_peers: &BTreeSet<u64>,
    v2_peers: &BTreeSet<u64>,
    v3_peers: &BTreeSet<u64>,
    local_exec: bool,
    out: &crate::memory::queue::Sender<Outgoing>,
    snap_bundles: &mut Vec<SnapshotJob>,
    failed_snapshots: &mut Vec<(String, u64)>,
    next_wire_id: &mut u64,
) -> u64 {
    let mut chunk_frames = 0u64;
    for mut m in messages {
        let machine = replica.machine();
        if m.context.is_empty() && let Some(g) = &machine.genesis {
            let durable = machine.may_publish(g) && !m.reject && machine.durable.index >= g.index && m.commit >= g.index && matches!(m.msg_type, MessageType::MsgAppendResponse | MessageType::MsgHeartbeatResponse);
            let witness = durable && machine.name_vote == Some(g.digest);
            m.context.reserve_exact(36);
            m.context.extend_from_slice(if witness { b"KGW2" } else if durable { b"KGA2" } else if machine.published() { b"KGS1" } else { b"KGR1" });
            m.context.extend_from_slice(&g.digest);
        }
        // A former executor keeps voting until its demotion commits; it cannot solicit
        // votes for itself while no local session host can take custody.
        if !local_exec && matches!(m.msg_type, MessageType::MsgRequestVote | MessageType::MsgRequestPreVote) { continue; }
        let to_id = m.to;
        let is_snap = m.msg_type == MessageType::MsgSnapshot;
        if unreachable_peers.contains(&to_id) {
            if is_snap { failed_snapshots.push((session.to_owned(), to_id)); }
            continue;
        }
        if let Some(to_name) = peers.get(&to_id) {
            // A reconnected member may have downgraded since this log suffix was written.
            if !v2_peers.contains(&to_id) && m.entries.iter().any(|e| e.data.starts_with(br#"{"chunk_id":"#)) { continue; }
            if !v3_peers.contains(&to_id) && m.entries.iter().any(|e| is_v3_entry(&e.data)) { continue; }
            let bytes = m.encoded_len();
            let chunked = bytes > WIRE_PART_MAX;
            if chunked && !v2_peers.contains(&to_id) {
                if is_snap { failed_snapshots.push((session.to_owned(), to_id)); }
                continue;
            }
            let id = *next_wire_id;
            *next_wire_id = next_wire_id.wrapping_add(1).max(1);
            if is_snap {
                let parts = if chunked { bytes.div_ceil(WIRE_PART_MAX - WIRE_CHUNK_HDR) } else { 1 };
                let Ok(total) = u32::try_from(parts) else {
                    failed_snapshots.push((session.to_owned(), to_id));
                    continue;
                };
                if chunked { chunk_frames = chunk_frames.saturating_add(u64::from(total)); }
                snap_bundles.push(SnapshotJob { message: m, session: session.to_owned(), to_name: to_name.clone(), path: replica.machine().state_file.clone(), id, total });
            } else {
                let encoded = m.encode_to_vec();
                for bytes in encode_wire_frames(id, encoded) {
                    let _ = out.try_send(Outgoing { session: session.to_owned(), to_id, to_name: to_name.clone(), bytes, is_snapshot: false, snapshot_last: false });
                }
            }
        } else if is_snap {
            failed_snapshots.push((session.to_owned(), to_id));
        }
    }
    chunk_frames
}

/// True when an incumbent still holds execution authority during a disk handover or
/// `leadership_only` transfer (Blocker #7: forbids recovery moves to prevent split-brain).
fn is_execution_held(my_id: u64, sg: &SessionGroup, replica: &SessionReplica) -> bool {
    let recovering = replica.fenced().is_some();
    let leader_id = if recovering { 0 } else { replica.leader() };
    let machine = replica.machine();
    let current_owner = node_id(&machine.leader_name);
    let owner_disk_slow = replica.disk_is_slow(current_owner) || current_owner == my_id && sg.local_disk_slow;
    let leadership_held = machine.native_move.as_ref().is_some_and(|m| {
        m.leadership_only && !m.cancel && m.epoch == machine.epoch && leader_id == node_id(&m.target)
    });
    !recovering
        && machine.published()
        && (leader_id != 0 || sg.held_owner == Some(my_id) && sg.has_process_quorum(replica, my_id))
        && (leader_id != current_owner || machine.owner_term != replica.term() || owner_disk_slow)
        && (sg.held_owner == Some(current_owner) || leadership_held)
        && sg.lost_owner != Some(current_owner)
        && sg.pending_claim.is_none()
}

fn group_status(session: &str, me: &str, my_id: u64, sg: &SessionGroup, replica: &SessionReplica, peers: &BTreeMap<u64, String>) -> GroupStatus {
    let conf = replica.configuration();
    let recovering = replica.fenced().is_some();
    let leader_id = if recovering { 0 } else { replica.leader() };
    let leader_name = peers.get(&leader_id).cloned();
    let machine = replica.machine();
    let native = machine.native_move.as_ref().filter(|m| m.epoch.checked_add(1) == Some(machine.epoch) && m.target == machine.leader_name && valid_digest(&m.digest));
    let name_conflict = sg.conflicting_names(replica);
    #[derive(Deserialize)]
    struct OriginalStart { start_request: Option<String> }
    let conflicting_start_request = name_conflict.then(|| machine.applied_session.as_ref()?.info.as_ref())
        .flatten().and_then(|info| serde_json::from_str::<OriginalStart>(info).ok()?.start_request);
    let current_owner = node_id(&machine.leader_name);
    let owner_disk_slow = replica.disk_is_slow(current_owner) || current_owner == my_id && sg.local_disk_slow;
    let execution_held = is_execution_held(my_id, sg, replica);
    GroupStatus {
        execution_held,
        name_conflict,
        conflicting_start_request,
        recovering,
        native_move_digest: native.map(|m| m.digest.clone()),
        native_move_ready: native.is_some_and(|m| m.ready),
        abandoned_move: machine.abandoned_move.as_ref().filter(|m| m.epoch == machine.epoch)
            .map(|m| AbandonedMove { epoch: m.epoch, target: m.target.clone(), digest: m.digest.clone() }),
        founded: machine.published(),
        closed: machine.closed_at_index.is_some() || sg.pending_close.is_some(),
        session: session.to_owned(),
        node: me.to_owned(),
        node_id: my_id,
        is_leader: !recovering && replica.is_leader(),
        owner: (execution_held || (!recovering && !owner_disk_slow && machine.published() && machine.owner_term == replica.term()
            && leader_id == node_id(&machine.leader_name) && sg.pending_claim.is_none())).then(|| machine.leader_name.clone()),
        committed_owner: (machine.published() && !machine.leader_name.is_empty()).then(|| machine.leader_name.clone()),
        previous_owner: machine.previous_owner.clone(),
        leader_id,
        leader_name,
        term: replica.term(),
        applied: replica.applied().index,
        epoch: replica.machine().epoch,
        voters: conf.voters.clone(),
        learners: conf.learners.clone(),
        witness: replica.is_witness(),
        flapping: sg.membership.flapping_report().is_some_and(|r| r.flapping),
        wedged_peers: sg.membership.wedged_peers(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convo::rows::EventRow;

    #[test]
    fn cp_t32_receipts_are_scoped_to_member_and_elected_term() {
        let first = CommitTag { member: 1, term: 9, sequence: 1 };
        let op = CommitTag { member: 2, term: 9, sequence: 1 };
        assert_ne!(CommitTag::from_entry(&first.context(), 9), Some(op));
        assert_eq!(CommitTag::from_entry(&op.context(), 9), Some(op));
        assert_eq!(CommitTag::from_entry(&op.context(), 10), None);
        assert_eq!(CommitTag::from_entry(&1u64.to_le_bytes(), 9), None);
    }

    #[test]
    fn cp_t32_source_spool_detects_valid_json_corruption_without_changing_wire_frames() -> anyhow::Result<()> {
        use std::io::{Seek as _, Write as _};
        let dir = tempfile::tempdir()?;
        let mut bytes = br#"{"data":"A"#.to_vec();
        bytes.resize(WIRE_PART_MAX + 1, b'x');
        bytes.extend_from_slice(br#""}"#);
        let offset = bytes.iter().position(|&b| b == b'A').context("missing test byte")?;
        let source = SnapshotSource::new(bytes.clone(), &dir.path().join("state"))?;
        let mut send = SnapshotSend { session: "spool".into(), to_name: "peer".into(), to_id: 2, index: 3, term: 1, id: 4, part: 0, total: 2, source };
        let previous_format = encode_wire_frames(send.id, bytes.clone());
        for (i, expected) in previous_format.iter().enumerate() {
            send.part = u32::try_from(i)?;
            anyhow::ensure!(&send.frame()?.bytes == expected);
        }
        let SnapshotSource::Spool { file, .. } = &mut send.source else { anyhow::bail!("expected spilled snapshot"); };
        file.seek(std::io::SeekFrom::Start(u64::try_from(offset)?))?;
        file.write_all(b"B")?;
        *bytes.get_mut(offset).context("missing mutation")? = b'B';
        anyhow::ensure!(serde_json::from_slice::<serde_json::Value>(&bytes).is_ok());
        send.part = 0;
        anyhow::ensure!(send.frame().is_err());
        Ok(())
    }

    #[test]
    fn cp_t32_saturated_snapshot_queue_waits_before_allocating_or_reading_another_frame() -> anyhow::Result<()> {
        use crate::memory::queue::Weigh;
        let dir = tempfile::tempdir()?;
        let frame = Outgoing { session: "queue".into(), to_name: "receiver".into(), to_id: 2, bytes: vec![0; WIRE_PART_MAX], is_snapshot: true, snapshot_last: false };
        // There is free space after the first frame, but too little for the next.
        let (queue, rx) = crate::memory::queue::bounded(&crate::memory::owners::CHANNELS, frame.weight() + WIRE_PART_MAX / 2);
        queue.try_send(frame).map_err(|_| anyhow::anyhow!("cannot fill transport queue"))?;
        let source = SnapshotSource::new(vec![7; 2 * (WIRE_PART_MAX - WIRE_CHUNK_HDR)], &dir.path().join("state"))?;
        let mut send = SnapshotSend { session: "queue".into(), to_name: "receiver".into(), to_id: 2, index: 3, term: 1, id: 4, part: 0, total: 2, source };
        let measured = crate::os::counted::ProcessWindow::begin();
        let before = crate::os::counted::made();
        for _ in 0..65_536 { assert!(!std::hint::black_box(&send).has_credit(&queue)); }
        let after = crate::os::counted::made();
        if let Some(window) = measured { window.report("saturated queue 65536 admission checks"); }
        assert_eq!(before, after, "no allocation or reallocation for a blocked disk frame");
        let measured = crate::os::counted::ProcessWindow::begin();
        let begin = Instant::now();
        for frame in 0..64 {
            drop(rx.try_recv()?);
            anyhow::ensure!(send.has_credit(&queue));
            send.part = frame % 2;
            queue.try_send(send.frame()?).map_err(|_| anyhow::anyhow!("released frame credit was unusable"))?;
        }
        let elapsed = begin.elapsed();
        if let Some(window) = measured {
            window.report("queue disk read, send and release");
            eprintln!("queue transfer: {} frame bytes in {} microseconds", 64 * WIRE_PART_MAX, elapsed.as_micros());
        }
        Ok(())
    }

    #[test]
    fn cp_t32_wal_move_retries_only_its_own_verified_generation() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let from = root.path().join("blue/wal");
        let to = root.path().join("green/wal");
        std::fs::create_dir_all(&from)?;
        let live = wal_lock(&from.join(".wal-owner.lock"))?;
        anyhow::ensure!(move_wal_dir_checked(&from, &to, true).is_err());
        drop(live);
        move_wal_dir_checked(&from, &to, true)?;
        move_wal_dir_checked(&from, &to, true)?;
        std::fs::write(to.join(".wal-generation"), "different")?;
        anyhow::ensure!(move_wal_dir_checked(&from, &to, true).is_err());
        Ok(())
    }

    /// Multi-node fleet harness backed by REAL per-node `hyper-log` WAL files (`convo-raft-NNN.log`)
    /// and REAL Turso conversation `Store`s, routing per-session Raft messages deterministically.
    struct DetectorLinks {
        wire:kiln_sim::Queue<(u64,u64,Vec<u8>)>,
        rng:kiln_sim::Rng,
        flushing:BTreeMap<u64,u64>,
        alarms:BTreeMap<u64,u64>,
        /// The cut the links were last driven across (offline, isolate, broken), which `advance` keeps
        /// driving them across as Raft time passes.
        partition:Option<(Vec<String>,bool,Vec<(u64,u64)>)>,
    }

    /// Waits for `mgr`'s writes to finish while they keep becoming durable. A loaded machine is
    /// slow, which is no failure; a node whose writes stop finishing, or one with a group fenced
    /// or reopening, is.
    fn flushed(mgr: &Manager) -> anyhow::Result<()> {
        let mut seen = mgr.durable_writes();
        let mut since = std::time::Instant::now();
        loop {
            if mgr.flush(TEST_WAIT) { return Ok(()); }
            let recovering = mgr.recovering();
            anyhow::ensure!(recovering.is_empty(), "WAL flush failed: groups recovering {recovering:?}");
            let now = mgr.durable_writes();
            if now != seen {
                seen = now;
                since = std::time::Instant::now();
            }
            anyhow::ensure!(since.elapsed() < HANG, "WAL flush hung: no write became durable in {HANG:?}");
        }
    }

    struct Fleet {
        detector_links:Mutex<DetectorLinks>,
        detector_cut:AtomicBool,
        offline:Mutex<BTreeSet<String>>,
        snapshot_bytes: AtomicU64,
        policy: Policy,
        nodes: BTreeMap<String, (Arc<Manager>, Store, tempfile::TempDir, tempfile::TempDir)>,
    }

    impl Fleet {
        fn new(names: &[&str]) -> anyhow::Result<Self> {
            Self::new_with_policy(names, Policy::default())
        }

        fn new_with_policy(names: &[&str], policy: Policy) -> anyhow::Result<Self> {
            let mut nodes = BTreeMap::new();
            let all: Vec<String> = names.iter().map(|s| (*s).to_owned()).collect();
            for name in &all {
                let (store_dir, store) = crate::convo::store::scratch()?;
                let wal_dir = tempfile::tempdir()?;
                let mgr = Manager::open_with_policy(name.clone(), wal_dir.path(), Some(store.clone()), policy)?;
                mgr.register_peers(all.iter().cloned());
                for p in &all {
                    mgr.mark_peer_v2(p);
                    mgr.set_peer_v3(node_id(p), true);
                    mgr.set_peer_executor(p, true);
                }
                nodes.insert(name.clone(), (mgr, store, store_dir, wal_dir));
            }
            Ok(Self { detector_links:Mutex::new(DetectorLinks{wire:kiln_sim::Queue::new(),rng:kiln_sim::Rng::new(19),flushing:BTreeMap::new(),alarms:BTreeMap::new(),partition:None}), detector_cut:AtomicBool::new(false), offline:Mutex::default(), snapshot_bytes: AtomicU64::new(0), policy, nodes })
        }

        fn add_node(&mut self, name: &str) -> anyhow::Result<()> {
            let (store_dir, store) = crate::convo::store::scratch()?;
            let wal_dir = tempfile::tempdir()?;
            let mgr = Manager::open_with_policy(name.to_owned(), wal_dir.path(), Some(store.clone()), self.policy)?;
            self.nodes.insert(name.to_owned(), (mgr, store, store_dir, wal_dir));
            let all: Vec<String> = self.nodes.keys().cloned().collect();
            for (m, _, _, _) in self.nodes.values() {
                m.register_peers(all.iter().cloned());
                for p in &all {
                    m.mark_peer_v2(p);
                    m.set_peer_v3(node_id(p), true);
                    m.set_peer_executor(p, true);
                }
            }
            Ok(())
        }

        fn while_pumping<T: Send>(&self, call: impl FnOnce() -> anyhow::Result<T> + Send) -> anyhow::Result<T> {
            thread::scope(|scope| {
                let job = scope.spawn(call);
                let until = Instant::now() + HANG;
                let mut pumped = Ok(());
                while !job.is_finished() && Instant::now() < until && pumped.is_ok() { pumped = self.settle(); }
                // A caller waits on its owner's answer, never a timer. One still waiting here is a
                // failure: stopping the owners drops what it waits on, so it wakes and the test fails
                // rather than hangs.
                let stuck = !job.is_finished();
                if stuck { for (mgr, _, _, _) in self.nodes.values() { mgr.shutdown(); } }
                let answer = job.join().map_err(|_| anyhow::anyhow!("fleet operation stopped"))?;
                pumped?;
                anyhow::ensure!(!stuck, "fleet operation was not answered while the fleet was pumped: {:?}", answer.as_ref().err());
                answer
            })
        }

        fn open(&self, node: &str, session: &str, epoch: u64, rows: Vec<Row>) -> anyhow::Result<GroupStatus> {
            self.while_pumping(|| self.mgr(node)?.open_leader(session, epoch, rows))
        }

        fn mgr(&self, name: &str) -> anyhow::Result<&Arc<Manager>> {
            self.nodes.get(name).map(|(m, _, _, _)| m).ok_or_else(|| anyhow::anyhow!("missing node {name}"))
        }

        fn store(&self, name: &str) -> anyhow::Result<&Store> {
            self.nodes.get(name).map(|(_, s, _, _)| s).ok_or_else(|| anyhow::anyhow!("missing store {name}"))
        }

        fn wal_dir(&self, name: &str) -> anyhow::Result<&Path> {
            self.nodes.get(name).map(|(_, _, _, w)| w.path()).ok_or_else(|| anyhow::anyhow!("missing wal_dir {name}"))
        }

        /// Deterministic message-pump + WAL-flush settlement (asserts convergence without sleep loops).
        fn settle(&self) -> anyhow::Result<()> {
            self.settle_except(&[])
        }

        /// Deterministic message-pump + WAL-flush settlement while simulating `offline` nodes
        /// crashed/partitioned (their outgoing messages are dropped and nothing is delivered to them).
        fn settle_except(&self, offline: &[&str]) -> anyhow::Result<()> {
            let healed={
                let mut old=self.offline.lock();
                let healed=old.iter().any(|p|!offline.contains(&p.as_str()));
                old.retain(|p|offline.contains(&p.as_str()));
                for &p in offline {if !old.contains(p){old.insert(p.to_owned());}}
                healed
            };
            if healed && self.detector_cut.swap(false,Ordering::SeqCst) {self.detector_partition(offline,false)?;}
            let mut remaining_deadlines = self.nodes.len();
            for _ in 0..512 {
                for (name, (mgr, _, _, _)) in &self.nodes {
                    if offline.contains(&name.as_str()) {
                        continue;
                    }
                    flushed(mgr).with_context(|| format!("node {name}"))?;
                }
                let mut moved = false;
                for (from, (mgr, _, _, _)) in &self.nodes {
                    if offline.contains(&from.as_str()) {
                        continue;
                    }
                    let rx = mgr.outgoing();
                    while let Ok(msg) = rx.try_recv() {
                        moved = true;
                        if std::env::var_os("KILN_TEST_RAFT_REPAIR").is_some() && let Ok(m)=Message::decode(&msg.bytes) {
                            eprintln!("Raft test {from}->{} {:?} ctx {:?}, idx {}, commit {}, snapshot request {}, offline {:?}",msg.to_name,m.msg_type,m.context.get(..4),m.index,m.commit,m.request_snapshot,offline);
                        }
                        let target_online = !offline.contains(&msg.to_name.as_str());
                        if target_online
                            && let Some((target, _, _, _)) = self.nodes.get(&msg.to_name)
                        {
                            target.step(from, &msg.session, &msg.bytes)?;
                            if msg.is_snapshot { self.snapshot_bytes.fetch_add(u64::try_from(msg.bytes.len())?, Ordering::Relaxed); }
                            if msg.is_snapshot && msg.snapshot_last {
                                mgr.report_snapshot(&msg.session, &msg.to_name, true);
                            }
                        } else if msg.is_snapshot {
                            mgr.report_snapshot(&msg.session, &msg.to_name, false);
                        }
                    }
                }
                if moved {
                    continue;
                }
                if remaining_deadlines > 0 {
                    remaining_deadlines -= 1;
                    self.advance(offline)?;
                    continue;
                }
                return Ok(());
            }
            anyhow::bail!("fleet did not settle within 512 deterministic rounds")
        }

        /// Advance every node to the first real Raft deadline on their common
        /// clock. Deliver votes at that point before the next candidate's draw.
        fn advance(&self,offline:&[&str])->anyhow::Result<()> {
            let online=||self.nodes.iter().filter(|(n,_)| !offline.contains(&n.as_str())).map(|(_,g)|&g.0);
            let mut next=None;
            for m in online() {
                if let Some(t) = m.next_timer(HANG)? { next = Some(next.map_or(t, |old: u64| old.min(t))); }
            }
            if let Some(at)=next {self.links_to(at)?;}
            for m in online() {
                if let Some(at)=next {m.live.set_test_clock(at.max(m.live.now_ns()));}
                m.drive_due();
            }
            Ok(())
        }

        /// Drive the actual node detectors on a virtual link with kernel arrival stamps,
        /// a measurable echo round trip and log flushes. Cut nodes stop sending evidence.
        fn detector_partition(&self, offline: &[&str], isolate: bool) -> anyhow::Result<()> {
            self.detect_until(offline, isolate, || true)
        }

        fn detect_until(&self, offline: &[&str], isolate: bool, observed: impl Fn() -> bool) -> anyhow::Result<()> {
            self.detect_links(offline, isolate, &[], observed)
        }

        fn detect_links(&self, offline: &[&str], isolate: bool, broken: &[(u64,u64)], observed: impl Fn() -> bool) -> anyhow::Result<()> {
            if !offline.is_empty() {
                self.detector_cut.store(true, Ordering::SeqCst);
            }
            self.drive_links(offline, isolate, broken, None, observed)
        }

        /// The time `advance` moves the clock through passes on the detectors' links too, across their
        /// last cut. Skipped in silence, it had every node suspect each peer whose freshness point fell
        /// inside the skip: a fleet-wide silence no test injected.
        fn links_to(&self, at: u64) -> anyhow::Result<()> {
            let Some((offline, isolate, broken)) = self.detector_links.lock().partition.clone() else { return Ok(()) };
            let offline: Vec<&str> = offline.iter().map(String::as_str).collect();
            self.drive_links(&offline, isolate, &broken, Some(at), || true)
        }

        /// Drives the links until the cut is seen and `observed` holds, or, given `until`, through every
        /// wake up to that time.
        fn drive_links(&self, offline: &[&str], isolate: bool, broken: &[(u64,u64)], until: Option<u64>, observed: impl Fn() -> bool) -> anyhow::Result<()> {
            use crate::sim::session_liveness::Beats;
            let links: Vec<_> = self.nodes.iter().map(|(name, (mgr, _, _, _))| (name, mgr)).collect();
            let mut now = links.iter().map(|(_, m)| m.live.now_ns()).max().unwrap_or(1);
            // Keep in-flight proof writes, UDP packets and absolute alarms between
            // fault transitions. Dropping those here would itself simulate another cut.
            let mut network=self.detector_links.lock();
            if until.is_none() {
                network.partition = Some((offline.iter().map(|n| (*n).to_owned()).collect(), isolate, broken.to_vec()));
            }
            let DetectorLinks{wire,rng,flushing,alarms,..}=&mut *network;
            // Driven to a time, the links already carry their cut.
            let mut warm = until.is_some();
            for (_,m) in &links {alarms.insert(m.my_id,now);}
            let due_limit = now + u64::try_from(Duration::from_secs(60).as_nanos())?;
            loop {
                let alarm = alarms.values().min().copied();
                let arrival = wire.next_at().map(|d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
                let next = alarm.into_iter().chain(arrival).min();
                match until {
                    Some(at) if next.is_none_or(|t| t > at) => return Ok(()),
                    Some(_) => {}
                    None => anyhow::ensure!(now < due_limit, "virtual detectors did not observe the partition"),
                }
                let next = next.context("no detector wake")?;
                now = now.max(next) + if Some(next) == alarm { rng.below(20_000) } else { 0 };
                let mut arrived = BTreeMap::<u64, Vec<(u64, u64, Vec<u8>)>>::new();
                while let Some((stamp, (from, to, data))) = wire.pop_due(Duration::from_nanos(now)) {
                    arrived.entry(to).or_default().push((from, u64::try_from(stamp.as_nanos())?, data));
                }
                for (name, mgr) in &links {
                    mgr.live.set_test_clock(now);
                    let id = mgr.my_id;
                    if warm && offline.contains(&name.as_str()) && !isolate {
                        alarms.remove(&id);
                        continue;
                    }
                    let packets = arrived.remove(&id).unwrap_or_default();
                    if alarms.get(&id).is_some_and(|at| *at > now) && packets.is_empty() {
                        continue;
                    }
                    let mut beat = Beats::default();
                    let mut disk_changed = false;
                    let mut timed_peers = Vec::new();
                    let next = mgr
                        .live
                        .with(|l| {
                            if flushing.get(&id).is_some_and(|at| now >= *at + 2_000_000)
                                && let Some(start) = flushing.remove(&id)
                            {
                                l.on_durable(hyper_liveness::Write::Liveness, start, now);
                            }
                            for (from, stamp, data) in packets {
                                let unmeasured = l.round_trip(from).is_none_or(|r| r.samples() == 0);
                                let old_cfg = l.report(from).map(|r| r.configurations);
                                if l.on_heartbeat(from, &data, stamp, &mut beat).is_ok()
                                    && ((unmeasured && l.round_trip(from).is_some_and(|r| r.samples() > 0))
                                        || old_cfg != l.report(from).map(|r| r.configurations))
                                {
                                    timed_peers.push(from);
                                }
                            }
                            if let Some(due) = l.wake()
                                && now >= due
                            {
                                l.on_wait(due, now);
                            }
                            let was_slow = l.own_disk_slow();
                            l.poll(now, &mut beat);
                            disk_changed = l.own_disk_slow() != was_slow;
                            l.wake()
                        })
                        .flatten();
                    if disk_changed {
                        mgr.live.notify(crate::liveness::Event::LocalDisk);
                    }
                    if beat.flush {
                        flushing.entry(id).or_insert(now);
                    }
                    for c in beat.changes {
                        mgr.live.notify(crate::liveness::Event::Change(c));
                    }
                    for peer in timed_peers {
                        mgr.live.notify(crate::liveness::Event::Timing(peer));
                    }
                    for (to, data) in beat.messages {
                        if broken.contains(&(id,to)) {continue;}
                        if warm
                            && let Some((peer, _)) = links.iter().find(|(_, m)| m.my_id == to)
                            && (offline.contains(&name.as_str()) != offline.contains(&peer.as_str()))
                        {
                            continue;
                        }
                        anyhow::ensure!(
                            wire.push(Duration::from_nanos(now + 200_000), (id, to, data)),
                            "sim network full"
                        );
                    }
                    if !warm {
                        for (_, peer) in &links {
                            if peer.my_id != id {
                                mgr.live.notify(crate::liveness::Event::Timing(peer.my_id));
                            }
                        }
                    }
                    if let Some(at) = next
                        .into_iter()
                        .chain(flushing.get(&id).map(|s| s + 2_000_000))
                        .filter(|t| *t > now)
                        .min()
                    {
                        alarms.insert(id, at);
                    } else {
                        alarms.remove(&id);
                    }
                }
                if !warm {
                    warm = links.iter().all(|(_, m)| {
                        links.iter().all(|(_, other)| {
                            if other.my_id == m.my_id || broken.contains(&(other.my_id,m.my_id)) || other.live.with(|l| l.report(m.my_id).is_none()) == Some(true) {
                                return true;
                            }
                            m.live.with(|l| {
                                l.report(other.my_id).is_none_or(|r| {
                                    r.freshness.is_some()
                                        && r.judged
                                        && l.flush_tail().is_some()
                                        && (broken.contains(&(m.my_id, other.my_id))
                                            || l.round_trip(other.my_id).is_some_and(|rt| rt.samples() > 0))
                                        && matches!(l.trust(other.my_id), Some(hyper_timing::Trust::Trusted { .. }))
                                })
                            }) == Some(true)
                        })
                    });
                } else if until.is_none() {
                    let complete = links
                        .iter()
                        .filter(|(n, _)| isolate == offline.contains(&n.as_str()))
                        .all(|(_, m)| {
                            links
                                .iter()
                                .filter(|(n, _)| isolate != offline.contains(&n.as_str()))
                                .all(|(_, peer)| {
                                    m.live.with(|l| {
                                        l.trust(peer.my_id)
                                            .is_none_or(|trust| trust == hyper_timing::Trust::Suspected)
                                    }) == Some(true)
                                })
                        });
                    if complete && observed() {
                        for (_, m) in links {
                            m.drive_due();
                        }
                        return Ok(());
                    }
                }
            }
        }

        fn elect_survivor(&self, offline: &[&str], session: &str) -> anyhow::Result<()> {
            self.detector_partition(offline, false)?;
            let until = Instant::now() + HANG;
            loop {
                self.settle_except(offline)?;
                if self
                    .nodes
                    .iter()
                    .filter(|(n, _)| !offline.contains(&n.as_str()))
                    .any(|(n, g)| {
                        g.0.status(session)
                            .is_some_and(|s| s.is_leader && s.owner.as_ref() == Some(n))
                    })
                {
                    return Ok(());
                }
                anyhow::ensure!(
                    Instant::now() < until,
                    "surviving quorum did not commit its custody: {:?}",
                    self.nodes.iter().map(|(n, g)| (n, g.0.status(session))).collect::<Vec<_>>()
                );
                self.advance(offline)?;
            }
        }
    }

    fn user_event(session: &str, seq: u64, text: &str) -> Row {
        Row::Event(Box::new(EventRow {
            session: session.into(),
            id: format!("ev-{seq}"),
            seq,
            at: 1000 + i64::try_from(seq).unwrap_or(0),
            parent: None,
            by: Some("user:ada".into()),
            kind: "user".into(),
            level: None,
            tool: None,
            status: None,
            text: text.into(),
            body: serde_json::json!({"id": format!("ev-{seq}"), "seq": seq, "at": 1000, "body": {"kind": "user", "text": text}}).to_string(),
        }))
    }

    #[test]
    fn session_started_on_laptop_b_elects_laptop_b_as_raft_leader_and_replicates_across_fleet() -> anyhow::Result<()> {
        let fleet = Fleet::new(&["laptop-a", "laptop-b", "laptop-c", "server"])?;

        let open_row = Row::Session {
            session: "sess-1".into(),
            info: Some(r#"{"id":"sess-1","target":"agent:laptop-b"}"#.into()),
            meta: None,
            state: None,
            changes: None,
            epoch: Some(1),
            open: true,
            at: 1000,
        };
        let st = fleet.open("laptop-b", "sess-1", 1, vec![open_row.clone()])?;
        anyhow::ensure!(st.is_leader && st.leader_name.as_deref() == Some("laptop-b"), "laptop-b must be initial Raft leader: {st:?}");

        let ev = user_event("sess-1", 1, "hello from laptop-b");
        fleet.store("laptop-b")?.put(vec![open_row, ev.clone()]);
        fleet.mgr("laptop-b")?.propose("sess-1", 1, vec![ev])?;
        fleet.settle()?;

        for peer in ["laptop-a", "laptop-c", "server"] {
            let pst = fleet.mgr(peer)?.status("sess-1").ok_or_else(|| anyhow::anyhow!("{peer} missing sess-1 Raft group"))?;
            anyhow::ensure!(!pst.is_leader && pst.leader_name.as_deref() == Some("laptop-b"), "{peer} must follow laptop-b: {pst:?}");
            fleet.store(peer)?.sync()?;
            let kept = fleet.store(peer)?.kept("sess-1", 10)?.ok_or_else(|| anyhow::anyhow!("{peer} store missing replicated sess-1"))?;
            anyhow::ensure!(kept.events.iter().any(|e| e.text == "hello from laptop-b"), "{peer} missing replicated event: {:?}", kept.events);
        }
        Ok(())
    }

    #[test]
    fn independent_sessions_keep_independent_raft_leaders_on_their_owning_nodes() -> anyhow::Result<()> {
        let fleet = Fleet::new(&["laptop-a", "laptop-b", "server"])?;
        fleet.open("laptop-b", "sess-on-b", 1, vec![user_event("sess-on-b", 1, "b work")])?;
        fleet.open("laptop-a", "sess-on-a", 1, vec![user_event("sess-on-a", 1, "a work")])?;
        fleet.settle()?;

        anyhow::ensure!(fleet.mgr("laptop-a")?.leader_of("sess-on-b").as_deref() == Some("laptop-b"));
        anyhow::ensure!(fleet.mgr("laptop-b")?.leader_of("sess-on-b").as_deref() == Some("laptop-b"));
        anyhow::ensure!(fleet.mgr("server")?.leader_of("sess-on-b").as_deref() == Some("laptop-b"));

        anyhow::ensure!(fleet.mgr("laptop-a")?.leader_of("sess-on-a").as_deref() == Some("laptop-a"));
        anyhow::ensure!(fleet.mgr("laptop-b")?.leader_of("sess-on-a").as_deref() == Some("laptop-a"));
        anyhow::ensure!(fleet.mgr("server")?.leader_of("sess-on-a").as_deref() == Some("laptop-a"));

        fleet.store("laptop-a")?.sync()?;
        fleet.store("laptop-b")?.sync()?;
        fleet.store("server")?.sync()?;
        let a_kept = fleet.store("laptop-a")?.kept("sess-on-b", 10)?;
        anyhow::ensure!(a_kept.as_ref().is_some_and(|k| k.events.len() == 1), "laptop-a sess-on-b kept={a_kept:?}");
        let b_kept = fleet.store("laptop-b")?.kept("sess-on-a", 10)?;
        anyhow::ensure!(b_kept.as_ref().is_some_and(|k| k.events.len() == 1), "laptop-b sess-on-a kept={b_kept:?}");
        anyhow::ensure!(fleet.store("server")?.kept("sess-on-a", 10)?.is_some() && fleet.store("server")?.kept("sess-on-b", 10)?.is_some());
        Ok(())
    }

    #[test]
    fn cp_t32_stale_abc_and_expanded_abcde_directories_share_one_name_quorum() -> anyhow::Result<()> {
        let fleet = Fleet::new(&["a","b","c","d","e"])?;
        let voters: Vec<String> = ["a","b","c"].into_iter().map(str::to_owned).collect();
        let charter = [9;32];
        for (manager, _, _, _) in fleet.nodes.values() {
            manager.set_name_registrar("original-registrar")?;
            manager.install_name_charter(charter, voters.clone(), BTreeSet::new())?;
        }
        // D/E are new enrolled executors. They cannot count as substitute name witnesses
        // even if their local directory regards CDE as a majority of ABCDE.
        for node in ["c","d","e"] {
            let m = fleet.mgr(node)?;
            m.register_peers(["a","b","c","d","e"]);
            anyhow::ensure!(m.install_name_charter([8;32], ["c","d","e"].into_iter().map(str::to_owned).collect(), BTreeSet::new()).is_err());
        }
        let session = "explicit-across-rosters";
        let minority = fleet.mgr("d")?.clone();
        let pending = thread::spawn(move || minority.open_leader(session, 1, vec![user_event(session, 1, "CDE")]));
        let until = Instant::now() + HANG;
        while fleet.store("c")?.kept(session, 1)?.is_none_or(|k| k.events.is_empty()) && Instant::now() < until { fleet.settle_except(&["a","b"])?; }
        anyhow::ensure!(!pending.is_finished() && fleet.mgr("d")?.status(session).is_some_and(|st| !st.founded), "a disjoint directory majority acknowledged the id");
        let majority = fleet.mgr("a")?.clone();
        let winner = thread::spawn(move || majority.open_leader(session, 1, vec![user_event(session, 1, "AB")]));
        let until = Instant::now() + HANG;
        while !winner.is_finished() && Instant::now() < until { fleet.settle_except(&["c","d","e"])?; }
        winner.join().map_err(|_| anyhow::anyhow!("charter owner stopped"))??;
        // The provisional founder is told once it hears the winner: no timer answers it. Its
        // groups beat once the detector has measured their links.
        fleet.detector_partition(&[], false)?;
        let until = Instant::now() + HANG;
        while !pending.is_finished() && Instant::now() < until { fleet.settle()?; }
        anyhow::ensure!(pending.is_finished(), "the provisional founder must be told once it hears the winner");
        anyhow::ensure!(pending.join().map_err(|_| anyhow::anyhow!("provisional founder stopped"))?.is_err());
        Ok(())
    }

    #[test]
    fn cp_t32_name_freeze_preserves_historic_singletons_and_refuses_new_reserved_ids() -> anyhow::Result<()> {
        let (_db, db) = crate::convo::store::scratch()?;
        let wal = tempfile::tempdir()?;
        let original = Manager::open_for_host("registrar", wal.path(), Some(db.clone()), Policy::default(), true)?;
        anyhow::ensure!(original.open_leader("unbound", 1, vec![]).is_err());
        original.set_name_registrar("registrar")?;
        original.open_leader("historic", 1, vec![])?;
        let reserved: BTreeSet<_> = original.freeze_name_registrar()?.into_iter().collect();
        anyhow::ensure!(reserved.contains("historic"));
        original.shutdown();
        let original = Manager::open_for_host("registrar", wal.path(), Some(db), Policy::default(), true)?;
        anyhow::ensure!(original.open_leader("new-during-cutoff", 1, vec![]).is_err());
        let voters: Vec<String> = ["a","b","c"].into_iter().map(str::to_owned).collect();
        let digest = [4;32];
        original.install_name_charter(digest, voters.clone(), reserved.clone())?;
        anyhow::ensure!(original.status("historic").is_some_and(|s| s.founded));
        let fleet = Fleet::new(&["a","b","c"])?;
        for (member, _, _, _) in fleet.nodes.values() {
            member.set_name_registrar("registrar")?;
            member.require_name_charter(digest)?;
            member.install_name_charter(digest, voters.clone(), reserved.clone())?;
        }
        anyhow::ensure!(fleet.mgr("a")?.open_leader("historic", 1, vec![]).is_err());
        Ok(())
    }

    #[test]
    fn cp_t32_pre_cutoff_start_absent_from_signed_history_reuses_its_original_opening() -> anyhow::Result<()> {
        let fleet = Fleet::new(&["a","b","c","registrar"])?;
        for (m,_,_,_) in fleet.nodes.values() { m.set_name_registrar("registrar")?; }
        let session = "cutoff-before-registrar-contact";
        let original = fleet.mgr("a")?.clone();
        let opening = thread::spawn(move || original.open_leader(session, 1, vec![user_event(session, 1, "original prompt")]));
        let until = Instant::now() + HANG;
        while fleet.store("c")?.kept(session, 1)?.is_none_or(|s| s.events.is_empty()) && Instant::now() < until {
            fleet.settle_except(&["registrar"])?;
        }
        anyhow::ensure!(!opening.is_finished());
        let reserved: BTreeSet<_> = fleet.mgr("registrar")?.freeze_name_registrar()?.into_iter().collect();
        anyhow::ensure!(!reserved.contains(session));
        let digest = [17;32];
        let voters: Vec<_> = ["a","b","c"].into_iter().map(str::to_owned).collect();
        // C will receive the sealed log before receiving its signed directory.
        for name in ["a","b"] { fleet.mgr(name)?.install_name_charter(digest, voters.clone(), reserved.clone())?; }
        while !opening.is_finished() && Instant::now() < until { fleet.settle_except(&["registrar"])?; }
        let status = opening.join().map_err(|_| anyhow::anyhow!("founder stopped"))??;
        anyhow::ensure!(status.founded && status.owner.as_deref() == Some("a"));
        fleet.mgr("c")?.install_name_charter(digest, voters, reserved)?;
        fleet.settle_except(&["registrar"])?;
        anyhow::ensure!(fleet.mgr("c")?.status(session).is_some_and(|st| st.founded));
        for name in ["a","b","c"] {
            anyhow::ensure!(fleet.store(name)?.kept(session, 3)?.is_some_and(|s| s.events.len() == 1 && s.events.iter().all(|e| e.text == "original prompt")));
        }
        Ok(())
    }

    #[test]
    fn cp_t32_registrar_freeze_pins_the_origin_of_an_unvoted_wal_slot() -> anyhow::Result<()> {
        let fleet = Fleet::new(&["original", "registrar"])?;
        for (m,_,_,_) in fleet.nodes.values() { m.set_name_registrar("registrar")?; }
        let selected = fleet.mgr("original")?.clone();
        let session = "opening-at-cutoff";
        let opening = thread::spawn(move || selected.open_leader(session, 1, vec![user_event(session, 1, "selected")]));
        let deadline = Instant::now() + HANG;
        while fleet.store("original")?.kept(session, 1)?.is_none_or(|s| s.events.is_empty()) && Instant::now() < deadline {
            anyhow::ensure!(fleet.mgr("original")?.flush(HANG));
        }
        let original_status = fleet.mgr("original")?.status(session).context("opening local slot")?;
        let registrar = fleet.mgr("registrar")?;
        let mut beat = hyper_raft::proto::message(node_id("registrar"), MessageType::MsgHeartbeat);
        beat.from = node_id("original");
        beat.term = original_status.term;
        registrar.step("original", session, &beat.encode_to_vec())?;
        anyhow::ensure!(registrar.flush(HANG));
        anyhow::ensure!(registrar.historical_name_inventory()?.iter().any(|s| s == session));
        let reserved: BTreeSet<_> = registrar.freeze_name_registrar()?.into_iter().collect();
        let digest = [2;32];
        let voters: Vec<_> = ["a","b","c"].into_iter().map(str::to_owned).collect();
        for (m,_,_,_) in fleet.nodes.values() { m.install_name_charter(digest, voters.clone(), reserved.clone())?; }
        let pinned: NamePin = serde_json::from_slice(&std::fs::read(fleet.wal_dir("registrar")?.join("name-admission.json"))?)?;
        anyhow::ensure!(pinned.pending.get(session).is_some_and(|p| p.selected == "original" && p.digest.is_none()));
        while !opening.is_finished() && Instant::now() < deadline { fleet.settle()?; }
        anyhow::ensure!(opening.join().map_err(|_| anyhow::anyhow!("original founder stopped"))??.founded);
        anyhow::ensure!(fleet.store("registrar")?.kept(session, 1)?.is_some_and(|s| s.events.first().is_some_and(|e| e.text == "selected")));
        Ok(())
    }

    #[test]
    fn cp_t32_conflicting_founders_cannot_publish_the_same_session_id() -> anyhow::Result<()> {
        if std::env::var_os("KILN_TEST_RAFT_REPAIR").is_some() {
            let _ = tracing_subscriber::fmt().with_env_filter("kiln::convo::raft=debug").with_test_writer().try_init();
        }
        let fleet = Fleet::new(&["a", "b", "c"])?;
        let session = "same-explicit-id";
        let run = |name: &'static str| -> anyhow::Result<_> {
            let mgr = fleet.mgr(name)?.clone();
            Ok(thread::spawn(move || mgr.open_leader(session, 1, vec![user_event(session, 1, name)])))
        };
        let first = run("a")?;
        let other = run("b")?;
        let until = Instant::now() + HANG;
        // Let both selected candidates commit their independent index/term locally.
        for node in ["a","b"] {
            while fleet.store(node)?.kept(session, 8)?.is_none_or(|s| s.events.is_empty()) && Instant::now() < until { anyhow::ensure!(fleet.mgr(node)?.flush(HANG)); }
            anyhow::ensure!(fleet.mgr(node)?.status(session).is_some_and(|st| !st.founded));
        }
        while !first.is_finished() && Instant::now() < until { fleet.settle_except(&["b"])?; }
        first.join().map_err(|_| anyhow::anyhow!("first founder stopped"))??;
        fleet.settle()?;
        anyhow::ensure!(other.join().map_err(|_| anyhow::anyhow!("other founder stopped"))?.is_err());
        let until = Instant::now() + HANG;
        while !fleet.mgr("b")?.status(session).is_some_and(|s| s.owner.as_deref() == Some("a")) && Instant::now() < until { fleet.settle()?; }
        let loser = fleet.mgr("b")?.status(session);
        anyhow::ensure!(loser.as_ref().is_some_and(|s| s.founded && s.owner.as_deref() == Some("a")), "rejected founder failed to reconcile: {loser:?}, winner {:?}", fleet.mgr("a")?.status(session));
        anyhow::ensure!(fleet.store("b")?.kept(session, 8)?.is_some_and(|s| s.events.len() == 1 && s.events.iter().all(|e| e.text == "a")));
        anyhow::ensure!(fleet.store("c")?.kept(session, 8)?.is_some_and(|s| s.events.iter().all(|e| e.text == "a")));
        let winner = fleet.mgr("a")?.clone();
        let sending = thread::spawn(move || winner.propose_sync(session, 1, vec![user_event(session, 2, "after repair")]));
        let until = Instant::now() + HANG;
        while !sending.is_finished() && Instant::now() < until { fleet.settle()?; }
        sending.join().map_err(|_| anyhow::anyhow!("winner stopped during follow-up"))??;
        fleet.settle()?;
        anyhow::ensure!(fleet.store("b")?.kept(session, 8)?.is_some_and(|s|
            s.events.iter().map(|e| e.text.as_str()).eq(["a", "after repair"])), "repaired follower did not apply the winner's next entry");
        Ok(())
    }

    #[test]
    fn cp_t32_three_distinct_origins_report_conflict_when_all_name_votes_split() -> anyhow::Result<()> {
        let fleet = Fleet::new(&["a","b","c"])?;
        let session = "three-simultaneous-origins";
        let voters: Vec<_> = ["a","b","c"].into_iter().map(str::to_owned).collect();
        let mut opens = Vec::new();
        for (name, (manager, _, _, _)) in &fleet.nodes {
            manager.set_name_registrar("registrar")?;
            manager.install_name_charter([6;32], voters.clone(), BTreeSet::new())?;
            let (m, name) = (manager.clone(), name.clone());
            opens.push(thread::spawn(move || m.open_leader(session, 1, vec![user_event(session, 1, &name)])));
        }
        let deadline = Instant::now() + HANG;
        for (manager, store, _, _) in fleet.nodes.values() {
            while store.kept(session, 1)?.is_none_or(|k| k.events.is_empty()) && Instant::now() < deadline { anyhow::ensure!(manager.flush(HANG)); }
        }
        while opens.iter().any(|op| !op.is_finished()) && Instant::now() < deadline { fleet.settle()?; }
        for opening in opens {
            let answer = opening.join().map_err(|_| anyhow::anyhow!("founder stopped"))?;
            anyhow::ensure!(answer.as_ref().is_err_and(|e| e.to_string().contains("conflicting starts")), "unexpected result {answer:?}");
        }
        for (manager, _, _, _) in fleet.nodes.values() {
            anyhow::ensure!(manager.status(session).is_some_and(|s| !s.founded) && manager.admission.lock().queued_bytes == 0);
        }
        Ok(())
    }

    #[test]
    fn cp_t32_replaced_database_with_same_wal_point_and_different_genesis_is_rebuilt() -> anyhow::Result<()> {
        let (_dir_a, db_a) = crate::convo::store::scratch()?;
        let (_dir_b, db_b) = crate::convo::store::scratch()?;
        let wal_a = tempfile::tempdir()?;
        let wal_b = tempfile::tempdir()?;
        let session = "same-index-and-term";
        let a = Manager::open("a", wal_a.path(), Some(db_a.clone()))?;
        let b = Manager::open("b", wal_b.path(), Some(db_b.clone()))?;
        a.open_leader(session, 1, vec![user_event(session, 1, "A")])?;
        b.open_leader(session, 1, vec![user_event(session, 1, "B")])?;
        a.shutdown();
        b.shutdown();
        anyhow::ensure!(db_a.raft_projection_frontier(session)? == db_b.raft_projection_frontier(session)?);
        anyhow::ensure!(db_a.raft_projection_origin(session)? != db_b.raft_projection_origin(session)?);
        let recovered = Manager::open("a", wal_a.path(), Some(db_b.clone()))?;
        anyhow::ensure!(recovered.status(session).is_some_and(|s| s.founded));
        anyhow::ensure!(db_b.raft_projection_origin(session)? == db_a.raft_projection_origin(session)?);
        anyhow::ensure!(db_b.kept(session, 2)?.is_some_and(|s| s.events.len() == 1 && s.events.iter().all(|e| e.text == "A")));
        Ok(())
    }

    #[test]
    fn cp_t32_historical_guard_survives_restart_while_established_session_runs() -> anyhow::Result<()> {
        let (_db, db) = crate::convo::store::scratch()?;
        let wal = tempfile::tempdir()?;
        let m = Manager::open_for_host("registrar", wal.path(), Some(db.clone()), Policy::default(), true)?;
        m.set_name_registrar("registrar")?;
        m.open_leader("known", 1, Vec::new())?;
        let previous = Arc::new(BTreeSet::from(["old-name".to_owned()]));
        m.guard_legacy_names(true, previous.clone())?;
        anyhow::ensure!(m.open_leader("unknown", 1, Vec::new()).is_err() && m.freeze_name_registrar().is_err());
        m.propose_sync("known", 1, vec![user_event("known", 2, "quorum established")])?;
        m.guard_legacy_names(false, previous.clone())?;
        anyhow::ensure!(m.open_leader("old-name", 1, Vec::new()).is_err());
        m.open_leader("available", 1, Vec::new())?;
        let names: BTreeSet<_> = m.freeze_name_registrar()?.into_iter().collect();
        m.install_name_charter([11;32], ["a","b","c"].into_iter().map(str::to_owned).collect(), names)?;
        m.shutdown();
        let reopened = Manager::open_for_host("registrar", wal.path(), Some(db), Policy::default(), true)?;
        anyhow::ensure!(reopened.name_charter_digest().is_none() && reopened.status("known").is_some_and(|s| s.founded));
        anyhow::ensure!(reopened.open_leader("new-without-cache", 1, Vec::new()).is_err());
        Ok(())
    }

    #[test]
    fn cp_t32_founder_and_first_message_wait_for_remote_durable_commit() -> anyhow::Result<()> {
        let fleet = Fleet::new(&["a", "b"])?;
        let source = fleet.mgr("a")?.clone();
        let session = "sess-bootstrap-receipt";
        let opening = thread::spawn(move || source.open_leader(session, 1, vec![user_event(session, 1, "open")]));
        let deadline = Instant::now() + HANG;
        while fleet.store("a")?.kept(session, 10)?.is_none_or(|s| s.events.is_empty()) && Instant::now() < deadline {
            anyhow::ensure!(fleet.mgr("a")?.flush(HANG));
        }
        anyhow::ensure!(fleet.mgr("a")?.status(session).is_some_and(|st| !st.founded) && !opening.is_finished(), "local apply alone exposed or acknowledged founding");
        while !opening.is_finished() && Instant::now() < deadline { fleet.settle()?; }
        opening.join().map_err(|_| anyhow::anyhow!("founder stopped"))??;
        let source = fleet.mgr("a")?.clone();
        let sending = thread::spawn(move || source.propose_sync(session, 1, vec![user_event(session, 2, "first")]));
        let deadline = Instant::now() + HANG;
        while fleet.store("a")?.kept(session, 10)?.is_none_or(|s| s.events.len() < 2) && Instant::now() < deadline {
            anyhow::ensure!(fleet.mgr("a")?.flush(HANG));
        }
        anyhow::ensure!(!sending.is_finished(), "local apply alone acknowledged the first message");
        while !sending.is_finished() && Instant::now() < deadline { fleet.settle()?; }
        sending.join().map_err(|_| anyhow::anyhow!("sender stopped"))??;
        anyhow::ensure!(fleet.store("b")?.kept(session, 10)?.is_some_and(|s| s.events.iter().any(|e| e.text == "first")));
        Ok(())
    }

    #[test]
    fn cp_t32_two_charter_voters_can_open_a_session_without_the_third_or_the_registrar() -> anyhow::Result<()> {
        let voters = ["a", "b", "c"];
        let fleet = Fleet::new_with_policy(&voters, Policy { auto_failover: true, ..Policy::default() })?;
        for (mgr, _, _, _) in fleet.nodes.values() {
            mgr.set_name_registrar("bootstrap")?;
            mgr.install_name_charter([7; 32], voters.iter().map(|v| (*v).to_owned()).collect(), BTreeSet::new())?;
            mgr.peer_unreachable("b");
        }
        let session = "two-charter-voters";
        let selected = fleet.mgr("c")?;
        let status = thread::scope(|scope| -> anyhow::Result<GroupStatus> {
            let opening = scope.spawn(|| selected.open_leader(session, 0, vec![user_event(session, 1, "offline opening")]));
            let deadline = Instant::now() + HANG;
            while !opening.is_finished() && Instant::now() < deadline { fleet.settle_except(&["b"])?; }
            opening.join().map_err(|_| anyhow::anyhow!("founder stopped"))?
        })?;
        anyhow::ensure!(status.founded && status.is_leader && status.owner.as_deref() == Some("c") && status.voters.len() == 3, "fresh group={status:?}");
        fleet.settle_except(&["b"])?;
        anyhow::ensure!(fleet.store("a")?.kept(session, 1)?.is_some_and(|s| s.events.iter().any(|e| e.text == "offline opening")));
        anyhow::ensure!(fleet.mgr("b")?.status(session).is_none(), "offline node received session traffic");
        Ok(())
    }

    #[test]
    fn cp_t32_third_executor_enrolled_after_founding_joins_the_session_quorum() -> anyhow::Result<()> {
        let mut fleet = Fleet::new_with_policy(&["a","b"], Policy { auto_failover: true, ..Policy::default() })?;
        let session = "late-voter";
        fleet.open("b", session, 1, vec![user_event(session, 1, "on b")])?;
        let before = fleet.mgr("b")?.status(session).context("missing founding group")?;
        anyhow::ensure!(before.voters.len() == 1 && before.owner.as_deref() == Some("b"));
        fleet.add_node("c")?;
        let until = Instant::now() + HANG;
        while fleet.mgr("b")?.status(session).is_none_or(|s| s.voters.len() != 3) && Instant::now() < until { fleet.settle()?; }
        fleet.settle()?;
        for name in ["a","b","c"] {
            let st = fleet.mgr(name)?.status(session).context("new voter has no session")?;
            anyhow::ensure!(st.founded && st.voters.len() == 3 && st.owner.as_deref() == Some("b"), "late voter {name} has {st:?}");
        }
        anyhow::ensure!(fleet.store("c")?.kept(session, 8)?.is_some_and(|s| s.events.len() == 1));
        Ok(())
    }

    #[test]
    fn cp_t32_storage_only_members_replicate_without_becoming_executor_voters() -> anyhow::Result<()> {
        let fleet = Fleet::new_with_policy(&["owner", "replica", "worker"], Policy { auto_failover: true, ..Policy::default() })?;
        for (mgr, _, _, _) in fleet.nodes.values() { mgr.set_peer_executor("replica", false); }
        fleet.open("owner", "sess-storage-vote", 1, vec![user_event("sess-storage-vote", 1, "replicated")])?;
        fleet.settle()?;
        let status = fleet.mgr("owner")?.status("sess-storage-vote").context("missing group")?;
        anyhow::ensure!(status.voters == [node_id("owner")] && status.learners.contains(&node_id("replica")));
        anyhow::ensure!(!fleet.mgr("owner")?.transfer_at("sess-storage-vote", "replica", 1));
        anyhow::ensure!(fleet.store("replica")?.kept("sess-storage-vote", 10)?.is_some_and(|s| s.events.len() == 1));
        Ok(())
    }

    #[test]
    fn cp_t32_in_place_recovery_keeps_elected_node_and_claims_a_new_epoch() -> anyhow::Result<()> {
        let fleet = Fleet::new(&["a"])?;
        let session = "resume-in-place";
        fleet.open("a", session, 1, vec![user_event(session, 1, "resume here")])?;
        let manager = fleet.mgr("a")?;
        let digest = "e".repeat(64);
        fleet.while_pumping(|| manager.move_to(session, "a", 1, digest.clone()))?;
        fleet.settle()?;
        let status = manager.status(session).context("missing in-place recovery")?;
        anyhow::ensure!(status.is_leader && status.epoch == 2 && !status.native_move_ready);
        fleet.while_pumping(|| manager.confirm_native_activation(session, 2, digest.clone()))?;
        let manager = manager.clone();
        crate::rt::block_on(async move { manager.wait_moved(session, "a", 1, &digest).await })
    }

    #[test]
    fn cp_t32_a_disk_handoff_and_one_bad_path_cannot_transfer_the_providers_epoch() -> anyhow::Result<()> {
        use hyper_timing::Trust;
        let fleet=Fleet::new_with_policy(&["a","b","c"],Policy{auto_failover:true, ..Policy::default()})?;
        let session="bad-path-during-disk-handoff";
        let (a,b,c)=(fleet.mgr("a")?,fleet.mgr("b")?,fleet.mgr("c")?);
        let opened=fleet.open("b",session,1,vec![user_event(session,1,"original")])?;
        fleet.settle()?;
        fleet.detector_partition(&[],false)?;
        let broken=[(b.my_id,a.my_id)];
        fleet.detect_links(&[],false,&broken,|| a.live.with(|l|l.trust(b.my_id))==Some(Some(Trust::Suspected))
            && c.live.with(|l|matches!(l.trust(b.my_id),Some(Trust::Trusted{..})))==Some(true))?;
        b.live.report_io(0,None,Some(b.live.now_ns()));
        fleet.detect_links(&[],false,&broken,|| b.live.with(|l|l.own_disk_slow())==Some(true) && c.live.with(|l|l.disk_slow(b.my_id))==Some(Some(true)))?;
        let until=Instant::now() + HANG;
        loop {
            fleet.settle()?;
            let (tx, rx) = mpsc::channel();
            a.shard_tx(session)?.send(Input::ProcessRefusal(session.into(), c.my_id, tx)).map_err(|_| anyhow::anyhow!("A stopped"))?;
            if rx.recv_timeout(HANG)? {break;}
            anyhow::ensure!(Instant::now()<until,"C did not attest its continuing trust of B: A {:?}, B {:?}, C {:?}",a.status(session),b.status(session),c.status(session));
        }
        let incumbent=b.status(session).context("missing incumbent")?;
        anyhow::ensure!(a.status(session).is_some_and(|s|s.is_leader && s.epoch==opened.epoch));
        anyhow::ensure!(incumbent.execution_held && incumbent.owner.as_deref()==Some("b") && incumbent.epoch==opened.epoch,"{incumbent:?}");
        anyhow::ensure!(a.owned_epoch(session).is_none());
        // Losing B itself changes C's verdict. Its parked watch must wake the new
        // leader, which still needs a fresh majority before the held execution can move.
        b.live.report_io(0,None,None);
        fleet.elect_survivor(&["b"],session)?;
        anyhow::ensure!([a,c].iter().any(|m|m.owned_epoch(session)==opened.epoch.checked_add(1)));
        Ok(())
    }

    #[test]
    fn cp_t32_a_disk_handoff_releases_no_provider_or_receipt_and_restores_its_epoch() -> anyhow::Result<()> {
        let fleet = Fleet::new_with_policy(&["a","b","c"],Policy { auto_failover: true, ..Policy::default() })?;
        let session = "disk-handoff";
        let owner = fleet.mgr("a")?;
        let opened = fleet.open("a", session, 1, vec![user_event(session,1,"prior receipt")])?;
        fleet.settle()?;
        fleet.detector_partition(&[],false)?;
        let peers = [fleet.mgr("b")?, fleet.mgr("c")?];
        let disk_observed = |slow| {
            owner.live.with(|l| l.own_disk_slow()) == Some(slow)
                && peers.iter().all(|peer| peer.live.with(|l| l.disk_slow(owner.my_id)) == Some(Some(slow)))
        };
        owner.live.report_io(0, None, Some(owner.live.now_ns()));
        fleet.detect_until(&[], false, || disk_observed(true))?;
        fleet.settle()?;
        let old = owner.status(session).context("missing original owner")?;
        anyhow::ensure!(old.execution_held && !old.is_leader && old.owner.as_deref()==Some("a") && old.epoch==opened.epoch, "{old:?}");
        anyhow::ensure!(owner.owned_epoch(session).is_none());
        anyhow::ensure!(owner.propose_sync(session,opened.epoch,vec![user_event(session,2,"held")]).is_err());
        for other in ["b","c"] {
            let ledger = fleet.mgr(other)?.status(session).context("missing held replica")?;
            anyhow::ensure!(ledger.execution_held && ledger.owner.as_deref()==Some("a") && ledger.epoch==opened.epoch, "{ledger:?}");
        }
        owner.live.report_io(0, None, None);
        fleet.detect_until(&[], false, || disk_observed(false))?;
        fleet.settle()?;
        let restored = owner.status(session).context("missing restored owner")?;
        anyhow::ensure!(restored.is_leader && !restored.execution_held && owner.owned_epoch(session)==Some(opened.epoch), "{restored:?}");
        Ok(())
    }

    #[test]
    fn cp_t32_native_move_waits_for_the_elected_destinations_activation_receipt() -> anyhow::Result<()> {
        let fleet = Fleet::new(&["a", "b", "c"])?;
        let session = "sess-native-move";
        fleet.open("a", session, 1, vec![user_event(session, 1, "ready")])?;
        fleet.settle()?;
        let digest = "a".repeat(64);
        fleet.detector_partition(&[],false)?;
        fleet.while_pumping(|| fleet.mgr("a")?.move_to(session, "b", 1, digest.clone()))?;
        fleet.settle()?;
        let target = fleet.mgr("b")?.status(session).context("destination session")?;
        anyhow::ensure!(target.is_leader && target.epoch == 2 && target.native_move_digest == Some(digest.clone()) && !target.native_move_ready);
        let source = fleet.mgr("a")?.clone();
        let expected = digest.clone();
        let waiting = thread::spawn(move || crate::rt::block_on(async move { source.wait_moved(session, "b", 1, &expected).await }));
        let b = fleet.mgr("b")?.clone();
        let acknowledge = thread::spawn(move || -> anyhow::Result<()> {
            anyhow::ensure!(b.confirm_native_activation(session, 2, "b".repeat(64)).is_err(), "wrong native digest cannot open custody");
            b.confirm_native_activation(session, 2, digest)
        });
        let until = Instant::now() + HANG;
        while !acknowledge.is_finished() && Instant::now() < until { fleet.settle()?; }
        acknowledge.join().map_err(|_| anyhow::anyhow!("destination receipt task stopped"))??;
        fleet.settle()?;
        waiting.join().map_err(|_| anyhow::anyhow!("source move waiter stopped"))??;
        Ok(())
    }

    /// CP-T3.2. The old leader gives a hand-over up once its target can't be reached and commits
    /// that it did: the source's wait ends on that word, told rather than timed, and every member
    /// of the session learns it.
    #[test]
    fn cp_t32_the_old_leader_commits_giving_a_hand_over_up_and_its_waiter_is_told() -> anyhow::Result<()> {
        let fleet = Fleet::new(&["a", "b", "c"])?;
        let session = "sess-given-up";
        fleet.open("a", session, 1, vec![user_event(session, 1, "ready")])?;
        fleet.settle()?;
        // Measured links: the leader beats, so its followers learn each commit.
        fleet.detector_partition(&[], false)?;
        fleet.settle()?;
        let digest = "a".repeat(64);
        let intent = MoveIntent { leadership_only: false, cancel: false, ready: false, epoch: 1, target: "b".into(), digest: digest.clone() };
        fleet.mgr("a")?.peer_unreachable("b");
        thread::scope(|scope| -> anyhow::Result<()> {
            let job = scope.spawn(|| fleet.mgr("a")?.commit_move_intent(session, 1, intent));
            let until = Instant::now() + HANG;
            while !job.is_finished() && Instant::now() < until {
                fleet.settle_except(&["b"])?;
            }
            anyhow::ensure!(job.is_finished(), "commit_move_intent must complete while b is unreachable");
            job.join().map_err(|_| anyhow::anyhow!("commit_move_intent stopped"))?
        })?;
        let source = fleet.mgr("a")?.clone();
        let expected = digest.clone();
        let waiting = thread::spawn(move || crate::rt::block_on(async move { source.wait_moved(session, "b", 1, &expected).await }));
        let until = Instant::now() + HANG;
        while !waiting.is_finished() && Instant::now() < until { fleet.settle_except(&["b"])?; }
        anyhow::ensure!(waiting.is_finished(), "the source's wait must end on its committed word");
        let told = waiting.join().map_err(|_| anyhow::anyhow!("source move waiter stopped"))?;
        anyhow::ensure!(told.as_ref().is_err_and(|e| format!("{e:#}").contains("gave the hand-over up")), "the wait must say the hand-over was given up: {told:?}");
        let member = fleet.mgr("c")?.status(session).context("member status")?;
        anyhow::ensure!(member.abandoned_move == Some(AbandonedMove { epoch: 1, target: "b".into(), digest }), "every member learns it: {member:?}");
        Ok(())
    }

    /// An open waits on what decides it, never a timer: once the one member that could hold its
    /// copy is unreachable, it's answered at once that no member remains to hold it.
    #[test]
    fn cp_t32_an_open_is_answered_once_no_member_remains_to_hold_its_copy() -> anyhow::Result<()> {
        let fleet = Fleet::new(&["a", "b"])?;
        let session = "sess-no-copy";
        let opener = fleet.mgr("a")?.clone();
        let opening = thread::spawn(move || opener.open_leader(session, 1, vec![user_event(session, 1, "first")]));
        fleet.mgr("a")?.peer_unreachable("b");
        let until = Instant::now() + HANG;
        while !opening.is_finished() && Instant::now() < until {
            fleet.mgr("a")?.drive_due();
            thread::sleep(TEST_POLL);
        }
        anyhow::ensure!(opening.is_finished(), "the open must be answered on the event");
        let answer = opening.join().map_err(|_| anyhow::anyhow!("opener stopped"))?;
        anyhow::ensure!(answer.as_ref().is_err_and(|e| format!("{e:#}").contains("no member remains to hold its copy")), "{answer:?}");
        Ok(())
    }

    /// CP-T3.2. A session's group promotes to 2f + 1 voters of its configured f, at least 3, as a
    /// ZooKeeper ensemble is sized; a policy written before `faults` existed reads as f = 1, and an
    /// unset f writes nothing new.
    #[test]
    fn cp_t32_voters_are_two_f_plus_one_of_the_configured_faults() -> anyhow::Result<()> {
        anyhow::ensure!(Policy::default().voters() == 3);
        anyhow::ensure!(Policy { auto_failover: true, faults: Some(2) }.voters() == 5);
        anyhow::ensure!(Policy { auto_failover: true, faults: Some(0) }.voters() == MIN_VOTERS);
        let older: Policy = serde_json::from_str(r#"{"auto_failover":true}"#)?;
        anyhow::ensure!(older.faults.is_none() && older.voters() == 3);
        anyhow::ensure!(serde_json::to_string(&Policy { auto_failover: true, faults: None })? == r#"{"auto_failover":true}"#);
        Ok(())
    }

    #[test]
    fn leadership_transfers_when_session_moves_to_another_runner() -> anyhow::Result<()> {
        let fleet = Fleet::new(&["laptop-a", "laptop-b", "laptop-c"])?;
        fleet.open("laptop-b", "sess-move", 1, vec![user_event("sess-move", 1, "before move")])?;
        fleet.settle()?;
        anyhow::ensure!(fleet.mgr("laptop-a")?.leader_of("sess-move").as_deref() == Some("laptop-b"));

        fleet.detector_partition(&[], false)?;
        let digest = "a".repeat(64);
        fleet.while_pumping(|| {
            let mgr = fleet.mgr("laptop-b")?.clone();
            mgr.move_to("sess-move", "laptop-c", 1, digest.clone())
        })?;
        fleet.settle()?;

        let c_status = fleet.mgr("laptop-c")?.status("sess-move").ok_or_else(|| anyhow::anyhow!("laptop-c missing group"))?;
        anyhow::ensure!(
            c_status.is_leader && c_status.leader_name.as_deref() == Some("laptop-c") && c_status.owner.as_deref() == Some("laptop-c") && c_status.epoch == 2,
            "laptop-c must lead and own execution at epoch 2 after move: {c_status:?}"
        );
        fleet.mgr("laptop-c")?.propose("sess-move", 2, vec![user_event("sess-move", 2, "after move")])?;
        fleet.settle()?;

        fleet.store("laptop-a")?.sync()?;
        let kept = fleet.store("laptop-a")?.kept("sess-move", 10)?.ok_or_else(|| anyhow::anyhow!("laptop-a missing moved session"))?;
        anyhow::ensure!(kept.events.iter().any(|e| e.text == "after move"), "new leader's write must replicate to laptop-a: {:?}", kept.events);
        Ok(())
    }

    /// Exercises the exact production restart & WAL replay path against a REAL Turso `Store`:
    /// entries committed to `convo-raft-000.log` survive shutdown (joining the owner thread) and
    /// replay idempotently into a backing `Store` on reopen even if `Store` lagged behind the WAL.
    #[test]
    fn wal_persists_entries_and_recovers_into_real_store_after_node_restart() -> anyhow::Result<()> {
        let wal_dir = tempfile::tempdir()?;
        let wal_path = crate::convo::wal::segment_path(&wal_dir.path().join("segments"), 1);
        let (_sdir1, store_1) = crate::convo::store::scratch()?;

        let committed_before = {
            let mgr = Manager::open("laptop-b", wal_dir.path(), Some(store_1.clone()))?;
            let st = mgr.open_leader("sess-wal", 3, vec![user_event("sess-wal", 1, "persisted-1")])?;
            anyhow::ensure!(st.is_leader && st.applied >= 2, "initial entry must commit to WAL: {st:?}");
            mgr.propose("sess-wal", 3, vec![user_event("sess-wal", 2, "persisted-2")])?;
            anyhow::ensure!(mgr.flush(HANG), "WAL flush timed out");
            let st2 = mgr.status("sess-wal").ok_or_else(|| anyhow::anyhow!("missing status before restart"))?;
            anyhow::ensure!(st2.applied > st.applied, "second entry must advance applied in WAL: {st2:?}");
            anyhow::ensure!(wal_path.exists() && std::fs::metadata(&wal_path)?.len() > crate::convo::wal::SEGMENT_HEADER_LEN, "wal-00000000000000000001.seg must exist on disk");
            let applied = st2.applied;
            mgr.shutdown();
            anyhow::ensure!(mgr.threads.lock().is_empty() && mgr.wal_lock.lock().is_none(), "all shard worker threads must be joined and WAL lock released before restart");
            applied
        };

        // Reopen against a fresh Turso Store (proving WAL replay `replaying = true` restores every
        // committed row directly into Store without any test-only `mem_rows` path!).
        let (_sdir2, store_2) = crate::convo::store::scratch()?;
        let mgr_after = Manager::open("laptop-b", wal_dir.path(), Some(store_2.clone()))?;
        anyhow::ensure!(mgr_after.flush(HANG), "WAL reopen flush timed out");
        store_2.sync()?;
        let st_after = mgr_after.status("sess-wal").ok_or_else(|| anyhow::anyhow!("sess-wal missing after WAL restart"))?;
        anyhow::ensure!(st_after.is_leader && st_after.applied >= committed_before, "recovered leader must preserve WAL index (before={committed_before}): {st_after:?}");
        anyhow::ensure!(st_after.epoch == 4, "re-elected owner must fence the prior process epoch: {st_after:?}");
        let kept = store_2.kept("sess-wal", 10)?.ok_or_else(|| anyhow::anyhow!("Store missing WAL-replayed session"))?;
        anyhow::ensure!(kept.events.len() == 2, "both WAL-committed entries must replay into real Store: {:?}", kept.events);
        Ok(())
    }

    /// Verifies that an off-thread, wire-chunked full-history snapshot captures the EXACT committed
    /// state at `applied` (`seq == 0..=320`, all `Row::Record` lines + byte mark, all `Row::Inbox`
    /// rows), NEVER leaks uncommitted future rows written ahead to the leader's `Store`, and splits
    /// cleanly across `KRC1` wire chunks (`<= sync::wire::PART`).
    #[test]
    fn lagging_peer_catches_up_full_history_via_chunked_off_thread_snapshot_after_compaction() -> anyhow::Result<()> {
        let mut fleet = Fleet::new(&["laptop-b"])?;
        let total_events: u64 = 320;
        let open_row = Row::Session {
            session: "sess-hist".into(),
            info: Some(r#"{"id":"sess-hist","target":"agent:laptop-b"}"#.into()),
            meta: None,
            state: None,
            changes: None,
            epoch: Some(1),
            open: true,
            at: 1000,
        };
        let record_rows = vec![
            Row::Record(Box::new(RecordRow {
                session: "sess-hist".into(),
                source: "claude-transcript-1".into(),
                n: 0,
                end: 42,
                line: r#"{"type":"user","text":"first line"}"#.into(),
                kept: None,
            })),
            Row::Record(Box::new(RecordRow {
                session: "sess-hist".into(),
                source: "claude-transcript-1".into(),
                n: 1,
                end: 98,
                line: r#"{"type":"assistant","text":"second line"}"#.into(),
                kept: None,
            })),
        ];
        let inbox_rows = vec![
            Row::Inbox(Box::new(InboxRow {
                session: "sess-hist".into(),
                family: "inbox-heads".into(),
                key: b"sess-hist".to_vec(),
                value: Some(br#"{"epoch":1,"moved":false}"#.to_vec()),
            })),
            Row::Inbox(Box::new(InboxRow {
                session: "sess-hist".into(),
                family: "inbox".into(),
                key: b"sess-hist/msg-id-1".to_vec(),
                value: Some(br#"{"epoch":1,"digest":"abc"}"#.to_vec()),
            })),
        ];
        let mut initial = vec![open_row];
        initial.extend(record_rows);
        initial.extend(inbox_rows);
        fleet.store("laptop-b")?.put(initial.clone());
        fleet.open("laptop-b", "sess-hist", 1, initial)?;

        // Write seq == 0..=320 with ~2 KiB payloads so the full snapshot exceeds WIRE_PART_MAX
        // (512 KiB) and exercises multi-frame `KRC1` chunked MsgSnapshot transport!
        let pad = "p".repeat(1800);
        for seq in 0..=total_events {
            let ev = user_event("sess-hist", seq, &format!("msg-{seq}-{pad}"));
            fleet.store("laptop-b")?.put(vec![ev.clone()]);
            fleet.mgr("laptop-b")?.propose("sess-hist", 1, vec![ev])?;
        }
        fleet.settle()?;

        // Simulate the harness tee writing an UNCOMMITTED future event + Closed row directly into
        // the leader's Store ahead of Raft: the snapshot taken at `applied` MUST NOT leak them!
        fleet.store("laptop-b")?.put(vec![
            user_event("sess-hist", 999, "uncommitted-future-row"),
            Row::Closed { session: "sess-hist".into(), at: 9999 },
        ]);
        fleet.store("laptop-b")?.sync()?;

        // Compact off the owner thread with `keep = 0` to force a full snapshot for the late peer.
        fleet.mgr("laptop-b")?.force_compact("sess-hist", 0)?;
        fleet.settle()?;

        fleet.add_node("laptop-late")?;
        let before = fleet.snapshot_bytes.load(Ordering::Relaxed);
        let measured = crate::os::counted::ProcessWindow::begin();
        let began = Instant::now();
        fleet.settle()?;
        let sent = fleet.snapshot_bytes.load(Ordering::Relaxed).saturating_sub(before);
        if let Some(window) = measured { window.report("snapshot transfer"); }
        anyhow::ensure!(sent > WIRE_PART_MAX as u64);
        if std::env::var_os("KILN_TEST_TRANSFER_TIMING").is_some() {
            eprintln!("snapshot transfer: {sent} bytes, {} microseconds through fleet settlement", began.elapsed().as_micros());
        }
        fleet.store("laptop-late")?.sync()?;

        let wire_chunks = fleet.mgr("laptop-b")?.shared.lock().wire_chunks_sent;
        anyhow::ensure!(wire_chunks >= 2, "large MsgSnapshot must split into >= 2 KRC1 wire chunks, got {wire_chunks}");

        let kept = fleet.store("laptop-late")?.kept("sess-hist", 500)?.ok_or_else(|| anyhow::anyhow!("laptop-late missing snapshot session"))?;
        anyhow::ensure!(kept.events.len() == usize::try_from(total_events + 1)?, "late peer must receive EXACT committed 321 events (seq 0..={total_events}), got {}", kept.events.len());
        anyhow::ensure!(kept.events.first().is_some_and(|e| e.seq == 0 && e.text.starts_with("msg-0-")), "seq 0 event must be preserved");
        anyhow::ensure!(kept.events.last().is_some_and(|e| e.seq == total_events && e.text.starts_with(&format!("msg-{total_events}-"))), "latest committed event must be preserved");
        anyhow::ensure!(!kept.events.iter().any(|e| e.seq == 999), "uncommitted future Store row must NEVER leak into snapshot");
        anyhow::ensure!(kept.closed_at.is_none(), "uncommitted future Closed in Store must NEVER leak into snapshot");

        let marks = fleet.store("laptop-late")?.marks("sess-hist")?;
        anyhow::ensure!(marks.len() == 1 && marks.first().is_some_and(|m| m.source == "claude-transcript-1" && m.n == 1 && m.end == 98), "snapshot must restore record marks: {marks:?}");
        let rec_lines = fleet.store("laptop-late")?.record("sess-hist", "claude-transcript-1", 0, 10)?;
        anyhow::ensure!(rec_lines.len() == 2, "snapshot must restore all record lines: {rec_lines:?}");

        let heads = fleet.store("laptop-late")?.inbox_rows("inbox-heads", b"sess-hist".to_vec())?;
        anyhow::ensure!(heads.len() == 1 && heads.first().is_some_and(|(k, v, _)| k == b"sess-hist" && v == br#"{"epoch":1,"moved":false}"#), "snapshot must restore inbox-heads: {heads:?}");
        let msgs = fleet.store("laptop-late")?.inbox_rows("inbox", b"sess-hist/".to_vec())?;
        anyhow::ensure!(msgs.len() == 1 && msgs.first().is_some_and(|(k, _, _)| k == b"sess-hist/msg-id-1"), "snapshot must restore inbox messages: {msgs:?}");
        Ok(())
    }

    #[test]
    fn oversized_batch_splits_and_never_drops_rows() -> anyhow::Result<()> {
        let fleet = Fleet::new(&["laptop-a", "laptop-b"])?;
        fleet.open("laptop-b", "sess-big", 1, Vec::new())?;
        let big_text = "x".repeat(100 * 1024);
        let batch: Vec<Row> = (1..=12u64).map(|seq| user_event("sess-big", seq, &format!("{seq}-{big_text}"))).collect();
        fleet.mgr("laptop-b")?.propose("sess-big", 1, batch)?;
        fleet.settle()?;

        fleet.store("laptop-a")?.sync()?;
        let kept = fleet.store("laptop-a")?.kept("sess-big", 20)?.ok_or_else(|| anyhow::anyhow!("laptop-a missing split batch"))?;
        anyhow::ensure!(kept.events.len() == 12, "all 12 rows from oversized batch must replicate intact, got {}", kept.events.len());
        Ok(())
    }

    /// Verifies that a SINGLE row exceeding `ENTRY_DATA_MAX` (~764 KiB) — e.g. a 1.2 MiB tool
    /// output — chunks cleanly across `WireEntry::Part` WAL entries and replicates intact with 0 drops.
    #[test]
    fn oversized_single_row_chunks_through_wal_without_dropping() -> anyhow::Result<()> {
        let fleet = Fleet::new(&["laptop-a", "laptop-b"])?;
        fleet.open("laptop-b", "sess-huge-row", 1, Vec::new())?;
        let huge_payload = "Z".repeat(1200 * 1024);
        let huge_ev = user_event("sess-huge-row", 1, &huge_payload);
        anyhow::ensure!(serde_json::to_vec(&huge_ev)?.len() > ENTRY_DATA_MAX, "test row must exceed ENTRY_DATA_MAX");
        fleet.mgr("laptop-b")?.propose("sess-huge-row", 1, vec![huge_ev])?;
        fleet.settle()?;
        fleet.store("laptop-a")?.sync()?;
        let kept = fleet.store("laptop-a")?.kept("sess-huge-row", 10)?.ok_or_else(|| anyhow::anyhow!("laptop-a missing chunked single row"))?;
        anyhow::ensure!(kept.events.len() == 1 && kept.events.first().is_some_and(|e| e.text.len() == huge_payload.len()), "chunked 1.2 MiB row must replicate intact");
        Ok(())
    }

    /// Verifies that the segmented rotating WAL grows seamlessly across multiple segments without
    /// evicting any live led session, and recovers all segments into a real `Store` on restart.
    #[test]
    fn sharded_wal_grows_across_shards_without_evicting_active_sessions() -> anyhow::Result<()> {
        let wal_dir = tempfile::tempdir()?;
        let (_sdir1, store_1) = crate::convo::store::scratch()?;
        let wal_cfg = crate::convo::wal::WalConfig {
            rotate_max_bytes: 4096,
            ..crate::convo::wal::WalConfig::default()
        };
        {
            let mgr = Manager::open_with_wal_config("laptop-b", wal_dir.path(), Some(store_1), wal_cfg.clone())?;
            let pad = "w".repeat(2500);
            for i in 1..=5u64 {
                let s = format!("sess-{i}");
                let st = mgr.open_leader(&s, 1, vec![user_event(&s, 1, &format!("work-{i}-{pad}"))])?;
                anyhow::ensure!(st.is_leader && st.applied >= 2, "{s} must commit to WAL: {st:?}");
            }
            anyhow::ensure!(mgr.flush(HANG));
            let segments = mgr.wal_stats().segments;
            anyhow::ensure!(segments >= 3, "5 live sessions with 4 KiB segment rotation must span >= 3 WAL segments, got {segments}");
            anyhow::ensure!(mgr.all_status().len() == 5, "zero live sessions may be evicted");
            mgr.shutdown();
        }
        let (_sdir2, store_2) = crate::convo::store::scratch()?;
        let reopened = Manager::open_with_wal_config("laptop-b", wal_dir.path(), Some(store_2.clone()), wal_cfg)?;
        anyhow::ensure!(reopened.flush(HANG));
        store_2.sync()?;
        anyhow::ensure!(reopened.all_status().len() == 5, "all 5 sessions across WAL segments must recover after restart");
        for i in 1..=5u64 {
            let s = format!("sess-{i}");
            let st = reopened.status(&s).ok_or_else(|| anyhow::anyhow!("missing {s} after multi-segment restart"))?;
            anyhow::ensure!(st.is_leader && st.epoch == 2, "{s} must commit a new custody epoch: {st:?}");
            anyhow::ensure!(store_2.kept(&s, 10)?.is_some_and(|k| k.events.len() == 1), "{s} must replay into real Store");
        }
        Ok(())
    }

    /// Verifies that `Manager::shutdown` drains already-queued proposals durably into the WAL before
    /// closing files, so reopening against a real `Store` recovers every queued proposal without loss.
    #[test]
    fn shutdown_drains_queued_proposals_durably_to_wal() -> anyhow::Result<()> {
        let wal_dir = tempfile::tempdir()?;
        let (_sdir1, store_1) = crate::convo::store::scratch()?;
        {
            let mgr = Manager::open("laptop-b", wal_dir.path(), Some(store_1))?;
            mgr.open_leader("sess-drain", 1, vec![user_event("sess-drain", 1, "init")])?;
            for seq in 2..=10u64 {
                mgr.propose("sess-drain", 1, vec![user_event("sess-drain", seq, &format!("queued-{seq}"))])?;
            }
            mgr.shutdown();
        }
        let (_sdir2, store_2) = crate::convo::store::scratch()?;
        let reopened = Manager::open("laptop-b", wal_dir.path(), Some(store_2.clone()))?;
        anyhow::ensure!(reopened.flush(HANG));
        store_2.sync()?;
        let kept = store_2.kept("sess-drain", 20)?.ok_or_else(|| anyhow::anyhow!("missing sess-drain after restart"))?;
        anyhow::ensure!(kept.events.len() == 10, "all 10 queued rows must flush durably on shutdown and replay into Store, got {}", kept.events.len());
        Ok(())
    }

    /// Verifies `move_wal_dir` during blue/green handover move (including setting aside a stale
    /// destination directory) and rollback back to original `own_dir` against real `Store`s.
    #[test]
    fn wal_directory_handover_move_and_rollback_preserves_log() -> anyhow::Result<()> {
        let parent = tempfile::tempdir()?;
        let dir_old = parent.path().join("old-own/convo-raft");
        let dir_new = parent.path().join("new-own/convo-raft");
        std::fs::create_dir_all(parent.path().join("old-own"))?;
        // Pre-create a stale directory at `dir_new` to verify `move_wal_dir` sets it aside rather than skipping!
        std::fs::create_dir_all(&dir_new)?;
        let (_sdir1, store_1) = crate::convo::store::scratch()?;

        let applied_1 = {
            let mgr = Manager::open("laptop-b", &dir_old, Some(store_1))?;
            let st = mgr.open_leader("sess-bg", 1, vec![user_event("sess-bg", 1, "from-old")])?;
            anyhow::ensure!(mgr.flush(HANG));
            let a = st.applied;
            mgr.shutdown();
            a
        };
        move_wal_dir(&dir_old, &dir_new)?;

        let (_sdir2, store_2) = crate::convo::store::scratch()?;
        let applied_2 = {
            let mgr = Manager::open("laptop-b", &dir_new, Some(store_2))?;
            anyhow::ensure!(mgr.flush(HANG));
            let epoch = mgr.status("sess-bg").context("missing recovered custody")?.epoch;
            mgr.propose("sess-bg", epoch, vec![user_event("sess-bg", 2, "from-new")])?;
            anyhow::ensure!(mgr.flush(HANG));
            let st = mgr.status("sess-bg").ok_or_else(|| anyhow::anyhow!("missing sess-bg in new build"))?;
            anyhow::ensure!(st.applied > applied_1, "incoming build must append onto existing log");
            let a = st.applied;
            mgr.shutdown();
            a
        };

        move_wal_dir(&dir_new, &dir_old)?;
        let (_sdir3, store_3) = crate::convo::store::scratch()?;
        let mgr_back = Manager::open("laptop-b", &dir_old, Some(store_3.clone()))?;
        anyhow::ensure!(mgr_back.flush(HANG));
        store_3.sync()?;
        let st_back = mgr_back.status("sess-bg").ok_or_else(|| anyhow::anyhow!("missing sess-bg after rollback"))?;
        anyhow::ensure!(st_back.is_leader && st_back.applied >= applied_2, "rollback must preserve full log without reset: {st_back:?}");
        let kept = store_3.kept("sess-bg", 10)?.ok_or_else(|| anyhow::anyhow!("missing sess-bg rows in Store after rollback"))?;
        anyhow::ensure!(kept.events.len() == 2, "both entries must survive handover move + rollback, got {}", kept.events.len());
        Ok(())
    }

    /// Verifies `hyper-durable` fencing recovery WITHOUT sleeps:
    /// 1. A transient `Fatal` during `persist` (e.g. store sync failure) fences the replica;
    ///    `reopen_fenced` automatically reopens it from durable state, increments `reopened_replicas()`,
    ///    and the session genuinely RESUMES proposing and replicating new rows to followers!
    /// 2. A permanent corrupt entry increments `corrupt_entries()` and is held after its reopen
    ///    fails, until an event could change that, instead of spinning in a tight loop.
    #[test]
    fn fenced_replica_reopens_from_durable_state_and_resumes() -> anyhow::Result<()> {
        let fleet = Fleet::new(&["laptop-a", "laptop-b"])?;
        let open_row = Row::Session {
            session: "sess-fence".into(),
            info: Some(r#"{"id":"sess-fence","target":"agent:laptop-b"}"#.into()),
            meta: None,
            state: None,
            changes: None,
            epoch: Some(1),
            open: true,
            at: 1000,
        };
        fleet.store("laptop-b")?.put(vec![open_row.clone(), user_event("sess-fence", 1, "before-fence")]);
        fleet.open("laptop-b", "sess-fence", 1, vec![open_row, user_event("sess-fence", 1, "before-fence")])?;
        fleet.settle()?;

        // 1. Inject ONE transient persist fault -> compact triggers persist() -> Fatal fences replica
        // -> Owner automatically reopens from durable state -> session resumes and replicates new event!
        let reopened_before = reopened_replicas();
        fleet.mgr("laptop-b")?.fail_next_persist("sess-fence")?;
        let compact_err = fleet.mgr("laptop-b")?.force_compact("sess-fence", 0);
        anyhow::ensure!(compact_err.is_err(), "injected persist failure must fence compact: {compact_err:?}");
        // The error wakes the caller before the owner has finished reopening.
        fleet.settle()?;
        anyhow::ensure!(reopened_replicas() > reopened_before, "fenced replica must be reopened automatically");
        let after_ev = user_event("sess-fence", 2, "after-reopen-resumed");
        fleet.store("laptop-b")?.put(vec![after_ev.clone()]);
        let epoch = fleet.mgr("laptop-b")?.status("sess-fence").context("missing recovered custody")?.epoch;
        fleet.mgr("laptop-b")?.propose("sess-fence", epoch, vec![after_ev])?;
        fleet.settle()?;
        fleet.store("laptop-a")?.sync()?;
        let kept = fleet.store("laptop-a")?.kept("sess-fence", 10)?.ok_or_else(|| anyhow::anyhow!("laptop-a missing resumed session"))?;
        anyhow::ensure!(
            kept.events.iter().any(|e| e.text == "after-reopen-resumed"),
            "reopened replica must resume replicating new rows to follower: {:?}",
            kept.events
        );

        // 2. Permanent corrupt entry increments `corrupt_entries()` and is held cleanly.
        let corrupt_before = corrupt_entries();
        let reopened_mid = reopened_replicas();
        fleet.mgr("laptop-b")?.inject_raw_proposal("sess-fence", b"{not-valid-convo-entry".to_vec())?;
        fleet.mgr("laptop-b")?.drive_due();
        anyhow::ensure!(!fleet.mgr("laptop-b")?.flush(TEST_WAIT), "a permanently corrupt committed command cannot report a clean flush");
        anyhow::ensure!(corrupt_entries() > corrupt_before, "undecodable entry must increment corrupt_entries metric");
        // A reopen fenced again before committing cleanly is held: no tight-loop reopens on a permanently corrupt entry.
        let reopened_after = reopened_replicas();
        anyhow::ensure!(reopened_after <= reopened_mid + 2, "a held reopen must stop the permanent corrupt-entry loop: before={reopened_mid} after={reopened_after}");
        Ok(())
    }

    /// Verifies that a mid-chunk leader crash leaves NO permanently stranded `in_flight_parts`:
    /// when a new leader wins election (or the restarted node campaigns in `term + 1`), its term
    /// advance deterministically purges the incomplete chunk and unblocks compaction and writes.
    #[test]
    fn stranded_partial_chunk_purged_on_new_term_and_unblocks_compaction() -> anyhow::Result<()> {
        let wal_dir = tempfile::tempdir()?;
        let (_sdir1, store_1) = crate::convo::store::scratch()?;
        {
            let mgr = Manager::open("laptop-b", wal_dir.path(), Some(store_1.clone()))?;
            let open_row = Row::Session {
                session: "sess-crash-chunk".into(),
                info: Some(r#"{"id":"sess-crash-chunk","target":"agent:laptop-b"}"#.into()),
                meta: None,
                state: None,
                changes: None,
                epoch: Some(1),
                open: true,
                at: 1000,
            };
            let ev1 = user_event("sess-crash-chunk", 1, "before-partial");
            store_1.put(vec![open_row.clone(), ev1.clone()]);
            mgr.open_leader("sess-crash-chunk", 1, vec![open_row, ev1])?;
            // Commit ONLY part 0 of 2 (simulating a leader crash before part 1 is proposed!).
            let orphan_part = serde_json::to_vec(&WirePart {
                chunk_id: 4242,
                part: 0,
                total: 2,
                chunk_b64: base64::engine::general_purpose::STANDARD.encode(b"half-json").into(),
            })?;
            mgr.inject_raw_proposal("sess-crash-chunk", orphan_part)?;
            anyhow::ensure!(mgr.flush(HANG));
            let (_, _, in_flight) = mgr.snapshot_state("sess-crash-chunk")?;
            anyhow::ensure!(in_flight == 1, "partial chunk must be recorded before crash, got {in_flight}");
            mgr.shutdown();
        }
        // Restart node: campaigning in `term + 1` commits a leader no-op in the new term, which
        // deterministically purges the stranded part 0/2 and unblocks compaction!
        let (_sdir2, store_2) = crate::convo::store::scratch()?;
        let mgr_after = Manager::open("laptop-b", wal_dir.path(), Some(store_2.clone()))?;
        anyhow::ensure!(mgr_after.flush(HANG));
        store_2.sync()?;
        let (_, _, in_flight_after) = mgr_after.snapshot_state("sess-crash-chunk")?;
        anyhow::ensure!(in_flight_after == 0, "new term must purge stranded mid-chunk entry, got {in_flight_after}");
        mgr_after.force_compact("sess-crash-chunk", 0)?;
        anyhow::ensure!(mgr_after.flush(HANG));
        Ok(())
    }

    /// F-02: a permanently offline/unreachable peer must NOT wedge closed-session WAL retirement
    /// forever once a voter majority + all reachable active members commit `Row::Closed`; compact
    /// `TerminalGroup` archive + Turso close tombstones stay durable to reject any returning copy.
    #[test]
    fn closed_session_retains_its_wal_for_an_offline_member() -> anyhow::Result<()> {
        let fleet = Fleet::new(&["laptop-a", "laptop-b"])?;
        // Register a permanently offline third peer and mark it unreachable.
        fleet.mgr("laptop-b")?.register_peers(["laptop-a", "laptop-dead"]);
        fleet.mgr("laptop-b")?.peer_unreachable("laptop-dead");

        let open_row = Row::Session {
            session: "sess-retire-dead".into(),
            info: Some(r#"{"id":"sess-retire-dead","target":"agent:laptop-b"}"#.into()),
            meta: None,
            state: None,
            changes: None,
            epoch: Some(1),
            open: true,
            at: 1000,
        };
        fleet.store("laptop-b")?.put(vec![open_row.clone()]);
        fleet.open("laptop-b", "sess-retire-dead", 1, vec![open_row])?;
        fleet.settle()?;

        let closed = Row::Closed { session: "sess-retire-dead".into(), at: 2000 };
        fleet.store("laptop-b")?.put(vec![closed.clone()]);
        fleet.mgr("laptop-b")?.propose("sess-retire-dead", 1, vec![closed])?;
        fleet.settle()?;

        anyhow::ensure!(
            fleet.mgr("laptop-b")?.status("sess-retire-dead").is_none(),
            "F-02: permanently unreachable peer must not wedge closed-session retirement forever"
        );
        fleet.store("laptop-b")?.sync()?;
        anyhow::ensure!(
            fleet.store("laptop-b")?.is_closed_committed("sess-retire-dead")?,
            "durable Turso close tombstone must persist after retirement"
        );
        anyhow::ensure!(
            fleet.mgr("laptop-b")?.wal_pool.has_terminal("sess-retire-dead"),
            "compact TerminalGroup archive must persist for anti-resurrection"
        );
        Ok(())
    }

    /// Verifies that a failing snapshot build is held, until the group applies past it or an event
    /// clears it, instead of spawning snapshot worker threads on every drive pass.
    #[test]
    fn failed_snapshot_build_backs_off_without_spinning() -> anyhow::Result<()> {
        let wal_dir = tempfile::tempdir()?;
        let (_sdir, store) = crate::convo::store::scratch()?;
        let mgr = Manager::open("laptop-b", wal_dir.path(), Some(store.clone()))?;
        // Inject a projection newer than the pinned Raft point to exercise the read failure.
        mgr.open_leader("sess-snap-fail", 1, vec![user_event("sess-snap-fail", 1, "missing-from-store")])?;
        anyhow::ensure!(mgr.flush(HANG));

        let st = mgr.status("sess-snap-fail").context("missing session")?;
        store.apply_raft_rows("sess-snap-fail", st.applied + 1, st.term, vec![user_event("sess-snap-fail", 2, "ahead")])?;
        let err = mgr.force_compact("sess-snap-fail", 0);
        anyhow::ensure!(err.is_err(), "inconsistent store must fail snapshot build: {err:?}");
        let (failures, backed_off, _) = mgr.snapshot_state("sess-snap-fail")?;
        anyhow::ensure!(failures == 1 && backed_off, "failed snapshot must increment failure count ({failures}) and be held ({backed_off})");
        Ok(())
    }

    /// Verifies group lifecycle retirement: once a session commits `Row::Closed` and every follower
    /// catches up durably, the leader retires the group (freeing its WAL slot, removing its state
    /// checkpoint and `sessions.json` entry, incrementing `retired_groups()`) while keeping the
    /// closed session intact in every node's `Store`.
    #[test]
    fn closed_session_retires_wal_group_once_followers_catch_up() -> anyhow::Result<()> {
        let fleet = Fleet::new(&["laptop-a", "laptop-b"])?;
        let retired_before = retired_groups();
        let open_row = Row::Session {
            session: "sess-retire".into(),
            info: Some(r#"{"id":"sess-retire","target":"agent:laptop-b"}"#.into()),
            meta: None,
            state: None,
            changes: None,
            epoch: Some(1),
            open: true,
            at: 1000,
        };
        fleet.store("laptop-b")?.put(vec![open_row.clone()]);
        fleet.open("laptop-b", "sess-retire", 1, vec![open_row])?;
        fleet.mgr("laptop-b")?.propose("sess-retire", 1, vec![user_event("sess-retire", 1, "final msg")])?;
        fleet.settle()?;

        // Close the session and replicate `Row::Closed` across the fleet.
        let closed = Row::Closed { session: "sess-retire".into(), at: 2000 };
        fleet.store("laptop-b")?.put(vec![closed.clone()]);
        fleet.mgr("laptop-b")?.propose("sess-retire", 1, vec![closed])?;
        fleet.settle()?;

        // Leader must retire the closed WAL group once laptop-a confirms holding the close entry!
        anyhow::ensure!(retired_groups() > retired_before, "leader must retire closed WAL group once followers catch up");
        anyhow::ensure!(fleet.mgr("laptop-b")?.status("sess-retire").is_none(), "retired group must be removed from leader active map");
        let slots = MetaStore::open(fleet.wal_dir("laptop-b")?)?.all_slots()?;
        anyhow::ensure!(!slots.contains_key("sess-retire"), "retired group must be removed from meta.db session_slots");

        anyhow::ensure!(fleet.open("laptop-b", "sess-retire", 1, Vec::new()).is_err(), "a stale founder cannot reuse the archived session");
        let mut fleet = fleet;
        fleet.add_node("after-close")?;
        fleet.settle()?;
        let late = fleet.store("after-close")?.kept("sess-retire", 10)?.context("late member lacks archived conversation")?;
        anyhow::ensure!(late.closed_at == Some(2000) && late.events.len() == 1, "post-close enrollment must receive the terminal image");
        // The closed session and its events remain durably preserved in follower's Store!
        fleet.store("laptop-a")?.sync()?;
        let kept = fleet.store("laptop-a")?.kept("sess-retire", 10)?.ok_or_else(|| anyhow::anyhow!("follower missing closed session"))?;
        anyhow::ensure!(kept.closed_at == Some(2000) && kept.events.len() == 1, "follower Store must preserve closed session + events: {kept:?}");
        Ok(())
    }

    /// Verifies W27 custody & sender authentication + non-voter proposal refusal:
    /// 1. A Raft frame whose `msg.from` disagrees with authenticated `from_node` is refused.
    /// 2. A peer cannot hijack a session already owned locally at the same epoch.
    /// 3. Cross-session rows stuffed into another session's Raft entry are dropped before `Store::put`.
    /// 4. Proposing on a follower/learner replica returns an explicit `Err` and increments `dropped_proposals()`.
    #[test]
    fn spoofed_sender_and_cross_session_rows_are_refused() -> anyhow::Result<()> {
        let (_sdir, store) = crate::convo::store::scratch()?;
        let wal_dir = tempfile::tempdir()?;
        let mgr = Manager::open("laptop-a", wal_dir.path(), Some(store.clone()))?;

        let spoofed = Message {
            msg_type: MessageType::MsgHeartbeat,
            from: node_id("laptop-b"),
            to: node_id("laptop-a"),
            term: 1,
            ..Message::default()
        };
        mgr.step("laptop-evil", "sess-spoof", &spoofed.encode_to_vec())?;
        anyhow::ensure!(mgr.flush(HANG));
        anyhow::ensure!(mgr.status("sess-spoof").is_none(), "spoofed msg.from must never create a Raft group");

        store.put(vec![Row::Session {
            session: "sess-mine".into(),
            info: Some(r#"{"id":"sess-mine","target":"agent:laptop-a"}"#.into()),
            meta: None,
            state: Some(r#"{"epoch":2}"#.into()),
            changes: None,
            epoch: Some(2),
            open: true,
            at: 1000,
        }]);
        store.sync()?;
        let hijack = Message {
            msg_type: MessageType::MsgHeartbeat,
            from: node_id("laptop-evil"),
            to: node_id("laptop-a"),
            term: 1,
            ..Message::default()
        };
        mgr.step("laptop-evil", "sess-mine", &hijack.encode_to_vec())?;
        anyhow::ensure!(mgr.flush(HANG));
        anyhow::ensure!(mgr.status("sess-mine").is_none(), "peer must not initiate group for session already owned locally");

        let fleet = Fleet::new(&["laptop-a", "laptop-b"])?;
        fleet.open("laptop-b", "sess-a", 1, Vec::new())?;
        anyhow::ensure!(fleet.mgr("laptop-b")?.propose("sess-a", 1, vec![user_event("sess-victim", 1, "injected"), user_event("sess-a", 1, "mixed")]).is_err());
        fleet.mgr("laptop-b")?.propose("sess-a", 1, vec![user_event("sess-a", 2, "legit")])?;
        fleet.settle()?;
        fleet.store("laptop-a")?.sync()?;
        anyhow::ensure!(fleet.store("laptop-a")?.kept("sess-victim", 10)?.is_none(), "cross-session row must never land in follower Store");
        anyhow::ensure!(fleet.store("laptop-a")?.kept("sess-a", 10)?.is_some_and(|k| k.events.len() == 1), "legit row must replicate");

        // Non-voter `propose_sync` on follower laptop-a must return Err and increment dropped_proposals!
        let drops_before = dropped_proposals();
        let refused = fleet.mgr("laptop-a")?.propose_sync("sess-a", 1, vec![user_event("sess-a", 2, "from-learner")]);
        anyhow::ensure!(refused.is_err(), "proposing on non-voter learner replica must return Err");
        anyhow::ensure!(dropped_proposals() > drops_before, "non-voter proposal refusal must increment dropped_proposals");
        Ok(())
    }

    /// Verifies that an entry-less heartbeat from a malicious peer cannot bypass custody checks
    /// when a subsequent `Row::Session` attempts to claim another runner's `info.target`.
    #[test]
    fn heartbeat_cannot_bypass_session_target_custody_check() -> anyhow::Result<()> {
        let (_sdir, store) = crate::convo::store::scratch()?;
        let wal_dir = tempfile::tempdir()?;
        let mgr = Manager::open("laptop-a", wal_dir.path(), Some(store.clone()))?;

        // Step 1: entry-less heartbeat creates follower group for laptop-evil.
        let hb = Message {
            msg_type: MessageType::MsgHeartbeat,
            from: node_id("laptop-evil"),
            to: node_id("laptop-a"),
            term: 1,
            ..Message::default()
        };
        mgr.step("laptop-evil", "sess-bypass", &hb.encode_to_vec())?;
        anyhow::ensure!(mgr.flush(HANG));

        // Step 2: laptop-evil sends a committed entry claiming `target: "agent:laptop-victim"`.
        let evil_entry = ConvoEntry {
            process_loss:None, owner_run:None,
            reaffirm: false, seal_voters: Vec::new(),
            genesis_charter: None, genesis_members: Vec::new(), seal: None, opening: None,
            policy: None, claim_from: None, native_move: None,
            session: "sess-bypass".into(),
            leader: "laptop-evil".into(),
            epoch: 1,
            rows: vec![Row::Session {
                session: "sess-bypass".into(),
                info: Some(r#"{"id":"sess-bypass","target":"agent:laptop-victim"}"#.into()),
                meta: None,
                state: None,
                changes: None,
                epoch: Some(1),
                open: true,
                at: 1000,
            }],
        };
        let app = Message {
            msg_type: MessageType::MsgAppend,
            from: node_id("laptop-evil"),
            to: node_id("laptop-a"),
            term: 1,
            index: 0,
            log_term: 0,
            commit: 1,
            entries: vec![hyper_raft::proto::Entry {
                term: 1,
                index: 1,
                entry_type: EntryType::EntryNormal,
                data: serde_json::to_vec(&evil_entry)?,
                ..Default::default()
            }],
            ..Message::default()
        };
        mgr.step("laptop-evil", "sess-bypass", &app.encode_to_vec())?;
        anyhow::ensure!(mgr.flush(HANG));
        store.sync()?;
        anyhow::ensure!(store.kept("sess-bypass", 10)?.is_none(), "spoofed target row after heartbeat must be dropped");
        Ok(())
    }

    /// Verifies that snapshotting 501+ events with duplicate `seq` values straddling the 500-row
    /// `SNAPSHOT_PAGE` boundary preserves EVERY SINGLE event (zero omissions!) via `(seq, rowid)`.
    #[test]
    fn snapshot_cursor_handles_501_events_with_duplicate_seq_at_page_boundary() -> anyhow::Result<()> {
        let mut fleet = Fleet::new(&["laptop-b"])?;
        let open_row = Row::Session {
            session: "sess-tie".into(),
            info: Some(r#"{"id":"sess-tie","target":"agent:laptop-b"}"#.into()),
            meta: None,
            state: None,
            changes: None,
            epoch: Some(1),
            open: true,
            at: 1000,
        };
        fleet.store("laptop-b")?.put(vec![open_row.clone()]);
        fleet.open("laptop-b", "sess-tie", 1, vec![open_row])?;

        // Write 501 distinct events where two share `seq = 500` right at the 500-row boundary!
        let mut batch = Vec::with_capacity(501);
        for i in 1..=499u64 {
            batch.push(user_event("sess-tie", i, &format!("ev-{i}")));
        }
        for (suffix, text) in [("a", "tie-500-a"), ("b", "tie-500-b")] {
            batch.push(Row::Event(Box::new(EventRow {
                session: "sess-tie".into(),
                id: format!("ev-500-{suffix}"),
                seq: 500,
                at: 2000,
                parent: None,
                by: Some("user:ada".into()),
                kind: "user".into(),
                level: None,
                tool: None,
                status: None,
                text: text.into(),
                body: serde_json::json!({"id": format!("ev-500-{suffix}"), "seq": 500, "at": 2000, "body": {"kind": "user", "text": text}}).to_string(),
            })));
        }
        fleet.store("laptop-b")?.put(batch.clone());
        fleet.mgr("laptop-b")?.propose("sess-tie", 1, batch)?;
        fleet.settle()?;
        fleet.mgr("laptop-b")?.force_compact("sess-tie", 0)?;
        fleet.settle()?;

        fleet.add_node("laptop-late")?;
        fleet.settle()?;
        fleet.store("laptop-late")?.sync()?;
        let kept = fleet.store("laptop-late")?.kept("sess-tie", 600)?.ok_or_else(|| anyhow::anyhow!("missing sess-tie on late peer"))?;
        anyhow::ensure!(kept.events.len() == 501, "snapshot must preserve all 501 events across duplicate seq boundary, got {}", kept.events.len());
        anyhow::ensure!(kept.events.iter().any(|e| e.text == "tie-500-a") && kept.events.iter().any(|e| e.text == "tie-500-b"), "both duplicate-seq events at boundary must survive");
        Ok(())
    }

    /// Verifies that installing a snapshot atomically wipes previously deleted inbox rows and
    /// deleted record sources on the follower instead of leaving stale rows behind.
    #[test]
    fn snapshot_install_clears_deleted_inbox_and_record_sources() -> anyhow::Result<()> {
        let mut fleet = Fleet::new(&["laptop-b"])?;
        let open_row = Row::Session {
            session: "sess-wipe".into(),
            info: Some(r#"{"id":"sess-wipe","target":"agent:laptop-b"}"#.into()),
            meta: None,
            state: None,
            changes: None,
            epoch: Some(1),
            open: true,
            at: 1000,
        };
        let live_ev = user_event("sess-wipe", 1, "live");
        let live_inbox = Row::Inbox(Box::new(InboxRow {
            session: "sess-wipe".into(),
            family: "inbox".into(),
            key: b"sess-wipe/keep-me".to_vec(),
            value: Some(br#"{"epoch":1}"#.to_vec()),
        }));
        let init = vec![open_row, live_ev, live_inbox];
        fleet.store("laptop-b")?.put(init.clone());
        fleet.open("laptop-b", "sess-wipe", 1, init)?;
        fleet.settle()?;
        fleet.mgr("laptop-b")?.force_compact("sess-wipe", 0)?;
        fleet.settle()?;

        // Pre-populate a late follower's Store with stale/deleted inbox & record rows for `sess-wipe`.
        fleet.add_node("laptop-stale")?;
        fleet.store("laptop-stale")?.put(vec![
            Row::Inbox(Box::new(InboxRow {
                session: "sess-wipe".into(),
                family: "inbox".into(),
                key: b"sess-wipe/deleted-mail".to_vec(),
                value: Some(br#"{"epoch":0}"#.to_vec()),
            })),
            Row::Record(Box::new(RecordRow {
                session: "sess-wipe".into(),
                source: "deleted-transcript".into(),
                n: 0,
                end: 10,
                line: "stale".into(),
                kept: None,
            })),
        ]);
        fleet.store("laptop-stale")?.sync()?;
        fleet.settle()?;
        fleet.store("laptop-stale")?.sync()?;

        let inbox = fleet.store("laptop-stale")?.inbox_rows("inbox", b"sess-wipe/".to_vec())?;
        anyhow::ensure!(!inbox.iter().any(|(k, _, _)| k == b"sess-wipe/deleted-mail"), "snapshot install must wipe deleted inbox rows: {inbox:?}");
        anyhow::ensure!(inbox.iter().any(|(k, _, _)| k == b"sess-wipe/keep-me"), "snapshot install must keep live inbox rows: {inbox:?}");
        let marks = fleet.store("laptop-stale")?.marks("sess-wipe")?;
        anyhow::ensure!(marks.is_empty(), "snapshot install must wipe deleted record sources: {marks:?}");
        Ok(())
    }

    /// Verifies that a fence in the middle of a chunked oversized row resets chunk state on reopen,
    /// re-proposes the ENTIRE oversized row cleanly under a fresh `chunk_id` in `term + 1`, and
    /// replicates it intact to followers instead of hitting permanent `Fatal`!
    #[test]
    fn fence_mid_chunk_reproposes_whole_row_in_new_term() -> anyhow::Result<()> {
        let fleet = Fleet::new(&["laptop-a", "laptop-b"])?;
        let open_row = Row::Session {
            session: "sess-fence-chunk".into(),
            info: Some(r#"{"id":"sess-fence-chunk","target":"agent:laptop-b"}"#.into()),
            meta: None,
            state: None,
            changes: None,
            epoch: Some(1),
            open: true,
            at: 1000,
        };
        fleet.store("laptop-b")?.put(vec![open_row.clone()]);
        fleet.open("laptop-b", "sess-fence-chunk", 1, vec![open_row])?;
        fleet.settle()?;

        // Inject part 0 of 2 AND fail next persist so a reopen occurs in a new term while an
        // oversized row is proposed!
        let orphan_part = serde_json::to_vec(&WirePart {
            chunk_id: 9999,
            part: 0,
            total: 2,
            chunk_b64: base64::engine::general_purpose::STANDARD.encode(b"half").into(),
        })?;
        fleet.mgr("laptop-b")?.inject_raw_proposal("sess-fence-chunk", orphan_part)?;
        fleet.settle()?;

        fleet.mgr("laptop-b")?.fail_next_persist("sess-fence-chunk")?;
        let _ = fleet.mgr("laptop-b")?.force_compact("sess-fence-chunk", 0);

        let huge_payload = "M".repeat(1200 * 1024);
        let huge_ev = user_event("sess-fence-chunk", 1, &huge_payload);
        fleet.store("laptop-b")?.put(vec![huge_ev.clone()]);
        fleet.settle()?;
        let epoch = fleet.mgr("laptop-b")?.status("sess-fence-chunk").context("missing recovered custody")?.epoch;
        fleet.mgr("laptop-b")?.propose("sess-fence-chunk", epoch, vec![huge_ev])?;
        fleet.settle()?;

        fleet.store("laptop-a")?.sync()?;
        let kept = fleet.store("laptop-a")?.kept("sess-fence-chunk", 10)?.ok_or_else(|| anyhow::anyhow!("follower missing session after mid-chunk fence"))?;
        anyhow::ensure!(
            kept.events.len() == 1 && kept.events.first().is_some_and(|e| e.text.len() == huge_payload.len()),
            "oversized row must survive mid-chunk fence and replicate intact in new term"
        );
        Ok(())
    }

    /// Verifies that a transient reopen failure on one session in `Owner::open` NEVER erases that
    /// session from `sessions.json` and orphans its intact WAL!
    #[test]
    fn failed_reopen_preserves_session_in_sessions_index() -> anyhow::Result<()> {
        let wal_dir = tempfile::tempdir()?;
        let (_sdir1, store_1) = crate::convo::store::scratch()?;
        let gid_bad = group_id("sess-corrupt-state");
        {
            let mgr = Manager::open("laptop-b", wal_dir.path(), Some(store_1))?;
            mgr.open_leader("sess-ok", 1, vec![user_event("sess-ok", 1, "ok")])?;
            mgr.open_leader("sess-corrupt-state", 1, vec![user_event("sess-corrupt-state", 1, "bad")])?;
            anyhow::ensure!(mgr.flush(HANG));
            mgr.shutdown();
        }
        // Corrupt ONLY `sess-corrupt-state`'s checkpoint in meta.db temporarily so its reopen fails once.
        let state_path = wal_dir.path().join("state").join(format!("{gid_bad:032x}.json"));
        let backup = {
            let meta = MetaStore::open(wal_dir.path())?;
            let orig = meta.load_checkpoint_bytes(gid_bad, &state_path)?.context("missing checkpoint before corruption")?;
            meta.save_checkpoint(gid_bad, "sess-corrupt-state", b"{not-json")?;
            orig
        };
        {
            let (_sdir2, store_2) = crate::convo::store::scratch()?;
            let mgr = Manager::open("laptop-b", wal_dir.path(), Some(store_2))?;
            // Creating a third session writes to `meta.db` `session_slots`.
            mgr.open_leader("sess-third", 1, vec![user_event("sess-third", 1, "third")])?;
            anyhow::ensure!(!mgr.flush(TEST_WAIT), "the damaged session must be reported while the third session remains healthy");
            mgr.shutdown();
        }
        // Verify `sess-corrupt-state` was NOT erased from `meta.db`, and recovers once repaired!
        let slots = MetaStore::open(wal_dir.path())?.all_slots()?;
        anyhow::ensure!(slots.contains_key("sess-corrupt-state"), "failed reopen must preserve slot in meta.db: {slots:?}");
        MetaStore::open(wal_dir.path())?.save_checkpoint(gid_bad, "sess-corrupt-state", &backup)?;
        let (_sdir3, store_3) = crate::convo::store::scratch()?;
        let mgr_recovered = Manager::open("laptop-b", wal_dir.path(), Some(store_3))?;
        anyhow::ensure!(mgr_recovered.flush(HANG));
        anyhow::ensure!(mgr_recovered.status("sess-corrupt-state").is_some(), "preserved WAL group must recover cleanly once state file is intact");
        Ok(())
    }

    /// Verifies that two distinct server installations receive unique persistent Raft identities
    /// via `server_node_name` so they NEVER collide on member ID 1.
    #[test]
    fn two_servers_get_distinct_raft_identities_without_colliding() -> anyhow::Result<()> {
        let dir_a = tempfile::tempdir()?;
        let dir_b = tempfile::tempdir()?;
        let name_a = server_node_name(dir_a.path())?;
        let name_b = server_node_name(dir_b.path())?;
        anyhow::ensure!(name_a != name_b, "two servers must have distinct node names: {name_a} vs {name_b}");
        anyhow::ensure!(node_id(&name_a) != node_id(&name_b), "two servers must have distinct Raft member IDs");
        anyhow::ensure!(node_id(&name_a) != SERVER_ID && node_id(&name_b) != SERVER_ID, "unique server ids must not collide on legacy id 1");
        anyhow::ensure!(server_node_name(dir_a.path())? == name_a, "server node name must persist across restarts");
        Ok(())
    }

    /// Verifies that a closed session does NOT retire prematurely while a connected (non-unreachable)
    /// follower is still behind — only retiring once that follower actually receives `Row::Closed`!
    #[test]
    fn closed_session_waits_for_connected_follower_before_retiring() -> anyhow::Result<()> {
        let fleet = Fleet::new(&["laptop-a", "laptop-b"])?;
        let open_row = Row::Session {
            session: "sess-no-premature-retire".into(),
            info: Some(r#"{"id":"sess-no-premature-retire","target":"agent:laptop-b"}"#.into()),
            meta: None,
            state: None,
            changes: None,
            epoch: Some(1),
            open: true,
            at: 1000,
        };
        fleet.store("laptop-b")?.put(vec![open_row.clone()]);
        fleet.open("laptop-b", "sess-no-premature-retire", 1, vec![open_row])?;
        fleet.settle()?;

        // Propose `Row::Closed` while laptop-a is still connected (NOT marked unreachable) and
        // pause message delivery to laptop-a: leader MUST NOT retire while laptop-a is behind!
        let closed = Row::Closed { session: "sess-no-premature-retire".into(), at: 2000 };
        fleet.store("laptop-b")?.put(vec![closed.clone()]);
        fleet.mgr("laptop-b")?.propose("sess-no-premature-retire", 1, vec![closed])?;
        fleet.detector_partition(&[],false)?;
        fleet.settle_except(&["laptop-a"])?;
        anyhow::ensure!(
            fleet.mgr("laptop-b")?.status("sess-no-premature-retire").is_some(),
            "leader must NOT retire closed group while connected peer laptop-a has not caught up"
        );

        // Once laptop-a receives the close entry, leader retires cleanly!
        fleet.settle()?;
        let leader=fleet.mgr("laptop-b")?.status("sess-no-premature-retire");
        anyhow::ensure!(leader.is_none(), "leader must retire once laptop-a catches up: {leader:?}, follower {:?}",fleet.mgr("laptop-a")?.status("sess-no-premature-retire"));
        fleet.store("laptop-a")?.sync()?;
        anyhow::ensure!(fleet.store("laptop-a")?.kept("sess-no-premature-retire", 10)?.is_some_and(|k| k.closed_at == Some(2000)));
        Ok(())
    }

    /// Automatic failover acceptance test (3-node fleet `{node-a, node-b, node-c}`):
    /// 1. Start session on B -> B elects itself initial leader and automatically promotes A and C
    ///    to voters (3-voter odd quorum `[B, A, C]`).
    /// 2. B accepts message `m-failover-1` into its real `Inbox` and replicates history + inbox
    ///    custody through Raft to A and C.
    /// 3. Kill B WITHOUT any handoff!
    /// 4. Surviving voting majority `{A, C}` automatically elects a successor (A or C), emits
    ///    `FailoverEvent::Claimed { new_epoch: 2, .. }`, claims epoch 2 in Raft, resumes its
    ///    `Inbox` at epoch 2, and accounts for `m-failover-1` **EXACTLY ONCE** (`repeat: true` on retry!).
    /// 5. When B returns, B receives the higher term/epoch, emits `FailoverEvent::LostLeadership`,
    ///    and is UNABLE to act under its old ownership epoch (both Raft `propose(epoch=1)` and B's
    ///    fenced `Inbox` refuse!).
    #[test]
    fn automatic_failover_elects_survivor_claims_new_epoch_and_fences_returning_leader() -> anyhow::Result<()> {
        use crate::harness::inbox::{Inbox, Limits};
        use crate::convo::inbox::InboxRecords;

        let fleet = Fleet::new_with_policy(&["node-a", "node-b", "node-c"], Policy { auto_failover: true, ..Policy::default() })?;
        let inbox_a = Arc::new(Inbox::new(Arc::new(InboxRecords::new(crate::convo::inbox::Source::Store(fleet.store("node-a")?.clone()), crate::harness::inbox::FAMILIES, None)), Limits::default()));
        let inbox_b = Arc::new(Inbox::new(Arc::new(InboxRecords::new(crate::convo::inbox::Source::Store(fleet.store("node-b")?.clone()), crate::harness::inbox::FAMILIES, None)), Limits::default()));
        let inbox_c = Arc::new(Inbox::new(Arc::new(InboxRecords::new(crate::convo::inbox::Source::Store(fleet.store("node-c")?.clone()), crate::harness::inbox::FAMILIES, None)), Limits::default()));

        // 1. Start session on node-b (epoch 1) and settle so all 3 nodes form a 3-voter quorum!
        let sess = "sess-failover-1";
        let open_row = Row::Session {
            session: sess.into(),
            info: Some(r#"{"id":"sess-failover-1","kind":"claude","target":"agent:node-b","epoch":1}"#.into()),
            meta: None,
            state: Some(r#"{"epoch":1,"status":"waiting"}"#.into()),
            changes: None,
            epoch: Some(1),
            open: true,
            at: 1000,
        };
        let ev1 = user_event(sess, 1, "initial prompt on B");
        fleet.store("node-b")?.put(vec![open_row.clone(), ev1.clone()]);
        fleet.open("node-b", sess, 1, vec![open_row, ev1])?;
        fleet.settle()?;

        let st_b = fleet.mgr("node-b")?.status(sess).ok_or_else(|| anyhow::anyhow!("missing status on B"))?;
        anyhow::ensure!(st_b.is_leader && st_b.voters.len() == 3, "3-node fleet must auto-promote to 3-voter quorum, got {st_b:?}");

        // 2. B accepts message `m-failover-1` into its real Inbox and replicates inbox custody via Raft!
        let digest = crate::harness::inbox::digest("do critical work", &[]);
        let ans_b = {
            let (ib, dig) = (Arc::clone(&inbox_b), digest.clone());
            crate::rt::block_on(async move {
                ib.open(sess, 1).await.map_err(|e| anyhow::anyhow!("{e}"))?;
                ib.accept(sess, "m-failover-1", &dig, Some(1), 1500).await.map_err(|e| anyhow::anyhow!("{e}"))
            })?
        };
        anyhow::ensure!(!ans_b.repeat && ans_b.epoch == 1, "B must accept m-failover-1 once at epoch 1: {ans_b:?}");
        fleet.store("node-b")?.sync()?;
        let inbox_rows = session_inbox_rows(fleet.store("node-b")?, sess)?;
        anyhow::ensure!(!inbox_rows.is_empty(), "B must have inbox rows to replicate");
        fleet.mgr("node-b")?.propose(sess, 1, inbox_rows)?;
        fleet.settle()?;

        // 3. Kill B WITHOUT any handoff! Deliver the detector verdict and run measured elections on surviving members A and C.
        fleet.elect_survivor(&["node-b"],sess)?;

        let fail_a = fleet.mgr("node-a")?.failover_events();
        let fail_c = fleet.mgr("node-c")?.failover_events();
        let mut winner: Option<(String, u64)> = None;
        for (name, rx) in [("node-a", fail_a), ("node-c", fail_c)] {
            while let Ok(ev) = rx.try_recv() {
                if let FailoverEvent::Claimed { session, new_epoch, previous_leader, .. } = ev
                    && session == sess
                {
                    anyhow::ensure!(previous_leader == "node-b", "previous leader must be node-b, got {previous_leader}");
                    anyhow::ensure!(new_epoch >= 2, "failover claim must advance epoch >= 2, got {new_epoch}");
                    winner = Some((name.to_owned(), new_epoch));
                }
            }
        }
        let (winner_name, new_epoch) = winner.ok_or_else(|| anyhow::anyhow!("surviving majority {{A, C}} must elect a failover leader and emit Claimed"))?;
        let winner_st = fleet.mgr(&winner_name)?.status(sess).ok_or_else(|| anyhow::anyhow!("missing winner status"))?;
        anyhow::ensure!(winner_st.is_leader && winner_st.epoch == new_epoch, "winner must lead at epoch {new_epoch}: {winner_st:?}");

        // 4. Winner resumes its Inbox from replicated Store at `new_epoch`: retrying `m-failover-1`
        //    must return `repeat: true` (EXACTLY ONCE!) and a brand-new message succeeds at `new_epoch`!
        let winner_store = fleet.store(&winner_name)?;
        winner_store.sync()?;
        let (brought, _waiting) = crate::harness::inbox::carried_from(winner_store, sess)?;
        let winner_inbox = if winner_name == "node-a" { Arc::clone(&inbox_a) } else { Arc::clone(&inbox_c) };
        let (retry_ans, fresh_ans) = {
            let dig = digest.clone();
            crate::rt::block_on(async move {
                winner_inbox.arrive(sess, new_epoch, &brought, false, 2000).await.map_err(|e| anyhow::anyhow!("{e}"))?;
                let retry = winner_inbox.accept(sess, "m-failover-1", &dig, Some(new_epoch), 2100).await.map_err(|e| anyhow::anyhow!("{e}"))?;
                let d2 = crate::harness::inbox::digest("follow-up after failover", &[]);
                let fresh = winner_inbox.accept(sess, "m-after-failover", &d2, Some(new_epoch), 2200).await.map_err(|e| anyhow::anyhow!("{e}"))?;
                Ok::<_, anyhow::Error>((retry, fresh))
            })?
        };
        anyhow::ensure!(retry_ans.repeat, "retrying m-failover-1 after failover MUST deduplicate (repeat=true): {retry_ans:?}");
        anyhow::ensure!(!fresh_ans.repeat && fresh_ans.epoch == new_epoch, "new message after failover must succeed at new_epoch: {fresh_ans:?}");

        // 5. Bring B back online: B must step down, emit `LostLeadership`, fence its old inbox, and
        //    be UNABLE to propose or accept under its old ownership epoch (epoch 1)!
        let deadline = Instant::now() + HANG;
        while fleet.mgr("node-b")?.status(sess).is_none_or(|s| s.owner.as_deref() != Some(winner_name.as_str()) || s.epoch != new_epoch) && Instant::now() < deadline {
            fleet.settle()?;
        }
        let fail_b = fleet.mgr("node-b")?.failover_events();
        let observed:Vec<_>=std::iter::from_fn(||fail_b.try_recv().ok()).collect();
        let b_lost=observed.iter().any(|event|matches!(event,FailoverEvent::LostLeadership{session,new_epoch:e,new_leader,..}
            if session==sess && *e==new_epoch && new_leader==&winner_name));
        anyhow::ensure!(b_lost, "returning former leader B must receive LostLeadership for new leader {winner_name} at epoch {new_epoch}: {observed:?}, status {:?}",fleet.mgr("node-b")?.status(sess));
        let stale_propose = fleet.mgr("node-b")?.propose_sync(sess, 1, vec![user_event(sess, 99, "stale-write-from-B")]);
        anyhow::ensure!(stale_propose.is_err(), "returning B must be unable to propose under old epoch 1: {stale_propose:?}");

        // Fencing B's local inbox on LostLeadership also rejects any late send under old epoch 1.
        let b_inbox_refused = crate::rt::block_on(async move {
            let _ = inbox_b.fence(sess, 1).await;
            let res = inbox_b.accept(sess, "m-stale-to-b", &crate::harness::inbox::digest("late", &[]), Some(1), 2500).await;
            Ok::<_, anyhow::Error>(res.is_err())
        })?;
        anyhow::ensure!(b_inbox_refused, "fenced old leader B's inbox must refuse old-epoch send");
        Ok(())
    }

    /// Verifies that an isolated leader partitioned from its 3-voter majority advances its
    /// detector loses its trusted quorum and it steps down and emits `LostLeadership`
    /// even before reconnecting to the new leader (so its harness cannot keep accepting work!).
    #[test]
    fn isolated_leader_steps_down_via_check_quorum_and_emits_lost_leadership() -> anyhow::Result<()> {
        let fleet = Fleet::new_with_policy(&["node-a", "node-b", "node-c"], Policy { auto_failover: true, ..Policy::default() })?;
        let sess = "sess-quorum-fence";
        let open_row = Row::Session {
            session: sess.into(),
            info: Some(r#"{"id":"sess-quorum-fence","kind":"claude","target":"agent:node-b","epoch":1}"#.into()),
            meta: None,
            state: Some(r#"{"epoch":1}"#.into()),
            changes: None,
            epoch: Some(1),
            open: true,
            at: 1000,
        };
        fleet.store("node-b")?.put(vec![open_row.clone()]);
        fleet.open("node-b", sess, 1, vec![open_row])?;
        fleet.settle()?;
        anyhow::ensure!(fleet.mgr("node-b")?.status(sess).is_some_and(|s| s.is_leader && s.voters.len() == 3));

        // Partition B from A and C: tick ONLY B (no responses from A or C!).
        // `check_quorum` must step B down within `(TEST_WAIT / 2)` and emit `LostLeadership`!
        let rx_b = fleet.mgr("node-b")?.failover_events();
        // The first quorum check still counts answers from before the partition.
        fleet.detector_partition(&["node-b"],true)?;
        let quorum_ticks = raft_settings(node_id("node-b"), 1)?.core.election_tick;
        for _ in 0..quorum_ticks.saturating_mul(2) {
            fleet.mgr("node-b")?.drive_due();
            anyhow::ensure!(fleet.mgr("node-b")?.flush(HANG));
            let out = fleet.mgr("node-b")?.outgoing();
            while out.try_recv().is_ok() {}
        }
        let st_b = fleet.mgr("node-b")?.status(sess).ok_or_else(|| anyhow::anyhow!("missing status on partitioned B"))?;
        anyhow::ensure!(!st_b.is_leader, "isolated leader B must step down via check_quorum: {st_b:?}");
        let mut saw_lost = false;
        while let Ok(ev) = rx_b.try_recv() {
            if matches!(ev, FailoverEvent::LostLeadership { session, .. } if session == sess) {
                saw_lost = true;
            }
        }
        anyhow::ensure!(saw_lost, "isolated leader B must emit LostLeadership upon check_quorum step-down");
        Ok(())
    }

    /// Release Blocker #1 regression test: `propose_sync` waits for **true WAL + Raft quorum
    /// commit + state machine apply** (NOT in-memory queue admission) and returns `Err` when a
    /// partitioned leader steps down before achieving quorum commit!
    #[test]
    fn propose_sync_waits_for_quorum_commit_and_fails_on_step_down() -> anyhow::Result<()> {
        let fleet = Fleet::new_with_policy(&["node-a", "node-b", "node-c"], Policy { auto_failover: true, ..Policy::default() })?;
        let sess = "sess-quorum-sync";
        let open_row = Row::Session {
            session: sess.into(),
            info: Some(r#"{"id":"sess-quorum-sync","kind":"claude","target":"agent:node-b","epoch":1}"#.into()),
            meta: None,
            state: Some(r#"{"epoch":1}"#.into()),
            changes: None,
            epoch: Some(1),
            open: true,
            at: 1000,
        };
        fleet.store("node-b")?.put(vec![open_row.clone()]);
        fleet.open("node-b", sess, 1, vec![open_row])?;
        fleet.settle()?;
        anyhow::ensure!(fleet.mgr("node-b")?.status(sess).is_some_and(|s| s.is_leader && s.voters.len() == 3));

        // 1. Healthy quorum: `propose_sync` blocks until A/C replicate & commit, then returns `Ok(())`.
        let mgr_b = Arc::clone(fleet.mgr("node-b")?);
        let h_ok = thread::spawn(move || mgr_b.propose_sync(sess, 1, vec![user_event(sess, 1, "quorum-committed")]));
        // Pump messages across the fleet until `propose_sync` commits and returns!
        let mut ok_res = None;
        for _ in 0..64 {
            fleet.settle()?;
            if h_ok.is_finished() {
                ok_res = Some(h_ok.join().map_err(|_| anyhow::anyhow!("propose_sync thread panicked"))?);
                break;
            }
        }
        anyhow::ensure!(matches!(ok_res, Some(Ok(()))), "propose_sync must succeed once quorum commits: {ok_res:?}");

        // 2. Partition B from A and C: `propose_sync` MUST NOT return `Ok(())` while isolated, and
        //    MUST fail with `Err` when B steps down via `check_quorum`!
        let mgr_b2 = Arc::clone(fleet.mgr("node-b")?);
        let h_fail = thread::spawn(move || mgr_b2.propose_sync(sess, 1, vec![user_event(sess, 2, "uncommitted-while-isolated")]));
        // Drive B locally WITHOUT delivering to A/C -> entry sits uncommitted until `check_quorum` steps B down!
        // The first quorum check still counts answers from before the partition.
        fleet.detector_partition(&["node-b"],true)?;
        let quorum_ticks = raft_settings(node_id("node-b"), 1)?.core.election_tick;
        for _ in 0..quorum_ticks.saturating_mul(2) {
            fleet.mgr("node-b")?.drive_due();
            anyhow::ensure!(fleet.mgr("node-b")?.flush(HANG));
            let out = fleet.mgr("node-b")?.outgoing();
            while out.try_recv().is_ok() {}
            if h_fail.is_finished() {
                break;
            }
        }
        let fail_res = h_fail.join().map_err(|_| anyhow::anyhow!("partitioned propose_sync thread panicked"))?;
        anyhow::ensure!(fail_res.is_err(), "propose_sync on partitioned leader MUST fail on step-down instead of returning Ok on queue admission: {fail_res:?}");
        Ok(())
    }

    /// Release Blocker #2 regression test (Commit-Before-Claim): an elected failover leader MUST NOT
    /// emit `FailoverEvent::Claimed` or advance `epoch` while partitioned before its ownership claim
    /// actually commits across quorum!
    #[test]
    fn failover_does_not_emit_claimed_until_ownership_claim_commits() -> anyhow::Result<()> {
        let fleet = Fleet::new_with_policy(&["node-a", "node-b", "node-c"], Policy { auto_failover: true, ..Policy::default() })?;
        let sess = "sess-commit-before-claim";
        let open_row = Row::Session {
            session: sess.into(),
            info: Some(r#"{"id":"sess-commit-before-claim","kind":"claude","target":"agent:node-b","epoch":1}"#.into()),
            meta: None,
            state: Some(r#"{"epoch":1}"#.into()),
            changes: None,
            epoch: Some(1),
            open: true,
            at: 1000,
        };
        fleet.store("node-b")?.put(vec![open_row.clone()]);
        fleet.open("node-b", sess, 1, vec![open_row])?;
        fleet.settle()?;
        anyhow::ensure!(fleet.mgr("node-b")?.status(sess).is_some_and(|s| s.is_leader && s.voters.len() == 3));

        // Kill B and route ONLY election vote messages between A and C, holding all `MsgAppend` so
        // the newly elected leader CANNOT commit its ownership claim yet!
        fleet.detector_partition(&["node-b"],false)?;
        let mut winner: Option<String> = None;
        let deadline=Instant::now() + HANG;
        while Instant::now()<deadline {
            fleet.advance(&["node-b"])?;
            for n in ["node-a", "node-c"] {
                anyhow::ensure!(fleet.mgr(n)?.flush(HANG));
            }
            for from in ["node-a", "node-c"] {
                let rx = fleet.mgr(from)?.outgoing();
                while let Ok(msg) = rx.try_recv() {
                    if msg.to_name == "node-b" {
                        continue;
                    }
                    let is_vote = Message::decode(&msg.bytes).is_ok_and(|m| {
                        matches!(
                            m.msg_type,
                            MessageType::MsgRequestPreVote | MessageType::MsgRequestPreVoteResponse | MessageType::MsgRequestVote | MessageType::MsgRequestVoteResponse
                        )
                    });
                    if is_vote {
                        fleet.mgr(&msg.to_name)?.step(from, &msg.session, &msg.bytes)?;
                    }
                }
            }
            for n in ["node-a", "node-c"] {
                anyhow::ensure!(fleet.mgr(n)?.flush(HANG));
                if fleet.mgr(n)?.status(sess).is_some_and(|s| s.is_leader) {
                    winner = Some(n.to_owned());
                    break;
                }
            }
            if winner.is_some() {
                break;
            }
        }
        let winner_name = winner.ok_or_else(|| anyhow::anyhow!("either node-a or node-c must win vote from survivor"))?;
        let st_uncommitted = fleet.mgr(&winner_name)?.status(sess).ok_or_else(|| anyhow::anyhow!("missing winner status"))?;
        anyhow::ensure!(st_uncommitted.is_leader && st_uncommitted.epoch == 1, "uncommitted winner must NOT advance epoch yet: {st_uncommitted:?}");
        anyhow::ensure!(
            fleet.mgr(&winner_name)?.failover_events().try_recv().is_err(),
            "elected failover leader MUST NOT emit FailoverEvent::Claimed before its ownership claim commits!"
        );

        // Now restore `MsgAppend` delivery between {A, C}: claim commits and `Claimed` fires!
        fleet.settle_except(&["node-b"])?;
        let mut saw_claimed = false;
        let rx_w = fleet.mgr(&winner_name)?.failover_events();
        while let Ok(ev) = rx_w.try_recv() {
            if let FailoverEvent::Claimed { session, new_epoch, previous_leader, .. } = ev
                && session == sess
                && new_epoch == 2
                && previous_leader == "node-b"
            {
                saw_claimed = true;
            }
        }
        anyhow::ensure!(saw_claimed, "FailoverEvent::Claimed must fire ONLY once the epoch-2 claim commits across quorum");
        anyhow::ensure!(fleet.mgr(&winner_name)?.status(sess).is_some_and(|s| s.is_leader && s.epoch == 2));
        Ok(())
    }

    /// Verifies that `session_inbox_rows` replicates BOTH live `inbox-pending` rows AND `value: None`
    /// delete tombstones so a delivered message is REMOVED on followers (never re-delivered on failover!).
    #[test]
    fn inbox_tombstone_deletes_replicated_pending_row_on_follower() -> anyhow::Result<()> {
        let fleet = Fleet::new(&["laptop-a", "laptop-b"])?;
        let sess = "sess-inbox-tombstone";
        let open_row = Row::Session {
            session: sess.into(),
            info: Some(r#"{"id":"sess-inbox-tombstone","target":"agent:laptop-b"}"#.into()),
            meta: None,
            state: None,
            changes: None,
            epoch: Some(1),
            open: true,
            at: 1000,
        };
        let pending_key = format!("{sess}/m-delivered-1").into_bytes();
        let pending_put = Row::Inbox(Box::new(InboxRow {
            session: sess.into(),
            family: "inbox-pending".into(),
            key: pending_key.clone(),
            value: Some(br#"{"text":"hello once"}"#.to_vec()),
        }));
        fleet.store("laptop-b")?.put(vec![open_row.clone(), pending_put]);
        fleet.store("laptop-b")?.sync()?;
        let rows_1 = session_inbox_rows(fleet.store("laptop-b")?, sess)?;
        fleet.open("laptop-b", sess, 1, vec![open_row])?;
        fleet.mgr("laptop-b")?.propose(sess, 1, rows_1)?;
        fleet.settle()?;

        fleet.store("laptop-a")?.sync()?;
        let before_del = fleet.store("laptop-a")?.inbox_rows("inbox-pending", format!("{sess}/").into_bytes())?;
        anyhow::ensure!(before_del.iter().any(|(k, _, _)| *k == pending_key), "follower must receive live inbox-pending row: {before_del:?}");

        // Delete the pending row locally (simulating delivery completion) and replicate via `session_inbox_rows`!
        let source = fleet.store("laptop-b")?.clone();
        source.enable_inbox_for("laptop-b")?;
        let key = pending_key.clone();
        crate::rt::block_on(async move {
            let delete = kiln_seams::records::Write::Delete { family: "inbox-pending".into(), key };
            source.inbox_commit(kiln_seams::records::Tx { conds: Vec::new(), writes: vec![delete] }, vec![sess.to_owned()], None).await
        })??;
        let rows_2 = session_inbox_rows(fleet.store("laptop-b")?, sess)?;
        anyhow::ensure!(
            rows_2.iter().any(|r| matches!(r, Row::Inbox(i) if i.key == pending_key && i.value.is_none())),
            "session_inbox_rows must include value=None delete tombstones: {rows_2:?}"
        );
        fleet.while_pumping(|| fleet.store("laptop-b")?.replicate_inbox(sess, 1, |rows| fleet.mgr("laptop-b")?.propose_sync(sess, 1, rows)))?;
        fleet.settle()?;

        fleet.store("laptop-a")?.sync()?;
        let after_del = fleet.store("laptop-a")?.inbox_rows("inbox-pending", format!("{sess}/").into_bytes())?;
        anyhow::ensure!(
            !after_del.iter().any(|(k, _, _)| *k == pending_key),
            "replicated delete tombstone MUST remove delivered inbox-pending row on follower: {after_del:?}"
        );
        Ok(())
    }

    #[test]
    fn cp_t32_fenced_legacy_replica_repairs_compacted_projection_from_authenticated_leader() -> anyhow::Result<()> {
        let mut fleet = Fleet::new(&["voter", "replica"])?;
        let session = "sess-legacy-peer-repair";
        fleet.open("voter", session, 1, vec![user_event(session, 1, "survives")])?;
        fleet.settle()?;
        for node in ["voter", "replica"] { fleet.mgr(node)?.force_compact(session, 0)?; }
        fleet.settle()?;

        let (mgr, db, db_dir, wal_dir) = fleet.nodes.get_mut("replica").context("replica node")?;
        mgr.shutdown();
        let gid = group_id(session);
        let checkpoint = wal_dir.path().join("state").join(format!("{gid:032x}.json"));
        {
            let meta = MetaStore::open(wal_dir.path())?;
            let raw = meta.load_checkpoint_bytes(gid, &checkpoint)?.context("missing replica checkpoint")?;
            let mut saved: SavedConvo = serde_json::from_slice(&raw)?;
            saved.recovery_image = None;
            saved.projected = None;
            meta.save_checkpoint(gid, session, &serde_json::to_vec(&saved)?)?;
        }
        let (fresh_dir, fresh) = crate::convo::store::scratch()?;
        *mgr = Manager::open("replica", wal_dir.path(), Some(fresh.clone()))?;
        *db = fresh;
        *db_dir = fresh_dir;
        mgr.register_peers(["voter"]);
        mgr.mark_peer_v2("voter");
        anyhow::ensure!(mgr.status(session).is_some_and(|s| s.recovering && s.owner.is_none()));

        let deadline = Instant::now() + HANG;
        while fleet.mgr("replica")?.status(session).is_none_or(|s| s.recovering) && Instant::now() < deadline {
            for (from,(mgr,_,_,_)) in &fleet.nodes {
                mgr.drive_due();
                let _ = mgr.flush(TEST_POLL);
                let rx = mgr.outgoing();
                while let Ok(msg) = rx.try_recv() { fleet.mgr(&msg.to_name)?.step_owned(from, &msg.session, msg.bytes)?; }
            }
            thread::sleep(TEST_POLL);
        }
        fleet.settle()?;
        anyhow::ensure!(fleet.store("replica")?.kept(session, 8)?.is_some_and(|s| s.events.iter().any(|e| e.text == "survives")));
        Ok(())
    }

    /// Rolling-upgrade compatibility test: a peer that did NOT advertise `CONVO_RAFT_V2` is NEVER
    /// sent undecodable `KRC1` chunked wire frames or `WireEntry::Part` oversized WAL entries.
    #[test]
    fn legacy_peer_without_v2_is_not_sent_krc1_frames() -> anyhow::Result<()> {
        let (_sd_b, store_b) = crate::convo::store::scratch()?;
        let wal_b = tempfile::tempdir()?;
        let mgr_b = Manager::open("laptop-b", wal_b.path(), Some(store_b.clone()))?;

        let (_sd_leg, store_leg) = crate::convo::store::scratch()?;
        let wal_leg = tempfile::tempdir()?;
        let mgr_leg = Manager::open("laptop-legacy", wal_leg.path(), Some(store_leg.clone()))?;

        // Deliberately DO NOT call `mgr_b.mark_peer_v2("laptop-legacy")`!
        mgr_b.register_peers(["laptop-legacy"]);
        mgr_leg.register_peers(["laptop-b"]);

        let sess = "sess-legacy-compat";
        let open_row = Row::Session {
            session: sess.into(),
            info: Some(r#"{"id":"sess-legacy-compat","target":"agent:laptop-b"}"#.into()),
            meta: None,
            state: None,
            changes: None,
            epoch: Some(1),
            open: true,
            at: 1000,
        };
        store_b.put(vec![open_row.clone()]);
        let founder = mgr_b.clone();
        let opening = thread::spawn(move || founder.open_leader(sess, 1, vec![open_row]));

        // Pump until the legacy replica confirms the founding entry.
        let deadline = Instant::now() + HANG;
        while !opening.is_finished() && Instant::now() < deadline {
            flushed(&mgr_b)?;
            flushed(&mgr_leg)?;
            let rx_b = mgr_b.outgoing();
            while let Ok(m) = rx_b.try_recv() {
                anyhow::ensure!(m.bytes.get(..4) != Some(WIRE_CHUNK_MAGIC.as_slice()), "must never send KRC1 frame to legacy peer");
                mgr_leg.step("laptop-b", &m.session, &m.bytes)?;
            }
            let rx_l = mgr_leg.outgoing();
            while let Ok(m) = rx_l.try_recv() {
                mgr_b.step("laptop-legacy", &m.session, &m.bytes)?;
            }
            mgr_b.drive_due();
            mgr_leg.drive_due();
        }
        opening.join().map_err(|_| anyhow::anyhow!("legacy founder stopped"))??;
        anyhow::ensure!(mgr_b.status(sess).is_some_and(|s| s.learners.contains(&node_id("laptop-legacy"))), "legacy peer must join via v1 framing");

        // 1. Oversized single row requiring `WireEntry::Part` MUST be refused cleanly rather than
        //    fencing the legacy peer with undecodable `WireEntry::Part` entries!
        let huge = user_event(sess, 1, &"Q".repeat(1200 * 1024));
        let part_res = mgr_b.propose_sync(sess, 1, vec![user_event(sess, 501, "before"), huge, user_event(sess, 502, "after")]);
        anyhow::ensure!(part_res.is_err(), "proposing WireEntry::Part with legacy peer in group must fail explicitly: {part_res:?}");
        flushed(&mgr_leg)?;
        anyhow::ensure!(mgr_leg.status(sess).is_some_and(|s| !s.recovering) && mgr_leg.recovering().is_empty(), "legacy peer must suffer no corrupt entry");
        anyhow::ensure!(store_b.kept(sess, 20)?.is_some_and(|k| k.events.iter().all(|e| e.text != "before" && e.text != "after")), "rejecting a mixed operation must project no prefix or suffix");

        // 2. Oversized snapshot (> WIRE_PART_MAX) for a late legacy peer MUST NOT emit KRC1 frames!
        let pad = "p".repeat(1800);
        for seq in 1..=320u64 {
            let ev = user_event(sess, seq, &format!("m-{seq}-{pad}"));
            store_b.put(vec![ev.clone()]);
            mgr_b.propose(sess, 1, vec![ev])?;
        }
        flushed(&mgr_b)?;
        mgr_b.force_compact(sess, 0)?;
        flushed(&mgr_b)?;

        // Register a second late legacy peer without `mark_peer_v2` and confirm zero KRC1 frames!
        mgr_b.register_peers(["laptop-legacy", "laptop-legacy-late"]);
        for _ in 0..8 {
            mgr_b.drive_due();
            flushed(&mgr_b)?;
            let rx_b = mgr_b.outgoing();
            while let Ok(m) = rx_b.try_recv() {
                anyhow::ensure!(
                    m.bytes.get(..4) != Some(WIRE_CHUNK_MAGIC.as_slice()),
                    "must NEVER emit KRC1 chunked snapshot frame to non-v2 peer {}",
                    m.to_name
                );
            }
        }
        Ok(())
    }

    #[test]
    fn convo_raft_v3_binary_codec_chunking_and_mixed_version_fallback() -> anyhow::Result<()> {
        let sess = "sess-v3-codec";
        let all_rows = vec![
            Row::Session {
                session: sess.into(),
                info: Some(r#"{"id":"sess-v3-codec","target":"agent:node-a"}"#.into()),
                meta: Some(r#"{"title":"v3"}"#.into()),
                state: Some(r#"{"epoch":1}"#.into()),
                changes: Some("[]".into()),
                epoch: Some(1),
                open: true,
                at: 1001,
            },
            Row::Event(Box::new(EventRow {
                session: sess.into(),
                id: "ev-1".into(),
                seq: 1,
                at: 1002,
                parent: Some("p-0".into()),
                by: Some("user".into()),
                kind: "user".into(),
                level: Some("info".into()),
                tool: Some("Bash".into()),
                status: Some("done".into()),
                text: "binary postcard entry".into(),
                body: r#"{"k":1}"#.into(),
            })),
            Row::Reset { session: sess.into(), from: Some(2), at: 1003 },
            Row::Closed { session: sess.into(), at: 1004 },
            Row::Record(Box::new(RecordRow {
                session: sess.into(),
                source: "rollout.jsonl".into(),
                n: 5,
                end: 128,
                line: "{\"type\":\"log\"}".into(),
                kept: Some(vec![0x01, 0x02, 0xff]),
            })),
            Row::RecordReset { session: sess.into(), source: "rollout.jsonl".into(), at: 1006 },
            Row::Inbox(Box::new(crate::convo::rows::InboxRow {
                session: sess.into(),
                family: "turn".into(),
                key: vec![0x00, 0xff, 0x80, 0xfe, b'k'],
                value: Some(vec![0xde, 0xad, 0xbe, 0xef]),
            })),
            Row::Machine { session: sess.into(), machine: "node-a".into() },
        ];
        let entry = ConvoEntry {
            process_loss: None,
            owner_run: Some(42),
            reaffirm: false,
            seal_voters: vec![1, 2, 3],
            genesis_charter: Some([7u8; 32]),
            genesis_members: vec![1, 2],
            seal: Some([9u8; 32]),
            opening: Some(false),
            session: sess.into(),
            leader: "node-a".into(),
            epoch: 1,
            rows: all_rows,
            policy: Some(Policy { auto_failover: true, faults: Some(2) }),
            claim_from: Some(0),
            native_move: Some(MoveIntent {
                leadership_only: false,
                cancel: false,
                ready: false,
                epoch: 1,
                target: "node-b".into(),
                digest: "a".repeat(64),
            }),
        };

        // 1. KCE3 round-trip and legacy JSON decode compatibility.
        let v3_bytes = encode_convo_entry_v3(&entry)?;
        let json_bytes = serde_json::to_vec(&entry)?;
        anyhow::ensure!(v3_bytes.starts_with(&ENTRY_V3_MAGIC), "v3 entry must carry KCE3 magic");
        anyhow::ensure!(v3_bytes.len() == measure_convo_entry_v3(&entry)?, "measured v3 length must match encoded bytes");
        anyhow::ensure!(v3_bytes.len() < json_bytes.len(), "KCE3 binary encoding ({}) should be more compact than JSON ({})", v3_bytes.len(), json_bytes.len());
        let decoded_v3 = decode_convo_entry(&v3_bytes)?;
        let decoded_json = decode_convo_entry(&json_bytes)?;
        anyhow::ensure!(serde_json::to_vec(&decoded_v3)? == serde_json::to_vec(&entry)?, "KCE3 round-trip must preserve all fields identically");
        anyhow::ensure!(serde_json::to_vec(&decoded_json)? == serde_json::to_vec(&entry)?, "legacy JSON decode must remain compatible");

        // 2. KCE3 + KCP3 wire emission across an all-v3 2-node fleet.
        let (_sd_a, store_a) = crate::convo::store::scratch()?;
        let (_sd_b, store_b) = crate::convo::store::scratch()?;
        let wal_a = tempfile::tempdir()?;
        let wal_b = tempfile::tempdir()?;
        let mgr_a = Manager::open("v3-a", wal_a.path(), Some(store_a.clone()))?;
        let mgr_b = Manager::open("v3-b", wal_b.path(), Some(store_b.clone()))?;
        for (mgr, peer) in [(&mgr_a, "v3-b"), (&mgr_b, "v3-a")] {
            mgr.register_peers([peer]);
            mgr.mark_peer_v2(peer);
            mgr.set_peer_v3(node_id(peer), true);
            mgr.set_peer_executor(peer, true);
        }
        let mut saw_kce3 = false;
        let mut saw_kcp3 = false;
        let pump_pair = |a: &Arc<Manager>, b: &Arc<Manager>, seen_kce3: &mut bool, seen_kcp3: &mut bool| -> anyhow::Result<()> {
            flushed(a)?;
            flushed(b)?;
            while let Ok(m) = a.outgoing().try_recv() {
                if let Ok(proto) = Message::decode(&m.bytes) {
                    for e in &proto.entries {
                        if e.data.starts_with(&ENTRY_V3_MAGIC) { *seen_kce3 = true; }
                        if e.data.starts_with(&CHUNK_V3_MAGIC) { *seen_kcp3 = true; }
                    }
                }
                b.step("v3-a", &m.session, &m.bytes)?;
            }
            while let Ok(m) = b.outgoing().try_recv() {
                a.step("v3-b", &m.session, &m.bytes)?;
            }
            a.drive_due();
            b.drive_due();
            Ok(())
        };
        let open_a = mgr_a.clone();
        let opening = thread::spawn(move || open_a.open_leader("sess-v3-wire", 1, vec![user_event("sess-v3-wire", 1, "hello-v3")]));
        let deadline = Instant::now() + HANG;
        while !opening.is_finished() && Instant::now() < deadline {
            pump_pair(&mgr_a, &mgr_b, &mut saw_kce3, &mut saw_kcp3)?;
        }
        opening.join().map_err(|_| anyhow::anyhow!("v3 open thread stopped"))??;
        anyhow::ensure!(saw_kce3, "all-v3 group must emit KCE3 binary log entries on the wire");

        let huge_text = "V".repeat(1_200_000);
        let prop_a = mgr_a.clone();
        let huge_for_prop = huge_text.clone();
        let proposing = thread::spawn(move || prop_a.propose_sync("sess-v3-wire", 1, vec![user_event("sess-v3-wire", 2, &huge_for_prop)]));
        let deadline = Instant::now() + HANG;
        while !proposing.is_finished() && Instant::now() < deadline {
            pump_pair(&mgr_a, &mgr_b, &mut saw_kce3, &mut saw_kcp3)?;
        }
        proposing.join().map_err(|_| anyhow::anyhow!("v3 oversized propose thread stopped"))??;
        anyhow::ensure!(saw_kcp3, "all-v3 group must emit KCP3 raw binary chunk frames for oversized entries");
        store_b.sync()?;
        let kept_b = store_b.kept("sess-v3-wire", 10)?.context("v3 follower missing replicated session")?;
        anyhow::ensure!(kept_b.events.iter().any(|e| e.seq == 2 && e.text == huge_text), "KCP3 reassembly must match oversized row byte-for-byte");

        // 3. Mixed-version rolling-upgrade fallback: v2-only peer (no v3) never receives KCE3/KCP3.
        let (_sd_m1, store_m1) = crate::convo::store::scratch()?;
        let (_sd_m2, store_m2) = crate::convo::store::scratch()?;
        let wal_m1 = tempfile::tempdir()?;
        let wal_m2 = tempfile::tempdir()?;
        let mgr_m1 = Manager::open("mix-v3", wal_m1.path(), Some(store_m1.clone()))?;
        let mgr_m2 = Manager::open("mix-v2", wal_m2.path(), Some(store_m2.clone()))?;
        mgr_m1.register_peers(["mix-v2"]);
        mgr_m1.mark_peer_v2("mix-v2");
        mgr_m1.set_peer_v3(node_id("mix-v2"), false);
        mgr_m1.set_peer_executor("mix-v2", true);
        mgr_m2.register_peers(["mix-v3"]);
        mgr_m2.mark_peer_v2("mix-v3");
        mgr_m2.set_peer_executor("mix-v3", true);
        let open_m1 = mgr_m1.clone();
        let opening_mix = thread::spawn(move || open_m1.open_leader("sess-mixed", 1, vec![user_event("sess-mixed", 1, "compat-json")]));
        let deadline = Instant::now() + HANG;
        while !opening_mix.is_finished() && Instant::now() < deadline {
            flushed(&mgr_m1)?;
            flushed(&mgr_m2)?;
            while let Ok(m) = mgr_m1.outgoing().try_recv() {
                if let Ok(proto) = Message::decode(&m.bytes) {
                    for e in &proto.entries {
                        anyhow::ensure!(!is_v3_entry(&e.data), "must NEVER emit KCE3/KCP3 to non-v3 peer");
                    }
                }
                mgr_m2.step("mix-v3", &m.session, &m.bytes)?;
            }
            while let Ok(m) = mgr_m2.outgoing().try_recv() {
                mgr_m1.step("mix-v2", &m.session, &m.bytes)?;
            }
            mgr_m1.drive_due();
            mgr_m2.drive_due();
        }
        opening_mix.join().map_err(|_| anyhow::anyhow!("mixed open thread stopped"))??;
        let big_compat = "C".repeat(1_200_000);
        let prop_m1 = mgr_m1.clone();
        let big_for_mix = big_compat.clone();
        let prop_mix = thread::spawn(move || prop_m1.propose_sync("sess-mixed", 1, vec![user_event("sess-mixed", 2, &big_for_mix)]));
        let deadline = Instant::now() + HANG;
        let mut saw_legacy_part = false;
        while !prop_mix.is_finished() && Instant::now() < deadline {
            flushed(&mgr_m1)?;
            flushed(&mgr_m2)?;
            while let Ok(m) = mgr_m1.outgoing().try_recv() {
                if let Ok(proto) = Message::decode(&m.bytes) {
                    for e in &proto.entries {
                        anyhow::ensure!(!is_v3_entry(&e.data), "must NEVER emit KCE3/KCP3 chunk to non-v3 peer");
                        if e.data.starts_with(br#"{"chunk_id":"#) { saw_legacy_part = true; }
                    }
                }
                mgr_m2.step("mix-v3", &m.session, &m.bytes)?;
            }
            while let Ok(m) = mgr_m2.outgoing().try_recv() {
                mgr_m1.step("mix-v2", &m.session, &m.bytes)?;
            }
            mgr_m1.drive_due();
            mgr_m2.drive_due();
        }
        prop_mix.join().map_err(|_| anyhow::anyhow!("mixed oversized propose stopped"))??;
        anyhow::ensure!(saw_legacy_part, "mixed v3/v2 group must fall back to legacy JSON WirePart chunking");
        store_m2.sync()?;
        let kept_m2 = store_m2.kept("sess-mixed", 10)?.context("v2 peer missing replicated session")?;
        anyhow::ensure!(kept_m2.events.iter().any(|e| e.seq == 2 && e.text == big_compat), "v2 peer must apply fallback chunked entry");
        Ok(())
    }

    #[test]
    fn default_policy_enables_automatic_multi_voter_failover() -> anyhow::Result<()> {
        anyhow::ensure!(Policy::default().auto_failover, "Policy::default().auto_failover must default to true");
        // 1-node fleet stays a single voter and operates cleanly.
        let solo = Fleet::new(&["solo-node"])?;
        let solo_st = solo.open("solo-node", "sess-solo", 1, vec![user_event("sess-solo", 1, "solo")])?;
        anyhow::ensure!(solo_st.is_leader && solo_st.voters == [node_id("solo-node")], "1-node fleet must keep 1 voter: {solo_st:?}");

        // 3-node fleet with default Policy auto-promotes to 3 voters and fails over on leader crash.
        let fleet = Fleet::new(&["auto-a", "auto-b", "auto-c"])?;
        let sess = "sess-default-failover";
        let opened = fleet.open("auto-a", sess, 1, vec![user_event(sess, 1, "before-crash")])?;
        fleet.settle()?;
        anyhow::ensure!(opened.is_leader && opened.voters.len() == 3, "default policy on 3-node fleet must establish 3 voters: {opened:?}");

        let rx_b = fleet.mgr("auto-b")?.failover_events();
        let rx_c = fleet.mgr("auto-c")?.failover_events();
        fleet.elect_survivor(&["auto-a"], sess)?;
        let new_leader = ["auto-b", "auto-c"]
            .into_iter()
            .find(|n| fleet.mgr(n).ok().and_then(|m| m.owned_epoch(sess)) == Some(2))
            .context("surviving quorum must elect a new owner at epoch 2 under Policy::default()")?;
        let claimed = rx_b.try_recv().ok().into_iter().chain(rx_c.try_recv().ok()).any(|ev| matches!(ev, FailoverEvent::Claimed { ref session, new_epoch: 2, .. } if session == sess));
        anyhow::ensure!(claimed, "surviving leader must emit FailoverEvent::Claimed on default multi-voter failover");

        fleet.while_pumping(|| fleet.mgr(new_leader)?.propose_sync(sess, 2, vec![user_event(sess, 2, "after-failover")]))?;
        fleet.settle_except(&["auto-a"])?;
        let other = if new_leader == "auto-b" { "auto-c" } else { "auto-b" };
        fleet.store(other)?.sync()?;
        let kept = fleet.store(other)?.kept(sess, 10)?.context("surviving follower missing session")?;
        anyhow::ensure!(kept.events.iter().map(|e| e.text.as_str()).eq(["before-crash", "after-failover"]), "events={:?}", kept.events);
        Ok(())
    }

    #[test]
    fn transfer_leadership_async_explicit_auto_and_errors() -> anyhow::Result<()> {
        let fleet = Fleet::new(&["tr-a", "tr-b", "tr-c"])?;
        let sess = "sess-async-transfer";
        let sess_auto = "sess-async-transfer-auto";
        fleet.open("tr-a", sess, 1, vec![user_event(sess, 1, "start")])?;
        fleet.open("tr-b", sess_auto, 1, vec![user_event(sess_auto, 1, "start-auto")])?;
        fleet.settle()?;
        fleet.detector_partition(&[], false)?;
        fleet.settle()?;

        // 1. Explicit leadership-only target transfer `a -> b`: `tr-b` takes Raft leadership while
        // execution ownership remains on `tr-a` at epoch 1 (`leadership_only: true`, 2d6488c3bd).
        let id_b = node_id("tr-b");
        fleet.while_pumping(|| {
            let mgr = fleet.mgr("tr-a")?.clone();
            crate::rt::block_on(async move { mgr.transfer_leadership(sess, Some(id_b)).await })
        })?;
        fleet.settle()?;
        anyhow::ensure!(
            fleet.mgr("tr-b")?.status(sess).is_some_and(|s| s.is_leader && s.owner.as_deref() == Some("tr-a") && s.epoch == 1),
            "tr-b must hold Raft leadership while preserving execution owner tr-a at epoch 1: {:?}",
            fleet.mgr("tr-b")?.status(sess)
        );

        // 2. Auto-pick best caught-up voter (`to = None`) from an active leader+owner `tr-b`.
        fleet.while_pumping(|| {
            let mgr = fleet.mgr("tr-b")?.clone();
            crate::rt::block_on(async move { mgr.transfer_leadership(sess_auto, None).await })
        })?;
        fleet.settle()?;
        anyhow::ensure!(!fleet.mgr("tr-b")?.status(sess_auto).is_some_and(|s| s.is_leader), "tr-b must step down after None auto-transfer");
        let winner = ["tr-a", "tr-c"]
            .into_iter()
            .find(|n| fleet.mgr(n).ok().and_then(|m| m.status(sess_auto)).is_some_and(|s| s.is_leader && s.owner.as_deref() == Some("tr-b") && s.epoch == 1))
            .context("an eligible voter (tr-a or tr-c) must become Raft leader preserving owner tr-b at epoch 1")?;

        // 3. Error cases: unknown peer id & solo node with no eligible peer.
        let mgr_w = fleet.mgr(winner)?.clone();
        let bad_target = crate::rt::block_on(async move { mgr_w.transfer_leadership(sess_auto, Some(node_id("ghost-node"))).await });
        anyhow::ensure!(bad_target.is_err(), "transfer to unknown peer must return an error");

        let solo = Fleet::new(&["tr-solo"])?;
        solo.open("tr-solo", "sess-solo-tr", 1, vec![user_event("sess-solo-tr", 1, "only")])?;
        let mgr_s = solo.mgr("tr-solo")?.clone();
        let solo_res = crate::rt::block_on(async move { mgr_s.transfer_leadership("sess-solo-tr", None).await });
        anyhow::ensure!(solo_res.is_err(), "transfer on solo node with no eligible peers must return an error");
        Ok(())
    }

    #[test]
    fn drain_before_shutdown_is_rto_bounded_honors_transfer_rejects_late_propose_and_releases_wal_lock_last() -> anyhow::Result<()> {
        // Part A: stalled/disconnected peer does not hang shutdown, late proposals are rejected,
        // and `.wal-owner.lock` is released only after all shard threads join.
        let (_sd_a, store_a) = crate::convo::store::scratch()?;
        let (_sd_b, store_b) = crate::convo::store::scratch()?;
        let wal_a = tempfile::tempdir()?;
        let wal_b = tempfile::tempdir()?;
        let mgr_a = Manager::open("sd-a", wal_a.path(), Some(store_a.clone()))?;
        let mgr_b = Manager::open("sd-b", wal_b.path(), Some(store_b.clone()))?;
        for (m, p) in [(&mgr_a, "sd-b"), (&mgr_b, "sd-a")] {
            m.register_peers([p]);
            m.mark_peer_v2(p);
            m.set_peer_v3(node_id(p), true);
            m.set_peer_executor(p, true);
        }
        let opener = mgr_a.clone();
        let open_h = thread::spawn(move || opener.open_leader("sess-sd", 1, vec![user_event("sess-sd", 1, "init")]));
        let deadline = Instant::now() + HANG;
        while !open_h.is_finished() && Instant::now() < deadline {
            flushed(&mgr_a)?;
            flushed(&mgr_b)?;
            while let Ok(m) = mgr_a.outgoing().try_recv() { mgr_b.step("sd-a", &m.session, &m.bytes)?; }
            while let Ok(m) = mgr_b.outgoing().try_recv() { mgr_a.step("sd-b", &m.session, &m.bytes)?; }
            mgr_a.drive_due();
            mgr_b.drive_due();
        }
        open_h.join().map_err(|_| anyhow::anyhow!("open stopped"))??;

        // Mark peer unreachable and queue a proposal right before shutdown so drain must break promptly.
        mgr_a.peer_unreachable("sd-b");
        let _ = mgr_a.propose("sess-sd", 1, vec![user_event("sess-sd", 2, "unconfirmable-during-shutdown")]);
        let stop_started = Instant::now();
        mgr_a.shutdown();
        anyhow::ensure!(stop_started.elapsed() < HANG, "shutdown with disconnected peer must complete promptly, took {:?}", stop_started.elapsed());
        anyhow::ensure!(mgr_a.threads.lock().is_empty() && mgr_a.wal_lock.lock().is_none(), "all shard threads must join before releasing .wal-owner.lock");

        // Late proposal after shutdown MUST be rejected cleanly.
        let late = mgr_a.propose("sess-sd", 1, vec![user_event("sess-sd", 3, "late")]);
        anyhow::ensure!(late.is_err(), "late proposal after shutdown must be rejected: {late:?}");

        // Immediate reopen acquires `.wal-owner.lock` cleanly without EWOULDBLOCK.
        let (_sd_a2, store_a2) = crate::convo::store::scratch()?;
        let reopened = Manager::open("sd-a", wal_a.path(), Some(store_a2))?;
        anyhow::ensure!(reopened.status("sess-sd").is_some(), "reopened manager must recover session after clean lock handoff");
        reopened.shutdown();
        mgr_b.shutdown();

        // Part B: Input::Transfer sent right as shutdown begins is honored during drain.
        let fleet = Fleet::new(&["dr-a", "dr-b", "dr-c"])?;
        let sess = "sess-drain-transfer";
        fleet.open("dr-a", sess, 1, vec![user_event(sess, 1, "before-drain")])?;
        fleet.settle()?;
        fleet.detector_partition(&[], false)?;

        let mgr_dr_a = fleet.mgr("dr-a")?.clone();
        let target_c = node_id("dr-c");
        let (reply_tx, mut reply_rx) = futures::channel::oneshot::channel();
        // Queue Input::Transfer followed immediately by Input::Shutdown on dr-a so
        // `drain_before_shutdown` deterministically drains the active transfer before exit!
        mgr_dr_a.shard_tx(sess)?.send(Input::Transfer {
            session: sess.into(),
            target: TransferTarget::Id(target_c),
            epoch: None,
            digest: None,
            reply: reply_tx,
        }).map_err(|_| anyhow::anyhow!("dr-a shard closed before transfer"))?;
        {
            let mut adm = mgr_dr_a.admission.lock();
            adm.closing = true;
            for tx in &mgr_dr_a.shards {
                let _ = tx.send(Input::Shutdown);
            }
        }

        // Pump messages across dr-a, dr-b, dr-c while dr-a drains its shutdown transfer.
        let mut accepted: Option<anyhow::Result<TransferAccepted>> = None;
        let deadline = Instant::now() + HANG;
        while !fleet.mgr("dr-c")?.status(sess).is_some_and(|s| s.is_leader) && Instant::now() < deadline {
            if accepted.is_none()
                && let Ok(Some(res)) = reply_rx.try_recv()
            {
                anyhow::ensure!(res.is_ok(), "drain_before_shutdown refused Input::Transfer: {res:?}");
                accepted = Some(res);
            }
            for name in ["dr-a", "dr-b", "dr-c"] {
                let m = fleet.mgr(name)?;
                while let Ok(msg) = m.outgoing().try_recv() {
                    if let Ok(dest) = fleet.mgr(&msg.to_name) {
                        let _ = dest.step(name, &msg.session, &msg.bytes);
                    }
                }
                m.drive_due();
            }
            // Pump faster than `dr-a`'s simulated-detector `shutdown_drain_bound()` (~20ms) so
            // `MoveIntent` + `MsgTimeoutNow` round trips complete before `dr-a`'s drain expires
            // even on real-disk filesystems (APFS/NTFS/ext4) where `sync_data` exceeds one loop pass.
            thread::sleep(Duration::from_millis(2));
        }
        let accepted = match accepted {
            Some(res) => res,
            None => futures::executor::block_on(reply_rx).map_err(|_| anyhow::anyhow!("drain transfer reply dropped"))?,
        };
        anyhow::ensure!(accepted.is_ok(), "drain_before_shutdown must honor Input::Transfer: {accepted:?}");
        anyhow::ensure!(fleet.mgr("dr-c")?.status(sess).is_some_and(|s| s.is_leader), "dr-c must receive leadership during dr-a shutdown drain");
        mgr_dr_a.shutdown();
        Ok(())
    }

    #[test]
    fn w1e_enrolled_v3_member_rolled_back_to_v2_triggers_compaction_and_catches_up() -> anyhow::Result<()> {
        let fleet = Fleet::new(&["rb-a", "rb-b", "rb-c"])?;
        let sess = "sess-v3-rollback";
        fleet.open("rb-a", sess, 1, vec![user_event(sess, 1, "initial-v3")])?;
        fleet.settle()?;
        fleet.while_pumping(|| fleet.mgr("rb-a")?.propose_sync(sess, 1, vec![user_event(sess, 2, "v3-entry-2")]))?;
        fleet.settle()?;

        // Simulate enrolled member rb-c disconnecting and reconnecting rolled back to v2 (no v3).
        fleet.mgr("rb-a")?.peer_unreachable("rb-c");
        fleet.while_pumping(|| {
            fleet.mgr("rb-a")?.propose(sess, 1, vec![user_event(sess, 3, "while-c-down")])?;
            Ok(())
        })?;
        fleet.settle_except(&["rb-c"])?;
        // rb-c reconnects atomically advertising v2=true, v3=false, executor=true.
        fleet.mgr("rb-a")?.register_members_v3(vec![("rb-c".into(), true, false, true)]);
        fleet.settle()?;
        fleet.while_pumping(|| fleet.mgr("rb-a")?.propose_sync(sess, 1, vec![user_event(sess, 4, "after-rollback-json")]))?;
        fleet.settle()?;

        fleet.store("rb-c")?.sync()?;
        let kept = fleet.store("rb-c")?.kept(sess, 16)?.context("rb-c missing session after v2 rollback")?;
        anyhow::ensure!(
            kept.events.iter().any(|e| e.text == "after-rollback-json"),
            "rolled-back v2 member must catch up via snapshot compaction: {:?}",
            kept.events
        );
        Ok(())
    }

    #[test]
    fn w1e_cancelled_leadership_transfer_clears_native_move_and_allows_subsequent_transfer() -> anyhow::Result<()> {
        let fleet = Fleet::new(&["ct-a", "ct-b", "ct-c"])?;
        let sess = "sess-cancel-transfer";
        fleet.open("ct-a", sess, 1, vec![user_event(sess, 1, "init")])?;
        fleet.settle()?;
        fleet.detector_partition(&[], false)?;
        fleet.settle()?;

        // Start a leadership transfer to ct-b, then make ct-b unreachable so ct-a abandons it
        // and commits `MoveIntent { leadership_only: true, cancel: true }`.
        let mgr_a = fleet.mgr("ct-a")?.clone();
        let id_b = node_id("ct-b");
        let id_c = node_id("ct-c");
        let transfer_res = thread::scope(|scope| -> anyhow::Result<anyhow::Result<()>> {
            let mgr_task = mgr_a.clone();
            let task = scope.spawn(move || crate::rt::block_on(async move { mgr_task.transfer_leadership(sess, Some(id_b)).await }));
            // Wait briefly for Transfer to be accepted, then mark ct-b unreachable.
            let deadline = Instant::now() + HANG;
            while !mgr_a.shared.lock().active_transfers.contains(sess) && !task.is_finished() && Instant::now() < deadline {
                fleet.settle_except(&["ct-b"])?;
            }
            mgr_a.peer_unreachable("ct-b");
            while !task.is_finished() && Instant::now() < deadline {
                fleet.settle_except(&["ct-b"])?;
            }
            task.join().map_err(|_| anyhow::anyhow!("transfer task panicked"))
        })?;
        anyhow::ensure!(transfer_res.is_err(), "transfer to unreachable target must abort cleanly");
        fleet.settle_except(&["ct-b"])?;

        // Now transfer leadership to ct-c — must succeed without being wedged by stale `native_move`!
        let second = thread::scope(|scope| -> anyhow::Result<anyhow::Result<()>> {
            let mgr_task = mgr_a.clone();
            let task = scope.spawn(move || crate::rt::block_on(async move { mgr_task.transfer_leadership(sess, Some(id_c)).await }));
            let deadline = Instant::now() + HANG;
            while !task.is_finished() && Instant::now() < deadline {
                fleet.settle_except(&["ct-b"])?;
            }
            task.join().map_err(|_| anyhow::anyhow!("second transfer task panicked"))
        })?;
        anyhow::ensure!(second.is_ok(), "subsequent transfer after cancelled leadership transfer must succeed: {second:?}");
        fleet.settle_except(&["ct-b"])?;
        let st_c = fleet.mgr("ct-c")?.status(sess).context("ct-c status")?;
        anyhow::ensure!(st_c.is_leader, "ct-c must hold Raft leadership");
        anyhow::ensure!(st_c.owner.as_deref() == Some("ct-a") && st_c.epoch == 1, "leadership-only transfer must preserve execution owner ct-a at epoch 1: {st_c:?}");
        Ok(())
    }

    #[test]
    fn leadership_only_transfer_never_triggers_remote_failover_claim() -> anyhow::Result<()> {
        let fleet = Fleet::new(&["lo-a", "lo-b", "lo-c"])?;
        let sess = "sess-leadership-only";
        fleet.open("lo-a", sess, 1, vec![user_event(sess, 1, "init")])?;
        fleet.settle()?;
        fleet.detector_partition(&[], false)?;
        fleet.settle()?;

        let mgr_a = fleet.mgr("lo-a")?.clone();
        let mgr_b = fleet.mgr("lo-b")?.clone();
        let failover_b = mgr_b.failover_events();
        let id_b = node_id("lo-b");
        let res = thread::scope(|scope| -> anyhow::Result<anyhow::Result<()>> {
            let m = mgr_a.clone();
            let task = scope.spawn(move || crate::rt::block_on(async move { m.transfer_leadership(sess, Some(id_b)).await }));
            let deadline = Instant::now() + HANG;
            while !task.is_finished() && Instant::now() < deadline {
                fleet.settle()?;
                thread::sleep(Duration::from_millis(5));
            }
            task.join().map_err(|_| anyhow::anyhow!("transfer task panicked"))
        })?;
        anyhow::ensure!(res.is_ok(), "leadership_only transfer should succeed: {res:?}");
        fleet.settle()?;

        let st_b = mgr_b.status(sess).context("lo-b status")?;
        let st_a = mgr_a.status(sess).context("lo-a status")?;
        anyhow::ensure!(st_b.is_leader, "lo-b must hold Raft leadership");
        anyhow::ensure!(st_b.owner.as_deref() == Some("lo-a") && st_b.epoch == 1, "lo-b must NOT propose_claim or bump epoch on leadership_only transfer: {st_b:?}");
        anyhow::ensure!(st_a.owner.as_deref() == Some("lo-a") && st_a.epoch == 1, "lo-a must retain execution ownership at epoch 1: {st_a:?}");
        while let Ok(ev) = failover_b.try_recv() {
            anyhow::ensure!(!matches!(ev, FailoverEvent::Claimed { .. }), "leadership_only transfer must never emit FailoverEvent::Claimed on remote peer: {ev:?}");
        }
        Ok(())
    }

    #[test]
    fn w1e_concurrent_shutdown_serializes_thread_join_before_wal_lock_release() -> anyhow::Result<()> {
        let (_sd, store) = crate::convo::store::scratch()?;
        let wal = tempfile::tempdir()?;
        let mgr = Manager::open("conc-sd", wal.path(), Some(store))?;
        mgr.open_leader("sess-conc-sd", 1, vec![user_event("sess-conc-sd", 1, "ok")])?;
        let m1 = mgr.clone();
        let m2 = mgr.clone();
        thread::scope(|scope| {
            let h1 = scope.spawn(move || m1.shutdown());
            let h2 = scope.spawn(move || m2.shutdown());
            let _ = h1.join();
            let _ = h2.join();
        });
        anyhow::ensure!(mgr.threads.lock().is_empty() && mgr.wal_lock.lock().is_none());
        Ok(())
    }

    #[test]
    fn multi_shard_concurrency_isolates_busy_shard_from_other_shards() -> anyhow::Result<()> {
        let num_shards = 4usize;
        let (_sd, store) = crate::convo::store::scratch()?;
        let wal = tempfile::tempdir()?;
        let mgr = Manager::open_with_worker_shards("sharded-node", wal.path(), Some(store.clone()), num_shards)?;
        anyhow::ensure!(mgr.shards.len() == num_shards, "expected {num_shards} shard worker threads");

        let busy_sess = "sess-shard-busy-0";
        let busy_shard = shard_of(busy_sess, num_shards);
        let fast_sess = (0..128)
            .map(|i| format!("sess-shard-fast-{i}"))
            .find(|s| shard_of(s, num_shards) != busy_shard)
            .context("failed to find session on a distinct shard")?;
        anyhow::ensure!(shard_of(&fast_sess, num_shards) != busy_shard);

        mgr.open_leader(busy_sess, 1, vec![user_event(busy_sess, 1, "busy-open")])?;
        mgr.open_leader(&fast_sess, 1, vec![user_event(&fast_sess, 1, "fast-open")])?;

        // Flood busy_sess on shard A concurrently while committing on fast_sess on shard B.
        let flood_mgr = mgr.clone();
        let flood = thread::spawn(move || -> anyhow::Result<()> {
            let big = "B".repeat(32 * 1024);
            for seq in 2..=60u64 {
                flood_mgr.propose(busy_sess, 1, vec![user_event(busy_sess, seq, &big)])?;
            }
            flood_mgr.propose_sync(busy_sess, 1, vec![user_event(busy_sess, 61, "busy-tail")])
        });

        for seq in 2..=15u64 {
            mgr.propose_sync(&fast_sess, 1, vec![user_event(&fast_sess, seq, &format!("fast-{seq}"))])?;
        }
        flood.join().map_err(|_| anyhow::anyhow!("busy shard flood thread stopped"))??;

        store.sync()?;
        let kept_fast = store.kept(&fast_sess, 32)?.context("fast shard session missing")?;
        let kept_busy = store.kept(busy_sess, 100)?.context("busy shard session missing")?;
        anyhow::ensure!(kept_fast.events.len() == 15, "fast shard must commit all 15 events cleanly: {}", kept_fast.events.len());
        anyhow::ensure!(kept_busy.events.len() == 61, "busy shard must commit all 61 events cleanly: {}", kept_busy.events.len());
        mgr.shutdown();
        Ok(())
    }

    /// Bugbash #15: `ConvoMachine::record_frontier` never clears `closed_at` / `closed_at_index` on
    /// stale `Row::Session { open: true }`, closing a session retires WAL groups on ALL members
    /// (both leader AND follower), and `peer_may_initiate` refuses to spawn a Raft group for an
    /// already-closed session.
    #[test]
    fn bugbash15_convo_raft_monotonic_close_all_member_retire_and_peer_reject() -> anyhow::Result<()> {
        // 1. Direct state-machine monotonicity: open:true after Row::Closed never clears closed_at_index.
        let mono_dir = tempfile::tempdir()?;
        let (_mono_sdir, mono_store) = crate::convo::store::scratch()?;
        let mono_meta = Arc::new(MetaStore::open(mono_dir.path())?);
        let mut machine = ConvoMachine::open(
            "sess-mono".into(),
            group_id("sess-mono"),
            mono_meta,
            Arc::new(parking_lot::RwLock::new(NameAdmission::default())),
            1,
            Some(("laptop-b".into(), ConfState { voters: vec![1], ..ConfState::default() })),
            Some(mono_store),
            mono_dir.path().join("state.json"),
        )?;
        let open_row = Row::Session {
            session: "sess-mono".into(),
            info: Some(r#"{"id":"sess-mono","target":"agent:laptop-b"}"#.into()),
            meta: None,
            state: None,
            changes: None,
            epoch: Some(1),
            open: true,
            at: 100,
        };
        machine.applied.index = 1;
        machine.record_frontier(&open_row);
        machine.applied.index = 2;
        machine.record_frontier(&Row::Closed { session: "sess-mono".into(), at: 500 });
        assert_eq!(machine.applied_session.as_ref().and_then(|s| s.closed_at), Some(500));
        assert_eq!(machine.closed_at_index, Some(2));
        let stale_open = Row::Session {
            session: "sess-mono".into(),
            info: Some(r#"{"id":"sess-mono","target":"agent:laptop-b"}"#.into()),
            meta: None,
            state: None,
            changes: None,
            epoch: Some(2),
            open: true,
            at: 900,
        };
        machine.applied.index = 3;
        machine.record_frontier(&stale_open);
        assert_eq!(machine.applied_session.as_ref().and_then(|s| s.closed_at), Some(500), "closed_at must remain strictly monotonic");
        assert_eq!(machine.closed_at_index, Some(2), "closed_at_index must never be cleared");

        // 2. End-to-end 2-node cluster: close retires BOTH leader and follower WAL groups and marks both stores closed.
        let fleet = Fleet::new(&["laptop-a", "laptop-b"])?;
        let sess = "sess-bb15-retire";
        let open = Row::Session {
            session: sess.into(),
            info: Some(format!(r#"{{"id":"{sess}","target":"agent:laptop-b"}}"#)),
            meta: None,
            state: None,
            changes: None,
            epoch: Some(1),
            open: true,
            at: 1_000,
        };
        let ev1 = user_event(sess, 1, "hello before close");
        fleet.store("laptop-b")?.put(vec![open.clone(), ev1.clone()]);
        fleet.open("laptop-b", sess, 1, vec![open, ev1])?;
        fleet.settle()?;

        fleet.mgr("laptop-b")?.propose(sess, 1, vec![Row::Closed { session: sess.into(), at: 2_000 }])?;
        let deadline = Instant::now() + HANG;
        loop {
            fleet.settle()?;
            let _ = fleet.store("laptop-a")?.sync();
            let _ = fleet.store("laptop-b")?.sync();
            let a_closed = fleet.store("laptop-a")?.is_closed_committed(sess)?;
            let b_closed = fleet.store("laptop-b")?.is_closed_committed(sess)?;
            let a_retired = fleet.mgr("laptop-a")?.status(sess).is_none();
            let b_retired = fleet.mgr("laptop-b")?.status(sess).is_none();
            if a_closed && b_closed && a_retired && b_retired {
                break;
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "both leader and follower must persist tombstone and retire closed group: a_closed={a_closed} b_closed={b_closed} a_retired={a_retired} b_retired={b_retired}"
            );
            thread::sleep(Duration::from_millis(15));
        }
        // 3. Stale peer RPC targeting the closed session must NOT re-spawn an active Raft group.
        let bogus = Message {
            msg_type: hyper_raft::proto::MessageType::MsgRequestPreVote,
            to: node_id("laptop-a"),
            from: node_id("laptop-b"),
            term: 99,
            ..Default::default()
        };
        fleet.mgr("laptop-a")?.step("laptop-b", sess, &bogus.encode_to_vec())?;
        fleet.settle()?;
        anyhow::ensure!(fleet.mgr("laptop-a")?.status(sess).is_none(), "peer_may_initiate must reject closed session and never respawn group");
        Ok(())
    }

    /// RT-Fix-2 (#1): when initial commit `MsgHeartbeat` packets drop after `Row::Closed` on both
    /// 2-node and 3-node Raft groups, followers STILL commit/apply `Row::Closed` into SQLite,
    /// retire their WAL groups cleanly, and never campaign forever or resurrect.
    #[test]
    fn rt2_dropped_commit_heartbeat_still_closes_and_retires_2_and_3_node_groups() -> anyhow::Result<()> {
        for (nodes, sess) in [
            (vec!["r2-a", "r2-b"], "sess-rt2-drop-2"),
            (vec!["r3-a", "r3-b", "r3-c"], "sess-rt2-drop-3"),
        ] {
            let fleet = Fleet::new(&nodes)?;
            let leader = nodes.first().copied().unwrap_or("r2-a");
            let open = Row::Session {
                session: sess.into(),
                info: Some(format!(r#"{{"id":"{sess}","target":"agent:{leader}"}}"#)),
                meta: None,
                state: None,
                changes: None,
                epoch: Some(1),
                open: true,
                at: 1_000,
            };
            fleet.store(leader)?.put(vec![open.clone()]);
            fleet.open(leader, sess, 1, vec![open, user_event(sess, 1, "msg")])?;
            fleet.settle()?;

            // Propose `Row::Closed`, then deliberately drop the first `MsgHeartbeat` (and first
            // `KRT1`) sent from leader to every follower!
            fleet.mgr(leader)?.propose(sess, 1, vec![Row::Closed { session: sess.into(), at: 2_000 }])?;
            let mut dropped_hb: HashSet<String> = HashSet::new();
            let mut dropped_krt1: HashSet<String> = HashSet::new();
            for _ in 0..64 {
                for &n in &nodes {
                    flushed(fleet.mgr(n)?)?;
                }
                let mut moved = false;
                for &from in &nodes {
                    let rx = fleet.mgr(from)?.outgoing();
                    while let Ok(msg) = rx.try_recv() {
                        moved = true;
                        if from == leader && let Ok(m) = Message::decode(&msg.bytes) {
                            if m.msg_type == MessageType::MsgHeartbeat && dropped_hb.insert(msg.to_name.clone()) {
                                continue;
                            }
                            if m.msg_type == MessageType::MsgHeartbeatResponse
                                && is_krt1_context(&m.context)
                                && dropped_krt1.insert(msg.to_name.clone())
                            {
                                continue;
                            }
                        }
                        if let Ok(dst) = fleet.mgr(&msg.to_name) {
                            dst.step(from, &msg.session, &msg.bytes)?;
                        }
                    }
                }
                if !moved {
                    break;
                }
            }
            anyhow::ensure!(!dropped_hb.is_empty(), "expected at least one commit heartbeat to be dropped for {sess}");

            // Continue settling with normal delivery + clock advances: EVERY node must commit
            // `Row::Closed` into SQLite and retire its WAL group.
            let deadline = Instant::now() + HANG;
            loop {
                fleet.settle()?;
                let mut all_done = true;
                for &n in &nodes {
                    let _ = fleet.store(n)?.sync();
                    let closed = fleet.store(n)?.is_closed_committed(sess)?;
                    let retired = fleet.mgr(n)?.status(sess).is_none();
                    if !closed || !retired {
                        all_done = false;
                    }
                }
                if all_done {
                    break;
                }
                anyhow::ensure!(Instant::now() < deadline, "all nodes in {nodes:?} must commit close and retire despite dropped commit heartbeat");
                thread::sleep(Duration::from_millis(15));
            }
        }
        Ok(())
    }

    /// RT-Fix-2 (#4): closing a Raft-managed session while its execution owner is offline must
    /// commit `Row::Closed` into the Raft group via `propose_close` + `KCL1` forwarding so a
    /// quorum follower winning election NEVER emits `FailoverEvent::Claimed` or resurrects it.
    #[test]
    fn rt2_closing_raft_session_while_owner_offline_commits_close_and_prevents_failover_resurrection() -> anyhow::Result<()> {
        let fleet = Fleet::new_with_policy(&["off-owner", "off-peer", "off-srv"], Policy { auto_failover: true, faults: Some(1) })?;
        let sess = "sess-rt2-offline-close";
        let open = Row::Session {
            session: sess.into(),
            info: Some(format!(r#"{{"id":"{sess}","target":"agent:off-owner"}}"#)),
            meta: None,
            state: None,
            changes: None,
            epoch: Some(1),
            open: true,
            at: 1_000,
        };
        fleet.store("off-owner")?.put(vec![open.clone()]);
        fleet.open("off-owner", sess, 1, vec![open, user_event(sess, 1, "before owner died")])?;
        fleet.settle()?;
        fleet.detector_partition(&[], false)?;
        fleet.settle()?;

        let failover_peer = fleet.mgr("off-peer")?.failover_events();
        let failover_srv = fleet.mgr("off-srv")?.failover_events();
        while failover_peer.try_recv().is_ok() {}
        while failover_srv.try_recv().is_ok() {}

        // Owner goes offline; server closes the session via `propose_close`.
        fleet.mgr("off-peer")?.peer_unreachable("off-owner");
        fleet.mgr("off-srv")?.peer_unreachable("off-owner");
        fleet.mgr("off-srv")?.propose_close(sess, 5_000)?;

        // Partition owner and let remaining quorum elect a new leader.
        fleet.detector_partition(&["off-owner"], true)?;
        let deadline = Instant::now() + HANG;
        loop {
            fleet.settle_except(&["off-owner"])?;
            let _ = fleet.store("off-peer")?.sync();
            let _ = fleet.store("off-srv")?.sync();
            if fleet.store("off-peer")?.is_closed_committed(sess)?
                && fleet.store("off-srv")?.is_closed_committed(sess)?
            {
                break;
            }
            anyhow::ensure!(Instant::now() < deadline, "quorum must commit Row::Closed while owner is offline");
            thread::sleep(Duration::from_millis(15));
        }

        // Neither surviving voter may have claimed execution ownership (no resurrection!).
        while let Ok(ev) = failover_peer.try_recv() {
            anyhow::ensure!(!matches!(ev, FailoverEvent::Claimed { .. }), "off-peer must never resurrect closed session: {ev:?}");
        }
        while let Ok(ev) = failover_srv.try_recv() {
            anyhow::ensure!(!matches!(ev, FailoverEvent::Claimed { .. }), "off-srv must never resurrect closed session: {ev:?}");
        }

        // Once the former owner comes back online, it receives the committed `Row::Closed` and
        // all three nodes retire cleanly.
        fleet.mgr("off-peer")?.register_peers(["off-owner"]);
        fleet.mgr("off-srv")?.register_peers(["off-owner"]);
        fleet.detector_partition(&[], false)?;
        let deadline = Instant::now() + HANG;
        loop {
            fleet.settle()?;
            let _ = fleet.store("off-owner")?.sync();
            let all_closed = fleet.store("off-owner")?.is_closed_committed(sess)?
                && fleet.store("off-peer")?.is_closed_committed(sess)?
                && fleet.store("off-srv")?.is_closed_committed(sess)?;
            let all_retired = fleet.mgr("off-owner")?.status(sess).is_none()
                && fleet.mgr("off-peer")?.status(sess).is_none()
                && fleet.mgr("off-srv")?.status(sess).is_none();
            if all_closed && all_retired {
                break;
            }
            anyhow::ensure!(Instant::now() < deadline, "rejoined owner must commit close and all nodes must retire");
            thread::sleep(Duration::from_millis(15));
        }
        Ok(())
    }

    /// RT-Fix-2 (#6): after a `leadership_only` transfer moves Raft leadership from `A` to `B`
    /// while `A` retains execution ownership, `B` (the current Raft leader) can cleanly cancel the
    /// `leadership_only` move via `cancel_move` and hand Raft leadership back to `A`.
    #[test]
    fn rt2_leadership_only_transfer_cancel_move_succeeds_from_new_raft_leader() -> anyhow::Result<()> {
        let fleet = Fleet::new(&["lc-a", "lc-b", "lc-c"])?;
        let sess = "sess-rt2-lo-cancel";
        fleet.open("lc-a", sess, 1, vec![user_event(sess, 1, "init")])?;
        fleet.settle()?;
        fleet.detector_partition(&[], false)?;
        fleet.settle()?;

        let mgr_a = fleet.mgr("lc-a")?.clone();
        let mgr_b = fleet.mgr("lc-b")?.clone();
        let id_b = node_id("lc-b");

        let res = thread::scope(|scope| -> anyhow::Result<anyhow::Result<()>> {
            let mgr_task = mgr_a.clone();
            let task = scope.spawn(move || crate::rt::block_on(async move { mgr_task.transfer_leadership(sess, Some(id_b)).await }));
            let deadline = Instant::now() + HANG;
            while !task.is_finished() && Instant::now() < deadline {
                fleet.settle()?;
                thread::sleep(Duration::from_millis(5));
            }
            task.join().map_err(|_| anyhow::anyhow!("transfer task panicked"))
        })?;
        anyhow::ensure!(res.is_ok(), "leadership_only transfer should succeed: {res:?}");
        fleet.settle()?;

        let st_b = mgr_b.status(sess).context("lc-b status")?;
        anyhow::ensure!(st_b.is_leader && st_b.owner.as_deref() == Some("lc-a") && st_b.epoch == 1, "expected lc-b leading with lc-a owning: {st_b:?}");

        // Cancel the leadership_only move from `lc-b` (the current Raft leader) — must NOT deadlock!
        let cancel_res = thread::scope(|scope| -> anyhow::Result<anyhow::Result<()>> {
            let mgr_task = mgr_b.clone();
            let task = scope.spawn(move || mgr_task.cancel_move(sess, 1, "lc-b", String::new()));
            let deadline = Instant::now() + HANG;
            while !task.is_finished() && Instant::now() < deadline {
                fleet.settle()?;
                thread::sleep(Duration::from_millis(5));
            }
            task.join().map_err(|_| anyhow::anyhow!("cancel_move task panicked"))
        })?;
        anyhow::ensure!(cancel_res.is_ok(), "cancel_move from new Raft leader must succeed: {cancel_res:?}");

        // After cancelling leadership_only, lc-b transfers Raft leadership back to owner lc-a and
        // lc-a can propose new rows at epoch 1 again.
        let deadline = Instant::now() + HANG;
        loop {
            fleet.settle()?;
            if mgr_a.status(sess).is_some_and(|s| s.is_leader && s.owner.as_deref() == Some("lc-a")) {
                break;
            }
            anyhow::ensure!(Instant::now() < deadline, "leadership must return to lc-a after leadership_only cancel");
            thread::sleep(Duration::from_millis(15));
        }
        let epoch_after = mgr_a.status(sess).context("lc-a status after cancel")?.epoch;
        mgr_a.propose(sess, epoch_after, vec![user_event(sess, 2, "after cancel")])?;
        fleet.settle()?;
        anyhow::ensure!(
            fleet.store("lc-b")?.kept(sess, 10)?.is_some_and(|k| k.events.len() == 2),
            "lc-a must resume proposing normally after leadership_only cancel"
        );
        Ok(())
    }

    /// RT-Fix-R2 (#4): `drive_all()` must NOT strip a learner session from `self.closed` while
    /// `sg.retire_noticed.is_some()` and `closed_at_index.is_none()` (uncommitted `Row::Closed`
    /// plus authenticated `KRT1` arriving before commit advance), so `retire_closed_groups()`
    /// immediately emits a `KRTQ` probe and the learner commits and retires cleanly.
    #[test]
    fn rt2_learner_drive_all_preserves_retire_noticed_and_sends_krtq_probe() -> anyhow::Result<()> {
        let nodes = ["ln-a", "ln-b", "ln-c", "ln-d"];
        let fleet = Fleet::new_with_policy(&nodes, Policy { auto_failover: false, faults: Some(1) })?;
        let sess = "sess-rt2-learner-krtq";
        let open = Row::Session {
            session: sess.into(),
            info: Some(format!(r#"{{"id":"{sess}","target":"agent:ln-a"}}"#)),
            meta: None,
            state: None,
            changes: None,
            epoch: Some(1),
            open: true,
            at: 1_000,
        };
        fleet.store("ln-a")?.put(vec![open.clone()]);
        fleet.open("ln-a", sess, 1, vec![open, user_event(sess, 1, "hello")])?;
        fleet.settle()?;

        let leader_status = fleet.mgr("ln-a")?.status(sess).context("leader status after settle")?;
        anyhow::ensure!(!leader_status.learners.is_empty(), "expected a 4th node enrolled as learner: {leader_status:?}");
        let learner_id = *leader_status.learners.first().context("learner id")?;
        let learner_name = nodes
            .iter()
            .copied()
            .find(|n| node_id(n) == learner_id)
            .context("learner name")?;
        let learner_commit_before = fleet.mgr(learner_name)?.status(sess).context("learner status before close")?.applied;

        // Propose `Row::Closed` on the leader and pump ONLY among the 3 voters so voters commit
        // `Row::Closed` while the learner receives ONLY an uncommitted `MsgAppend(Row::Closed)`
        // (commit held back below close index). Capture `genesis` from a voter follower's live
        // `KRTQ` probe so we can deliver an authenticated `KRT1` (as if its companion commit
        // `MsgHeartbeat` dropped over UDP) before commit advance.
        fleet.mgr("ln-a")?.propose(sess, 1, vec![Row::Closed { session: sess.into(), at: 2_000 }])?;
        let mut captured_append: Option<(String, Vec<u8>)> = None;
        let mut genesis_digest: Option<[u8; 32]> = None;
        let mut close_commit: Option<(u64, u64)> = None;
        for _ in 0..128 {
            for &n in &nodes {
                if n != learner_name {
                    flushed(fleet.mgr(n)?)?;
                }
            }
            let mut moved = false;
            for &from in &nodes {
                if from == learner_name {
                    continue;
                }
                let rx = fleet.mgr(from)?.outgoing();
                while let Ok(msg) = rx.try_recv() {
                    moved = true;
                    if let Ok(m) = Message::decode(&msg.bytes)
                        && m.msg_type == MessageType::MsgHeartbeatResponse
                        && is_krtq_context(&m.context)
                        && m.context.len() == 36
                        && let Some(slice) = m.context.get(4..36)
                        && let Ok(arr) = <[u8; 32]>::try_from(slice)
                    {
                        genesis_digest = Some(arr);
                    }
                    if msg.to_name == learner_name {
                        if let Ok(mut m) = Message::decode(&msg.bytes)
                            && m.msg_type == MessageType::MsgAppend
                            && !m.entries.is_empty()
                            && captured_append.is_none()
                        {
                            // Keep `Row::Closed` uncommitted on the learner (`commit` held before close index).
                            m.commit = m.commit.min(learner_commit_before);
                            captured_append = Some((from.to_owned(), m.encode_to_vec()));
                        }
                        continue;
                    }
                    if let Ok(dst) = fleet.mgr(&msg.to_name) {
                        dst.step(from, &msg.session, &msg.bytes)?;
                    }
                }
            }
            if let Some(st) = fleet.mgr("ln-a")?.status(sess)
                && st.closed
            {
                close_commit = Some((st.term, st.applied));
            }
            if captured_append.is_some() && genesis_digest.is_some() && close_commit.is_some() {
                break;
            }
            if !moved {
                thread::sleep(Duration::from_millis(5));
            }
        }
        let (append_from, append_bytes) = captured_append.context("expected MsgAppend(Row::Closed) for learner")?;
        let genesis = genesis_digest.context("expected genesis digest from voter KRTQ probe")?;
        let (leader_term, committed_close_idx) = close_commit.context("expected leader to commit Row::Closed")?;
        let mut krt1 = hyper_raft::proto::message(learner_id, MessageType::MsgHeartbeatResponse);
        krt1.from = node_id("ln-a");
        krt1.term = leader_term;
        krt1.index = committed_close_idx;
        krt1.commit = committed_close_idx;
        krt1.context = krt1_context(Some(genesis));
        let krt1_bytes = krt1.encode_to_vec();

        // Drain any stale outgoing frames from the learner before delivering uncommitted append + KRT1.
        let learner_mgr = fleet.mgr(learner_name)?;
        while learner_mgr.outgoing().try_recv().is_ok() {}

        // Step uncommitted `MsgAppend(Row::Closed)` + authenticated `KRT1`, then flush so the
        // learner runs `drive_all()` immediately followed by `retire_closed_groups()`.
        learner_mgr.step(&append_from, sess, &append_bytes)?;
        learner_mgr.step("ln-a", sess, &krt1_bytes)?;
        flushed(learner_mgr)?;

        let learner_status = learner_mgr.status(sess).context("learner status must stay active while close is uncommitted")?;
        anyhow::ensure!(!learner_status.closed, "learner must not yet have committed Row::Closed before commit advance");

        let mut saw_krtq = false;
        let mut learner_out = Vec::new();
        while let Ok(msg) = learner_mgr.outgoing().try_recv() {
            if let Ok(m) = Message::decode(&msg.bytes)
                && m.msg_type == MessageType::MsgHeartbeatResponse
                && is_krtq_context(&m.context)
            {
                saw_krtq = true;
            }
            learner_out.push(msg);
        }
        anyhow::ensure!(
            saw_krtq,
            "learner must emit KRTQ probe after drive_all() + retire_closed_groups() when retire_noticed is set before commit advance"
        );

        // Deliver the learner's KRTQ probe and settle: learner must commit Row::Closed and retire.
        for msg in learner_out {
            if let Ok(dst) = fleet.mgr(&msg.to_name) {
                dst.step(learner_name, &msg.session, &msg.bytes)?;
            }
        }
        let deadline = Instant::now() + HANG;
        loop {
            fleet.settle()?;
            let _ = fleet.store(learner_name)?.sync();
            if fleet.store(learner_name)?.is_closed_committed(sess)? && learner_mgr.status(sess).is_none() {
                break;
            }
            anyhow::ensure!(Instant::now() < deadline, "learner must commit Row::Closed and retire after KRTQ probe");
            thread::sleep(Duration::from_millis(15));
        }
        Ok(())
    }

    #[test]
    fn start_latency_pipelined_founding_and_legacy_meta_upgrade() -> anyhow::Result<()> {
        // 1. Brand-new local session founding must pipeline `opening: Some(false)` + publication seal
        //    `opening: Some(true)` into ONE WAL flush (3 total: Raft R-7 vote, leader no-op, and
        //    pipelined `[opening, publication]` — down from 4 serial flushes) and commit slot +
        //    checkpoint atomically in `meta.db` without writing `sessions.json` or `state/*.json`.
        let wal_dir = tempfile::tempdir()?;
        let (_sdir, store) = crate::convo::store::scratch()?;
        let mgr = Manager::open("laptop-a", wal_dir.path(), Some(store.clone()))?;
        let writes_before = mgr.durable_writes();
        let st = mgr.open_leader("sess-single-flush", 1, vec![user_event("sess-single-flush", 1, "hello")])?;
        anyhow::ensure!(mgr.flush(HANG));
        let writes_after = mgr.durable_writes();
        anyhow::ensure!(st.founded && st.applied == 3, "expected founded & sealed at index 3, got {st:?}");
        anyhow::ensure!(
            writes_after <= writes_before + 3,
            "founding a local session must pipeline opening + publication seal (<= 3 WAL flushes, down from 4), got {}",
            writes_after.saturating_sub(writes_before)
        );
        anyhow::ensure!(!wal_dir.path().join("sessions.json").exists(), "fresh manager should persist slots in meta.db, not sessions.json");
        let gid_single = group_id("sess-single-flush");
        anyhow::ensure!(
            !wal_dir.path().join("state").join(format!("{gid_single:032x}.json")).exists(),
            "fresh manager should persist checkpoints in meta.db, not state/<gid>.json"
        );
        mgr.shutdown();

        // Reopen and verify pipelined opening + publication seal recover cleanly with `founded == true`.
        let reopened = Manager::open("laptop-a", wal_dir.path(), Some(store.clone()))?;
        anyhow::ensure!(reopened.flush(HANG));
        let st2 = reopened.status("sess-single-flush").context("reopened session missing")?;
        anyhow::ensure!(
            st2.founded && st2.applied >= 3 && st2.owner.as_deref() == Some("laptop-a"),
            "reopened session must preserve founded & sealed state and re-establish leadership: {st2:?}"
        );
        reopened.shutdown();

        // 2. Legacy `sessions.json` + `state/<gid>.json` directory upgrades transparently into `meta.db`.
        let legacy_dir = tempfile::tempdir()?;
        let gid = group_id("sess-legacy-upgrade");
        let slot = SessionSlot { shard: 0, gid };
        std::fs::create_dir_all(legacy_dir.path().join("state"))?;
        let legacy_slots = BTreeMap::from([("sess-legacy-upgrade".to_owned(), slot)]);
        let orig_meta = MetaStore::open(wal_dir.path())?;
        let orig_bytes = orig_meta
            .load_checkpoint_bytes(group_id("sess-single-flush"), &wal_dir.path().join("state/none.json"))?
            .context("missing checkpoint in meta.db")?;
        let mut legacy_saved: SavedConvo = serde_json::from_slice(&orig_bytes)?;
        legacy_saved.session = "sess-legacy-upgrade".into();
        std::fs::write(legacy_dir.path().join("sessions.json"), serde_json::to_vec(&legacy_slots)?)?;
        std::fs::write(legacy_dir.path().join("state").join(format!("{gid:032x}.json")), serde_json::to_vec(&legacy_saved)?)?;
        drop(orig_meta);

        let migrated = MetaStore::open(legacy_dir.path())?;
        let slots = migrated.all_slots()?;
        anyhow::ensure!(slots.get("sess-legacy-upgrade") == Some(&slot), "legacy sessions.json must import into meta.db: {slots:?}");
        let loaded = migrated
            .load_checkpoint_bytes(gid, &legacy_dir.path().join("state/nonexistent.json"))?
            .context("legacy state/<gid>.json must import into meta.db checkpoints table")?;
        let parsed: SavedConvo = serde_json::from_slice(&loaded)?;
        anyhow::ensure!(parsed.session == "sess-legacy-upgrade");
        Ok(())
    }

    #[test]
    fn start_latency_turso_normal_sync_projection_recovers_cleanly_from_raft_wal() -> anyhow::Result<()> {
        let wal_dir = tempfile::tempdir()?;
        let session = "sess-turso-recovery";
        {
            let (_sdir, store) = crate::convo::store::scratch()?;
            let mgr = Manager::open("laptop-a", wal_dir.path(), Some(store.clone()))?;
            let open_row = Row::Session {
                session: session.into(),
                info: Some(r#"{"id":"sess-turso-recovery","target":"agent:laptop-a"}"#.into()),
                meta: Some(r#"{"model":"claude"}"#.into()),
                state: Some(r#"{"status":"starting"}"#.into()),
                changes: None,
                epoch: Some(1),
                open: true,
                at: 1000,
            };
            mgr.open_leader(session, 1, vec![open_row])?;
            mgr.propose(session, 1, vec![user_event(session, 1, "turn one"), user_event(session, 2, "turn two")])?;
            anyhow::ensure!(mgr.flush(HANG));
            store.sync()?;
            let before = store.kept(session, 10)?.context("missing session before simulated power loss")?;
            anyhow::ensure!(before.events.len() == 2);
            mgr.shutdown();
        }
        // Simulate OS power loss dropping unsynced `SyncMode::Normal` derived Turso WAL frames:
        // reopen the exact same Raft WAL + `meta.db` against a brand-new empty Turso Store.
        let (_fresh_dir, fresh_store) = crate::convo::store::scratch()?;
        anyhow::ensure!(fresh_store.kept(session, 10)?.is_none(), "fresh Turso store starts empty");
        let mgr_recovered = Manager::open("laptop-a", wal_dir.path(), Some(fresh_store.clone()))?;
        anyhow::ensure!(mgr_recovered.flush(HANG));
        fresh_store.sync()?;
        let recovered = fresh_store.kept(session, 10)?.context("recover_projection must rebuild lost Turso projection from Raft WAL")?;
        anyhow::ensure!(recovered.events.len() == 2, "expected 2 recovered events, got {:?}", recovered.events);
        anyhow::ensure!(recovered.events.first().map(|e| e.text.as_str()) == Some("turn one"));
        anyhow::ensure!(recovered.events.get(1).map(|e| e.text.as_str()) == Some("turn two"));
        mgr_recovered.shutdown();
        Ok(())
    }

    #[test]
    fn start_latency_retire_group_flushes_turso_durably_before_wal_removal() -> anyhow::Result<()> {
        let wal_dir = tempfile::tempdir()?;
        let store_dir = tempfile::tempdir()?;
        let db_path = store_dir.path().join(crate::convo::FILE);
        let session = "sess-retire-durability";
        {
            let store = Store::start(Box::new(crate::convo::turso::Turso::open(&db_path)?), crate::convo::store::Upkeep::default())?;
            let mgr = Manager::open("laptop-a", wal_dir.path(), Some(store.clone()))?;
            let open_row = Row::Session {
                session: session.into(),
                info: Some(r#"{"id":"sess-retire-durability","target":"agent:laptop-a"}"#.into()),
                meta: None,
                state: None,
                changes: None,
                epoch: Some(1),
                open: true,
                at: 1_000,
            };
            mgr.open_leader(session, 1, vec![open_row])?;
            mgr.propose(session, 1, vec![user_event(session, 1, "final event before close")])?;
            mgr.propose(session, 1, vec![Row::Closed { session: session.into(), at: 2_000 }])?;
            let deadline = Instant::now() + HANG;
            loop {
                let _ = mgr.flush(Duration::from_millis(50));
                if mgr.status(session).is_none() {
                    break;
                }
                anyhow::ensure!(Instant::now() < deadline, "closed session must retire cleanly");
                thread::sleep(Duration::from_millis(10));
            }
            // Verify retired group is no longer in meta.db slots and archive exists.
            anyhow::ensure!(!MetaStore::open(wal_dir.path())?.all_slots()?.contains_key(session));
            mgr.shutdown();
            store.close()?;
        }
        // Reopen Turso directly from disk after Raft WAL group has been removed: close tombstone
        // and final event MUST be durably committed on disk.
        let reopened_store = Store::start(Box::new(crate::convo::turso::Turso::open(&db_path)?), crate::convo::store::Upkeep::default())?;
        anyhow::ensure!(reopened_store.is_closed_committed(session)?, "Row::Closed tombstone must survive WAL retirement and store reopen");
        let kept = reopened_store.kept_committed(session, 10)?.context("retired session missing from reopened Turso store")?;
        anyhow::ensure!(kept.events.iter().any(|e| e.text == "final event before close"), "final event must be durably flushed before WAL removal: {:?}", kept.events);
        reopened_store.close()?;
        Ok(())
    }

    #[test]
    fn start_latency_shutdown_closes_metastore_before_wal_dir_move_and_reupgrade() -> anyhow::Result<()> {
        // 1. `Manager::shutdown()` -> `WalPool::close_all()` -> `MetaStore::close()` checkpoints
        //    and drops SQLite handles before `.wal-owner.lock` release so moving the WAL directory
        //    (blue/green handover, including Windows) succeeds cleanly with zero uncheckpointed WAL.
        let root = tempfile::tempdir()?;
        let wal_a = root.path().join("wal-a");
        let wal_b = root.path().join("wal-b");
        std::fs::create_dir_all(&wal_a)?;
        let (_sdir, store) = crate::convo::store::scratch()?;
        {
            let mgr = Manager::open("laptop-a", &wal_a, Some(store.clone()))?;
            mgr.open_leader("sess-move-dir", 1, vec![user_event("sess-move-dir", 1, "moved")])?;
            anyhow::ensure!(mgr.flush(HANG));
            mgr.shutdown();
            // Even while `mgr` Arc is still alive (before Drop), `close_all()` already closed
            // `meta.db` and truncated `meta.db-wal` so directory rename succeeds immediately!
            let wal_sidecar_len = std::fs::metadata(wal_a.join("meta.db-wal")).map(|m| m.len()).unwrap_or(0);
            anyhow::ensure!(wal_sidecar_len == 0, "meta.db-wal must be checkpoint-truncated on shutdown, got {wal_sidecar_len} bytes");
            std::fs::rename(&wal_a, &wal_b)?;
        }
        let reopened = Manager::open("laptop-a", &wal_b, Some(store.clone()))?;
        anyhow::ensure!(reopened.flush(HANG));
        anyhow::ensure!(reopened.status("sess-move-dir").is_some_and(|s| s.founded), "moved WAL dir must reopen cleanly");
        reopened.shutdown();

        // 2. Rollback + re-upgrade safety: if an older binary advances `state/<gid>.json` to a
        //    higher applied index and adds a new slot in `sessions.json` after `meta.db` already
        //    existed, re-opening `MetaStore` imports the newer checkpoint and new slot instead of
        //    resurrecting stale `meta.db` state.
        let gid = group_id("sess-move-dir");
        let orig_bytes = MetaStore::open(&wal_b)?
            .load_checkpoint_bytes(gid, &wal_b.join("state/nonexistent.json"))?
            .context("missing meta.db checkpoint")?;
        let mut newer: SavedConvo = serde_json::from_slice(&orig_bytes)?;
        let old_index = newer.index;
        newer.index = old_index.saturating_add(5);
        std::fs::create_dir_all(wal_b.join("state"))?;
        std::fs::write(wal_b.join("state").join(format!("{gid:032x}.json")), serde_json::to_vec(&newer)?)?;
        let rollback_gid = group_id("sess-added-during-rollback");
        let rollback_slots = BTreeMap::from([
            ("sess-move-dir".to_owned(), SessionSlot { shard: 0, gid }),
            ("sess-added-during-rollback".to_owned(), SessionSlot { shard: 0, gid: rollback_gid }),
        ]);
        std::fs::write(wal_b.join("sessions.json"), serde_json::to_vec(&rollback_slots)?)?;

        let reupgraded = MetaStore::open(&wal_b)?;
        let slots = reupgraded.all_slots()?;
        anyhow::ensure!(slots.contains_key("sess-added-during-rollback"), "rollback-added session must import on re-upgrade");
        let loaded = reupgraded
            .load_checkpoint_bytes(gid, &wal_b.join("state").join(format!("{gid:032x}.json")))?
            .context("missing re-upgraded checkpoint")?;
        let parsed: SavedConvo = serde_json::from_slice(&loaded)?;
        anyhow::ensure!(parsed.index == old_index.saturating_add(5), "higher-index legacy checkpoint must win over stale meta.db: {parsed:?}");
        Ok(())
    }

    #[test]
    fn start_latency_require_names_pipelines_sole_member_founding_and_guards_freeze() -> anyhow::Result<()> {
        let wal_dir = tempfile::tempdir()?;
        let (_sdir, store) = crate::convo::store::scratch()?;
        let mgr = Manager::open("laptop-a", wal_dir.path(), Some(store.clone()))?;
        // Production single-node configuration: `require_names = true` with local registrar pinned.
        mgr.set_name_registrar("laptop-a")?;
        let writes_before = mgr.durable_writes();
        let st = mgr.open_leader("sess-prod-names", 1, vec![user_event("sess-prod-names", 1, "hi")])?;
        anyhow::ensure!(mgr.flush(HANG));
        let writes_after = mgr.durable_writes();
        anyhow::ensure!(st.founded && st.applied == 3 && st.owner.as_deref() == Some("laptop-a"), "require_names single-node founding must publish cleanly: {st:?}");
        anyhow::ensure!(
            writes_after <= writes_before + 3,
            "require_names sole-member founding must pipeline opening + publication seal (<= 3 WAL flushes), got {}",
            writes_after.saturating_sub(writes_before)
        );
        // Freeze must cleanly capture existing inventory and reject new unreserved names.
        let frozen = mgr.freeze_name_registrar()?;
        anyhow::ensure!(frozen.iter().any(|s| s == "sess-prod-names"), "freeze inventory must include founded session: {frozen:?}");
        let post_freeze = mgr.open_leader("sess-after-freeze", 1, vec![user_event("sess-after-freeze", 1, "blocked")]);
        anyhow::ensure!(post_freeze.is_err(), "new session after freeze must be rejected");
        mgr.shutdown();
        Ok(())
    }

    #[test]
    fn leadership_limbo_recovers_via_stage_move_and_begin_recovery_move() -> anyhow::Result<()> {
        use hyper_timing::Trust;
        let fleet = Fleet::new_with_policy(&["limbo-a", "limbo-b", "limbo-c"], Policy { auto_failover: true, ..Policy::default() })?;
        let sid = "sess-limbo-recover";
        let (a, b, c) = (fleet.mgr("limbo-a")?, fleet.mgr("limbo-b")?, fleet.mgr("limbo-c")?);
        let st = fleet.open("limbo-b", sid, 1, vec![user_event(sid, 1, "from b")])?;
        anyhow::ensure!(st.owner.as_deref() == Some("limbo-b") && st.epoch == 1);
        fleet.settle()?;
        fleet.detector_partition(&[], false)?;

        // Asymmetric link loss (`limbo-b -> limbo-a` cut) + slow disk on `limbo-b`:
        // `limbo-a` wins Raft leadership while suspecting `limbo-b` (`s.owner == None` limbo!)
        // and `limbo-c` still trusts `limbo-b` (so automatic failover cannot confirm process loss).
        let broken = [(b.my_id, a.my_id)];
        fleet.detect_links(&[], false, &broken, || {
            a.live.with(|l| l.trust(b.my_id)) == Some(Some(Trust::Suspected))
                && c.live.with(|l| matches!(l.trust(b.my_id), Some(Trust::Trusted { .. }))) == Some(true)
        })?;
        b.live.report_io(0, None, Some(b.live.now_ns()));
        fleet.detect_links(&[], false, &broken, || {
            b.live.with(|l| l.own_disk_slow()) == Some(true) && c.live.with(|l| l.disk_slow(b.my_id)) == Some(Some(true))
        })?;
        let until = Instant::now() + HANG;
        loop {
            fleet.settle()?;
            if a.status(sid).is_some_and(|s| s.is_leader && s.owner.is_none() && s.founded && !s.closed && !s.recovering && s.epoch == 1) {
                break;
            }
            anyhow::ensure!(Instant::now() < until, "limbo-a never entered leadership limbo: {:?}", a.status(sid));
        }

        // `Package::stage_move` must succeed from the limbo leader `limbo-a` (previously rejected
        // with "session has no confirmed Raft leader").
        let mut pkg = crate::harness::moving::pack(
            sid,
            crate::harness::session::Spec { kind: "claude".into(), ..Default::default() },
            "/work",
            "limbo-b",
            "/work",
            crate::harness::moving::Carry::Nothing,
            Vec::new(),
            crate::harness::model::State { epoch: 1, ..Default::default() },
        );
        let source = pkg.stage_move(a, "limbo-c", false).map_err(|e| anyhow::anyhow!("{e}"))?;
        anyhow::ensure!(source == "limbo-a", "expected limbo leader limbo-a, got {source}");
        let _bytes = pkg.move_bytes().map_err(|e| anyhow::anyhow!("{e}"))?;
        let digest = pkg.raft_move.as_ref().map(|r| r.digest.clone()).context("missing raft_move digest")?;

        // Explicit recovery move (`move_to` with `recovery_move: true`) from limbo leader `limbo-a`
        // commits `MoveIntent` and transfers execution ownership cleanly to `limbo-c` at epoch 2 (`E -> E+1`).
        let mover = a.clone();
        let digest_c = digest.clone();
        fleet.while_pumping(move || mover.move_to(sid, "limbo-c", 1, digest_c))?;

        let until = Instant::now() + HANG;
        while !c.status(sid).is_some_and(|s| s.owner.as_deref() == Some("limbo-c") && s.epoch == 2) {
            anyhow::ensure!(Instant::now() < until, "limbo-c never claimed epoch 2 from limbo: a={:?} c={:?}", a.status(sid), c.status(sid));
            fleet.settle()?;
        }
        let final_st = c.status(sid).context("missing target status")?;
        anyhow::ensure!(final_st.epoch == 2 && final_st.owner.as_deref() == Some("limbo-c"), "unexpected status: {final_st:?}");
        anyhow::ensure!(final_st.previous_owner.as_deref() == Some("limbo-b"), "previous_owner should preserve limbo-b: {final_st:?}");
        b.live.report_io(0, None, None);
        Ok(())
    }

    #[test]
    fn has_durable_close_on_disk_detects_archive_and_pending_closes() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let wal = dir.path();
        anyhow::ensure!(!has_durable_close_on_disk(wal, "s-arch"));
        anyhow::ensure!(!has_durable_close_on_disk(wal, "s-pend"));

        // Layer 2: archive/<gid>.json
        let arch_dir = wal.join("archive");
        std::fs::create_dir_all(&arch_dir)?;
        let gid = group_id("s-arch");
        std::fs::write(arch_dir.join(format!("{gid:032x}.json")), b"{}")?;
        anyhow::ensure!(has_durable_close_on_disk(wal, "s-arch"), "must detect archive/<gid>.json");
        anyhow::ensure!(!has_durable_close_on_disk(wal, "s-other"));

        // Layer 3: pending-closes.json
        let pending = BTreeMap::from([("s-pend".to_owned(), 12345i64)]);
        std::fs::write(wal.join("pending-closes.json"), serde_json::to_vec(&pending)?)?;
        anyhow::ensure!(has_durable_close_on_disk(wal, "s-pend"), "must detect pending-closes.json");
        anyhow::ensure!(!has_durable_close_on_disk(wal, "s-other"));
        Ok(())
    }

    /// Blocker #7 regression:
    /// 1. Limbo leader can cancel/abandon a failed recovery `native_move` (both explicitly via
    ///    `cancel_move` and automatically in `drive_all` when the target is unreachable) and then
    ///    start a new recovery move to a live target without wedging.
    /// 2. Recovery move is strictly forbidden whenever `execution_held` is true (incumbent holds
    ///    execution), preventing split-brain.
    #[test]
    fn recovery_move_can_abandon_on_failure_and_is_forbidden_when_execution_held() -> anyhow::Result<()> {
        use hyper_timing::Trust;
        // Part 1: failed recovery move to a non-existent/unreachable target is abandoned via
        // `cancel_move` (and automatically in `drive_all`), never wedging the session.
        {
            let fleet = Fleet::new_with_policy(&["ab-a", "ab-b", "ab-c"], Policy { auto_failover: true, ..Policy::default() })?;
            let sid = "sess-limbo-abandon";
            let (a, b, c) = (fleet.mgr("ab-a")?, fleet.mgr("ab-b")?, fleet.mgr("ab-c")?);
            let st = fleet.open("ab-b", sid, 1, vec![user_event(sid, 1, "from b")])?;
            anyhow::ensure!(st.owner.as_deref() == Some("ab-b") && st.epoch == 1);
            fleet.settle()?;
            fleet.detector_partition(&[], false)?;

            let broken = [(b.my_id, a.my_id)];
            fleet.detect_links(&[], false, &broken, || {
                a.live.with(|l| l.trust(b.my_id)) == Some(Some(Trust::Suspected))
                    && c.live.with(|l| matches!(l.trust(b.my_id), Some(Trust::Trusted { .. }))) == Some(true)
            })?;
            b.live.report_io(0, None, Some(b.live.now_ns()));
            fleet.detect_links(&[], false, &broken, || {
                b.live.with(|l| l.own_disk_slow()) == Some(true) && c.live.with(|l| l.disk_slow(b.my_id)) == Some(Some(true))
            })?;
            let until = Instant::now() + HANG;
            loop {
                fleet.settle()?;
                if a.status(sid).is_some_and(|s| s.is_leader && s.owner.is_none() && !s.execution_held && s.epoch == 1) {
                    break;
                }
                anyhow::ensure!(Instant::now() < until, "ab-a never entered limbo: {:?}", a.status(sid));
            }

            // Commit a recovery move targeting a dead/unknown peer `ab-ghost`: `drive_all` must
            // automatically abandon it and publish `abandoned_move`, freeing `native_move`.
            let bad_digest = "a".repeat(64);
            let intent = MoveIntent {
                leadership_only: false,
                cancel: false,
                ready: false,
                epoch: 1,
                target: "ab-ghost".into(),
                digest: bad_digest.clone(),
            };
            let mover = a.clone();
            fleet
                .while_pumping(move || mover.commit_move_intent_inner(sid, 1, intent, true))
                .with_context(|| format!("step1 ab-ghost status={:?}", a.status(sid)))?;
            let until = Instant::now() + HANG;
            loop {
                fleet.settle()?;
                if a.status(sid).is_some_and(|s| {
                    s.abandoned_move.as_ref().is_some_and(|m| m.target == "ab-ghost" && m.digest == bad_digest)
                }) {
                    break;
                }
                anyhow::ensure!(Instant::now() < until, "drive_all must auto-abandon failed recovery move: {:?}", a.status(sid));
            }

            // Explicit `cancel_move` from the limbo leader also succeeds on a registered but
            // unresponsive target (`ab-d`), clearing `native_move` without wedging, remains
            // idempotent if `drive_all` raced ahead to auto-abandon the same move, and still
            // rejects forged/mismatched cancellations.
            a.register_peers(["ab-d"]);
            a.mark_peer_v2("ab-d");
            a.set_peer_v3(node_id("ab-d"), true);
            a.set_peer_executor("ab-d", true);
            let digest2 = "b".repeat(64);
            let intent2 = MoveIntent {
                leadership_only: false,
                cancel: false,
                ready: false,
                epoch: 1,
                target: "ab-d".into(),
                digest: digest2.clone(),
            };
            let mover = a.clone();
            fleet
                .while_pumping(move || mover.commit_move_intent_inner(sid, 1, intent2, true))
                .with_context(|| format!("step2 ab-d status={:?}", a.status(sid)))?;
            let canceller = a.clone();
            let d2 = digest2.clone();
            fleet
                .while_pumping(move || canceller.cancel_move(sid, 1, "ab-d", d2))
                .with_context(|| format!("step3 cancel ab-d status={:?}", a.status(sid)))?;
            let canceller_again = a.clone();
            let d2_again = digest2.clone();
            fleet
                .while_pumping(move || canceller_again.cancel_move(sid, 1, "ab-d", d2_again))
                .with_context(|| format!("step3b idempotent cancel ab-d status={:?}", a.status(sid)))?;
            let forged = a.clone();
            let bogus_digest = "f".repeat(64);
            let forged_res = fleet.while_pumping(move || forged.cancel_move(sid, 1, "ab-d", bogus_digest));
            anyhow::ensure!(forged_res.is_err(), "forged cancel_move with unrelated digest must be rejected");
            fleet.settle()?;
            anyhow::ensure!(
                a.status(sid).is_some_and(|s| s.abandoned_move.as_ref().is_some_and(|m| m.target == "ab-d" && m.digest == digest2)),
                "explicit cancel_move from limbo leader must clear and record abandoned_move: {:?}",
                a.status(sid)
            );

            // Subsequent recovery move to `ab-c` succeeds cleanly (not wedged!).
            let digest3 = "c".repeat(64);
            let mover = a.clone();
            let d3 = digest3.clone();
            fleet
                .while_pumping(move || mover.move_to(sid, "ab-c", 1, d3))
                .with_context(|| format!("step4 move_to ab-c status={:?}", a.status(sid)))?;
            let until = Instant::now() + HANG;
            while !c.status(sid).is_some_and(|s| s.owner.as_deref() == Some("ab-c") && s.epoch == 2) {
                anyhow::ensure!(Instant::now() < until, "ab-c never claimed epoch 2 after recovery cancel: {:?}", c.status(sid));
                fleet.settle()?;
            }
            b.live.report_io(0, None, None);
        }

        // Part 2: When `execution_held` is true (healthy incumbent `eh-a` handed leadership to
        // `eh-b` via slow-disk handover while holding execution), `eh-b` MUST reject recovery moves.
        {
            let fleet = Fleet::new_with_policy(&["eh-a", "eh-b", "eh-c"], Policy { auto_failover: true, ..Policy::default() })?;
            let sid = "sess-exec-held-forbid";
            let (a, b, c) = (fleet.mgr("eh-a")?, fleet.mgr("eh-b")?, fleet.mgr("eh-c")?);
            let st = fleet.open("eh-a", sid, 1, vec![user_event(sid, 1, "from a")])?;
            anyhow::ensure!(st.owner.as_deref() == Some("eh-a") && st.epoch == 1);
            fleet.settle()?;
            fleet.detector_partition(&[], false)?;

            // All voters trust `eh-a` as a live process, while `eh-a`'s disk goes slow -> `eh-b`
            // becomes Raft leader with `execution_held == true` and `owner == Some("eh-a")`.
            a.live.report_io(0, None, Some(a.live.now_ns()));
            fleet.detect_links(&[], false, &[], || {
                a.live.with(|l| l.own_disk_slow()) == Some(true)
                    && b.live.with(|l| l.disk_slow(a.my_id)) == Some(Some(true))
                    && c.live.with(|l| l.disk_slow(a.my_id)) == Some(Some(true))
            })?;
            let until = Instant::now() + HANG;
            let leader = loop {
                fleet.settle()?;
                if let Some(l) = [b, c].into_iter().find(|m| m.status(sid).is_some_and(|s| s.is_leader && s.execution_held)) {
                    break l;
                }
                anyhow::ensure!(Instant::now() < until, "no peer took leadership with execution_held: b={:?} c={:?}", b.status(sid), c.status(sid));
            };
            let mut held_pkg = crate::harness::moving::pack(
                sid,
                crate::harness::session::Spec { kind: "claude".into(), ..Default::default() },
                "/work",
                "eh-a",
                "/work",
                crate::harness::moving::Carry::Nothing,
                Vec::new(),
                crate::harness::model::State { epoch: 1, ..Default::default() },
            );
            let held_err = held_pkg
                .stage_move(leader, "eh-c", false)
                .err()
                .context("stage_move must refuse while execution_held is true")?;
            anyhow::ensure!(
                held_err == "session execution is held during leadership transfer; retry once ownership settles",
                "unexpected execution_held stage_move error: {held_err}"
            );
            let bad = leader.clone();
            let digest = "d".repeat(64);
            let res = fleet.while_pumping(move || bad.move_to(sid, "eh-c", 1, digest));
            anyhow::ensure!(res.is_err(), "recovery move MUST be forbidden while execution_held is true");
            a.live.report_io(0, None, None);
        }
        Ok(())
    }

    /// Blocker #7 regression: `Input::CancelTransfer` racing an in-flight queued `leadership_only`
    /// `MoveIntent` fences it so `drive_all` never executes the cancelled leadership transfer once
    /// the entry applies and clears `machine.native_move`.
    #[test]
    fn cancel_transfer_fences_in_flight_leadership_only_move_intent() -> anyhow::Result<()> {
        let fleet = Fleet::new(&["ct-a", "ct-b", "ct-c"])?;
        let sid = "sess-cancel-race";
        let (a, b) = (fleet.mgr("ct-a")?, fleet.mgr("ct-b")?);
        let st = fleet.open("ct-a", sid, 1, vec![user_event(sid, 1, "hello")])?;
        anyhow::ensure!(st.owner.as_deref() == Some("ct-a") && st.epoch == 1);
        fleet.settle()?;

        // Queue `Input::Transfer` immediately followed by `Input::CancelTransfer` BEFORE pumping
        // Raft messages, simulating caller timeout/cancel while the `leadership_only` MoveIntent
        // is still in flight.
        let tx = a.shard_tx(sid)?.clone();
        let (reply_tx, reply_rx) = futures::channel::oneshot::channel();
        tx.send(Input::Transfer {
            session: sid.to_owned(),
            target: TransferTarget::Named("ct-b".into()),
            epoch: Some(1),
            digest: None,
            reply: reply_tx,
        })?;
        tx.send(Input::CancelTransfer {
            session: sid.to_owned(),
            target_id: b.my_id,
            from_epoch: 1,
        })?;
        let _ = fleet.while_pumping(move || futures::executor::block_on(reply_rx).map_err(|_| anyhow::anyhow!("canceled")).and_then(|r| r))?;
        fleet.settle()?;

        // Leadership MUST remain on `ct-a` (the cancelled transfer must NOT execute) and a fresh
        // subsequent transfer/proposal must still work cleanly (not wedged!).
        let st_a = a.status(sid).context("missing ct-a status")?;
        anyhow::ensure!(st_a.is_leader && st_a.owner.as_deref() == Some("ct-a") && st_a.epoch == 1, "cancelled transfer must not move leadership away from ct-a: {st_a:?}");
        let writer = a.clone();
        fleet.while_pumping(move || writer.propose_sync(sid, 1, vec![user_event(sid, 2, "still owner")]))?;
        fleet.settle()?;
        Ok(())
    }

    /// Zero-downtime lossless migration from legacy `convo-raft-000.log` + `convo-raft-001.log`
    /// shards into kiln's segmented rotating WAL: preserves entries, hard state, `Health::Marked`,
    /// proposals, and `released`, commits `wal_format = 'segmented-v1'` + `session_slots.shard = 0`
    /// atomically in `MetaStore`, unlinks legacy `.log` files after dropping handles, and recovers
    /// cleanly from a simulated crash mid-migration (wiping partial `segments/` and retrying).
    #[test]
    fn convo_wal_legacy_hyper_log_lossless_migration_and_crash_retry() -> anyhow::Result<()> {
        let wal_dir = tempfile::tempdir()?;
        let gid_a = group_id("sess-legacy-a");
        let gid_b = group_id("sess-legacy-b");
        let gid_marked = group_id("sess-legacy-marked");

        let make_legacy_entry = |index: u64, term: u64, text: &str| -> anyhow::Result<hyper_log::Entry> {
            let e = hyper_raft::proto::Entry {
                entry_type: EntryType::EntryNormal,
                term,
                index,
                data: text.as_bytes().to_vec(),
                context: b"legacy-ctx".to_vec(),
            };
            let bytes = hyper_durable::encode_entry(&e).context("encoding legacy entry")?;
            Ok(hyper_log::Entry { term, bytes })
        };

        // 1. Create real legacy `convo-raft-000.log` (shard 0) with `gid_a` (start, entries,
        //    hard_state, proposals, released) and `convo-raft-001.log` (shard 1) with `gid_b`
        //    plus `gid_marked` whose final frame is corrupted to induce genuine `Health::Marked`.
        {
            let log0 = create_legacy_wal_shard_for_test(wal_dir.path(), 0, SHARD_GROUPS)?;
            let p_entry = hyper_raft::proto::Entry {
                entry_type: EntryType::EntryNormal,
                term: 2,
                index: 15,
                data: b"fast-track-proposal".to_vec(),
                context: b"pctx".to_vec(),
            };
            let p_bytes = hyper_durable::encode_entry(&p_entry).context("encoding proposal")?;
            log0.write(
                gid_a,
                hyper_log::Update {
                    start: Some(hyper_log::Start { index: 10, term: 2 }),
                    entries: Some(hyper_log::Entries {
                        first: 11,
                        entries: vec![
                            make_legacy_entry(11, 2, "legacy-a-11")?,
                            make_legacy_entry(12, 2, "legacy-a-12")?,
                        ],
                    }),
                    hard_state: Some(hyper_log::HardState { term: 3, vote: 1, commit: 12, held: None }),
                    proposals: vec![hyper_log::Proposal { index: 15, term: 2, bytes: p_bytes }],
                    released: Some(8),
                    remove: false,
                },
            )
            .map_err(|e| anyhow::anyhow!("writing legacy shard 0: {e:?}"))?;
            drop(log0);

            let log1 = create_legacy_wal_shard_for_test(wal_dir.path(), 1, SHARD_GROUPS)?;
            let seg_bytes = log1.config().segment_bytes;
            log1.write(
                gid_b,
                hyper_log::Update {
                    entries: Some(hyper_log::Entries {
                        first: 1,
                        entries: vec![make_legacy_entry(1, 1, "legacy-b-1")?],
                    }),
                    hard_state: Some(hyper_log::HardState { term: 1, vote: 2, commit: 1, held: None }),
                    ..Default::default()
                },
            )
            .map_err(|e| anyhow::anyhow!("writing legacy shard 1 gid_b: {e:?}"))?;
            log1.write(
                gid_marked,
                hyper_log::Update {
                    entries: Some(hyper_log::Entries {
                        first: 1,
                        entries: vec![make_legacy_entry(1, 1, "marked-1")?, make_legacy_entry(2, 1, "marked-2")?],
                    }),
                    hard_state: Some(hyper_log::HardState { term: 1, vote: 1, commit: 2, held: None }),
                    ..Default::default()
                },
            )
            .map_err(|e| anyhow::anyhow!("writing legacy shard 1 gid_marked frame 1: {e:?}"))?;
            // Final frame on shard 1: update `gid_marked` with index 3 + term 2 vote; then flip a
            // bit in that last frame block while keeping the persist record intact so `hyper_log`
            // restores `gid_marked` with `view.uncertain = Some(Start { index: 3, term: 2 })`!
            log1.write(
                gid_marked,
                hyper_log::Update {
                    entries: Some(hyper_log::Entries {
                        first: 3,
                        entries: vec![make_legacy_entry(3, 2, "marked-3-lost")?],
                    }),
                    hard_state: Some(hyper_log::HardState { term: 2, vote: 1, commit: 2, held: None }),
                    ..Default::default()
                },
            )
            .map_err(|e| anyhow::anyhow!("writing legacy shard 1 gid_marked frame 2: {e:?}"))?;
            drop(log1);

            // Corrupt the last written frame block (offset = seg_bytes + 4 * block) of shard 1:
            // slot 0 has: [0]=header, [1]=empty init frame, [2]=gid_b, [3]=gid_marked(1..=2), [4]=gid_marked(3).
            let path1 = shard_path(wal_dir.path(), 1);
            let mut raw = std::fs::read(&path1)?;
            let target_off = usize::try_from(seg_bytes.saturating_add(4 * u64::try_from(WAL_BLOCK).unwrap_or(4096)).saturating_add(64))
                .context("offset overflow")?;
            if let Some(byte) = raw.get_mut(target_off) {
                *byte ^= 0x04;
            }
            std::fs::write(&path1, raw)?;
        }

        // Seed `meta.db` with legacy multi-shard `session_slots` (shard 0 and shard 1) and NO `wal_format`.
        {
            let meta = MetaStore::open(wal_dir.path())?;
            meta.record_slot("sess-legacy-a", SessionSlot { shard: 0, gid: gid_a })?;
            meta.record_slot("sess-legacy-b", SessionSlot { shard: 1, gid: gid_b })?;
            meta.record_slot("sess-legacy-marked", SessionSlot { shard: 1, gid: gid_marked })?;
            meta.close();
        }

        // 2. Simulate crash mid-migration: plant a corrupt partial `segments/` directory before
        //    `wal_format = 'segmented-v1'` was committed; `WalPool::open` must wipe it and retry cleanly!
        let partial_segs = wal_dir.path().join("segments");
        std::fs::create_dir_all(&partial_segs)?;
        std::fs::write(partial_segs.join("wal-00000000000000000001.seg"), b"corrupt partial migration")?;

        let (pool, slots) = WalPool::open(wal_dir.path().to_path_buf(), crate::convo::wal::WalConfig::default(), SHARD_GROUPS)?;
        // Legacy `.log` files must be unlinked after migration committed!
        anyhow::ensure!(!shard_path(wal_dir.path(), 0).exists(), "convo-raft-000.log must be unlinked after migration");
        anyhow::ensure!(!shard_path(wal_dir.path(), 1).exists(), "convo-raft-001.log must be unlinked after migration");
        anyhow::ensure!(pool.meta.kv_get("wal_format")?.as_deref() == Some("segmented-v1"), "meta_kv wal_format must be segmented-v1");
        anyhow::ensure!(
            slots.values().all(|s| s.shard == 0) && slots.len() == 3,
            "all migrated session_slots must have shard = 0: {slots:?}"
        );

        // Verify all 3 migrated groups directly through `WalGroupHandle` (`LogStore`).
        {
            let ha = pool.wal.claim(gid_a)?;
            let va = ha.view().map_err(|e| anyhow::anyhow!("{e}"))?;
            anyhow::ensure!(va.start == Point { index: 10, term: 2 } && va.last == 12 && va.hard_state.term == 3 && va.hard_state.commit == 12 && va.health == hyper_durable::Health::Whole);
            anyhow::ensure!(ha.released().map_err(|e| anyhow::anyhow!("{e:?}"))? == 8);
            let mut ea = Vec::new();
            ha.entries(11, 13, u64::MAX, &mut ea).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            anyhow::ensure!(ea.len() == 2 && ea.first().is_some_and(|e| e.data == b"legacy-a-11") && ea.get(1).is_some_and(|e| e.data == b"legacy-a-12"));
            let mut pa = Vec::new();
            ha.proposals(&mut pa).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            anyhow::ensure!(pa.len() == 1 && pa.first().is_some_and(|p| p.index == 15 && p.data == b"fast-track-proposal"));

            let hb = pool.wal.claim(gid_b)?;
            let vb = hb.view().map_err(|e| anyhow::anyhow!("{e}"))?;
            anyhow::ensure!(vb.last == 1 && vb.hard_state.vote == 2);
            let mut eb = Vec::new();
            hb.entries(1, 2, u64::MAX, &mut eb).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            anyhow::ensure!(eb.first().is_some_and(|e| e.data == b"legacy-b-1"));

            let hm = pool.wal.claim(gid_marked)?;
            let vm = hm.view().map_err(|e| anyhow::anyhow!("{e}"))?;
            anyhow::ensure!(
                vm.last == 2 && vm.hard_state.term == 2 && vm.health == hyper_durable::Health::Marked(Point { index: 3, term: 2 }),
                "Health::Marked must survive legacy migration verbatim: {vm:?}"
            );
        }
        pool.close_all();

        // 3. Reopen the migrated segmented WAL and confirm `Health::Marked`, proposals, `released`,
        //    and all entries persist across segmented WAL restarts!
        let (pool2, _) = WalPool::open(wal_dir.path().to_path_buf(), crate::convo::wal::WalConfig::default(), SHARD_GROUPS)?;
        let hm2 = pool2.wal.claim(gid_marked)?;
        let vm2 = hm2.view().map_err(|e| anyhow::anyhow!("{e}"))?;
        anyhow::ensure!(
            vm2.health == hyper_durable::Health::Marked(Point { index: 3, term: 2 }),
            "Health::Marked must persist across segmented WAL reopen: {vm2:?}"
        );
        let ha2 = pool2.wal.claim(gid_a)?;
        anyhow::ensure!(ha2.released().map_err(|e| anyhow::anyhow!("{e:?}"))? == 8);
        let mut pa2 = Vec::new();
        ha2.proposals(&mut pa2).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        anyhow::ensure!(pa2.len() == 1 && pa2.first().is_some_and(|p| p.index == 15));
        drop(hm2);
        drop(ha2);
        pool2.close_all();
        Ok(())
    }

    /// Verifies `Manager::shutdown()` joins the WAL writer thread, drops every active and sealed
    /// segment handle, closes `meta.db`, and releases `.wal-owner.lock` in strict order so an
    /// immediate `move_wal_dir_checked` (Windows & Unix blue/green handover) succeeds cleanly.
    #[test]
    fn convo_wal_shutdown_then_move_wal_dir_checked_succeeds_cleanly() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let wal_a = root.path().join("convo-raft-a");
        let wal_b = root.path().join("convo-raft-b");
        let (_sdir, store) = crate::convo::store::scratch()?;
        let wal_cfg = crate::convo::wal::WalConfig {
            rotate_max_bytes: 4096,
            ..crate::convo::wal::WalConfig::default()
        };
        let mgr = Manager::open_with_wal_config("laptop-a", &wal_a, Some(store.clone()), wal_cfg.clone())?;
        let pad = "m".repeat(2500);
        for i in 1..=4u64 {
            let s = format!("sess-move-{i}");
            mgr.open_leader(&s, 1, vec![user_event(&s, 1, &format!("payload-{i}-{pad}"))])?;
        }
        anyhow::ensure!(mgr.flush(HANG));
        anyhow::ensure!(mgr.wal_stats().segments >= 2, "expected multiple segments before move");

        // Call `shutdown()` while `mgr` Arc is STILL alive, then immediately move directory!
        mgr.shutdown();
        anyhow::ensure!(mgr.wal_stats().open_sealed_readers == 0, "all sealed reader handles must drop on shutdown");
        move_wal_dir_checked(&wal_a, &wal_b, true)?;
        drop(mgr);

        let reopened = Manager::open_with_wal_config("laptop-a", &wal_b, Some(store.clone()), wal_cfg)?;
        anyhow::ensure!(reopened.flush(HANG));
        anyhow::ensure!(reopened.all_status().len() == 4, "all 4 sessions must recover after move_wal_dir_checked");
        reopened.shutdown();
        Ok(())
    }

    /// F-02: `forget_member()` emits `ConfChangeType::RemoveNode` inside `reconcile_learners` for
    /// forgotten learners, and `retire_closed_groups` unblocks retirement once a voter majority +
    /// all currently reachable active members commit `close_idx` while preserving anti-resurrection
    /// `KRT1`/archive/Turso tombstones so any returning stale peer retires cleanly without resurrecting.
    #[test]
    fn f02_dead_peer_forget_emits_remove_node_and_unblocks_closed_session_retirement() -> anyhow::Result<()> {
        // Part 1: 2-node cluster (`node-a` voter leader, `node-b` learner): `forget_member("node-b")`
        // must emit `ConfChangeType::RemoveNode` removing `node-b` from `conf.learners`, unblock
        // close retirement immediately, and reject stale RPCs from `node-b` with `KRT1`.
        {
            let fleet = Fleet::new(&["f02-a", "f02-b"])?;
            let sess = "sess-f02-learner";
            let open = Row::Session {
                session: sess.into(),
                info: Some(format!(r#"{{"id":"{sess}","target":"agent:f02-a"}}"#)),
                meta: None,
                state: None,
                changes: None,
                epoch: Some(1),
                open: true,
                at: 1_000,
            };
            fleet.store("f02-a")?.put(vec![open.clone()]);
            fleet.open("f02-a", sess, 1, vec![open, user_event(sess, 1, "hello")])?;
            fleet.settle()?;
            let st_before = fleet.mgr("f02-a")?.status(sess).context("missing sess before forget")?;
            anyhow::ensure!(
                st_before.learners.contains(&node_id("f02-b")),
                "f02-b must be an active learner before forget_member: {st_before:?}"
            );

            // Permanently forget `f02-b`: `reconcile_learners` must emit `RemoveNode` and remove it!
            fleet.mgr("f02-a")?.forget_member("f02-b");
            let deadline = Instant::now() + HANG;
            loop {
                let _ = fleet.mgr("f02-a")?.flush(Duration::from_millis(50));
                let st = fleet.mgr("f02-a")?.status(sess).context("missing sess while removing learner")?;
                if !st.learners.contains(&node_id("f02-b")) {
                    break;
                }
                anyhow::ensure!(Instant::now() < deadline, "forget_member must emit RemoveNode to drop forgotten learner: {st:?}");
                thread::sleep(Duration::from_millis(10));
            }

            // Close session with `f02-b` completely disconnected: `f02-a` must retire immediately!
            fleet.mgr("f02-a")?.propose(sess, 1, vec![Row::Closed { session: sess.into(), at: 2_000 }])?;
            let deadline = Instant::now() + HANG;
            loop {
                let _ = fleet.mgr("f02-a")?.flush(Duration::from_millis(50));
                if fleet.mgr("f02-a")?.status(sess).is_none() {
                    break;
                }
                anyhow::ensure!(Instant::now() < deadline, "closed session must retire after forgotten learner removal");
                thread::sleep(Duration::from_millis(10));
            }
            fleet.store("f02-a")?.sync()?;
            anyhow::ensure!(fleet.store("f02-a")?.is_closed_committed(sess)?, "Turso close tombstone must persist");

            // Drain old outgoing messages, then deliver a stale RPC from forgotten `f02-b`:
            // `f02-a` MUST NOT resurrect the session AND must emit a `KRT1` notice!
            let out_rx = fleet.mgr("f02-a")?.outgoing();
            while out_rx.try_recv().is_ok() {}
            let stale_probe = Message {
                msg_type: MessageType::MsgRequestPreVote,
                to: node_id("f02-a"),
                from: node_id("f02-b"),
                term: 50,
                index: 2,
                ..Default::default()
            };
            fleet.mgr("f02-a")?.step("f02-b", sess, &stale_probe.encode_to_vec())?;
            anyhow::ensure!(fleet.mgr("f02-a")?.flush(HANG));
            anyhow::ensure!(fleet.mgr("f02-a")?.status(sess).is_none(), "stale forgotten peer must never resurrect retired session");
            let mut saw_krt1 = false;
            while let Ok(msg) = out_rx.try_recv() {
                if msg.to_name == "f02-b"
                    && let Ok(m) = Message::decode(&msg.bytes)
                    && m.msg_type == MessageType::MsgHeartbeatResponse
                    && is_krt1_context(&m.context)
                {
                    saw_krt1 = true;
                }
            }
            anyhow::ensure!(saw_krt1, "retired TerminalGroup must answer returning forgotten peer with KRT1");
        }

        // Part 2: 3-node voter quorum (`q-a`, `q-b`, `q-c`): kill/disconnect `q-c` (`peer_unreachable`),
        // close session on `q-a`: voter majority (`q-a` + `q-b`, 2/3) + all reachable active members
        // commit `close_idx` -> BOTH `q-a` and `q-b` retire without wedging on dead `q-c`, AND when
        // `q-c` later reconnects it commits `Row::Closed` and retires cleanly without resurrection!
        {
            let fleet = Fleet::new(&["q-a", "q-b", "q-c"])?;
            let sess = "sess-f02-quorum-dead-peer";
            let open = Row::Session {
                session: sess.into(),
                info: Some(format!(r#"{{"id":"{sess}","target":"agent:q-a"}}"#)),
                meta: None,
                state: None,
                changes: None,
                epoch: Some(1),
                open: true,
                at: 1_000,
            };
            fleet.store("q-a")?.put(vec![open.clone()]);
            fleet.open("q-a", sess, 1, vec![open, user_event(sess, 1, "quorum-msg")])?;
            fleet.settle()?;
            fleet.detector_partition(&[], false)?;
            fleet.settle()?;
            let st0 = fleet.mgr("q-a")?.status(sess).context("missing 3-node group")?;
            anyhow::ensure!(st0.voters.len() == 3, "expected 3 voters before partition: {st0:?}");

            // Disconnect `q-c` completely from `q-a` and `q-b`.
            fleet.mgr("q-a")?.peer_unreachable("q-c");
            fleet.mgr("q-b")?.peer_unreachable("q-c");
            fleet.mgr("q-a")?.propose(sess, 1, vec![Row::Closed { session: sess.into(), at: 3_000 }])?;

            // Deliver traffic ONLY between `q-a` and `q-b` (dropping all traffic to/from `q-c`).
            let deadline = Instant::now() + HANG;
            loop {
                for n in ["q-a", "q-b"] {
                    flushed(fleet.mgr(n)?)?;
                    let rx = fleet.mgr(n)?.outgoing();
                    while let Ok(msg) = rx.try_recv() {
                        if msg.to_name == "q-a" || msg.to_name == "q-b" {
                            fleet.mgr(&msg.to_name)?.step(n, &msg.session, &msg.bytes)?;
                        }
                    }
                }
                let a_retired = fleet.mgr("q-a")?.status(sess).is_none();
                let b_retired = fleet.mgr("q-b")?.status(sess).is_none();
                if a_retired && b_retired {
                    break;
                }
                anyhow::ensure!(
                    Instant::now() < deadline,
                    "voter majority (q-a + q-b) must retire closed session without waiting for dead q-c (a_retired={a_retired}, b_retired={b_retired})"
                );
                thread::sleep(Duration::from_millis(10));
            }
            fleet.store("q-a")?.sync()?;
            fleet.store("q-b")?.sync()?;
            anyhow::ensure!(fleet.store("q-a")?.is_closed_committed(sess)?);
            anyhow::ensure!(fleet.store("q-b")?.is_closed_committed(sess)?);

            // Reconnect stale `q-c`: `q-a` restores its compact terminal archive, calibrates
            // liveness for the re-attached pairs (simulating the production UDP detector), elects
            // with `q-c`, streams the closed snapshot, and retires cleanly with `q-b`/`q-c`!
            // Leave `q-b` retired (`st_b = None`) until `q-a` + `q-c` settle via `register_peers`
            // on `q-a` only, exercising single-restored-voter election + `KRT1` from retired `q-b`!
            fleet.mgr("q-a")?.register_peers(["q-c"]);
            flushed(fleet.mgr("q-a")?)?;
            fleet.detector_partition(&[], false)?;
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                fleet.settle()?;
                let _ = fleet.store("q-c")?.sync();
                let c_closed = fleet.store("q-c")?.is_closed_committed(sess)?;
                let st_a = fleet.mgr("q-a")?.status(sess);
                let st_b = fleet.mgr("q-b")?.status(sess);
                let st_c = fleet.mgr("q-c")?.status(sess);
                if c_closed && st_a.is_none() && st_b.is_none() && st_c.is_none() {
                    break;
                }
                anyhow::ensure!(
                    Instant::now() < deadline,
                    "reconnected stale peer q-c must close and retire cleanly (c_closed={c_closed}, st_a={st_a:?}, st_b={st_b:?}, st_c={st_c:?})"
                );
                thread::sleep(Duration::from_millis(15));
            }
        }
        Ok(())
    }

    /// P0 Raft State Machine Safety regression: a partitioned former leader `div-c` holding
    /// divergent uncommitted Term-1 entries at `index == record.index` (with older `log_term`)
    /// MUST NEVER receive a synthetic commit `MsgHeartbeat` from a retired `TerminalGroup` on
    /// `KRTQ`/Vote, MUST NEVER commit/project its divergent Term-1 entries, and MUST cleanly catch
    /// up via restored terminal snapshot/append to commit `Row::Closed` and retire!
    #[test]
    fn p0_divergent_former_leader_never_commits_stale_term_entries_on_krtq_and_retires_cleanly() -> anyhow::Result<()> {
        let fleet = Fleet::new_with_policy(&["div-a", "div-b", "div-c"], Policy { auto_failover: true, faults: Some(1) })?;
        let sess = "sess-p0-divergent-krtq";
        let open = Row::Session {
            session: sess.into(),
            info: Some(format!(r#"{{"id":"{sess}","target":"agent:div-c"}}"#)),
            meta: None,
            state: None,
            changes: None,
            epoch: Some(1),
            open: true,
            at: 1_000,
        };
        fleet.store("div-c")?.put(vec![open.clone()]);
        fleet.open("div-c", sess, 1, vec![open, user_event(sess, 1, "common-base")])?;
        fleet.settle()?;
        fleet.detector_partition(&[], false)?;
        fleet.settle()?;

        let st0 = fleet.mgr("div-c")?.status(sess).context("missing initial group on div-c")?;
        anyhow::ensure!(
            st0.voters.len() == 3 && st0.is_leader,
            "expected div-c as initial 3-voter leader: {st0:?}"
        );
        let commit_base = st0.applied;
        let term1 = st0.term;

        // Partition `div-c` and propose 2 divergent uncommitted entries on former leader `div-c`
        // (matching the exact `no-op + Row::Closed` index count `{div-a, div-b}` will commit in
        // Term 2 so `div-c` lands on `last_index == record.index && log_term == term1 < record.term`!).
        fleet.mgr("div-c")?.propose(sess, 1, vec![user_event(sess, 2, "DIVERGENT-TERM1-A")])?;
        fleet.mgr("div-c")?.propose(sess, 1, vec![user_event(sess, 3, "DIVERGENT-TERM1-B")])?;
        flushed(fleet.mgr("div-c")?)?;
        // Drop all outgoing Raft messages from `div-c` so these 2 entries remain strictly local & uncommitted!
        while fleet.mgr("div-c")?.outgoing().try_recv().is_ok() {}
        let st_c_part = fleet.mgr("div-c")?.status(sess).context("missing partitioned div-c")?;
        anyhow::ensure!(
            st_c_part.applied == commit_base && st_c_part.term == term1,
            "divergent Term-1 entries on div-c must remain uncommitted during partition: {st_c_part:?}"
        );

        // Surviving majority `{div-a, div-b}` marks `div-c` unreachable, elects Term 2, commits
        // `Row::Closed`, and BOTH retire cleanly via F-02!
        fleet.mgr("div-a")?.peer_unreachable("div-c");
        fleet.mgr("div-b")?.peer_unreachable("div-c");
        fleet.mgr("div-a")?.propose_close(sess, 5_000)?;
        fleet.detector_partition(&["div-c"], true)?;
        let deadline = Instant::now() + HANG;
        loop {
            fleet.settle_except(&["div-c"])?;
            let a_retired = fleet.mgr("div-a")?.status(sess).is_none();
            let b_retired = fleet.mgr("div-b")?.status(sess).is_none();
            if a_retired && b_retired {
                break;
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "majority {{div-a, div-b}} must commit Row::Closed and retire without div-c (a={a_retired}, b={b_retired})"
            );
            thread::sleep(Duration::from_millis(10));
        }
        let record = fleet
            .mgr("div-a")?
            .wal_pool
            .terminal_get(sess)
            .context("div-a must persist TerminalGroup archive")?;
        anyhow::ensure!(
            record.term > term1 && record.index >= commit_base.saturating_add(2),
            "terminal archive must be at higher term ({} > {term1}) and index >= {}: {record:?}",
            record.term,
            commit_base.saturating_add(2)
        );

        // Directly verify retired `div-b` (still keeping `div-c` unreachable so `div-b` does NOT
        // immediately restore) answers a divergent `KRTQ(index == record.index, log_term == term1,
        // commit == commit_base)` with `KRT1` ONLY and ZERO synthetic `MsgHeartbeat`!
        let b_out = fleet.mgr("div-b")?.outgoing();
        while b_out.try_recv().is_ok() {}
        let mut divergent_krtq = hyper_raft::proto::message(node_id("div-b"), MessageType::MsgHeartbeatResponse);
        divergent_krtq.from = node_id("div-c");
        divergent_krtq.term = term1;
        divergent_krtq.index = record.index;
        divergent_krtq.log_term = term1;
        divergent_krtq.commit = commit_base;
        divergent_krtq.context = krtq_context(record.genesis);
        fleet.mgr("div-b")?.step("div-c", sess, &divergent_krtq.encode_to_vec())?;
        flushed(fleet.mgr("div-b")?)?;
        let mut saw_krt1 = false;
        while let Ok(out) = b_out.try_recv() {
            if out.to_name == "div-c"
                && let Ok(m) = Message::decode(&out.bytes)
            {
                anyhow::ensure!(
                    m.msg_type != MessageType::MsgHeartbeat,
                    "P0 violation: retired TerminalGroup emitted synthetic MsgHeartbeat on mismatched log_term KRTQ: {m:?}"
                );
                if m.msg_type == MessageType::MsgHeartbeatResponse && is_krt1_context(&m.context) {
                    saw_krt1 = true;
                }
            }
        }
        anyhow::ensure!(saw_krt1, "retired TerminalGroup must still answer mismatched KRTQ with KRT1");

        // Now heal partition between `div-a` and `div-c`: `div-c` sends Vote / `KRTQ`, `div-a`
        // restores from terminal archive, overwrites `div-c`'s divergent uncommitted Term-1 suffix
        // via snapshot/append, commits `Row::Closed` on `div-c`, and all 3 retire cleanly!
        fleet.mgr("div-a")?.register_peers(["div-c"]);
        flushed(fleet.mgr("div-a")?)?;
        fleet.detector_partition(&[], false)?;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            fleet.settle()?;
            let _ = fleet.store("div-c")?.sync();
            let c_closed = fleet.store("div-c")?.is_closed_committed(sess)?;
            let st_a = fleet.mgr("div-a")?.status(sess);
            let st_b = fleet.mgr("div-b")?.status(sess);
            let st_c = fleet.mgr("div-c")?.status(sess);
            if c_closed && st_a.is_none() && st_b.is_none() && st_c.is_none() {
                break;
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "divergent former leader div-c must catch up and retire cleanly (c_closed={c_closed}, st_a={st_a:?}, st_b={st_b:?}, st_c={st_c:?})"
            );
            thread::sleep(Duration::from_millis(15));
        }

        // State Machine Safety assertion: `div-c` MUST have committed `common-base` + `Row::Closed`
        // and MUST NEVER have committed or projected its divergent Term-1 entries!
        fleet.store("div-c")?.sync()?;
        anyhow::ensure!(fleet.store("div-c")?.is_closed_committed(sess)?);
        let kept_c = fleet.store("div-c")?.kept(sess, 20)?.context("missing kept session on div-c")?;
        anyhow::ensure!(
            kept_c.events.iter().any(|e| e.text == "common-base"),
            "div-c must preserve committed common-base event: {:?}",
            kept_c.events
        );
        anyhow::ensure!(
            kept_c
                .events
                .iter()
                .all(|e| e.text != "DIVERGENT-TERM1-A" && e.text != "DIVERGENT-TERM1-B"),
            "P0 State Machine Safety violation: divergent uncommitted Term-1 entries were committed on div-c: {:?}",
            kept_c.events
        );
        Ok(())
    }

    /// P1 legacy multi-shard migration regression: when shard 0 holds live `(gid=G, start=40,
    /// entries 41..=50, term=5)` registered in `session_slots` and shard 1 holds an orphaned stale
    /// copy `(gid=G, start=0, entries 1..=10, term=1)`, migration MUST consult `MetaStore::all_slots()`,
    /// preserve shard-0 live state, skip shard-1 orphans, validate contiguity, and reopen cleanly!
    #[test]
    fn convo_wal_legacy_migration_ignores_orphaned_shard_copies_and_validates_contiguity() -> anyhow::Result<()> {
        let wal_dir = tempfile::tempdir()?;
        let gid_live = group_id("sess-live-shard0");
        let gid_orphan_only = group_id("sess-orphan-only-shard1");

        let make_legacy_entry = |index: u64, term: u64, payload: &str| -> anyhow::Result<hyper_log::Entry> {
            let e = hyper_raft::proto::Entry {
                entry_type: EntryType::EntryNormal,
                term,
                index,
                data: payload.as_bytes().to_vec(),
                context: Vec::new(),
            };
            let bytes = hyper_durable::encode_entry(&e).context("encoding legacy entry")?;
            Ok(hyper_log::Entry { term, bytes })
        };

        // Shard 0: authoritative live `(gid_live, start=(40, 5), entries 41..=50, term=5)`.
        {
            let log0 = create_legacy_wal_shard_for_test(wal_dir.path(), 0, SHARD_GROUPS)?;
            let mut entries = Vec::new();
            for i in 41..=50u64 {
                entries.push(make_legacy_entry(i, 5, &format!("live-shard0-{i}"))?);
            }
            log0.write(
                gid_live,
                hyper_log::Update {
                    start: Some(hyper_log::Start { index: 40, term: 5 }),
                    entries: Some(hyper_log::Entries { first: 41, entries }),
                    hard_state: Some(hyper_log::HardState { term: 5, vote: 1, commit: 50, held: None }),
                    ..Default::default()
                },
            )
            .map_err(|e| anyhow::anyhow!("writing legacy shard 0 live group: {e:?}"))?;
            drop(log0);
        }

        // Shard 1: orphaned stale copy of `gid_live` (`start=(0, 0), entries 1..=10, term=1`) +
        // completely orphaned `gid_orphan_only` NOT registered in `session_slots`.
        {
            let log1 = create_legacy_wal_shard_for_test(wal_dir.path(), 1, SHARD_GROUPS)?;
            let mut stale_entries = Vec::new();
            for i in 1..=10u64 {
                stale_entries.push(make_legacy_entry(i, 1, &format!("orphan-shard1-{i}"))?);
            }
            log1.write(
                gid_live,
                hyper_log::Update {
                    start: Some(hyper_log::Start { index: 0, term: 0 }),
                    entries: Some(hyper_log::Entries { first: 1, entries: stale_entries }),
                    hard_state: Some(hyper_log::HardState { term: 1, vote: 9, commit: 10, held: None }),
                    ..Default::default()
                },
            )
            .map_err(|e| anyhow::anyhow!("writing legacy shard 1 orphan copy: {e:?}"))?;
            log1.write(
                gid_orphan_only,
                hyper_log::Update {
                    entries: Some(hyper_log::Entries {
                        first: 1,
                        entries: vec![make_legacy_entry(1, 1, "unregistered-orphan")?],
                    }),
                    ..Default::default()
                },
            )
            .map_err(|e| anyhow::anyhow!("writing legacy shard 1 unregistered orphan: {e:?}"))?;
            drop(log1);
        }

        // Register ONLY `("sess-live-shard0", shard=0, gid=gid_live)` in `MetaStore`.
        {
            let meta = MetaStore::open(wal_dir.path())?;
            meta.record_slot("sess-live-shard0", SessionSlot { shard: 0, gid: gid_live })?;
            meta.close();
        }

        // Migrate and verify live shard-0 state survived intact with zero corruption!
        let (pool, slots) = WalPool::open(wal_dir.path().to_path_buf(), crate::convo::wal::WalConfig::default(), SHARD_GROUPS)?;
        anyhow::ensure!(slots.len() == 1 && slots.get("sess-live-shard0").is_some_and(|s| s.shard == 0 && s.gid == gid_live));
        anyhow::ensure!(!shard_path(wal_dir.path(), 0).exists() && !shard_path(wal_dir.path(), 1).exists());
        {
            let h = pool.wal.claim(gid_live)?;
            let v = h.view().map_err(|e| anyhow::anyhow!("{e}"))?;
            anyhow::ensure!(
                v.start == Point { index: 40, term: 5 }
                    && v.last == 50
                    && v.hard_state.term == 5
                    && v.hard_state.commit == 50,
                "migration must preserve live shard-0 state without orphan corruption: {v:?}"
            );
            let mut entries = Vec::new();
            h.entries(41, 51, u64::MAX, &mut entries).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            anyhow::ensure!(
                entries.len() == 10
                    && entries.first().is_some_and(|e| e.index == 41 && e.term == 5 && e.data == b"live-shard0-41")
                    && entries.last().is_some_and(|e| e.index == 50 && e.term == 5 && e.data == b"live-shard0-50"),
                "unexpected migrated entries: {entries:?}"
            );
            // Orphan-only group must NOT have been migrated into the segmented WAL.
            let ho = pool.wal.claim(gid_orphan_only)?;
            anyhow::ensure!(ho.view().map_err(|e| anyhow::anyhow!("{e}"))?.last == 0, "orphaned group must not be migrated");
        }
        pool.close_all();

        // Reopen segmented WAL cleanly from disk to verify full contiguity recovery passes!
        let (pool2, _) = WalPool::open(wal_dir.path().to_path_buf(), crate::convo::wal::WalConfig::default(), SHARD_GROUPS)?;
        let h2 = pool2.wal.claim(gid_live)?;
        let v2 = h2.view().map_err(|e| anyhow::anyhow!("{e}"))?;
        anyhow::ensure!(v2.start == Point { index: 40, term: 5 } && v2.last == 50 && v2.hard_state.term == 5);
        drop(h2);
        pool2.close_all();
        Ok(())
    }

    /// P3 regression: `removed_members` persists in `SavedConvo` across restarts so F-02
    /// `RemoveNode` removals survive a crash before retirement and remain in `unconfirmed_members`.
    #[test]
    fn f02_removed_members_persists_in_saved_convo_across_restart() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let wal_dir = dir.path().join("wal");
        let (_store_dir, store) = crate::convo::store::scratch()?;
        let sess = "sess-f02-removed-persist";
        let open = Row::Session {
            session: sess.into(),
            info: Some(format!(r#"{{"id":"{sess}","target":"agent:rem-a"}}"#)),
            meta: None,
            state: None,
            changes: None,
            epoch: Some(1),
            open: true,
            at: 1_000,
        };
        store.put(vec![open.clone()]);

        // Open on sole voter `rem-a` first (so `open_leader` completes immediately without needing
        // a remote peer transport), then register `rem-b` so it joins as a learner, then forget
        // `rem-b` so `rem-a` commits `RemoveNode(rem-b)` and persists `removed_members`.
        let mgr_a = Manager::open_with_wal_config("rem-a", &wal_dir, Some(store.clone()), crate::convo::wal::WalConfig::default())?;
        mgr_a.open_leader(sess, 1, vec![open, user_event(sess, 1, "before-remove")])?;
        mgr_a.register_peers(["rem-b"]);
        mgr_a.mark_peer_v2("rem-b");
        mgr_a.set_peer_v3(node_id("rem-b"), true);
        let deadline = Instant::now() + HANG;
        loop {
            flushed(&mgr_a)?;
            if mgr_a.status(sess).is_some_and(|s| s.learners.contains(&node_id("rem-b"))) {
                break;
            }
            anyhow::ensure!(Instant::now() < deadline, "rem-b must join as learner");
            thread::sleep(Duration::from_millis(10));
        }

        mgr_a.forget_member("rem-b");
        let deadline = Instant::now() + HANG;
        loop {
            flushed(&mgr_a)?;
            if mgr_a.status(sess).is_some_and(|s| !s.learners.contains(&node_id("rem-b"))) {
                break;
            }
            anyhow::ensure!(Instant::now() < deadline, "RemoveNode(rem-b) must commit");
            thread::sleep(Duration::from_millis(10));
        }
        // Trigger a checkpoint save before shutdown by committing one more row and shutting down cleanly.
        mgr_a.propose(sess, 1, vec![user_event(sess, 2, "after-remove")])?;
        flushed(&mgr_a)?;
        mgr_a.shutdown();

        // Reopen `rem-a` from disk, close and retire the session, and verify `TerminalGroup`
        // STILL recognizes `rem-b` via persisted `removed_members` -> `unconfirmed_members`!
        let mgr_a2 = Manager::open_with_wal_config("rem-a", &wal_dir, Some(store), crate::convo::wal::WalConfig::default())?;
        let deadline = Instant::now() + HANG;
        let cur_epoch = loop {
            flushed(&mgr_a2)?;
            if let Some(st) = mgr_a2.status(sess)
                && st.is_leader
            {
                break st.epoch;
            }
            anyhow::ensure!(Instant::now() < deadline, "reopened rem-a must elect leader");
            thread::sleep(Duration::from_millis(10));
        };
        mgr_a2.propose(sess, cur_epoch, vec![Row::Closed { session: sess.into(), at: 2_000 }])?;
        let deadline = Instant::now() + HANG;
        loop {
            flushed(&mgr_a2)?;
            if mgr_a2.status(sess).is_none() {
                break;
            }
            anyhow::ensure!(Instant::now() < deadline, "reopened rem-a must retire closed session");
            thread::sleep(Duration::from_millis(10));
        }
        let record = mgr_a2
            .wal_pool
            .terminal_get(sess)
            .context("missing terminal archive after reopened retirement")?;
        anyhow::ensure!(
            record.unconfirmed_members.contains(&node_id("rem-b")) && record.recognizes(node_id("rem-b")),
            "persisted removed_members must survive restart and populate TerminalGroup::unconfirmed_members: {record:?}"
        );
        let saved: SavedConvo = serde_json::from_slice(&mgr_a2.wal_pool.load_checkpoint_bytes(group_id(sess))?)?;
        anyhow::ensure!(
            saved.removed_members.contains(&node_id("rem-b")),
            "SavedConvo checkpoint must persist removed_members: {:?}",
            saved.removed_members
        );
        mgr_a2.shutdown();
        Ok(())
    }

    /// Regression (Case A): after WAL compaction (`view.start > 0`) and at least one subsequent
    /// row-bearing apply (`Turso.applied > SavedConvo.index`), crash-reopen on the SAME `Store`
    /// MUST self-heal from the verified on-disk `recovery_image` instead of wedging in
    /// `recovering` via `pin_raft_snapshot`, and clean shutdown MUST advance `SavedConvo.index`.
    #[test]
    fn reopen_after_compaction_and_post_compaction_apply_case_a() -> anyhow::Result<()> {
        let wal_dir = tempfile::tempdir()?;
        let (_store_dir, store) = crate::convo::store::scratch()?;
        let sess = "sess-reopen-case-a";
        let gid = group_id(sess);
        let open_row = Row::Session {
            session: sess.into(),
            info: Some(format!(r#"{{"id":"{sess}","target":"agent:node-a"}}"#)),
            meta: None,
            state: None,
            changes: None,
            epoch: Some(1),
            open: true,
            at: 1_000,
        };

        let mgr = Manager::open("node-a", wal_dir.path(), Some(store.clone()))?;
        mgr.open_leader(sess, 1, vec![open_row, user_event(sess, 1, "before-compact")])?;
        flushed(&mgr)?;
        mgr.force_compact(sess, 0)?;
        flushed(&mgr)?;

        let stale_checkpoint = mgr.wal_pool.load_checkpoint_bytes(gid)?;
        let stale_saved: SavedConvo = serde_json::from_slice(&stale_checkpoint)?;
        let m = stale_saved.index;
        anyhow::ensure!(m > 0, "compacted checkpoint must have index > 0: {stale_saved:?}");
        anyhow::ensure!(
            stale_saved.recovery_image.as_ref().is_some_and(|img| img.index == m),
            "compaction must persist recovery_image at M={m}: {stale_saved:?}"
        );

        // Apply a post-compaction row entry so Turso `applied = A > M`.
        mgr.propose_sync(sess, 1, vec![user_event(sess, 2, "after-compact")])?;
        flushed(&mgr)?;
        let a = store.raft_projection_frontier(sess)?.context("missing Turso projection frontier")?.0;
        anyhow::ensure!(a > m, "post-compaction row must advance Turso applied ({a}) past M ({m})");

        // Simulate crash without shutdown checkpoint: shut down and restore pre-shutdown SavedConvo.
        mgr.shutdown();
        {
            let meta = MetaStore::open(wal_dir.path())?;
            meta.save_checkpoint(gid, sess, &stale_checkpoint)?;
            meta.close();
        }

        // Reopen on the SAME Store + WAL dir: must self-heal cleanly (never wedge in `recovering`).
        let mgr2 = Manager::open("node-a", wal_dir.path(), Some(store.clone()))?;
        let deadline = Instant::now() + HANG;
        let st2 = loop {
            flushed(&mgr2)?;
            if let Some(st) = mgr2.status(sess) {
                anyhow::ensure!(!st.recovering, "compacted drifted session must not wedge in recovering: {st:?}");
                if st.is_leader && st.owner.as_deref() == Some("node-a") && st.applied >= a {
                    break st;
                }
            }
            anyhow::ensure!(Instant::now() < deadline, "reopened node-a never elected leader: {:?}", mgr2.status(sess));
            thread::sleep(TEST_POLL);
        };
        let kept = store.kept(sess, 10)?.context("missing session rows after crash reopen")?;
        anyhow::ensure!(
            kept.events.iter().any(|e| e.text == "before-compact")
                && kept.events.iter().any(|e| e.text == "after-compact"),
            "all rows through A={a} must remain readable: {:?}",
            kept.events
        );

        // Subsequent writes must commit cleanly after crash reopen.
        mgr2.propose_sync(sess, st2.epoch, vec![user_event(sess, 3, "after-reopen")])?;
        flushed(&mgr2)?;
        let applied_before_shutdown = mgr2.status(sess).context("missing status before clean shutdown")?.applied;
        anyhow::ensure!(applied_before_shutdown > a);

        // Clean shutdown must checkpoint SavedConvo.index == applied_before_shutdown.
        mgr2.shutdown();
        {
            let meta = MetaStore::open(wal_dir.path())?;
            let raw = meta
                .load_checkpoint_bytes(gid, &wal_dir.path().join("state").join(format!("{gid:032x}.json")))?
                .context("missing checkpoint after clean shutdown")?;
            let clean_saved: SavedConvo = serde_json::from_slice(&raw)?;
            anyhow::ensure!(
                clean_saved.index == applied_before_shutdown,
                "clean shutdown must persist SavedConvo.index ({}) == applied ({applied_before_shutdown})",
                clean_saved.index
            );
            meta.close();
        }

        let mgr3 = Manager::open("node-a", wal_dir.path(), Some(store.clone()))?;
        let deadline = Instant::now() + HANG;
        loop {
            flushed(&mgr3)?;
            if let Some(st) = mgr3.status(sess) {
                anyhow::ensure!(!st.recovering, "cleanly shut down session must not enter recovering: {st:?}");
                if st.is_leader && st.applied >= applied_before_shutdown {
                    break;
                }
            }
            anyhow::ensure!(Instant::now() < deadline, "mgr3 failed to elect leader: {:?}", mgr3.status(sess));
            thread::sleep(TEST_POLL);
        }
        let kept3 = store.kept(sess, 10)?.context("missing session rows after clean reopen")?;
        anyhow::ensure!(kept3.events.len() == 3, "expected 3 events after clean reopen, got {:?}", kept3.events);
        mgr3.shutdown();
        Ok(())
    }

    /// Regression (Case B): `recovery_image.index (C) < SavedConvo.index (M) < Turso.applied (A)`
    /// with a `ConfChange` (learner addition) committed between `C` and `M`. Crash-reopen on the
    /// SAME `Store` must prime the verified image at `C` with its exact historical `ConfState`,
    /// avoid `pin_raft_snapshot`, replay `(M+1)..=A`, and catch up the lagging learner cleanly by
    /// installing the `C` snapshot and replaying the `ConfChange` + events from WAL.
    #[test]
    fn reopen_after_compaction_with_older_recovery_image_case_b() -> anyhow::Result<()> {
        let wal_dir = tempfile::tempdir()?;
        let (_store_dir, store) = crate::convo::store::scratch()?;
        let sess = "sess-reopen-case-b";
        let gid = group_id(sess);
        let open_row = Row::Session {
            session: sess.into(),
            info: Some(format!(r#"{{"id":"{sess}","target":"agent:node-b"}}"#)),
            meta: None,
            state: None,
            changes: None,
            epoch: Some(1),
            open: true,
            at: 1_000,
        };

        let mgr = Manager::open("node-b", wal_dir.path(), Some(store.clone()))?;
        mgr.open_leader(sess, 1, vec![open_row, user_event(sess, 1, "at-c")])?;
        flushed(&mgr)?;
        mgr.force_compact(sess, 0)?;
        flushed(&mgr)?;

        let at_c_bytes = mgr.wal_pool.load_checkpoint_bytes(gid)?;
        let at_c_saved: SavedConvo = serde_json::from_slice(&at_c_bytes)?;
        let c = at_c_saved.recovery_image.as_ref().context("missing recovery_image after compact")?.index;

        // Commit a `ConfChange` (AddLearnerNode for `conf-learner`) between C and M, plus event 2 at M.
        // Keep v2 JSON encoding so restarting `mgr_adv` before `conf-learner` reconnects does not
        // trigger an automatic v3-rollback compaction that would move `view.start` past C.
        mgr.register_peers(["conf-learner"]);
        mgr.mark_peer_v2("conf-learner");
        let deadline = Instant::now() + HANG;
        loop {
            flushed(&mgr)?;
            if mgr.status(sess).is_some_and(|s| s.learners.contains(&node_id("conf-learner"))) {
                break;
            }
            anyhow::ensure!(Instant::now() < deadline, "conf-learner AddLearnerNode never committed");
            thread::sleep(TEST_POLL);
        }
        mgr.propose(sess, 1, vec![user_event(sess, 2, "at-m")])?;
        let deadline = Instant::now() + HANG;
        let st_m = loop {
            flushed(&mgr)?;
            if store.kept(sess, 10)?.is_some_and(|k| k.events.iter().any(|e| e.text == "at-m"))
                && let Some(st) = mgr.status(sess)
                && st.applied > c
            {
                break st;
            }
            anyhow::ensure!(Instant::now() < deadline, "at-m never committed locally on node-b");
            thread::sleep(TEST_POLL);
        };

        // Clean shutdown persists `SavedConvo` at M (including the new learner ConfState) while
        // keeping `recovery_image` at C < M. Capture that exact checkpoint, then advance to A > M.
        mgr.shutdown();
        let saved_m_bytes = {
            let meta = MetaStore::open(wal_dir.path())?;
            let raw = meta
                .load_checkpoint_bytes(gid, &wal_dir.path().join("state").join(format!("{gid:032x}.json")))?
                .context("missing checkpoint at M")?;
            let parsed: SavedConvo = serde_json::from_slice(&raw)?;
            anyhow::ensure!(
                parsed.index == st_m.applied && parsed.recovery_image.as_ref().is_some_and(|img| img.index == c),
                "expected Case B checkpoint at M={} with recovery_image at C={c}: {parsed:?}",
                st_m.applied
            );
            meta.close();
            raw
        };

        let mgr_adv = Manager::open("node-b", wal_dir.path(), Some(store.clone()))?;
        let deadline = Instant::now() + HANG;
        let adv_epoch = loop {
            flushed(&mgr_adv)?;
            if let Some(st) = mgr_adv.status(sess)
                && st.is_leader
                && st.owner.as_deref() == Some("node-b")
            {
                break st.epoch;
            }
            anyhow::ensure!(Instant::now() < deadline, "mgr_adv never led: {:?}", mgr_adv.status(sess));
            thread::sleep(TEST_POLL);
        };
        mgr_adv.propose(sess, adv_epoch, vec![user_event(sess, 3, "at-a")])?;
        let deadline = Instant::now() + HANG;
        let a = loop {
            flushed(&mgr_adv)?;
            if let Some((front, _)) = store.raft_projection_frontier(sess)?
                && front > st_m.applied
                && store.kept(sess, 10)?.is_some_and(|k| k.events.iter().any(|e| e.text == "at-a"))
            {
                break front;
            }
            anyhow::ensure!(Instant::now() < deadline, "at-a never committed locally on node-b");
            thread::sleep(TEST_POLL);
        };
        mgr_adv.shutdown();

        // Restore Case B checkpoint: recovery_image at C < SavedConvo.index at M < Turso.applied at A.
        {
            let meta = MetaStore::open(wal_dir.path())?;
            meta.save_checkpoint(gid, sess, &saved_m_bytes)?;
            meta.close();
        }

        let mgr2 = Manager::open("node-b", wal_dir.path(), Some(store.clone()))?;
        let deadline = Instant::now() + HANG;
        let st2 = loop {
            flushed(&mgr2)?;
            if let Some(st) = mgr2.status(sess) {
                anyhow::ensure!(!st.recovering, "Case B (C < M < A) must reopen cleanly without recovering: {st:?}");
                if st.is_leader && st.owner.as_deref() == Some("node-b") && st.applied >= a {
                    break st;
                }
            }
            anyhow::ensure!(Instant::now() < deadline, "Case B reopened node never led: {:?}", mgr2.status(sess));
            thread::sleep(TEST_POLL);
        };
        anyhow::ensure!(
            st2.learners.contains(&node_id("conf-learner")),
            "Case B reopen must preserve learner added between C and M: {st2:?}"
        );
        let kept = store.kept(sess, 10)?.context("missing kept rows after Case B reopen")?;
        anyhow::ensure!(
            kept.events.iter().any(|e| e.text == "at-c")
                && kept.events.iter().any(|e| e.text == "at-m")
                && kept.events.iter().any(|e| e.text == "at-a"),
            "all Case B rows must survive reopen: {:?}",
            kept.events
        );

        // Bring `conf-learner` online and prove it installs the primed C snapshot + replays the
        // ConfChange and subsequent WAL entries cleanly without losing any row.
        let learner_wal = tempfile::tempdir()?;
        let (_learner_store_dir, learner_store) = crate::convo::store::scratch()?;
        let learner = Manager::open("conf-learner", learner_wal.path(), Some(learner_store.clone()))?;
        mgr2.register_peers(["conf-learner"]);
        mgr2.mark_peer_v2("conf-learner");
        mgr2.set_peer_v3(node_id("conf-learner"), true);
        learner.register_peers(["node-b"]);
        learner.mark_peer_v2("node-b");
        learner.set_peer_v3(node_id("node-b"), true);
        let deadline = Instant::now() + HANG;
        loop {
            mgr2.drive_due();
            learner.drive_due();
            flushed(&mgr2)?;
            flushed(&learner)?;
            while let Ok(msg) = mgr2.outgoing().try_recv() {
                if msg.to_name == "conf-learner" {
                    let report = msg.is_snapshot && msg.snapshot_last;
                    let session = msg.session.clone();
                    let to = msg.to_name.clone();
                    learner.step_owned("node-b", &msg.session, msg.bytes)?;
                    if report {
                        mgr2.report_snapshot(&session, &to, true);
                    }
                }
            }
            while let Ok(msg) = learner.outgoing().try_recv() {
                if msg.to_name == "node-b" {
                    mgr2.step_owned("conf-learner", &msg.session, msg.bytes)?;
                }
            }
            if learner.status(sess).is_some_and(|s| !s.recovering && s.applied >= a && s.learners.contains(&node_id("conf-learner"))) {
                break;
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "conf-learner failed to catch up from primed C snapshot + WAL ConfChange: {:?}",
                learner.status(sess)
            );
            thread::sleep(TEST_POLL);
        }
        let learner_kept = learner_store.kept(sess, 10)?.context("missing rows on conf-learner")?;
        anyhow::ensure!(
            learner_kept.events.iter().any(|e| e.text == "at-c")
                && learner_kept.events.iter().any(|e| e.text == "at-m")
                && learner_kept.events.iter().any(|e| e.text == "at-a"),
            "conf-learner must receive all rows across C snapshot + WAL replay: {:?}",
            learner_kept.events
        );

        mgr2.propose(sess, st2.epoch, vec![user_event(sess, 4, "post-case-b")])?;
        let deadline = Instant::now() + HANG;
        loop {
            mgr2.drive_due();
            learner.drive_due();
            flushed(&mgr2)?;
            flushed(&learner)?;
            while let Ok(msg) = mgr2.outgoing().try_recv() {
                if msg.to_name == "conf-learner" {
                    let report = msg.is_snapshot && msg.snapshot_last;
                    let session = msg.session.clone();
                    let to = msg.to_name.clone();
                    learner.step_owned("node-b", &msg.session, msg.bytes)?;
                    if report {
                        mgr2.report_snapshot(&session, &to, true);
                    }
                }
            }
            while let Ok(msg) = learner.outgoing().try_recv() {
                if msg.to_name == "node-b" {
                    mgr2.step_owned("conf-learner", &msg.session, msg.bytes)?;
                }
            }
            if store.kept(sess, 10)?.is_some_and(|k| k.events.iter().any(|e| e.text == "post-case-b"))
                && learner_store.kept(sess, 10)?.is_some_and(|k| k.events.iter().any(|e| e.text == "post-case-b"))
            {
                break;
            }
            anyhow::ensure!(Instant::now() < deadline, "post-case-b never replicated to conf-learner");
            thread::sleep(TEST_POLL);
        }
        learner.shutdown();
        mgr2.shutdown();
        Ok(())
    }

    /// Regression (2-node sole-voter peer + learner server — exact live demo mirror):
    /// compact both nodes at K, shut down learner server at K, advance sole-voter peer to `K + 1`
    /// with drifted checkpoint, restart both on their existing `Store`s -> verify peer self-heals
    /// from `recovery_image`, elects itself sole voter, catches up lagging learner from `K` to
    /// `K + 1`, and `Package::stage_move` succeeds (and distinguishes recovering vs missing quorum).
    #[test]
    fn reopen_compacted_two_node_sole_voter_and_learner_stage_move() -> anyhow::Result<()> {
        let mut fleet = Fleet::new(&["demo-peer", "demo-local"])?;
        let sess = "sess-two-node-reopen";
        let gid = group_id(sess);
        let st = fleet.open("demo-peer", sess, 1, vec![user_event(sess, 1, "before-compact")])?;
        anyhow::ensure!(st.owner.as_deref() == Some("demo-peer") && st.voters == vec![node_id("demo-peer")]);
        fleet.settle()?;
        anyhow::ensure!(
            fleet.mgr("demo-local")?.status(sess).is_some_and(|s| s.learners.contains(&node_id("demo-local"))),
            "demo-local must join as learner in 2-node fleet"
        );

        // Compact both nodes at K (matching live demo state where both peer and server compacted).
        for node in ["demo-peer", "demo-local"] {
            fleet.mgr(node)?.force_compact(sess, 0)?;
        }
        fleet.settle()?;

        let peer_stale = fleet.mgr("demo-peer")?.wal_pool.load_checkpoint_bytes(gid)?;
        let peer_saved: SavedConvo = serde_json::from_slice(&peer_stale)?;
        let k = peer_saved.index;
        anyhow::ensure!(k > 0, "peer must have compacted at K > 0");

        // Take learner `demo-local` OFFLINE at K before `demo-peer` advances to K + 1 so
        // `demo-local` is genuinely lagging at K prior to restart.
        fleet.mgr("demo-local")?.shutdown();

        // Advance sole-voter peer past compaction (K + 1) while learner server is offline.
        fleet.mgr("demo-peer")?.propose(sess, 1, vec![user_event(sess, 2, "post-compact-peer")])?;
        let deadline = Instant::now() + HANG;
        let peer_a = loop {
            flushed(fleet.mgr("demo-peer")?)?;
            if let Some((front, _)) = fleet.store("demo-peer")?.raft_projection_frontier(sess)?
                && front > k
                && fleet.store("demo-peer")?.kept(sess, 10)?.is_some_and(|s| s.events.iter().any(|e| e.text == "post-compact-peer"))
            {
                break front;
            }
            anyhow::ensure!(Instant::now() < deadline, "post-compact-peer never committed locally on demo-peer");
            thread::sleep(TEST_POLL);
        };
        let local_before = fleet.store("demo-local")?.kept(sess, 10)?.context("missing pre-restart local rows")?;
        anyhow::ensure!(
            !local_before.events.iter().any(|e| e.text == "post-compact-peer"),
            "demo-local must lag at K (without post-compact-peer) before restart"
        );

        // Shut down `demo-peer` and restore its pre-shutdown stale checkpoint (K < peer_a).
        fleet.mgr("demo-peer")?.shutdown();
        {
            let (_, _, _, peer_wal) = fleet.nodes.get("demo-peer").context("demo-peer missing")?;
            let meta = MetaStore::open(peer_wal.path())?;
            meta.save_checkpoint(gid, sess, &peer_stale)?;
            meta.close();
        }

        // First reopen ONLY learner `demo-local` (before peer returns) to verify `stage_move`
        // error distinguishes waiting for voter quorum when `recovering == false, leader_name == None`.
        {
            let (mgr, db, _, wal_dir) = fleet.nodes.get_mut("demo-local").context("demo-local missing")?;
            *mgr = Manager::open("demo-local", wal_dir.path(), Some(db.clone()))?;
            mgr.register_peers(["demo-peer", "demo-local"]);
            mgr.mark_peer_v2("demo-peer");
            mgr.set_peer_v3(node_id("demo-peer"), true);
            mgr.set_peer_executor("demo-peer", true);
            flushed(mgr)?;
            let mut pkg = crate::harness::moving::pack(
                sess,
                crate::harness::session::Spec { kind: "claude".into(), ..Default::default() },
                "/work",
                "demo-peer",
                "/work",
                crate::harness::moving::Carry::Nothing,
                Vec::new(),
                crate::harness::model::State { epoch: 1, ..Default::default() },
            );
            let err = pkg.stage_move(mgr, "demo-peer", true).err().context("expected no-leader error while sole voter is offline")?;
            anyhow::ensure!(
                err == "session has no confirmed Raft leader (waiting for voter quorum)",
                "unexpected missing-leader stage_move error: {err}"
            );
        }

        // Now reopen sole-voter `demo-peer` on its existing Store + WAL.
        {
            let (mgr, db, _, wal_dir) = fleet.nodes.get_mut("demo-peer").context("demo-peer missing")?;
            *mgr = Manager::open("demo-peer", wal_dir.path(), Some(db.clone()))?;
            mgr.register_peers(["demo-peer", "demo-local"]);
            mgr.mark_peer_v2("demo-local");
            mgr.set_peer_v3(node_id("demo-local"), true);
            mgr.set_peer_executor("demo-local", true);
        }

        let deadline = Instant::now() + HANG;
        let cur_epoch = loop {
            fleet.settle()?;
            let peer_st = fleet.mgr("demo-peer")?.status(sess);
            let local_st = fleet.mgr("demo-local")?.status(sess);
            anyhow::ensure!(
                peer_st.as_ref().is_none_or(|s| !s.recovering),
                "reopened demo-peer must self-heal from recovery_image: {peer_st:?}"
            );
            if peer_st.as_ref().is_some_and(|s| s.is_leader && s.owner.as_deref() == Some("demo-peer") && s.applied >= peer_a)
                && let Some(ls) = local_st.as_ref()
                && !ls.recovering
                && ls.leader_name.as_deref() == Some("demo-peer")
                && ls.owner.as_deref() == Some("demo-peer")
                && ls.applied >= peer_a
            {
                break ls.epoch;
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "2-node fleet never converged after restart: peer={peer_st:?} local={local_st:?}"
            );
        };

        let local_kept = fleet.store("demo-local")?.kept(sess, 10)?.context("missing rows on learner server")?;
        anyhow::ensure!(
            local_kept.events.iter().any(|e| e.text == "post-compact-peer"),
            "post-compaction entry must catch up from K to K+1 on learner server: {:?}",
            local_kept.events
        );

        let mut pkg = crate::harness::moving::pack(
            sess,
            crate::harness::session::Spec { kind: "claude".into(), ..Default::default() },
            "/work",
            "demo-peer",
            "/work",
            crate::harness::moving::Carry::Nothing,
            Vec::new(),
            crate::harness::model::State { epoch: cur_epoch, ..Default::default() },
        );
        let source = pkg
            .stage_move(fleet.mgr("demo-local")?, "demo-peer", true)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        anyhow::ensure!(source == "demo-peer", "stage_move must confirm sole voter demo-peer, got {source}");

        // Also verify `stage_move` reports WAL recovery cleanly when a compacted replica is
        // genuinely recovering (e.g. corrupt `.img` while SQLite is ahead of `SavedConvo.index`).
        {
            let peer_mgr = fleet.mgr("demo-peer")?.clone();
            fleet.while_pumping(move || peer_mgr.propose_sync(sess, cur_epoch, vec![user_event(sess, 3, "before-corrupt-img")]))?;
        }
        fleet.mgr("demo-peer")?.shutdown();
        {
            let (_, _, _, peer_wal) = fleet.nodes.get("demo-peer").context("demo-peer missing")?;
            let meta = MetaStore::open(peer_wal.path())?;
            meta.save_checkpoint(gid, sess, &peer_stale)?;
            meta.close();
            if let Some(img) = &peer_saved.recovery_image {
                let state_file = peer_wal.path().join("state").join(format!("{gid:032x}.json"));
                std::fs::write(img.path(&state_file), b"corrupt-image-bytes")?;
            }
        }
        {
            let (mgr, db, _, wal_dir) = fleet.nodes.get_mut("demo-peer").context("demo-peer missing")?;
            *mgr = Manager::open("demo-peer", wal_dir.path(), Some(db.clone()))?;
            anyhow::ensure!(
                mgr.status(sess).is_some_and(|s| s.recovering),
                "corrupt recovery_image with SQLite ahead of compacted checkpoint must enter recovering"
            );
            let mut recovering_pkg = crate::harness::moving::pack(
                sess,
                crate::harness::session::Spec { kind: "claude".into(), ..Default::default() },
                "/work",
                "demo-peer",
                "/work",
                crate::harness::moving::Carry::Nothing,
                Vec::new(),
                crate::harness::model::State { epoch: cur_epoch, ..Default::default() },
            );
            let err = recovering_pkg
                .stage_move(mgr, "demo-peer", true)
                .err()
                .context("stage_move must fail while group is recovering")?;
            anyhow::ensure!(
                err == "session Raft group is recovering from a WAL reopen failure",
                "unexpected recovering stage_move error: {err}"
            );
        }
        Ok(())
    }

    /// Regression (`pending-closes.json` cleanup): both a single-node compacted drifted session
    /// AND a 2-node fleet where the learner server holds `pending-closes.json` while the compacted
    /// drifted sole-voter peer restarts must reopen cleanly, commit `Row::Closed` (via `KCL1`
    /// forwarding in 2-node), retire to `TerminalGroup`, and clear `pending-closes.json`.
    #[test]
    fn reopen_compacted_drifted_session_with_pending_close_retires() -> anyhow::Result<()> {
        // Part 1: 1-node compacted drifted session with local `pending-closes.json`.
        {
            let wal_dir = tempfile::tempdir()?;
            let (_store_dir, store) = crate::convo::store::scratch()?;
            let sess = "sess-reopen-pending-close";
            let gid = group_id(sess);
            let open_row = Row::Session {
                session: sess.into(),
                info: Some(format!(r#"{{"id":"{sess}","target":"agent:node-close"}}"#)),
                meta: None,
                state: None,
                changes: None,
                epoch: Some(1),
                open: true,
                at: 1_000,
            };

            let mgr = Manager::open("node-close", wal_dir.path(), Some(store.clone()))?;
            mgr.open_leader(sess, 1, vec![open_row, user_event(sess, 1, "before-compact")])?;
            flushed(&mgr)?;
            mgr.force_compact(sess, 0)?;
            flushed(&mgr)?;
            let stale_checkpoint = mgr.wal_pool.load_checkpoint_bytes(gid)?;

            mgr.propose_sync(sess, 1, vec![user_event(sess, 2, "post-compact")])?;
            flushed(&mgr)?;
            mgr.shutdown();

            // Simulate crash drift + durable `pending-closes.json` written while the group was stuck.
            {
                let meta = MetaStore::open(wal_dir.path())?;
                meta.save_checkpoint(gid, sess, &stale_checkpoint)?;
                meta.close();
            }
            let pending = BTreeMap::from([(sess.to_owned(), 99_999i64)]);
            std::fs::write(wal_dir.path().join("pending-closes.json"), serde_json::to_vec(&pending)?)?;

            let mgr2 = Manager::open("node-close", wal_dir.path(), Some(store.clone()))?;
            let deadline = Instant::now() + HANG;
            loop {
                flushed(&mgr2)?;
                if mgr2.status(sess).is_none() && mgr2.wal_pool.has_terminal(sess) {
                    break;
                }
                anyhow::ensure!(
                    mgr2.status(sess).as_ref().is_none_or(|s| !s.recovering),
                    "pending-close compacted session must not wedge in recovering: {:?}",
                    mgr2.status(sess)
                );
                anyhow::ensure!(
                    Instant::now() < deadline,
                    "pending-close compacted session never retired: status={:?} pending={}",
                    mgr2.status(sess),
                    mgr2.wal_pool.has_pending_close(sess)
                );
                thread::sleep(TEST_POLL);
            }
            anyhow::ensure!(!mgr2.wal_pool.has_pending_close(sess), "pending-closes entry must be cleared after retirement");
            anyhow::ensure!(mgr2.wal_pool.terminal_get(sess).is_some(), "retired session must have TerminalGroup archive");
            let on_disk_pending: BTreeMap<String, i64> =
                serde_json::from_slice(&std::fs::read(wal_dir.path().join("pending-closes.json"))?)?;
            anyhow::ensure!(!on_disk_pending.contains_key(sess), "pending-closes.json on disk must not retain {sess}: {on_disk_pending:?}");
            mgr2.shutdown();
        }

        // Part 2: 2-node fleet where learner server holds `pending-closes.json` while the
        // compacted drifted sole-voter peer restarts; `KCL1` forwarding retires BOTH nodes.
        {
            let mut fleet = Fleet::new(&["close-peer", "close-local"])?;
            let sess = "sess-two-node-pending-close";
            let gid = group_id(sess);
            fleet.open("close-peer", sess, 1, vec![user_event(sess, 1, "before-compact")])?;
            fleet.settle()?;
            for node in ["close-peer", "close-local"] {
                fleet.mgr(node)?.force_compact(sess, 0)?;
            }
            fleet.settle()?;
            let peer_stale = fleet.mgr("close-peer")?.wal_pool.load_checkpoint_bytes(gid)?;

            fleet.mgr("close-local")?.shutdown();
            fleet.mgr("close-peer")?.propose(sess, 1, vec![user_event(sess, 2, "post-compact")])?;
            let deadline = Instant::now() + HANG;
            loop {
                flushed(fleet.mgr("close-peer")?)?;
                if fleet.store("close-peer")?.kept(sess, 10)?.is_some_and(|s| s.events.iter().any(|e| e.text == "post-compact")) {
                    break;
                }
                anyhow::ensure!(Instant::now() < deadline, "post-compact never committed locally on close-peer");
                thread::sleep(TEST_POLL);
            }
            fleet.mgr("close-peer")?.shutdown();

            {
                let (_, _, _, peer_wal) = fleet.nodes.get("close-peer").context("close-peer missing")?;
                let meta = MetaStore::open(peer_wal.path())?;
                meta.save_checkpoint(gid, sess, &peer_stale)?;
                meta.close();
            }
            {
                let (_, _, _, local_wal) = fleet.nodes.get("close-local").context("close-local missing")?;
                let pending = BTreeMap::from([(sess.to_owned(), 99_999i64)]);
                std::fs::write(local_wal.path().join("pending-closes.json"), serde_json::to_vec(&pending)?)?;
            }

            for node in ["close-peer", "close-local"] {
                let other = if node == "close-peer" { "close-local" } else { "close-peer" };
                let (mgr, db, _, wal_dir) = fleet.nodes.get_mut(node).context("missing node")?;
                *mgr = Manager::open(node, wal_dir.path(), Some(db.clone()))?;
                mgr.register_peers(["close-peer", "close-local"]);
                mgr.mark_peer_v2(other);
                mgr.set_peer_v3(node_id(other), true);
                mgr.set_peer_executor(other, true);
            }

            let deadline = Instant::now() + HANG;
            loop {
                fleet.settle()?;
                let peer_done = fleet.mgr("close-peer")?.status(sess).is_none() && fleet.mgr("close-peer")?.wal_pool.has_terminal(sess);
                let local_done = fleet.mgr("close-local")?.status(sess).is_none() && fleet.mgr("close-local")?.wal_pool.has_terminal(sess);
                if peer_done && local_done {
                    break;
                }
                anyhow::ensure!(
                    fleet.mgr("close-peer")?.status(sess).as_ref().is_none_or(|s| !s.recovering),
                    "2-node close-peer must not wedge in recovering: {:?}",
                    fleet.mgr("close-peer")?.status(sess)
                );
                anyhow::ensure!(
                    Instant::now() < deadline,
                    "2-node KCL1 pending-close retirement stalled: peer={:?} local={:?}",
                    fleet.mgr("close-peer")?.status(sess),
                    fleet.mgr("close-local")?.status(sess)
                );
            }
            let (_, _, _, local_wal) = fleet.nodes.get("close-local").context("close-local missing")?;
            let on_disk: BTreeMap<String, i64> = serde_json::from_slice(&std::fs::read(local_wal.path().join("pending-closes.json"))?)?;
            anyhow::ensure!(!on_disk.contains_key(sess), "learner pending-closes.json must be cleared after 2-node retirement: {on_disk:?}");
        }
        Ok(())
    }

    /// Regression (Blocker #2 / Amphora §7.6): when `SavedConvo.index` is not held by the WAL
    /// (`!holds` in `hyper_durable::replica::repair_at_open`, advancing `view.start` to
    /// `self.applied > C`), lazy reopen MUST NOT eagerly image or reuse older `recovery_image` at
    /// `C < self.applied`; once a newly added learner requests a snapshot, `ConvoMachine::image()`
    /// builds and persists a fresh snapshot at `>= view.start.index` so the learner catches up
    /// cleanly without an infinite `MsgSnapshot` loop.
    #[test]
    fn reopen_repair_at_open_not_holds_builds_fresh_snapshot_for_new_learner() -> anyhow::Result<()> {
        let wal_dir = tempfile::tempdir()?;
        let (_store_dir, store) = crate::convo::store::scratch()?;
        let sess = "sess-repair-at-open-not-holds";
        let gid = group_id(sess);
        let open_row = Row::Session {
            session: sess.into(),
            info: Some(format!(r#"{{"id":"{sess}","target":"agent:node-nh"}}"#)),
            meta: None,
            state: None,
            changes: None,
            epoch: Some(1),
            open: true,
            at: 1_000,
        };

        let mgr = Manager::open("node-nh", wal_dir.path(), Some(store.clone()))?;
        mgr.open_leader(sess, 1, vec![open_row, user_event(sess, 1, "before-repair-at-open")])?;
        flushed(&mgr)?;
        mgr.force_compact(sess, 0)?;
        flushed(&mgr)?;
        let saved_c_bytes = mgr.wal_pool.load_checkpoint_bytes(gid)?;
        let mut saved_future: SavedConvo = serde_json::from_slice(&saved_c_bytes)?;
        let c = saved_future.index;
        let term_c = saved_future.term;
        anyhow::ensure!(c > 0 && saved_future.recovery_image.as_ref().is_some_and(|img| img.index == c));
        mgr.shutdown();

        // Advance `SavedConvo.index` to `C + 2` (past `WAL.last`), keeping `saved_future.projected`
        // matching SQLite's actual projected frontier and `recovery_image = Some(C)` on the SAME
        // Store so `repair_at_open` hits `!holds` and advances `view.start` to `C + 2`.
        let target_index = c.saturating_add(2);
        saved_future.index = target_index;
        saved_future.term = term_c;
        {
            let meta = MetaStore::open(wal_dir.path())?;
            meta.save_checkpoint(gid, sess, &serde_json::to_vec(&saved_future)?)?;
            meta.close();
        }

        let mgr2 = Manager::open("node-nh", wal_dir.path(), Some(store.clone()))?;
        let deadline = Instant::now() + HANG;
        loop {
            flushed(&mgr2)?;
            if let Some(st) = mgr2.status(sess) {
                anyhow::ensure!(!st.recovering, "!holds repair_at_open must not enter recovering: {st:?}");
                if st.is_leader && st.applied >= target_index {
                    break;
                }
            }
            anyhow::ensure!(Instant::now() < deadline, "node-nh failed to lead after !holds reopen: {:?}", mgr2.status(sess));
            thread::sleep(TEST_POLL);
        }
        // Amphora §7.6: idle reopen never eagerly images the state machine; `recovery_image`
        // remains at `C` until a peer actually needs a snapshot.
        let before_learner: SavedConvo = serde_json::from_slice(&mgr2.wal_pool.load_checkpoint_bytes(gid)?)?;
        anyhow::ensure!(
            before_learner.recovery_image.as_ref().is_some_and(|img| img.index == c),
            "lazy reopen must not eagerly rebuild recovery_image before a peer requests one: {before_learner:?}"
        );

        // Add a brand-new learner and prove it catches up cleanly with bounded MsgSnapshot frames
        // (snapshot index >= target_index, never looping on stale C!).
        let learner_wal = tempfile::tempdir()?;
        let (_learner_store_dir, learner_store) = crate::convo::store::scratch()?;
        let learner = Manager::open("late-learner", learner_wal.path(), Some(learner_store.clone()))?;
        mgr2.register_peers(["late-learner"]);
        mgr2.mark_peer_v2("late-learner");
        mgr2.set_peer_v3(node_id("late-learner"), true);
        learner.register_peers(["node-nh"]);
        learner.mark_peer_v2("node-nh");
        learner.set_peer_v3(node_id("node-nh"), true);

        let mut snapshots_sent = 0usize;
        let deadline = Instant::now() + HANG;
        loop {
            mgr2.drive_due();
            learner.drive_due();
            flushed(&mgr2)?;
            flushed(&learner)?;
            while let Ok(msg) = mgr2.outgoing().try_recv() {
                if msg.to_name == "late-learner" {
                    if msg.is_snapshot && msg.snapshot_last {
                        snapshots_sent = snapshots_sent.saturating_add(1);
                        let decoded = Message::decode(&msg.bytes)?;
                        let meta = decoded
                            .snapshot
                            .as_deref()
                            .and_then(|snap| snap.metadata.as_ref())
                            .context("decoded MsgSnapshot missing metadata")?;
                        anyhow::ensure!(
                            meta.index >= target_index,
                            "sent snapshot index ({}) must be >= view.start ({target_index})",
                            meta.index
                        );
                    }
                    let report = msg.is_snapshot && msg.snapshot_last;
                    let session = msg.session.clone();
                    let to = msg.to_name.clone();
                    learner.step_owned("node-nh", &msg.session, msg.bytes)?;
                    if report {
                        mgr2.report_snapshot(&session, &to, true);
                    }
                }
            }
            while let Ok(msg) = learner.outgoing().try_recv() {
                if msg.to_name == "node-nh" {
                    mgr2.step_owned("late-learner", &msg.session, msg.bytes)?;
                }
            }
            anyhow::ensure!(snapshots_sent <= 2, "infinite MsgSnapshot loop detected ({snapshots_sent} snapshots sent)");
            if learner.status(sess).is_some_and(|s| !s.recovering && s.applied >= target_index) {
                break;
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "late-learner never caught up after !holds reopen: {:?}",
                learner.status(sess)
            );
            thread::sleep(TEST_POLL);
        }
        anyhow::ensure!(snapshots_sent >= 1, "late-learner must have received the fresh snapshot");
        let refreshed: SavedConvo = serde_json::from_slice(&mgr2.wal_pool.load_checkpoint_bytes(gid)?)?;
        anyhow::ensure!(
            refreshed.recovery_image.as_ref().is_some_and(|img| img.index >= target_index),
            "lazy image() must have built and persisted a fresh snapshot >= view.start ({target_index}) once late-learner requested it: {refreshed:?}"
        );
        let learner_kept = learner_store.kept(sess, 10)?.context("missing rows on late-learner")?;
        anyhow::ensure!(
            learner_kept.events.iter().any(|e| e.text == "before-repair-at-open"),
            "late-learner must hold committed history: {:?}",
            learner_kept.events
        );
        learner.shutdown();
        mgr2.shutdown();
        Ok(())
    }

    #[test]
    fn register_peers_after_step_keeps_replicate_progress_state() -> anyhow::Result<()> {
        let wal_dir = tempfile::tempdir()?;
        let (_store_dir, store) = crate::convo::store::scratch()?;
        let sess = "sess-register-peers-replicate";
        let open_row = Row::Session {
            session: sess.into(),
            info: Some(format!(r#"{{"id":"{sess}","target":"agent:node-rep"}}"#)),
            meta: None,
            state: None,
            changes: None,
            epoch: Some(1),
            open: true,
            at: 1_000,
        };

        let mgr = Manager::open("node-rep", wal_dir.path(), Some(store.clone()))?;
        mgr.open_leader(sess, 1, vec![open_row])?;
        flushed(&mgr)?;
        mgr.force_compact(sess, 0)?;
        flushed(&mgr)?;
        mgr.register_peers(["caught-up-learner"]);
        mgr.mark_peer_v2("caught-up-learner");
        let deadline = Instant::now() + HANG;
        loop {
            flushed(&mgr)?;
            if mgr.status(sess).is_some_and(|s| s.learners.contains(&node_id("caught-up-learner"))) {
                break;
            }
            anyhow::ensure!(Instant::now() < deadline, "caught-up-learner never added");
            thread::sleep(TEST_POLL);
        }
        mgr.shutdown();

        // Reopen without calling `register_peers(["caught-up-learner"])`. The leader's initial
        // MsgAppend is dropped because the peer isn't in `peers` yet, leaving it in paused Probe.
        let mgr2 = Manager::open("node-rep", wal_dir.path(), Some(store))?;
        let deadline = Instant::now() + HANG;
        let st = loop {
            flushed(&mgr2)?;
            if let Some(st) = mgr2.status(sess)
                && st.is_leader
                && st.owner.as_deref() == Some("node-rep")
            {
                break st;
            }
            anyhow::ensure!(Instant::now() < deadline, "node-rep never led after reopen: {:?}", mgr2.status(sess));
            thread::sleep(TEST_POLL);
        };
        anyhow::ensure!(
            mgr2.peer_progress(sess, "caught-up-learner")? == Some((hyper_raft::progress::ProgressState::Probe, true)),
            "expected paused Probe before peer message arrives: {:?}",
            mgr2.peer_progress(sess, "caught-up-learner")?
        );

        // Deliver a valid `MsgAppendResponse` from `caught-up-learner` via `step_owned`:
        // `step_message` inserts it into `peers` (not `announced`) and Raft transitions it into
        // `ProgressState::Replicate`.
        let mut ack = hyper_raft::proto::message(node_id("node-rep"), MessageType::MsgAppendResponse);
        ack.from = node_id("caught-up-learner");
        ack.term = st.term;
        ack.index = st.applied;
        ack.commit = st.applied;
        mgr2.step_owned("caught-up-learner", sess, ack.encode_to_vec())?;
        flushed(&mgr2)?;
        anyhow::ensure!(
            mgr2.peer_progress(sess, "caught-up-learner")? == Some((hyper_raft::progress::ProgressState::Replicate, false)),
            "expected Replicate after MsgAppendResponse: {:?}",
            mgr2.peer_progress(sess, "caught-up-learner")?
        );

        // Announcing `caught-up-learner` via `register_peers` (`new = true`) must NOT call
        // `report_unreachable` and downgrade `Replicate` back to `Probe`.
        mgr2.register_peers(["caught-up-learner"]);
        flushed(&mgr2)?;
        anyhow::ensure!(
            mgr2.peer_progress(sess, "caught-up-learner")? == Some((hyper_raft::progress::ProgressState::Replicate, false)),
            "register_peers must NOT downgrade Replicate peer to Probe: {:?}",
            mgr2.peer_progress(sess, "caught-up-learner")?
        );
        mgr2.shutdown();
        Ok(())
    }

    #[test]
    fn k3_retry_wait_ns_deterministic_bounded_jitter() {
        let rto = Duration::from_millis(400);
        let shift = 2u32;
        let expected_max = u64::try_from(rto.saturating_mul(1u32 << shift).as_nanos()).unwrap_or(u64::MAX);
        let expected_min = expected_max / 2;
        let mut distinct = BTreeSet::new();
        for g in 1u128..=32 {
            let a = retry_wait_ns(rto, shift, g);
            let b = retry_wait_ns(rto, shift, g);
            assert_eq!(a, b, "retry_wait_ns must be deterministic for identical (rto, shift, gid)");
            assert!(
                a >= expected_min && a <= expected_max,
                "jittered wait {a}ns out of [{expected_min}, {expected_max}]"
            );
            distinct.insert(a);
        }
        assert!(distinct.len() > 16, "distinct group IDs should spread across the jitter range: {}", distinct.len());
    }

    #[test]
    fn k3_convo_raft_settings_forbids_even_quorum_shrink_and_holds_without_deadlocking_enrollment() -> anyhow::Result<()> {
        let s = raft_settings(node_id("qa"), 4)?;
        assert!(s.core.forbid_even_quorum_shrink, "raft_settings must set forbid_even_quorum_shrink = true");

        let mut fleet = Fleet::new_with_policy(&["qa", "qb", "qc"], Policy { auto_failover: true, ..Policy::default() })?;
        let sid = "sess-k3-atomic-swap";
        let st = fleet.open("qa", sid, 1, vec![user_event(sid, 1, "hello")])?;
        anyhow::ensure!(st.owner.as_deref() == Some("qa") && st.voters.len() == 3);
        fleet.settle()?;

        // Withdraw executor capability from voter `qc` when NO 4th replacement exists yet:
        // must hold at 3 voters (NEVER shrinking 3 -> 2!).
        for name in ["qa", "qb", "qc"] {
            fleet.mgr(name)?.set_peer_executor("qc", false);
        }
        fleet.settle()?;
        let held = fleet.mgr("qa")?.status(sid).context("missing qa status")?;
        assert_eq!(held.voters.len(), 3, "must hold at 3 voters when no replacement exists: {:?}", held.voters);
        assert!(held.voters.contains(&node_id("qc")), "qc stays voter until replacement catches up");

        // Now add a 4th node `qd`: holding at 3 MUST fall through (NEVER deadlock Phase 1
        // learner enrollment!), enroll `qd`, let it catch up, and atomically swap 3 -> 3!
        fleet.add_node("qd")?;
        for name in ["qa", "qb", "qc", "qd"] {
            fleet.mgr(name)?.set_peer_executor("qc", false);
        }
        let until = Instant::now() + Duration::from_secs(15);
        loop {
            fleet.settle()?;
            if let Some(st) = fleet.mgr("qa")?.status(sid)
                && st.voters.len() == 3
                && st.voters.contains(&node_id("qa"))
                && st.voters.contains(&node_id("qb"))
                && st.voters.contains(&node_id("qd"))
                && !st.voters.contains(&node_id("qc"))
                && st.learners.contains(&node_id("qc"))
            {
                break;
            }
            if let Some(st) = fleet.mgr("qa")?.status(sid) {
                anyhow::ensure!(st.voters.len() != 2, "must NEVER hit 2-voter cliff during swap: {:?}", st.voters);
            }
            anyhow::ensure!(Instant::now() < until, "atomic 3 -> 3 swap did not complete: qa={:?} qd={:?}", fleet.mgr("qa")?.status(sid), fleet.mgr("qd")?.status(sid));
        }

        // Immediately withdraw `qb` AND add 5th node `qe`: QuorumGuard rate budget (1 eviction /
        // 18s fallback window) initially freezes the 2nd swap (recording `eviction_retry_ns`) while
        // STILL enrolling `qe` as a learner (no deadlock!). Once `Fleet::settle()` advances the
        // simulated test clock past `eviction_retry_ns`, the 2nd atomic `3 -> 3` swap (`qb -> qe`)
        // completes cleanly without ever dropping to 2 voters!
        fleet.add_node("qe")?;
        for name in ["qa", "qb", "qc", "qd", "qe"] {
            fleet.mgr(name)?.set_peer_executor("qc", false);
            fleet.mgr(name)?.set_peer_executor("qb", false);
        }
        // Pump messages WITHOUT advancing timers first: `qe` MUST enroll as a learner even while
        // `QuorumGuard` budget freezes the 2nd swap (`qb` stays voter)!
        let until = Instant::now() + Duration::from_secs(15);
        loop {
            for (from, (mgr, _, _, _)) in &fleet.nodes {
                flushed(mgr)?;
                while let Ok(msg) = mgr.outgoing().try_recv() {
                    if let Some((target, _, _, _)) = fleet.nodes.get(&msg.to_name) {
                        target.step(from, &msg.session, &msg.bytes)?;
                    }
                }
            }
            if let Some(st) = fleet.mgr("qa")?.status(sid)
                && st.learners.contains(&node_id("qe"))
            {
                assert_eq!(st.voters.len(), 3, "voters must stay at 3 while QuorumGuard freezes 2nd swap");
                assert!(st.voters.contains(&node_id("qb")), "qb must stay voter while eviction budget is frozen");
                break;
            }
            anyhow::ensure!(Instant::now() < until, "qe never enrolled while QuorumGuard froze 2nd swap: {:?}", fleet.mgr("qa")?.status(sid));
            thread::sleep(Duration::from_millis(2));
        }
        // Now settle (advancing simulated test clock through `eviction_retry_ns`): the 2nd atomic
        // `3 -> 3` swap completes cleanly (`voters == [qa, qd, qe]`, `learners == [qc, qb]`)!
        let until = Instant::now() + Duration::from_secs(15);
        loop {
            fleet.settle()?;
            if let Some(st) = fleet.mgr("qa")?.status(sid) {
                anyhow::ensure!(st.voters.len() != 2, "must NEVER hit 2-voter cliff during 2nd swap: {:?}", st.voters);
                if st.voters.len() == 3
                    && st.voters.contains(&node_id("qa"))
                    && st.voters.contains(&node_id("qd"))
                    && st.voters.contains(&node_id("qe"))
                    && st.learners.contains(&node_id("qb"))
                    && st.learners.contains(&node_id("qc"))
                {
                    break;
                }
            }
            anyhow::ensure!(Instant::now() < until, "2nd atomic swap after eviction budget expiry did not complete: {:?}", fleet.mgr("qa")?.status(sid));
        }
        Ok(())
    }

    #[test]
    fn k3_convo_raft_quorum_guard_freeze_preserves_budget_on_refused_and_falls_through() -> anyhow::Result<()> {
        #[derive(Default)]
        struct CollectLivenessOut {
            beats: Vec<(u64, Vec<u8>)>,
        }
        impl hyper_liveness::Output for CollectLivenessOut {
            fn heartbeat(&mut self, peer: u64, message: &[u8]) {
                self.beats.push((peer, message.to_vec()));
            }
            fn flush(&mut self) {}
            fn change(&mut self, _change: hyper_liveness::Change) {}
        }

        // Direct unit proof on `reconcile_learners`:
        // 1. When `QuorumGuard` returns `FrozenSystemic`, voter swap is blocked AND falls through
        //    to Phase 1 so `wanted_learners` still enrolls!
        // 2. When `replica.change(...)` is refused (pending uncommitted conf change), `try_evict`
        //    is NOT charged (eviction budget remains intact for the next eligible proposal).
        let dir = tempfile::tempdir()?;
        let meta = Arc::new(MetaStore::open(dir.path())?);
        let wal = crate::convo::wal::ConvoWal::open(dir.path(), crate::convo::wal::WalConfig::default())?;
        let (_store_dir, store) = crate::convo::store::scratch()?;
        let names = Arc::new(parking_lot::RwLock::new(NameAdmission::default()));
        let gid = group_id("sess-qg-unit");
        let init_conf = ConfState { voters: vec![1, 2, 3], learners: vec![4], ..ConfState::default() };
        let machine = ConvoMachine::open_with_required(
            "sess-qg-unit".into(),
            gid,
            meta,
            names,
            false,
            1,
            Some(("n1".into(), init_conf)),
            None,
            true,
            Some(store),
            dir.path().join("state.json"),
            false,
        )?;
        let wal_store = wal.claim(gid)?;
        let depth = wal_store.depth();
        let mut replica = Replica::open(&raft_settings(1, depth)?, wal_store, machine, Bytes::new(u64::MAX))
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let waker = Waker::noop();
        let mut out = Output::default();
        replica.campaign().map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(10) {
            out.clear();
            let now = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
            let _ = replica.drive(now, waker, &mut out).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            for m in out.messages.drain(..) {
                let resp_type = match m.msg_type {
                    MessageType::MsgRequestPreVote => Some(MessageType::MsgRequestPreVoteResponse),
                    MessageType::MsgRequestVote => Some(MessageType::MsgRequestVoteResponse),
                    _ => None,
                };
                if let Some(rt) = resp_type {
                    let mut v = hyper_raft::proto::message(1, rt);
                    v.from = m.to;
                    v.term = m.term;
                    v.reject = false;
                    let _ = replica.step(v);
                }
            }
            if replica.is_leader() && replica.in_flight() == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert!(replica.is_leader(), "replica must elect leader 1");

        // Mark learner 4 caught-up by delivering its MsgAppendResponse for the leader's last index.
        let term = replica.term();
        let last_idx = replica.core().raft.log().last_index().unwrap_or(1);
        let mut ack4 = hyper_raft::proto::message(1, MessageType::MsgAppendResponse);
        ack4.from = 4;
        ack4.term = term;
        ack4.index = last_idx;
        ack4.commit = last_idx;
        replica.step(ack4).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let now = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        out.clear();
        let _ = replica.drive(now, waker, &mut out).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        assert!(replica.caught_up(4), "learner 4 must be caught up");

        let (tx, _rx) = mpsc::channel();
        let mut arenas = ShardArenas::new(tx);
        let handle = arenas.insert("sess-qg-unit".into(), replica)?;
        let replica = arenas.get_mut(handle).context("missing arena replica")?;

        let mut history = hyper_timing::Exposure::new();
        history.on_exposure(Duration::from_secs(3_600));
        let live = crate::liveness::Shared::isolated(1);
        live.initialize_for_test(hyper_liveness::Settings {
            local: 1,
            run: 1,
            max_peers: 16,
            history,
            resolution: Duration::from_nanos(1),
        })?;
        live.with(|l| l.on_durable(hyper_liveness::Write::Log, 1_000, 101_000));
        // Exchange initial heartbeats with peers 2 & 3 so node 1 takes their run 1, then deliver
        // their stop heartbeats so `live.stopped(2)` and `live.stopped(3)` become `true`!
        let mut t = 1_000_000u64;
        for p in [2u64, 3] {
            let mut peer_liveness = hyper_liveness::Liveness::new(hyper_liveness::Settings {
                local: p,
                run: 1,
                max_peers: 8,
                history,
                resolution: Duration::from_nanos(1),
            })?;
            peer_liveness.on_durable(hyper_liveness::Write::Log, 1_000, 101_000);
            peer_liveness.attach(1)?;
            peer_liveness.set_election(1, Duration::from_millis(5))?;
            live.with(|l| {
                let _ = l.attach(p);
                let _ = l.set_election(p, Duration::from_millis(5));
            });
            let mut peer_out = CollectLivenessOut::default();
            for step in 0..40u64 {
                t = peer_liveness.wake().unwrap_or(t + 2_000_000).max(t + 1_000_000);
                peer_liveness.on_durable(hyper_liveness::Write::Log, t, t + 100_000);
                t += 100_000;
                peer_out.beats.clear();
                peer_liveness.poll(t, &mut peer_out);
                peer_liveness.on_durable(hyper_liveness::Write::Liveness, t, t + 100_000);
                peer_liveness.poll(t + 100_000, &mut peer_out);
                t += 200_000;
                live.with(|l| {
                    let mut sink = CollectLivenessOut::default();
                    for (_, msg) in peer_out.beats.drain(..) {
                        let _ = l.on_heartbeat(p, &msg, t, &mut sink);
                    }
                });
                if live.with(|l| l.trust(p).is_some()) == Some(true) || step >= 10 {
                    break;
                }
            }
            peer_liveness.stop(t + 1_000_000, &mut peer_out);
            t += 1_000_000;
            live.with(|l| {
                let mut sink = CollectLivenessOut::default();
                for (_, msg) in peer_out.beats.drain(..) {
                    let _ = l.on_heartbeat(p, &msg, t, &mut sink);
                }
            });
        }
        live.set_test_clock(t);
        assert_eq!(live.with(|l| (l.stopped(2), l.stopped(3))), Some((true, true)));

        let mut sg = SessionGroup {
            handle,
            membership: crate::convo::liveness::Membership::new(live.clone(), gid, None, true),
            indexed_membership: 0,
            local_disk_slow: false,
            handed_over: 0,
            more: false,
            deferred_wake: false,
            before_drive: None,
            process_round: None,
            process_watch: None,
            reaffirm_term: None,
            abandon_term: None,
            cancelled_leadership_transfers: BTreeSet::new(),
            held_owner: None,
            lost_owner: None,
            deadline: None,
            rejected_witnesses: BTreeSet::new(),
            genesis_witnesses: BTreeSet::new(),
            sealing_term: None,
            founding_epoch: None,
            publication_term: None,
            blocked_proof: 0,
            sent_proof: None,
            peer_commit: (0, 0),
            founding_voter_commits: BTreeMap::new(),
            applied_waiters: VecDeque::new(),
            bookkeeping_term: 0,
            v2_suffix: false,
            v3_suffix: false,
            wanted_learners: BTreeSet::from([5u64]),
            removed_members: BTreeSet::new(),
            changing: None,
            quorum_guard: crate::convo::liveness::default_quorum_guard(),
            eviction_retry_ns: None,
            pending_proposals: VecDeque::new(),
            credits: HashMap::new(),
            commit_waiters: HashMap::new(),
            pending_claim: None,
            open_waiters: Vec::new(),
            snapshot_building: false,
            snapshot_pinning: false,
            snapshot_failures: 0,
            snapshot_held: None,
            was_leader: true,
            reopened_at_index: None,
            compact_waiters: Vec::new(),
            needs_restart_campaign: false,
            needs_terminal_campaign: false,
            retire_noticed: None,
            retired_peers: BTreeSet::new(),
            retire_beat_sent: false,
            retire_retry: None,
            retire_probe_attempts: 0,
            pending_close: None,
            close_proposed_term: None,
            close_forward_retry: None,
            close_forward_attempts: 0,
            compacted: 0,
            compacting: false,
            writes_out: 0,
        };
        let peers = BTreeMap::from([(2u64, "n2".into()), (3, "n3".into()), (4, "n4".into()), (5, "n5".into())]);
        let unreachable = BTreeSet::new();
        let forgotten = BTreeSet::new();
        let v2 = BTreeSet::from([2, 3, 4, 5]);
        let v3 = BTreeSet::from([2, 3, 4, 5]);
        let executors = BTreeMap::from([(2, true), (3, false), (4, true), (5, true)]);
        let witness_peers = BTreeSet::new();

        // 1) While systemic suspects freeze the 3 -> 3 swap (voter 3 -> learner 4), `reconcile_learners`
        //    MUST fall through and enroll wanted learner 5 without burning eviction budget!
        let (proposed, _) = reconcile_learners(&mut sg, replica, &peers, &unreachable, &forgotten, &v2, &v3, &executors, &witness_peers, true);
        assert!(proposed, "wanted learner 5 must still be proposed while voter swap is FrozenSystemic");
        assert!(
            matches!(sg.changing.as_ref().map(|c| &c.kind), Some(PendingConf::AddLearners(ids)) if ids == &[5]),
            "in-flight change must be Phase 1 AddLearners([5]), got {:?}",
            sg.changing.as_ref().map(|c| &c.kind)
        );
        assert_eq!(
            sg.quorum_guard.check_eviction(1_000_000_000, 3, 0, 0),
            EvictionDecision::Allow,
            "FrozenSystemic must never burn eviction budget"
        );

        // 2) Clear systemic suspects (fresh liveness with 0 suspects) while leadership transfer
        //    is in progress (`replica.transfer(2)` -> `lead_transferee.is_some()`): `replica.change`
        //    returns `Err(ReplicaError::Refused(_))`, and `try_evict` MUST NOT be charged on the
        //    refused proposal!
        let clean_live = crate::liveness::Shared::isolated(1);
        clean_live.initialize_for_test(hyper_liveness::Settings {
            local: 1,
            run: 1,
            max_peers: 16,
            history: hyper_timing::Exposure::new(),
            resolution: Duration::from_nanos(1),
        })?;
        clean_live.set_test_clock(t + 1_000_000_000);
        sg.membership = crate::convo::liveness::Membership::new(clean_live, gid, None, true);
        sg.changing = None;
        sg.wanted_learners.clear();
        replica.transfer(2).map_err(|e| anyhow::anyhow!("transfer(2): {e:?}"))?;
        let (proposed_refused, _) = reconcile_learners(&mut sg, replica, &peers, &unreachable, &forgotten, &v2, &v3, &executors, &witness_peers, true);
        assert!(!proposed_refused, "replica.change must be refused during active leadership transfer");
        assert_eq!(
            sg.quorum_guard.check_eviction(t + 1_000_000_000, 3, 0, 0),
            EvictionDecision::Allow,
            "refused replica.change must NEVER burn eviction budget"
        );
        drop(arenas);
        wal.shutdown();
        Ok(())
    }

    #[test]
    fn k3_convo_machine_install_configuration_and_witness_reopen_invariants() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let meta = Arc::new(MetaStore::open(dir.path())?);
        let names = Arc::new(parking_lot::RwLock::new(NameAdmission::default()));
        let gid = group_id("sess-witness-machine");
        let state = dir.path().join("state.json");

        // Open stateless witness ConvoMachine with `store: None`.
        let init_conf = ConfState { voters: vec![1, 2, 3], ..ConfState::default() };
        let mut machine = ConvoMachine::open_with_witness(
            "sess-witness-machine".into(),
            gid,
            meta.clone(),
            names.clone(),
            3,
            Some(("n1".into(), init_conf)),
            None,
            state.clone(),
            true,
        )?;
        let at = Point { index: 17, term: 3 };
        let conf = ConfState { voters: vec![1, 2, 3], ..ConfState::default() };
        machine.install_configuration(at, &conf).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        assert!(machine.witness);
        assert_eq!(machine.durable(), at);
        assert_eq!(machine.configuration(), &conf);
        assert!(machine.image(&mut Vec::new()).is_err(), "witness image() must fail cleanly");

        // Reopen as witness with `store: None` succeeds and restores `(at, conf, witness: true)`.
        let reopened = ConvoMachine::open_with_witness(
            "sess-witness-machine".into(),
            gid,
            meta.clone(),
            names.clone(),
            3,
            None,
            None,
            state.clone(),
            true,
        )?;
        assert!(reopened.witness);
        assert_eq!(reopened.durable(), at);
        assert_eq!(reopened.configuration(), &conf);
        drop(reopened);

        // Reopening the same witness checkpoint as NON-witness (`witness: false`) MUST fail closed
        // (cannot silently promote a witness without a full `install`)!
        let (_sdir, store) = crate::convo::store::scratch()?;
        let promoted = ConvoMachine::open_with_witness(
            "sess-witness-machine".into(),
            gid,
            meta,
            names,
            3,
            None,
            Some(store.clone()),
            state,
            false,
        );
        assert!(promoted.is_err(), "non-witness reopen of witness checkpoint must fail closed");

        // Non-executing server voter (`open_for_host(..., executable: false)`) MUST stay non-witness!
        let host_dir = tempfile::tempdir()?;
        let non_exec = Manager::open_with_options(
            "server-non-exec",
            host_dir.path(),
            Some(store),
            SHARD_GROUPS,
            Policy::default(),
            false,
            false,
            false,
            1,
            crate::convo::wal::WalConfig::default(),
        )?;
        assert!(!non_exec.can_execute());
        non_exec.shutdown();
        Ok(())
    }

    #[test]
    fn k3_convo_raft_opt_in_witness_participates_in_quorum_never_leads_and_compacts() -> anyhow::Result<()> {
        let policy = Policy { auto_failover: true, ..Policy::default() };
        let (_sd_a, store_a) = crate::convo::store::scratch()?;
        let (_sd_b, store_b) = crate::convo::store::scratch()?;
        let wd_a = tempfile::tempdir()?;
        let wd_b = tempfile::tempdir()?;
        let wd_w = tempfile::tempdir()?;

        let a = Manager::open_with_policy("wa", wd_a.path(), Some(store_a), policy)?;
        let b = Manager::open_with_policy("wb", wd_b.path(), Some(store_b), policy)?;
        let w = Manager::open_witness_for_test("wc", wd_w.path(), policy)?;
        assert!(!w.can_execute(), "witness must not be executable");

        let all = ["wa", "wb", "wc"];
        for m in [&a, &b, &w] {
            m.register_peers(all);
            for p in all {
                m.mark_peer_v2(p);
                m.set_peer_v3(node_id(p), true);
                m.set_peer_executor(p, p != "wc");
                if p == "wc" {
                    m.set_peer_witness(p, true);
                }
            }
        }
        let nodes: Vec<(&str, Arc<Manager>)> = vec![("wa", a.clone()), ("wb", b.clone()), ("wc", w.clone())];
        let pump = |offline: &[&str]| -> anyhow::Result<()> {
            for _ in 0..8 {
                let mut moved = false;
                for (name, mgr) in &nodes {
                    if offline.contains(name) {
                        while mgr.outgoing().try_recv().is_ok() {}
                        continue;
                    }
                    flushed(mgr)?;
                    while let Ok(out) = mgr.outgoing().try_recv() {
                        if offline.contains(&out.to_name.as_str()) {
                            continue;
                        }
                        if let Some((_, dst)) = nodes.iter().find(|(n, _)| *n == out.to_name) {
                            let _ = dst.step_owned(name, &out.session, out.bytes);
                            moved = true;
                        }
                    }
                }
                for (name, mgr) in &nodes {
                    if !offline.contains(name) {
                        flushed(mgr)?;
                    }
                }
                if !moved {
                    break;
                }
            }
            Ok(())
        };

        // Open session on `wa` while pumping messages so `wb` and witness `wc` join and form 3 voters.
        let sid = "sess-k3-witness";
        let open_res = thread::scope(|scope| {
            let a2 = a.clone();
            let job = scope.spawn(move || a2.open_leader(sid, 1, vec![user_event(sid, 1, "start")]));
            let until = Instant::now() + HANG;
            while !job.is_finished() && Instant::now() < until {
                pump(&[])?;
                thread::sleep(Duration::from_millis(2));
            }
            job.join().map_err(|_| anyhow::anyhow!("open job panicked"))?
        })?;
        assert_eq!(open_res.owner.as_deref(), Some("wa"));
        let until = Instant::now() + HANG;
        loop {
            pump(&[])?;
            if let Some(sa) = a.status(sid)
                && let Some(sw) = w.status(sid)
                && sa.voters.len() == 3
                && sa.voters.contains(&node_id("wc"))
                && sw.witness
                && !sw.is_leader
            {
                break;
            }
            anyhow::ensure!(Instant::now() < until, "witness wc never promoted to 3rd voter: a={:?} w={:?}", a.status(sid), w.status(sid));
            thread::sleep(Duration::from_millis(2));
        }

        // Partition `wb` offline: `wa` + stateless witness `wc` STILL achieve 2-of-3 quorum commit!
        let big = "x".repeat(48 * 1024);
        for seq in 2..=10u64 {
            let text = if seq >= 4 { big.as_str() } else { "quorum-via-witness" };
            let row = user_event(sid, seq, text);
            thread::scope(|scope| {
                let a2 = a.clone();
                let job = scope.spawn(move || a2.propose_sync(sid, 1, vec![row]));
                let until = Instant::now() + HANG;
                while !job.is_finished() && Instant::now() < until {
                    pump(&["wb"])?;
                    thread::sleep(Duration::from_millis(2));
                }
                job.join().map_err(|_| anyhow::anyhow!("propose job panicked"))?
            })?;
        }
        pump(&["wb"])?;
        let sw = w.status(sid).context("missing witness status")?;
        assert!(sw.witness, "wc must report witness = true");
        assert!(!sw.is_leader, "witness must never lead");
        assert!(sw.applied >= 10, "witness must have replicated committed quorum entries: {:?}", sw);

        // Explicit witness compaction (`force_compact` -> `compact_witness_group` ->
        // `replica.compact` -> `install_configuration`) succeeds with NO Store / SQLite snapshot!
        w.force_compact(sid, 0)?;
        flushed(&w)?;
        assert!(w.status(sid).is_some_and(|s| s.witness && !s.is_leader && !s.recovering));

        a.shutdown();
        b.shutdown();
        w.shutdown();
        Ok(())
    }

    #[test]
    fn k3_convo_raft_legacy_wal_open_quarantining_isolates_corrupt_group() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let meta = Arc::new(MetaStore::open(dir.path())?);
        let good_sess = "sess-legacy-healthy";
        let bad_sess = "sess-legacy-corrupt";
        let good_gid = group_id(good_sess);
        let bad_gid = group_id(bad_sess);
        let shard = 0u32;
        let legacy_path = shard_path(dir.path(), shard);

        // Create a real legacy hyper-log shard containing both groups and register them in meta.db.
        {
            let align = Alignment::new(WAL_BLOCK).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            let file = DeviceFile::open(&legacy_path, true, CachingRequest::PreferDirect, align)
                .map_err(|e| anyhow::anyhow!("creating legacy shard: {e:?}"))?;
            let cfg = legacy_wal_config(file.layout_block(), 16)?;
            let log = Log::create(file, cfg, shard_log_id(shard))
                .map_err(|e| anyhow::anyhow!("creating legacy hyper-log: {e:?}"))?;
            let make_entry = |index: u64, data: &[u8]| hyper_raft::proto::Entry {
                entry_type: EntryType::EntryNormal,
                term: 1,
                index,
                data: data.to_vec(),
                context: Vec::new(),
            };
            let good_entries = [make_entry(1, b"healthy-entry-1"), make_entry(2, b"healthy-entry-2")];
            let mut good_store = hyper_durable::GroupStore::claim(&log, good_gid)
                .map_err(|e| anyhow::anyhow!("claiming good group: {e:?}"))?;
            good_store
                .write_now(&hyper_durable::Write {
                    entries: Some(hyper_durable::Entries { first: 1, entries: &good_entries }),
                    hard_state: Some(hyper_raft::proto::HardState { term: 1, vote: 1, commit: 2, held_index: 0, held_term: 0 }),
                    ..Default::default()
                })
                .map_err(|e| anyhow::anyhow!("writing good group: {e:?}"))?;
            drop(good_store);
            let bad_entries = [make_entry(1, b"corrupt-entry-1")];
            let mut bad_store = hyper_durable::GroupStore::claim(&log, bad_gid)
                .map_err(|e| anyhow::anyhow!("claiming bad group: {e:?}"))?;
            bad_store
                .write_now(&hyper_durable::Write {
                    entries: Some(hyper_durable::Entries { first: 1, entries: &bad_entries }),
                    hard_state: Some(hyper_raft::proto::HardState { term: 1, vote: 1, commit: 1, held_index: 0, held_term: 0 }),
                    ..Default::default()
                })
                .map_err(|e| anyhow::anyhow!("writing bad group: {e:?}"))?;
            drop(bad_store);
        }
        meta.record_slot(good_sess, SessionSlot { shard, gid: good_gid })?;
        meta.record_slot(bad_sess, SessionSlot { shard, gid: bad_gid })?;

        // Corrupt ONLY `bad_gid`'s inner `entry_crc` (outer frame CRC valid).
        crate::sync::disk::corrupt_group_inner_crc(&legacy_path, bad_gid)?;

        // Migrate via `migrate_legacy_hyper_logs`: `open_quarantining` must isolate `bad_gid` as
        // `Damaged` (`WalOp::MarkDamaged`) while migrating `good_gid` completely intact!
        let wal = migrate_legacy_hyper_logs(
            dir.path(),
            &[(shard, legacy_path)],
            &crate::convo::wal::WalConfig::default(),
            16,
            &meta,
        )?;
        let good_handle = wal.claim(good_gid)?;
        let good_view = good_handle.view().map_err(|e| anyhow::anyhow!("{e:?}"))?;
        assert_eq!(good_view.last, 2, "healthy legacy group must migrate with all entries intact");
        assert_eq!(good_view.health, hyper_durable::Health::Whole);

        let bad_claim = wal.claim(bad_gid);
        let bad_is_damaged = match bad_claim {
            Err(_) => true,
            Ok(h) => h.view().map_or(true, |v| v.health != hyper_durable::Health::Whole),
        };
        assert!(bad_is_damaged, "corrupt legacy group must be marked Damaged during quarantine migration");
        wal.shutdown();
        Ok(())
    }

    #[test]
    fn k4_fix_convo_raft_changing_fallback_wake_and_pending_conf_defers_without_burning_budget() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let meta = Arc::new(MetaStore::open(dir.path())?);
        let wal = crate::convo::wal::ConvoWal::open(dir.path(), crate::convo::wal::WalConfig::default())?;
        let (_store_dir, store) = crate::convo::store::scratch()?;
        let names = Arc::new(parking_lot::RwLock::new(NameAdmission::default()));
        let gid = group_id("sess-k4-pending-conf");
        let init_conf = ConfState { voters: vec![1, 2, 3], learners: vec![4], ..ConfState::default() };
        let machine = ConvoMachine::open_with_required(
            "sess-k4-pending-conf".into(),
            gid,
            meta,
            names,
            false,
            1,
            Some(("n1".into(), init_conf)),
            None,
            true,
            Some(store),
            dir.path().join("state.json"),
            false,
        )?;
        let wal_store = wal.claim(gid)?;
        let depth = wal_store.depth();
        let mut replica = Replica::open(&raft_settings(1, depth)?, wal_store, machine, Bytes::new(u64::MAX))
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let waker = Waker::noop();
        let mut out = Output::default();
        replica.campaign().map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(10) {
            out.clear();
            let now = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
            let _ = replica.drive(now, waker, &mut out).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            for m in out.messages.drain(..) {
                let resp_type = match m.msg_type {
                    MessageType::MsgRequestPreVote => Some(MessageType::MsgRequestPreVoteResponse),
                    MessageType::MsgRequestVote => Some(MessageType::MsgRequestVoteResponse),
                    _ => None,
                };
                if let Some(rt) = resp_type {
                    let mut v = hyper_raft::proto::message(1, rt);
                    v.from = m.to;
                    v.term = m.term;
                    v.reject = false;
                    let _ = replica.step(v);
                }
            }
            if replica.is_leader() && replica.in_flight() == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert!(replica.is_leader(), "replica must elect leader 1");

        // Mark learner 4 caught up so demote_plan would trigger SwapVoter + try_evict if not deferred.
        let term = replica.term();
        let last_idx = replica.core().raft.log().last_index().unwrap_or(1);
        let mut ack4 = hyper_raft::proto::message(1, MessageType::MsgAppendResponse);
        ack4.from = 4;
        ack4.term = term;
        ack4.index = last_idx;
        ack4.commit = last_idx;
        replica.step(ack4).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let now = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        out.clear();
        let _ = replica.drive(now, waker, &mut out).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        assert!(replica.caught_up(4));

        let (tx, _rx) = mpsc::channel();
        let mut arenas = ShardArenas::new(tx);
        let handle = arenas.insert("sess-k4-pending-conf".into(), replica)?;
        let replica = arenas.get_mut(handle).context("missing arena replica")?;

        let live = crate::liveness::Shared::isolated(1);
        live.initialize_for_test(hyper_liveness::Settings {
            local: 1,
            run: 1,
            max_peers: 16,
            history: hyper_timing::Exposure::new(),
            resolution: Duration::from_nanos(1),
        })?;
        live.set_test_clock(1_000_000_000);
        let mut sg = SessionGroup {
            handle,
            membership: crate::convo::liveness::Membership::new(live, gid, None, true),
            indexed_membership: 0,
            local_disk_slow: false,
            handed_over: 0,
            more: false,
            deferred_wake: false,
            before_drive: None,
            process_round: None,
            process_watch: None,
            reaffirm_term: None,
            abandon_term: None,
            cancelled_leadership_transfers: BTreeSet::new(),
            held_owner: None,
            lost_owner: None,
            deadline: None,
            rejected_witnesses: BTreeSet::new(),
            genesis_witnesses: BTreeSet::new(),
            sealing_term: None,
            founding_epoch: None,
            publication_term: None,
            blocked_proof: 0,
            sent_proof: None,
            peer_commit: (0, 0),
            founding_voter_commits: BTreeMap::new(),
            applied_waiters: VecDeque::new(),
            bookkeeping_term: 0,
            v2_suffix: false,
            v3_suffix: false,
            wanted_learners: BTreeSet::new(),
            removed_members: BTreeSet::new(),
            changing: None,
            quorum_guard: crate::convo::liveness::default_quorum_guard(),
            eviction_retry_ns: None,
            pending_proposals: VecDeque::new(),
            credits: HashMap::new(),
            commit_waiters: HashMap::new(),
            pending_claim: None,
            open_waiters: Vec::new(),
            snapshot_building: false,
            snapshot_pinning: false,
            snapshot_failures: 0,
            snapshot_held: None,
            was_leader: true,
            reopened_at_index: None,
            compact_waiters: Vec::new(),
            needs_restart_campaign: false,
            needs_terminal_campaign: false,
            retire_noticed: None,
            retired_peers: BTreeSet::new(),
            retire_beat_sent: false,
            retire_retry: None,
            retire_probe_attempts: 0,
            pending_close: None,
            close_proposed_term: None,
            close_forward_retry: None,
            close_forward_attempts: 0,
            compacted: 0,
            compacting: false,
            writes_out: 0,
        };
        let peers = BTreeMap::from([(2u64, "n2".into()), (3, "n3".into()), (4, "n4".into()), (5, "n5".into())]);
        let unreachable = BTreeSet::new();
        let forgotten = BTreeSet::new();
        let v2 = BTreeSet::from([2, 3, 4, 5]);
        let v3 = BTreeSet::from([2, 3, 4, 5]);
        // Keep executors all true first while checking `changing` expiry without triggering SwapVoter.
        let all_executors = BTreeMap::from([(2, true), (3, true), (4, true), (5, true)]);
        let witness_peers = BTreeSet::new();

        // (a) With `election() == None`, `changing` schedules a bounded wake deadline via
        //     `FALLBACK_ELECTION_SPAN` AND expires cleanly once elapsed!
        assert!(sg.membership.election().is_none());
        let armed_at = Instant::now();
        sg.changing = Some(InFlightChange {
            kind: PendingConf::AddLearners(vec![99]),
            started_at: armed_at,
        });
        assert_eq!(
            changing_wake_deadline(sg.changing.as_ref(), sg.membership.election()),
            armed_at.checked_add(crate::convo::liveness::FALLBACK_ELECTION_SPAN)
        );
        let (proposed_armed, _) = reconcile_learners(&mut sg, replica, &peers, &unreachable, &forgotten, &v2, &v3, &all_executors, &witness_peers, true);
        assert!(!proposed_armed);
        assert!(sg.changing.is_some(), "unexpired changing must stay armed");

        let expired_at = Instant::now()
            .checked_sub(crate::convo::liveness::FALLBACK_ELECTION_SPAN + Duration::from_millis(50))
            .context("Instant subtraction")?;
        sg.changing = Some(InFlightChange {
            kind: PendingConf::AddLearners(vec![99]),
            started_at: expired_at,
        });
        let (proposed_expired, _) = reconcile_learners(&mut sg, replica, &peers, &unreachable, &forgotten, &v2, &v3, &all_executors, &witness_peers, true);
        assert!(!proposed_expired);
        assert!(
            sg.changing.is_none(),
            "changing MUST expire under FALLBACK_ELECTION_SPAN when election() == None"
        );

        // (b) When `has_pending_conf()` is true (uncommitted ConfChange in WAL), `reconcile_learners`
        //     MUST defer proposals without silently appending a no-op Entry or burning QuorumGuard budget!
        replica
            .change(Vec::new(), &conf_change(5, ConfChangeType::AddLearnerNode))
            .map_err(|e| anyhow::anyhow!("propose learner 5: {e:?}"))?;
        let mut out = Output::default();
        let _ = replica
            .drive(2_000_000_000, waker, &mut out)
            .map_err(|e| anyhow::anyhow!("drive pending conf: {e:?}"))?;
        assert!(replica.core().raft.has_pending_conf(), "expected uncommitted pending conf in WAL");
        let last_before = replica.core().raft.log().last_index().unwrap_or(0);

        // Mark voter 3 non-executable so reconcile_learners would otherwise run SwapVoter + try_evict!
        let demote_executors = BTreeMap::from([(2, true), (3, false), (4, true), (5, true)]);
        let (proposed_deferred, _) = reconcile_learners(&mut sg, replica, &peers, &unreachable, &forgotten, &v2, &v3, &demote_executors, &witness_peers, true);
        assert!(!proposed_deferred, "has_pending_conf() must defer ConfChangeV2 proposal");
        assert!(sg.changing.is_none());
        assert_eq!(
            replica.core().raft.log().last_index().unwrap_or(0),
            last_before,
            "has_pending_conf() must NEVER silently append a blank Entry"
        );
        assert_eq!(
            sg.quorum_guard.check_eviction(1_000_000_000, 3, 0, 0),
            EvictionDecision::Allow,
            "has_pending_conf() must NEVER burn QuorumGuard eviction budget"
        );

        drop(arenas);
        wal.shutdown();
        Ok(())
    }

    fn open_test_shard_owner_with_session(
        dir: &Path,
        session: &str,
        voters: Vec<u64>,
        learners: Vec<u64>,
    ) -> anyhow::Result<(ShardOwner, tempfile::TempDir)> {
        let meta = Arc::new(MetaStore::open(dir)?);
        let (store_dir, store) = crate::convo::store::scratch()?;
        let (wal_pool, persisted_slots) =
            WalPool::open(dir.to_path_buf(), crate::convo::wal::WalConfig::default(), SHARD_GROUPS)?;
        let snapshot_budget = Arc::new(SnapshotBudget::new());
        let names = Arc::new(parking_lot::RwLock::new(NameAdmission::default()));
        let live = crate::liveness::Shared::isolated(1);
        live.set_test_clock(1_000_000_000);
        let (out_tx, _out_rx) =
            crate::memory::queue::bounded(&crate::memory::owners::CHANNELS, crate::memory::room::share());
        let (failover_tx, _failover_rx) = crate::memory::queue::unbounded(&crate::memory::owners::CHANNELS);
        let admission = Arc::new(Mutex::new(AdmissionState::default()));
        let shared = Arc::new(Mutex::new(Shared {
            store: Some(store.clone()),
            v3_peers: BTreeSet::from([1]),
            ..Shared::default()
        }));
        let (tx, _rx) = mpsc::channel();
        let mut owner = ShardOwner::open(
            0,
            1,
            persisted_slots.into_iter().collect(),
            wal_pool,
            snapshot_budget,
            names.clone(),
            live,
            "n1".into(),
            1,
            true,
            false,
            Some(store.clone()),
            out_tx,
            failover_tx,
            admission,
            shared,
            tx.clone(),
            vec![tx],
        )?;
        owner.peers = BTreeMap::from([(1, "n1".into()), (2, "n2".into()), (3, "n3".into()), (4, "n4".into()), (5, "n5".into())]);
        owner.executors = BTreeMap::from([(1, true), (2, true), (3, true), (4, true), (5, true)]);
        owner.v2_peers = BTreeSet::from([1, 2, 3, 4, 5]);
        owner.v3_peers = BTreeSet::from([1, 2, 3, 4, 5]);

        let gid = group_id(session);
        let init_conf = ConfState { voters, learners, ..ConfState::default() };
        let mut machine = ConvoMachine::open_with_required(
            session.to_owned(),
            gid,
            owner.wal_pool.meta(),
            names,
            false,
            1,
            Some(("n1".into(), init_conf)),
            None,
            true,
            Some(store),
            owner.state_path(gid),
            false,
        )?;
        machine.founded = true;
        machine.leader_name = "n1".into();
        machine.founding_index = Some(1);
        machine.founding_barrier = FoundingBarrier::Local;
        machine.policy = Some(Policy { auto_failover: false, faults: None });
        let _ = meta;

        let wal_store = owner.wal_pool.wal.claim(gid)?;
        let depth = wal_store.depth();
        let mut replica = Replica::open(
            &raft_settings(1, depth)?,
            wal_store,
            machine,
            Bytes::new(u64::MAX),
        )
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let waker = Waker::noop();
        let mut out = Output::default();
        replica.campaign().map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(10) {
            out.clear();
            let now = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
            let _ = replica.drive(now, waker, &mut out).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            for m in out.messages.drain(..) {
                let resp_type = match m.msg_type {
                    MessageType::MsgRequestPreVote => Some(MessageType::MsgRequestPreVoteResponse),
                    MessageType::MsgRequestVote => Some(MessageType::MsgRequestVoteResponse),
                    _ => None,
                };
                if let Some(rt) = resp_type {
                    let mut v = hyper_raft::proto::message(1, rt);
                    v.from = m.to;
                    v.term = m.term;
                    v.reject = false;
                    let _ = replica.step(v);
                }
            }
            if replica.is_leader() && replica.in_flight() == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        anyhow::ensure!(replica.is_leader(), "test replica must elect leader 1");
        let term = replica.term();
        replica.machine_mut().owner_term = term;

        let handle = owner.arenas.insert(session.to_owned(), replica)?;
        let sg = SessionGroup {
            handle,
            membership: crate::convo::liveness::Membership::new(owner.liveness.clone(), gid, None, true),
            indexed_membership: 0,
            local_disk_slow: false,
            handed_over: 0,
            more: false,
            deferred_wake: false,
            before_drive: None,
            process_round: None,
            process_watch: None,
            reaffirm_term: None,
            abandon_term: None,
            cancelled_leadership_transfers: BTreeSet::new(),
            held_owner: Some(1),
            lost_owner: None,
            deadline: None,
            rejected_witnesses: BTreeSet::new(),
            genesis_witnesses: BTreeSet::new(),
            sealing_term: Some(term),
            founding_epoch: None,
            publication_term: None,
            blocked_proof: 0,
            sent_proof: None,
            peer_commit: (0, 0),
            founding_voter_commits: BTreeMap::new(),
            applied_waiters: VecDeque::new(),
            bookkeeping_term: term,
            v2_suffix: false,
            v3_suffix: false,
            wanted_learners: BTreeSet::new(),
            removed_members: BTreeSet::new(),
            changing: None,
            quorum_guard: crate::convo::liveness::default_quorum_guard(),
            eviction_retry_ns: None,
            pending_proposals: VecDeque::new(),
            credits: HashMap::new(),
            commit_waiters: HashMap::new(),
            pending_claim: None,
            open_waiters: Vec::new(),
            snapshot_building: false,
            snapshot_pinning: false,
            snapshot_failures: 0,
            snapshot_held: None,
            was_leader: true,
            reopened_at_index: None,
            compact_waiters: Vec::new(),
            needs_restart_campaign: false,
            needs_terminal_campaign: false,
            retire_noticed: None,
            retired_peers: BTreeSet::new(),
            retire_beat_sent: false,
            retire_retry: None,
            retire_probe_attempts: 0,
            pending_close: None,
            close_proposed_term: None,
            close_forward_retry: None,
            close_forward_attempts: 0,
            compacted: 0,
            compacting: false,
            writes_out: 0,
        };
        owner.groups.insert(session.to_owned(), sg);
        owner.link_group(session, true)?;
        Ok((owner, store_dir))
    }

    #[test]
    fn k4_fix_convo_raft_next_group_wake_clamps_expired_changing_and_phase4_clears_on_stepdown() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let session = "sess-k4-wake-clamp";
        let (mut owner, _store_dir) = open_test_shard_owner_with_session(dir.path(), session, vec![1, 2, 3], Vec::new())?;

        // (a) On a live leader (`fenced().is_none() && is_leader()`), an already-expired
        //     `sg.changing` deadline MUST clamp to `now` instead of being dropped to `None`.
        let expired_at = Instant::now()
            .checked_sub(crate::convo::liveness::FALLBACK_ELECTION_SPAN + Duration::from_millis(50))
            .context("Instant subtraction")?;
        {
            let sg = owner.groups.get_mut(session).context("missing group")?;
            let replica = owner.arenas.get(sg.handle).context("missing replica")?;
            anyhow::ensure!(replica.is_leader() && replica.fenced().is_none());
            anyhow::ensure!(replica.deadline().is_none(), "untimed liveness should yield None replica deadline");
            sg.changing = Some(InFlightChange {
                kind: PendingConf::AddLearners(vec![99]),
                started_at: expired_at,
            });
        }
        let before = Instant::now();
        owner.next_group_wake(session);
        let after = Instant::now();
        let clamped = owner
            .groups
            .get(session)
            .and_then(|g| g.deadline)
            .context("expired changing deadline on live leader must clamp to Some(now), not None")?;
        assert!(clamped >= before && clamped <= after, "deadline must clamp to now: before={before:?} clamped={clamped:?} after={after:?}");
        assert!(owner.deadlines.contains(&(clamped, session.to_owned())));

        // (b) When NOT leader (`!replica.is_leader()`), `next_group_wake` MUST drop `sg.changing`
        //     to `None` instead of scheduling a wake.
        {
            let sg = owner.groups.get_mut(session).context("missing group")?;
            let replica = owner.arenas.get_mut(sg.handle).context("missing replica")?;
            let term = replica.term();
            let mut hb = hyper_raft::proto::message(1, MessageType::MsgHeartbeat);
            hb.from = 2;
            hb.term = term + 1;
            replica.step(hb).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            let mut out = Output::default();
            let _ = replica.drive(2_000_000_000, Waker::noop(), &mut out).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            anyhow::ensure!(!replica.is_leader(), "replica must step down on higher-term heartbeat");
            sg.changing = Some(InFlightChange {
                kind: PendingConf::AddLearners(vec![99]),
                started_at: expired_at,
            });
        }
        owner.next_group_wake(session);
        assert!(
            owner.groups.get(session).and_then(|g| g.deadline).is_none(),
            "next_group_wake MUST return None when !replica.is_leader() even with expired changing"
        );

        // (c) `drive_all` Phase 4 clears `sg.changing = None` whenever `!replica.is_leader()`,
        //     even if `sg.was_leader` is already false so Phase 2 step-down did not clear it.
        {
            let sg = owner.groups.get_mut(session).context("missing group")?;
            sg.was_leader = false;
            sg.changing = Some(InFlightChange {
                kind: PendingConf::AddLearners(vec![99]),
                started_at: Instant::now(),
            });
        }
        owner.scheduled.insert(session.to_owned());
        owner.drive_all();
        assert!(
            owner.groups.get(session).is_some_and(|g| g.changing.is_none()),
            "drive_all Phase 4 MUST clear sg.changing when !replica.is_leader()"
        );
        owner.wal_pool.close_all();

        // (d) When FENCED (`replica.fenced().is_some()`, even while `replica.is_leader()` is true),
        //     `next_group_wake` MUST return `None`.
        let dir2 = tempfile::tempdir()?;
        let session2 = "sess-k4-wake-fenced";
        let (mut owner2, _store_dir2) = open_test_shard_owner_with_session(dir2.path(), session2, vec![1], Vec::new())?;
        {
            let sg = owner2.groups.get_mut(session2).context("missing group2")?;
            let replica = owner2.arenas.get_mut(sg.handle).context("missing replica2")?;
            // Propose & commit one entry so `applied > durable`, then inject a persist fault on compact -> Fenced!
            replica.propose(Vec::new(), Vec::new()).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            let mut out = Output::default();
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(5) {
                out.clear();
                let now = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
                let _ = replica.drive(now, Waker::noop(), &mut out).map_err(|e| anyhow::anyhow!("{e:?}"))?;
                if replica.applied().index > replica.machine().durable().index && replica.in_flight() == 0 {
                    break;
                }
                thread::sleep(Duration::from_millis(2));
            }
            anyhow::ensure!(replica.applied().index > replica.machine().durable().index);
            replica.machine().fail_next_persist.store(true, Ordering::Release);
            let compact_res = replica.compact(0, 1_000_000_000, Waker::noop());
            anyhow::ensure!(compact_res.is_err(), "compact with fail_next_persist must fence replica");
            anyhow::ensure!(replica.fenced().is_some() && replica.is_leader(), "replica must be fenced while still marked leader");
            sg.changing = Some(InFlightChange {
                kind: PendingConf::AddLearners(vec![99]),
                started_at: expired_at,
            });
        }
        owner2.next_group_wake(session2);
        assert!(
            owner2.groups.get(session2).and_then(|g| g.deadline).is_none(),
            "next_group_wake MUST return None when replica is fenced"
        );
        owner2.wal_pool.close_all();
        Ok(())
    }

    #[test]
    fn k4_fix_convo_raft_transfer_promotion_defers_on_pending_conf_and_joint_conf() -> anyhow::Result<()> {
        let n4 = node_id("n4");
        let setup_n4 = |owner: &mut ShardOwner| {
            owner.peers.insert(n4, "n4".into());
            owner.executors.insert(n4, true);
            owner.v2_peers.insert(n4);
            owner.v3_peers.insert(n4);
        };

        // Case 1: `has_pending_conf()` defers transfer promotion without appending a blank Entry or arming `sg.changing`.
        let dir1 = tempfile::tempdir()?;
        let session1 = "sess-k4-xfer-pending";
        let (mut owner1, _store_dir1) = open_test_shard_owner_with_session(dir1.path(), session1, vec![1, 2, 3], vec![n4])?;
        setup_n4(&mut owner1);
        {
            let sg = owner1.groups.get_mut(session1).context("missing group1")?;
            anyhow::ensure!(!sg.membership.has_detector() || sg.membership.can_receive_lead(n4));
            let replica = owner1.arenas.get_mut(sg.handle).context("missing replica1")?;
            let term = replica.term();
            let last_idx = replica.core().raft.log().last_index().unwrap_or(1);
            // Mark learner n4 caught up so transfer promotion would fire if not deferred.
            let mut ack4 = hyper_raft::proto::message(1, MessageType::MsgAppendResponse);
            ack4.from = n4;
            ack4.term = term;
            ack4.index = last_idx;
            ack4.commit = last_idx;
            replica.step(ack4).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            // Propose an uncommitted learner add for node 5 so `has_pending_conf() == true`.
            replica.change(Vec::new(), &conf_change(5, ConfChangeType::AddLearnerNode)).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            let mut out = Output::default();
            let wait_start = Instant::now();
            while wait_start.elapsed() < Duration::from_secs(5) {
                out.clear();
                let _ = replica.drive(2_000_000_000, Waker::noop(), &mut out).map_err(|e| anyhow::anyhow!("{e:?}"))?;
                if replica.in_flight() == 0 && replica.core().raft.has_pending_conf() {
                    break;
                }
                thread::sleep(Duration::from_millis(2));
            }
            anyhow::ensure!(replica.caught_up(n4));
            anyhow::ensure!(replica.core().raft.has_pending_conf(), "expected pending conf in WAL");
            anyhow::ensure!(replica.configuration().learners.contains(&n4));

            let epoch = replica.machine().epoch;
            replica.machine_mut().native_move = Some(MoveIntent {
                leadership_only: true,
                cancel: false,
                ready: false,
                epoch,
                target: "n4".into(),
                digest: String::new(),
            });
        }
        owner1.transfers.insert(session1.to_owned(), (n4, None));
        let last_before_1 = {
            let sg = owner1.groups.get(session1).context("missing group1")?;
            owner1.arenas.get(sg.handle).context("missing replica1")?.core().raft.log().last_index().unwrap_or(0)
        };
        owner1.scheduled.insert(session1.to_owned());
        owner1.drive_all();
        {
            let sg = owner1.groups.get(session1).context("missing group1")?;
            let replica = owner1.arenas.get(sg.handle).context("missing replica1")?;
            assert!(sg.changing.is_none(), "transfer promotion MUST defer without arming sg.changing when has_pending_conf()");
            assert_eq!(
                replica.core().raft.log().last_index().unwrap_or(0),
                last_before_1,
                "transfer promotion MUST NOT append a blank Entry::default() when has_pending_conf()"
            );
        }
        owner1.wal_pool.close_all();

        // Case 2: Non-empty `voters_outgoing` (even with `has_pending_conf() == false`) defers transfer promotion cleanly.
        let dir2 = tempfile::tempdir()?;
        let session2 = "sess-k4-xfer-joint";
        let (mut owner2, _store_dir2) = open_test_shard_owner_with_session(dir2.path(), session2, vec![1, 2, 3], vec![n4, 5])?;
        setup_n4(&mut owner2);
        {
            let sg = owner2.groups.get_mut(session2).context("missing group2")?;
            anyhow::ensure!(!sg.membership.has_detector() || sg.membership.can_receive_lead(n4));
            let replica = owner2.arenas.get_mut(sg.handle).context("missing replica2")?;
            // Enter explicit joint consensus (`voters_outgoing = [1, 2, 3]`, `voters = [1, 2, 3, 5]`) leaving n4 as learner.
            let joint = ConfChangeV2 {
                transition: ConfChangeTransition::Explicit,
                changes: vec![ConfChangeSingle { change_type: ConfChangeType::AddNode, node_id: 5 }],
                context: Vec::new(),
            };
            replica.change(Vec::new(), &joint).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            let mut out = Output::default();
            let wait1 = Instant::now();
            while wait1.elapsed() < Duration::from_secs(5) {
                out.clear();
                let _ = replica.drive(2_000_000_000, Waker::noop(), &mut out).map_err(|e| anyhow::anyhow!("{e:?}"))?;
                if replica.in_flight() == 0 {
                    break;
                }
                thread::sleep(Duration::from_millis(2));
            }
            let term = replica.term();
            let joint_idx = replica.core().raft.log().last_index().unwrap_or(0);
            for peer in [2u64, n4, 5] {
                let mut ack = hyper_raft::proto::message(1, MessageType::MsgAppendResponse);
                ack.from = peer;
                ack.term = term;
                ack.index = joint_idx;
                ack.commit = joint_idx;
                replica.step(ack).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            }
            let wait2 = Instant::now();
            while wait2.elapsed() < Duration::from_secs(5) {
                out.clear();
                let _ = replica.drive(2_005_000_000, Waker::noop(), &mut out).map_err(|e| anyhow::anyhow!("{e:?}"))?;
                if replica.in_flight() == 0 && !replica.configuration().voters_outgoing.is_empty() {
                    break;
                }
                thread::sleep(Duration::from_millis(2));
            }
            anyhow::ensure!(!replica.configuration().voters_outgoing.is_empty(), "must be in joint configuration");
            anyhow::ensure!(!replica.core().raft.has_pending_conf(), "Explicit joint transition has no pending conf");
            anyhow::ensure!(replica.configuration().learners.contains(&n4));
            anyhow::ensure!(replica.caught_up(n4));

            let epoch = replica.machine().epoch;
            replica.machine_mut().native_move = Some(MoveIntent {
                leadership_only: true,
                cancel: false,
                ready: false,
                epoch,
                target: "n4".into(),
                digest: String::new(),
            });
        }
        owner2.transfers.insert(session2.to_owned(), (n4, None));
        let last_before_2 = {
            let sg = owner2.groups.get(session2).context("missing group2")?;
            owner2.arenas.get(sg.handle).context("missing replica2")?.core().raft.log().last_index().unwrap_or(0)
        };
        owner2.scheduled.insert(session2.to_owned());
        owner2.drive_all();
        {
            let sg = owner2.groups.get(session2).context("missing group2")?;
            let replica = owner2.arenas.get(sg.handle).context("missing replica2")?;
            assert!(sg.changing.is_none(), "transfer promotion MUST defer without arming sg.changing when voters_outgoing is non-empty");
            assert_eq!(
                replica.core().raft.log().last_index().unwrap_or(0),
                last_before_2,
                "transfer promotion MUST NOT append an entry while voters_outgoing is non-empty"
            );
        }
        owner2.wal_pool.close_all();

        // Case 3 (positive sanity control): when `!has_pending_conf()` and `voters_outgoing.is_empty()`,
        // the exact same transfer setup DOES propose `AddNode(n4)` and arm `sg.changing = PromoteVoters([n4])`.
        let dir3 = tempfile::tempdir()?;
        let session3 = "sess-k4-xfer-promote-ok";
        let (mut owner3, _store_dir3) = open_test_shard_owner_with_session(dir3.path(), session3, vec![1, 2, 3], vec![n4])?;
        setup_n4(&mut owner3);
        {
            let sg = owner3.groups.get_mut(session3).context("missing group3")?;
            anyhow::ensure!(!sg.membership.has_detector() || sg.membership.can_receive_lead(n4));
            let replica = owner3.arenas.get_mut(sg.handle).context("missing replica3")?;
            let term = replica.term();
            let last_idx = replica.core().raft.log().last_index().unwrap_or(1);
            let mut ack4 = hyper_raft::proto::message(1, MessageType::MsgAppendResponse);
            ack4.from = n4;
            ack4.term = term;
            ack4.index = last_idx;
            ack4.commit = last_idx;
            replica.step(ack4).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            let mut out = Output::default();
            let _ = replica.drive(2_000_000_000, Waker::noop(), &mut out).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            anyhow::ensure!(replica.caught_up(n4));
            let epoch = replica.machine().epoch;
            replica.machine_mut().native_move = Some(MoveIntent {
                leadership_only: true,
                cancel: false,
                ready: false,
                epoch,
                target: "n4".into(),
                digest: String::new(),
            });
        }
        owner3.transfers.insert(session3.to_owned(), (n4, None));
        owner3.scheduled.insert(session3.to_owned());
        owner3.drive_all();
        {
            let sg = owner3.groups.get(session3).context("missing group3")?;
            assert!(
                matches!(sg.changing.as_ref().map(|c| &c.kind), Some(PendingConf::PromoteVoters(ids)) if ids == &[n4]),
                "eligible transfer promotion must arm PromoteVoters([n4]) when clear, got {:?}",
                sg.changing.as_ref().map(|c| &c.kind)
            );
        }
        owner3.wal_pool.close_all();
        Ok(())
    }
}
