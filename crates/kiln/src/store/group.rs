//! The cluster group (docs/p2p.md, P1): kiln.db's writes go through one hyper-raft group, with the
//! store as its state machine. On the server alone it's a group of one voter, which commits alone;
//! runners join it as learners, then voters, in the phases after.
//!
//! A write runs in its turn on the store's connection, in a savepoint of its own inside the
//! transaction of the group of writes committed with it (goal 5, plan 01a1a59c2aae), while the rows
//! it touches are noted ([`super::capture`]). When it's done, its net change is read and numbered
//! (`seq`, in [`STATE`]); the group commits with its last write's number, and then each change is
//! proposed to the group as an entry, in turn: the log takes them right after, written alongside
//! what other writes sent meanwhile, one flush for all of them. So a write's caller gets its answer
//! once its group commits, and is as durable as before the group (kiln.db commits without waiting
//! for the disk, as it always has).
//!
//! - **A restart replays** the log's entries kiln.db doesn't hold (a write whose commit the disk
//!   lost while the log's flush kept it): an entry applies when its `seq` is past kiln.db's, and is
//!   skipped otherwise (this node made it, so it's there). An entry's rows are written whole by key,
//!   so applying one twice leaves what applying it once does.
//! - **The other way** (kiln.db holds writes the log didn't take, a stop before they reached it),
//!   kiln.db is whole and the log goes on from it; a learner (P2) takes a copy of the database.
//! - **Seeded from today's store:** on first start the database as it is is the group's state at
//!   index 0, write 0.
//! - **Images (snapshots):** the log compacts behind what's applied and durable; on one node the
//!   image is kiln.db itself, so the machine's image is only where it stands.
//! - Writes forwarded by learners (P2), and a group with voters (P3), answer once committed.
//!
//! **Learners (P2).** A runner holds a replica: a copy of kiln.db, fetched from the server over
//! HTTP ([`Fetch`]) and made at a point the group had applied, then the log's entries past it. Any
//! copy made later stands in for that point: an entry its `seq` holds already is skipped, as a
//! restart skips them. So a learner the log has moved past (its entries compacted) installs a
//! fresh copy, and the image the group sends it is only where it stands. The server adds each
//! runner as a learner ([`Group::learners`]), one change at a time, and the group's messages to
//! and from the runners go through [`Group::outgoing`] and [`Group::step`].
//!
//! **Custody (docs/ci.md W27-R08).** Each member keeps a leaf of every entry it applies, the SHA-256
//! of the entry as it came ([`Leaves`]): the same on the server and on a learner for the same entry,
//! and different for one changed on its way. A checkpoint of the log is the SHA-256 of a stretch of
//! them ([`Group::digest`]), which the server hands on and a learner receives
//! (`crate::custody::cluster`); one that doesn't match has the learner copy the database again
//! ([`Group::copy_again`]).

use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::task::{Wake, Waker};
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use hyper_block::buf::Alignment;
use hyper_block::file::{CachingRequest, DeviceFile};
use hyper_durable::{
    Bytes, EvictionDecision, Fatal, GroupStore, LogStore as _, OpenError, Output, Point,
    QuorumGuard, Replica, Settings, ShrinkDecision, StateMachine,
};
use hyper_log::{Config as LogConfig, Facts, Log};
use hyper_raft::proto::{
    ConfChangeSingle, ConfChangeTransition, ConfChangeType, ConfChangeV2, ConfState, Message,
    MessageType,
};
use hyper_raft::wire::Record as _;
use hyper_raft::{Config, Elections, FlappingDetector, Limits, Stated};
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension as _};
use serde::{Deserialize, Serialize};
use sha2::Digest as _;

use super::capture::{self, Change, Row, TableInfo};
use crate::sync::group::Conf;

/// The table that says where kiln.db stands: the last write it holds (`seq`) and the last entry
/// made durable with it (`applied`, `term`). One row, of exactly these four columns: every release
/// since P1 fills them by position as it starts, so one more there would stop each from starting on
/// this database, and a rollback to it with them.
pub const STATE: &str = "cluster_state";
/// The group's configuration where [`STATE`] stands (its voters and learners, as JSON), in a table of
/// its own for that reason. One row; none said means the server alone, as before the group had
/// learners.
pub const CONF: &str = "cluster_conf";
/// Where a build whose learners take a copy at a gap in the log's writes last said kiln.db stands
/// (its `applied`), in a table of its own too. A learner's replica whose [`STATE`] says otherwise
/// was kept by a build before those (or rolled back to one), which went on past such a gap without
/// the write, its replica looking whole: it's copied again as it starts.
pub const MARK: &str = "cluster_mark";
/// The log's id, the same in every kiln's file.
const LOG_ID: u128 = u128::from_be_bytes(*b"kiln-cluster-gp1");
/// The group, the log's only one.
const GROUP: u128 = 1;
/// This member: the server.
const SERVER: u64 = 1;
/// The block the log's file is written in.
const BLOCK: usize = 4096;
/// The most an entry carries of a change; a larger change goes in parts of this.
pub const LARGEST: usize = 8 << 20;
/// The entries one append to a learner carries, at the most; an entry larger goes alone, up to [`LARGEST`]
/// (goal 11, plan 01a1a87b2e56 step 5). It's the append of kiln's other groups (`crate::sync::group::APPEND`,
/// observe's `APPEND_BYTES`), which a frame of kiln's control lane carries with room to spare. What the server's
/// handle no longer holds of a learner's next append is read from the log's file, one read of the append's bytes,
/// and hyper-log keeps the buffers it read into for its next reads (up to two segments, 16 MiB). Train 4's heap
/// profile held 9.04 MB of them (`Pool::take` under `device::serve`), buffers of reads up to 8 MiB, which in the
/// lab's fresh rounds only this log's appends of [`LARGEST`] and 64 KiB made. A learner catching up is sent up
/// to 256 appends ahead of its answers (hyper-raft's `max_inflight_msgs`), 64 MiB of them at this size: past
/// what a runner's path carries.
const APPEND: u64 = 256 << 10;
/// Groups the log holds at most, the cluster's [`GROUP`] among them: one of the facts a log reopens with.
const GROUPS: usize = 2;
/// The recent entries the log keeps in memory: one append a group (hyper-log gives each group an even share), the server's
/// member's and a learner's alike. The replica keeps past it whatever it has yet to apply and whatever a learner in step
/// has yet to acknowledge (hyper-durable's `Replica::keep`, through `LogStore::keep_after`), so the share serves only a
/// learner out of step: one that dropped and was probed until it answered (a runner reconnecting). What such a learner
/// lacks past the share is read from the log's file off the group's thread and off the log's device (hyper-raft
/// 820346685304: `LogStore::catch_up`), so the server's writes and the appends to every other learner go on meanwhile,
/// and nothing is learned or kept for it (goal 11's audit, row B21). One append stays: a runner back from a gap that short
/// is sent what it lacks from memory, with no read, and hyper-log gives no group a share of nothing.
const CACHE: u64 = APPEND.saturating_mul(GROUPS as u64);
/// Bytes the log's file may take (it grows as it's used).
const DISK: u64 = 4 << 30;
/// The log's checkpoint cadence, entries and bytes, as its layout states it ([`log_facts`]): the log retains two, the
/// one a compaction checkpoints and the one after it, and what's uncommitted past them (hyper-log's `Config::derive`).
const CADENCE: (u64, u64) = (4096, 256 << 20);
/// Compactable WAL byte threshold triggering compaction on opt-in stateless witnesses
/// (`Replica::compaction_due` always returns `false` on witnesses).
const WITNESS_COMPACT_BYTES: u64 = APPEND;
/// Changes waiting for the log, at most: past them a write waits its turn.
pub(super) const QUEUED: usize = 1024;
/// The group's messages waiting for the links to the runners, at most (past them, they're
/// dropped: Raft sends what's needed again). Kept where the group's thread, their one sender, sends
/// them: their queue makes its places as it fills (goal 11, plan 01a1a87b2e56 step 5: a bounded one
/// makes every place as it's made, concurrent-queue writing each one's stamp, 160 KiB of them).
/// The queue is `crate::memory::queue`'s, lock-free (goal 5, plan 01a1a59c2aae, its top goal): as an
/// async-channel, every message's send on the group's thread and its receipt on the hub's shard (the server's
/// cluster loop, a runner's learner) took event-listener's `Mutex`, about three times a message (main's census,
/// census16: that lock taken 2,537 times a second calm, waited up to 4 ms with hogs).
const OUTGOING: usize = 4096;
/// How many times a learner tries to fetch a copy of the database before its replica stops.
const FETCH_TRIES: u32 = 4;
/// Writes kept, at most, while the log has no room for them ([`Held`]): past it a write kiln.db
/// holds goes without its entry, and says so.
const HELD_BYTES: u64 = 256 << 20;
/// How long a stop waits for the log to have room for what's held.
const STOP_PATIENCE: Duration = Duration::from_secs(30);
/// How long a learner waits for another process to let its replica go (a machine's older runner
/// process, told to let its learner go as the newest takes it).
const ALONE_PATIENCE: Duration = Duration::from_secs(30);
/// The entries' leaves a member keeps, at most ([`Leaves`]): a checkpoint runs over those since its
/// period began, a minute's at the least, so more than a busy group writes in several.
const LEAVES: usize = 1 << 16;
/// Default Raft membership ceiling for the cluster group (raised from 64 so fleets never brick
/// across lifetime machine churn; configurable via `KILN_CLUSTER_MAX_MEMBERS`).
pub const DEFAULT_MAX_MEMBERS: usize = 256;
/// Maximum consecutive transient `drive()` / reopen failures before permanently escalating to `stopped`.
const MAX_REOPEN_ATTEMPTS: u32 = 4;
const REOPEN_BASE: Duration = if cfg!(test) { Duration::from_millis(10) } else { Duration::from_millis(250) };
const REOPEN_MAX: Duration = if cfg!(test) { Duration::from_millis(80) } else { Duration::from_secs(10) };
const COMPACT_BASE: Duration = if cfg!(test) { Duration::from_millis(10) } else { Duration::from_secs(5) };
const COMPACT_MAX: Duration = if cfg!(test) { Duration::from_millis(100) } else { Duration::from_secs(300) };

/// Configured `[cluster] max_members` from `kiln.toml` (`0` = unset; `KILN_CLUSTER_MAX_MEMBERS`
/// env var still takes precedence when set).
static CONFIGURED_MAX_MEMBERS: AtomicUsize = AtomicUsize::new(0);

/// Sets the process-wide `[cluster] max_members` ceiling from `kiln.toml` (clamped to `[64, 1024]`).
pub fn set_configured_max_members(n: usize) {
    CONFIGURED_MAX_MEMBERS.store(n.clamp(64, 1024), Ordering::Release);
}

/// Effective cluster Raft member ceiling (`KILN_CLUSTER_MAX_MEMBERS` env > `[cluster] max_members`
/// > [`DEFAULT_MAX_MEMBERS`] = 256, clamped to `[64, 1024]`).
pub fn max_members() -> usize {
    if let Ok(v) = std::env::var("KILN_CLUSTER_MAX_MEMBERS")
        && let Ok(n) = v.trim().parse::<usize>()
    {
        return n.clamp(64, 1024);
    }
    let configured = CONFIGURED_MAX_MEMBERS.load(Ordering::Acquire);
    if configured > 0 {
        configured.clamp(64, 1024)
    } else {
        DEFAULT_MAX_MEMBERS
    }
}

/// Bounded exponential backoff with +/-25% deterministic jitter.
fn jittered_backoff(base: Duration, cap: Duration, attempt: u32, salt: u64) -> Duration {
    let factor = 1u32.checked_shl(attempt.min(10)).unwrap_or(1024);
    let nominal = base.saturating_mul(factor).min(cap);
    let nanos = u64::try_from(nominal.as_nanos()).unwrap_or(u64::MAX);
    if nanos < 4 {
        return nominal;
    }
    let mut x = salt.wrapping_add(u64::from(attempt).wrapping_mul(0x9e37_79b9_7f4a_7c15));
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    let quarter = nanos / 4;
    let offset = x % (quarter.saturating_mul(2).max(1));
    Duration::from_nanos(nanos.saturating_sub(quarter).saturating_add(offset)).min(cap)
}

/// Fetches a copy of the server's kiln.db into a file, made now (a learner's way to the database:
/// the runner's HTTP client to the server).
pub type Fetch = Arc<dyn Fn(&Path) -> anyhow::Result<()> + Send + Sync>;

/// An entry's leaf (docs/ci.md W27-R08): the SHA-256 of its place, its term and what it carries, a
/// configuration's change by the configuration it leaves. The same wherever the entry is applied,
/// so a checkpoint over a stretch of leaves holds on a learner only if each entry came as the server
/// logged it.
fn leaf(index: u64, term: u64, change: bool, context: &[u8], data: &[u8]) -> [u8; 32] {
    let mut h = sha2::Sha256::new();
    h.update(b"kiln-cluster-entry-v1\0");
    h.update(index.to_le_bytes());
    h.update(term.to_le_bytes());
    h.update([u8::from(change)]);
    for part in [context, data] {
        h.update(u64::try_from(part.len()).unwrap_or(u64::MAX).to_le_bytes());
        h.update(part);
    }
    <[u8; 32]>::try_from(h.finalize().as_slice()).unwrap_or_default()
}

/// Why a stretch of the log can't be checked against a member's leaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Short {
    /// It starts before what the member holds: its leaves start after this entry (a copy, or a
    /// start, came after it).
    Before(u64),
    /// It ends past what the member applied: its leaves end at this entry.
    Ahead(u64),
}

/// The leaves of the entries a member applied, in order: those after `base`, at most `most` (the
/// oldest let go). A copy taken over an image starts them again at its entry.
#[derive(Debug)]
pub struct Leaves {
    base: u64,
    list: VecDeque<[u8; 32]>,
    most: usize,
}

impl Leaves {
    fn new(base: u64, most: usize) -> Self {
        Self { base, list: VecDeque::new(), most: most.max(1) }
    }

    /// The entry they start after.
    pub fn base(&self) -> u64 {
        self.base
    }

    /// The last entry they hold a leaf of.
    pub fn last(&self) -> u64 {
        self.base.saturating_add(u64::try_from(self.list.len()).unwrap_or(u64::MAX))
    }

    /// Entry `index`'s leaf, applied next (one out of turn starts them again before it).
    fn push(&mut self, index: u64, leaf: [u8; 32]) {
        if index != self.last().saturating_add(1) {
            self.restart(index.saturating_sub(1));
        }
        self.list.push_back(leaf);
        while self.list.len() > self.most {
            self.list.pop_front();
            self.base = self.base.saturating_add(1);
        }
    }

    /// None held: the next leaf is entry `at + 1`'s.
    fn restart(&mut self, at: u64) {
        self.base = at;
        self.list.clear();
    }

    /// The leaves of entries `from + 1` to `to`, in order, copied ([`digest_of`] makes their checkpoint), or why this
    /// member can't say them.
    fn stretch(&self, from: u64, to: u64) -> Result<Vec<[u8; 32]>, Short> {
        if from < self.base {
            return Err(Short::Before(self.base));
        }
        if to > self.last() {
            return Err(Short::Ahead(self.last()));
        }
        let skip = usize::try_from(from - self.base).unwrap_or(usize::MAX);
        let take = usize::try_from(to.saturating_sub(from)).unwrap_or(usize::MAX);
        Ok(self.list.iter().skip(skip).take(take).copied().collect())
    }

    /// The SHA-256 (hex) of the leaves of entries `from + 1` to `to`, in order: a checkpoint of
    /// that stretch of the log, or why this member can't say it.
    pub fn digest(&self, from: u64, to: u64) -> Result<String, Short> {
        self.stretch(from, to).map(|s| digest_of(&s))
    }
}

/// The SHA-256 (hex) of `stretch`'s leaves, in order: a checkpoint of that stretch of the log.
fn digest_of(stretch: &[[u8; 32]]) -> String {
    let mut h = sha2::Sha256::new();
    for l in stretch {
        h.update(l);
    }
    hex::encode(h.finalize())
}

/// Whether `db` is a copy of kiln.db a learner opens on: it says where it stands, and this build
/// said so last ([`MARK`]).
fn holds_a_copy(db: &Path) -> bool {
    db.exists()
        && Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .ok()
            .and_then(|c| c.query_row(&format!("SELECT s.applied = m.applied FROM {STATE} s, {MARK} m"), [], |r| r.get::<_, bool>(0)).ok())
            .unwrap_or(false)
}

/// Says a copy just taken stands where its [`STATE`] says ([`MARK`]).
fn mark(db: &Path) -> anyhow::Result<()> {
    let conn = Connection::open(db).with_context(|| format!("opening {} to mark it", db.display()))?;
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {MARK} (one INTEGER PRIMARY KEY CHECK (one = 1), applied INTEGER NOT NULL);
         INSERT INTO {MARK} (one, applied) SELECT 1, applied FROM {STATE} WHERE one = 1 ON CONFLICT (one) DO UPDATE SET applied = excluded.applied;"
    ))
    .with_context(|| format!("marking {}", db.display()))
}

/// Removes [`MARK`] directly on `db` when no live [`Machine`] handle is open (e.g. during
/// recovery exhaustion after a deferred `Request::CopyAgain`) so the next boot sees
/// `!holds_a_copy(db)` and fetches a clean database copy (W27-R08).
fn unmark_db(db: &Path) {
    if !db.exists() {
        return;
    }
    if let Err(e) = Connection::open(db).and_then(|c| c.execute_batch(&format!("DELETE FROM {MARK}"))) {
        tracing::error!(path = %db.display(), "a replica that isn't what the server logged couldn't be marked to be copied again: {e:#}");
    }
}

/// The file beside `db` named with `suffix` after it (its `-wal`).
fn beside(db: &Path, suffix: &str) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Removes `file`, if it's there.
fn remove(file: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(file) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(anyhow::Error::from(e).context(format!("removing {}", file.display()))),
        _ => Ok(()),
    }
}

/// Waits until no other process has the database at `db` open. SQLite leaves WAL mode only then,
/// its WAL checkpointed and gone: so nothing of theirs writes to the replica or its log after this,
/// nor takes the WAL of a copy put in its place as it closes (SQLite removes a WAL by name). A file
/// that isn't a database is nobody's.
fn alone(db: &Path) -> anyhow::Result<()> {
    let since = Instant::now();
    loop {
        let left = Connection::open(db).and_then(|c| c.query_row("PRAGMA journal_mode = DELETE", [], |r| r.get::<_, String>(0)));
        match left {
            Ok(mode) if mode.eq_ignore_ascii_case("delete") => return Ok(()),
            Err(rusqlite::Error::SqliteFailure(e, _)) if !matches!(e.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => return Ok(()),
            _ if since.elapsed() >= ALONE_PATIENCE => bail!("another process still has {} open", db.display()),
            _ => thread::sleep(Duration::from_millis(250)),
        }
    }
}

/// A runner's member in the group: from its machine's name, stable, never the server's.
pub fn member_of(machine: &str) -> u64 {
    // FNV-1a: the same on every build and platform.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in machine.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h.max(SERVER + 1)
}

/// The log's layout, its cache [`CACHE`]: a log reopens with the facts it was made with, its cache alone free to differ.
fn log_config(align: Alignment) -> anyhow::Result<LogConfig> {
    LogConfig::derive(&log_facts(align, CACHE)).map_err(|e| anyhow::anyhow!("the cluster log's settings: {e:?}"))
}

/// The facts the log is laid out by, its cache `cache` bytes: the rest give its segments and slots, which a log
/// reopens by.
fn log_facts(align: Alignment, cache: u64) -> Facts {
    Facts {
        align,
        sealed: false,
        largest_entry: LARGEST + (64 << 10),
        disk_bytes: DISK,
        max_groups: GROUPS,
        cadence_entries: CADENCE.0,
        cadence_bytes: CADENCE.1,
        uncommitted_entries: 2048,
        uncommitted_bytes: 64 << 20,
        // What replays at a start reads the file; the cache serves learners out of step ([`CACHE`]).
        cache_bytes: cache,
    }
}

/// The applied entries a compaction keeps behind what's applied, of a log that holds `held` of them in `held_bytes`: the
/// newest that a learner lacking them catches up from sooner than from a copy of kiln.db, `image` bytes, which a learner
/// behind the log's start fetches in their place over the same link (`Store::copy_for_learner`). That's CockroachDB's
/// rule (`raft_log_queue.go`: a raft log past the size of the data it replicates is recovered faster by a snapshot), the
/// entries at the log's mean size, within the [`CADENCE`] a compaction checkpoints. A compaction is due once more than
/// this has applied since the last, so each frees what came since.
fn keep(held: u64, held_bytes: u64, image: u64) -> u64 {
    let mean = (held_bytes / held.max(1)).max(1);
    (image.min(CADENCE.1) / mean).min(CADENCE.0)
}

/// An entry: one write's change, or a part of it (a large one).
#[derive(Debug, Serialize, Deserialize)]
struct Entry {
    seq: u64,
    part: u32,
    parts: u32,
    rows: Vec<Row>,
}

/// A change in entries of at most [`LARGEST`] bytes.
fn entries(seq: u64, change: Change) -> anyhow::Result<Vec<Vec<u8>>> {
    let mut groups: Vec<Vec<Row>> = vec![Vec::new()];
    let mut size = 0usize;
    for row in change.rows {
        let n = postcard::experimental::serialized_size(&row).unwrap_or(0) + 8;
        if size + n > LARGEST && groups.last().is_some_and(|g| !g.is_empty()) {
            groups.push(Vec::new());
            size = 0;
        }
        size += n;
        if let Some(g) = groups.last_mut() {
            g.push(row);
        }
    }
    let parts = u32::try_from(groups.len()).unwrap_or(u32::MAX);
    groups.into_iter().enumerate().map(|(i, rows)| postcard::to_allocvec(&Entry { seq, part: u32::try_from(i).unwrap_or(u32::MAX), parts, rows }).context("encoding an entry")).collect()
}

type Member = Replica<GroupStore<DeviceFile>, Machine, Bytes>;

/// What the group's thread is asked.
enum Request {
    /// A write's change, committed to kiln.db, for the log.
    Append(u64, Change),
    /// An answer once everything asked before is applied.
    Flush(mpsc::SyncSender<Result<(), String>>),
    /// A message from another member (a learner's to the server, the server's to a learner).
    Step(Box<Message>),
    /// The learners the group should have (the server's: the runners that hold a replica).
    Learners(BTreeSet<u64>),
    /// Opt-in gate for P3 multi-voter promotion (only enabled once peer-to-peer cluster Raft
    /// transport carries arbitrary voter-to-voter frames rather than the star `AgentMsg::Cluster` link).
    MultiVoter(bool),
    /// External peer-role metadata: marks or clears `member` as a non-electable stateless witness
    /// voter so leadership transfers skip it across open, reopen, and membership changes.
    PeerWitness(u64, bool),
    /// Linearizable quorum ReadIndex lease confirmation for P4 singletons.
    ConfirmLease(mpsc::SyncSender<bool>),
    /// A member no link reaches now: the group stops sending it entries until it answers again.
    Unreachable(u64),
    /// Prompt the leader to heartbeat learners immediately (e.g. on runner connect/reconnect or ReadIndex Ask).
    Beat,
    Bind(Arc<crate::liveness::Shared>, u64, mpsc::SyncSender<Result<(), String>>),
    /// A learner's: a copy of the database now, over what it applied (a checkpoint of the log that
    /// didn't match what it holds).
    CopyAgain(mpsc::SyncSender<Result<(), String>>),
    Stop,
}

struct Unpark(Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

/// Minimum odd voter quorum for P3 multi-voter fault tolerance (`2f + 1` with `f = 1`).
/// Fleets with `< 3` peers remain 1-voter so a single peer outage never loses quorum.
pub const CLUSTER_MIN_VOTERS: usize = 3;

/// The group: its thread, which owns the log and the replica.
pub struct Group {
    id: u64,
    liveness_binding: Mutex<Option<(u64,u64)>>,
    tx: mpsc::SyncSender<Request>,
    thread: Thread,
    join: Option<JoinHandle<()>>,
    /// The last write kiln.db holds, the store's and the machine's both.
    seq: Arc<AtomicU64>,
    /// The last entry the group applied: how far the log has taken the writes.
    applied: Arc<AtomicU64>,
    /// Lock-free broadcast event woken whenever `seq`, `applied`, or `stopped` changes (safe for
    /// multiple concurrent waiters such as `Learner::current` and `check_log` without permit stealing).
    applied_changed: Arc<crate::rt::Changed>,
    /// The last entry applied with its term, and the group's configuration there: where a copy of
    /// kiln.db made from now on stands.
    point: Arc<Mutex<(Point, ConfState)>>,
    /// Where the log starts (its compaction's index): a member behind it is sent an image.
    log_start: Arc<AtomicU64>,
    /// The group's messages to the other members: to whom, and the message's bytes.
    outgoing: crate::memory::queue::Receiver<(u64, Vec<u8>)>,
    /// Why its driver stopped, once it has (it applies nothing from then on).
    stopped: Arc<Mutex<Option<String>>>,
    /// The group's term while this member leads (the server's), else 0: the CI engine's epoch
    /// (docs/ci.md W05-R25). Every open campaigns, so each raises it.
    term: Arc<AtomicU64>,
    /// True while this member is the committed cluster Raft leader (drives P4 leased singletons).
    leading: Arc<AtomicBool>,
    /// Current committed voter count (`1` = sole voter, `>= 3` = multi-voter quorum).
    voter_count: Arc<AtomicU64>,
    /// Monotonic `shard_clock_ns` of the most recent quorum confirmation (ReadIndex or quorum commit).
    lease_confirmed_ns: Arc<AtomicU64>,
    /// Derived quorum freshness window (nanoseconds), sourced from the replica's election span.
    lease_window_ns: Arc<AtomicU64>,
    /// The leaves of the entries it applied, which checkpoints of the log run over.
    leaves: Arc<Mutex<Leaves>>,
    /// The learners out of step now (the server's): dropped, and probed until they answer.
    away: Arc<AtomicU64>,
    /// The reads the group's handle asked of the log, past what it holds: entries older than its cache, from the log's
    /// file (hyper-log's `GroupLog::asked`).
    log_reads: Arc<AtomicU64>,
    /// Observability-only leader/term flapping telemetry from [`FlappingDetector`].
    flapping_active: Arc<AtomicBool>,
    flapping_transitions: Arc<AtomicU64>,
    /// Physical peer IDs currently flagged [`hyper_liveness::GroupState::Wedged`] by [`GroupHealth`].
    wedged_peers: Arc<Mutex<Vec<u64>>>,
    #[cfg(test)]
    inject_drive_failures: Arc<std::sync::atomic::AtomicU32>,
    #[cfg(test)]
    reopens: Arc<std::sync::atomic::AtomicU32>,
    #[cfg(test)]
    in_recovery_backoff: Arc<AtomicBool>,
    #[cfg(test)]
    pause_recovery_backoff: Arc<AtomicBool>,
    #[cfg(test)]
    deferred_copy_agains_seen: Arc<std::sync::atomic::AtomicU32>,
}

/// What opening a member of the group found wrong.
enum Opening {
    /// A learner's log starts past its copy of the database: the log goes, the copy stays.
    LogPastCopy,
    Failed(anyhow::Error),
}

fn cluster_settings(member: u64, members_cap: usize, witness: bool) -> anyhow::Result<Settings> {
    let limits = Limits::derive(Stated {
        message: LARGEST + (64 << 10) + hyper_raft::wire::MESSAGE_RECORD_FIXED_BYTES,
        members: members_cap,
        memory: 64 << 20,
        depth: 1,
    })
    .map_err(|e| anyhow::anyhow!("the cluster group's limits: {e:?}"))?;
    Ok(Settings {
        core: Config {
            max_size_per_msg: APPEND,
            check_quorum: true,
            pre_vote: true,
            forbid_even_quorum_shrink: true,
            witness,
            seed: member,
            ..Config::new(member, limits)
        },
        // Driven by events: what's proposed is written at the first lull, together.
        quiet: Duration::ZERO,
        elections: Elections::Suspicion,
        // The physical detector judges the process and its disk independently.
        disk: hyper_durable::Disk::Apart,
    })
}

fn persisted_conf_for_quarantine(db: &Path) -> anyhow::Result<Option<ConfState>> {
    if !db.exists() {
        return Ok(None);
    }
    let conn = Connection::open(db)
        .with_context(|| format!("opening {} to check member role before WAL quarantine", db.display()))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    let has_state: bool = conn.query_row(
        &format!("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = '{STATE}'"),
        [],
        |r| r.get::<_, i64>(0),
    )? > 0;
    if !has_state {
        return Ok(None);
    }
    let has_conf: bool = conn.query_row(
        &format!("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = '{CONF}'"),
        [],
        |r| r.get::<_, i64>(0),
    )? > 0;
    if has_conf {
        let (_, _, conf) = stands(&conn)?;
        return Ok(Some(conf));
    }
    let wide: bool = conn.query_row(
        &format!("SELECT COUNT(*) FROM pragma_table_info('{STATE}') WHERE name = 'conf'"),
        [],
        |r| r.get::<_, i64>(0),
    )? > 0;
    let conf = if wide {
        let raw: Option<String> = conn
            .query_row(&format!("SELECT conf FROM {STATE} WHERE one = 1"), [], |r| r.get(0))
            .optional()?
            .flatten();
        raw.and_then(|c| serde_json::from_str::<Conf>(&c).ok())
            .map_or_else(|| ConfState { voters: vec![SERVER], ..ConfState::default() }, |c| ConfState::from(&c))
    } else {
        ConfState { voters: vec![SERVER], ..ConfState::default() }
    };
    Ok(Some(conf))
}

fn open_replica_handles(
    db: &Path,
    dir: &Path,
    member: u64,
    members_cap: usize,
    fetch: Option<Fetch>,
    witness: bool,
    shared: Option<(Arc<AtomicU64>, Arc<Mutex<Leaves>>)>,
) -> Result<(Member, Log<DeviceFile>, Arc<AtomicU64>, Arc<Mutex<Leaves>>, Point, ConfState), Opening> {
    let failed = Opening::Failed;
    std::fs::create_dir_all(dir).with_context(|| format!("making {}", dir.display())).map_err(failed)?;
    let path = dir.join("cluster.log");
    let fresh = std::fs::metadata(&path).map_or(true, |m| m.len() == 0);
    let align = Alignment::new(BLOCK).map_err(|e| failed(anyhow::anyhow!("{e:?}")))?;
    let file = DeviceFile::open(&path, true, CachingRequest::PreferDirect, align).map_err(|e| failed(anyhow::anyhow!("{}: {e:?}", path.display())))?;
    let learner = fetch.is_some();
    let is_persisted_voter = if learner && !fresh {
        let persisted = persisted_conf_for_quarantine(db).map_err(failed)?;
        persisted.is_some_and(|conf| conf.voters.contains(&member) || conf.voters_outgoing.contains(&member))
    } else {
        false
    };
    let config = log_config(file.layout_block()).map_err(failed)?;
    let log = if fresh {
        Log::create(file, config, LOG_ID).map_err(|e| failed(anyhow::anyhow!("making the cluster log at {}: {e:?}", path.display())))?
    } else if learner && !is_persisted_voter {
        let (log, qr) = Log::open_quarantining(file, config, LOG_ID)
            .map_err(|e| failed(anyhow::anyhow!("opening the cluster log at {}: {e:?}", path.display())))?;
        if qr.transient_reads > 0 || !qr.quarantined.is_empty() || !qr.recovery.damaged.is_empty() || !qr.recovery.restored.is_empty() {
            tracing::warn!(
                path = %path.display(),
                frames = qr.recovery.frames,
                transient_reads = qr.transient_reads,
                quarantined = ?qr.quarantined,
                damaged = ?qr.recovery.damaged,
                restored = ?qr.recovery.restored,
                "cluster learner log opened with quarantine recovery"
            );
        }
        let group_quarantined = qr.quarantined.iter().any(|q| q.group == GROUP) || qr.recovery.damaged.contains(&GROUP);
        if group_quarantined {
            let persisted = persisted_conf_for_quarantine(db).map_err(failed)?;
            if let Some(conf) = persisted
                && (conf.voters.contains(&member) || conf.voters_outgoing.contains(&member))
            {
                drop(log);
                return Err(failed(anyhow::anyhow!(
                    "cluster group quarantined a promoted voter {member} (voters={:?}, outgoing={:?}); failing closed without wiping cluster.log",
                    conf.voters,
                    conf.voters_outgoing
                )));
            }
            // Drop `log` strictly BEFORE removing `cluster.log` so its threads stop and OS file
            // handle closes cleanly (mandatory on Windows).
            drop(log);
            remove(&path).map_err(failed)?;
            let fresh_file = DeviceFile::open(&path, true, CachingRequest::PreferDirect, align)
                .map_err(|e| failed(anyhow::anyhow!("{}: {e:?}", path.display())))?;
            let fresh_config = log_config(fresh_file.layout_block()).map_err(failed)?;
            Log::create(fresh_file, fresh_config, LOG_ID)
                .map_err(|e| failed(anyhow::anyhow!("recreating quarantined cluster learner log at {}: {e:?}", path.display())))?
        } else {
            log
        }
    } else {
        let (log, recovery) = Log::open(file, config, LOG_ID)
            .map_err(|e| failed(anyhow::anyhow!("opening the cluster log at {}: {e:?}", path.display())))?;
        if !recovery.damaged.is_empty() || !recovery.restored.is_empty() {
            tracing::warn!(
                path = %path.display(),
                frames = recovery.frames,
                damaged = ?recovery.damaged,
                restored = ?recovery.restored,
                "cluster log opened with recovery findings"
            );
        }
        if is_persisted_voter && recovery.damaged.contains(&GROUP) {
            drop(log);
            return Err(failed(anyhow::anyhow!(
                "cluster group persisted voter {member} found damaged in cluster.log; failing closed without wiping WAL"
            )));
        }
        log
    };
    let store = GroupStore::claim(&log, GROUP).map_err(|e| failed(anyhow::anyhow!("claiming the cluster log's group: {e:?}")))?;
    let machine = match shared {
        Some((seq, leaves)) => Machine::open_sharing(db, fetch, seq, leaves).map_err(failed)?,
        None => Machine::open(db, fetch).map_err(failed)?,
    };
    let seq = machine.seq.clone();
    let leaves = machine.leaves.clone();
    let initial_applied = machine.applied;
    let initial_conf = machine.configuration.clone();
    let settings = cluster_settings(member, members_cap, witness).map_err(failed)?;
    let replica = match Replica::open(&settings, store, machine, Bytes::new(crate::memory::room::share() as u64)) {
        Ok(r) => r,
        Err(OpenError::StartPastMachine { .. }) if learner => return Err(Opening::LogPastCopy),
        Err(e) => return Err(Opening::Failed(anyhow::anyhow!("opening the cluster group: {e:?}"))),
    };
    Ok((replica, log, seq, leaves, initial_applied, initial_conf))
}

impl Group {
    /// Opens the server's member of the group for the database at `db`, its log in `dir`, and
    /// replays the log's writes kiln.db doesn't hold.
    pub fn open(db: &Path, dir: &Path) -> anyhow::Result<Group> {
        match Self::start(db, dir, SERVER, None, false) {
            Ok(g) => Ok(g),
            Err(Opening::LogPastCopy) => bail!("the cluster log starts past kiln.db"),
            Err(Opening::Failed(e)) => Err(e),
        }
    }

    /// Opens an explicit opt-in stateless witness member of the cluster group (`member != SERVER`)
    /// persisting WAL records and `(Point, ConfState)` metadata in `db` / `dir` without fetching
    /// full database copies, applying user rows, or ever campaigning for leadership.
    pub fn witness(db: &Path, dir: &Path, member: u64) -> anyhow::Result<Group> {
        if member == SERVER {
            bail!("a witness is never the server's founding member");
        }
        if let Some(d) = db.parent() {
            std::fs::create_dir_all(d).with_context(|| format!("making {}", d.display()))?;
        }
        match Self::start(db, dir, member, None, true) {
            Ok(g) => Ok(g),
            Err(Opening::LogPastCopy) => bail!("the witness cluster log starts past its metadata"),
            Err(Opening::Failed(e)) => Err(e),
        }
    }

    /// Opens a runner's learner, `member` of the group, on its replica at `db` (fetched with
    /// `fetch` when it has none) and its own log in `dir`.
    pub fn learner(db: &Path, dir: &Path, member: u64, fetch: Fetch) -> anyhow::Result<Group> {
        if member == SERVER {
            bail!("a learner is never the server's member");
        }
        if let Some(d) = db.parent() {
            std::fs::create_dir_all(d).with_context(|| format!("making {}", d.display()))?;
        }
        // A machine's older runner process lets its replica go as the newest takes it (the server
        // tells both at once): nothing here touches the replica, its log or its WAL until it has.
        if db.exists() {
            alone(db)?;
        }
        if !holds_a_copy(db) {
            // None yet, or one an earlier build kept: a copy made now, its log starting again at it
            // (and the replica's WAL gone, which would be read into the copy).
            if db.exists() {
                tracing::info!("this machine's replica of kiln's records was kept by an earlier build, which could go past writes the log lacked: it's copied again");
            }
            let part = db.with_extension("copy");
            fetch(&part).context("fetching a copy of kiln.db")?;
            for gone in [dir.join("cluster.log"), beside(db, "-wal"), beside(db, "-shm")] {
                remove(&gone)?;
            }
            std::fs::rename(&part, db).with_context(|| format!("keeping the copy at {}", db.display()))?;
            mark(db)?;
        }
        match Self::start(db, dir, member, Some(fetch.clone()), false) {
            Ok(g) => Ok(g),
            Err(Opening::LogPastCopy) => {
                // A log that went on past the copy (a copy older than it): it starts again at the
                // copy's point, and the group sends what follows.
                std::fs::remove_file(dir.join("cluster.log")).ok();
                Self::start(db, dir, member, Some(fetch), false).map_err(|e| match e {
                    Opening::LogPastCopy => anyhow::anyhow!("the learner's new log starts past its copy"),
                    Opening::Failed(e) => e,
                })
            }
            Err(Opening::Failed(e)) => Err(e),
        }
    }

    fn start(db: &Path, dir: &Path, member: u64, fetch: Option<Fetch>, witness: bool) -> Result<Group, Opening> {
        let failed = Opening::Failed;
        let learner = fetch.is_some();
        let server = !learner && !witness;
        let members_cap = max_members();
        let (replica, log, seq, leaves, initial_applied, initial_conf) =
            open_replica_handles(db, dir, member, members_cap, fetch.clone(), witness, None)?;
        let point = Arc::new(Mutex::new((initial_applied, initial_conf)));
        let (tx, rx) = mpsc::sync_channel(QUEUED);
        let (out_tx, outgoing) = crate::memory::queue::unbounded(&crate::memory::owners::CHANNELS);
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), Opening>>();
        let applied = Arc::new(AtomicU64::new(0));
        let applied_changed = Arc::new(crate::rt::Changed::new());
        let log_start = Arc::new(AtomicU64::new(0));
        let stopped = Arc::new(Mutex::new(None));
        let term = Arc::new(AtomicU64::new(0));
        let leading = Arc::new(AtomicBool::new(false));
        let voter_count = Arc::new(AtomicU64::new(1));
        let lease_confirmed_ns = Arc::new(AtomicU64::new(0));
        let default_election_ns = u64::try_from(
            crate::sync::group::TICK.saturating_mul(u32::try_from(crate::sync::group::BEAT * 3).unwrap_or(u32::MAX)).as_nanos(),
        )
        .unwrap_or(u64::MAX);
        let lease_window_ns = Arc::new(AtomicU64::new(default_election_ns));
        let (away, log_reads) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        let flapping_active = Arc::new(AtomicBool::new(false));
        let flapping_transitions = Arc::new(AtomicU64::new(0));
        let wedged_peers = Arc::new(Mutex::new(Vec::new()));
        let (applied2, applied_changed2, point2, log_start2, stopped2, term2, leading2) = (
            applied.clone(),
            applied_changed.clone(),
            point.clone(),
            log_start.clone(),
            stopped.clone(),
            term.clone(),
            leading.clone(),
        );
        let (voter_count2, lease_confirmed_ns2, lease_window_ns2) = (voter_count.clone(), lease_confirmed_ns.clone(), lease_window_ns.clone());
        let (away2, log_reads2) = (away.clone(), log_reads.clone());
        let (flapping_active2, flapping_transitions2, wedged_peers2) =
            (flapping_active.clone(), flapping_transitions.clone(), wedged_peers.clone());
        let reopen_ctx = ReopenContext {
            db: db.to_path_buf(),
            dir: dir.to_path_buf(),
            member_id: member,
            members_cap,
            fetch,
            witness,
            seq: seq.clone(),
            leaves: leaves.clone(),
        };
        #[cfg(test)]
        let inject_drive_failures = Arc::new(std::sync::atomic::AtomicU32::new(0));
        #[cfg(test)]
        let inject2 = inject_drive_failures.clone();
        #[cfg(test)]
        let reopens = Arc::new(std::sync::atomic::AtomicU32::new(0));
        #[cfg(test)]
        let reopens2 = reopens.clone();
        #[cfg(test)]
        let in_recovery_backoff = Arc::new(AtomicBool::new(false));
        #[cfg(test)]
        let in_recovery_backoff2 = in_recovery_backoff.clone();
        #[cfg(test)]
        let pause_recovery_backoff = Arc::new(AtomicBool::new(false));
        #[cfg(test)]
        let pause_recovery_backoff2 = pause_recovery_backoff.clone();
        #[cfg(test)]
        let deferred_copy_agains_seen = Arc::new(std::sync::atomic::AtomicU32::new(0));
        #[cfg(test)]
        let deferred_copy_agains_seen2 = deferred_copy_agains_seen.clone();
        let last_seq = seq.load(Ordering::SeqCst);
        let initial_voters = replica.configuration().voters.clone();
        let join = thread::Builder::new()
            .name("kiln-cluster".into())
            .spawn(move || {
                let waker = Waker::from(Arc::new(Unpark(thread::current())));
                let mut d = Driver {
                    member: Some((replica, log)),
                    reopen_ctx,
                    reopen_failures: 0,
                    waker,
                    rx,
                    outgoing: out_tx,
                    pending: std::collections::HashMap::new(),
                    pending_reads: std::collections::HashMap::new(),
                    next: 1,
                    membership: None,
                    evidence: Arc::default(),
                    subscription: None,
                    since: 0,
                    image: 0,
                    compact_watermark: 0,
                    compact_failures: 0,
                    compact_retry_after: None,
                    broken: None,
                    last_seq,
                    applied: applied2,
                    applied_changed: applied_changed2,
                    point: point2,
                    log_start: log_start2,
                    stopped: stopped2,
                    term: term2,
                    leading: leading2,
                    voter_count: voter_count2,
                    lease_confirmed_ns: lease_confirmed_ns2,
                    lease_window_ns: lease_window_ns2,
                    last_quorum_commit: 0,
                    multi_voter: false,
                    server,
                    wanted: None,
                    changing: None,
                    quorum_guard: crate::convo::liveness::default_quorum_guard(),
                    eviction_retry_ns: None,
                    flapping: crate::convo::liveness::default_flapping_detector(),
                    was_flapping: false,
                    flapping_active: flapping_active2,
                    flapping_transitions: flapping_transitions2,
                    wedged_peers: wedged_peers2,
                    witness_peers: BTreeSet::new(),
                    last_conf_voters: initial_voters,
                    held: Held::default(),
                    away: away2,
                    log_reads: log_reads2,
                    #[cfg(test)]
                    inject_drive_failures: inject2,
                    #[cfg(test)]
                    reopens: reopens2,
                    #[cfg(test)]
                    in_recovery_backoff: in_recovery_backoff2,
                    #[cfg(test)]
                    pause_recovery_backoff: pause_recovery_backoff2,
                    #[cfg(test)]
                    deferred_copy_agains_seen: deferred_copy_agains_seen2,
                };
                d.run(ready_tx);
            })
            .context("starting the cluster group's thread")
            .map_err(failed)?;
        let thread = join.thread().clone();
        match ready_rx.recv_timeout(Duration::from_secs(60)) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(failed(anyhow::anyhow!("the cluster group didn't start within 60 s"))),
        }
        Ok(Group {
            id: member,
            liveness_binding: Mutex::default(),
            tx,
            thread,
            join: Some(join),
            seq,
            applied,
            applied_changed,
            point,
            log_start,
            outgoing,
            stopped,
            leaves,
            away,
            log_reads,
            flapping_active,
            flapping_transitions,
            wedged_peers,
            term,
            leading,
            voter_count,
            lease_confirmed_ns,
            lease_window_ns,
            #[cfg(test)]
            inject_drive_failures,
            #[cfg(test)]
            reopens,
            #[cfg(test)]
            in_recovery_backoff,
            #[cfg(test)]
            pause_recovery_backoff,
            #[cfg(test)]
            deferred_copy_agains_seen,
        })
    }

    /// Bind the fixed WAL voter to its physical, authenticated bootstrap identity.
    pub fn bind_liveness(&self, local_machine: &str, bootstrap_machine: &str) -> anyhow::Result<()> {
        anyhow::ensure!(!local_machine.is_empty() && !bootstrap_machine.is_empty(), "missing database group node identity");
        let pair = (crate::convo::raft::node_id(local_machine),crate::convo::raft::node_id(bootstrap_machine));
        let mut bound = self.liveness_binding.lock();
        if *bound == Some(pair) { return Ok(()); }
        self.bind_detector(crate::liveness::Shared::get(pair.0), pair.1)?;
        *bound = Some(pair);
        Ok(())
    }

    fn bind_detector(&self, stream: Arc<crate::liveness::Shared>, bootstrap: u64) -> anyhow::Result<()> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.tx
            .send(Request::Bind(stream, bootstrap, tx))
            .context("database group stopped")?;
        self.thread.unpark();
        rx.recv()
            .context("database group stopped during liveness binding")?
            .map_err(anyhow::Error::msg)
    }

    /// This member's Raft node ID (`SERVER = 1` on the server, else the runner's `member_of`).
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Lock-free broadcast event woken whenever `applied`, `seq`, or `stopped` changes. Safe for
    /// multiple concurrent waiters without permit stealing (`let wait = changed.listen();` before
    /// inspecting state).
    pub fn applied_changed(&self) -> Arc<crate::rt::Changed> {
        Arc::clone(&self.applied_changed)
    }

    /// Waits event-driven (zero polling) until `applied >= target`, or returns `false` if `within`
    /// elapses or the group stops first.
    pub async fn wait_applied_index(&self, target: u64, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        loop {
            let wait = self.applied_changed.listen();
            if self.applied.load(Ordering::SeqCst) >= target {
                return true;
            }
            if self.stopped.lock().is_some() {
                return false;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return false;
            }
            if crate::rt::timeout(rem, wait).await.is_err() {
                return self.applied.load(Ordering::SeqCst) >= target;
            }
        }
    }

    /// Prompt the leader to send a Raft heartbeat to learners right away (e.g. when a runner connects
    /// or asks where `kiln.db` stands). Idle groups send no periodic heartbeat.
    pub fn beat_now(&self) {
        if self.tx.try_send(Request::Beat).is_ok() {
            self.thread.unpark();
        }
    }

    /// Where it stands: kiln.db's last write, and the last entry applied (`/healthz/server`).
    pub fn standing(&self) -> (u64, u64) {
        (self.seq.load(Ordering::SeqCst), self.applied.load(Ordering::SeqCst))
    }

    /// Why the group's driver stopped, if it has: it applies nothing more (a runner starts its
    /// learner again).
    pub fn stopped(&self) -> Option<String> {
        self.stopped.lock().clone()
    }

    /// The group's term while this member leads it (the server's), else 0 (a learner's). Every
    /// open campaigns, so each raises it: the CI engine takes it as its epoch (docs/ci.md W05-R25).
    pub fn term(&self) -> u64 {
        self.term.load(Ordering::SeqCst)
    }

    /// The last entry applied, with its term, and the group's configuration there: where a copy
    /// of kiln.db made from now on stands (every entry up to it is in kiln.db before it's logged).
    pub fn point(&self) -> (Point, ConfState) {
        self.point.lock().clone()
    }

    /// Where the log starts: a member that applied no further is sent an image, not entries.
    pub fn log_start(&self) -> u64 {
        self.log_start.load(Ordering::SeqCst)
    }

    /// The log's cache, the bytes it opens with ([`CACHE`]). `/healthz/server`.
    pub fn cache(&self) -> u64 {
        CACHE
    }

    /// The learners out of step now (the server's): dropped, and probed until they answer. `/healthz/server`.
    pub fn away(&self) -> u64 {
        self.away.load(Ordering::Relaxed)
    }

    /// The reads of the log's file the group's handle has made: entries older than its cache, a learner out of step
    /// lacked (goal 11's audit, row B21). `/healthz/server`.
    pub fn log_reads(&self) -> u64 {
        self.log_reads.load(Ordering::Relaxed)
    }

    /// The group's messages to the other members, as they come: the member, and the message.
    pub fn outgoing(&self) -> crate::memory::queue::Receiver<(u64, Vec<u8>)> {
        self.outgoing.clone()
    }

    /// A message to this member from another (its bytes as [`Group::outgoing`] gave them there).
    pub fn step(&self, bytes: &[u8]) -> anyhow::Result<()> {
        let m = Message::decode(bytes).map_err(|e| anyhow::anyhow!("a cluster group message that doesn't read: {e:?}"))?;
        self.tx.try_send(Request::Step(Box::new(m))).map_err(|_| anyhow::anyhow!("the cluster group is busy or stopped"))?;
        self.thread.unpark();
        Ok(())
    }

    /// The learners the group should have: each runner holding a replica (the server's member).
    /// Learners stay non-voting by default on the star `AgentMsg::Cluster` link; P3 multi-voter
    /// promotion activates only when [`Self::set_multi_voter`] is explicitly enabled over a
    /// peer-to-peer cluster Raft transport.
    pub fn learners(&self, members: BTreeSet<u64>) {
        if self.tx.try_send(Request::Learners(members)).is_ok() {
            self.thread.unpark();
        }
    }

    /// Enable or disable P3 automatic 3-voter promotion via `ConfChangeV2`.
    /// Must only be enabled when peer-to-peer cluster Raft message routing delivers frames
    /// between any pair of voters (not star-only `AgentMsg::Cluster` to `SERVER = 1`).
    pub fn set_multi_voter(&self, enabled: bool) {
        if self.tx.try_send(Request::MultiVoter(enabled)).is_ok() {
            self.thread.unpark();
        }
    }

    /// Marks or clears `member` as a non-electable stateless witness voter in this member's view
    /// (re-applied automatically on reopen and after every membership change).
    pub fn set_peer_witness(&self, member: u64, witness: bool) {
        if self.tx.try_send(Request::PeerWitness(member, witness)).is_ok() {
            self.thread.unpark();
        }
    }

    /// Whether leader/term flapping is currently flagged by [`FlappingDetector`] (observability only).
    pub fn is_flapping(&self) -> bool {
        self.flapping_active.load(Ordering::Acquire)
    }

    /// Cumulative term/leader transitions observed by [`FlappingDetector`].
    pub fn flapping_transitions(&self) -> u64 {
        self.flapping_transitions.load(Ordering::Acquire)
    }

    /// Physical peer IDs currently flagged [`hyper_liveness::GroupState::Wedged`] by [`GroupHealth`].
    pub fn wedged_peers(&self) -> Vec<u64> {
        self.wedged_peers.lock().clone()
    }

    /// Current committed cluster Raft voting members (P3).
    pub fn voters(&self) -> Vec<u64> {
        self.point.lock().1.voters.clone()
    }

    /// Whether this peer node is currently the committed cluster Raft leader (P3/P4).
    pub fn is_leader(&self) -> bool {
        self.leading.load(Ordering::Acquire)
    }

    /// P4 leased singleton gate: returns true iff this node holds active cluster Raft leadership
    /// backed by a recent quorum confirmation within the group's derived election span (never a
    /// stale partitioned local `is_leader()` flag).
    pub fn holds_singleton_lease(&self) -> bool {
        if !self.is_leader() || self.stopped.lock().is_some() {
            return false;
        }
        let confirmed = self.lease_confirmed_ns.load(Ordering::Acquire);
        if confirmed == 0 {
            return false;
        }
        if self.voter_count.load(Ordering::Acquire) <= 1 {
            return true;
        }
        let now = hyper_rt::machine::clock::shard_clock_ns();
        let window = self.lease_window_ns.load(Ordering::Acquire);
        now.saturating_sub(confirmed) <= window
    }

    /// Actively confirm cluster Raft leadership via a linearizable quorum `ReadIndex` round,
    /// refreshing the P4 singleton lease timestamp on success.
    pub fn confirm_singleton_lease(&self, within: Duration) -> bool {
        if !self.is_leader() || self.stopped.lock().is_some() {
            return false;
        }
        let (reply, answer) = mpsc::sync_channel(1);
        if self.tx.try_send(Request::ConfirmLease(reply)).is_err() {
            return false;
        }
        self.thread.unpark();
        matches!(answer.recv_timeout(within), Ok(true))
    }

    /// Current monotonic singleton lease epoch (the committed cluster Raft term while leasing).
    pub fn singleton_epoch(&self) -> Option<u64> {
        self.holds_singleton_lease().then(|| self.term.load(Ordering::Acquire))
    }

    /// A member no link reaches now (its runner is away).
    pub fn unreachable(&self, member: u64) {
        if self.tx.try_send(Request::Unreachable(member)).is_ok() {
            self.thread.unpark();
        }
    }

    /// The number the next write commits with (the store's writes come one at a time).
    pub fn next_seq(&self) -> u64 {
        self.seq.load(Ordering::SeqCst) + 1
    }

    /// Write `seq` (committed to kiln.db) and its change, for the log: it goes in its turn, after
    /// the writes before it; past [`QUEUED`] waiting, this waits too.
    pub fn append(&self, seq: u64, change: Change) {
        self.seq.store(seq, Ordering::SeqCst);
        if self.tx.send(Request::Append(seq, change)).is_err() {
            tracing::error!(seq, "the cluster group has stopped: a write kiln.db holds isn't in its log");
        }
        self.thread.unpark();
    }

    /// Waits until every change sent is in the log and applied (tests; a clean stop).
    pub fn flush(&self) -> anyhow::Result<()> {
        let (reply, answer) = mpsc::sync_channel(1);
        self.tx.send(Request::Flush(reply)).map_err(|_| anyhow::anyhow!("the cluster group stopped"))?;
        self.thread.unpark();
        match answer.recv() {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => bail!("{e}"),
            Err(_) => bail!("the cluster group stopped before it answered"),
        }
    }

    /// A checkpoint of the log as this member applied it: the SHA-256 (hex) of the leaves of
    /// entries `from + 1` to `to` ([`Leaves::digest`]), or why it can't say (docs/ci.md W27-R08).
    pub fn digest(&self, from: u64, to: u64) -> Result<String, Short> {
        // Copied under the lock and hashed once it's let go: the group's thread takes it to add each entry's leaf as it
        // applies, and waits a copy's time at the most, not a hash's (goal 9, plan 01a1a87b2cec step 3: a period's
        // leaves are up to 2 MiB).
        let stretch = self.leaves.lock().stretch(from, to)?;
        Ok(digest_of(&stretch))
    }

    /// The entry this member's leaves start after: it checks the log's checkpoints from there.
    pub fn leaves_from(&self) -> u64 {
        self.leaves.lock().base()
    }

    /// A learner's: its replica copied again now, over what it applied, once a checkpoint of the
    /// log didn't match what it holds (docs/ci.md W27-R08): an entry came changed. Waits until the
    /// copy is in. One that can't be taken stops the group, saying why, and the replica is copied
    /// again as its learner starts again.
    pub fn copy_again(&self) -> anyhow::Result<()> {
        let (reply, answer) = mpsc::sync_channel(1);
        self.tx.send(Request::CopyAgain(reply)).map_err(|_| anyhow::anyhow!("the cluster group stopped"))?;
        self.thread.unpark();
        match answer.recv() {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => bail!("{e}"),
            Err(_) => bail!("the cluster group stopped before it answered"),
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        self.tx.send(Request::Stop).ok();
        self.thread.unpark();
        if let Some(j) = self.join.take() {
            j.join().ok();
        }
    }
}

/// What waits to go into the log, in order, while it has no room. A replica stalled for room
/// refuses every proposal and makes again only the writes it had taken, so a write the store sent
/// then would be in kiln.db and never in the log, and every learner would need a new copy of the
/// database for it. So each part and barrier is offered from here, oldest first, and nothing goes
/// before one the log had no room for.
#[derive(Default)]
struct Held {
    items: std::collections::VecDeque<Item>,
    /// The parts' bytes.
    bytes: u64,
}

/// A thing for the log: a write's part (its `seq` and the entry's bytes), or a barrier (its id).
enum Item {
    Part(u64, Vec<u8>),
    Barrier(u64),
}

/// What an [`Item`] was, to say what became of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum What {
    Part(u64),
    Barrier(u64),
}

/// Where held items go: the replica (a stand-in in tests).
trait Proposer {
    /// Whether it takes a proposal now (a replica stalled for room refuses each).
    fn room(&self) -> bool;
    /// Proposes `item`; an error is a refusal for good, not for room.
    fn offer(&mut self, item: Item) -> Result<(), String>;
}

impl Proposer for Member {
    fn room(&self) -> bool {
        !self.is_stalled()
    }

    fn offer(&mut self, item: Item) -> Result<(), String> {
        let proposed = match item {
            Item::Part(_, data) => self.propose(Vec::new(), data),
            Item::Barrier(id) => self.propose(id.to_le_bytes().to_vec(), Vec::new()),
        };
        proposed.map_err(|e| format!("{e:?}"))
    }
}

impl Item {
    fn what(&self) -> What {
        match self {
            Item::Part(seq, _) => What::Part(*seq),
            Item::Barrier(id) => What::Barrier(*id),
        }
    }

    fn bytes(&self) -> u64 {
        match self {
            Item::Part(_, data) => data.len() as u64,
            Item::Barrier(_) => 0,
        }
    }
}

impl Held {
    fn push(&mut self, item: Item) {
        self.bytes = self.bytes.saturating_add(item.bytes());
        self.items.push_back(item);
    }

    /// Offers what's held to `to`, oldest first, while it has room: what it refused for good, and
    /// why.
    fn drain(&mut self, to: &mut impl Proposer) -> Vec<(What, String)> {
        let mut refused = Vec::new();
        while to.room() {
            let Some(item) = self.items.pop_front() else { break };
            self.bytes = self.bytes.saturating_sub(item.bytes());
            let what = item.what();
            if let Err(why) = to.offer(item) {
                refused.push((what, why.clone()));
                // A write goes into the log whole or not at all: its parts after a refused one go
                // too, so a learner meets its absence as a gap in the writes' numbers.
                if let What::Part(seq) = what {
                    while matches!(self.items.front(), Some(Item::Part(s, _)) if *s == seq) {
                        if let Some(rest) = self.items.pop_front() {
                            self.bytes = self.bytes.saturating_sub(rest.bytes());
                            refused.push((rest.what(), why.clone()));
                        }
                    }
                }
            }
        }
        refused
    }

    /// Everything held, given up (the group failed, or stopped with no room).
    fn give_up(&mut self) -> Vec<What> {
        self.bytes = 0;
        self.items.drain(..).map(|i| i.what()).collect()
    }
}

/// Membership transition step in flight during [`Driver::reconcile`].
#[derive(Clone, Debug, PartialEq, Eq)]
enum ConfStep {
    AddLearner(u64),
    Remove(u64),
    PromoteVoters(Vec<u64>),
    DemoteLearner(u64),
    /// Atomic `3 -> 3` swap: promote `promote` and remove `remove` in one joint change.
    SwapRemove { remove: u64, promote: u64 },
    /// Atomic `N -> 1` shrink: remove `removed` voters and demote `demoted` voters to learners.
    ShrinkToOne { removed: Vec<u64>, demoted: Vec<u64> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct InFlightConf {
    step: ConfStep,
    started_at: Instant,
}

impl InFlightConf {
    fn is_done(&self, conf: &ConfState) -> bool {
        if !conf.voters_outgoing.is_empty() {
            return false;
        }
        match &self.step {
            ConfStep::AddLearner(member) => conf.learners.contains(member) || conf.voters.contains(member),
            ConfStep::Remove(member) => !conf.learners.contains(member) && !conf.voters.contains(member),
            ConfStep::PromoteVoters(members) => members.iter().all(|m| conf.voters.contains(m)),
            ConfStep::DemoteLearner(member) => conf.learners.contains(member) && !conf.voters.contains(member),
            ConfStep::SwapRemove { remove, promote } => {
                !conf.voters.contains(remove) && !conf.learners.contains(remove) && conf.voters.contains(promote)
            }
            ConfStep::ShrinkToOne { removed, demoted } => {
                removed.iter().all(|m| !conf.voters.contains(m) && !conf.learners.contains(m))
                    && demoted.iter().all(|m| !conf.voters.contains(m) && conf.learners.contains(m))
            }
        }
    }
}

/// Everything needed to perform a bounded fenced-replica reopen after a transient `drive()` error.
struct ReopenContext {
    db: PathBuf,
    dir: PathBuf,
    member_id: u64,
    members_cap: usize,
    fetch: Option<Fetch>,
    witness: bool,
    seq: Arc<AtomicU64>,
    leaves: Arc<Mutex<Leaves>>,
}

struct Driver {
    /// Active `(replica, log)` pair; `replica` MUST precede `log` so it drops first, and `Option`
    /// allows closing both handles cleanly BEFORE reopening on Windows.
    member: Option<(Member, Log<DeviceFile>)>,
    reopen_ctx: ReopenContext,
    reopen_failures: u32,
    waker: Waker,
    rx: mpsc::Receiver<Request>,
    /// Proposals answered once applied: the barrier and flushes.
    pending: std::collections::HashMap<u64, mpsc::SyncSender<Result<(), String>>>,
    /// Quorum ReadIndex lease confirmations waiting on `out.reads`.
    pending_reads: std::collections::HashMap<u64, mpsc::SyncSender<bool>>,
    next: u64,
    membership: Option<crate::convo::liveness::Membership>,
    evidence: Arc<Mutex<crate::convo::liveness::Inbox>>,
    subscription: Option<crate::liveness::Subscription>,
    /// What was applied at the last compaction, or where the log started as it opened.
    since: u64,
    /// kiln.db's bytes as last read ([`Driver::retain`]).
    image: u64,
    /// Progress watermark & exponential backoff state for [`Driver::retain`].
    compact_watermark: u64,
    compact_failures: u32,
    compact_retry_after: Option<Instant>,
    /// Why the group can't take writes, once it can't.
    broken: Option<String>,
    /// Last observed `seq`, so `applied_changed` wakes on `seq` progress too.
    last_seq: u64,
    /// The last entry applied, for the store to say.
    applied: Arc<AtomicU64>,
    /// Broadcast event woken whenever `applied`, `seq`, or `stopped` changes.
    applied_changed: Arc<crate::rt::Changed>,
    /// The last entry applied with its term, and the configuration there (for copies).
    point: Arc<Mutex<(Point, ConfState)>>,
    /// Where the log starts, for [`Group::log_start`].
    log_start: Arc<AtomicU64>,
    /// The group's messages to the other members.
    outgoing: crate::memory::queue::Sender<(u64, Vec<u8>)>,
    /// Why it stopped, for [`Group::stopped`].
    stopped: Arc<Mutex<Option<String>>>,
    /// Its term while it leads, for [`Group::term`].
    term: Arc<AtomicU64>,
    /// Whether this member currently leads the cluster group, for [`Group::is_leader`].
    leading: Arc<AtomicBool>,
    /// Current committed voter count.
    voter_count: Arc<AtomicU64>,
    /// Monotonic `shard_clock_ns` of the latest quorum confirmation (ReadIndex or quorum commit).
    lease_confirmed_ns: Arc<AtomicU64>,
    /// Derived quorum freshness window (nanoseconds).
    lease_window_ns: Arc<AtomicU64>,
    /// Highest durable commit index observed while leading (tracks multi-voter quorum progress).
    last_quorum_commit: u64,
    /// Explicit opt-in for P3 multi-voter promotion (default false on star `AgentMsg::Cluster`).
    multi_voter: bool,
    /// The server's member (the group's leader), or a runner's learner/witness.
    server: bool,
    /// The learners the group should have, once the server has said.
    wanted: Option<BTreeSet<u64>>,
    /// A membership change under way (supports multi-member atomic swaps and shrinks).
    changing: Option<InFlightConf>,
    /// Partition-safe eviction limiter + no-even-cliff configuration guard.
    quorum_guard: QuorumGuard,
    /// Earliest monotonic timestamp (`now_liveness`) when eviction budget next permits an eviction.
    eviction_retry_ns: Option<u64>,
    /// Single observability-only flapping detector for this group (preserved across
    /// `bind_liveness` and calibrated with `membership.election()`).
    flapping: Option<FlappingDetector>,
    was_flapping: bool,
    flapping_active: Arc<AtomicBool>,
    flapping_transitions: Arc<AtomicU64>,
    wedged_peers: Arc<Mutex<Vec<u64>>>,
    /// External peer-role metadata for non-electable stateless witness voters.
    witness_peers: BTreeSet<u64>,
    /// Last observed voter list so witness marks are re-applied whenever membership changes.
    last_conf_voters: Vec<u64>,

    /// Writes' parts and barriers waiting for room in the log, in order.
    held: Held,
    /// The learners out of step now, the server's, for [`Group::away`].
    away: Arc<AtomicU64>,
    /// The reads of the log's file the group's handle made, for [`Group::log_reads`].
    log_reads: Arc<AtomicU64>,
    #[cfg(test)]
    inject_drive_failures: Arc<std::sync::atomic::AtomicU32>,
    #[cfg(test)]
    reopens: Arc<std::sync::atomic::AtomicU32>,
    #[cfg(test)]
    in_recovery_backoff: Arc<AtomicBool>,
    #[cfg(test)]
    pause_recovery_backoff: Arc<AtomicBool>,
    #[cfg(test)]
    deferred_copy_agains_seen: Arc<std::sync::atomic::AtomicU32>,
}

impl Driver {
    fn now(&self) -> u64 {
        hyper_rt::machine::clock::shard_clock_ns()
    }

    /// Monotonic clock aligned with `membership.shared.now_ns()` when liveness is bound (so
    /// `set_test_clock` drives `QuorumGuard`, `FlappingDetector`, and `GroupHealth` in lockstep).
    fn now_liveness(&self) -> u64 {
        self.membership
            .as_ref()
            .map_or_else(|| self.now(), |m| m.shared.now_ns())
    }

    fn sync_timing_windows(&mut self) {
        if let Some(span) = self.membership.as_ref().and_then(|m| m.election()) {
            self.quorum_guard.limiter_mut().set_window(
                span.saturating_mul(crate::convo::liveness::EVICTION_WINDOW_MULTIPLIER),
            );
            if let Some(flapping) = &mut self.flapping {
                flapping.set_window(
                    span.saturating_mul(crate::convo::liveness::FLAPPING_SPAN_MULTIPLIER),
                );
            }
        }
    }

    fn sync_peer_witnesses(&mut self) {
        if self.witness_peers.is_empty() {
            return;
        }
        let Some((replica, _)) = self.member.as_mut() else { return };
        let conf = replica.configuration().clone();
        for &peer in &self.witness_peers {
            if conf.voters.contains(&peer) || conf.voters_outgoing.contains(&peer) {
                let _ = replica.set_peer_witness(peer, true);
            }
        }
    }

    fn observe_health_and_flapping(&mut self) {
        self.sync_timing_windows();
        let Some((replica, _)) = self.member.as_ref() else { return };
        let (term, leader) = (replica.term(), replica.leader());
        let now_ns = self.now_liveness();
        let report = self.flapping.as_mut().map(|f| f.observe(now_ns, term, leader));
        if let Some(rep) = report {
            if rep.flapping && !self.was_flapping {
                tracing::warn!(
                    transitions_in_window = rep.transitions_in_window,
                    total_transitions = rep.total_transitions,
                    term = rep.last_term,
                    leader = rep.last_leader,
                    "cluster group leader/term flapping detected"
                );
            } else if !rep.flapping && self.was_flapping {
                tracing::info!(
                    total_transitions = rep.total_transitions,
                    term = rep.last_term,
                    leader = rep.last_leader,
                    "cluster group leader/term flapping cleared"
                );
            }
            self.was_flapping = rep.flapping;
            self.flapping_active.store(rep.flapping, Ordering::Release);
            self.flapping_transitions.store(rep.total_transitions, Ordering::Release);
        }
        if let Some(m) = &mut self.membership {
            let _ = m.poll_group_health(replica);
            *self.wedged_peers.lock() = m.wedged_peers();
        }
    }

    fn replica(&self) -> anyhow::Result<&Member> {
        self.member.as_ref().map(|(r, _)| r).context("cluster replica unavailable")
    }

    fn replica_mut(&mut self) -> anyhow::Result<&mut Member> {
        self.member.as_mut().map(|(r, _)| r).context("cluster replica unavailable")
    }

    fn notify_progress(&self) {
        self.applied_changed.notify();
    }

    fn apply_bind(&mut self, stream: Arc<crate::liveness::Shared>, bootstrap: u64, answer: mpsc::SyncSender<Result<(), String>>) {
        self.subscription.take();
        self.membership.take();
        // A callback already in flight on the retired subscription can
        // only write into the old evidence queue.
        self.evidence = Arc::default();
        let evidence = self.evidence.clone();
        let thread = thread::current();
        self.subscription = Some(stream.subscribe(Arc::new(move |event| {
            if evidence.lock().push(event) {
                thread.unpark();
            }
        })));
        let mut membership = crate::convo::liveness::Membership::new_with_capacity(
            stream,
            0,
            Some((SERVER, bootstrap)),
            self.server,
            self.reopen_ctx.members_cap,
        );
        let result = match self.member.as_mut() {
            Some((replica, _)) => membership.reconcile(replica, true).map(|_| ()).map_err(|e| e.to_string()),
            None => Err("cluster replica unavailable".to_owned()),
        };
        self.membership = Some(membership);
        self.sync_timing_windows();
        let _ = answer.send(result);
    }

    /// Drops the fenced replica & log handles completely before reopening from disk, reusing the
    /// shared `seq` and `leaves` state, then re-elects if running as server.
    fn reopen(&mut self) -> anyhow::Result<()> {
        self.leading.store(false, Ordering::Release);
        self.lease_confirmed_ns.store(0, Ordering::Release);
        // Drop replica BEFORE log handle, closing the file before reopening (mandatory on Windows).
        drop(self.member.take());
        // W27-R08: if a learner's database copy was unmarked (e.g. after custody divergence or
        // external tampering), NEVER reopen it as healthy.
        if self.reopen_ctx.fetch.is_some() && !holds_a_copy(&self.reopen_ctx.db) {
            bail!("learner database copy is unmarked; refusing to reopen diverged replica");
        }
        let (mut replica, log, _, _, initial_applied, initial_conf) = open_replica_handles(
            &self.reopen_ctx.db,
            &self.reopen_ctx.dir,
            self.reopen_ctx.member_id,
            self.reopen_ctx.members_cap,
            self.reopen_ctx.fetch.clone(),
            self.reopen_ctx.witness,
            Some((self.reopen_ctx.seq.clone(), self.reopen_ctx.leaves.clone())),
        )
        .map_err(|e| match e {
            Opening::LogPastCopy => anyhow::anyhow!("cluster log starts past database copy on reopen"),
            Opening::Failed(err) => err,
        })?;
        if let Some(m) = &mut self.membership {
            m.reconcile(&mut replica, true).map_err(|e| anyhow::anyhow!("reconciling membership on reopen: {e}"))?;
        }
        self.last_conf_voters = replica.configuration().voters.clone();
        *self.point.lock() = (initial_applied, initial_conf);
        self.member = Some((replica, log));
        self.sync_peer_witnesses();
        self.sync_timing_windows();
        self.compact_watermark = 0;
        self.compact_failures = 0;
        self.compact_retry_after = None;
        self.changing = None;
        if self.server {
            self.lead()?;
            if let Ok(r) = self.replica() {
                self.term.fetch_max(r.term(), Ordering::SeqCst);
            }
        } else {
            self.drive_once()?;
        }
        self.since = self.replica_mut().ok().and_then(|r| r.log_mut().bounds().ok()).map_or(0, |(start, _)| start.index);
        #[cfg(test)]
        self.reopens.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Bounded fenced-replica reopen with jittered exponential backoff; returns `Err` only after
    /// exhausting [`MAX_REOPEN_ATTEMPTS`] consecutive failures, on stop request, or if a deferred
    /// W27-R08 `Request::CopyAgain` fails after reopen (setting `*fatal = true` and unmarking the
    /// database so it is never reopened as healthy).
    fn recover_from_error(&mut self, err: &anyhow::Error, stopping: &mut Option<Instant>, fatal: &mut bool) -> Result<(), String> {
        // Immediately drop the fenced replica BEFORE entering backoff so incoming `Request::Append`
        // calls remain safely buffered in `self.held` (instead of draining into a fenced replica
        // that is about to be discarded) and are proposed in exact `seq` order once reopened.
        self.leading.store(false, Ordering::Release);
        self.lease_confirmed_ns.store(0, Ordering::Release);
        drop(self.member.take());
        let mut deferred_binds: Vec<(Arc<crate::liveness::Shared>, u64, mpsc::SyncSender<Result<(), String>>)> = Vec::new();
        let mut deferred_copy_agains: Vec<mpsc::SyncSender<Result<(), String>>> = Vec::new();
        let mut last_err = format!("{err:#}");
        loop {
            self.reopen_failures = self.reopen_failures.saturating_add(1);
            if self.reopen_failures > MAX_REOPEN_ATTEMPTS {
                for (_, _, answer) in deferred_binds {
                    let _ = answer.send(Err(format!("the cluster group stopped during recovery: {last_err}")));
                }
                if !deferred_copy_agains.is_empty() {
                    // W27-R08: unmark the diverged database BEFORE replying Err so next start re-copies.
                    unmark_db(&self.reopen_ctx.db);
                    *fatal = true;
                    for reply in deferred_copy_agains {
                        let _ = reply.send(Err(format!("the cluster group stopped during recovery: {last_err}")));
                    }
                }
                return Err(last_err);
            }
            let delay = jittered_backoff(REOPEN_BASE, REOPEN_MAX, self.reopen_failures - 1, self.now());
            tracing::warn!(
                attempt = self.reopen_failures,
                max_attempts = MAX_REOPEN_ATTEMPTS,
                ?delay,
                error = %last_err,
                "cluster group hit transient error; backing off before fenced replica reopen"
            );
            let until = Instant::now() + delay;
            #[cfg(test)]
            self.in_recovery_backoff.store(true, Ordering::Release);
            loop {
                while let Ok(req) = self.rx.try_recv() {
                    match req {
                        Request::Append(seq, change) => self.append(seq, change),
                        Request::Flush(reply) => {
                            let _ = reply.send(Err("the cluster group is recovering; retry".to_owned()));
                        }
                        Request::ConfirmLease(reply) => {
                            let _ = reply.send(false);
                        }
                        Request::Bind(stream, bootstrap, answer) => {
                            deferred_binds.push((stream, bootstrap, answer));
                        }
                        Request::CopyAgain(reply) => {
                            deferred_copy_agains.push(reply);
                            #[cfg(test)]
                            self.deferred_copy_agains_seen.fetch_add(1, Ordering::Release);
                        }
                        Request::Learners(members) => self.wanted = Some(members),
                        Request::MultiVoter(enabled) => self.multi_voter = enabled,
                        Request::PeerWitness(member, is_witness) => {
                            if is_witness {
                                self.witness_peers.insert(member);
                            } else {
                                self.witness_peers.remove(&member);
                            }
                        }
                        Request::Stop => {
                            #[cfg(test)]
                            self.in_recovery_backoff.store(false, Ordering::Release);
                            *stopping = Some(Instant::now());
                            for (_, _, answer) in deferred_binds {
                                let _ = answer.send(Err(format!("the cluster group stopped during recovery: {last_err}")));
                            }
                            if !deferred_copy_agains.is_empty() {
                                unmark_db(&self.reopen_ctx.db);
                                *fatal = true;
                                for reply in deferred_copy_agains {
                                    let _ = reply.send(Err(format!("the cluster group stopped during recovery: {last_err}")));
                                }
                            }
                            return Err(last_err);
                        }
                        _ => {}
                    }
                }
                let paused = {
                    #[cfg(test)]
                    {
                        self.pause_recovery_backoff.load(Ordering::Acquire)
                    }
                    #[cfg(not(test))]
                    {
                        false
                    }
                };
                let rem = until.saturating_duration_since(Instant::now());
                if rem.is_zero() && !paused {
                    break;
                }
                thread::park_timeout(if rem.is_zero() { Duration::from_millis(5) } else { rem.min(Duration::from_millis(20)) });
            }
            #[cfg(test)]
            self.in_recovery_backoff.store(false, Ordering::Release);
            match self.reopen() {
                Ok(()) => {
                    tracing::info!(attempt = self.reopen_failures, "cluster group recovered via fenced replica reopen");
                    for (stream, bootstrap, answer) in deferred_binds {
                        self.apply_bind(stream, bootstrap, answer);
                    }
                    if !deferred_copy_agains.is_empty() {
                        let took = match self.replica_mut() {
                            Ok(r) => {
                                let res = r.machine_mut().copy_again("entries that came changed").map_err(|e| e.0.to_owned());
                                if res.is_err() {
                                    r.machine_mut().unmark();
                                }
                                res
                            }
                            Err(e) => {
                                unmark_db(&self.reopen_ctx.db);
                                Err(format!("{e:#}"))
                            }
                        };
                        match took {
                            Ok(()) => {
                                for reply in deferred_copy_agains {
                                    let _ = reply.send(Ok(()));
                                }
                            }
                            Err(why) => {
                                *fatal = true;
                                for reply in deferred_copy_agains {
                                    let _ = reply.send(Err(why.clone()));
                                }
                                return Err(format!("a checkpoint of the log didn't match what this replica holds, and {why}"));
                            }
                        }
                    }
                    return Ok(());
                }
                Err(re) => {
                    last_err = format!("{re:#}");
                }
            }
        }
    }

    fn run(&mut self, ready: mpsc::Sender<Result<(), Opening>>) {
        if self.server {
            if let Err(e) = self.lead() {
                ready.send(Err(Opening::Failed(e))).ok();
                return;
            }
            if let Ok(r) = self.replica() {
                self.term.fetch_max(r.term(), Ordering::SeqCst);
            }
            if let Ok(r) = self.replica_mut() {
                r.machine_mut().opened();
            }
        } else if let Err(e) = self.drive() {
            ready.send(Err(Opening::Failed(e))).ok();
            return;
        }
        // What the log holds as it opens counts as come since its last compaction.
        self.since = self.replica_mut().ok().and_then(|r| r.log_mut().bounds().ok()).map_or(0, |(start, _)| start.index);
        ready.send(Ok(())).ok();
        let mut stopping: Option<Instant> = None;
        let mut verdicts=Vec::new();
        loop {
            // A copy a learner couldn't take over entries that came changed: its group stops fatally.
            let mut failed: Option<anyhow::Error> = None;
            let mut fatal = false;
            if let Some(m) = &mut self.membership
                && let Some((replica, _)) = self.member.as_mut()
            {
                self.evidence.lock().take(&mut verdicts);
                for ev in verdicts.drain(..) {
                    let applied = match ev {
                        crate::liveness::Event::Change(c) => m.belief(replica, c).map_err(anyhow::Error::from),
                        crate::liveness::Event::Timing(p) if m.peers.iter().any(|pair| pair.1 == p) => {
                            let r = m.measure(replica);
                            if r.is_ok() {
                                let _ = m.poll_group_health(replica);
                                *self.wedged_peers.lock() = m.wedged_peers();
                            }
                            r
                        }
                        crate::liveness::Event::LocalDisk => {
                            let witness_peers = &self.witness_peers;
                            m.yield_stalled_log(replica, |peer| !witness_peers.contains(&peer))
                                .map(|_| ())
                                .map_err(anyhow::Error::from)
                        }
                        crate::liveness::Event::Ready => m.reconcile(replica, true).map(|_| ()),
                        _ => Ok(()),
                    };
                    if let Err(error) = applied { failed = Some(error); break; }
                }
            }
            while let Ok(req) = self.rx.try_recv() {
                match req {
                    Request::Append(seq, change) => self.append(seq, change),
                    Request::Flush(reply) => self.barrier(reply),
                    Request::Step(m) => {
                        if let Ok(r) = self.replica_mut()
                            && let Err(e) = r.step(*m)
                        {
                            tracing::debug!("a cluster group message wasn't taken: {e:?}");
                        }
                    }
                    Request::Learners(members) => self.wanted = Some(members),
                    Request::MultiVoter(enabled) => self.multi_voter = enabled,
                    Request::PeerWitness(member, is_witness) => {
                        if is_witness {
                            self.witness_peers.insert(member);
                        } else {
                            self.witness_peers.remove(&member);
                        }
                        if let Ok(r) = self.replica_mut() {
                            let _ = r.set_peer_witness(member, is_witness);
                        }
                    }
                    Request::ConfirmLease(reply) => {
                        if !self.replica().is_ok_and(Member::is_leader) || self.broken.is_some() {
                            let _ = reply.send(false);
                        } else {
                            let id = self.next;
                            self.next = self.next.wrapping_add(1);
                            match self.replica_mut().and_then(|r| r.read(id.to_le_bytes().to_vec()).map_err(|e| anyhow::anyhow!("{e:?}"))) {
                                Ok(()) => {
                                    self.pending_reads.insert(id, reply);
                                }
                                Err(_) => {
                                    let _ = reply.send(false);
                                }
                            }
                        }
                    }
                    Request::Unreachable(member) => {
                        if let Ok(r) = self.replica_mut() {
                            r.report_unreachable(member).ok();
                        }
                    }
                    Request::Bind(stream, bootstrap, answer) => {
                        self.apply_bind(stream, bootstrap, answer);
                    }
                    Request::Beat => {
                        if self.server
                            && let Ok(r) = self.replica_mut()
                            && !r.configuration().learners.is_empty()
                        {
                            r.beat().ok();
                        }
                    }
                    Request::CopyAgain(reply) => {
                        let took = match self.replica_mut() {
                            Ok(r) => {
                                let res = r.machine_mut().copy_again("entries that came changed").map_err(|e| e.0.to_owned());
                                if let Err(why) = &res {
                                    // W27-R08: what the replica holds isn't what the server logged.
                                    // Unmark and stop fatally (never reopen diverged state as healthy).
                                    r.machine_mut().unmark();
                                    failed = Some(anyhow::anyhow!("a checkpoint of the log didn't match what this replica holds, and {why}"));
                                    fatal = true;
                                }
                                res
                            }
                            Err(e) => Err(format!("{e:#}")),
                        };
                        reply.send(took).ok();
                    }
                    Request::Stop if stopping.is_none() => {
                        // What was sent before goes into the log first (the server's; a learner
                        // proposes nothing).
                        if self.server {
                            let (reply, _answer) = mpsc::sync_channel(1);
                            self.barrier(reply);
                        }
                        stopping = Some(Instant::now());
                    }
                    Request::Stop => {}
                }
            }
            if let Err(e) = failed.map_or_else(|| self.drive(), Err) {
                for (_, reply) in self.pending.drain() {
                    reply.send(Err(format!("the cluster group hit a transient error: {e:#}"))).ok();
                }
                for (_, reply) in self.pending_reads.drain() {
                    reply.send(false).ok();
                }
                self.leading.store(false, Ordering::Release);
                self.lease_confirmed_ns.store(0, Ordering::Release);
                let mut reason = format!("{e:#}");
                if !fatal && stopping.is_none() {
                    match self.recover_from_error(&e, &mut stopping, &mut fatal) {
                        Ok(()) => continue,
                        Err(why) => reason = why,
                    }
                }
                tracing::error!(attempts = self.reopen_failures, fatal, "the cluster group stopped: {reason}");
                self.broken = Some(reason.clone());
                *self.stopped.lock() = Some(reason.clone());
                self.notify_progress();
                for what in self.held.give_up() {
                    if let What::Part(seq) = what {
                        tracing::error!(seq, "a write kiln.db holds isn't in the cluster log: {reason}");
                    }
                }
                // What the store sends from now on can't be logged: take it and say so.
                while let Ok(req) = self.rx.recv() {
                    match req {
                        Request::Flush(reply) => {
                            reply.send(Err(format!("the cluster group failed: {reason}"))).ok();
                        }
                        Request::ConfirmLease(reply) => {
                            reply.send(false).ok();
                        }
                        Request::Bind(_, _, answer) => {
                            let _ = answer.send(Err(format!("the cluster group failed: {reason}")));
                        }
                        Request::CopyAgain(reply) => {
                            if self.reopen_ctx.fetch.is_some() {
                                unmark_db(&self.reopen_ctx.db);
                            }
                            let _ = reply.send(Err(format!("the cluster group failed: {reason}")));
                        }
                        Request::Stop => return,
                        _ => {}
                    }
                }
                return;
            }
            if self.reopen_failures > 0 {
                tracing::info!(recovered_after = self.reopen_failures, "cluster group recovered cleanly");
                self.reopen_failures = 0;
            }
            let was_changing = self.changing.clone();
            self.observe_health_and_flapping();
            let (is_leader, voters_len, cur_term, committed, away_count, asked_reads, bounds_start) = match self.replica_mut() {
                Ok(r) => (
                    r.is_leader(),
                    u64::try_from(r.configuration().voters.len()).unwrap_or(u64::MAX),
                    r.term(),
                    r.durable_commit(),
                    kiln_obs::group::away(r),
                    r.log().handle().asked(),
                    r.log_mut().bounds().ok().map(|(start, _)| start.index),
                ),
                Err(_) => continue,
            };
            self.voter_count.store(voters_len, Ordering::Release);
            if let Some(span) = self.membership.as_ref().and_then(|m| m.election()) {
                self.lease_window_ns.store(u64::try_from(span.as_nanos()).unwrap_or(u64::MAX), Ordering::Release);
            }
            self.leading.store(is_leader, Ordering::Release);
            if is_leader {
                // A new term while it leads (a leader again, elected anew): the CI engine's next
                // epoch (docs/ci.md W05-R25).
                self.term.fetch_max(cur_term, Ordering::SeqCst);
                if voters_len <= 1 || committed > self.last_quorum_commit {
                    self.last_quorum_commit = committed;
                    self.lease_confirmed_ns.store(self.now(), Ordering::Release);
                }
                self.away.store(away_count, Ordering::Relaxed);
                self.reconcile();
            } else {
                self.on_step_down(away_count);
            }
            self.log_reads.store(asked_reads, Ordering::Relaxed);
            if let Some(start_idx) = bounds_start {
                self.log_start.store(start_idx, Ordering::SeqCst);
            }
            let before_compaction = self.since;
            self.retain();
            // A proposed configuration or newly admitted work needs a drive before parking.
            let was_held = self.held.items.len();
            self.propose_held();
            if was_changing != self.changing || before_compaction != self.since || was_held != self.held.items.len() { continue; }
            if let Some(since) = stopping {
                if since.elapsed() >= STOP_PATIENCE {
                    self.give_up_held("the log had no room before the group stopped");
                    for (_, reply) in self.pending.drain() {
                        let _ = reply.send(Err("database group stopped before its durable commit was confirmed".to_owned()));
                    }
                }
                if self.pending.is_empty() {
                    if let Ok(r) = self.replica_mut() {
                        if r.is_witness() {
                            let conf = r.configuration().clone();
                            let applied = r.applied();
                            let _ = r.machine_mut().install_configuration(applied, &conf);
                        } else {
                            r.machine_mut().persist().ok();
                        }
                    }
                    return;
                }
            }
            if let Some(wait) = self.next_park_wait(stopping) {
                thread::park_timeout(wait);
            } else {
                thread::park();
            }
        }
    }

    fn on_step_down(&mut self, away_count: u64) {
        self.lease_confirmed_ns.store(0, Ordering::Release);
        self.eviction_retry_ns = None;
        self.changing = None;
        for (_, reply) in self.pending_reads.drain() {
            let _ = reply.send(false);
        }
        if self.server {
            self.away.store(away_count, Ordering::Relaxed);
        }
    }

    fn next_park_wait(&self, stopping: Option<Instant>) -> Option<Duration> {
        let now_live = self.now_liveness();
        self.replica()
            .ok()
            .and_then(Member::deadline)
            .map(|d| Duration::from_nanos(d.saturating_sub(self.now())))
            .into_iter()
            .chain(self.changing.as_ref().map(|c| {
                let span = self
                    .membership
                    .as_ref()
                    .and_then(|m| m.election())
                    .unwrap_or(crate::convo::liveness::FALLBACK_ELECTION_SPAN);
                span.saturating_sub(c.started_at.elapsed())
            }))
            .chain(self.eviction_retry_ns.map(|at| Duration::from_nanos(at.saturating_sub(now_live))))
            .chain(self.compact_retry_after.map(|at| at.saturating_duration_since(Instant::now())))
            .chain(stopping.map(|start| STOP_PATIENCE.saturating_sub(start.elapsed())))
            .min()
    }

    /// The server's member takes the lead: the sole voter elects itself, then a barrier (an entry
    /// of its own) applies, and with it everything before (the log's writes kiln.db didn't hold),
    /// so the store serves what's committed.
    fn lead(&mut self) -> anyhow::Result<()> {
        let (voters, my_id) = {
            let r = self.replica()?;
            (r.configuration().voters.clone(), r.id())
        };
        anyhow::ensure!(voters.contains(&my_id), "database startup requires this node to be a cluster voter");
        if voters.as_slice() != [my_id] {
            // P3 multi-voter restart: drive the replica cleanly so peers can complete election
            // once connected without demanding sole-voter self-election before peers arrive.
            self.drive_once()?;
            return Ok(());
        }
        self.replica_mut()?.campaign().map_err(|e| anyhow::anyhow!("campaigning: {e:?}"))?;
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            self.drive_once()?;
            if self.replica().is_ok_and(Member::is_leader) || Instant::now() >= until {
                break;
            }
            thread::park_timeout(until.saturating_duration_since(Instant::now()));
        }
        if !self.replica().is_ok_and(Member::is_leader) {
            bail!("the cluster group's sole voter didn't elect itself");
        }
        self.leading.store(true, Ordering::Release);
        self.voter_count.store(1, Ordering::Release);
        self.lease_confirmed_ns.store(self.now(), Ordering::Release);
        let (reply, answer) = mpsc::sync_channel(1);
        self.barrier(reply);
        self.settle()?;
        if !matches!(answer.try_recv(), Ok(Ok(()))) {
            bail!("the cluster group's first entry didn't apply");
        }
        Ok(())
    }

    /// Compacts the log once more entries have applied since its last compaction than it keeps ([`keep`]), or once it's
    /// stalled for room. On opt-in stateless witnesses (where `Replica::compaction_due` is always
    /// `false`), compacts directly on `is_stalled() || compactable_bytes() >= WITNESS_COMPACT_BYTES`
    /// with `keep = 0`. Uses a progress watermark and jittered exponential backoff so failed or
    /// no-op compactions while stalled never tight-spin.
    fn retain(&mut self) {
        let now_ns = self.now();
        let log_start = self.log_start.load(Ordering::SeqCst);
        let waker = self.waker.clone();
        let Some((replica, _)) = self.member.as_mut() else { return };
        let (applied, stalled, is_witness) = (replica.applied().index, replica.is_stalled(), replica.is_witness());
        let (since, held, held_bytes) = (applied.saturating_sub(self.since), applied.saturating_sub(log_start), replica.compactable_bytes());
        if is_witness {
            let witness_due = stalled || held_bytes >= WITNESS_COMPACT_BYTES || since >= CADENCE.0 / 2;
            if !witness_due {
                self.compact_retry_after = None;
                self.compact_failures = 0;
                return;
            }
            if applied != self.compact_watermark {
                self.compact_retry_after = None;
                self.compact_failures = 0;
            }
            if applied == self.compact_watermark && self.compact_retry_after.is_some_and(|at| Instant::now() < at) {
                return;
            }
            match replica.compact(0, now_ns, &waker) {
                Ok(true) => {
                    self.since = applied;
                    self.compact_watermark = applied;
                    self.compact_failures = 0;
                    self.compact_retry_after = None;
                }
                Ok(false) => {
                    self.compact_failures = self.compact_failures.saturating_add(1);
                    let delay = jittered_backoff(COMPACT_BASE, COMPACT_MAX, self.compact_failures - 1, now_ns);
                    self.compact_watermark = applied;
                    self.compact_retry_after = Some(Instant::now() + delay);
                }
                Err(e) => {
                    self.compact_failures = self.compact_failures.saturating_add(1);
                    let delay = jittered_backoff(COMPACT_BASE, COMPACT_MAX, self.compact_failures - 1, now_ns);
                    self.compact_watermark = applied;
                    self.compact_retry_after = Some(Instant::now() + delay);
                    tracing::warn!(applied, failures = self.compact_failures, ?delay, "the witness cluster log didn't compact; backing off: {e:?}");
                }
            }
            return;
        }
        let due = |image| stalled || since > keep(held, held_bytes, image);
        if !due(self.image) {
            self.compact_retry_after = None;
            self.compact_failures = 0;
            return;
        }
        if applied != self.compact_watermark {
            self.compact_retry_after = None;
            self.compact_failures = 0;
        }
        // Progress watermark + backoff: if compaction at this `applied` index already failed or
        // made no progress, wait out the backoff before trying again so stalled loops never spin.
        if applied == self.compact_watermark && self.compact_retry_after.is_some_and(|at| Instant::now() < at) {
            return;
        }
        self.image = database_bytes(&replica.machine().conn).unwrap_or_else(|e| {
            tracing::warn!("kiln.db's size didn't read, so the cluster log keeps all its cadence holds: {e}");
            u64::MAX
        });
        if !due(self.image) {
            self.compact_retry_after = None;
            self.compact_failures = 0;
            return;
        }
        match replica.compact(keep(held, held_bytes, self.image), now_ns, &waker) {
            Ok(true) => {
                self.since = applied;
                self.compact_watermark = applied;
                self.compact_failures = 0;
                self.compact_retry_after = None;
            }
            Ok(false) => {
                self.compact_failures = self.compact_failures.saturating_add(1);
                let delay = jittered_backoff(COMPACT_BASE, COMPACT_MAX, self.compact_failures - 1, now_ns);
                self.compact_watermark = applied;
                self.compact_retry_after = Some(Instant::now() + delay);
            }
            Err(e) => {
                self.compact_failures = self.compact_failures.saturating_add(1);
                let delay = jittered_backoff(COMPACT_BASE, COMPACT_MAX, self.compact_failures - 1, now_ns);
                self.compact_watermark = applied;
                self.compact_retry_after = Some(Instant::now() + delay);
                tracing::warn!(applied, failures = self.compact_failures, ?delay, "the cluster log didn't compact; backing off: {e:?}");
            }
        }
    }

    /// Brings the cluster group's membership to `wanted` without even-quorum cliffs or deadlocks:
    /// 1. Removes departed learners (`learners.difference(&wanted)`).
    /// 2. Adds missing `wanted` learners (`wanted.difference(&known)`) BEFORE any voter eviction so
    ///    new replacements always enroll and catch up even while voter eviction is held or frozen.
    /// 3. Reconciles voting quorum under [`QuorumGuard`] (`forbid_even_quorum_shrink = true`):
    ///    - `target_voters == 1 && voters.len() > 1`: ONE atomic `N -> 1` `ConfChangeV2`
    ///      (`RemoveNode` departed voters + `AddLearnerNode` remaining non-self voters).
    ///    - `target_voters >= 3` with departed voter: ONE atomic `3 -> 3` swap
    ///      `[AddNode(replacement), RemoveNode(departed)]` when a caught-up replacement exists
    ///      (else holds at 3 voters without blocking learner enrollment).
    ///    - `voters.len() < target_voters`: promotes caught-up wanted learners (atomic batch
    ///      `1 -> 3` when all `needed` caught-up learners exist, or `1 -> 2 -> 3` growth).
    fn reconcile(&mut self) {
        let Some(wanted) = self.wanted.clone() else { return };
        self.sync_timing_windows();
        let now_ns = self.now_liveness();
        let Some((replica, _)) = self.member.as_mut() else { return };
        if !replica.is_leader() {
            return;
        }
        let conf = replica.configuration();
        if let Some(in_flight) = &self.changing {
            let done = in_flight.is_done(conf);
            let span = self
                .membership
                .as_ref()
                .and_then(|m| m.election())
                .unwrap_or(crate::convo::liveness::FALLBACK_ELECTION_SPAN);
            if !done && in_flight.started_at.elapsed() < span {
                return;
            }
            self.changing = None;
        }
        if !conf.voters_outgoing.is_empty() || replica.core().raft.has_pending_conf() {
            return;
        }
        let me = replica.id();
        let learners: BTreeSet<u64> = conf.learners.iter().copied().collect();
        let voters: BTreeSet<u64> = conf.voters.iter().copied().collect();
        let known: BTreeSet<u64> = learners.union(&voters).copied().collect();

        // 1. Remove departed learners (`learners.difference(&wanted)`).
        if let Some(&member) = learners.difference(&wanted).next() {
            if replica.change(Vec::new(), &crate::sync::group::learner(member, false)).is_ok() {
                tracing::info!(member, "cluster group removing learner");
                self.changing = Some(InFlightConf { step: ConfStep::Remove(member), started_at: Instant::now() });
            }
            return;
        }

        // 2. Add missing `wanted` learners (`wanted.difference(&known)`). Running this BEFORE voter
        //    reconciliation guarantees new 4th replacements always join and catch up even while
        //    voter eviction is held at 3 or frozen by `QuorumGuard`.
        if let Some(&member) = wanted.difference(&known).next() {
            if replica.change(Vec::new(), &crate::sync::group::learner(member, true)).is_ok() {
                tracing::info!(member, "cluster group adding learner");
                self.changing = Some(InFlightConf { step: ConfStep::AddLearner(member), started_at: Instant::now() });
            }
            return;
        }

        // Compute suspect voter and fleet-wide suspect peer counts directly via shared liveness.
        let (suspect_voters, suspect_peers) = match self.membership.as_ref() {
            Some(m) => {
                let mut fleet: BTreeSet<u64> = known.iter().copied().collect();
                fleet.extend(wanted.iter().copied());
                m.suspect_counts(voters.iter().copied(), me, fleet)
            }
            None => (0, 0),
        };

        // 3. Reconcile voters under `QuorumGuard`.
        let total_peers = 1 + wanted.iter().filter(|&&m| m != me).count();
        let target_voters = if self.multi_voter && total_peers >= CLUSTER_MIN_VOTERS { CLUSTER_MIN_VOTERS } else { 1 };

        // 3a. Intentional `N -> 1` shrink (e.g. `3 -> 1` when `multi_voter` turns off or fleet
        //     drops below 3 nodes): ONE atomic `ConfChangeV2` (`ConfChangeTransition::Auto`:
        //     `RemoveNode` departed non-self voters + `AddLearnerNode` remaining non-self voters).
        if target_voters == 1 && voters.len() > 1 {
            let mut changes = Vec::new();
            let mut removed = Vec::new();
            let mut demoted = Vec::new();
            for &m in &voters {
                if m == me {
                    continue;
                }
                if wanted.contains(&m) {
                    demoted.push(m);
                    changes.push(ConfChangeSingle { change_type: ConfChangeType::AddLearnerNode, node_id: m });
                } else {
                    removed.push(m);
                    changes.push(ConfChangeSingle { change_type: ConfChangeType::RemoveNode, node_id: m });
                }
            }
            if changes.is_empty() {
                return;
            }
            match self.quorum_guard.check_eviction(now_ns, voters.len(), suspect_voters, suspect_peers) {
                EvictionDecision::Allow => {
                    let shrink = ConfChangeV2 {
                        transition: ConfChangeTransition::Auto,
                        changes,
                        context: Vec::new(),
                    };
                    if replica.change(Vec::new(), &shrink).is_ok() {
                        let _ = self.quorum_guard.try_evict(now_ns, voters.len(), suspect_voters, suspect_peers);
                        self.eviction_retry_ns = None;
                        tracing::info!(?removed, ?demoted, before = voters.len(), "cluster group atomic shrink to 1 voter");
                        self.changing = Some(InFlightConf {
                            step: ConfStep::ShrinkToOne { removed, demoted },
                            started_at: Instant::now(),
                        });
                    }
                }
                EvictionDecision::FrozenSystemic => {
                    self.eviction_retry_ns = None;
                    tracing::debug!(voters = voters.len(), suspect_voters, suspect_peers, "cluster group 3->1 shrink frozen by QuorumGuard (systemic suspects)");
                }
                EvictionDecision::FrozenBudget => {
                    self.eviction_retry_ns = self.quorum_guard.limiter().next_budget_ns();
                    tracing::debug!(voters = voters.len(), next_budget_ns = ?self.eviction_retry_ns, "cluster group 3->1 shrink frozen by QuorumGuard (eviction budget)");
                }
            }
            return;
        }

        // 3b. Multi-voter fleet (`target_voters >= 3`) with a departed non-self voter:
        //     propose ONE atomic `3 -> 3` swap `[AddNode(replacement), RemoveNode(departed)]` when
        //     a caught-up wanted learner exists AND `QuorumGuard` admits it; otherwise hold at 3.
        if target_voters >= CLUSTER_MIN_VOTERS
            && let Some(departed) = voters.iter().copied().find(|&m| m != me && !wanted.contains(&m))
        {
            if let Some(replacement) = learners.iter().copied().find(|&m| wanted.contains(&m) && replica.caught_up(m)) {
                match self.quorum_guard.check_eviction(now_ns, voters.len(), suspect_voters, suspect_peers) {
                    EvictionDecision::Allow => {
                        let swap = ConfChangeV2 {
                            transition: ConfChangeTransition::Auto,
                            changes: vec![
                                ConfChangeSingle { change_type: ConfChangeType::AddNode, node_id: replacement },
                                ConfChangeSingle { change_type: ConfChangeType::RemoveNode, node_id: departed },
                            ],
                            context: Vec::new(),
                        };
                        if replica.change(Vec::new(), &swap).is_ok() {
                            let _ = self.quorum_guard.try_evict(now_ns, voters.len(), suspect_voters, suspect_peers);
                            self.eviction_retry_ns = None;
                            tracing::info!(departed, replacement, voters = voters.len(), "cluster group atomic voter swap");
                            self.changing = Some(InFlightConf {
                                step: ConfStep::SwapRemove { remove: departed, promote: replacement },
                                started_at: Instant::now(),
                            });
                        }
                    }
                    EvictionDecision::FrozenSystemic => {
                        self.eviction_retry_ns = None;
                        tracing::debug!(departed, replacement, voters = voters.len(), suspect_voters, suspect_peers, "cluster group voter swap frozen by QuorumGuard (systemic suspects)");
                    }
                    EvictionDecision::FrozenBudget => {
                        self.eviction_retry_ns = self.quorum_guard.limiter().next_budget_ns();
                        tracing::debug!(departed, replacement, voters = voters.len(), next_budget_ns = ?self.eviction_retry_ns, "cluster group voter swap frozen by QuorumGuard (eviction budget)");
                    }
                }
                return;
            }
            if voters.len() > target_voters
                && self.quorum_guard.check_shrink(voters.len(), voters.len().saturating_sub(1), false) == ShrinkDecision::Allow
            {
                match self.quorum_guard.check_eviction(now_ns, voters.len(), suspect_voters, suspect_peers) {
                    EvictionDecision::Allow => {
                        if replica.change(Vec::new(), &crate::sync::group::learner(departed, false)).is_ok() {
                            let _ = self.quorum_guard.try_evict(now_ns, voters.len(), suspect_voters, suspect_peers);
                            self.eviction_retry_ns = None;
                            tracing::info!(departed, voters = voters.len() - 1, "cluster group removing departed surplus voter");
                            self.changing = Some(InFlightConf { step: ConfStep::Remove(departed), started_at: Instant::now() });
                        }
                    }
                    EvictionDecision::FrozenSystemic => {
                        self.eviction_retry_ns = None;
                        tracing::debug!(departed, voters = voters.len(), suspect_voters, suspect_peers, "cluster group voter removal frozen by QuorumGuard (systemic suspects)");
                    }
                    EvictionDecision::FrozenBudget => {
                        self.eviction_retry_ns = self.quorum_guard.limiter().next_budget_ns();
                        tracing::debug!(departed, voters = voters.len(), next_budget_ns = ?self.eviction_retry_ns, "cluster group voter removal frozen by QuorumGuard (eviction budget)");
                    }
                }
                return;
            }
            tracing::debug!(
                departed,
                voters = voters.len(),
                target_voters,
                "holding cluster group at current voter quorum until a caught-up learner replacement is ready"
            );
            return;
        }

        // 3c. Grow voter quorum toward `target_voters`: batch atomic `1 -> 3` when all `needed`
        //     caught-up wanted learners exist, or incremental `1 -> 2 -> 3` growth otherwise.
        if voters.len() < target_voters {
            let needed = target_voters.saturating_sub(voters.len());
            let ready: Vec<u64> = learners
                .iter()
                .copied()
                .filter(|&m| wanted.contains(&m) && replica.caught_up(m))
                .take(needed)
                .collect();
            if ready.len() == needed && !ready.is_empty() {
                let batch = ConfChangeV2 {
                    transition: ConfChangeTransition::Auto,
                    changes: ready
                        .iter()
                        .map(|&node_id| ConfChangeSingle { change_type: ConfChangeType::AddNode, node_id })
                        .collect(),
                    context: Vec::new(),
                };
                if replica.change(Vec::new(), &batch).is_ok() {
                    tracing::info!(promoted = ?ready, voters = voters.len() + ready.len(), target_voters, "cluster group promoting caught-up learners to voter quorum (P3)");
                    self.changing = Some(InFlightConf { step: ConfStep::PromoteVoters(ready), started_at: Instant::now() });
                }
            } else if let Some(&member) = ready.first()
                && replica.change(Vec::new(), &crate::sync::group::voter(member, true)).is_ok()
            {
                tracing::info!(member, voters = voters.len() + 1, target_voters, "cluster group promoting caught-up learner to voter (P3)");
                self.changing = Some(InFlightConf { step: ConfStep::PromoteVoters(vec![member]), started_at: Instant::now() });
            }
        } else if voters.len() > target_voters
            && self.quorum_guard.check_shrink(voters.len(), voters.len().saturating_sub(1), false) == ShrinkDecision::Allow
            && let Some(member) = voters.iter().copied().rev().find(|&m| m != me)
        {
            match self.quorum_guard.check_eviction(now_ns, voters.len(), suspect_voters, suspect_peers) {
                EvictionDecision::Allow => {
                    if replica.change(Vec::new(), &crate::sync::group::voter(member, false)).is_ok() {
                        let _ = self.quorum_guard.try_evict(now_ns, voters.len(), suspect_voters, suspect_peers);
                        self.eviction_retry_ns = None;
                        tracing::info!(member, voters = voters.len() - 1, target_voters, "cluster group demoting surplus voter to learner");
                        self.changing = Some(InFlightConf { step: ConfStep::DemoteLearner(member), started_at: Instant::now() });
                    }
                }
                EvictionDecision::FrozenSystemic => {
                    self.eviction_retry_ns = None;
                    tracing::debug!(member, voters = voters.len(), suspect_voters, suspect_peers, "cluster group voter demotion frozen by QuorumGuard (systemic suspects)");
                }
                EvictionDecision::FrozenBudget => {
                    self.eviction_retry_ns = self.quorum_guard.limiter().next_budget_ns();
                    tracing::debug!(member, voters = voters.len(), next_budget_ns = ?self.eviction_retry_ns, "cluster group voter demotion frozen by QuorumGuard (eviction budget)");
                }
            }
        }
    }

    /// Proposes a write's change, in parts if it's large.
    fn append(&mut self, seq: u64, change: Change) {
        if let Some(why) = &self.broken {
            tracing::error!(seq, "a write kiln.db holds isn't in the cluster log: {why}");
            return;
        }
        let parts = match entries(seq, change) {
            Ok(p) => p,
            Err(e) => {
                tracing::error!(seq, "a write kiln.db holds isn't in the cluster log: {e:#}");
                return;
            }
        };
        // Whole or not at all: a learner joins a write's parts before it applies them.
        let bytes: u64 = parts.iter().map(|p| p.len() as u64).sum();
        if self.held.bytes.saturating_add(bytes) > HELD_BYTES {
            tracing::error!(seq, held = self.held.bytes, "a write kiln.db holds isn't in the cluster log: no room for {} MiB of writes (a learner takes a copy at the gap)", HELD_BYTES >> 20);
            return;
        }
        for data in parts {
            self.held.push(Item::Part(seq, data));
        }
        self.propose_held();
    }

    /// Offers the log what's held, oldest first, while this member leads and has room ([`Held`]),
    /// keeping writes safely buffered across a multi-voter restart election until leadership holds.
    fn propose_held(&mut self) {
        let Some((replica, _)) = self.member.as_mut() else {
            return;
        };
        if !replica.is_leader() {
            return;
        }
        let refused = self.held.drain(replica);
        for (what, why) in refused {
            self.refused(what, &why);
        }
    }

    /// Gives up what's held, saying why: each write it held isn't in the log, each barrier fails.
    fn give_up_held(&mut self, why: &str) {
        for what in self.held.give_up() {
            self.refused(what, why);
        }
    }

    fn refused(&mut self, what: What, why: &str) {
        match what {
            What::Part(seq) => tracing::error!(seq, "a write kiln.db holds isn't in the cluster log: {why}"),
            What::Barrier(id) => {
                if let Some(reply) = self.pending.remove(&id) {
                    reply.send(Err(format!("the cluster group refused an entry: {why}"))).ok();
                }
            }
        }
    }

    /// Proposes an entry of no change, answered once applied: everything before it is too (it goes
    /// in behind what's held).
    fn barrier(&mut self, reply: mpsc::SyncSender<Result<(), String>>) {
        let id = self.next;
        self.next += 1;
        self.pending.insert(id, reply);
        self.held.push(Item::Barrier(id));
        self.propose_held();
    }

    /// Drives until the barriers proposed are applied.
    fn settle(&mut self) -> anyhow::Result<()> {
        let until = Instant::now() + Duration::from_secs(120);
        while !self.pending.is_empty() {
            self.drive_once()?;
            self.propose_held();
            if Instant::now() >= until {
                bail!("the cluster group didn't apply its log within 120 s");
            }
            if !self.pending.is_empty() {
                thread::park_timeout(until.saturating_duration_since(Instant::now()));
            }
        }
        Ok(())
    }

    /// Drives the replica until it rests, answering what applied and sending its messages.
    fn drive(&mut self) -> anyhow::Result<()> {
        #[cfg(test)]
        {
            let mut cur = self.inject_drive_failures.load(Ordering::Acquire);
            while cur > 0 {
                match self.inject_drive_failures.compare_exchange(cur, cur - 1, Ordering::AcqRel, Ordering::Acquire) {
                    Ok(_) => bail!("injected transient cluster drive error"),
                    Err(next) => cur = next,
                }
            }
        }
        self.drive_once()
    }

    fn drive_once(&mut self) -> anyhow::Result<()> {
        let mut out: Output<Answer> = Output::default();
        for turn in 0..1024 {
            out.clear();
            let now = self.now();
            let waker = self.waker.clone();
            let Some((replica, _)) = self.member.as_mut() else {
                bail!("cluster replica unavailable");
            };
            let driven = replica.drive(now, &waker, &mut out).map_err(|e| anyhow::anyhow!("driving the cluster group: {e:?}"))?;
            if let Some(m) = &mut self.membership {
                m.io(&driven);
                m.reconcile(replica, false)?;
            }
            for (id, result) in out.answers.drain(..) {
                if let Some(reply) = self.pending.remove(&id) {
                    reply.send(result).ok();
                }
            }
            for (ctx, _index) in out.reads.drain(..) {
                self.lease_confirmed_ns.store(hyper_rt::machine::clock::shard_clock_ns(), Ordering::Release);
                if let Ok(bytes) = <[u8; 8]>::try_from(ctx.as_slice()) {
                    let id = u64::from_le_bytes(bytes);
                    if let Some(reply) = self.pending_reads.remove(&id) {
                        reply.send(true).ok();
                    }
                }
            }
            for m in out.messages.drain(..) {
                let (to, snapshot) = (m.to, m.msg_type == MessageType::MsgSnapshot);
                // A message the links can't take now is dropped: Raft sends what's needed again.
                let sent = crate::memory::send_within(&self.outgoing, OUTGOING, || (to, m.encode_to_vec()));
                if snapshot {
                    // The image is only where the group stands (the learner fetches the database).
                    replica.report_snapshot(to, sent).ok();
                }
            }
            if !driven.more { break; }
            if turn == 1023 { thread::current().unpark(); }
        }
        let (at, conf) = {
            let r = self.replica()?;
            (r.applied(), r.configuration().clone())
        };
        if conf.voters != self.last_conf_voters {
            self.last_conf_voters.clone_from(&conf.voters);
            self.sync_peer_witnesses();
        }
        let prev = self.applied.swap(at.index, Ordering::SeqCst);
        let cur_seq = self.reopen_ctx.seq.load(Ordering::SeqCst);
        let seq_moved = cur_seq != self.last_seq;
        self.last_seq = cur_seq;
        *self.point.lock() = (at, conf);
        if at.index != prev || seq_moved {
            self.notify_progress();
        }
        Ok(())
    }
}

/// What applying a barrier answers: its request id and how it went.
type Answer = (u64, Result<(), String>);

/// kiln.db as the group's state machine: entries applied on a connection of its own.
struct Machine {
    conn: Connection,
    /// Where kiln.db is (a learner's copy is fetched beside it).
    path: PathBuf,
    known: std::collections::HashMap<String, TableInfo>,
    applied: Point,
    durable: Point,
    configuration: ConfState,
    /// The last write kiln.db holds (shared with the store, which commits writes).
    seq: Arc<AtomicU64>,
    /// The last write the log held when the group opened (to say what kiln.db holds past it).
    logged: u64,
    /// A learner's way to a copy of the database; none on the server, which never takes one.
    fetch: Option<Fetch>,
    /// The leaves of the entries it applied since it opened (or took a copy over an image).
    leaves: Arc<Mutex<Leaves>>,
}

/// Where kiln.db stands, as [`STATE`] says: its last entry applied (with its term), its last
/// write, and the group's configuration there ([`CONF`]).
fn stands(conn: &Connection) -> anyhow::Result<(Point, u64, ConfState)> {
    let (index, term, seq): (i64, i64, i64) = conn.query_row(&format!("SELECT applied, term, seq FROM {STATE}"), [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    let conf: Option<String> = conn.query_row(&format!("SELECT conf FROM {CONF} WHERE one = 1"), [], |r| r.get(0)).optional()?.flatten();
    let at = Point { index: u64::try_from(index).unwrap_or(0), term: u64::try_from(term).unwrap_or(0) };
    // Before the group had learners, its configuration was the server alone, unsaid.
    let conf = conf.and_then(|c| serde_json::from_str::<Conf>(&c).ok()).map_or_else(|| ConfState { voters: vec![SERVER], ..ConfState::default() }, |c| ConfState::from(&c));
    Ok((at, u64::try_from(seq).unwrap_or(0), conf))
}

/// Says in [`STATE`], [`CONF`] and [`MARK`] that kiln.db stands at `at` under `conf`, in one commit
/// that waits for the disk (kiln.db's others don't): everything before it is durable too.
pub(super) fn stand(conn: &Connection, at: Point, conf: &ConfState) -> anyhow::Result<()> {
    let (index, term, conf) = (i64::try_from(at.index)?, i64::try_from(at.term)?, serde_json::to_string(&Conf::from(conf))?);
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {CONF} (one INTEGER PRIMARY KEY CHECK (one = 1), conf TEXT);
         CREATE TABLE IF NOT EXISTS {MARK} (one INTEGER PRIMARY KEY CHECK (one = 1), applied INTEGER NOT NULL);"
    ))?;
    conn.execute_batch("PRAGMA synchronous = FULL")?;
    let done = (|| -> anyhow::Result<()> {
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let wrote = conn
            .execute(&format!("UPDATE {STATE} SET applied = ?1, term = ?2 WHERE one = 1"), rusqlite::params![index, term])
            .and_then(|_| conn.execute(&format!("INSERT INTO {CONF} (one, conf) VALUES (1, ?1) ON CONFLICT (one) DO UPDATE SET conf = excluded.conf"), [&conf]))
            .and_then(|_| conn.execute(&format!("INSERT INTO {MARK} (one, applied) VALUES (1, ?1) ON CONFLICT (one) DO UPDATE SET applied = excluded.applied"), [index]));
        match wrote {
            Ok(_) => Ok(conn.execute_batch("COMMIT")?),
            Err(e) => {
                conn.execute_batch("ROLLBACK").ok();
                Err(e.into())
            }
        }
    })();
    conn.execute_batch("PRAGMA synchronous = NORMAL").ok();
    done
}

/// The bytes of the database `conn` has open, as SQLite counts its pages, the WAL's newest among them.
fn database_bytes(conn: &Connection) -> rusqlite::Result<u64> {
    let bytes: i64 = conn.query_row("SELECT page_count * page_size FROM pragma_page_count(), pragma_page_size()", [], |r| r.get(0))?;
    Ok(u64::try_from(bytes).unwrap_or(0))
}

/// Whether `e` is SQLite's busy or locked: another connection held kiln.db past this one's wait.
fn busy(e: &anyhow::Error) -> bool {
    e.downcast_ref::<rusqlite::Error>().and_then(rusqlite::Error::sqlite_error_code).is_some_and(|c| matches!(c, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked))
}

/// A database that builds from before [`CONF`] kept the configuration on [`STATE`] in, as a fifth
/// column: it moves to [`CONF`] and the column goes, in one commit, so the releases before them
/// start on it again. The column's, when it says one, is the newest: only those builds write it.
fn unwiden(conn: &Connection) -> anyhow::Result<()> {
    let wide: bool = conn.query_row(&format!("SELECT COUNT(*) FROM pragma_table_info('{STATE}') WHERE name = 'conf'"), [], |r| r.get::<_, i64>(0))? > 0;
    if !wide {
        return Ok(());
    }
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let done = conn.execute_batch(&format!(
        "INSERT INTO {CONF} (one, conf) SELECT 1, conf FROM {STATE} WHERE one = 1 AND conf IS NOT NULL ON CONFLICT (one) DO UPDATE SET conf = excluded.conf;
         ALTER TABLE {STATE} DROP COLUMN conf;"
    ));
    match done {
        Ok(()) => Ok(conn.execute_batch("COMMIT")?),
        Err(e) => {
            conn.execute_batch("ROLLBACK").ok();
            Err(anyhow::Error::from(e).context(format!("moving the cluster group's configuration off {STATE}")))
        }
    }
}

impl Machine {
    /// Opens kiln.db at `db` to apply entries: foreign keys and triggers off (an entry's rows hold
    /// its cascades already, and what its triggers wrote: the events of crate::events), and where it
    /// stands read from [`STATE`] (made, at 0, on the first start).
    fn open(db: &Path, fetch: Option<Fetch>) -> anyhow::Result<Machine> {
        Self::open_inner(db, fetch, None)
    }

    /// Reopens kiln.db while preserving the existing shared `seq` and `leaves` handles held by [`Group`].
    fn open_sharing(db: &Path, fetch: Option<Fetch>, seq: Arc<AtomicU64>, leaves: Arc<Mutex<Leaves>>) -> anyhow::Result<Machine> {
        Self::open_inner(db, fetch, Some((seq, leaves)))
    }

    fn open_inner(db: &Path, fetch: Option<Fetch>, shared: Option<(Arc<AtomicU64>, Arc<Mutex<Leaves>>)>) -> anyhow::Result<Machine> {
        let conn = Connection::open(db).with_context(|| format!("opening {} for the cluster group", db.display()))?;
        conn.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false)?;
        conn.execute_batch(&format!(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = OFF; PRAGMA busy_timeout = 5000; PRAGMA journal_size_limit = 67108864;
             CREATE TABLE IF NOT EXISTS {STATE} (one INTEGER PRIMARY KEY CHECK (one = 1), applied INTEGER NOT NULL, term INTEGER NOT NULL, seq INTEGER NOT NULL);
             INSERT OR IGNORE INTO {STATE} (one, applied, term, seq) VALUES (1, 0, 0, 0);
             CREATE TABLE IF NOT EXISTS {CONF} (one INTEGER PRIMARY KEY CHECK (one = 1), conf TEXT);
             CREATE TABLE IF NOT EXISTS {MARK} (one INTEGER PRIMARY KEY CHECK (one = 1), applied INTEGER NOT NULL);"
        ))?;
        unwiden(&conn)?;
        // A statement or two for each table an entry writes, as many as the store's writer runs.
        conn.set_prepared_statement_cache_capacity(crate::store::WRITER_STATEMENTS);
        let (at, on_disk_seq, configuration) = stands(&conn)?;
        let (seq, leaves) = match shared {
            Some((seq, leaves)) => {
                seq.fetch_max(on_disk_seq, Ordering::SeqCst);
                (seq, leaves)
            }
            None => (Arc::new(AtomicU64::new(on_disk_seq)), Arc::new(Mutex::new(Leaves::new(at.index, LEAVES)))),
        };
        Ok(Machine {
            conn,
            path: db.to_path_buf(),
            known: std::collections::HashMap::new(),
            applied: at,
            durable: at,
            configuration,
            seq,
            logged: 0,
            fetch,
            leaves,
        })
    }

    /// Says this replica isn't a copy this build took ([`MARK`] goes): it's copied again as its
    /// learner starts again. What it holds isn't what the server logged.
    fn unmark(&self) {
        if let Err(e) = self.conn.execute_batch(&format!("DELETE FROM {MARK}")) {
            tracing::error!("a replica that isn't what the server logged couldn't be marked to be copied again: {e:#}");
        }
    }

    /// The log has been replayed: says what kiln.db holds that it doesn't.
    fn opened(&self) {
        let seq = self.seq.load(Ordering::SeqCst);
        if seq > self.logged && self.applied.index > 1 {
            tracing::warn!(seq, logged = self.logged, "kiln.db holds writes the cluster log doesn't (a stop before they reached it); a learner (P2) takes a copy of the database");
        }
    }

    /// Fetches a copy of the database made now and takes it in whole, as its readers see it at
    /// once; says it stands at `at` under `configuration`. Its last write's number, now this one's.
    fn take_a_copy(&mut self, at: Point, configuration: &ConfState) -> Result<u64, Fatal> {
        let Some(fetch) = self.fetch.clone() else { return Err(Fatal("only a learner takes a copy of the database")) };
        let part = self.path.with_extension("copy");
        let took = (|| -> anyhow::Result<u64> {
            // The server may be busy or a moment away: a few tries before the learner gives up.
            let mut tried = 0;
            while let Err(e) = fetch(&part) {
                tried += 1;
                if tried >= FETCH_TRIES {
                    return Err(e.context("fetching a copy of kiln.db"));
                }
                tracing::warn!(tried, "fetching a copy of kiln.db: {e:#}");
                thread::sleep(if cfg!(test) { Duration::from_millis(10) } else { Duration::from_secs(2 << tried) });
            }
            {
                let copy = Connection::open_with_flags(&part, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
                rusqlite::backup::Backup::new(&copy, &mut self.conn)?.run_to_completion(4096, Duration::ZERO, None)?;
            }
            self.conn.execute_batch("PRAGMA journal_mode = WAL")?;
            let (_, seq, _) = stands(&self.conn)?;
            stand(&self.conn, at, configuration)?;
            Ok(seq)
        })();
        std::fs::remove_file(&part).ok();
        match took {
            Ok(seq) => {
                self.seq.store(seq, Ordering::SeqCst);
                self.known.clear();
                Ok(seq)
            }
            Err(e) => {
                tracing::error!("a learner couldn't take a copy of kiln.db: {e:#}");
                Err(Fatal("a copy of kiln.db couldn't be taken"))
            }
        }
    }

    /// A learner meets writes its log lacks, or entries that came changed (a checkpoint of the log
    /// that didn't match): a copy of the database now, said to stand where this one is durable (its
    /// log holds everything after that; what it applies of it the copy holds already is skipped by
    /// its `seq`). Its replica answers nothing meanwhile: its last write stays behind the server's.
    fn copy_again(&mut self, over: &str) -> Result<(), Fatal> {
        let (at, configuration) = (self.durable, self.configuration.clone());
        let seq = self.take_a_copy(at, &configuration)?;
        tracing::info!(index = at.index, seq, "a learner took a copy of kiln.db over {over}");
        Ok(())
    }

    /// Applies an entry's rows (a write kiln.db doesn't hold) and, with its last part, its `seq`.
    fn apply_entry(&mut self, e: &Entry) -> anyhow::Result<()> {
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        let done = capture::apply(&self.conn, &Change { rows: e.rows.clone() }, &mut self.known).and_then(|()| {
            if e.part + 1 >= e.parts {
                self.conn.execute(&format!("UPDATE {STATE} SET seq = ?1 WHERE one = 1"), [i64::try_from(e.seq)?])?;
            }
            Ok(())
        });
        match done {
            Ok(()) => {
                self.conn.execute_batch("COMMIT")?;
                if e.part + 1 >= e.parts {
                    self.seq.store(e.seq, Ordering::SeqCst);
                }
                Ok(())
            }
            Err(err) => {
                self.conn.execute_batch("ROLLBACK").ok();
                Err(err)
            }
        }
    }
}

impl StateMachine for Machine {
    type Answer = Answer;

    fn apply(&mut self, entry: &hyper_durable::EntryRef<'_>, answers: &mut Vec<Answer>) -> Result<(), Fatal> {
        if entry.index != self.applied.index + 1 {
            return Err(Fatal("an entry applied out of order"));
        }
        self.applied = Point { index: entry.index, term: entry.term };
        self.leaves.lock().push(entry.index, leaf(entry.index, entry.term, false, entry.context, entry.data));
        let id = entry.context.get(..8).and_then(|b| b.try_into().ok()).map(u64::from_le_bytes).unwrap_or(0);
        if entry.data.is_empty() {
            // A barrier, or a new leader's empty entry.
            if id != 0 {
                answers.push((id, Ok(())));
            }
            return Ok(());
        }
        match postcard::from_bytes::<Entry>(entry.data) {
            Ok(e) => {
                self.logged = self.logged.max(e.seq);
                // A learner hears the writes one number after another. A number past the next is
                // writes the log lacks (the server stopped before they reached it, or its log had no
                // room for them), and its replica would answer without them: it takes a copy of the
                // database first, which has them (the server's kiln.db holds every write).
                let have = self.seq.load(Ordering::SeqCst);
                if self.fetch.is_some() && e.part == 0 && e.seq > have.saturating_add(1) {
                    tracing::warn!(index = entry.index, seq = e.seq, have, "the cluster log lacks writes this replica doesn't hold: it takes a copy of kiln.db");
                    self.copy_again("writes its log lacked")?;
                }
                // kiln.db holds what this node wrote (it committed it first); a write past that is
                // one the disk lost from kiln.db and the log kept.
                // (A large write's number is recorded with its last part, so its parts all apply.)
                if e.seq > self.seq.load(Ordering::SeqCst)
                    && let Err(err) = self.apply_entry(&e)
                {
                    // Deterministic: a replay meets the same. The log goes on.
                    tracing::error!(index = entry.index, seq = e.seq, "a cluster log entry didn't apply: {err:#}");
                }
            }
            Err(err) => tracing::error!(index = entry.index, "a cluster log entry didn't read: {err}"),
        }
        Ok(())
    }

    fn apply_change(&mut self, at: Point, _change: &ConfChangeV2, configuration: &ConfState) -> Result<(), Fatal> {
        if at.index != self.applied.index + 1 {
            return Err(Fatal("a configuration change applied out of order"));
        }
        // Durably persist every committed configuration transition synchronously so an
        // uncompacted promoted voter (or outgoing joint voter) never crashes with stale
        // learner-only `CONF` on disk and wipes its WAL during `open_replica_handles`.
        stand(&self.conn, at, configuration).map_err(|e| {
            tracing::error!(
                index = at.index,
                term = at.term,
                error = %format!("{e:#}"),
                "cluster group could not durably persist configuration change"
            );
            Fatal("kiln.db configuration couldn't be made durable")
        })?;
        self.durable = at;
        self.applied = at;
        self.configuration = configuration.clone();
        let conf = serde_json::to_vec(&Conf::from(configuration)).unwrap_or_default();
        self.leaves.lock().push(at.index, leaf(at.index, at.term, true, &[], &conf));
        Ok(())
    }

    fn durable(&self) -> Point {
        self.durable
    }

    fn configuration(&self) -> &ConfState {
        &self.configuration
    }

    fn acts_at_start(&self, entry: &hyper_durable::EntryRef<'_>) -> bool {
        !entry.data.is_empty() || !entry.context.is_empty()
    }

    fn image(&mut self, into: &mut Vec<u8>) -> Result<(Point, ConfState), Fatal> {
        // On one node the image is kiln.db itself: only where it stands (P2 sends the database).
        into.extend_from_slice(&self.applied.index.to_le_bytes());
        into.extend_from_slice(&self.applied.term.to_le_bytes());
        Ok((self.applied, self.configuration.clone()))
    }

    fn image_bytes(&self) -> Option<u64> {
        Some(16)
    }

    fn install(&mut self, _image: &[u8], at: Point, configuration: &ConfState) -> Result<(), Fatal> {
        // The image is only where the group stands: a learner fetches a copy of the database made
        // now, which stands in for `at` (the entries after `at` it holds already are skipped by
        // their `seq`).
        let seq = self.take_a_copy(at, configuration)?;
        tracing::info!(index = at.index, seq, "a learner took a copy of kiln.db");
        self.applied = at;
        self.durable = at;
        self.configuration = configuration.clone();
        // Its leaves start again at the entry the copy stands for, as its checkpoints do (the
        // server begins its period at the copy).
        self.leaves.lock().restart(at.index);
        Ok(())
    }

    fn install_configuration(&mut self, at: Point, configuration: &ConfState) -> Result<(), Fatal> {
        // Uphold I8 strictly: NEVER swallow SQLite `busy` here (unlike `persist`), because
        // `hyper-durable` advances the WAL start immediately on `Ok(())`.
        stand(&self.conn, at, configuration).map_err(|e| {
            tracing::error!(
                index = at.index,
                term = at.term,
                error = %format!("{e:#}"),
                "cluster group could not durably persist witness/snapshot configuration"
            );
            Fatal("kiln.db configuration couldn't be made durable")
        })?;
        self.applied = at;
        self.durable = at;
        self.configuration = configuration.clone();
        self.leaves.lock().restart(at.index);
        Ok(())
    }

    fn persist(&mut self) -> Result<(), Fatal> {
        if self.durable == self.applied {
            return Ok(());
        }
        // kiln.db commits without waiting for the disk (synchronous NORMAL); one that does makes
        // everything before it durable too, so the log may start past it.
        let at = self.applied;
        match stand(&self.conn, at, &self.configuration) {
            Ok(()) => {
                self.durable = at;
                Ok(())
            }
            // The store's writer held kiln.db past this connection's wait (an index built after kiln
            // serves, `crate::store::indexes`): not durable yet, so the log keeps what's after where it
            // is, and a compaction after makes it so. Fenced for it, the group would stop.
            Err(e) if busy(&e) => {
                tracing::info!(index = at.index, "kiln.db was busy as the cluster group made it durable: the log keeps its entries until it isn't");
                Ok(())
            }
            Err(_) => Err(Fatal("kiln.db couldn't be made durable")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;

    /// The cluster group's appends are kiln's other groups'. Its log keeps one of them a group in memory, the server's
    /// as a learner's, and nothing else of the log's layout moves, so a log made with another cache reopens with this
    /// one (goal 11, plan 01a1a87b2e56 step 5).
    #[test]
    fn g11_s5_the_cluster_log_keeps_one_append_a_group_and_appends_what_kilns_groups_do() -> anyhow::Result<()> {
        assert_eq!(APPEND, crate::sync::group::APPEND, "the append kiln's groups send");
        let align = Alignment::new(BLOCK).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let config = log_config(align)?;
        assert_eq!(config.max_groups, GROUPS);
        assert_eq!(config.group_cache, APPEND, "an append a group");
        let before = LogConfig::derive(&log_facts(align, 8 << 20)).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        assert_eq!(LogConfig { group_cache: before.group_cache, ..config }, before, "the cache alone differs");
        Ok(())
    }

    /// Goal 11's audit, row B21: a runner back from away past what the server's log keeps in memory (one append a
    /// group) is caught up from the log's file, and the server's writes go on while it is: the read is made off the
    /// group's thread and off the log's device (hyper-raft 820346685304), and each page is sent as it is read. Before,
    /// the read was the device's one job and the group's thread waited on it, so the window of appends the server
    /// sent the learner once it answered its probe (256 of them) was read whole on the group's thread, a read a page,
    /// before anything else it had: a barrier then waited for all of it. Here the learner is away while the server
    /// writes 48 MiB, then comes back while the server writes on, one write and barrier at a time. Expect the catch-up
    /// read in runs of many pages (fewer reads of the log's file than half its appends), and no barrier among its pages
    /// taking half as long as the pages took to send. Measured (adas-mac-studio-3, 2026-11-07): 47 reads for 256
    /// appends over 349 ms, the longest barrier among them 27 ms; at 738c4cbbab5, 255 reads over 269 ms, the longest
    /// barrier 161 ms.
    #[test]
    fn g11_b21_a_runner_back_from_away_is_caught_up_from_the_file_while_the_servers_writes_go_on() -> anyhow::Result<()> {
        use std::sync::atomic::AtomicBool;

        use hyper_raft::wire::Record as _;
        const AWAY_WRITES: usize = 768;
        let dir = tempfile::tempdir()?;
        let (db, logs) = (dir.path().join("kiln.db"), dir.path().join("cluster"));
        let server = Store::open_grouped(&db, &logs)?;
        set(&server, "before", "1")?;
        let member = member_of("runner-1");
        let g = server.group().context("grouped")?;
        g.learners([member].into());
        until("the learner in the configuration", || Ok(g.point().1.learners.contains(&member)))?;
        let fetch: Fetch = {
            let server = server.clone();
            Arc::new(move |dest: &Path| {
                let (s, d) = (server.clone(), dest.to_path_buf());
                crate::rt::block_on(async move { s.copy_for_learner(d).await })
            })
        };
        let replica = dir.path().join("runner").join("kiln.db");
        let learner = Arc::new(Group::learner(&replica, &dir.path().join("runner").join("cluster"), member, fetch)?);
        let read = |k: &str| -> anyhow::Result<Option<String>> {
            let c = Connection::open_with_flags(&replica, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            Ok(c.query_row("SELECT v FROM kv WHERE k = ?1", [k], |r| r.get(0)).ok())
        };
        // The links, which note when each append carrying entries reaches the learner while `noting`, and its first entry.
        let (up, done, noting) = (Arc::new(AtomicBool::new(true)), Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let pages = Arc::new(Mutex::new(Vec::<(Instant, u64)>::new()));
        let links = {
            let (noting,pages)=(noting.clone(),pages.clone());
            observed_link(server.clone(),learner.clone(),member,up.clone(),done.clone(),move |bytes| {
                if noting.load(Ordering::SeqCst)
                    && let Ok(m)=Message::decode(bytes)
                    && m.msg_type==MessageType::MsgAppend && let Some(first)=m.entries.first() {
                    pages.lock().push((Instant::now(),first.index));
                }
            })?
        };
        set(&server, "in", "x")?;
        until("the learner in step", || Ok(read("in")?.as_deref() == Some("x")))?;
        // Away while the server writes a quarter append at a time.
        up.store(false, Ordering::SeqCst);
        g.unreachable(member);
        let quarter = "v".repeat(usize::try_from(APPEND / 4)?);
        for i in 0..AWAY_WRITES {
            set(&server, &format!("away{i}"), &quarter)?;
        }
        server.flush_group()?;
        // The server's writes, a write and a barrier at a time, timed, until told to stop.
        let barriers = Arc::new(Mutex::new(Vec::<(Instant, Duration)>::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let writer = {
            let (server, barriers, stop) = (server.clone(), barriers.clone(), stop.clone());
            thread::spawn(move || -> anyhow::Result<()> {
                let mut i = 0usize;
                while !stop.load(Ordering::SeqCst) {
                    let began = Instant::now();
                    set(&server, &format!("during{i}"), "x")?;
                    server.flush_group()?;
                    barriers.lock().push((Instant::now(), began.elapsed()));
                    i = i.saturating_add(1);
                }
                Ok(())
            })
        };
        until("a barrier before the learner is back", || Ok(barriers.lock().len() >= 4))?;
        let reads = g.log_reads();
        noting.store(true, Ordering::SeqCst);
        let back = Instant::now();
        // What it lacks now: every entry through the last the server applied (the writes since go after it).
        let lacked = g.standing().1;
        up.store(true, Ordering::SeqCst);
        let last = format!("away{}", AWAY_WRITES - 1);
        until("the writes made while it was away", || Ok(read(&last)?.is_some()))?;
        let caught_up = back.elapsed();
        stop.store(true, Ordering::SeqCst);
        writer.join().map_err(|_| anyhow::anyhow!("the writer panicked"))??;
        done.store(true, Ordering::SeqCst);
        links.join().ok();
        let pages: Vec<Instant> = pages.lock().iter().filter(|(_, index)| *index <= lacked).map(|(at, _)| *at).collect();
        let barriers = barriers.lock().clone();
        let (first, last_page) = (*pages.first().context("no page of the catch-up reached the learner")?, *pages.last().context("no page")?);
        let between = barriers.iter().filter(|(at, _)| *at > first && *at < last_page).count();
        let before: Vec<Duration> = barriers.iter().filter(|(at, _)| *at < back).map(|(_, took)| *took).collect();
        let during: Vec<Duration> = barriers.iter().filter(|(at, _)| *at >= first && *at <= last_page).map(|(_, took)| *took).collect();
        let most = |t: &[Duration]| t.iter().max().copied().unwrap_or_default();
        eprintln!(
            "B21: caught up {} MiB in {caught_up:?}, its pages over {:?} ({} appends, {} reads of the log's file); {between} of the server's barriers ended among them, the longest {:?} (before it was back, the longest {:?} of {})",
            (AWAY_WRITES as u64 * APPEND / 4) >> 20,
            last_page.saturating_duration_since(first),
            pages.len(),
            g.log_reads().saturating_sub(reads),
            most(&during),
            most(&before),
            before.len(),
        );
        let (span, file_reads) = (last_page.saturating_duration_since(first), g.log_reads().saturating_sub(reads));
        anyhow::ensure!(file_reads.saturating_mul(2) < pages.len() as u64, "the catch-up was read a page at a time: {file_reads} reads for {} appends", pages.len());
        anyhow::ensure!(most(&during).saturating_mul(2) < span, "a barrier waited on the catch-up's reads: {:?} of the {span:?} its pages took", most(&during));
        Ok(())
    }

    /// Where kiln.db stands: its last write's number, and the last entry made durable with it.
    fn state(db: &Path) -> anyhow::Result<(i64, i64)> {
        let c = Connection::open(db)?;
        Ok(c.query_row(&format!("SELECT seq, applied FROM {STATE}"), [], |r| Ok((r.get(0)?, r.get(1)?)))?)
    }

    fn kv(store: &Store, k: &str) -> anyhow::Result<Option<String>> {
        crate::rt::block_on({
            let (store, k) = (store.clone(), k.to_owned());
            async move { store.kv_get(k).await }
        })
    }

    fn set(store: &Store, k: &str, v: &str) -> anyhow::Result<()> {
        crate::rt::block_on({
            let (store, k, v) = (store.clone(), k.to_owned(), v.to_owned());
            async move { store.kv_set(k, v).await }
        })
    }

    /// Goal 11's audit, row B21: kiln.db's commits never wait on the cluster log's device. A learner back from away
    /// (a runner reconnecting) past what the log's cache holds of a group is caught up from the log's file, and the
    /// read holds the log's device (one job at a time) and the group's thread (its fetch waits on it) while it's out,
    /// so the log's next frame waits behind it. kiln.db's commit doesn't: the writer commits to kiln.db, hands the
    /// change to the group's queue, [`QUEUED`] deep, and answers; only a queue that full makes a write wait. Here
    /// the group's thread is held (the leaves' lock, which it takes to apply each entry, before any SQLite work)
    /// while writes are made, standing in for a read of any length on its device: each is answered while it's
    /// held, and the log takes them all once it's let go. The times are printed beside those with the log free. A
    /// few writes a side: each is a commit and a frame flushed, and the learners' tests beside it share the disk.
    #[test]
    fn g11_b21_kiln_db_commits_are_answered_while_the_cluster_log_is_held() -> anyhow::Result<()> {
        const WRITES: usize = 8;
        let dir = tempfile::tempdir()?;
        let server = Store::open_grouped(&dir.path().join("kiln.db"), &dir.path().join("cluster"))?;
        set(&server, "before", "1")?;
        server.flush_group()?;
        let g = server.group().context("grouped")?;
        let timed = |what: &str| -> anyhow::Result<Vec<Duration>> {
            let (tx, rx) = mpsc::channel();
            let s = server.clone();
            let what = what.to_owned();
            let writes = thread::spawn(move || {
                for i in 0..WRITES {
                    let began = Instant::now();
                    let done = set(&s, &format!("{what}{i}"), "x").map(|()| began.elapsed());
                    if tx.send(done.map_err(|e| format!("{e:#}"))).is_err() {
                        return;
                    }
                }
            });
            let mut took = Vec::new();
            for _ in 0..WRITES {
                let done = rx.recv_timeout(Duration::from_secs(30)).map_err(|_| anyhow::anyhow!("a write to kiln.db waited on the cluster log"))?;
                took.push(done.map_err(|e| anyhow::anyhow!(e))?);
            }
            writes.join().map_err(|_| anyhow::anyhow!("the writes' thread panicked"))?;
            took.sort();
            Ok(took)
        };
        let free = timed("free")?;
        let held = g.leaves.lock();
        let applied = g.standing().1;
        let while_held = timed("held")?;
        anyhow::ensure!(g.standing().1 <= applied.saturating_add(1), "the group applied past the held lock: {} after {applied}", g.standing().1);
        drop(held);
        // Answered once every change sent is in the log and applied.
        server.flush_group()?;
        let at = |t: &[Duration], q: usize| t.get(t.len().saturating_sub(1) * q / 100).copied().unwrap_or_default();
        eprintln!(
            "B21: {WRITES} kiln.db commits each, p50/p99/max: the log free {:?}/{:?}/{:?}; the group's thread held {:?}/{:?}/{:?}",
            at(&free, 50),
            at(&free, 99),
            at(&free, 100),
            at(&while_held, 50),
            at(&while_held, 99),
            at(&while_held, 100)
        );
        Ok(())
    }

    #[test]
    fn writes_through_the_group_are_numbered_and_reads_write_nothing() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("kiln.db");
        let store = Store::open_grouped(&db, &dir.path().join("cluster"))?;
        assert!(store.grouped());
        set(&store, "a", "1")?;
        assert_eq!(kv(&store, "a")?.as_deref(), Some("1"), "kept at once, as without the group");
        store.flush_group()?;
        assert_eq!(state(&db)?.0, 1, "the first write");
        assert_eq!(kv(&store, "nothing")?, None);
        set(&store, "b", "2")?;
        assert_eq!(state(&db)?.0, 2, "a read takes no number");
        Ok(())
    }

    /// What every release since P1 does to [`STATE`] as it starts (8adeadba's own statements): its
    /// four columns filled by position, then where kiln.db stands read and said again.
    fn start_a_release_from_before(db: &Path) -> anyhow::Result<()> {
        let c = Connection::open(db)?;
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS cluster_state (one INTEGER PRIMARY KEY CHECK (one = 1), applied INTEGER NOT NULL, term INTEGER NOT NULL, seq INTEGER NOT NULL);
             INSERT OR IGNORE INTO cluster_state VALUES (1, 0, 0, 0);",
        )?;
        let (applied, term): (i64, i64) = c.query_row("SELECT applied, term, seq FROM cluster_state", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
        c.execute("UPDATE cluster_state SET applied = ?1, term = ?2 WHERE one = 1", [applied, term])?;
        Ok(())
    }

    /// A rollback starts the release before on what this one left. A fifth column on [`STATE`]
    /// stopped 8adeadba there: "table cluster_state has 5 columns but 4 values were supplied".
    #[test]
    fn the_release_before_starts_on_a_database_this_one_ran() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("kiln.db");
        {
            let store = Store::open_grouped(&db, &dir.path().join("cluster"))?;
            set(&store, "a", "1")?;
            store.flush_group()?;
        }
        start_a_release_from_before(&db)
    }

    /// The DB query audit (2026-11-06): kiln.db held by another connection past the group's wait (the
    /// store's writer building an index after kiln serves) leaves it not durable yet, not fenced: the
    /// log keeps its entries, and once kiln.db is free the next persist makes it durable. Any other
    /// failure is still the machine's.
    #[test]
    fn dbq_r4_a_busy_kiln_db_is_made_durable_later_not_fenced() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("kiln.db");
        let mut m = Machine::open(&db, None)?;
        m.conn.busy_timeout(Duration::from_millis(20))?;
        let before = m.durable;
        m.applied = Point { index: before.index + 5, term: 1 };
        let other = Connection::open(&db)?;
        other.execute_batch("BEGIN IMMEDIATE")?;
        anyhow::ensure!(m.persist().is_ok(), "busy is not the machine's failure");
        anyhow::ensure!(m.durable == before, "not durable yet: {:?}", m.durable);
        other.execute_batch("COMMIT")?;
        anyhow::ensure!(m.persist().is_ok() && m.durable == m.applied, "durable once kiln.db is free: {:?}", m.durable);
        anyhow::ensure!(stands(&m.conn)?.0.index == m.applied.index, "cluster_state stands where it was applied");
        m.applied = Point { index: m.applied.index + 1, term: 1 };
        m.conn.execute_batch(&format!("DROP TABLE {STATE}"))?;
        anyhow::ensure!(m.persist().is_err(), "another failure fences");
        Ok(())
    }

    /// A database an earlier build of this release ran keeps the configuration on [`STATE`], in a
    /// fifth column. Opened, the column goes and the configuration moves to [`CONF`], learners and
    /// all, and the release before starts on it again.
    #[test]
    fn a_database_an_earlier_build_widened_is_narrowed_and_keeps_its_configuration() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("kiln.db");
        let conf = Conf { voters: vec![SERVER], learners: vec![7, 9], ..Conf::default() };
        {
            let c = Connection::open(&db)?;
            c.execute_batch(&format!("CREATE TABLE {STATE} (one INTEGER PRIMARY KEY CHECK (one = 1), applied INTEGER NOT NULL, term INTEGER NOT NULL, seq INTEGER NOT NULL, conf TEXT);"))?;
            c.execute(&format!("INSERT INTO {STATE} (one, applied, term, seq, conf) VALUES (1, 4, 2, 6, ?1)"), [serde_json::to_string(&conf)?])?;
        }
        let m = Machine::open(&db, None)?;
        assert_eq!(m.configuration.learners, vec![7, 9], "its learners kept");
        assert_eq!((m.applied.index, m.applied.term, m.seq.load(Ordering::SeqCst)), (4, 2, 6), "where it stands kept");
        drop(m);
        let columns: i64 = Connection::open(&db)?.query_row(&format!("SELECT COUNT(*) FROM pragma_table_info('{STATE}')"), [], |r| r.get(0))?;
        assert_eq!(columns, 4, "the four columns every release since P1 fills");
        start_a_release_from_before(&db)?;
        // And this release again: the configuration still there.
        assert_eq!(Machine::open(&db, None)?.configuration.learners, vec![7, 9]);
        Ok(())
    }

    #[test]
    fn a_restart_replays_the_writes_kiln_db_lost_from_the_log() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (db, log) = (dir.path().join("kiln.db"), dir.path().join("cluster"));
        {
            let store = Store::open_grouped(&db, &log)?;
            for i in 0..5 {
                set(&store, &format!("k{i}"), &format!("v{i}"))?;
            }
            store.flush_group()?;
        }
        // kiln.db loses its last two writes (its commits didn't reach the disk; the log's did), and
        // where it stood goes back with them.
        {
            let c = Connection::open(&db)?;
            c.execute_batch(&format!("DELETE FROM kv WHERE k IN ('k3', 'k4'); UPDATE {STATE} SET seq = seq - 2, applied = 0"))?;
        }
        let store = Store::open_grouped(&db, &log)?;
        for i in 0..5 {
            assert_eq!(kv(&store, &format!("k{i}"))?, Some(format!("v{i}")), "k{i} is back from the log");
        }
        assert_eq!(state(&db)?.0, 5, "and so is where kiln.db stands");
        // Writes go on from there.
        set(&store, "k5", "v5")?;
        assert_eq!(state(&db)?.0, 6);
        Ok(())
    }

    /// The events a write's triggers record (crate::events, CP-T2.2 step 8) are among its rows: do
    /// make runs through the group, lose them and their events from kiln.db, and start again, expect
    /// the replay to bring back each event once, as the write made it, not again from the triggers.
    #[test]
    fn cp_t2_2_a_replayed_write_brings_back_its_events_once() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (db, log) = (dir.path().join("kiln.db"), dir.path().join("cluster"));
        let outbox = |db: &Path| -> anyhow::Result<Vec<(i64, String, String)>> {
            let c = Connection::open(db)?;
            let mut st = c.prepare("SELECT id, kind, fact FROM event_outbox ORDER BY id")?;
            let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        };
        {
            let store = Store::open_grouped(&db, &log)?;
            crate::rt::block_on({
                let store = store.clone();
                async move {
                    store
                        .call(|c| {
                            c.execute("INSERT INTO repos (id, name, clone_url, created_at) VALUES ('r', 'acme/app', '', 0)", [])?;
                            for n in 1..=3 {
                                c.execute("INSERT INTO runs (id, repo_id, number, pipeline, event, branch, sha, status, created_at) VALUES (?1, 'r', ?2, 'ci', 'push', 'main', 'abc', 'queued', 0)", rusqlite::params![format!("run{n}"), n])?;
                            }
                            Ok(())
                        })
                        .await
                }
            })?;
            crate::rt::block_on({
                let store = store.clone();
                async move { store.call(|c| Ok(c.execute("UPDATE runs SET status = 'running' WHERE id = 'run3'", []).map(|_| ())?)).await }
            })?;
            store.flush_group()?;
        }
        let made = outbox(&db)?;
        assert_eq!(made.len(), 4, "three runs made and one changed: {made:?}");
        // kiln.db loses its last write (the run's change and its event), and where it stood goes
        // back with it: undone as the disk lost it, by no trigger.
        {
            let c = Connection::open(&db)?;
            c.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false)?;
            c.execute_batch(&format!("UPDATE runs SET status = 'queued' WHERE id = 'run3'; DELETE FROM event_outbox WHERE id = 4; UPDATE {STATE} SET seq = seq - 1, applied = 0"))?;
        }
        drop(Store::open_grouped(&db, &log)?);
        assert_eq!(outbox(&db)?, made, "each event once, as the write made it");
        Ok(())
    }

    #[test]
    fn a_write_that_fails_after_writing_keeps_what_it_kept_and_writers_at_once_all_land() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("kiln.db");
        let store = Store::open_grouped(&db, &dir.path().join("cluster"))?;
        let failed = crate::rt::block_on({
            let s = store.clone();
            async move {
                s.call(|c| -> anyhow::Result<()> {
                    c.execute("INSERT INTO kv (k, v) VALUES ('kept', 'yes')", [])?;
                    anyhow::bail!("and then it failed")
                })
                .await
            }
        });
        assert!(failed.is_err());
        assert_eq!(kv(&store, "kept")?.as_deref(), Some("yes"), "as without the group: what it wrote before failing stays");
        let n = 40;
        crate::rt::block_on({
            let s = store.clone();
            async move {
                let tasks: Vec<_> = (0..n)
                    .map(|i| {
                        let s = s.clone();
                        crate::rt::spawn(async move { s.kv_set(format!("w{i}"), format!("{i}")).await })
                    })
                    .collect();
                for t in tasks {
                    t.await??;
                }
                Ok::<_, anyhow::Error>(())
            }
        })?;
        for i in 0..n {
            assert_eq!(kv(&store, &format!("w{i}"))?, Some(format!("{i}")));
        }
        store.flush_group()?;
        assert_eq!(state(&db)?.0, 1 + n, "each write its number");
        Ok(())
    }

    #[test]
    fn this_node_s_own_tables_go_past_the_group_and_not_through_it() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("kiln.db");
        let store = Store::open_grouped(&db, &dir.path().join("cluster"))?;
        crate::rt::block_on({
            let s = store.clone();
            async move { s.call_local(|c| Ok(c.execute("INSERT INTO ci_log_indexed (leg, at, bytes) VALUES ('leg', 1, 2)", [])?)).await }
        })?;
        assert_eq!(state(&db)?.0, 0, "past the group: no number");
        let through = crate::rt::block_on({
            let s = store.clone();
            async move { s.call(|c| Ok(c.execute("INSERT INTO ci_log_indexed (leg, at, bytes) VALUES ('other', 1, 2)", [])?)).await }
        });
        assert!(through.is_err_and(|e| format!("{e:#}").contains("this node's own tables")));
        let n: i64 = Connection::open(&db)?.query_row("SELECT COUNT(*) FROM ci_log_indexed", [], |r| r.get(0))?;
        assert_eq!(n, 1, "the refused write left nothing");
        Ok(())
    }

    #[test]
    fn a_large_change_goes_in_parts_each_within_an_entry() -> anyhow::Result<()> {
        let rows: Vec<Row> = (0..7).map(|i| Row::Kept { table: "blob".into(), rowid: Some(i), values: vec![capture::Val::Blob(vec![7u8; 3 << 20])] }).collect();
        let parts = entries(42, Change { rows })?;
        assert!(parts.len() >= 3, "{} parts", parts.len());
        let mut seen = 0;
        for (i, p) in parts.iter().enumerate() {
            assert!(p.len() <= LARGEST + (64 << 10), "part {i} is {} bytes", p.len());
            let e: Entry = postcard::from_bytes(p)?;
            assert_eq!((e.seq, e.part as usize, e.parts as usize), (42, i, parts.len()));
            seen += e.rows.len();
        }
        assert_eq!(seen, 7, "every row, once");
        Ok(())
    }

    /// Waits for `ok`, looking every 10 ms, up to a hang's bound: never a pace. A loaded machine's disk takes its
    /// time over the log's flushes, a learner's copy and its writes (30 s ran out under load waiting for a
    /// learner's writes and for its copy, which a calm machine takes in well under a second).
    fn until(what: &str, mut ok: impl FnMut() -> anyhow::Result<bool>) -> anyhow::Result<()> {
        let end = Instant::now() + Duration::from_secs(300);
        while !ok()? {
            if Instant::now() >= end {
                bail!("timed out waiting for {what}");
            }
            thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }

    /// The links between the server's member and a learner, in a thread: each one's messages to the
    /// other, while `up` (a runner away misses them).
    fn link(
        server: Store,
        learner: Arc<Group>,
        member: u64,
        up: Arc<std::sync::atomic::AtomicBool>,
        done: Arc<std::sync::atomic::AtomicBool>,
    ) -> anyhow::Result<thread::JoinHandle<()>> {
        observed_link(server, learner, member, up, done, |_| {})
    }

    fn observed_link(
        server: Store,
        learner: Arc<Group>,
        member: u64,
        up: Arc<std::sync::atomic::AtomicBool>,
        done: Arc<std::sync::atomic::AtomicBool>,
        observed: impl Fn(&[u8]) + Send + 'static,
    ) -> anyhow::Result<thread::JoinHandle<()>> {
        let g = server.group().context("database group missing")?;
        let server_live = crate::liveness::Shared::isolated(SERVER);
        let learner_live = crate::liveness::Shared::isolated(member);
        for (stream, id) in [(&server_live, SERVER), (&learner_live, member)] {
            stream.initialize_for_test(hyper_liveness::Settings {
                local: id,
                run: 1,
                max_peers: 1,
                history: hyper_timing::Exposure::new(),
                resolution: Duration::from_nanos(1),
            })?;
        }
        g.bind_detector(server_live.clone(), SERVER)?;
        learner.bind_detector(learner_live.clone(), SERVER)?;
        Ok(thread::spawn(move || {
            let Some(g) = server.group() else { return };
            let (to_learner, to_server) = (g.outgoing(), learner.outgoing());
            let nodes = [(SERVER, server_live), (member, learner_live)];
            let mut wire = Vec::new();
            let mut flushes = std::collections::HashMap::new();
            let mut measured = BTreeSet::new();
            while !done.load(Ordering::SeqCst) {
                // The database messages below can be lost independently of the node
                // liveness stream. Derive retransmission timing from actual echoes.
                for (id, stream) in &nodes {
                    let now = stream.now_ns();
                    let mut beats = crate::sim::session_liveness::Beats::default();
                    let mut recalibrate = None;
                    stream.with(|l| {
                        if let Some(start) = flushes.remove(id) {
                            l.on_durable(hyper_liveness::Write::Liveness, start, now);
                        }
                        wire.retain(|(from, to, data): &(u64, u64, Vec<u8>)| {
                            if to != id {
                                return true;
                            }
                            let previous = l.round_trip(*from).is_some_and(|r| r.samples() > 0);
                            let before = l.report(*from).map(|r| r.configurations);
                            let _ = l.on_heartbeat(*from, data, now, &mut beats);
                            if before != l.report(*from).map(|r| r.configurations)
                                || !previous && l.round_trip(*from).is_some_and(|r| r.samples() > 0)
                            {
                                recalibrate = Some(*from);
                            }
                            false
                        });
                        if let Some(due) = l.wake()
                            && now >= due
                        {
                            l.on_wait(due, now);
                        }
                        l.poll(now, &mut beats);
                        let other = if *id == SERVER { member } else { SERVER };
                        if l.granularity().is_some() && l.round_trip(other).is_some_and(|r| r.samples() > 0) && measured.insert(*id) {
                            recalibrate = Some(other);
                        }
                    });
                    if beats.flush {
                        flushes.entry(*id).or_insert(now);
                    }
                    for c in beats.changes {
                        stream.notify(crate::liveness::Event::Change(c));
                    }
                    if let Some(peer) = recalibrate {
                        stream.notify(crate::liveness::Event::Timing(peer));
                    }
                    wire.extend(beats.messages.into_iter().map(|(to, msg)| (*id, to, msg)));
                }
                let mut moved = false;
                while let Ok((to, m)) = to_learner.try_recv() {
                    moved = true;
                    if to == member && up.load(Ordering::SeqCst) {
                        observed(&m);
                        learner.step(&m).ok();
                    }
                }
                while let Ok((_, m)) = to_server.try_recv() {
                    moved = true;
                    if up.load(Ordering::SeqCst) {
                        g.step(&m).ok();
                    }
                }
                if !moved {
                    thread::sleep(Duration::from_millis(1));
                }
            }
        }))
    }

    /// A log that has room for `left` more proposals, then none until given more; what it took,
    /// in order; and an item it refuses for good, once.
    struct Room {
        left: usize,
        took: Vec<What>,
        refuse: Option<What>,
    }

    impl Proposer for Room {
        fn room(&self) -> bool {
            self.left > 0
        }

        fn offer(&mut self, item: Item) -> Result<(), String> {
            self.left = self.left.saturating_sub(1);
            if self.refuse == Some(item.what()) {
                self.refuse = None;
                return Err("refused".into());
            }
            self.took.push(item.what());
            Ok(())
        }
    }

    /// The lab's stall (2026-10-24): a replica stalled for room refused the store's writes, and
    /// each was in kiln.db and never in the log. Held, a write the log had no room for goes in
    /// once there is, and before every write sent after it, its parts and the barriers too.
    #[test]
    fn a_write_the_log_had_no_room_for_goes_in_before_every_write_after_it() {
        let mut held = Held::default();
        let mut log = Room { left: 1, took: Vec::new(), refuse: None };
        // Room for one: write 1 goes in; write 2 (two parts) and a flush's barrier wait.
        for item in [Item::Part(1, vec![1; 10]), Item::Part(2, vec![2; 10]), Item::Part(2, vec![2; 5]), Item::Barrier(7)] {
            held.push(item);
        }
        assert!(held.drain(&mut log).is_empty());
        assert_eq!(log.took, [What::Part(1)]);
        assert_eq!(held.bytes, 15, "write 2's parts are held");
        // Write 3, sent while write 2 waits, waits behind it.
        held.push(Item::Part(3, vec![3; 4]));
        assert!(held.drain(&mut log).is_empty());
        assert_eq!(log.took, [What::Part(1)], "nothing goes in without room");
        // Room for two: write 2's parts, and the log is full again before the barrier.
        log.left = 2;
        assert!(held.drain(&mut log).is_empty());
        assert_eq!(log.took, [What::Part(1), What::Part(2), What::Part(2)]);
        // Room: the barrier, then write 3, in the order sent.
        log.left = usize::MAX;
        assert!(held.drain(&mut log).is_empty());
        assert_eq!(log.took, [What::Part(1), What::Part(2), What::Part(2), What::Barrier(7), What::Part(3)]);
        assert_eq!((held.items.len(), held.bytes), (0, 0));
        // A refusal for good, not for room, is said, and what's after it still goes in.
        log.refuse = Some(What::Part(4));
        held.push(Item::Part(4, Vec::new()));
        held.push(Item::Part(5, Vec::new()));
        assert_eq!(held.drain(&mut log), [(What::Part(4), "refused".to_string())]);
        assert_eq!(log.took.last(), Some(&What::Part(5)));
        // Its first part refused, a write's other parts go with it, never offered: the write is
        // in the log whole or not at all. The write after it goes in.
        log.refuse = Some(What::Part(9));
        for item in [Item::Part(9, vec![9; 3]), Item::Part(9, vec![9; 2]), Item::Part(10, Vec::new())] {
            held.push(item);
        }
        let took = log.took.len();
        assert_eq!(held.drain(&mut log), [(What::Part(9), "refused".to_string()), (What::Part(9), "refused".to_string())]);
        assert_eq!(log.took.get(took..), Some(&[What::Part(10)][..]), "only the write after it went in");
        assert_eq!(held.bytes, 0);
        // Given up, everything held is said, in order.
        log.left = 0;
        held.push(Item::Part(6, vec![6]));
        held.push(Item::Barrier(8));
        assert_eq!(held.give_up(), [What::Part(6), What::Barrier(8)]);
        assert_eq!((held.items.len(), held.bytes), (0, 0));
    }

    #[test]
    fn a_learner_starts_from_a_copy_follows_the_log_and_takes_a_new_copy_once_left_behind() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let server = Store::open_grouped(&dir.path().join("kiln.db"), &dir.path().join("cluster"))?;
        set(&server, "before", "1")?;
        let member = member_of("runner-1");
        let g = server.group().context("grouped")?;
        g.learners([member].into());
        until("the learner in the configuration", || Ok(g.point().1.learners.contains(&member)))?;
        let copies = Arc::new(AtomicU64::new(0));
        let fetch: Fetch = {
            let (server, copies) = (server.clone(), copies.clone());
            Arc::new(move |dest: &Path| {
                copies.fetch_add(1, Ordering::SeqCst);
                crate::rt::block_on({
                    let (s, d) = (server.clone(), dest.to_path_buf());
                    async move { s.copy_for_learner(d).await }
                })
            })
        };
        let replica = dir.path().join("runner").join("kiln.db");
        let learner = Arc::new(Group::learner(&replica, &dir.path().join("runner").join("cluster"), member, fetch)?);
        assert_eq!(copies.load(Ordering::SeqCst), 1, "it started from a copy");
        let read = |k: &str| -> anyhow::Result<Option<String>> {
            let c = Connection::open_with_flags(&replica, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            Ok(c.query_row("SELECT v FROM kv WHERE k = ?1", [k], |r| r.get(0)).ok())
        };
        assert_eq!(read("before")?.as_deref(), Some("1"), "the copy holds what was written before it");
        let (up, done) = (Arc::new(std::sync::atomic::AtomicBool::new(true)), Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let links = link(server.clone(), learner.clone(), member, up.clone(), done.clone())?;
        set(&server, "after", "2")?;
        until("the write after the copy on the learner", || Ok(read("after")?.as_deref() == Some("2")))?;
        assert_eq!(learner.standing().0, server.group_standing().map_or(0, |s| s.0), "the learner holds the server's last write");
        // Away while the server writes three times what kiln.db holds, over one row (the log grows, kiln.db doesn't):
        // back, it takes a new copy. Back only once the log starts past it: compactions go out when the log has room
        // for them, so the writes alone don't say one has.
        let away_at = learner.standing().1;
        up.store(false, Ordering::SeqCst);
        let value = "v".repeat(64 << 10);
        let writes = 3 * kiln_db_bytes(&dir.path().join("kiln.db"))? / (64 << 10);
        for i in 0..writes {
            set(&server, "away", &format!("{i}{value}"))?;
        }
        server.flush_group()?;
        until("the server's log starting past the learner", || Ok(g.log_start() > away_at))?;
        up.store(true, Ordering::SeqCst);
        let last = format!("{}{value}", writes.saturating_sub(1));
        until("the writes made while it was away", || Ok(read("away")?.as_deref() == Some(last.as_str())))?;
        assert_eq!(copies.load(Ordering::SeqCst), 2, "left behind by the log, it took a new copy");
        set(&server, "later", "3")?;
        until("a write after the new copy", || Ok(read("later")?.as_deref() == Some("3")))?;
        done.store(true, Ordering::SeqCst);
        links.join().ok();
        Ok(())
    }

    /// kiln.db's bytes, as the group weighs them.
    fn kiln_db_bytes(db: &Path) -> anyhow::Result<u64> {
        Ok(database_bytes(&Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?)?)
    }

    /// Research 01a1b3bbac36 (f9, f11's pick 4): a compaction keeps the newest entries a learner lacking them catches up
    /// from sooner than from a copy of kiln.db, fewer bytes than it holds, within the cadence a compaction checkpoints.
    /// What's kept follows kiln.db's size and the entries' sizes, and no size of its own.
    #[test]
    fn retention_keeps_fewer_bytes_than_kiln_db_within_a_cadence() {
        let (kib, mib) = (1u64 << 10, 1u64 << 20);
        assert_eq!(keep(100, 100 * kib, 2 * mib), 2048, "entries of a KiB: a 2 MiB kiln.db's worth");
        assert_eq!(keep(100, 100 * kib, 3 * mib), 3072, "a larger kiln.db, more of them");
        assert_eq!(keep(100, 100 * 64 * kib, 2 * mib), 32, "entries of 64 KiB, fewer");
        assert_eq!(keep(100, 100 * kib, 1 << 30), CADENCE.0, "within the cadence's entries");
        assert_eq!(keep(10, 10 * 8 * mib, 1 << 40), CADENCE.1 / (8 * mib), "and its bytes");
        assert_eq!(keep(1, mib, 4 * kib), 0, "a kiln.db smaller than an entry: its copy beats replaying any");
    }

    /// Research 01a1b3bbac36 (f9, f11's pick 4): no runner back from away is sent a copy of kiln.db that the log would
    /// have caught it up from sooner. Away while the server writes two thirds of what kiln.db holds over one row (the log
    /// grows, kiln.db doesn't), a learner catches up from the log; away for three times what kiln.db holds, it fetches a
    /// copy. kiln.db first grows by rows of its own, so the shorter absence is many times what the sizes this replaced
    /// kept in tests (16 entries, compacting every 64): they sent the learner a copy after it too.
    #[test]
    fn retention_follows_kiln_dbs_size_and_how_long_a_runner_was_away() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("kiln.db");
        let server = Store::open_grouped(&db, &dir.path().join("cluster"))?;
        set(&server, "before", "1")?;
        let member = member_of("runner-1");
        let g = server.group().context("grouped")?;
        g.learners([member].into());
        until("the learner in the configuration", || Ok(g.point().1.learners.contains(&member)))?;
        let copies = Arc::new(AtomicU64::new(0));
        let fetch: Fetch = {
            let (server, copies) = (server.clone(), copies.clone());
            Arc::new(move |dest: &Path| {
                copies.fetch_add(1, Ordering::SeqCst);
                crate::rt::block_on({
                    let (s, d) = (server.clone(), dest.to_path_buf());
                    async move { s.copy_for_learner(d).await }
                })
            })
        };
        let replica = dir.path().join("runner").join("kiln.db");
        let learner = Arc::new(Group::learner(&replica, &dir.path().join("runner").join("cluster"), member, fetch)?);
        let read = |k: &str| -> anyhow::Result<Option<String>> {
            let c = Connection::open_with_flags(&replica, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            Ok(c.query_row("SELECT v FROM kv WHERE k = ?1", [k], |r| r.get(0)).ok())
        };
        let (up, done) = (Arc::new(std::sync::atomic::AtomicBool::new(true)), Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let links = link(server.clone(), learner.clone(), member, up.clone(), done.clone())?;
        let value = "v".repeat(64 << 10);
        // Away while the server overwrites one row `writes` times, back once the log kept what it lacks (or, `left`
        // behind, once the log starts past it): the copies it took to catch up.
        let away = |writes: u64, left: bool| -> anyhow::Result<u64> {
            let (before, away_at) = (copies.load(Ordering::SeqCst), learner.standing().1);
            up.store(false, Ordering::SeqCst);
            g.unreachable(member);
            for i in 0..writes {
                set(&server, "away", &format!("{i}{value}"))?;
            }
            server.flush_group()?;
            if left {
                until("the server's log starting past the learner", || Ok(g.log_start() > away_at))?;
            }
            anyhow::ensure!(left || g.log_start() <= away_at, "the log keeps the {writes} writes the learner lacks: it starts at {}, past {away_at}", g.log_start());
            up.store(true, Ordering::SeqCst);
            let last = format!("{}{value}", writes.saturating_sub(1));
            until("the writes made while it was away", || Ok(read("away")?.as_deref() == Some(last.as_str())))?;
            Ok(copies.load(Ordering::SeqCst).saturating_sub(before))
        };
        let checked = (|| -> anyhow::Result<()> {
            for i in 0..160 {
                set(&server, &format!("grow{i}"), &value)?;
            }
            until("kiln.db's growth on the learner", || Ok(read("grow159")?.is_some()))?;
            let fits = kiln_db_bytes(&db)? / (64 << 10);
            let caught_up = away(2 * fits / 3, false)?;
            anyhow::ensure!(caught_up == 0, "lacking less than kiln.db holds, it caught up from the log, not {caught_up} copies");
            let left = away(3 * fits, true)?;
            anyhow::ensure!(left == 1, "lacking more than kiln.db holds, it fetched a copy, not {left}");
            Ok(())
        })();
        done.store(true, Ordering::SeqCst);
        links.join().ok();
        checked
    }

    /// A write kiln.db holds and the log never got (the server stopped before it reached the log,
    /// or the log had no room past what's held): a learner meets it as a write number past the
    /// next, and takes a copy of the database before it applies anything after it. Its last write
    /// stays behind the server's until then, so its front door answers nothing from it.
    #[test]
    fn a_learner_that_meets_a_write_the_log_lacks_takes_a_copy_before_it_goes_on() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("kiln.db");
        let server = Store::open_grouped(&db, &dir.path().join("cluster"))?;
        set(&server, "before", "1")?;
        let member = member_of("runner-1");
        let g = server.group().context("grouped")?;
        g.learners([member].into());
        until("the learner in the configuration", || Ok(g.point().1.learners.contains(&member)))?;
        let copies = Arc::new(AtomicU64::new(0));
        let fetch: Fetch = {
            let (server, copies) = (server.clone(), copies.clone());
            Arc::new(move |dest: &Path| {
                copies.fetch_add(1, Ordering::SeqCst);
                crate::rt::block_on({
                    let (s, d) = (server.clone(), dest.to_path_buf());
                    async move { s.copy_for_learner(d).await }
                })
            })
        };
        let replica = dir.path().join("runner").join("kiln.db");
        let learner = Arc::new(Group::learner(&replica, &dir.path().join("runner").join("cluster"), member, fetch)?);
        let read = |k: &str| -> anyhow::Result<Option<String>> {
            let c = Connection::open_with_flags(&replica, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            Ok(c.query_row("SELECT v FROM kv WHERE k = ?1", [k], |r| r.get(0)).ok())
        };
        let (up, done) = (Arc::new(std::sync::atomic::AtomicBool::new(true)), Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let links = link(server.clone(), learner.clone(), member, up.clone(), done.clone())?;
        set(&server, "after", "2")?;
        until("the write after the copy on the learner", || Ok(read("after")?.as_deref() == Some("2")))?;
        assert_eq!(copies.load(Ordering::SeqCst), 1, "it started from a copy");
        // A write kiln.db commits that never reaches the log, as a stop before it did leaves one.
        let lost = g.next_seq();
        {
            let c = Connection::open(&db)?;
            c.execute("INSERT INTO kv (k, v) VALUES ('lost', 'l')", [])?;
            c.execute(&format!("UPDATE {STATE} SET seq = ?1 WHERE one = 1"), [i64::try_from(lost)?])?;
        }
        g.seq.store(lost, Ordering::SeqCst);
        // The next write is numbered past it: the learner meets the gap.
        set(&server, "next", "3")?;
        until("the write after the gap on the learner", || Ok(read("next")?.as_deref() == Some("3")))?;
        assert_eq!(read("lost")?.as_deref(), Some("l"), "it holds the write the log lacked");
        assert_eq!(copies.load(Ordering::SeqCst), 2, "it took a copy for it");
        set(&server, "later", "4")?;
        until("a write after the copy", || Ok(read("later")?.as_deref() == Some("4")))?;
        assert_eq!(copies.load(Ordering::SeqCst), 2, "one copy for the gap, not one a write");
        assert_eq!(learner.standing().0, server.group_standing().map_or(0, |s| s.0), "the learner holds the server's last write");
        done.store(true, Ordering::SeqCst);
        links.join().ok();
        Ok(())
    }

    /// A replica a build before the mark kept may have gone on past a write the log lacked (its
    /// learners took no copy at a gap), its last write past the hole and looking whole: it's copied
    /// again as it starts, once. So is one a build before stood since (a rollback, then forward).
    #[test]
    fn a_replica_an_earlier_build_kept_is_copied_again_as_it_starts_once() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let server = Store::open_grouped(&dir.path().join("kiln.db"), &dir.path().join("cluster"))?;
        set(&server, "before", "1")?;
        let member = member_of("runner-1");
        let g = server.group().context("grouped")?;
        g.learners([member].into());
        until("the learner in the configuration", || Ok(g.point().1.learners.contains(&member)))?;
        let copies = Arc::new(AtomicU64::new(0));
        let fetch: Fetch = {
            let (server, copies) = (server.clone(), copies.clone());
            Arc::new(move |dest: &Path| {
                copies.fetch_add(1, Ordering::SeqCst);
                crate::rt::block_on({
                    let (s, d) = (server.clone(), dest.to_path_buf());
                    async move { s.copy_for_learner(d).await }
                })
            })
        };
        let (replica, logs) = (dir.path().join("runner").join("kiln.db"), dir.path().join("runner").join("cluster"));
        let read = |k: &str| -> anyhow::Result<Option<String>> {
            let c = Connection::open_with_flags(&replica, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            Ok(c.query_row("SELECT v FROM kv WHERE k = ?1", [k], |r| r.get(0)).ok())
        };
        // The learner starts, follows the server until it holds `k`, and stops.
        let follow = |k: &str| -> anyhow::Result<()> {
            let learner = Arc::new(Group::learner(&replica, &logs, member, fetch.clone())?);
            let (up, done) = (Arc::new(std::sync::atomic::AtomicBool::new(true)), Arc::new(std::sync::atomic::AtomicBool::new(false)));
            let links = link(server.clone(), learner.clone(), member, up, done.clone())?;
            let held = until(&format!("{k} on the learner"), || Ok(read(k)?.is_some()));
            done.store(true, Ordering::SeqCst);
            links.join().ok();
            held
        };
        set(&server, "after", "2")?;
        follow("after")?;
        assert_eq!(copies.load(Ordering::SeqCst), 1, "it started from a copy");
        // As a build before the mark leaves it: the write the log lacked missing, its last write
        // past it, and no mark.
        {
            let c = Connection::open(&replica)?;
            c.execute_batch(&format!("DELETE FROM kv WHERE k = 'after'; DROP TABLE {MARK};"))?;
        }
        set(&server, "next", "3")?;
        follow("next")?;
        assert_eq!(copies.load(Ordering::SeqCst), 2, "it took a copy as it started");
        assert_eq!(read("after")?.as_deref(), Some("2"), "the copy holds the write it lacked");
        // This build's replica goes on from where it is.
        set(&server, "later", "4")?;
        follow("later")?;
        assert_eq!(copies.load(Ordering::SeqCst), 2, "a replica this build kept isn't copied again");
        // A build before stood it since: where it stands moved on past the mark.
        {
            let c = Connection::open(&replica)?;
            c.execute(&format!("UPDATE {MARK} SET applied = applied - 1"), [])?;
        }
        set(&server, "last", "5")?;
        follow("last")?;
        assert_eq!(copies.load(Ordering::SeqCst), 3, "one a build before stood since is copied again");
        Ok(())
    }

    /// The server restarts (a deploy) while a runner's learner goes on: the restarted server leads
    /// a new term from its own files, and the learner follows it as it followed the one before
    /// (production, 2026-10-25: adacachy's learner applied nothing after the server restarted).
    #[test]
    fn a_learner_follows_the_server_after_it_restarts() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (db, logs) = (dir.path().join("kiln.db"), dir.path().join("cluster"));
        let server = Store::open_grouped(&db, &logs)?;
        set(&server, "before", "1")?;
        let member = member_of("runner-1");
        let g = server.group().context("grouped")?;
        g.learners([member].into());
        until("the learner in the configuration", || Ok(g.point().1.learners.contains(&member)))?;
        // Copies come from whichever server runs now (none while it's stopped).
        let current = Arc::new(Mutex::new(Some(server.clone())));
        let fetch: Fetch = {
            let current = current.clone();
            Arc::new(move |dest: &Path| {
                let (s, d) = (current.lock().clone().context("the server is stopped")?, dest.to_path_buf());
                crate::rt::block_on(async move { s.copy_for_learner(d).await })
            })
        };
        let replica = dir.path().join("runner").join("kiln.db");
        let learner = Arc::new(Group::learner(&replica, &dir.path().join("runner").join("cluster"), member, fetch)?);
        let read = |k: &str| -> anyhow::Result<Option<String>> {
            let c = Connection::open_with_flags(&replica, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            Ok(c.query_row("SELECT v FROM kv WHERE k = ?1", [k], |r| r.get(0)).ok())
        };
        let (up, done) = (Arc::new(std::sync::atomic::AtomicBool::new(true)), Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let links = link(server.clone(), learner.clone(), member, up.clone(), done.clone())?;
        for i in 0..50 {
            set(&server, &format!("w{i}"), "x")?;
        }
        until("the writes on the learner", || Ok(read("w49")?.as_deref() == Some("x")))?;
        // The server stops (its links with it) and starts again on its files; the learner goes on.
        done.store(true, Ordering::SeqCst);
        links.join().ok();
        *current.lock() = None;
        drop(server);
        let server = Store::open_grouped(&db, &logs)?;
        *current.lock() = Some(server.clone());
        let (up, done) = (Arc::new(std::sync::atomic::AtomicBool::new(true)), Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let links = link(server.clone(), learner.clone(), member, up, done.clone())?;
        set(&server, "after", "2")?;
        let followed = until("a write after the restart on the learner", || Ok(read("after")?.as_deref() == Some("2")));
        done.store(true, Ordering::SeqCst);
        links.join().ok();
        followed
    }

    /// As in production on 2026-10-25: the server restarts, writes go on while the runner is away,
    /// and the runner's learner starts again on its replica (no copy: this build kept it) once the
    /// runner is back. It follows the restarted server from where its replica stands.
    #[test]
    fn a_learner_started_again_on_its_replica_follows_a_restarted_server() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (db, logs) = (dir.path().join("kiln.db"), dir.path().join("cluster"));
        let server = Store::open_grouped(&db, &logs)?;
        set(&server, "before", "1")?;
        let member = member_of("runner-1");
        {
            let g = server.group().context("grouped")?;
            g.learners([member].into());
            until("the learner in the configuration", || Ok(g.point().1.learners.contains(&member)))?;
        }
        let current = Arc::new(Mutex::new(Some(server.clone())));
        let copies = Arc::new(AtomicU64::new(0));
        let fetch: Fetch = {
            let (current, copies) = (current.clone(), copies.clone());
            Arc::new(move |dest: &Path| {
                copies.fetch_add(1, Ordering::SeqCst);
                let (s, d) = (current.lock().clone().context("the server is stopped")?, dest.to_path_buf());
                crate::rt::block_on(async move { s.copy_for_learner(d).await })
            })
        };
        let (replica, learner_logs) = (dir.path().join("runner").join("kiln.db"), dir.path().join("runner").join("cluster"));
        let read = |k: &str| -> anyhow::Result<Option<String>> {
            let c = Connection::open_with_flags(&replica, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            Ok(c.query_row("SELECT v FROM kv WHERE k = ?1", [k], |r| r.get(0)).ok())
        };
        let learner = Arc::new(Group::learner(&replica, &learner_logs, member, fetch.clone())?);
        let (up, done) = (Arc::new(std::sync::atomic::AtomicBool::new(true)), Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let links = link(server.clone(), learner.clone(), member, up, done.clone())?;
        for i in 0..50 {
            set(&server, &format!("w{i}"), "x")?;
        }
        until("the writes on the learner", || Ok(read("w49")?.as_deref() == Some("x")))?;
        // The server restarts; writes go on while the runner is away; then its learner starts again.
        done.store(true, Ordering::SeqCst);
        links.join().ok();
        *current.lock() = None;
        drop(server);
        let server = Store::open_grouped(&db, &logs)?;
        *current.lock() = Some(server.clone());
        for i in 0..50 {
            set(&server, &format!("gap{i}"), "y")?;
        }
        drop(learner);
        let learner = Arc::new(Group::learner(&replica, &learner_logs, member, fetch)?);
        let (up, done) = (Arc::new(std::sync::atomic::AtomicBool::new(true)), Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let links = link(server.clone(), learner.clone(), member, up, done.clone())?;
        set(&server, "after", "2")?;
        let followed = until("a write after both restarts on the learner", || Ok(read("after")?.as_deref() == Some("2")));
        eprintln!("copies {}, learner standing {:?}, server {:?}", copies.load(Ordering::SeqCst), learner.standing(), server.group_standing());
        done.store(true, Ordering::SeqCst);
        links.join().ok();
        followed?;
        assert_eq!(read("gap49")?.as_deref(), Some("y"), "with the writes made while it was away");
        Ok(())
    }

    /// The restarted server's first probe of a learner is lost on the way and nobody says so (it
    /// went into a connection that was going): the leader sends it again a beat later, and the
    /// learner follows (production, 2026-10-25: without a timing the leader never did, and
    /// adacachy's learner waited for hours, until the next restart).
    #[test]
    fn a_learner_follows_a_restarted_server_whose_first_probe_was_lost() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (db, logs) = (dir.path().join("kiln.db"), dir.path().join("cluster"));
        let server = Store::open_grouped(&db, &logs)?;
        set(&server, "before", "1")?;
        let member = member_of("runner-1");
        {
            let g = server.group().context("grouped")?;
            g.learners([member].into());
            until("the learner in the configuration", || Ok(g.point().1.learners.contains(&member)))?;
        }
        let current = Arc::new(Mutex::new(Some(server.clone())));
        let fetch: Fetch = {
            let current = current.clone();
            Arc::new(move |dest: &Path| {
                let (s, d) = (current.lock().clone().context("the server is stopped")?, dest.to_path_buf());
                crate::rt::block_on(async move { s.copy_for_learner(d).await })
            })
        };
        let replica = dir.path().join("runner").join("kiln.db");
        let read = |k: &str| -> anyhow::Result<Option<String>> {
            let c = Connection::open_with_flags(&replica, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            Ok(c.query_row("SELECT v FROM kv WHERE k = ?1", [k], |r| r.get(0)).ok())
        };
        let learner = Arc::new(Group::learner(&replica, &dir.path().join("runner").join("cluster"), member, fetch)?);
        let (up, done) = (Arc::new(std::sync::atomic::AtomicBool::new(true)), Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let links = link(server.clone(), learner.clone(), member, up, done.clone())?;
        set(&server, "w", "x")?;
        until("a write on the learner", || Ok(read("w")?.as_deref() == Some("x")))?;
        done.store(true, Ordering::SeqCst);
        links.join().ok();
        *current.lock() = None;
        drop(server);
        // The restarted server's messages are dropped, unsaid, until its first probe has gone.
        let server = Store::open_grouped(&db, &logs)?;
        *current.lock() = Some(server.clone());
        let (up, done) = (Arc::new(std::sync::atomic::AtomicBool::new(false)), Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let links = link(server.clone(), learner.clone(), member, up.clone(), done.clone())?;
        set(&server, "lost", "y")?;
        thread::sleep(Duration::from_millis(500));
        up.store(true, Ordering::SeqCst);
        set(&server, "after", "2")?;
        let followed = until("a write after the lost probe on the learner", || Ok(read("after")?.as_deref() == Some("2")));
        done.store(true, Ordering::SeqCst);
        links.join().ok();
        followed
    }

    /// A learner whose group stops (here a gap it can't fetch a copy for) says so and why, and
    /// applies nothing more: its runner starts it again rather than keep it (adacachy's, on
    /// 2026-10-25, sat for hours applying nothing).
    #[test]
    fn a_learner_whose_group_stopped_says_why() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("kiln.db");
        let server = Store::open_grouped(&db, &dir.path().join("cluster"))?;
        set(&server, "before", "1")?;
        let member = member_of("runner-1");
        let g = server.group().context("grouped")?;
        g.learners([member].into());
        until("the learner in the configuration", || Ok(g.point().1.learners.contains(&member)))?;
        // The first copy comes; every one after fails.
        let copies = Arc::new(AtomicU64::new(0));
        let fetch: Fetch = {
            let (server, copies) = (server.clone(), copies.clone());
            Arc::new(move |dest: &Path| {
                if copies.fetch_add(1, Ordering::SeqCst) > 0 {
                    anyhow::bail!("the server is away");
                }
                crate::rt::block_on({
                    let (s, d) = (server.clone(), dest.to_path_buf());
                    async move { s.copy_for_learner(d).await }
                })
            })
        };
        let replica = dir.path().join("runner").join("kiln.db");
        let learner = Arc::new(Group::learner(&replica, &dir.path().join("runner").join("cluster"), member, fetch)?);
        let (up, done) = (Arc::new(std::sync::atomic::AtomicBool::new(true)), Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let links = link(server.clone(), learner.clone(), member, up, done.clone())?;
        assert_eq!(learner.stopped(), None, "it follows");
        // A write kiln.db holds and the log lacks: the learner meets a gap it can't copy over.
        let lost = g.next_seq();
        {
            let c = Connection::open(&db)?;
            c.execute("INSERT INTO kv (k, v) VALUES ('lost', 'l')", [])?;
            c.execute(&format!("UPDATE {STATE} SET seq = ?1 WHERE one = 1"), [i64::try_from(lost)?])?;
        }
        g.seq.store(lost, Ordering::SeqCst);
        set(&server, "next", "3")?;
        let stopped = until("the learner's group stopped", || Ok(learner.stopped().is_some()));
        done.store(true, Ordering::SeqCst);
        links.join().ok();
        stopped?;
        assert!(learner.stopped().is_some_and(|why| !why.is_empty()), "it says why: {:?}", learner.stopped());
        assert!(copies.load(Ordering::SeqCst) > u64::from(FETCH_TRIES), "it tried for a copy first");
        Ok(())
    }

    /// A machine's older runner process lets its replica go as the newest takes it, told both at
    /// once: the newest's learner leaves the replica alone until the older has closed it, and then
    /// copies it again (it was kept by a build before the mark).
    #[test]
    fn a_learner_waits_for_another_process_to_let_its_replica_go() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let server = Store::open_grouped(&dir.path().join("kiln.db"), &dir.path().join("cluster"))?;
        set(&server, "before", "1")?;
        let member = member_of("runner-1");
        let g = server.group().context("grouped")?;
        g.learners([member].into());
        until("the learner in the configuration", || Ok(g.point().1.learners.contains(&member)))?;
        let copies = Arc::new(AtomicU64::new(0));
        let fetch: Fetch = {
            let (server, copies) = (server.clone(), copies.clone());
            Arc::new(move |dest: &Path| {
                copies.fetch_add(1, Ordering::SeqCst);
                crate::rt::block_on({
                    let (s, d) = (server.clone(), dest.to_path_buf());
                    async move { s.copy_for_learner(d).await }
                })
            })
        };
        let (replica, logs) = (dir.path().join("runner").join("kiln.db"), dir.path().join("runner").join("cluster"));
        drop(Group::learner(&replica, &logs, member, fetch.clone())?);
        assert_eq!(copies.load(Ordering::SeqCst), 1, "it started from a copy");
        // The older process, from a build before the mark, with the replica open.
        let older = Connection::open(&replica)?;
        older.execute_batch(&format!("DROP TABLE {MARK}"))?;
        let starting = {
            let (replica, logs, fetch) = (replica.clone(), logs.clone(), fetch.clone());
            thread::spawn(move || Group::learner(&replica, &logs, member, fetch).map(drop))
        };
        thread::sleep(Duration::from_secs(2));
        assert!(!starting.is_finished(), "it waits while another process has the replica open");
        assert_eq!(copies.load(Ordering::SeqCst), 1, "and takes no copy meanwhile");
        drop(older);
        starting.join().map_err(|_| anyhow::anyhow!("the learner's start panicked"))??;
        assert_eq!(copies.load(Ordering::SeqCst), 2, "let go, the replica is copied again");
        Ok(())
    }

    /// How long a write takes through the group and without it, on a disk (`KILN_BENCH_DIR`, else
    /// the temporary folder): `cargo test -p kiln --lib how_long_a_write_takes -- --ignored --nocapture`.
    #[test]
    #[ignore = "a measure, not a check: run by hand"]
    fn how_long_a_write_takes() -> anyhow::Result<()> {
        let base = std::env::var("KILN_BENCH_DIR").map(std::path::PathBuf::from).unwrap_or_else(|_| std::env::temp_dir());
        for grouped in [false, true] {
            let dir = base.join(format!("kiln-write-bench-{}", crate::util::new_id()));
            let db = dir.join("kiln.db");
            let store = if grouped { Store::open_grouped(&db, &dir.join("cluster"))? } else { Store::open(&db)? };
            let mut took = Vec::new();
            for i in 0..400 {
                let s = store.clone();
                let t = Instant::now();
                crate::rt::block_on(async move { s.kv_set(format!("k{i}"), "v".repeat(200)).await })?;
                took.push(t.elapsed());
            }
            let flushed = Instant::now();
            store.flush_group()?;
            took.sort();
            let at = |q: usize| took.get(took.len() * q / 100).copied().unwrap_or_default();
            eprintln!(
                "{}: p50 {:?} p95 {:?} p99 {:?} max {:?}; the log caught up {:?} after the last",
                if grouped { "through the group" } else { "directly" },
                at(50),
                at(95),
                at(99),
                took.last().copied().unwrap_or_default(),
                flushed.elapsed()
            );
            drop(store);
            std::fs::remove_dir_all(&dir).ok();
        }
        Ok(())
    }

    /// W27-R08 (docs/ci.md, the cluster group's custody): a member's leaves say a stretch of the
    /// log by the SHA-256 of their leaves, or why not: it starts before them, or runs past them. They
    /// keep the newest, at most as many as they may; one out of turn (an image taken) starts them
    /// again; and a stretch's digest changes with any leaf in it, not with one outside it.
    #[test]
    fn w27_r08_leaves_say_a_stretch_of_the_log_or_why_not() -> anyhow::Result<()> {
        let one = |i: u64, b: u8| leaf(i, 1, false, &[], &[b]);
        let mut l = Leaves::new(10, 4);
        for i in 11..=13 {
            l.push(i, one(i, 0));
        }
        assert_eq!((l.base(), l.last()), (10, 13));
        assert_eq!(l.digest(9, 12), Err(Short::Before(10)), "it starts before what's held");
        assert_eq!(l.digest(10, 14), Err(Short::Ahead(13)), "it runs past what's applied");
        let all = l.digest(10, 13).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let mut other = Leaves::new(10, 4);
        for i in 11..=13 {
            other.push(i, one(i, u8::from(i == 12)));
        }
        assert_ne!(other.digest(10, 13), Ok(all.clone()), "entry 12 came changed");
        assert_eq!(other.digest(12, 13), l.digest(12, 13), "a stretch past it holds");
        for i in 14..=15 {
            l.push(i, one(i, 0));
        }
        assert_eq!((l.base(), l.last()), (11, 15), "the newest four");
        l.push(20, one(20, 0));
        assert_eq!((l.base(), l.last()), (19, 20), "one out of turn starts them again");
        assert_ne!(leaf(5, 1, false, &[1], &[]), leaf(5, 1, false, &[], &[1]), "what an entry carries is its context, then its data");
        Ok(())
    }

    /// W27-R08 (docs/ci.md, the cluster group's custody): the server and its learner keep the same
    /// leaves of the same entries, so a checkpoint of the log the server says holds on the learner.
    /// An entry changed on its way (the message made again whole, past its checksum, as a link that
    /// changes what it carries would) leaves the learner holding other than the server wrote, and its
    /// checkpoint doesn't hold; copied again, the learner holds what the server wrote, and the
    /// checkpoints after it hold. Each stretch is checked once both have applied it, whatever the
    /// timing: a member says the entry it applied last only once its turn of applying ends, after
    /// it answered a flush.
    #[test]
    fn w27_r08_a_checkpoint_holds_on_a_learner_only_as_the_server_logged_its_entries() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let server = Store::open_grouped(&dir.path().join("kiln.db"), &dir.path().join("cluster"))?;
        set(&server, "before", "1")?;
        let member = member_of("runner-1");
        let g = server.group().context("grouped")?;
        g.learners([member].into());
        until("the learner in the configuration", || Ok(g.point().1.learners.contains(&member)))?;
        let fetch: Fetch = {
            let server = server.clone();
            Arc::new(move |dest: &Path| {
                let (s, d) = (server.clone(), dest.to_path_buf());
                crate::rt::block_on(async move { s.copy_for_learner(d).await })
            })
        };
        let replica = dir.path().join("runner").join("kiln.db");
        let learner = Arc::new(Group::learner(&replica, &dir.path().join("runner").join("cluster"), member, fetch)?);
        let read = |k: &str| -> anyhow::Result<Option<String>> {
            let c = Connection::open_with_flags(&replica, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            Ok(c.query_row("SELECT v FROM kv WHERE k = ?1", [k], |r| r.get(0)).ok())
        };
        // The links between them, the first entry with a write in it past the learner's copy
        // changed on its way, and every copy of it sent again (after a refusal). Not one the copy
        // holds: the leader sends the new learner messages it held for it from before the copy, and
        // may send it entries the copy holds, which it passes over. The first message with an entry
        // past the copy is that entry's first sending.
        let copied = learner.leaves_from();
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let picked = Arc::new(AtomicU64::new(0));
        let links = {
            let (server, learner, done, picked) = (server.clone(), learner.clone(), done.clone(), picked.clone());
            thread::spawn(move || {
                let Some(g) = server.group() else { return };
                let (to_learner, to_server) = (g.outgoing(), learner.outgoing());
                let changes = |e: &hyper_raft::proto::Entry, picked: u64| !e.data.is_empty() && if picked == 0 { e.index > copied } else { e.index == picked };
                while !done.load(Ordering::SeqCst) {
                    let mut moved = false;
                    while let Ok((to, bytes)) = to_learner.try_recv() {
                        moved = true;
                        if to != member {
                            continue;
                        }
                        let bytes = match Message::decode(&bytes) {
                            Ok(mut m) if m.entries.iter().any(|e| changes(e, picked.load(Ordering::SeqCst))) => {
                                for e in m.entries.iter_mut() {
                                    if changes(e, picked.load(Ordering::SeqCst))
                                        && let Some(b) = e.data.last_mut()
                                    {
                                        *b ^= 0x01;
                                        picked.store(e.index, Ordering::SeqCst);
                                    }
                                }
                                m.encode_to_vec()
                            }
                            _ => bytes,
                        };
                        learner.step(&bytes).ok();
                    }
                    while let Ok((_, bytes)) = to_server.try_recv() {
                        moved = true;
                        g.step(&bytes).ok();
                    }
                    if !moved {
                        thread::sleep(Duration::from_millis(1));
                    }
                }
            })
        };
        let checked = (|| -> anyhow::Result<()> {
            set(&server, "after", "2")?;
            server.flush_group()?;
            // The stretch from the learner's copy to the entry the link changed, once both applied it.
            until("the link changing an entry", || Ok(picked.load(Ordering::SeqCst) != 0))?;
            let changed = picked.load(Ordering::SeqCst);
            until("the server and the learner applying it", || Ok(g.standing().1 >= changed && learner.standing().1 >= changed))?;
            anyhow::ensure!(changed > copied, "the link changed entry {changed}, which the learner's copy holds (it holds those to {copied})");
            let (said, held) = (g.digest(copied, changed), learner.digest(copied, changed));
            anyhow::ensure!(said.is_ok() && held.is_ok() && said != held, "the changed entry changes the learner's checkpoint: kiln's {said:?}, the learner's {held:?}");
            anyhow::ensure!(read("after")?.as_deref() != Some("2"), "the learner holds what came, not what the server wrote");
            // Copied again: what the server wrote; and the stretch after the changed entry, to what
            // both applied of the writes after the copy, holds.
            learner.copy_again()?;
            anyhow::ensure!(read("after")?.as_deref() == Some("2"), "the copy holds what the server wrote");
            for i in 0..5 {
                set(&server, &format!("later{i}"), "x")?;
            }
            server.flush_group()?;
            until("the writes after the copy on the learner", || Ok(read("later4")?.as_deref() == Some("x")))?;
            until("both saying they applied past the changed entry", || Ok(g.standing().1 > changed && learner.standing().1 > changed))?;
            let applied = g.standing().1.min(learner.standing().1);
            anyhow::ensure!(g.digest(changed, applied) == learner.digest(changed, applied), "a checkpoint after the changed entry holds");
            Ok(())
        })();
        done.store(true, Ordering::SeqCst);
        links.join().ok();
        checked
    }

    /// Cluster Raft P3 & P4: by default (star transport) 3-node fleets stay 1-voter so restarts
    /// never brick; once `set_multi_voter(true)` is enabled over peer-to-peer links, a >=3-node
    /// fleet promotes to a 3-voter quorum via `ConfChangeV2`, and `confirm_singleton_lease` /
    /// `holds_singleton_lease` verify real quorum ReadIndex leadership (and fail when partitioned).
    #[test]
    fn p3_multi_voter_promotes_three_voters_and_p4_singleton_lease_tracks_leader() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let server = Store::open_grouped(&dir.path().join("kiln.db"), &dir.path().join("cluster"))?;
        let g = server.group().context("grouped")?;
        assert_eq!(g.voters(), vec![SERVER]);
        assert!(g.is_leader() && g.holds_singleton_lease(), "leader must hold P4 singleton lease");
        assert!(g.singleton_epoch().is_some(), "leader must expose P4 singleton epoch");

        let fetch: Fetch = {
            let server = server.clone();
            Arc::new(move |dest: &Path| {
                let (s, d) = (server.clone(), dest.to_path_buf());
                crate::rt::block_on(async move { s.copy_for_learner(d).await })
            })
        };
        let m2 = member_of("node-2");
        let m3 = member_of("node-3");
        let p2 = Arc::new(Group::learner(&dir.path().join("n2").join("kiln.db"), &dir.path().join("n2").join("cluster"), m2, fetch.clone())?);
        let p3 = Arc::new(Group::learner(&dir.path().join("n3").join("kiln.db"), &dir.path().join("n3").join("cluster"), m3, fetch)?);
        assert!(!p2.holds_singleton_lease(), "learner must not hold P4 singleton lease");

        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let partitioned = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let links = {
            let (server, p2, p3, done, partitioned) = (server.clone(), p2.clone(), p3.clone(), done.clone(), partitioned.clone());
            thread::spawn(move || {
                let Some(g) = server.group() else { return };
                let peers: [(u64, &Group); 3] = [(SERVER, g), (m2, &p2), (m3, &p3)];
                while !done.load(Ordering::SeqCst) {
                    let mut moved = false;
                    let cut = partitioned.load(Ordering::Acquire);
                    for (from_id, src) in &peers {
                        while let Ok((to, bytes)) = src.outgoing().try_recv() {
                            moved = true;
                            if cut && (*from_id == SERVER || to == SERVER) {
                                continue;
                            }
                            if let Some((_, dst)) = peers.iter().find(|(id, _)| *id == to) {
                                let _ = dst.step(&bytes);
                            }
                        }
                    }
                    if !moved {
                        thread::sleep(Duration::from_millis(1));
                    }
                }
            })
        };

        let checked = (|| -> anyhow::Result<()> {
            // Default star-topology safety: 3 peers stay 1-voter until multi-voter is enabled.
            g.learners([m2, m3].into());
            until("m2 and m3 added as learners", || {
                let conf = g.point().1;
                Ok(conf.learners.contains(&m2) && conf.learners.contains(&m3))
            })?;
            assert_eq!(g.voters(), vec![SERVER], "default star transport must stay 1-voter");

            // Enabling multi-voter on a 2-node fleet still stays 1-voter.
            g.learners([m2].into());
            until("m3 removed as learner", || Ok(!g.point().1.learners.contains(&m3)))?;
            g.set_multi_voter(true);
            server.flush_group()?;
            assert_eq!(g.voters(), vec![SERVER], "2-node fleet must stay 1-voter");

            // 3-node fleet with P2P cluster links promotes both peers to a 3-voter quorum.
            g.learners([m2, m3].into());
            until("3-voter quorum promoted", || Ok(g.voters().len() == 3))?;
            set(&server, "quorum-key", "committed")?;
            server.flush_group()?;
            let read_on = |p: &Path| -> anyhow::Result<Option<String>> {
                let c = Connection::open_with_flags(p, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
                Ok(c.query_row("SELECT v FROM kv WHERE k = 'quorum-key'", [], |r| r.get(0)).ok())
            };
            until("quorum write replicated to n2 and n3", || {
                Ok(read_on(&dir.path().join("n2").join("kiln.db"))?.as_deref() == Some("committed")
                    && read_on(&dir.path().join("n3").join("kiln.db"))?.as_deref() == Some("committed"))
            })?;
            assert!(g.confirm_singleton_lease(Duration::from_secs(5)), "quorum ReadIndex must confirm P4 singleton lease");
            assert!(g.holds_singleton_lease(), "leader must hold freshly confirmed P4 lease");
            assert!(!p2.confirm_singleton_lease(Duration::from_millis(100)), "non-leader voter must not hold P4 lease");

            // Partition SERVER from quorum: linearizable ReadIndex confirmation must fail.
            partitioned.store(true, Ordering::Release);
            assert!(!g.confirm_singleton_lease(Duration::from_millis(200)), "partitioned leader must fail quorum lease confirmation");
            Ok(())
        })();
        done.store(true, Ordering::SeqCst);
        links.join().ok();
        checked
    }

    #[test]
    fn f04_transient_drive_error_recovers_via_bounded_reopen_without_zombie_halt() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let server = Store::open_grouped(&dir.path().join("kiln.db"), &dir.path().join("cluster"))?;
        set(&server, "before", "1")?;
        server.flush_group()?;
        let g = server.group().context("grouped")?;
        assert!(g.stopped().is_none());

        // Inject 2 transient drive() failures and wake the driver thread.
        g.inject_drive_failures.store(2, Ordering::Release);
        g.beat_now();
        g.thread.unpark();

        until("group recovered from transient drive errors via fenced reopen", || {
            Ok(g.inject_drive_failures.load(Ordering::Acquire) == 0 && g.reopens.load(Ordering::Acquire) >= 2 && g.is_leader())
        })?;
        assert_eq!(g.stopped(), None, "transient errors must recover instead of entering permanent zombie broken state");

        // Writes and flushes continue cleanly after recovery.
        set(&server, "after", "2")?;
        server.flush_group()?;
        let read_kv = |k: &str| -> anyhow::Result<Option<String>> {
            let k = k.to_owned();
            server.now(move |c| Ok(c.query_row("SELECT v FROM kv WHERE k = ?1", [&k], |r| r.get(0)).optional()?))
        };
        assert_eq!(read_kv("before")?.as_deref(), Some("1"));
        assert_eq!(read_kv("after")?.as_deref(), Some("2"));
        Ok(())
    }

    #[test]
    fn f17_wait_applied_index_wakes_event_driven_without_polling() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let server = Store::open_grouped(&dir.path().join("kiln.db"), &dir.path().join("cluster"))?;
        let target = server.group().context("grouped")?.standing().1 + 1;
        let server_wait = server.clone();
        let server_write = server.clone();
        crate::rt::block_on(async move {
            let Some(g) = server_wait.group() else { anyhow::bail!("missing group") };
            let writer = crate::rt::spawn(async move {
                let _ = server_write.call(|c| {
                    c.execute("INSERT OR REPLACE INTO kv (k, v) VALUES ('ev', 'ok')", [])?;
                    Ok(())
                }).await;
            });
            let reached = g.wait_applied_index(target, Duration::from_secs(5)).await;
            let _ = writer.await;
            anyhow::ensure!(reached, "wait_applied_index must wake when applied advances past {target}");
            Ok(())
        })
    }

    #[test]
    fn f03_cluster_supports_more_than_64_learners_up_to_raised_ceiling() -> anyhow::Result<()> {
        assert_eq!(DEFAULT_MAX_MEMBERS, 256);
        assert!(max_members() >= 256);
        let dir = tempfile::tempdir()?;
        let server = Store::open_grouped(&dir.path().join("kiln.db"), &dir.path().join("cluster"))?;
        let g = server.group().context("grouped")?;
        // Enroll 70 learners (> old 64 cap!) and verify Raft accepts all of them cleanly.
        let members: BTreeSet<u64> = (0..70u32).map(|i| member_of(&format!("ephemeral-runner-{i}"))).collect();
        g.learners(members.clone());
        until("all 70 learners enrolled past old 64 ceiling", || {
            Ok(g.point().1.learners.len() == members.len())
        })?;
        Ok(())
    }

    #[test]
    fn w27_r08_copy_again_failure_stops_permanently_without_reopen() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let server = Store::open_grouped(&dir.path().join("kiln.db"), &dir.path().join("cluster"))?;
        set(&server, "k", "v")?;
        server.flush_group()?;
        let member = member_of("diverged-runner");
        let fail_fetch = Arc::new(AtomicBool::new(false));
        let fetch: Fetch = {
            let server = server.clone();
            let fail_fetch = fail_fetch.clone();
            Arc::new(move |dest: &Path| {
                if fail_fetch.load(Ordering::Acquire) {
                    anyhow::bail!("simulated custody fetch outage");
                }
                let (s, d) = (server.clone(), dest.to_path_buf());
                crate::rt::block_on(async move { s.copy_for_learner(d).await })
            })
        };
        let replica = dir.path().join("runner").join("kiln.db");
        let learner = Group::learner(&replica, &dir.path().join("runner").join("cluster"), member, fetch)?;
        assert!(holds_a_copy(&replica));

        // Fail the next copy_again: W27-R08 must unmark and permanently stop the learner WITHOUT
        // attempting `recover_from_error` / `reopen()`.
        fail_fetch.store(true, Ordering::Release);
        assert!(learner.copy_again().is_err(), "copy_again must fail when fetch fails");
        until("diverged learner stops permanently", || Ok(learner.stopped().is_some()))?;
        assert!(!holds_a_copy(&replica), "failed copy_again must unmark the diverged replica");
        assert_eq!(learner.reopens.load(Ordering::Acquire), 0, "CopyAgain failure must NOT trigger reopen recovery");
        Ok(())
    }

    #[test]
    fn f04_writes_during_recovery_backoff_are_preserved_in_raft_log() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let server = Store::open_grouped(&dir.path().join("kiln.db"), &dir.path().join("cluster"))?;
        set(&server, "before", "0")?;
        server.flush_group()?;
        let g = server.group().context("grouped")?;
        let applied_before = g.standing().1;

        // Trigger a transient drive() failure and immediately enqueue writes while driver is
        // entering / inside recovery backoff.
        g.inject_drive_failures.store(1, Ordering::Release);
        g.beat_now();
        g.thread.unpark();
        for i in 0..5u32 {
            set(&server, &format!("during-{i}"), &format!("{i}"))?;
        }

        until("group reopened cleanly after transient failure", || {
            Ok(g.inject_drive_failures.load(Ordering::Acquire) == 0 && g.reopens.load(Ordering::Acquire) >= 1 && g.is_leader())
        })?;
        server.flush_group()?;
        let (seq_after, applied_after) = g.standing();
        assert!(applied_after >= applied_before + 5, "all 5 buffered writes must be proposed and applied into Raft log (before={applied_before}, after={applied_after})");
        assert!(seq_after >= 6, "seq must include before + 5 writes: {seq_after}");

        // Confirm every write survived and is readable.
        for i in 0..5u32 {
            let k = format!("during-{i}");
            let v: Option<String> = server.now(move |c| Ok(c.query_row("SELECT v FROM kv WHERE k = ?1", [&k], |r| r.get(0)).optional()?))?;
            assert_eq!(v.as_deref(), Some(format!("{i}").as_str()));
        }
        Ok(())
    }

    #[test]
    fn w27_r08_copy_again_during_recovery_backoff_executes_after_reopen_or_unmarks_on_failure() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let server = Store::open_grouped(&dir.path().join("kiln.db"), &dir.path().join("cluster"))?;
        set(&server, "k", "v1")?;
        server.flush_group()?;

        // Part A: `copy_again()` arrives deterministically DURING `recover_from_error` backoff while
        // fetch succeeds -> deferred across reopen, then executes cleanly on the reopened replica.
        let fail_fetch = Arc::new(AtomicBool::new(false));
        let fetch_count = Arc::new(AtomicU64::new(0));
        let fetch: Fetch = {
            let server = server.clone();
            let fail_fetch = fail_fetch.clone();
            let fetch_count = fetch_count.clone();
            Arc::new(move |dest: &Path| {
                fetch_count.fetch_add(1, Ordering::SeqCst);
                if fail_fetch.load(Ordering::Acquire) {
                    anyhow::bail!("simulated custody fetch outage");
                }
                let (s, d) = (server.clone(), dest.to_path_buf());
                crate::rt::block_on(async move { s.copy_for_learner(d).await })
            })
        };
        let replica = dir.path().join("runner-a").join("kiln.db");
        let learner = Arc::new(Group::learner(&replica, &dir.path().join("runner-a").join("cluster"), member_of("runner-a"), fetch)?);
        let initial_fetches = fetch_count.load(Ordering::SeqCst);
        set(&server, "k", "v2")?;
        server.flush_group()?;

        learner.pause_recovery_backoff.store(true, Ordering::Release);
        learner.inject_drive_failures.store(1, Ordering::Release);
        learner.thread.unpark();
        until("driver entered recovery backoff (Part A)", || Ok(learner.in_recovery_backoff.load(Ordering::Acquire)))?;

        let t = thread::spawn({
            let l = Arc::clone(&learner);
            move || l.copy_again()
        });
        until("CopyAgain deferred inside recovery backoff (Part A)", || Ok(learner.deferred_copy_agains_seen.load(Ordering::Acquire) >= 1))?;
        learner.pause_recovery_backoff.store(false, Ordering::Release);
        learner.thread.unpark();
        t.join().map_err(|_| anyhow::anyhow!("copy_again thread panicked"))??;

        assert!(learner.reopens.load(Ordering::Acquire) >= 1, "expected fenced reopen before deferred copy_again");
        assert!(fetch_count.load(Ordering::SeqCst) > initial_fetches, "deferred copy_again must execute a fresh fetch");
        assert!(holds_a_copy(&replica), "successful deferred copy_again keeps copy marked");
        assert!(learner.stopped().is_none(), "healthy learner stays running after successful deferred copy_again");

        // Part B: `copy_again()` arrives deterministically DURING `recover_from_error` backoff while
        // fetch fails -> unmarks database and stops permanently without re-entering recovery.
        fail_fetch.store(true, Ordering::Release);
        let reopens_before = learner.reopens.load(Ordering::Acquire);
        let deferred_before = learner.deferred_copy_agains_seen.load(Ordering::Acquire);
        learner.pause_recovery_backoff.store(true, Ordering::Release);
        learner.inject_drive_failures.store(1, Ordering::Release);
        learner.thread.unpark();
        until("driver entered recovery backoff (Part B)", || Ok(learner.in_recovery_backoff.load(Ordering::Acquire)))?;

        let t2 = thread::spawn({
            let l = Arc::clone(&learner);
            move || l.copy_again()
        });
        until("CopyAgain deferred inside recovery backoff (Part B)", || Ok(learner.deferred_copy_agains_seen.load(Ordering::Acquire) > deferred_before))?;
        learner.pause_recovery_backoff.store(false, Ordering::Release);
        learner.thread.unpark();
        let res = t2.join().map_err(|_| anyhow::anyhow!("copy_again thread panicked"))?;
        assert!(res.is_err(), "deferred copy_again must fail when fetch fails");
        until("learner stops permanently after deferred copy_again failure", || Ok(learner.stopped().is_some()))?;
        assert!(!holds_a_copy(&replica), "failed deferred copy_again must unmark the diverged replica");
        assert_eq!(learner.reopens.load(Ordering::Acquire), reopens_before + 1, "fatal deferred copy_again must not re-enter recovery loop");
        Ok(())
    }

    #[test]
    fn k3_cluster_settings_forbid_even_quorum_shrink_rejects_3_to_2() -> anyhow::Result<()> {
        let s = cluster_settings(1, 8, false)?;
        assert!(s.core.forbid_even_quorum_shrink, "cluster_settings must set forbid_even_quorum_shrink = true");

        let dir = tempfile::tempdir()?;
        let db = dir.path().join("kiln.db");
        let init = ConfState { voters: vec![1, 2, 3], ..ConfState::default() };
        let mut machine = Machine::open(&db, None)?;
        machine.install_configuration(Point { index: 0, term: 0 }, &init).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let mut r = Replica::open(&s, hyper_durable::RamStore::new(), machine, hyper_durable::Unbounded)
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let waker = Waker::from(Arc::new(Unpark(thread::current())));
        let mut out = Output::default();
        // Elect leader 1 with synthetic pre-votes + votes from 2 and 3.
        r.campaign().map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let mut t = 1_000u64;
        for _ in 0..8 {
            out.clear();
            let _ = r.drive(t, &waker, &mut out).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            t += 1_000;
            for m in out.messages.drain(..) {
                let resp_type = match m.msg_type {
                    hyper_raft::proto::MessageType::MsgRequestPreVote => Some(hyper_raft::proto::MessageType::MsgRequestPreVoteResponse),
                    hyper_raft::proto::MessageType::MsgRequestVote => Some(hyper_raft::proto::MessageType::MsgRequestVoteResponse),
                    _ => None,
                };
                if let Some(rt) = resp_type {
                    let mut v = hyper_raft::proto::message(1, rt);
                    v.from = m.to;
                    v.term = m.term;
                    v.reject = false;
                    r.step(v).map_err(|e| anyhow::anyhow!("{e:?}"))?;
                }
            }
            if r.is_leader() {
                break;
            }
        }
        assert!(r.is_leader(), "node 1 must be leader");

        // 3 -> 2 shrink MUST be rejected by `forbid_even_quorum_shrink: true`.
        let shrink_3_to_2 = ConfChangeV2 {
            transition: ConfChangeTransition::Implicit,
            changes: vec![ConfChangeSingle { change_type: ConfChangeType::RemoveNode, node_id: 3 }],
            context: Vec::new(),
        };
        assert!(
            r.change(Vec::new(), &shrink_3_to_2).is_err(),
            "3 -> 2 shrink must be rejected when forbid_even_quorum_shrink = true"
        );

        // Atomic 3 -> 3 swap [AddNode(4), RemoveNode(3)] MUST be accepted.
        let swap_3_to_3 = ConfChangeV2 {
            transition: ConfChangeTransition::Auto,
            changes: vec![
                ConfChangeSingle { change_type: ConfChangeType::AddNode, node_id: 4 },
                ConfChangeSingle { change_type: ConfChangeType::RemoveNode, node_id: 3 },
            ],
            context: Vec::new(),
        };
        assert!(
            r.change(Vec::new(), &swap_3_to_3).is_ok(),
            "atomic 3 -> 3 swap must be accepted"
        );
        Ok(())
    }

    #[test]
    fn k3_store_group_atomic_3_to_3_swap_3_to_1_shrink_and_no_deadlock_on_hold() -> anyhow::Result<()> {
        // Part A: 3-voter group holds at 3 when voter m3 departs without a caught-up replacement,
        // still enrolls m4 as a learner without deadlocking, swaps atomically 3 -> 3 to [1, m2, m4],
        // and rate-limits an immediate 2nd eviction under QuorumGuard while still allowing learner m5
        // to enroll!
        {
            let dir = tempfile::tempdir()?;
            let server = Arc::new(Store::open_grouped(&dir.path().join("s").join("kiln.db"), &dir.path().join("s").join("cluster"))?);
            let g = server.group().ok_or_else(|| anyhow::anyhow!("missing server group"))?;
            set(&server, "seed", "1")?;
            server.flush_group()?;

            let fetch: Fetch = {
                let server = server.clone();
                Arc::new(move |dest: &Path| {
                    let (s, d) = (server.clone(), dest.to_path_buf());
                    crate::rt::block_on(async move { s.copy_for_learner(d).await })
                })
            };
            let (m2, m3, m4, m5) = (member_of("n2"), member_of("n3"), member_of("n4"), member_of("n5"));
            let p2 = Arc::new(Group::learner(&dir.path().join("n2").join("kiln.db"), &dir.path().join("n2").join("cluster"), m2, fetch.clone())?);
            let p3 = Arc::new(Group::learner(&dir.path().join("n3").join("kiln.db"), &dir.path().join("n3").join("cluster"), m3, fetch.clone())?);
            let p4 = Arc::new(Group::learner(&dir.path().join("n4").join("kiln.db"), &dir.path().join("n4").join("cluster"), m4, fetch.clone())?);
            let p5 = Arc::new(Group::learner(&dir.path().join("n5").join("kiln.db"), &dir.path().join("n5").join("cluster"), m5, fetch)?);

            let done = Arc::new(AtomicBool::new(false));
            let saw_two_voters = Arc::new(AtomicBool::new(false));
            let links = {
                let (server, p2, p3, p4, p5, done, saw_two) = (
                    server.clone(),
                    p2.clone(),
                    p3.clone(),
                    p4.clone(),
                    p5.clone(),
                    done.clone(),
                    saw_two_voters.clone(),
                );
                thread::spawn(move || {
                    let Some(g) = server.group() else { return };
                    let peers: [(u64, &Group); 5] = [(SERVER, g), (m2, &p2), (m3, &p3), (m4, &p4), (m5, &p5)];
                    while !done.load(Ordering::SeqCst) {
                        if g.voters().len() == 2 {
                            saw_two.store(true, Ordering::Release);
                        }
                        let mut moved = false;
                        for (_, src) in &peers {
                            while let Ok((to, bytes)) = src.outgoing().try_recv() {
                                moved = true;
                                if let Some((_, dst)) = peers.iter().find(|(id, _)| *id == to) {
                                    let _ = dst.step(&bytes);
                                }
                            }
                        }
                        if !moved {
                            thread::sleep(Duration::from_millis(1));
                        }
                    }
                })
            };

            let checked = (|| -> anyhow::Result<()> {
                g.set_multi_voter(true);
                g.learners([m2, m3].into());
                until("initial 3-voter quorum promoted", || {
                    let v = g.voters();
                    Ok(v.len() == 3 && v.contains(&SERVER) && v.contains(&m2) && v.contains(&m3))
                })?;
                saw_two_voters.store(false, Ordering::Release);

                // Swap m3 out for brand-new m4 (not yet a learner!): must enroll m4 WITHOUT
                // deadlocking, catch m4 up, and atomically swap 3 -> 3 without ever shrinking to 2.
                g.learners([m2, m4].into());
                until("atomic 3 -> 3 swap replaces m3 with m4", || {
                    let conf = g.point().1;
                    Ok(conf.voters.len() == 3
                        && conf.voters.contains(&SERVER)
                        && conf.voters.contains(&m2)
                        && conf.voters.contains(&m4)
                        && !conf.voters.contains(&m3)
                        && !conf.learners.contains(&m3))
                })?;
                assert!(!saw_two_voters.load(Ordering::Acquire), "must NEVER hit an even 2-voter cliff during 3 -> 3 swap");

                // Immediate 2nd replacement (m4 -> m5) hits QuorumGuard FrozenBudget (1 eviction/18s):
                // m5 MUST STILL enroll as a learner (no deadlock!), while voters stay safely at 3!
                g.learners([m2, m5].into());
                until("m5 enrolls as learner even while QuorumGuard budget freezes 2nd eviction", || {
                    let conf = g.point().1;
                    Ok(conf.learners.contains(&m5))
                })?;
                assert_eq!(g.voters().len(), 3, "voters must hold at 3 while QuorumGuard budget freezes 2nd swap");
                Ok(())
            })();
            done.store(true, Ordering::SeqCst);
            links.join().ok();
            checked?;
        }

        // Part B: Intentional atomic `3 -> 1` shrink via `set_multi_voter(false)` AND via fleet
        // shrinking below 3 nodes (`learners([m2])`).
        for shrink_by_flag in [true, false] {
            let dir = tempfile::tempdir()?;
            let server = Arc::new(Store::open_grouped(&dir.path().join("s").join("kiln.db"), &dir.path().join("s").join("cluster"))?);
            let g = server.group().ok_or_else(|| anyhow::anyhow!("missing server group"))?;
            set(&server, "seed", "1")?;
            server.flush_group()?;
            let fetch: Fetch = {
                let server = server.clone();
                Arc::new(move |dest: &Path| {
                    let (s, d) = (server.clone(), dest.to_path_buf());
                    crate::rt::block_on(async move { s.copy_for_learner(d).await })
                })
            };
            let (m2, m3) = (member_of("s2"), member_of("s3"));
            let p2 = Arc::new(Group::learner(&dir.path().join("s2").join("kiln.db"), &dir.path().join("s2").join("cluster"), m2, fetch.clone())?);
            let p3 = Arc::new(Group::learner(&dir.path().join("s3").join("kiln.db"), &dir.path().join("s3").join("cluster"), m3, fetch)?);

            let done = Arc::new(AtomicBool::new(false));
            let saw_two_voters = Arc::new(AtomicBool::new(false));
            let links = {
                let (server, p2, p3, done, saw_two) = (server.clone(), p2.clone(), p3.clone(), done.clone(), saw_two_voters.clone());
                thread::spawn(move || {
                    let Some(g) = server.group() else { return };
                    let peers: [(u64, &Group); 3] = [(SERVER, g), (m2, &p2), (m3, &p3)];
                    while !done.load(Ordering::SeqCst) {
                        if g.voters().len() == 2 {
                            saw_two.store(true, Ordering::Release);
                        }
                        let mut moved = false;
                        for (_, src) in &peers {
                            while let Ok((to, bytes)) = src.outgoing().try_recv() {
                                moved = true;
                                if let Some((_, dst)) = peers.iter().find(|(id, _)| *id == to) {
                                    let _ = dst.step(&bytes);
                                }
                            }
                        }
                        if !moved {
                            thread::sleep(Duration::from_millis(1));
                        }
                    }
                })
            };

            let checked = (|| -> anyhow::Result<()> {
                g.set_multi_voter(true);
                g.learners([m2, m3].into());
                until("3-voter quorum formed before shrink", || Ok(g.voters().len() == 3))?;
                saw_two_voters.store(false, Ordering::Release);

                if shrink_by_flag {
                    g.set_multi_voter(false);
                    until("atomic 3 -> 1 shrink on set_multi_voter(false)", || {
                        let conf = g.point().1;
                        Ok(conf.voters == vec![SERVER] && conf.learners.contains(&m2) && conf.learners.contains(&m3))
                    })?;
                } else {
                    g.learners([m2].into());
                    until("atomic 3 -> 1 shrink when fleet drops to 2 peers", || {
                        let conf = g.point().1;
                        Ok(conf.voters == vec![SERVER]
                            && conf.learners.contains(&m2)
                            && !conf.learners.contains(&m3)
                            && !conf.voters.contains(&m3))
                    })?;
                }
                assert!(!saw_two_voters.load(Ordering::Acquire), "atomic 3 -> 1 shrink must never pause at 2 voters");
                Ok(())
            })();
            done.store(true, Ordering::SeqCst);
            links.join().ok();
            checked?;
        }
        Ok(())
    }

    #[test]
    fn k3_store_group_machine_install_configuration_persists_and_fails_closed_on_sqlite_busy() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("kiln.db");
        let conn = Connection::open(&db)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        drop(conn);

        let leaves = Arc::new(Mutex::new(Leaves::new(0, 64)));
        let mut machine = Machine::open_sharing(&db, None, Arc::new(AtomicU64::new(0)), leaves.clone())?;
        let at = Point { index: 42, term: 3 };
        let conf = ConfState { voters: vec![1, 2, 3], learners: vec![4], ..ConfState::default() };
        machine.install_configuration(at, &conf).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        assert_eq!(machine.durable(), at);
        assert_eq!(machine.configuration(), &conf);
        assert_eq!(leaves.lock().base(), 42, "install_configuration must restart leaves at at.index");

        // Reopen verifies durability of `(at, conf)`.
        let reopened = Machine::open(&db, None)?;
        assert_eq!(reopened.durable(), at);
        assert_eq!(reopened.configuration(), &conf);
        drop(reopened);

        // Hold an exclusive SQLite write lock (`BEGIN IMMEDIATE`) on a second connection and set
        // a short busy timeout on `machine.conn`: `install_configuration` MUST return `Err(Fatal)`
        // (NEVER swallow `SQLITE_BUSY`, upholding I8!).
        machine.conn.busy_timeout(Duration::from_millis(20))?;
        let blocker = Connection::open(&db)?;
        blocker.execute_batch("BEGIN IMMEDIATE")?;
        let at2 = Point { index: 50, term: 4 };
        let busy_res = machine.install_configuration(at2, &conf);
        assert!(busy_res.is_err(), "Machine::install_configuration must fail closed on SQLITE_BUSY (I8)");
        assert_eq!(machine.durable(), at, "failed install_configuration must not advance durable point");

        blocker.execute_batch("ROLLBACK")?;
        machine.install_configuration(at2, &conf).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        assert_eq!(machine.durable(), at2);
        Ok(())
    }

    #[test]
    fn k3_store_group_opt_in_witness_votes_never_leads_and_compacts_wal() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let server = Arc::new(Store::open_grouped(&dir.path().join("s").join("kiln.db"), &dir.path().join("s").join("cluster"))?);
        let g = server.group().ok_or_else(|| anyhow::anyhow!("missing server group"))?;
        set(&server, "seed", "1")?;
        server.flush_group()?;

        let fetch: Fetch = {
            let server = server.clone();
            Arc::new(move |dest: &Path| {
                let (s, d) = (server.clone(), dest.to_path_buf());
                crate::rt::block_on(async move { s.copy_for_learner(d).await })
            })
        };
        let m2 = member_of("node-2");
        let m3 = member_of("witness-3");
        let p2 = Arc::new(Group::learner(&dir.path().join("n2").join("kiln.db"), &dir.path().join("n2").join("cluster"), m2, fetch)?);
        let p3 = Arc::new(Group::witness(&dir.path().join("w3").join("kiln.db"), &dir.path().join("w3").join("cluster"), m3)?);

        let done = Arc::new(AtomicBool::new(false));
        let drop_m2 = Arc::new(AtomicBool::new(false));
        let links = {
            let (server, p2, p3, done, drop_m2) = (server.clone(), p2.clone(), p3.clone(), done.clone(), drop_m2.clone());
            thread::spawn(move || {
                let Some(g) = server.group() else { return };
                let peers: [(u64, &Group); 3] = [(SERVER, g), (m2, &p2), (m3, &p3)];
                while !done.load(Ordering::SeqCst) {
                    let cut2 = drop_m2.load(Ordering::Acquire);
                    let mut moved = false;
                    for (from, src) in &peers {
                        while let Ok((to, bytes)) = src.outgoing().try_recv() {
                            moved = true;
                            if cut2 && (*from == m2 || to == m2) {
                                continue;
                            }
                            if let Some((_, dst)) = peers.iter().find(|(id, _)| *id == to) {
                                let _ = dst.step(&bytes);
                            }
                        }
                    }
                    if !moved {
                        thread::sleep(Duration::from_millis(1));
                    }
                }
            })
        };

        let checked = (|| -> anyhow::Result<()> {
            g.set_peer_witness(m3, true);
            p2.set_peer_witness(m3, true);
            g.set_multi_voter(true);
            g.learners([m2, m3].into());
            until("3-voter quorum with opt-in witness m3 promoted", || {
                let v = g.voters();
                Ok(v.len() == 3 && v.contains(&SERVER) && v.contains(&m2) && v.contains(&m3))
            })?;
            assert!(!p3.is_leader(), "witness must never lead");

            // Isolate m2 completely: commits MUST STILL succeed via [SERVER, witness m3] quorum!
            drop_m2.store(true, Ordering::Release);
            set(&server, "witness-quorum", "yes")?;
            server.flush_group()?;
            assert!(!p3.is_leader(), "witness must never become leader");

            // Write > WITNESS_COMPACT_BYTES (256 KiB) of replicated rows: witness WAL MUST compact
            // cleanly (`p3.log_start() > 0`) via `install_configuration` even though
            // `Replica::compaction_due` always returns `false` on witnesses!
            let payload = "w".repeat(16 * 1024);
            for i in 0..24 {
                set(&server, &format!("w-compact-{i}"), &payload)?;
            }
            server.flush_group()?;
            until("witness WAL compacts past index 0 without starvation", || Ok(p3.log_start() > 0))?;
            assert!(!p3.is_leader(), "witness still never leads after compaction");
            Ok(())
        })();
        done.store(true, Ordering::SeqCst);
        links.join().ok();
        checked
    }

    #[test]
    fn k3_store_group_learner_quarantines_corrupt_log_while_server_fails_closed() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let server_db = dir.path().join("s").join("kiln.db");
        let server_cluster = dir.path().join("s").join("cluster");
        {
            let server = Store::open_grouped(&server_db, &server_cluster)?;
            set(&server, "k1", "v1")?;
            set(&server, "k2", "v2")?;
            server.flush_group()?;
        }

        // Prepare a learner copy + learner cluster.log by copying the server's db + log, then
        // corrupting inner `entry_crc` of `GROUP = 1` in BOTH copies!
        let learner_dir = dir.path().join("l");
        let learner_db = learner_dir.join("kiln.db");
        let learner_cluster = learner_dir.join("cluster");
        std::fs::create_dir_all(&learner_cluster)?;
        {
            // Open a clean server first to obtain a proper marked learner copy, then close.
            let server = Arc::new(Store::open_grouped(&server_db, &server_cluster)?);
            let s2 = server.clone();
            let d2 = learner_db.clone();
            crate::rt::block_on(async move { s2.copy_for_learner(d2).await })?;
            let fetch: Fetch = {
                let server = server.clone();
                Arc::new(move |dest: &Path| {
                    let (s, d) = (server.clone(), dest.to_path_buf());
                    crate::rt::block_on(async move { s.copy_for_learner(d).await })
                })
            };
            let learner = Group::learner(&learner_db, &learner_cluster, member_of("l1"), fetch)?;
            // Write a fresh row AFTER opening the learner so it replicates a real `Entries` frame
            // into its own `cluster.log`.
            set(&server, "k3", "v3")?;
            server.flush_group()?;
            if let Some(g) = server.group() {
                g.learners([member_of("l1")].into());
                let target_applied = g.applied.load(Ordering::SeqCst);
                let start = Instant::now();
                while start.elapsed() < Duration::from_secs(10) {
                    while let Ok((to, bytes)) = g.outgoing().try_recv() {
                        if to == member_of("l1") {
                            let _ = learner.step(&bytes);
                        }
                    }
                    while let Ok((_, bytes)) = learner.outgoing().try_recv() {
                        let _ = g.step(&bytes);
                    }
                    if learner.applied.load(Ordering::SeqCst) >= target_applied && target_applied > 0 {
                        break;
                    }
                    thread::sleep(Duration::from_millis(2));
                }
            }
            drop(learner);
            drop(server);
        }

        // Corrupt inner `entry_crc` of `GROUP = 1` in BOTH server and learner `cluster.log` files.
        crate::sync::disk::corrupt_group_inner_crc(&server_cluster.join("cluster.log"), GROUP)?;
        crate::sync::disk::corrupt_group_inner_crc(&learner_cluster.join("cluster.log"), GROUP)?;

        // 1-voter server MUST fail closed on corrupted `cluster.log`!
        assert!(
            Store::open_grouped(&server_db, &server_cluster).is_err(),
            "1-voter server must fail closed on corrupt cluster.log"
        );

        // Runner learner MUST detect quarantine, drop `log` BEFORE removing `cluster.log`,
        // recreate fresh empty log via `Log::create`, and open cleanly via `repair_at_open`!
        let noop_fetch: Fetch = Arc::new(|_dest: &Path| anyhow::bail!("fetch not needed for repair_at_open"));
        let healed = Group::learner(&learner_db, &learner_cluster, member_of("l1"), noop_fetch)?;
        assert!(healed.stopped().is_none(), "healed learner must open cleanly after quarantining corrupt cluster.log");
        Ok(())
    }

    #[test]
    fn k4_fix_promoted_p3_voter_fails_closed_on_quarantine_never_wipes_wal() -> anyhow::Result<()> {
        // Part 1: Real 3-node P3 quorum promotion -> shut down promoted voter p2 (persists ConfState
        // with m2 in `voters`) -> corrupt p2's `cluster.log` inner CRC -> `Group::learner` MUST fail
        // closed without deleting or wiping `cluster.log`!
        let dir = tempfile::tempdir()?;
        let server = Arc::new(Store::open_grouped(&dir.path().join("s").join("kiln.db"), &dir.path().join("s").join("cluster"))?);
        let g = server.group().ok_or_else(|| anyhow::anyhow!("missing server group"))?;
        set(&server, "seed", "1")?;
        server.flush_group()?;

        let fetch: Fetch = {
            let server = server.clone();
            Arc::new(move |dest: &Path| {
                let (s, d) = (server.clone(), dest.to_path_buf());
                crate::rt::block_on(async move { s.copy_for_learner(d).await })
            })
        };
        let (m2, m3) = (member_of("p3-v2"), member_of("p3-v3"));
        let p2_db = dir.path().join("n2").join("kiln.db");
        let p2_cluster = dir.path().join("n2").join("cluster");
        let p2 = Arc::new(Group::learner(&p2_db, &p2_cluster, m2, fetch.clone())?);
        let p3 = Arc::new(Group::learner(&dir.path().join("n3").join("kiln.db"), &dir.path().join("n3").join("cluster"), m3, fetch.clone())?);

        let done = Arc::new(AtomicBool::new(false));
        let links = {
            let (server, p2, p3, done) = (server.clone(), p2.clone(), p3.clone(), done.clone());
            thread::spawn(move || {
                let Some(g) = server.group() else { return };
                let peers: [(u64, &Group); 3] = [(SERVER, g), (m2, &p2), (m3, &p3)];
                while !done.load(Ordering::SeqCst) {
                    let mut moved = false;
                    for (_, src) in &peers {
                        while let Ok((to, bytes)) = src.outgoing().try_recv() {
                            moved = true;
                            if let Some((_, dst)) = peers.iter().find(|(id, _)| *id == to) {
                                let _ = dst.step(&bytes);
                            }
                        }
                    }
                    if !moved {
                        thread::sleep(Duration::from_millis(1));
                    }
                }
            })
        };
        let checked = (|| -> anyhow::Result<()> {
            g.set_multi_voter(true);
            g.learners([m2, m3].into());
            until("3-voter quorum promoted", || {
                let v = g.voters();
                Ok(v.len() == 3 && v.contains(&SERVER) && v.contains(&m2) && v.contains(&m3))
            })?;
            set(&server, "after-promote", "val")?;
            server.flush_group()?;
            until("p2 applies promoted configuration and committed write", || {
                Ok(p2.point().1.voters.contains(&m2) && p2.applied.load(Ordering::SeqCst) >= g.applied.load(Ordering::SeqCst))
            })?;
            // Crash-window invariant (before compaction advances past promotion AND before `drop(p2)` / `Request::Stop`):
            // `Machine::apply_change` must ALREADY have durably persisted `m2` in `CONF`!
            let p2_applied_now = p2.applied.load(Ordering::SeqCst);
            let p2_log_start_now = p2.log_start();
            assert!(
                p2_log_start_now < p2_applied_now,
                "crash-window check must run before compaction catches up (log_start={p2_log_start_now}, applied={p2_applied_now})"
            );
            let immediate_conf = persisted_conf_for_quarantine(&p2_db)?
                .context("persisted CONF must already exist immediately after apply_change")?;
            assert!(
                immediate_conf.voters.contains(&m2),
                "promoted P3 voter CONF must record m2 BEFORE compaction or clean stop: {:?}",
                immediate_conf
            );
            Ok(())
        })();
        done.store(true, Ordering::SeqCst);
        links.join().ok();
        checked?;
        // Clean drop stops p2's Driver cleanly and calls `Machine::persist()`, flushing `voters` to `kiln.db`.
        drop(p2);
        drop(p3);
        drop(server);

        let p2_log = p2_cluster.join("cluster.log");
        crate::sync::disk::corrupt_group_inner_crc(&p2_log, GROUP)?;
        let corrupt_bytes = std::fs::read(&p2_log)?;

        let reopen = Group::learner(&p2_db, &p2_cluster, m2, fetch.clone());
        assert!(reopen.is_err(), "quarantined promoted P3 voter MUST fail closed on reopen");
        assert_eq!(
            std::fs::read(&p2_log)?,
            corrupt_bytes,
            "promoted P3 voter cluster.log MUST NOT be wiped or recreated on quarantine"
        );

        // Part 2: Outgoing voter (`voters_outgoing` contains `member`) ALSO fails closed without wiping `cluster.log`.
        let out_dir = tempfile::tempdir()?;
        let out_db = out_dir.path().join("kiln.db");
        let out_cluster = out_dir.path().join("cluster");
        let out_log_path = out_cluster.join("cluster.log");
        let m_out = member_of("p3-outgoing");
        {
            let _ = Machine::open(&out_db, None)?;
            let conn = Connection::open(&out_db)?;
            let outgoing_conf = ConfState {
                voters: vec![SERVER],
                voters_outgoing: vec![m_out],
                ..ConfState::default()
            };
            stand(&conn, Point { index: 2, term: 1 }, &outgoing_conf)?;
        }
        std::fs::create_dir_all(&out_cluster)?;
        {
            let align = Alignment::new(BLOCK).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            let file = DeviceFile::open(&out_log_path, true, CachingRequest::PreferDirect, align)
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
            let config = log_config(file.layout_block())?;
            let log = Log::create(file, config, LOG_ID).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            let mut store = GroupStore::claim(&log, GROUP).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            let entry = hyper_raft::proto::Entry {
                entry_type: hyper_raft::proto::EntryType::EntryNormal,
                term: 1,
                index: 1,
                data: b"vote-wal".to_vec(),
                context: Vec::new(),
            };
            store
                .write_now(&hyper_durable::Write {
                    entries: Some(hyper_durable::Entries { first: 1, entries: &[entry] }),
                    hard_state: Some(hyper_raft::proto::HardState { term: 3, vote: m_out, commit: 1, held_index: 0, held_term: 0 }),
                    ..Default::default()
                })
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        }
        crate::sync::disk::corrupt_group_inner_crc(&out_log_path, GROUP)?;
        let out_corrupt_bytes = std::fs::read(&out_log_path)?;

        let out_reopen = Group::learner(&out_db, &out_cluster, m_out, fetch);
        assert!(out_reopen.is_err(), "quarantined outgoing P3 voter MUST fail closed on reopen");
        assert_eq!(
            std::fs::read(&out_log_path)?,
            out_corrupt_bytes,
            "outgoing P3 voter cluster.log MUST NOT be wiped or recreated on quarantine"
        );

        // Part 3: Uncompacted sudden-crash window (NO Driver / Request::Stop / Machine::persist()).
        // Promote a learner via Replica + Machine directly, verify persisted CONF immediately
        // contains the promoted voter before any compaction or persist(), drop Replica/Log directly,
        // corrupt `cluster.log`, and verify `open_replica_handles` fails closed without deleting it.
        let crash_dir = tempfile::tempdir()?;
        let leader_db = crash_dir.path().join("leader").join("kiln.db");
        let leader_cluster = crash_dir.path().join("leader").join("cluster");
        let crash_db = crash_dir.path().join("crash").join("kiln.db");
        let crash_cluster = crash_dir.path().join("crash").join("cluster");
        let m_crash = member_of("p3-crash");
        let members_cap = max_members();
        if let Some(p) = leader_db.parent() {
            std::fs::create_dir_all(p)?;
        }
        if let Some(p) = crash_db.parent() {
            std::fs::create_dir_all(p)?;
        }
        {
            let _ = Machine::open(&leader_db, None)?;
            let _ = Machine::open(&crash_db, None)?;
        }
        let crash_fetch: Fetch = {
            let leader_db = leader_db.clone();
            Arc::new(move |dest: &Path| {
                let src = Connection::open_with_flags(&leader_db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
                let mut dst = Connection::open(dest)?;
                rusqlite::backup::Backup::new(&src, &mut dst)?.run_to_completion(4096, Duration::ZERO, None)?;
                Ok(())
            })
        };
        {
            let (mut leader_rep, leader_log, _, _, _, _) =
                open_replica_handles(&leader_db, &leader_cluster, SERVER, members_cap, None, false, None)
                    .map_err(|e| match e {
                        Opening::LogPastCopy => anyhow::anyhow!("log past copy"),
                        Opening::Failed(err) => err,
                    })?;
            let (mut crash_rep, crash_log, _, _, _, _) =
                open_replica_handles(&crash_db, &crash_cluster, m_crash, members_cap, Some(crash_fetch.clone()), false, None)
                    .map_err(|e| match e {
                        Opening::LogPastCopy => anyhow::anyhow!("log past copy"),
                        Opening::Failed(err) => err,
                    })?;
            let waker = Waker::noop();
            let mut out = hyper_durable::Output::default();
            leader_rep.campaign().map_err(|e| anyhow::anyhow!("{e:?}"))?;
            let mut now_ns = 1_000_000u64;
            for _ in 0..32 {
                out.clear();
                let _ = leader_rep.drive(now_ns, waker, &mut out).map_err(|e| anyhow::anyhow!("{e:?}"))?;
                if leader_rep.is_leader() && leader_rep.in_flight() == 0 {
                    break;
                }
                now_ns += 5_000_000;
                thread::sleep(Duration::from_millis(2));
            }
            anyhow::ensure!(leader_rep.is_leader(), "leader must elect itself");

            let pump_pair = |leader_rep: &mut Member, crash_rep: &mut Member, now_ns: &mut u64, done: &dyn Fn(&Member) -> bool| -> anyhow::Result<()> {
                let mut l_out = hyper_durable::Output::default();
                let mut c_out = hyper_durable::Output::default();
                for _ in 0..128 {
                    l_out.clear();
                    c_out.clear();
                    let _ = leader_rep.drive(*now_ns, waker, &mut l_out).map_err(|e| anyhow::anyhow!("{e:?}"))?;
                    for m in l_out.messages.drain(..) {
                        if m.to == m_crash {
                            let is_snap = m.msg_type == MessageType::MsgSnapshot;
                            let _ = crash_rep.step(m);
                            if is_snap {
                                let _ = leader_rep.report_snapshot(m_crash, true);
                            }
                        }
                    }
                    let _ = crash_rep.drive(*now_ns, waker, &mut c_out).map_err(|e| anyhow::anyhow!("{e:?}"))?;
                    for m in c_out.messages.drain(..) {
                        if m.to == SERVER {
                            let _ = leader_rep.step(m);
                        }
                    }
                    if done(crash_rep) && leader_rep.in_flight() == 0 {
                        return Ok(());
                    }
                    *now_ns += 5_000_000;
                    thread::sleep(Duration::from_millis(2));
                }
                anyhow::bail!("timed out pumping crash-window replica pair");
            };

            leader_rep.change(Vec::new(), &crate::sync::group::learner(m_crash, true)).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            pump_pair(&mut leader_rep, &mut crash_rep, &mut now_ns, &|r| r.configuration().learners.contains(&m_crash))?;
            leader_rep.change(Vec::new(), &crate::sync::group::voter(m_crash, true)).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            pump_pair(&mut leader_rep, &mut crash_rep, &mut now_ns, &|r| r.configuration().voters.contains(&m_crash))?;

            // Zero compaction happened AND Machine::persist() / Request::Stop NEVER ran!
            assert_eq!(crash_rep.log().bounds().map_or(0, |(b, _)| b.index), 0);
            let immediate_crash_conf = persisted_conf_for_quarantine(&crash_db)?
                .context("crash-window persisted CONF missing before stop/compaction")?;
            assert!(
                immediate_crash_conf.voters.contains(&m_crash),
                "uncompacted promoted voter CONF must ALREADY contain m_crash before stop: {:?}",
                immediate_crash_conf
            );
            drop(crash_rep);
            drop(crash_log);
            drop(leader_rep);
            drop(leader_log);
        }
        let crash_log_path = crash_cluster.join("cluster.log");
        crate::sync::disk::corrupt_group_inner_crc(&crash_log_path, GROUP)?;
        let crash_corrupt_bytes = std::fs::read(&crash_log_path)?;
        let crash_reopen = open_replica_handles(&crash_db, &crash_cluster, m_crash, members_cap, Some(crash_fetch), false, None);
        assert!(crash_reopen.is_err(), "uncompacted sudden-crash promoted voter MUST fail closed on quarantine");
        assert_eq!(
            std::fs::read(&crash_log_path)?,
            crash_corrupt_bytes,
            "uncompacted sudden-crash promoted voter cluster.log MUST NOT be wiped or deleted"
        );

        // Part 4: `Machine::apply_change` NEVER swallows SQLite `busy` (fails closed with Fatal).
        let busy_dir = tempfile::tempdir()?;
        let busy_db = busy_dir.path().join("kiln.db");
        let mut m = Machine::open(&busy_db, None)?;
        m.conn.busy_timeout(Duration::from_millis(20))?;
        let other = Connection::open(&busy_db)?;
        other.execute_batch("BEGIN IMMEDIATE")?;
        let promoted_conf = ConfState { voters: vec![SERVER, 2], ..ConfState::default() };
        let res = m.apply_change(Point { index: 1, term: 1 }, &ConfChangeV2::default(), &promoted_conf);
        assert!(
            matches!(res, Err(Fatal("kiln.db configuration couldn't be made durable"))),
            "apply_change must fail closed on SQLite busy, got: {res:?}"
        );
        assert_eq!(m.durable, Point::default(), "durable must not advance on busy failure");
        assert_eq!(m.applied, Point::default(), "applied must not advance on busy failure");
        assert_eq!(m.configuration.voters, vec![SERVER], "configuration must not advance on busy failure");
        other.execute_batch("COMMIT")?;
        m.apply_change(Point { index: 1, term: 1 }, &ConfChangeV2::default(), &promoted_conf)
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        assert_eq!(m.durable, Point { index: 1, term: 1 });
        assert!(
            persisted_conf_for_quarantine(&busy_db)?.is_some_and(|c| c.voters.contains(&2)),
            "apply_change must synchronously persist CONF once kiln.db is free"
        );
        Ok(())
    }

    fn open_elected_test_driver(dir: &Path, voters: Vec<u64>, learners: Vec<u64>) -> anyhow::Result<Driver> {
        let db = dir.join("kiln.db");
        let cluster = dir.join("cluster");
        {
            let _ = Machine::open(&db, None)?;
            let conn = Connection::open(&db)?;
            let init_conf = ConfState { voters, learners, ..ConfState::default() };
            stand(&conn, Point { index: 1, term: 1 }, &init_conf)?;
        }
        let members_cap = max_members();
        let (mut replica, log, seq, leaves, applied, conf) =
            open_replica_handles(&db, &cluster, SERVER, members_cap, None, false, None)
                .map_err(|e| match e {
                    Opening::LogPastCopy => anyhow::anyhow!("log past copy"),
                    Opening::Failed(err) => err,
                })?;
        let waker = Waker::noop();
        let mut out = hyper_durable::Output::default();
        replica.campaign().map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let mut now_ns = 1_000_000u64;
        for _ in 0..32 {
            out.clear();
            let _ = replica.drive(now_ns, waker, &mut out).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            for m in out.messages.drain(..) {
                let rt = match m.msg_type {
                    hyper_raft::proto::MessageType::MsgRequestPreVote => Some(hyper_raft::proto::MessageType::MsgRequestPreVoteResponse),
                    hyper_raft::proto::MessageType::MsgRequestVote => Some(hyper_raft::proto::MessageType::MsgRequestVoteResponse),
                    _ => None,
                };
                if let Some(resp_type) = rt {
                    let mut resp = hyper_raft::proto::message(SERVER, resp_type);
                    resp.from = m.to;
                    resp.term = m.term;
                    resp.reject = false;
                    let _ = replica.step(resp);
                }
            }
            if replica.is_leader() && replica.in_flight() == 0 {
                break;
            }
            now_ns += 5_000_000;
            thread::sleep(Duration::from_millis(2));
        }
        anyhow::ensure!(replica.is_leader(), "replica must elect leader SERVER");

        let (_tx, rx) = mpsc::channel();
        let (out_tx, _out_rx) = crate::memory::queue::unbounded(&crate::memory::owners::CHANNELS);
        let initial_voters = replica.configuration().voters.clone();
        Ok(Driver {
            member: Some((replica, log)),
            reopen_ctx: ReopenContext {
                db,
                dir: cluster,
                member_id: SERVER,
                members_cap,
                fetch: None,
                witness: false,
                seq,
                leaves,
            },
            reopen_failures: 0,
            waker: waker.clone(),
            rx,
            pending: std::collections::HashMap::new(),
            pending_reads: std::collections::HashMap::new(),
            next: 1,
            membership: None,
            evidence: Arc::default(),
            subscription: None,
            since: 0,
            image: 0,
            compact_watermark: 0,
            compact_failures: 0,
            compact_retry_after: None,
            broken: None,
            last_seq: 0,
            applied: Arc::new(AtomicU64::new(applied.index)),
            applied_changed: Arc::new(crate::rt::Changed::new()),
            point: Arc::new(Mutex::new((applied, conf))),
            log_start: Arc::new(AtomicU64::new(0)),
            outgoing: out_tx,
            stopped: Arc::new(Mutex::default()),
            term: Arc::new(AtomicU64::new(1)),
            leading: Arc::new(AtomicBool::new(true)),
            voter_count: Arc::new(AtomicU64::new(u64::try_from(initial_voters.len()).unwrap_or(1))),
            lease_confirmed_ns: Arc::new(AtomicU64::new(0)),
            lease_window_ns: Arc::new(AtomicU64::new(0)),
            last_quorum_commit: 0,
            multi_voter: false,
            server: true,
            wanted: None,
            changing: None,
            quorum_guard: crate::convo::liveness::default_quorum_guard(),
            eviction_retry_ns: None,
            flapping: crate::convo::liveness::default_flapping_detector(),
            was_flapping: false,
            flapping_active: Arc::new(AtomicBool::new(false)),
            flapping_transitions: Arc::new(AtomicU64::new(0)),
            wedged_peers: Arc::new(Mutex::default()),
            witness_peers: BTreeSet::new(),
            last_conf_voters: initial_voters,
            held: Held::default(),
            away: Arc::new(AtomicU64::new(0)),
            log_reads: Arc::new(AtomicU64::new(0)),
            inject_drive_failures: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            reopens: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            in_recovery_backoff: Arc::new(AtomicBool::new(false)),
            pause_recovery_backoff: Arc::new(AtomicBool::new(false)),
            deferred_copy_agains_seen: Arc::new(std::sync::atomic::AtomicU32::new(0)),
        })
    }

    #[test]
    fn k4_fix_driver_joint_conf_expires_changing_without_busy_spin() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (m2, m3, m4) = (2u64, 3u64, 4u64);
        let mut driver = open_elected_test_driver(dir.path(), vec![SERVER, m2, m3], vec![m4])?;
        driver.wanted = Some(BTreeSet::from([m2, m3, m4]));
        driver.multi_voter = true;

        // Enter explicit joint consensus (`voters_outgoing = [SERVER, m2, m3]`, `voters = [SERVER, m2, m3, m4]`)
        // and deliver acks from `m2` and `m4` so the joint entry commits and applies while staying joint.
        let joint_change = ConfChangeV2 {
            transition: ConfChangeTransition::Explicit,
            changes: vec![ConfChangeSingle { change_type: ConfChangeType::AddNode, node_id: m4 }],
            context: Vec::new(),
        };
        driver.replica_mut()?.change(Vec::new(), &joint_change).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let wait_flushed = |driver: &mut Driver, pred: &dyn Fn(&Driver) -> anyhow::Result<bool>| -> anyhow::Result<()> {
            let until = Instant::now() + Duration::from_secs(5);
            while Instant::now() < until {
                driver.drive_once()?;
                if driver.replica()?.in_flight() == 0 && pred(driver)? {
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(2));
            }
            anyhow::bail!("timed out waiting for driver replica flush")
        };
        wait_flushed(&mut driver, &|_| Ok(true))?;
        let (term, joint_idx) = {
            let r = driver.replica()?;
            (r.term(), r.core().raft.log().last_index().unwrap_or(0))
        };
        for peer in [m2, m4] {
            let mut ack = hyper_raft::proto::message(SERVER, MessageType::MsgAppendResponse);
            ack.from = peer;
            ack.term = term;
            ack.index = joint_idx;
            ack.commit = joint_idx;
            driver.replica_mut()?.step(ack).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        }
        wait_flushed(&mut driver, &|d| Ok(!d.replica()?.configuration().voters_outgoing.is_empty()))?;
        anyhow::ensure!(
            !driver.replica()?.configuration().voters_outgoing.is_empty(),
            "replica must be in joint configuration with non-empty voters_outgoing"
        );

        let expired_start = Instant::now()
            .checked_sub(crate::convo::liveness::FALLBACK_ELECTION_SPAN + Duration::from_millis(50))
            .context("Instant subtraction")?;
        driver.changing = Some(InFlightConf {
            step: ConfStep::PromoteVoters(vec![m4]),
            started_at: expired_start,
        });
        assert_eq!(
            driver.next_park_wait(None),
            Some(Duration::ZERO),
            "armed expired changing causes Duration::ZERO park wait before reconcile"
        );

        let last_before = driver.replica()?.core().raft.log().last_index().unwrap_or(0);
        driver.reconcile();
        assert!(
            driver.changing.is_none(),
            "Driver::reconcile MUST expire self.changing even while voters_outgoing is non-empty"
        );
        assert_ne!(
            driver.next_park_wait(None),
            Some(Duration::ZERO),
            "next_park_wait MUST NOT return Duration::ZERO after joint changing expiry"
        );
        assert_eq!(
            driver.replica()?.core().raft.log().last_index().unwrap_or(0),
            last_before,
            "joint voters_outgoing must still block new conf change proposals"
        );
        Ok(())
    }

    #[test]
    fn k4_fix_driver_changing_fallback_stepdown_pending_conf_and_flapping() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let m2 = 2u64;
        let m3 = 3u64;
        let mut driver = open_elected_test_driver(dir.path(), vec![SERVER, m2, m3], Vec::new())?;
        driver.wanted = Some(BTreeSet::from([m2, m3]));

        // (d) Pre-`bind_liveness` flapping transitions are preserved across `apply_bind`!
        let rep_term = driver.replica()?.term();
        driver.observe_health_and_flapping();
        let t0 = driver.now_liveness();
        if let Some(f) = driver.flapping.as_mut() {
            // Simulate early term/leader transitions before `bind_liveness`.
            let _ = f.observe(t0 + 1_000_000, rep_term + 1, m2);
            let _ = f.observe(t0 + 2_000_000, rep_term + 2, m3);
        }
        let shared = crate::liveness::Shared::isolated(SERVER);
        let (bind_tx, bind_rx) = mpsc::sync_channel(1);
        driver.apply_bind(shared, 1, bind_tx);
        let _ = bind_rx.recv_timeout(Duration::from_secs(2))?;
        anyhow::ensure!(driver.membership.as_ref().and_then(|m| m.election()).is_none());
        driver.observe_health_and_flapping();
        assert!(
            driver.flapping_transitions.load(Ordering::Acquire) >= 2,
            "pre-bind_liveness flapping history must be preserved across apply_bind: {}",
            driver.flapping_transitions.load(Ordering::Acquire)
        );

        // (a) With `election() == None`, `changing` schedules wake via FALLBACK_ELECTION_SPAN AND expires!
        driver.changing = Some(InFlightConf {
            step: ConfStep::AddLearner(99),
            started_at: Instant::now(),
        });
        let wake = driver.next_park_wait(None);
        assert!(
            wake.is_some_and(|w| w <= crate::convo::liveness::FALLBACK_ELECTION_SPAN),
            "changing with election() == None must schedule bounded fallback wake: {wake:?}"
        );
        driver.reconcile();
        assert!(driver.changing.is_some(), "unexpired changing must stay armed");

        // Advance past FALLBACK_ELECTION_SPAN -> must expire AND clear `driver.changing`!
        let expired_start = Instant::now()
            .checked_sub(crate::convo::liveness::FALLBACK_ELECTION_SPAN + Duration::from_millis(50))
            .context("Instant subtraction")?;
        driver.changing = Some(InFlightConf {
            step: ConfStep::AddLearner(99),
            started_at: expired_start,
        });
        // Set `wanted` equal to existing voters so after expiring `changing`, reconcile won't propose a new change.
        driver.multi_voter = true;
        driver.wanted = Some(BTreeSet::from([m2, m3]));
        driver.reconcile();
        assert!(
            driver.changing.is_none(),
            "changing MUST expire under FALLBACK_ELECTION_SPAN when election() == None"
        );

        // (c) `has_pending_conf()` defers proposals without burning QuorumGuard eviction budget!
        let learner_4 = 4u64;
        driver
            .replica_mut()?
            .change(Vec::new(), &crate::sync::group::learner(learner_4, true))
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        // Drive once to append into WAL (still uncommitted because m2/m3 are absent), so `has_pending_conf() == true`.
        driver.drive_once()?;
        anyhow::ensure!(driver.replica()?.core().raft.has_pending_conf());
        let last_before = driver.replica()?.core().raft.log().last_index().unwrap_or(0);
        // Request a 3 -> 1 shrink (`multi_voter = false`), which would check QuorumGuard & propose ShrinkToOne if not deferred!
        driver.multi_voter = false;
        driver.changing = None;
        driver.reconcile();
        let last_after = driver.replica()?.core().raft.log().last_index().unwrap_or(0);
        assert_eq!(last_after, last_before, "has_pending_conf() must defer without appending a silent no-op Entry");
        assert!(driver.changing.is_none());
        assert_eq!(
            driver.quorum_guard.check_eviction(1_000_000_000, 3, 0, 0),
            EvictionDecision::Allow,
            "has_pending_conf() must NOT burn QuorumGuard eviction budget"
        );

        // (b) Step-down (`!is_leader`) clears `self.changing = None`!
        driver.changing = Some(InFlightConf {
            step: ConfStep::AddLearner(55),
            started_at: Instant::now(),
        });
        let cur_term = driver.replica()?.term();
        let mut hb = hyper_raft::proto::message(SERVER, hyper_raft::proto::MessageType::MsgHeartbeat);
        hb.from = m2;
        hb.term = cur_term + 1;
        driver.replica_mut()?.step(hb).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        driver.drive_once()?;
        anyhow::ensure!(!driver.replica()?.is_leader());
        driver.on_step_down(0);
        assert!(driver.changing.is_none(), "step-down MUST clear self.changing");
        Ok(())
    }
}
