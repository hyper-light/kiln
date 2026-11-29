//! A machine's conversation store (`docs/conversations.md`, "The store"): one writer thread owns the
//! database; sessions' updates reach it by channel, never by lock, and are committed in batches, each as
//! soon as the last is durable, with what came meanwhile as one (a self-clocked group commit): an update
//! waits for no others, at most for the commit under way. Reads go through the same thread, in turn with
//! the writes.
//!
//! Every write gets the next number of the store (its revision), so another store can take what
//! came after a number it has ([`Store::changes`], [`Store::take`]): that is how a runner's store
//! reaches the server's (`super::feed`).
//!
//! The engine is behind [`Engine`]: Turso ([`super::turso`]).
//!
//! What waits for the writer is bounded in bytes ([`Queue`]; goal 11, plan 01a1a87b2e56 step 3) by its
//! senders: one with a queue of its own lets as much wait here as that would hold, and waits past it
//! ([`Store::room_within`]); one on a thread of its own waits for the writer to take in what it sent, so its
//! next carries what it gathered meanwhile ([`Store::put_wait`]). Nothing is dropped (conversations are
//! durable state: nothing about a session is said before it's kept, plan 01a17197).

use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::rows::{self, EventRow, Row};
use super::telemetry::{CompactView, Compacted, Meter, Pruned, StoreReport, Upkeeping};
use crate::harness::core::Update;
use crate::harness::session::{Sink, Taken};

/// Longest a read waits for the writer.
pub const READ_WAIT: Duration = Duration::from_secs(10);
/// Longest an inbox operation waits for the writer under transient disk bursts.
pub const INBOX_WAIT: Duration = Duration::from_secs(30);
/// The most sessions [`Store::ended`] answers a page.
pub const ENDED_MAX: usize = 1000;
/// While the writer has nothing else to do, record lines kept before lines were compressed are
/// compressed this many at a time, this often.
const SQUEEZE_BATCH: usize = 2000;
const SQUEEZE_EVERY: Duration = Duration::from_millis(200);
/// This often, while the writer has nothing else to do, it looks after the file: the records of
/// sessions that ended long enough ago go, this many lines at a time (as often as compressing
/// goes); then the file is made compact if enough of it is free ([`Engine::compact_some`]), a
/// step at a time.
const LOOK_EVERY: Duration = Duration::from_secs(3600);
const PRUNE_BATCH: usize = 2000;
/// Compacting is worth it once this much of the file is free, and a third of it.
pub const COMPACT_MIN_FREE: u64 = 256 << 20;
/// Each step of compacting copies about this much, as often as compressing goes: the memory it
/// takes, and about how long the writer is held (a copy of the whole file in one go took more
/// memory than the first server had, which killed it over and over, 2026-10-18).
pub(super) const COMPACT_STEP: usize = 4 << 20;
/// This often the writer looks at its file for its telemetry ([`Engine::look`]), whatever else it
/// does; its sessions it counts every `COUNT_EVERY`.
const LOOK_FILE: Duration = Duration::from_secs(2);
const COUNT_EVERY: Duration = Duration::from_secs(30);

/// How a store looks after its file while it has nothing else to do.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Upkeep {
    /// How long the records of sessions that ended are kept (None: for good).
    pub keep_closed: Option<Duration>,
    /// Make the file compact once this many bytes of it are free, and a third of it (None: never).
    pub compact: Option<u64>,
}

/// What a step of compacting did ([`Engine::compact_some`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compacting {
    /// Nothing more to do: not worth it, no room for the copy, or it stopped (and said why).
    Not,
    /// A step was taken; more follow.
    Going,
    /// The compact copy took the file's place: its size before and after.
    Done { before: u64, after: u64 },
}

/// What the store keeps of one session.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Kept {
    /// Each part as JSON, as the model serializes it.
    pub info: Option<String>,
    pub meta: Option<String>,
    pub state: Option<String>,
    pub changes: Option<String>,
    pub updated_at: i64,
    pub closed_at: Option<i64>,
    /// Its events, oldest first.
    pub events: Vec<EventRow>,
}

/// What to look for (`GET /api/conversations/search`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Query {
    /// Words the event's text holds (each one, any case); empty: any.
    #[serde(default)]
    pub q: String,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub tool: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub since: Option<i64>,
    #[serde(default)]
    pub until: Option<i64>,
    #[serde(default)]
    pub limit: Option<usize>,
    /// W21-R02: exclusive durable sequence cutoff within one conversation.
    #[serde(default)]
    pub before_seq: Option<u64>,
}

/// Most results one search returns.
pub const SEARCH_MAX: usize = 500;
/// How long one go of a search may hold the store, about: the events it looks at in a go grow
/// or shrink to it (from `SEARCH_SLICE_FIRST`, between `SEARCH_SLICE_MIN` and `SEARCH_SLICE`), as
/// the disk is quick or not (one agent's events, spread through the file, are slower than the
/// newest of every agent's), and the store does what else waits between them.
pub const SEARCH_SLICE_TIME: Duration = Duration::from_millis(50);
pub const SEARCH_SLICE_FIRST: usize = 2_000;
pub const SEARCH_SLICE_MIN: usize = 250;
pub const SEARCH_SLICE: usize = 20_000;
/// How long one search goes on, at most: past that it answers with the newest matches it found
/// (it looks newest first).
pub const SEARCH_WAIT: Duration = Duration::from_secs(8);

/// Where a search goes on from: the order key of the last event it looked at (its time; its
/// number, in one agent's) and its rowid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchFrom {
    pub key: i64,
    pub rowid: i64,
}

/// A page of a family's inbox rows ([`Engine::inbox_scan`]): each `(key, value, number)`, and whether more follow.
pub type InboxPage = (Vec<(Vec<u8>, Vec<u8>, u64)>, bool);

/// What an engine that keeps no inbox says when asked for it.
fn no_inbox() -> anyhow::Error {
    anyhow::anyhow!("this conversation store keeps no inbox")
}

/// A row as a feed sends it: its number in the store it is from, and its session's epoch there.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Change {
    pub rev: u64,
    #[serde(default)]
    pub epoch: u64,
    pub row: Row,
}

/// What a feed reads at once: rows after a number, oldest first, and the number read through.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Changes {
    pub rows: Vec<Change>,
    pub upto: u64,
}

/// The bytes of `batch`'s rows, as the store counts a row ([`Row::bytes`]).
pub fn batch_bytes(batch: &Changes) -> u64 {
    batch.rows.iter().map(|c| u64::try_from(c.row.bytes()).unwrap_or(u64::MAX)).fold(0, u64::saturating_add)
}

/// Where following one file of a session's record goes on: its last line kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mark {
    pub source: String,
    pub n: u64,
    pub end: u64,
    pub line: String,
}

/// A session the store has that hasn't ended: what it is, as JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unended {
    pub id: String,
    pub info: String,
    pub meta: Option<String>,
    pub state: Option<String>,
    /// The machine whose feed brought it (None: it came another way, `info` says where).
    pub machine: Option<String>,
}

/// What a store did with a batch of a peer's feed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Took {
    /// Through where it has the peer's feed now.
    pub rev: u64,
    pub applied: usize,
    /// Rows of a session's former writer (a lower epoch than the one it has), left out.
    pub fenced: usize,
    /// Rows of a copy ([`Engine::take_copy`]) of sessions this store has from elsewhere, or of
    /// what the copy dropped, left out.
    pub left: usize,
    /// Events and record lines it had already as they came (sent again, from another store of
    /// the same machine): nothing written, no number given.
    pub same: usize,
    /// The batch didn't follow what it had (`rev` says what it has): nothing was taken.
    pub gap: bool,
    /// This store's own numbers the batch was written under, first and last (None: it wrote
    /// nothing).
    pub wrote: Option<(u64, u64)>,
}

/// Where a store's file stands ([`Engine::look`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Look {
    /// The file's size, the part of it free for what comes next, and its log's size.
    pub bytes: u64,
    pub free: u64,
    pub wal: u64,
    /// The last number the store gave a write.
    pub top: u64,
    /// Its sessions, when asked to count them.
    pub sessions: Option<u64>,
    /// How far making it compact has got (None: it isn't being made compact).
    pub compacting: Option<CompactView>,
}

/// How an authoritative set of Raft rows advances its local projection.
#[derive(Clone,Copy,PartialEq,Eq)]
pub enum ProjectionWrite { Apply, Install, Recover, Certified { origin: [u8;32], recover: bool } }

/// A database the store keeps conversations in.
pub trait Engine: Send + 'static {
    /// Who the store is to its peers: made once, kept in the database.
    fn id(&self) -> String;
    /// The rows, in one transaction, each with the next number.
    fn apply(&mut self, rows: &[Row]) -> anyhow::Result<()>;
    /// What is kept of `session` (None: nothing). `last`: at most its last this many events.
    fn kept(&mut self, session: &str, last: usize) -> anyhow::Result<Option<Kept>>;
    /// Bugbash #15: whether `session` has a durable terminal close tombstone (`closed_sessions` or
    /// `sessions.closed_at IS NOT NULL`). Strictly monotonic once true.
    fn is_closed(&mut self, session: &str) -> anyhow::Result<bool> {
        Ok(self.kept(session, 0)?.is_some_and(|k| k.closed_at.is_some()))
    }
    /// A session's events before `before` (its event numbers), the newest `limit`, oldest first.
    fn events(&mut self, session: &str, before: Option<u64>, limit: usize) -> anyhow::Result<Vec<EventRow>>;
    /// Ascending `(seq, rowid)` keyset page of all events for `session` with `seq <= max_seq`
    /// past `after`, for complete Raft snapshot pagination with zero omissions on duplicate `seq` ties.
    fn events_snapshot_page(&mut self, session: &str, max_seq: u64, after: Option<(u64, i64)>, limit: usize) -> anyhow::Result<Vec<(EventRow, i64)>> {
        let _ = (session, max_seq, after, limit);
        anyhow::bail!("events_snapshot_page not supported by this engine")
    }
    fn journal_raft_rows(&mut self, _session: &str, _epoch: Option<u64>, rows: &[Row], record: bool) -> anyhow::Result<()> {
        if record { self.apply(rows) } else { anyhow::bail!("no Raft outbox") }
    }
    fn enable_inbox_for(&mut self, _owner:&str) -> anyhow::Result<()> { Err(no_inbox()) }
    fn enable_inbox_replication(&mut self) -> anyhow::Result<()> {self.enable_inbox_for("")}
    fn pending_inbox_sessions(&mut self) -> anyhow::Result<Vec<String>> { Err(no_inbox()) }
    fn inbox_outbox_tip(&mut self, _session: &str, _epoch: u64) -> anyhow::Result<Option<u64>> { Err(no_inbox()) }
    fn next_inbox_tx(&mut self, _session: &str, _epoch: u64, _through: u64) -> anyhow::Result<Option<(u64, Vec<Row>)>> { Err(no_inbox()) }
    fn next_inbox_batch(&mut self, session: &str, epoch: u64, through: u64, _max_bytes: usize) -> anyhow::Result<Option<(u64, Vec<Row>)>> {
        self.next_inbox_tx(session, epoch, through)
    }
    fn confirm_inbox_tx(&mut self, _session: &str, _rev: u64) -> anyhow::Result<()> { Err(no_inbox()) }
    fn confirm_inbox_through(&mut self, session: &str, rev: u64) -> anyhow::Result<()> {
        self.confirm_inbox_tx(session, rev)
    }
    fn has_legacy_name_catalog(&mut self)->anyhow::Result<bool> {Ok(false)}
    fn historical_names(&mut self) -> anyhow::Result<std::collections::BTreeSet<String>> { anyhow::bail!("no durable conversation catalog") }
    fn founding_rows(&mut self,_session:&str,_epoch:u64,_owner:&str)->anyhow::Result<Vec<Row>> { anyhow::bail!("no founding projection") }
    fn confirm_local_owner_fence(&mut self,_session:&str,_epoch:u64)->anyhow::Result<bool>{anyhow::bail!("local durable fencing unavailable")}
    fn has_raft_projection(&mut self, session: &str) -> anyhow::Result<bool> { self.raft_projection_complete(session) }
    fn raft_projection_origin(&mut self, _session: &str) -> anyhow::Result<Option<[u8;32]>> { Ok(None) }
    fn raft_projection_frontier(&mut self, _session: &str) -> anyhow::Result<Option<(u64,u64)>> { Ok(None) }
    fn raft_projection_complete(&mut self, session: &str) -> anyhow::Result<bool> { Ok(self.raft_projection_frontier(session)?.is_some()) }
    fn begin_raft_projection(&mut self, _session: &str, _previous_index: u64) -> anyhow::Result<()> { anyhow::bail!("no Raft projection") }
    fn write_raft_rows(&mut self, _session: &str, _index: u64, _term: u64, _rows: &[Row], _mode: ProjectionWrite, _new_epoch: Option<u64>) -> anyhow::Result<()> { anyhow::bail!("no Raft projection") }
    fn raft_snapshot_rows(&mut self, _session: &str, _at: u64) -> anyhow::Result<Vec<Row>> { anyhow::bail!("no Raft projection") }
    /// Atomically replace all stored events, records, and inbox rows for `session` with `rows`
    /// inside a single transaction (so installing a Raft snapshot never leaves deleted inbox keys
    /// or deleted record sources behind and confirms SQLite commit before returning).
    fn replace_session_snapshot(&mut self, session: &str, rows: &[Row]) -> anyhow::Result<()> {
        let _ = session;
        self.apply(rows)
    }
    /// Every inbox row for `session` including `value == None` delete tombstones, ordered oldest
    /// first by `rev`, so Raft replication propagates inbox deletions cleanly across failovers.
    fn inbox_session_all(&mut self, session: &str) -> anyhow::Result<Vec<(String, Vec<u8>, Option<Vec<u8>>)>> {
        let _ = session;
        anyhow::bail!("inbox_session_all not supported by this engine")
    }
    /// A session's events under call `parent` (a subagent's thread) before `before` (None: all of
    /// them), the newest `limit`, oldest first.
    fn thread(&mut self, session: &str, parent: &str, before: Option<u64>, limit: usize) -> anyhow::Result<Vec<EventRow>>;
    /// Events matching `q`, newest first: up to `want` of them among the next `rows` events it
    /// looks at after `from` (None: from the newest), and where to go on from (None: it has looked
    /// at every one).
    fn search_some(&mut self, q: &Query, from: Option<SearchFrom>, rows: usize, want: usize) -> anyhow::Result<(Vec<EventRow>, Option<SearchFrom>)>;
    /// The rows written after number `from`, as they are now, oldest first, about `max_bytes`.
    /// `kept`: record lines as they are kept ([`RecordRow::kept`](super::rows::RecordRow::kept)),
    /// for a taker that takes them so; else as text.
    /// `inbox`: the sessions' inbox rows too ([`Row::Inbox`]), for a taker that takes them; else read past.
    fn changes(&mut self, from: u64, max_bytes: usize, kept: bool, inbox: bool) -> anyhow::Result<Changes>;
    fn viewer_generation(&mut self, _session: &str) -> anyhow::Result<(u64,u64)> {
        anyhow::bail!("conversation store cannot certify a history cursor")
    }

    fn viewer_changes(&mut self, session: &str, from: u64, max_bytes: usize) -> anyhow::Result<Changes> {
        let mut batch = self.changes(from, max_bytes, false, false)?;
        batch.rows.retain(|change| change.row.session() == session);
        Ok(batch)
    }
    /// Take a batch of `peer`'s feed, which follows number `from` of it, in one transaction:
    /// numbered here as this store's own writes, a session's rows from its latest writer alone.
    /// `machine`: the machine of the feed, where the sessions it brings run (None: its rows say,
    /// a mirror's feed of the server's store).
    fn take(&mut self, peer: &str, machine: Option<&str>, from: u64, batch: &Changes) -> anyhow::Result<Took>;
    /// Through where this store has taken `peer`'s feed (0: none of it).
    fn peer(&mut self, peer: &str) -> anyhow::Result<u64>;
    /// Every peer whose feed it took: its name, through where, and when it last took from it
    /// (unix ms).
    fn peers(&mut self) -> anyhow::Result<Vec<(String, u64, i64)>>;
    /// Each file of `session`'s record kept, with its last line.
    fn marks(&mut self, session: &str) -> anyhow::Result<Vec<Mark>>;
    /// `limit` lines of `session`'s record from `source`, from line `from` on: `(n, line)`.
    fn record(&mut self, session: &str, source: &str, from: u64, limit: usize) -> anyhow::Result<Vec<(u64, String)>>;
    /// The sessions not ended, heard of since `since` (unix ms), oldest first.
    fn unended(&mut self, since: i64) -> anyhow::Result<Vec<Unended>>;
    /// As [`Read::restorable`], on the writer.
    fn restorable(&mut self, session: &str, last: usize) -> anyhow::Result<Option<Kept>>;
    /// The sessions that ended after `after` (`(closed_at, id)` together), oldest first, `limit` at
    /// most: `(id, closed_at)`.
    fn ended(&mut self, after: (i64, &str), limit: usize) -> anyhow::Result<Vec<(String, i64)>>;
    /// Compress the next `limit` record lines kept before lines were compressed, if any are left:
    /// whether more are.
    fn squeeze_some(&mut self, limit: usize) -> anyhow::Result<bool>;
    /// Take a batch of a mirror's copy of this store, sent back to restore it (it follows number
    /// `from` of the copy): the sessions it brings that this store has nothing of come back as
    /// they were, where their rows say they run; a session this store has anything of from
    /// elsewhere (its machine's own feed) keeps what it has, and takes the session over if it
    /// comes while the copy is being taken.
    fn take_copy(&mut self, peer: &str, from: u64, batch: &Changes) -> anyhow::Result<Took>;
    /// A copy has been taken whole: how many sessions it brought back.
    fn end_copy(&mut self) -> anyhow::Result<usize>;
    /// Whether the store holds no session at all (made just now, or lost and made again).
    fn is_empty(&mut self) -> anyhow::Result<bool>;
    /// The last number the store gave a write.
    fn top(&mut self) -> u64;
    /// Let go of up to `limit` record lines of sessions that ended before `before` (unix ms):
    /// how many went (0: none are left). Their events stay.
    fn prune_some(&mut self, before: i64, limit: usize) -> anyhow::Result<usize>;
    /// Whether the next `compact_some` step is ready to swap the compacted file into place (so the
    /// writer can quiesce the reader connection before `finish_compact` removes `-wal`/`-shm`).
    fn compact_ready(&self) -> bool {
        false
    }
    /// A step of making the database's file compact, once compressing and letting go left
    /// `min_free` bytes of it free, and a third of it: a copy, `step_bytes` at a time, under the
    /// same numbers, then what was written meanwhile, then the copy takes the file's place. The
    /// engine to go on with (this one, or one on the compact file once it took its place). An
    /// error: the engine is gone (the compact file couldn't be opened; the next start finishes
    /// putting it in place).
    fn compact_some(self: Box<Self>, min_free: u64, step_bytes: usize) -> anyhow::Result<(Box<dyn Engine>, Compacting)>;
    /// Where its file stands, for its telemetry: cheap (the file's header, its log's size), as
    /// the writer looks every few seconds. `count`: its sessions counted too.
    fn look(&mut self, count: bool) -> anyhow::Result<Look>;
    /// A row of a session's inbox and journal (`super::inbox`; migration 5): its value and the number of the write
    /// that last wrote it. None: there's none, or it was deleted.
    fn inbox_get(&mut self, family: &str, key: &[u8]) -> anyhow::Result<Option<(Vec<u8>, u64)>> {
        let _ = (family, key);
        Err(no_inbox())
    }
    /// A family's rows of the inbox in key order: those starting with `prefix`, past `after`, at most `limit`, and
    /// whether more follow.
    fn inbox_scan(&mut self, family: &str, prefix: &[u8], after: Option<&[u8]>, limit: usize) -> anyhow::Result<InboxPage> {
        let _ = (family, prefix, after, limit);
        Err(no_inbox())
    }
    /// Inbox commits queued together (`(tx, sessions)`: `sessions[i]` whose write `i` is), in one transaction synced
    /// past the drive's cache, in order: each its writes under a new number of its own, and that number; or the first of
    /// its conditions that didn't hold (`Refusal::Conflict`), nothing of it written (those before and after it go on).
    /// One with no writes commits nothing and answers the last number.
    fn inbox_commit_batch(&mut self, batch: &[(&kiln_seams::records::Tx, &[String])]) -> anyhow::Result<Vec<Result<u64, kiln_seams::records::Refusal>>> {
        let _ = batch;
        Err(no_inbox())
    }
    /// The store's numbers go on from past `rev` at least: an inbox brought here from a file of its own keeps its
    /// takes' numbers rising.
    fn inbox_floor(&mut self, rev: u64) -> anyhow::Result<()> {
        let _ = rev;
        Err(no_inbox())
    }
    /// Ready to be let go ([`Store::close`]): everything written goes into the file itself, its
    /// log emptied, for another process to open it next; a compaction under way stops, its copy
    /// gone (it would stay behind as the file moves).
    fn release(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
    /// A reader of its file beside the writer ([`Read`]): a connection of its own. None: reads go to the writer.
    fn reader(&self) -> Option<Box<dyn Read + Send>> {
        None
    }
}

/// What reads what's committed (plan 01a1cc09, step 2): a reader beside the writer ([`Engine::reader`], on the
/// store's reader thread), never behind the writes sent before it; or the writer itself ([`OnWriter`]). For reads of
/// what was committed a while ago (an older page); one that must see what was just sent goes to the writer.
pub trait Read {
    fn has_legacy_name_catalog(&mut self)->anyhow::Result<bool> {Ok(false)}
    fn historical_names(&mut self) -> anyhow::Result<std::collections::BTreeSet<String>> { anyhow::bail!("no durable conversation catalog") }
    fn founding_rows(&mut self,_session:&str,_epoch:u64,_owner:&str)->anyhow::Result<Vec<Row>> { anyhow::bail!("no founding projection") }
    fn raft_snapshot_rows(&mut self, _session: &str, _at: u64) -> anyhow::Result<Vec<Row>> { anyhow::bail!("no Raft projection") }
    fn pinned_raft_rows(&mut self, session: &str, at: u64, pinned: &mut dyn FnMut()) -> anyhow::Result<Vec<Row>> {
        let rows = self.raft_snapshot_rows(session, at)?;
        pinned();
        Ok(rows)
    }
    /// As [`Engine::events`].
    fn events(&mut self, session: &str, before: Option<u64>, limit: usize) -> anyhow::Result<Vec<EventRow>>;
    /// As [`Engine::thread`].
    fn thread(&mut self, session: &str, parent: &str, before: Option<u64>, limit: usize) -> anyhow::Result<Vec<EventRow>>;
    /// As [`Engine::unended`]: read beside the writer, so a server starting while its runners' feeds
    /// fill the writer still lists its sessions (2026-11-13 07:14Z: it timed out twice and gave up).
    fn unended(&mut self, since: i64) -> anyhow::Result<Vec<Unended>>;
    /// As [`Engine::kept`].
    fn kept(&mut self, session: &str, last: usize) -> anyhow::Result<Option<Kept>>;
    /// As [`Engine::is_closed`].
    fn is_closed(&mut self, session: &str) -> anyhow::Result<bool> {
        Ok(self.kept(session, 0)?.is_some_and(|k| k.closed_at.is_some()))
    }
    /// As [`Engine::ended`].
    fn ended(&mut self, after: (i64, &str), limit: usize) -> anyhow::Result<Vec<(String, i64)>>;
    /// What lists a session again: its row (by its id, the table's key) and its newest `last` events by number
    /// (`sql::EVENTS_NEWEST`, an index's order, no sort of the session's events), oldest first. Cheap whatever the
    /// session's or the store's size.
    fn restorable(&mut self, session: &str, last: usize) -> anyhow::Result<Option<Kept>>;
    /// As [`Engine::search_some`], read beside the writer so HTTP search never stalls writes.
    fn search_some(&mut self, q: &Query, from: Option<SearchFrom>, rows: usize, want: usize) -> anyhow::Result<(Vec<EventRow>, Option<SearchFrom>)>;
    /// As [`Engine::marks`].
    fn marks(&mut self, session: &str) -> anyhow::Result<Vec<Mark>>;
    /// As [`Engine::record`].
    fn record(&mut self, session: &str, source: &str, from: u64, limit: usize) -> anyhow::Result<Vec<(u64, String)>>;
}

/// The writer's engine as a [`Read`]: a store whose engine has no reader (or whose reader stopped) reads on its writer,
/// after what was sent before.
struct OnWriter<'a>(&'a mut dyn Engine);

impl Read for OnWriter<'_> {
    fn has_legacy_name_catalog(&mut self)->anyhow::Result<bool> {self.0.has_legacy_name_catalog()}
    fn historical_names(&mut self)->anyhow::Result<std::collections::BTreeSet<String>> { self.0.historical_names() }
    fn founding_rows(&mut self,session:&str,epoch:u64,owner:&str)->anyhow::Result<Vec<Row>> {self.0.founding_rows(session,epoch,owner)}
    fn raft_snapshot_rows(&mut self, session: &str, at: u64) -> anyhow::Result<Vec<Row>> { self.0.raft_snapshot_rows(session, at) }

    fn events(&mut self, session: &str, before: Option<u64>, limit: usize) -> anyhow::Result<Vec<EventRow>> {
        self.0.events(session, before, limit)
    }

    fn thread(&mut self, session: &str, parent: &str, before: Option<u64>, limit: usize) -> anyhow::Result<Vec<EventRow>> {
        self.0.thread(session, parent, before, limit)
    }

    fn unended(&mut self, since: i64) -> anyhow::Result<Vec<Unended>> {
        self.0.unended(since)
    }

    fn kept(&mut self, session: &str, last: usize) -> anyhow::Result<Option<Kept>> {
        self.0.kept(session, last)
    }

    fn is_closed(&mut self, session: &str) -> anyhow::Result<bool> {
        self.0.is_closed(session)
    }

    fn ended(&mut self, after: (i64, &str), limit: usize) -> anyhow::Result<Vec<(String, i64)>> {
        self.0.ended(after, limit)
    }

    fn restorable(&mut self, session: &str, last: usize) -> anyhow::Result<Option<Kept>> {
        self.0.restorable(session, last)
    }

    fn search_some(&mut self, q: &Query, from: Option<SearchFrom>, rows: usize, want: usize) -> anyhow::Result<(Vec<EventRow>, Option<SearchFrom>)> {
        self.0.search_some(q, from, rows, want)
    }

    fn marks(&mut self, session: &str) -> anyhow::Result<Vec<Mark>> {
        self.0.marks(session)
    }

    fn record(&mut self, session: &str, source: &str, from: u64, limit: usize) -> anyhow::Result<Vec<(u64, String)>> {
        self.0.record(session, source, from, limit)
    }
}

type Job = Box<dyn FnOnce(&mut dyn Engine) + Send>;
type ReadJob = Box<dyn FnOnce(&mut dyn Read) + Send>;

/// What the reader thread is asked ([`Store::read`]).
enum ReadMsg {
    /// Run on the reader, at the last commit.
    Run(ReadJob),
    /// Drop the current reader connection before a compaction file swap so `-wal`/`-shm` have no
    /// open readers; replies once dropped. The route sends new reads to the writer until `Use`.
    Detach(mpsc::Sender<()>),
    /// Read with this one from now on: its engine's file is new (a compaction's copy took the old one's place).
    Use(Box<dyn Read + Send>),
    /// Let go of the file and stop: the writer lets go of it next ([`Store::close`]).
    Stop(mpsc::Sender<()>),
}

/// The gate orders admission and file ownership on the same FIFO. While detached, reads go
/// straight to the writer. A timed-out detach is followed by Use on that FIFO before it reopens.
struct ReaderRoute {
    tx: mpsc::Sender<ReadMsg>,
    accepting: parking_lot::Mutex<bool>,
}

impl ReaderRoute {
    fn send(&self, msg: ReadMsg) -> Result<(), mpsc::SendError<ReadMsg>> {
        let mut accepting = self.accepting.lock();
        match &msg {
            ReadMsg::Run(_) if !*accepting => return Err(mpsc::SendError(msg)),
            ReadMsg::Detach(_) | ReadMsg::Stop(_) => *accepting = false,
            ReadMsg::Use(_) => *accepting = true,
            ReadMsg::Run(_) => {}
        }
        self.tx.send(msg)
    }
}

/// The reader thread: what's asked of the reader beside the writer, in turn.
fn read_on(reader: Box<dyn Read + Send>, rx: &mpsc::Receiver<ReadMsg>) {
    let mut reader = Some(reader);
    while let Ok(msg) = rx.recv() {
        match msg {
            ReadMsg::Run(job) => {
                if let Some(r) = reader.as_mut() { job(&mut **r); }
            }
            ReadMsg::Detach(done) => {
                reader = None;
                let _ = done.send(());
            }
            ReadMsg::Use(next) => reader = Some(next),
            ReadMsg::Stop(done) => {
                drop(reader);
                let _ = done.send(());
                return;
            }
        }
    }
}

/// An inbox commit waiting for the writer ([`Store::inbox_commit`]): committed with those queued beside it.
struct InboxJob {
    tx: kiln_seams::records::Tx,
    sessions: Vec<String>,
    /// What its bytes are charged to: let go of once the writer is done with it.
    owner: Option<Box<dyn Send + Sync>>,
    reply: futures::channel::oneshot::Sender<anyhow::Result<Result<u64, kiln_seams::records::Refusal>>>,
}

/// A priority inbox operation that jumps ahead of queued `Msg::Rows` bursts while preserving strict
/// FIFO linearizability among all inbox reads and commits.
enum InboxOp {
    Commit(Box<InboxJob>),
    Run(Job),
}

#[derive(Default)]
struct InboxState {
    queue: std::collections::VecDeque<InboxOp>,
    stopped: bool,
}

type InboxQueue = Arc<parking_lot::Mutex<InboxState>>;

enum Msg {
    /// Rows, and the bytes [`Queue`] counts them at.
    Rows(Vec<Row>, usize),
    /// Rows with an exact per-batch commit receipt (`true` iff this batch committed to SQLite),
    /// preventing concurrent producers from satisfying another caller's watermark prematurely.
    RowsAck(Vec<Row>, usize, mpsc::Sender<bool>),
    /// Wakes the writer when the priority inbox queue transitions from empty to non-empty.
    InboxWake,
    /// Run on the engine, between commits (whatever was sent before it is committed first).
    Run(Job),
    /// Commit what was sent before, let go of the file ([`Engine::release`]) and stop.
    Close(mpsc::Sender<anyhow::Result<()>>),
}

/// Who wants to know that something was committed (a feed at its store's tip waits on it): a notifier each
/// ([`Store::watch`]). One its feed let go of goes at the next commit.
type Watchers = Arc<Mutex<Vec<Arc<crate::rt::Notify>>>>;

fn notify(watchers: &Watchers) {
    watchers.lock().unwrap_or_else(PoisonError::into_inner).retain(|w| {
        // Its feed holds it as long as it's there.
        let kept = Arc::strong_count(w) > 1;
        if kept {
            w.notify();
        }
        kept
    });
}

/// One ownership driver per store. Keep only session IDs, so an unrelated session's
/// writes need no index walk or extra notification while the driver is asleep.
#[derive(Default)]
struct OutboxChanges {
    ids: parking_lot::Mutex<std::collections::HashSet<String>>,
    ready: Arc<crate::rt::Notify>,
}

impl OutboxChanges {
    fn committed(&self, sessions: impl IntoIterator<Item = String>) {
        if Arc::strong_count(&self.ready) == 1 {
            return;
        }
        let mut ids = self.ids.lock();
        let was_empty = ids.is_empty();
        ids.extend(sessions);
        if was_empty && !ids.is_empty() {
            self.ready.notify();
        }
    }
}

/// What waits for the writer, in bytes, and the most it may hold (goal 11, plan 01a1a87b2e56 step 3).
/// Lockless: atomics, and an event the writer tells as it commits.
#[derive(Default)]
pub struct Queue {
    outbox: OutboxChanges,
    /// Bytes of rows sent and not yet committed (`Row::bytes`).
    bytes: AtomicUsize,
    /// Bytes committed.
    written: AtomicU64,
    /// Bytes sent, and bytes let go of (committed, or the writer gone), each counted since the store began: the writer
    /// takes what's sent in the order it's sent, so what a sender sent is in once `gone` reaches where `sent` stood
    /// with it ([`Store::put_wait`]).
    sent: AtomicU64,
    gone: AtomicU64,
    /// Incremented whenever a write batch fails to commit so `put_wait` reports failure instead of
    /// letting callers advance past uncommitted lines.
    failed: AtomicU64,
    /// Bytes of feeds' batches taken in ([`Store::take`], [`Store::take_copy`]): with `written`, what this store's own
    /// feeds have to ship ([`Store::grown`]).
    taken: AtomicU64,
    /// Told each time the writer commits (`crate::rt::Changed`, no lock; goal 5, plan 01a1a59c2aae, its top goal: it
    /// was an event-listener `Event`, its list behind a `Mutex`).
    room: crate::rt::Changed,
    /// The most any sender may let wait before it waits itself ([`Store::room_within`]): what `/metrics` says the
    /// queue may hold.
    within: AtomicUsize,
    /// The writer's wakes from a wait, and the wake it last took rows on (a test's).
    #[cfg(test)]
    woke: AtomicU64,
    #[cfg(test)]
    took_on: AtomicU64,
    /// The writer's wake as it last committed rows, and its count of commits as it told their senders (a test's).
    #[cfg(test)]
    committed_on: AtomicU64,
    #[cfg(test)]
    counted_when_told: AtomicU64,
}

impl Queue {
    /// Bytes waiting now.
    pub fn bytes(&self) -> usize {
        self.bytes.load(Ordering::Relaxed)
    }

    /// Whether more may be sent by one that may let `most` wait: the queue is empty, or holds no more than `most`.
    fn has_room_within(&self, most: usize) -> bool {
        let b = self.bytes();
        b == 0 || b <= most
    }

    /// `bytes` sent: where the bytes sent stand with them.
    fn took(&self, bytes: usize) -> u64 {
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
        crate::memory::CONVO_QUEUE.add(bytes);
        let n = u64::try_from(bytes).unwrap_or(u64::MAX);
        self.sent.fetch_add(n, Ordering::Relaxed).saturating_add(n)
    }

    /// `bytes` counted as waiting for the writer, for a test of what waits on the queue.
    #[cfg(test)]
    pub(crate) fn pretend_waiting(&self, bytes: usize) {
        self.took(bytes);
    }

    /// `bytes` the writer let go of, for a test of what waits on the queue.
    #[cfg(test)]
    pub(crate) fn pretend_written(&self, bytes: usize) {
        self.let_go(bytes, false);
    }

    /// `bytes` committed (`committed`), or let go of, the writer gone: their room is the senders' again.
    fn let_go(&self, bytes: usize, committed: bool) {
        let n = u64::try_from(bytes).unwrap_or(u64::MAX);
        if committed {
            self.written.fetch_add(n, Ordering::Relaxed);
        } else {
            self.failed.fetch_add(1, Ordering::Release);
        }
        let mut now = self.bytes.load(Ordering::Relaxed);
        while let Err(seen) = self.bytes.compare_exchange_weak(now, now.saturating_sub(bytes), Ordering::Relaxed, Ordering::Relaxed) {
            now = seen;
        }
        self.gone.fetch_add(n, Ordering::Release);
        crate::memory::CONVO_QUEUE.sub(bytes);
        crate::memory::CONVO_QUEUE.bound_at(self.within.load(Ordering::Relaxed));
        self.room.notify();
    }
}

type DrainTable = parking_lot::Mutex<std::collections::HashMap<String, std::sync::Weak<DrainLane>>>;

struct DrainLane {
    session: String,
    table: std::sync::Weak<DrainTable>,
    gate: crate::turn::Gate,
}

impl AsRef<crate::turn::Gate> for DrainLane {
    fn as_ref(&self) -> &crate::turn::Gate { &self.gate }
}

impl Drop for DrainLane {
    fn drop(&mut self) {
        if let Some(table) = self.table.upgrade() {
            let mut table = table.lock();
            if table.get(&self.session).is_some_and(|slot| std::ptr::eq(slot.as_ptr(), self)) {
                table.remove(&self.session);
            }
        }
    }
}

/// A handle to a machine's store: cheap to clone, usable from any thread.
#[derive(Clone)]
pub struct Store {
    tx: mpsc::Sender<Msg>,
    inbox_q: InboxQueue,
    queue: Arc<Queue>,
    id: Arc<str>,
    outbox_drains: Arc<DrainTable>,
    meter: Arc<Meter>,
    watchers: Watchers,
    /// Sessions that ended at or after this (unix ms) keep their records ([`Store::hold_prune`]).
    hold: Arc<AtomicI64>,
    /// The reader thread beside the writer, where the engine has a reader ([`Store::read`]).
    reads: Option<Arc<ReaderRoute>>,
}

impl Store {
    /// The store, its writer thread started on `engine`, looking after its file as `upkeep` says.
    pub fn start(engine: Box<dyn Engine>, upkeep: Upkeep) -> anyhow::Result<Self> {
        let (tx, rx) = mpsc::channel::<Msg>();
        let inbox_q: InboxQueue = Arc::new(parking_lot::Mutex::new(InboxState { queue: std::collections::VecDeque::new(), stopped: false }));
        let id: Arc<str> = engine.id().into();
        let watchers: Watchers = Arc::default();
        let meter: Arc<Meter> = Arc::default();
        let hold = Arc::new(AtomicI64::new(i64::MAX));
        let queue: Arc<Queue> = Arc::default();
        let reads = match engine.reader() {
            Some(reader) => {
                let (rtx, rrx) = mpsc::channel::<ReadMsg>();
                std::thread::Builder::new().name("kiln-convo-read".into()).spawn(move || read_on(reader, &rrx))?;
                Some(Arc::new(ReaderRoute { tx: rtx, accepting: parking_lot::Mutex::new(true) }))
            }
            None => None,
        };
        let (iq, w, m, h, q, r) = (Arc::clone(&inbox_q), watchers.clone(), meter.clone(), Arc::clone(&hold), Arc::clone(&queue), reads.clone());
        std::thread::Builder::new().name("kiln-convo".into()).spawn(move || writer(engine, &rx, &iq, &w, upkeep, &m, &h, &q, r.as_deref()))?;
        Ok(Self { tx, inbox_q, queue, id, outbox_drains: Arc::default(), meter, watchers, hold, reads })
    }

    /// Keeps the records of sessions that ended at or after `ended_ms` (unix ms), however long
    /// ago, whatever `keep_closed` says: those the server's archive of transcripts hasn't taken yet
    /// (`crate::harness::archive`). `i64::MAX` holds nothing back; moved later, the writer lets go
    /// at once of what it now may.
    pub fn hold_prune(&self, ended_ms: i64) {
        self.hold.store(ended_ms, Ordering::Release);
    }

    /// Where [`Store::hold_prune`] holds it: None, nothing held back.
    pub fn held(&self) -> Option<i64> {
        Some(self.hold.load(Ordering::Acquire)).filter(|h| *h != i64::MAX)
    }

    /// Let go of the store's file for another process to open it (the new build taking over from
    /// this runner, `crate::bluegreen`): what was sent before is committed, the log emptied into the
    /// file, and the file closed. Whatever is asked of it after fails, and rows put after go.
    /// Blocking, as long as its disk takes: the answer is the writer's, once it has closed the files
    /// (a writer that stopped has closed them too). It waited `READ_WAIT` at most, as a read does,
    /// and a disk that stalled the sync longer had a handover leave the store out as one that
    /// couldn't be let go of while it was still letting go: the new build opened a fresh store, and
    /// this one stayed behind.
    pub fn close(&self) -> anyhow::Result<()> {
        let (rtx, rrx) = mpsc::channel();
        self.tx.send(Msg::Close(rtx)).map_err(|_| anyhow::anyhow!("the conversation store has stopped"))?;
        rrx.recv().unwrap_or_else(|_| Err(anyhow::anyhow!("the conversation store stopped before it said it let go of its file")))
    }

    pub fn enable_inbox_for(&self, owner: &str) -> anyhow::Result<()> {
        let owner = owner.to_owned();
        self.durable(move |e| e.enable_inbox_for(&owner))
    }

    pub fn enable_inbox_replication(&self) -> anyhow::Result<()> {
        self.durable(|e| e.enable_inbox_replication())
    }

    /// The originating recorder journals its rows in the same commit as its durable file marks.
    pub fn record_authored(&self, session: &str, epoch: u64, rows: Vec<Row>) -> anyhow::Result<()> {
        self.journal_rows(session, Some(epoch), rows, true)
    }

    pub fn journal_raft_rows(&self, session: &str, epoch: u64, rows: Vec<Row>) -> anyhow::Result<()> {
        self.journal_rows(session, Some(epoch), rows, false)
    }

    fn journal_rows(&self, session: &str, epoch: Option<u64>, rows: Vec<Row>, record: bool) -> anyhow::Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let id = session.to_owned();
        let bytes = rows
            .iter()
            .fold(0u64, |total, row| total.saturating_add(u64::try_from(row.bytes()).unwrap_or(u64::MAX)));
        let queue = Arc::clone(&self.queue);
        self.durable(move |e| {
            e.journal_raft_rows(&id, epoch, &rows, record)?;
            queue.outbox.committed(std::iter::once(id));
            Ok(())
        })?;
        self.queue.written.fetch_add(bytes.max(1), Ordering::Relaxed);
        self.queue.room.notify();
        notify(&self.watchers);
        Ok(())
    }

    pub fn watch_outbox(&self) -> Arc<crate::rt::Notify> {
        Arc::clone(&self.queue.outbox.ready)
    }

    pub fn take_changed_outbox(&self) -> std::collections::HashSet<String> {
        std::mem::take(&mut *self.queue.outbox.ids.lock())
    }

    pub fn pending_inbox_sessions(&self) -> anyhow::Result<Vec<String>> {
        self.run(|e| e.pending_inbox_sessions())
    }

    fn drain_lane(&self, session: &str) -> Arc<DrainLane> {
        let mut table = self.outbox_drains.lock();
        if let Some(lane) = table.get(session).and_then(std::sync::Weak::upgrade) { return lane; }
        let lane = Arc::new(DrainLane { session: session.to_owned(), table: Arc::downgrade(&self.outbox_drains), gate: crate::turn::Gate::one() });
        table.insert(session.to_owned(), Arc::downgrade(&lane));
        lane
    }

    /// Wait for earlier receipts for this session before occupying a quorum worker.
    /// The admitted job keeps its turn through cancellation and the final empty-tip barrier.
    pub(crate) async fn with_outbox_drain<T: Send + 'static>(&self, session: &str, job: impl FnOnce() -> anyhow::Result<T> + Send + 'static) -> anyhow::Result<T> {
        let turn = crate::turn::OwnedTurn::take(self.drain_lane(session)).await;
        crate::rt::blocking_in(crate::rt::SHARE_SESSION, move || { let _turn = turn; job() }).await?
    }

    #[cfg(test)]
    pub(crate) fn replicate_inbox(&self, session: &str, epoch: u64, submit: impl FnMut(Vec<Row>) -> anyhow::Result<()>) -> anyhow::Result<()> {
        let lane = self.drain_lane(session);
        let _turn = futures::executor::block_on(lane.gate.turn());
        self.replicate_inbox_held(session, epoch, submit)
    }

    /// Send the durable local prefix that existed on entry, coalescing consecutive whole
    /// transactions up to one unchunked Raft entry budget (`sync::group::MESSAGE / 3`) so a busy
    /// streaming turn never stalls receipts behind hundreds of serial `F_FULLFSYNC` round-trips.
    /// The writer is free during replication and a failed send leaves the original bytes on disk.
    pub(crate) fn replicate_inbox_held(&self, session: &str, epoch: u64, mut submit: impl FnMut(Vec<Row>) -> anyhow::Result<()>) -> anyhow::Result<()> {
        const OUTBOX_BATCH_BYTES: usize = crate::sync::group::MESSAGE / 3;
        let id = session.to_owned();
        let Some(tip) = self.run(move |e| e.inbox_outbox_tip(&id, epoch))? else { return Ok(()) };
        loop {
            let id = session.to_owned();
            let Some((rev, rows)) = self.run(move |e| e.next_inbox_batch(&id, epoch, tip, OUTBOX_BATCH_BYTES))? else { return Ok(()) };
            submit(rows)?;
            let id = session.to_owned();
            self.durable(move |e| e.confirm_inbox_through(&id, rev))?;
        }
    }

    pub(crate) fn has_legacy_name_catalog(&self)->anyhow::Result<bool> { self.read(|r|r.has_legacy_name_catalog()) }

    pub(crate) fn historical_names(&self) -> anyhow::Result<std::collections::BTreeSet<String>> {
        self.sync()?;
        self.read(|r| r.historical_names())
    }

    pub fn founding_rows(&self, session: &str, epoch: u64, owner: &str) -> anyhow::Result<Vec<Row>> {
        self.sync()?;
        let (session, owner) = (session.to_owned(), owner.to_owned());
        self.read(move |r| r.founding_rows(&session, epoch, &owner))
    }

    pub(crate) fn confirm_local_owner_fence(&self, session: &str, epoch: u64) -> anyhow::Result<()> {
        let id = session.to_owned();
        // Reconfirming a fence must not wake its own retry loop if a later, independent
        // host-file write is still failing.
        if !self.durable(move |e| e.confirm_local_owner_fence(&id, epoch))? { return Ok(()); }
        self.queue.written.fetch_add(
            u64::try_from(session.len())
                .unwrap_or(u64::MAX)
                .saturating_add(size_of::<u64>() as u64),
            Ordering::Relaxed,
        );
        self.queue.room.notify();
        notify(&self.watchers);
        Ok(())
    }

    pub fn raft_projection_origin(&self, session: &str) -> anyhow::Result<Option<[u8;32]>> {
        let id = session.to_owned();
        self.run(move |e| e.raft_projection_origin(&id))
    }

    /// Includes provisional and interrupted projections. A missing in-memory group cannot
    /// demote a session previously handled by Raft to unreplicated, local execution.
    pub(crate) fn has_raft_projection(&self, session: &str) -> anyhow::Result<bool> {
        let id = session.to_owned();
        self.run(move |e| e.has_raft_projection(&id))
    }

    pub fn raft_projection_frontier(&self, session: &str) -> anyhow::Result<Option<(u64, u64)>> {
        let id = session.to_owned();
        self.run(move |e| e.raft_projection_frontier(&id))
    }

    pub fn raft_projection_complete(&self, session: &str) -> anyhow::Result<bool> {
        let id = session.to_owned();
        self.run(move |e| e.raft_projection_complete(&id))
    }

    pub fn begin_raft_projection(&self, session: &str, previous_index: u64) -> anyhow::Result<()> {
        let id = session.to_owned();
        self.durable(move |e| e.begin_raft_projection(&id, previous_index))
    }

    pub fn apply_raft_rows(&self, session: &str, index: u64, term: u64, rows: Vec<Row>) -> anyhow::Result<()> {
        self.write_raft_rows(session, index, term, rows, ProjectionWrite::Apply, None)
    }

    pub fn apply_raft_claim_rows(&self, session: &str, index: u64, term: u64, new_epoch: u64, rows: Vec<Row>) -> anyhow::Result<()> {
        self.write_raft_rows(session, index, term, rows, ProjectionWrite::Apply, Some(new_epoch))
    }

    pub fn install_raft_rows(&self, session: &str, index: u64, term: u64, rows: Vec<Row>, epoch: u64) -> anyhow::Result<()> {
        self.write_raft_rows(session, index, term, rows, ProjectionWrite::Install, Some(epoch))
    }

    /// Replace a wrongly paired store from validated complete WAL history or a verified image.
    pub fn recover_raft_rows(&self,session:&str,index:u64,term:u64,rows:Vec<Row>,epoch:u64) -> anyhow::Result<()> {
        self.write_raft_rows(session,index,term,rows,ProjectionWrite::Recover,Some(epoch))
    }

    /// CP-T3.2. Install the projection and the identity of its founding operation in one
    /// database transaction. A restored snapshot from another founder can share its term and index.
    #[allow(clippy::too_many_arguments)]
    pub fn replace_raft_rows_with_origin(&self, session:&str, index:u64, term:u64, rows:Vec<Row>, epoch:u64, origin:Option<[u8;32]>, recover:bool) -> anyhow::Result<()> {
        let mode = match origin {
            Some(origin) => ProjectionWrite::Certified { origin, recover },
            None if recover => ProjectionWrite::Recover,
            None => ProjectionWrite::Install,
        };
        self.write_raft_rows(session, index, term, rows, mode, Some(epoch))
    }

    fn write_raft_rows(&self, session: &str, index: u64, term: u64, rows: Vec<Row>, mode: ProjectionWrite, new_epoch: Option<u64>) -> anyhow::Result<()> {
        let id = session.to_owned();
        let bytes = rows.iter().fold(0u64, |total, row| total.saturating_add(u64::try_from(row.bytes()).unwrap_or(u64::MAX)));
        self.durable(move |e| e.write_raft_rows(&id, index, term, &rows, mode, new_epoch))?;
        self.queue.written.fetch_add(bytes.max(1), Ordering::Relaxed);
        self.queue.room.notify();
        notify(&self.watchers);
        Ok(())
    }

    pub fn raft_snapshot_rows(&self, session: &str, at: u64) -> anyhow::Result<Vec<Row>> {
        let id = session.to_owned();
        self.read(move |r| r.raft_snapshot_rows(&id, at))
    }

    /// Returns once the reader owns a SQLite view at this point. Later commits may proceed
    /// while it walks/decodes the cells. A sustained event stream therefore cannot starve capture.
    pub fn pin_raft_snapshot(&self, session: &str, at: u64) -> anyhow::Result<mpsc::Receiver<anyhow::Result<Vec<Row>>>> {
        let id = session.to_owned();
        let (ready, pinned) = mpsc::channel();
        let (reply, rows) = mpsc::channel();
        self.send_read(Box::new(move |reader| {
            let mut signal = Some(ready);
            let result = reader.pinned_raft_rows(&id, at, &mut || {
                if let Some(ready) = signal.take() { let _ = ready.send(Ok(())); }
            });
            if let Some(ready) = signal {
                let why = result.as_ref().err().map_or_else(|| "reader did not pin the Raft view".to_string(), |e|format!("{e:#}"));
                let _ = ready.send(Err(anyhow::anyhow!(why)));
            }
            let _ = reply.send(result);
        }))?;
        pinned.recv_timeout(READ_WAIT).map_err(|e| anyhow::anyhow!("reading Raft snapshot point: {e}"))??;
        Ok(rows)
    }

    /// Who this store is to its peers.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// What the store has done since kiln started, and its file as the writer last saw it. Never
    /// waits for the writer.
    pub fn report(&self) -> StoreReport {
        self.meter.report(&self.id)
    }

    /// A wait for the writer's next commit, begun now: what its report says moves only then, so the
    /// runner says it as it does (goal 9: it was every few seconds).
    pub fn committed(&self) -> crate::rt::Listen<'_> {
        self.queue.room.listen()
    }

    /// What `update` of `session` makes, to be committed with the next batch.
    pub fn send(&self, session: &str, update: &Update) {
        self.put(rows::of(session, update, crate::util::now_ms()));
    }

    /// Rows to be committed, with whatever else waits, as soon as the writer is free. Never blocks and never drops
    /// them: whoever sends waits for room after ([`Store::room_within`]: a store holding more than its senders let
    /// wait holds them back, not their rows). Lost only when the writer has stopped (counted, said).
    pub fn put(&self, rows: Vec<Row>) {
        if rows.is_empty() {
            return;
        }
        let bytes = rows.iter().map(Row::bytes).sum();
        self.queue.took(bytes);
        if self.tx.send(Msg::Rows(rows, bytes)).is_err() {
            self.queue.let_go(bytes, false);
            let n = self.meter.dropped();
            if (n - 1).is_power_of_two() {
                tracing::warn!(dropped = n, "conversation store: its writer has stopped; updates were dropped");
            }
        }
    }

    /// Rows to be committed, waiting up to `READ_WAIT` for THIS exact batch's commit receipt
    /// (never satisfied prematurely by a concurrent producer's larger batch). Returns `true` iff
    /// SQLite actually committed this batch. Blocking: for a thread of its own.
    pub fn put_wait(&self, rows: Vec<Row>) -> bool {
        if rows.is_empty() {
            return true;
        }
        let bytes = rows.iter().map(Row::bytes).sum();
        self.queue.took(bytes);
        let (ack_tx, ack_rx) = mpsc::channel();
        if self.tx.send(Msg::RowsAck(rows, bytes, ack_tx)).is_err() {
            self.queue.let_go(bytes, false);
            return false;
        }
        ack_rx.recv_timeout(READ_WAIT).unwrap_or(false)
    }

    /// Number of writer batches that failed to commit to SQLite since this store opened.
    /// Checked by Raft checkpoints so a lost SQLite batch can never advance `durable`.
    pub fn failed_commits(&self) -> u64 {
        self.queue.failed.load(Ordering::Acquire)
    }

    /// Ascending `(seq, rowid)` keyset page of all events for `session` with `seq <= max_seq`
    /// past `after`, read on the writer so duplicate `seq` ties at page boundaries are never omitted.
    pub fn events_snapshot_page(&self, session: &str, max_seq: u64, after: Option<(u64, i64)>, limit: usize) -> anyhow::Result<Vec<(EventRow, i64)>> {
        let s = session.to_owned();
        self.run(move |e| e.events_snapshot_page(&s, max_seq, after, limit))
    }

    /// Return every inbox row for `session` including delete tombstones (`value = None`) so Raft
    /// replication deletes completed pending entries on followers as well as inserting live rows.
    pub fn inbox_session_all(&self, session: &str) -> anyhow::Result<Vec<(String, Vec<u8>, Option<Vec<u8>>)>> {
        let s = session.to_owned();
        self.run(move |e| e.inbox_session_all(&s))
    }

    /// Atomically wipe all prior events/records/inbox rows of `session` and apply `rows` in one
    /// SQLite transaction, returning an explicit error if the commit fails.
    pub fn replace_session_snapshot(&self, session: &str, rows: Vec<Row>) -> anyhow::Result<()> {
        let s = session.to_owned();
        let watchers = self.watchers.clone();
        self.run(move |e| {
            e.replace_session_snapshot(&s, &rows)?;
            notify(&watchers);
            Ok(())
        })
    }

    /// Waits while anything waits for the writer ([`Queue`]): whoever sent rows waits here after, so a burst waits
    /// for the writer rather than growing without bound or being dropped. A task's wait (the thread goes on with
    /// others).
    pub async fn room(&self) {
        self.room_within(0).await;
    }

    /// [`Store::room`] for a sender whose updates' rows may wait as long as `most` bytes of them: what would wait
    /// for room in its own queues otherwise. Goal 10, plan 01a1a87b2dae step 5: a sessions' owner waited for room
    /// (the bound then, what the writer committed in 50 ms) between its turns, so a disk that stalled the writer
    /// stalled every frame and attach of every session it owned (g9p7: an update's wait for its owner 839 ms at
    /// p99.9 in one round). Its rows now wait here instead, as long as the updates would have waited for it in its
    /// inbox, and what hands it updates waits past that: none of them dropped, each session's in order (they come
    /// from its one owner), and as much held as before.
    pub async fn room_within(&self, most: usize) {
        self.queue.within.fetch_max(most, Ordering::Relaxed);
        while !self.queue.has_room_within(most) {
            let listener = self.queue.room.listen();
            if self.queue.has_room_within(most) {
                return;
            }
            listener.await;
        }
    }

    /// What waits for the writer, in bytes, and its bound.
    pub fn queue(&self) -> &Queue {
        &self.queue
    }

    /// Told of each commit (and of rows let go of, the writer gone): a thread of its own waits on what's returned for
    /// the store to take more in (`crate::convo::record`'s recorder, consts-audit B3).
    pub fn commits(&self) -> crate::rt::Listen<'_> {
        self.queue.room.listen()
    }

    /// Queue one ordered engine operation behind the writer's earlier commits.
    fn request<T: Send + 'static>(&self, f: impl FnOnce(&mut dyn Engine) -> anyhow::Result<T> + Send + 'static) -> anyhow::Result<mpsc::Receiver<anyhow::Result<T>>> {
        let (reply, done) = mpsc::channel();
        self.tx.send(Msg::Run(Box::new(move |engine| { let _ = reply.send(f(engine)); })))
            .map_err(|_| anyhow::anyhow!("the conversation store has stopped"))?;
        Ok(done)
    }

    /// A durable mutation must report the writer's actual outcome. Timing out while it remains
    /// queued allows the caller to restart, rewind its native cursor, or replay a stale journal.
    fn durable<T: Send + 'static>(&self, f: impl FnOnce(&mut dyn Engine) -> anyhow::Result<T> + Send + 'static) -> anyhow::Result<T> {
        let asked = Instant::now();
        let result = self.request(f)?.recv().map_err(|_| anyhow::anyhow!("the conversation store stopped before committing"))?;
        self.meter.waited(asked.elapsed());
        result
    }

    /// Run `f` on the engine once what was sent before is committed. Blocking, for `READ_WAIT` at most.
    fn run<T: Send + 'static>(&self, f: impl FnOnce(&mut dyn Engine) -> anyhow::Result<T> + Send + 'static) -> anyhow::Result<T> {
        let asked = Instant::now();
        match self.request(f)?.recv_timeout(READ_WAIT) {
            Ok(answer) => {
                self.meter.waited(asked.elapsed());
                answer
            }
            Err(_) => {
                self.meter.timed_out();
                Err(anyhow::anyhow!("the conversation store didn't answer in time"))
            }
        }
    }

    /// Enqueues a priority inbox operation ahead of bulk `Msg::Rows`, waking the writer if idle.
    fn push_inbox(&self, op: InboxOp) -> anyhow::Result<()> {
        let wake = {
            let mut st = self.inbox_q.lock();
            if st.stopped {
                anyhow::bail!("the conversation store has stopped");
            }
            let was_empty = st.queue.is_empty();
            st.queue.push_back(op);
            was_empty
        };
        if wake {
            let _ = self.tx.send(Msg::InboxWake);
        }
        Ok(())
    }

    async fn inbox_run_async<T: Send + 'static>(&self, f: impl FnOnce(&mut dyn Engine) -> anyhow::Result<T> + Send + 'static) -> anyhow::Result<T> {
        let (rtx, rrx) = futures::channel::oneshot::channel();
        self.push_inbox(InboxOp::Run(Box::new(move |e| {
            let _ = rtx.send(f(e));
        })))?;
        match crate::rt::timeout(INBOX_WAIT, rrx).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => Err(anyhow::anyhow!("the conversation store has stopped")),
            Err(_) => {
                self.meter.timed_out();
                Err(anyhow::anyhow!("the conversation store didn't answer in time"))
            }
        }
    }

    /// A row of a session's inbox and journal ([`Engine::inbox_get`]), read on the writer: what the inbox reads to
    /// decide a commit must be every commit before it (`Consistency::Linearizable`), which a reader beside the writer
    /// may not have seen yet. Runs on the priority inbox queue so heavy row bursts cannot starve message intake.
    pub async fn inbox_get(&self, family: String, key: Vec<u8>) -> anyhow::Result<Option<(Vec<u8>, u64)>> {
        self.inbox_run_async(move |e| e.inbox_get(&family, &key)).await
    }

    /// A family's inbox rows in key order ([`Engine::inbox_scan`]), read on the writer as [`Store::inbox_get`] is.
    pub async fn inbox_scan(&self, family: String, prefix: Vec<u8>, after: Option<Vec<u8>>, limit: usize) -> anyhow::Result<InboxPage> {
        self.inbox_run_async(move |e| e.inbox_scan(&family, &prefix, after.as_deref(), limit)).await
    }

    /// `tx` committed to the inbox on the writer, after what was sent before it ([`Engine::inbox_commit`]), synced past
    /// the drive's cache before it's answered; `owner` (what the commit's bytes are charged to) let go of once the
    /// writer is done with it. Its feed is told.
    pub async fn inbox_commit(&self, tx: kiln_seams::records::Tx, sessions: Vec<String>, owner: Option<Box<dyn Send + Sync>>) -> anyhow::Result<Result<u64, kiln_seams::records::Refusal>> {
        let (reply, answer) = futures::channel::oneshot::channel();
        self.push_inbox(InboxOp::Commit(Box::new(InboxJob { tx, sessions, owner, reply })))?;
        match crate::rt::timeout(INBOX_WAIT, answer).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => Err(anyhow::anyhow!("the conversation store has stopped")),
            Err(_) => {
                self.meter.timed_out();
                Err(anyhow::anyhow!("the conversation store didn't answer in time"))
            }
        }
    }

    /// Every row of `family` of the inbox whose key starts with `prefix` (a session's: `<session>/`), in key order, read
    /// on the writer. Blocking: for what's made off the runtime's shards (a resumed session's package).
    pub fn inbox_rows(&self, family: &str, prefix: Vec<u8>) -> anyhow::Result<Vec<(Vec<u8>, Vec<u8>, u64)>> {
        let family = family.to_owned();
        self.run(move |e| {
            let mut out = Vec::new();
            let mut after: Option<Vec<u8>> = None;
            loop {
                let (rows, more) = e.inbox_scan(&family, &prefix, after.as_deref(), kiln_seams::records::SCAN_MAX)?;
                after = rows.last().map(|(key, ..)| key.clone());
                out.extend(rows);
                if !more || after.is_none() {
                    return Ok(out);
                }
            }
        })
    }

    /// The store's numbers go on from past `rev` at least ([`Engine::inbox_floor`]).
    pub async fn inbox_floor(&self, rev: u64) -> anyhow::Result<()> {
        self.inbox_run_async(move |e| e.inbox_floor(rev)).await
    }

    fn send_read(&self, job: ReadJob) -> anyhow::Result<()> {
        let back = match &self.reads {
            Some(reads) => reads.send(ReadMsg::Run(job)).err().map(|mpsc::SendError(msg)| msg),
            None => Some(ReadMsg::Run(job)),
        };
        if let Some(ReadMsg::Run(job)) = back {
            self.tx
                .send(Msg::Run(Box::new(move |e| job(&mut OnWriter(e)))))
                .map_err(|_| anyhow::anyhow!("the conversation store has stopped"))?;
        }
        Ok(())
    }

    /// Run `f` on the reader beside the writer, at the last commit ([`Read`]): never behind what was sent before it,
    /// for what asks for what's committed (an older page; plan 01a1cc09, step 2). A store with no reader
    /// (or whose reader stopped) runs it on the writer, after what was sent. Blocking, for `READ_WAIT` at most.
    fn read<T: Send + 'static>(&self, f: impl FnOnce(&mut dyn Read) -> anyhow::Result<T> + Send + 'static) -> anyhow::Result<T> {
        let (rtx, rrx) = mpsc::channel();
        let asked = Instant::now();
        let job: ReadJob = Box::new(move |r| {
            let _ = rtx.send(f(r));
        });
        self.send_read(job)?;
        match rrx.recv_timeout(READ_WAIT) {
            Ok(answer) => {
                self.meter.waited(asked.elapsed());
                answer
            }
            Err(_) => {
                self.meter.timed_out();
                Err(anyhow::anyhow!("the conversation store didn't answer in time"))
            }
        }
    }

    /// A session's events before event number `before`, as committed: read beside the writer ([`Store::read`]), never
    /// behind the writes sent before it, for an older page of a conversation. Blocking.
    pub fn events_committed(&self, session: &str, before: Option<u64>, limit: usize) -> anyhow::Result<Vec<EventRow>> {
        let s = session.to_owned();
        self.read(move |r| r.events(&s, before, limit))
    }

    /// A subagent's thread as committed: a session's newest `limit` events under call `parent`
    /// before event number `before` (all of them: none), oldest first, by an index of their own
    /// (`events_by_parent`), whatever else the session holds. Read beside the writer. Blocking.
    pub fn thread_committed(&self, session: &str, parent: &str, before: Option<u64>, limit: usize) -> anyhow::Result<Vec<EventRow>> {
        let (s, p) = (session.to_owned(), parent.to_owned());
        self.read(move |r| r.thread(&s, &p, before, limit))
    }

    /// [`Store::unended`], read beside the writer at the last commit ([`Store::read`]): never behind the
    /// writes queued before it (a starting server's runners' feeds). Blocking, for `READ_WAIT` at most.
    pub fn unended_committed(&self, since: i64) -> anyhow::Result<Vec<Unended>> {
        self.read(move |r| r.unended(since))
    }

    /// [`Store::ended`], read beside the writer at the last commit (a starting server's archive adopts what
    /// closed before it, 2026-11-13 07:14:33Z: behind the runners' feeds, it timed out). Blocking.
    pub fn ended_committed(&self, after: Option<(i64, String)>, limit: usize) -> anyhow::Result<Vec<(String, i64)>> {
        let (at, id) = after.unwrap_or((i64::MIN, String::new()));
        let limit = limit.min(ENDED_MAX);
        self.read(move |r| r.ended((at, &id), limit))
    }

    /// [`Read::restorable`], beside the writer at the last commit: what `Registry::restore_held` lists a session
    /// with. Blocking, for `READ_WAIT` at most.
    pub fn restorable_committed(&self, session: &str, last: usize) -> anyhow::Result<Option<Kept>> {
        let s = session.to_owned();
        self.read(move |r| r.restorable(&s, last))
    }

    /// [`Store::kept`], read beside the writer at the last commit. Blocking, for `READ_WAIT` at most.
    pub fn kept_committed(&self, session: &str, last: usize) -> anyhow::Result<Option<Kept>> {
        let s = session.to_owned();
        self.read(move |r| r.kept(&s, last))
    }

    /// Bugbash #15: whether `id` is durably tombstoned as closed, read on the writer (linearized
    /// behind all queued writes). Blocking.
    pub fn is_closed(&self, id: &str) -> anyhow::Result<bool> {
        let s = id.to_owned();
        self.run(move |e| e.is_closed(&s))
    }

    /// Bugbash #15: whether `id` is durably tombstoned as closed, read beside the writer at the
    /// last commit. Blocking, for `READ_WAIT` at most.
    pub fn is_closed_committed(&self, id: &str) -> anyhow::Result<bool> {
        let s = id.to_owned();
        self.read(move |r| r.is_closed(&s))
    }

    /// [`Store::marks`], read beside the writer at the last commit. Blocking.
    pub fn marks_committed(&self, session: &str) -> anyhow::Result<Vec<Mark>> {
        let s = session.to_owned();
        self.read(move |r| r.marks(&s))
    }

    /// [`Store::record`], read beside the writer at the last commit. Blocking.
    pub fn record_committed(&self, session: &str, source: &str, from: u64, limit: usize) -> anyhow::Result<Vec<(u64, String)>> {
        let (s, src) = (session.to_owned(), source.to_owned());
        self.read(move |r| r.record(&s, &src, from, limit))
    }

    /// [`Store::search`], read beside the writer on `TursoRead` so full-text scans over 100k+
    /// events never stall the conversation writer or inbox commits. Blocking.
    pub fn search_committed(&self, q: Query) -> anyhow::Result<Vec<EventRow>> {
        let limit = q.limit.unwrap_or(100).min(SEARCH_MAX);
        let (q, until) = (Arc::new(q), Instant::now() + SEARCH_WAIT);
        let (mut found, mut from, mut rows) = (Vec::new(), None, SEARCH_SLICE_FIRST);
        while found.len() < limit {
            let (q, want) = (q.clone(), limit - found.len());
            let (more, next, took) = self.read(move |r| {
                let began = Instant::now();
                let (more, next) = r.search_some(&q, from, rows, want)?;
                Ok((more, next, began.elapsed()))
            })?;
            found.extend(more);
            rows = if took > SEARCH_SLICE_TIME {
                (rows / 2).max(SEARCH_SLICE_MIN)
            } else if took < SEARCH_SLICE_TIME / 2 {
                (rows * 2).min(SEARCH_SLICE)
            } else {
                rows
            };
            match next {
                Some(next) if Instant::now() < until => from = Some(next),
                _ => break,
            }
        }
        Ok(found)
    }

    /// What is kept of `session`, with at most its last `last` events. Blocking.
    pub fn kept(&self, session: &str, last: usize) -> anyhow::Result<Option<Kept>> {
        let s = session.to_owned();
        self.run(move |e| e.kept(&s, last))
    }

    /// The initial viewer window and the change-feed position at the same writer boundary.
    pub(crate) fn viewer_snapshot(&self, session: &str, last: usize) -> anyhow::Result<(u64, String, Option<Kept>)> {
        let (session, store) = (session.to_owned(), self.id().to_owned());
        self.run(move |engine| {
            let (epoch, reset) = engine.viewer_generation(&session)?;
            Ok((engine.top(), format!("{store}.{epoch}.{reset}.{session}"), engine.kept(&session, last)?))
        })
    }

    pub(crate) fn viewer_page(&self, session: String, cursor: String, before: u64, limit: usize) -> anyhow::Result<Option<(u64, Vec<EventRow>)>> {
        let store = self.id().to_owned();
        self.run(move |engine| {
            let (epoch, reset) = engine.viewer_generation(&session)?;
            if cursor != format!("{store}.{epoch}.{reset}.{session}") { return Ok(None); }
            Ok(Some((engine.top(), engine.events(&session, Some(before), limit)?)))
        })
    }

    pub(crate) fn viewer_changes(&self, session: &str, from: u64, max_bytes: usize) -> anyhow::Result<Changes> {
        let id = session.to_owned();
        self.run(move |engine| engine.viewer_changes(&id, from, max_bytes))
    }

    /// A session's events before event number `before`. Blocking.
    pub fn events(&self, session: &str, before: Option<u64>, limit: usize) -> anyhow::Result<Vec<EventRow>> {
        let s = session.to_owned();
        self.run(move |e| e.events(&s, before, limit))
    }

    /// Events matching `q`, newest first, looked for a slice at a time: each slice is a job of its
    /// own, so a search that looks at every event (for a word that is rare, or in none) holds the
    /// store a slice at a time, never for all of it. Past `SEARCH_WAIT`, the newest matches it
    /// found. Blocking.
    pub fn search(&self, q: Query) -> anyhow::Result<Vec<EventRow>> {
        let limit = q.limit.unwrap_or(100).min(SEARCH_MAX);
        let (q, until) = (Arc::new(q), Instant::now() + SEARCH_WAIT);
        let (mut found, mut from, mut rows) = (Vec::new(), None, SEARCH_SLICE_FIRST);
        while found.len() < limit {
            let (q, want) = (q.clone(), limit - found.len());
            // On the writer, after what was sent before it: a search finds what was just said (a reader beside the writer
            // reads only what's committed; plan 01a1cc09, step 2).
            let (more, next, took) = self.run(move |e| {
                let began = Instant::now();
                let (more, next) = e.search_some(&q, from, rows, want)?;
                Ok((more, next, began.elapsed()))
            })?;
            found.extend(more);
            rows = if took > SEARCH_SLICE_TIME {
                (rows / 2).max(SEARCH_SLICE_MIN)
            } else if took < SEARCH_SLICE_TIME / 2 {
                (rows * 2).min(SEARCH_SLICE)
            } else {
                rows
            };
            match next {
                Some(next) if Instant::now() < until => from = Some(next),
                _ => break,
            }
        }
        Ok(found)
    }

    /// The rows written after number `from`, about `max_bytes` of them, record lines as text.
    /// Blocking.
    pub fn changes(&self, from: u64, max_bytes: usize) -> anyhow::Result<Changes> {
        self.changes_as(from, max_bytes, false, true)
    }

    /// [`Store::changes`], record lines as they are kept when `kept` ([`Engine::changes`]).
    /// Blocking.
    pub fn changes_as(&self, from: u64, max_bytes: usize, kept: bool, inbox: bool) -> anyhow::Result<Changes> {
        self.run(move |e| e.changes(from, max_bytes, kept, inbox))
    }

    /// Take a batch of `peer`'s feed (it follows `from`; `machine` as for [`Engine::take`]).
    /// Blocking.
    pub fn take(&self, peer: &str, machine: Option<&str>, from: u64, batch: Changes) -> anyhow::Result<Took> {
        let (p, m) = (peer.to_owned(), machine.map(str::to_owned));
        let (w, q) = (self.watchers.clone(), Arc::clone(&self.queue));
        self.run(move |e| {
            let took = e.take(&p, m.as_deref(), from, &batch)?;
            if took.applied > 0 {
                q.taken.fetch_add(batch_bytes(&batch), Ordering::Relaxed);
                notify(&w);
            }
            Ok(took)
        })
    }

    /// Take a batch of a mirror's copy of this store ([`Engine::take_copy`]). Blocking.
    pub fn take_copy(&self, peer: &str, from: u64, batch: Changes) -> anyhow::Result<Took> {
        let p = peer.to_owned();
        let (w, q) = (self.watchers.clone(), Arc::clone(&self.queue));
        self.run(move |e| {
            let took = e.take_copy(&p, from, &batch)?;
            if took.applied > 0 {
                q.taken.fetch_add(batch_bytes(&batch), Ordering::Relaxed);
                notify(&w);
            }
            Ok(took)
        })
    }

    /// Bytes of rows this store has committed since it opened (`Row::bytes`): those put ([`Store::put`]) and those of
    /// feeds' batches taken in. Read without asking its writer: past where it stood at a feed's last read that found
    /// nothing more, that feed has something to ship (goal 9, plan 01a1a87b2cec step 5; consts-audit R4).
    pub fn grown(&self) -> u64 {
        self.queue.written.load(Ordering::Relaxed).saturating_add(self.queue.taken.load(Ordering::Relaxed))
    }

    /// A copy has been taken whole: how many sessions it brought back. Blocking.
    pub fn end_copy(&self) -> anyhow::Result<usize> {
        self.run(|e| e.end_copy())
    }

    /// Whether the store holds no session at all. Blocking.
    pub fn is_empty(&self) -> anyhow::Result<bool> {
        self.run(|e| e.is_empty())
    }

    /// The last number the store gave a write. Blocking.
    pub fn top(&self) -> anyhow::Result<u64> {
        self.run(|e| Ok(e.top()))
    }

    /// Through where this store has `peer`'s feed. Blocking.
    pub fn peer(&self, peer: &str) -> anyhow::Result<u64> {
        let p = peer.to_owned();
        self.run(move |e| e.peer(&p))
    }

    /// Every peer whose feed this store took ([`Engine::peers`]). Blocking.
    pub fn peers(&self) -> anyhow::Result<Vec<(String, u64, i64)>> {
        self.run(|e| e.peers())
    }

    /// Each file of `session`'s record kept, with its last line. Blocking.
    pub fn marks(&self, session: &str) -> anyhow::Result<Vec<Mark>> {
        let s = session.to_owned();
        self.run(move |e| e.marks(&s))
    }

    /// Lines of `session`'s record from `source`, from line `from` on. Blocking.
    pub fn record(&self, session: &str, source: &str, from: u64, limit: usize) -> anyhow::Result<Vec<(u64, String)>> {
        let (s, src) = (session.to_owned(), source.to_owned());
        self.run(move |e| e.record(&s, &src, from, limit))
    }

    /// The sessions not ended, heard of since `since` (unix ms). Blocking.
    pub fn unended(&self, since: i64) -> anyhow::Result<Vec<Unended>> {
        self.run(move |e| e.unended(since))
    }

    /// The sessions that ended after `after` (the page before's last, `(closed_at, id)`; `None`:
    /// from the first), oldest first, a page of `limit`, at most [`ENDED_MAX`]: `(id, closed_at)`.
    /// Paged by close and id together, so sessions that closed in one millisecond each come once.
    /// Blocking.
    pub fn ended(&self, after: Option<(i64, String)>, limit: usize) -> anyhow::Result<Vec<(String, i64)>> {
        let (at, id) = after.unwrap_or((i64::MIN, String::new()));
        let limit = limit.min(ENDED_MAX);
        self.run(move |e| e.ended((at, &id), limit))
    }

    /// Wait until everything sent so far is committed. Blocking.
    pub fn sync(&self) -> anyhow::Result<()> {
        self.run(|_| Ok(()))
    }

    /// Told of each commit: what a feed at its store's tip waits on (`super::feed`). A commit while no one waits
    /// leaves one notification however many came ([`crate::rt::Notify`]), waking nothing, so a feed holding what
    /// came, which waits on its link and its hold alone, is woken by none of the commits meanwhile (goal 9, plan
    /// 01a1a87b2cec step 5: a task of the feed's took each commit's word through a channel of its own and passed it
    /// on, two tasks woken for every commit, 20 a second while its store takes writes).
    pub fn watch(&self) -> Arc<crate::rt::Notify> {
        let commits = Arc::new(crate::rt::Notify::new());
        self.watchers.lock().unwrap_or_else(PoisonError::into_inner).push(Arc::clone(&commits));
        commits
    }
}

/// The writer: a self-clocked group commit (consts-audit B3; Ada, 2026-11-06: no arbitrary constants). It commits what
/// was sent as soon as it has it; what's sent while a commit is under way waits in the channel and goes in the next, once
/// the last is durable, as one. An idle store commits each row at once; a busy one as much at a time as came during the
/// last commit, so its batches grow with its load and its disk's pace. A job commits what waits first, so it sees
/// everything sent before it. Rows waited up to `COMMIT_MS` (50 ms) for others to share their commit, or for
/// `COMMIT_ROWS` (2048) of them.
#[allow(clippy::too_many_arguments)]
fn writer(mut engine: Box<dyn Engine>, rx: &mpsc::Receiver<Msg>, inbox_q: &InboxQueue, watchers: &Watchers, upkeep: Upkeep, meter: &Meter, hold: &AtomicI64, queue: &Queue, reads: Option<&ReaderRoute>) {
    let keep_closed = upkeep.keep_closed;
    // The hold on letting records go as it last looked: one moved later lets more go, so it looks
    // again.
    let mut held = hold.load(Ordering::Acquire);
    let mut pending: Vec<Row> = Vec::new();
    let mut pending_acks: Vec<mpsc::Sender<bool>> = Vec::new();
    // The bytes `pending` holds, as the queue counted them.
    let mut pending_bytes = 0usize;
    // Lines kept before lines were compressed may be left: compressed while nothing else waits.
    let mut squeezing = true;
    // Looking after the file while nothing else waits, once compressing is done and then every
    // `LOOK_EVERY`: the records of sessions that ended longer than `keep_closed` ago go, then the
    // file is made compact if enough of it is free, a step at a time.
    let (mut looking, mut pruned, mut look_at) = (false, 0usize, Instant::now());
    let mut compacting: Option<Instant> = None;
    // When it last looked at its file for its telemetry, and counted its sessions.
    let (mut looked, mut counted): (Option<Instant>, Option<Instant>) = (None, None);
    let commit = |engine: &mut Box<dyn Engine>, pending: &mut Vec<Row>, pending_acks: &mut Vec<mpsc::Sender<bool>>, pending_bytes: &mut usize| {
        if pending.is_empty() {
            for tx in pending_acks.drain(..) {
                let _ = tx.send(true);
            }
            return;
        }
        let rows = rows::coalesce(std::mem::take(pending));
        // Retry transient I/O or lock hiccups up to 3 times before giving up so bursts never
        // silently drop conversation rows.
        let mut applied = engine.apply(&rows);
        for wait_ms in [10u64, 50, 150] {
            if applied.is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(wait_ms));
            applied = engine.apply(&rows);
        }
        #[cfg(test)]
        queue.committed_on.store(queue.woke.load(Ordering::Relaxed), Ordering::Relaxed);
        // Counted before anyone is told (as `crate::store`'s writer counts a group: a caller that reads the count once
        // told finds its own commit in it): then the senders' room theirs again, then its watchers.
        match &applied {
            Ok(()) => meter.committed(rows.len()),
            Err(e) => tracing::warn!(error = %format!("{e:#}"), rows = rows.len(), "conversation store: a batch couldn't be written"),
        }
        #[cfg(test)]
        queue.counted_when_told.store(meter.report("").commits, Ordering::Relaxed);
        let ok = applied.is_ok();
        queue.let_go(std::mem::take(pending_bytes), ok);
        for tx in pending_acks.drain(..) {
            let _ = tx.send(ok);
        }
        if ok {
            notify(watchers);
        }
    };
    // The inbox commits that came in this pass, as one transaction (one sync for all of them), each answered.
    let commit_inbox = |engine: &mut Box<dyn Engine>, jobs: &mut Vec<Box<InboxJob>>| {
        if jobs.is_empty() {
            return;
        }
        let taken = std::mem::take(jobs);
        let inbox_bytes: u64 = taken
            .iter()
            .flat_map(|j| j.tx.writes.iter())
            .map(|w| match w {
                kiln_seams::records::Write::Put { family, key, value } => (family.len() + key.len() + value.len()) as u64,
                kiln_seams::records::Write::Delete { family, key } => (family.len() + key.len()) as u64,
            })
            .sum();
        let done = {
            let batch: Vec<(&kiln_seams::records::Tx, &[String])> = taken.iter().map(|j| (&j.tx, j.sessions.as_slice())).collect();
            engine.inbox_commit_batch(&batch)
        };
        let wrote = matches!(&done, Ok(results) if results.iter().any(Result::is_ok));
        match done {
            Ok(results) => {
                for (job, result) in taken.into_iter().zip(results) {
                    let InboxJob { tx, owner, reply, sessions } = *job;
                    if result.is_ok() && !tx.writes.is_empty() {
                        queue.outbox.committed(sessions);
                    }
                    drop((tx, owner));
                    let _ = reply.send(Ok(result));
                }
            }
            Err(e) => {
                let why = format!("{e:#}");
                tracing::warn!(error = %why, commits = taken.len(), "conversation store: the sessions' inbox commits couldn't be written");
                for job in taken {
                    let InboxJob { tx, owner, reply, .. } = *job;
                    drop((tx, owner));
                    let _ = reply.send(Err(anyhow::anyhow!("{why}")));
                }
            }
        }
        if wrote {
            // Advance `queue.written` so `Store::grown()` reflects inbox-only commits and `Shipper`
            // replicates them immediately instead of skipping when no event rows accompanied them.
            queue.written.fetch_add(inbox_bytes.max(1), Ordering::Relaxed);
            queue.room.notify();
            notify(watchers);
        }
    };
    let mut intake = std::collections::VecDeque::new();
    let mut drain_inbox = |engine: &mut Box<dyn Engine>, inbox: &mut Vec<Box<InboxJob>>| {
        // Capture only the generation already waiting. Arrivals during this transaction wake the
        // next pass, giving a queued control or ordinary row batch a turn under continuous load.
        std::mem::swap(&mut intake, &mut inbox_q.lock().queue);
        for op in intake.drain(..) {
            match op {
                InboxOp::Commit(job) => inbox.push(job),
                InboxOp::Run(f) => {
                    commit_inbox(engine, inbox);
                    f(engine.as_mut());
                    meter.ran();
                }
            }
        }
        commit_inbox(engine, inbox);
    };
    let mut inbox: Vec<Box<InboxJob>> = Vec::new();
    const DRAIN_MSGS_MAX: usize = 64;
    const DRAIN_BYTES_MAX: usize = 256 << 10;
    loop {
        drain_inbox(&mut engine, &mut inbox);
        let idle = if squeezing || looking || compacting.is_some() { SQUEEZE_EVERY } else { look_at.saturating_duration_since(Instant::now()).max(SQUEEZE_EVERY).min(LOOK_FILE) };
        // Nothing waits here between commits (each takes all there is), so the writer waits on its channel: the first of
        // what's sent wakes it, and what's sent while it commits waits there, waking nothing (goal 9, plan 01a1a87b2cec
        // step 5: it was woken by every row sent while a batch gathered, a futex's wake on the sender's shard and a switch
        // to this thread and back, only to add the row to the batch).
        let got = rx.recv_timeout(idle);
        #[cfg(test)]
        queue.woke.fetch_add(1, Ordering::Relaxed);
        let began = Instant::now();
        match got {
            Ok(first) => {
                // Service any priority inbox ops first before draining bulk rows.
                drain_inbox(&mut engine, &mut inbox);
                // Drain a bounded slice of what waits so a large event burst never starves inbox
                // commits or control reads behind unbounded `Msg::Rows` draining.
                let mut next = Some(first);
                let mut drained = 0usize;
                while let Some(m) = next.take() {
                    drained += 1;
                    match m {
                        Msg::Rows(rows, bytes) => {
                            pending.extend(rows);
                            pending_bytes += bytes;
                            #[cfg(test)]
                            queue.took_on.store(queue.woke.load(Ordering::Relaxed), Ordering::Relaxed);
                        }
                        Msg::RowsAck(rows, bytes, ack) => {
                            pending.extend(rows);
                            pending_bytes += bytes;
                            pending_acks.push(ack);
                            #[cfg(test)]
                            queue.took_on.store(queue.woke.load(Ordering::Relaxed), Ordering::Relaxed);
                        }
                        Msg::InboxWake => drain_inbox(&mut engine, &mut inbox),
                        Msg::Run(f) => {
                            drain_inbox(&mut engine, &mut inbox);
                            commit(&mut engine, &mut pending, &mut pending_acks, &mut pending_bytes);
                            f(engine.as_mut());
                            meter.ran();
                        }
                        Msg::Close(reply) => {
                            {
                                inbox_q.lock().stopped = true;
                            }
                            drain_inbox(&mut engine, &mut inbox);
                            commit(&mut engine, &mut pending, &mut pending_acks, &mut pending_bytes);
                            // Its files closed before it says so, its reader's first: whoever moves them next finds them
                            // let go of.
                            if let Some(reads) = reads {
                                let (done, stopped) = mpsc::channel();
                                if reads.send(ReadMsg::Stop(done)).is_ok() {
                                    let _ = stopped.recv();
                                }
                            }
                            let released = engine.release();
                            drop(engine);
                            let _ = reply.send(released);
                            return;
                        }
                    }
                    if !inbox_q.lock().queue.is_empty() || drained >= DRAIN_MSGS_MAX || pending_bytes >= DRAIN_BYTES_MAX {
                        break;
                    }
                    next = rx.try_recv().ok();
                }
                drain_inbox(&mut engine, &mut inbox);
                commit(&mut engine, &mut pending, &mut pending_acks, &mut pending_bytes);
            }
            // Nothing waits (each commit took all there was): the file's upkeep.
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if squeezing {
                    match engine.squeeze_some(SQUEEZE_BATCH) {
                        Ok(true) => {}
                        Ok(false) => squeezing = false,
                        Err(e) => {
                            tracing::warn!(error = %format!("{e:#}"), "conversation store: older record lines couldn't be compressed");
                            squeezing = false;
                        }
                    }
                } else if let Some(compact_began) = compacting {
                    let swapping = engine.compact_ready();
                    let mut detached_ok = true;
                    if swapping
                        && let Some(reads) = reads
                    {
                        let (done, detached) = mpsc::channel();
                        if reads.send(ReadMsg::Detach(done)).is_ok() {
                            detached_ok = detached.recv_timeout(READ_WAIT).is_ok();
                        }
                    }
                    // Never swap the file out from under a still-attached reader: wait for the next
                    // idle pass if Detach timed out.
                    if swapping && !detached_ok {
                        if let (Some(route), Some(reader)) = (reads, engine.reader()) {
                            let _ = route.send(ReadMsg::Use(reader));
                        }
                        tracing::warn!("conversation store: reader detach timed out before compaction swap; deferring");
                        continue;
                    }
                    let reattach_or_stop = |reads: Option<&ReaderRoute>, reader: Option<Box<dyn Read + Send>>| {
                        let Some(reads) = reads else { return };
                        match reader {
                            Some(r) => {
                                let _ = reads.send(ReadMsg::Use(r));
                            }
                            None => {
                                // Stop the reader thread cleanly if no replacement reader could be
                                // opened so subsequent reads fall back to `OnWriter` instead of
                                // waiting for an unavailable reader.
                                let (done, stopped) = mpsc::channel();
                                if reads.send(ReadMsg::Stop(done)).is_ok() {
                                    let _ = stopped.recv_timeout(READ_WAIT);
                                }
                            }
                        }
                    };
                    engine = match engine.compact_some(upkeep.compact.unwrap_or(COMPACT_MIN_FREE), COMPACT_STEP) {
                        Ok((e, Compacting::Going)) => {
                            if swapping {
                                reattach_or_stop(reads, e.reader());
                            }
                            e
                        }
                        Ok((e, done)) => {
                            if swapping || matches!(done, Compacting::Done { .. }) {
                                reattach_or_stop(reads, e.reader());
                            }
                            if let Compacting::Done { before, after } = done {
                                tracing::info!(before, after, "conversation store: its file was made compact");
                                let ms = u64::try_from(compact_began.elapsed().as_millis()).unwrap_or(u64::MAX);
                                meter.saw(|f| f.compacted = Some(Compacted { at: crate::util::now_ms(), before, after, ms }));
                            }
                            (compacting, look_at, looked) = (None, Instant::now() + LOOK_EVERY, None);
                            e
                        }
                        Err(e) => {
                            tracing::error!(error = %format!("{e:#}"), "conversation store: the compact copy couldn't be opened; the store stops until kiln starts again, which puts it in place");
                            return;
                        }
                    };
                } else if looking || Instant::now() >= look_at || hold.load(Ordering::Acquire) > held {
                    held = hold.load(Ordering::Acquire);
                    let gone = match keep_closed {
                        Some(keep) => engine.prune_some(crate::util::now_ms().saturating_sub(i64::try_from(keep.as_millis()).unwrap_or(i64::MAX)).min(held), PRUNE_BATCH),
                        None => Ok(0),
                    };
                    match gone {
                        Ok(0) => {
                            if pruned > 0 {
                                tracing::info!(lines = pruned, days = keep_closed.map_or(0, |k| k.as_secs() / 86_400), "conversation store: the records of sessions that ended long ago were let go");
                                meter.saw(|f| f.pruned = Some(Pruned { at: crate::util::now_ms(), lines: pruned as u64 }));
                            }
                            (looking, pruned) = (false, 0);
                            // Then the file is made compact, if that is worth it.
                            if upkeep.compact.is_some() {
                                compacting = Some(Instant::now());
                            } else {
                                look_at = Instant::now() + LOOK_EVERY;
                            }
                        }
                        Ok(n) => (looking, pruned) = (true, pruned.saturating_add(n)),
                        Err(e) => {
                            tracing::warn!(error = %format!("{e:#}"), "conversation store: the records of sessions that ended long ago couldn't be let go");
                            (looking, pruned, look_at) = (false, 0, Instant::now() + LOOK_EVERY);
                        }
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                commit(&mut engine, &mut pending, &mut pending_acks, &mut pending_bytes);
                return;
            }
        }
        // Its telemetry: every `LOOK_FILE`, whatever else it does, where its file stands; and how
        // long what it did held it.
        if looked.is_none_or(|t| t.elapsed() >= LOOK_FILE) {
            let count = counted.is_none_or(|t| t.elapsed() >= COUNT_EVERY);
            match engine.look(count) {
                Ok(l) => {
                    let upkeep = match (&l.compacting, squeezing, looking) {
                        (Some(c), ..) => Upkeeping::Compacting(c.clone()),
                        (None, true, _) => Upkeeping::Squeezing,
                        (None, false, true) => Upkeeping::Pruning { lines: pruned as u64 },
                        _ => Upkeeping::Idle,
                    };
                    meter.saw(|f| {
                        let now = crate::util::now_ms();
                        if f.at != 0 && f.top != l.top {
                            f.wrote_at = now;
                        }
                        (f.at, f.bytes, f.free, f.wal, f.top, f.upkeep) = (now, l.bytes, l.free, l.wal, l.top, upkeep);
                        if l.sessions.is_some() {
                            f.sessions = l.sessions;
                        }
                    });
                    if count {
                        counted = Some(Instant::now());
                    }
                }
                Err(e) => tracing::debug!(error = %format!("{e:#}"), "conversation store: its file couldn't be looked at"),
            }
            looked = Some(Instant::now());
        }
        meter.held(began.elapsed());
    }
}

/// Where the store a runner's sessions' updates are kept in stands ([`Tee`]).
enum Keeping {
    /// Not given yet: the rows wait for it, in order.
    Waiting(Vec<Row>),
    Store(Store),
    /// Taken away: what passes after goes nowhere.
    Gone,
}

/// The way a runner's sessions hand their updates to its loop ([`tee_held`]): each kept in the conversation store (or held
/// for it until it's given, or let go of once it's taken away), then passed on, in the session's own turn. A task of its
/// own did it, the updates handed to it first: a hop of its own on every update's way to the server, its wake and its turn
/// on a shard, behind whatever that shard ran (goal 10, plan 01a1a87b2dae step 5: 32 µs at the median, 192 to 384 at
/// p99 and up to 16 ms in the Mac's lab, beside the 12 to 16 µs of the loop's own take after it).
pub struct Tee {
    keeping: Arc<Mutex<Keeping>>,
    next: crate::harness::session::To,
}

impl std::fmt::Debug for Tee {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tee").field("next", &self.next).finish_non_exhaustive()
    }
}

impl Tee {
    /// `t` kept, under the lock a taker waits on; rows are serialized BEFORE acquiring the lock so
    /// concurrent sessions never contend on JSON serialization under `Mutex<Keeping>`.
    pub async fn keep(&self, t: &Taken) {
        let built = rows::of(&t.session, &t.update, crate::util::now_ms());
        let kept_in = match &mut *self.keeping.lock().unwrap_or_else(PoisonError::into_inner) {
            Keeping::Waiting(rows) => {
                rows.extend(built);
                None
            }
            Keeping::Store(st) => {
                st.put(built);
                Some(st.clone())
            }
            Keeping::Gone => None,
        };
        if let Some(st) = kept_in {
            st.room_within(crate::wire::uplink::TOTAL_ROOM).await;
        }
    }

    /// Where what it keeps goes on.
    pub fn next(&self) -> &crate::harness::session::To {
        &self.next
    }
}

/// The store a [`tee_held`] keeps what passes through it in, held so that it can be given later
/// (a new build taking over waits for the store the runner it takes over from hands it,
/// `crate::bluegreen`) or taken away (that runner, handing its store over).
#[derive(Clone)]
pub struct Held {
    keeping: Arc<Mutex<Keeping>>,
}

impl Held {
    /// Keep what passes in `store` from now on, what waited for it first, in order.
    pub fn give(&self, store: Store) {
        let mut k = self.keeping.lock().unwrap_or_else(PoisonError::into_inner);
        if let Keeping::Waiting(rows) = std::mem::replace(&mut *k, Keeping::Gone) {
            store.put(rows);
        }
        *k = Keeping::Store(store);
    }

    /// The store it keeps in now, if it has been given one and it wasn't taken away: what each session's inbox and
    /// journal are kept in too (`super::inbox`).
    pub fn current(&self) -> Option<Store> {
        match &*self.keeping.lock().unwrap_or_else(PoisonError::into_inner) {
            Keeping::Store(st) => Some(st.clone()),
            Keeping::Waiting(_) | Keeping::Gone => None,
        }
    }

    /// The store, taken away: everything sent through the tee before is in it (each update is kept as it's sent), and what
    /// passes after goes nowhere. None: it had none.
    pub fn take(&self) -> Option<Store> {
        match std::mem::replace(&mut *self.keeping.lock().unwrap_or_else(PoisonError::into_inner), Keeping::Gone) {
            Keeping::Store(st) => Some(st),
            Keeping::Waiting(_) | Keeping::Gone => None,
        }
    }
}

/// A sink that keeps what passes through it in `store` on its way to `next` ([`Tee`]), with its store [`Held`]: given
/// now, or later, or taken away. Rows that come before the store wait for it in memory; never given, they go.
pub fn tee_held(next: impl Into<crate::harness::session::To>, store: Option<Store>) -> (Sink, Held) {
    let keeping = Arc::new(Mutex::new(store.map_or_else(|| Keeping::Waiting(Vec::new()), Keeping::Store)));
    let tee = Tee { keeping: Arc::clone(&keeping), next: next.into() };
    (Sink::Kept(Arc::new(tee)), Held { keeping })
}

/// A store on a new database in a temporary folder, for tests.
#[cfg(test)]
pub fn scratch() -> anyhow::Result<(tempfile::TempDir, Store)> {
    let dir = tempfile::tempdir()?;
    let store = Store::start(Box::new(super::turso::Turso::open(&dir.path().join(super::FILE))?), Upkeep::default())?;
    Ok((dir, store))
}

/// A store whose writer has stopped: everything asked of it fails at once, for tests.
#[cfg(test)]
pub fn stopped() -> Store {
    let (tx, _) = mpsc::channel();
    Store { tx, queue: Arc::default(), inbox_q: Arc::default(), id: "stopped".into(), outbox_drains: Arc::default(), meter: Arc::default(), watchers: Arc::default(), hold: Arc::new(AtomicI64::new(i64::MAX)), reads: None }
}

/// An engine that takes `hold` longer than `inner` to let go of its file ([`Engine::release`]), its
/// files open meanwhile, as a disk that stalls the sync makes it: for tests of what waits on a close (a
/// runner's handover, Unix's alone).
#[cfg(all(test, unix))]
pub(crate) struct SlowToLetGo {
    pub(crate) inner: Box<dyn Engine>,
    pub(crate) hold: Duration,
}

#[cfg(all(test, unix))]
impl Engine for SlowToLetGo {
    fn id(&self) -> String {
        self.inner.id()
    }
    fn restorable(&mut self, session: &str, last: usize) -> anyhow::Result<Option<Kept>> {
        self.inner.restorable(session, last)
    }
    fn apply(&mut self, rows: &[Row]) -> anyhow::Result<()> {
        self.inner.apply(rows)
    }
    fn kept(&mut self, session: &str, last: usize) -> anyhow::Result<Option<Kept>> {
        self.inner.kept(session, last)
    }
    fn events(&mut self, session: &str, before: Option<u64>, limit: usize) -> anyhow::Result<Vec<EventRow>> {
        self.inner.events(session, before, limit)
    }
    fn thread(&mut self, session: &str, parent: &str, before: Option<u64>, limit: usize) -> anyhow::Result<Vec<EventRow>> {
        self.inner.thread(session, parent, before, limit)
    }
    fn search_some(&mut self, q: &Query, from: Option<SearchFrom>, rows: usize, want: usize) -> anyhow::Result<(Vec<EventRow>, Option<SearchFrom>)> {
        self.inner.search_some(q, from, rows, want)
    }
    fn changes(&mut self, from: u64, max_bytes: usize, kept: bool, inbox: bool) -> anyhow::Result<Changes> {
        self.inner.changes(from, max_bytes, kept, inbox)
    }
    fn take(&mut self, peer: &str, machine: Option<&str>, from: u64, batch: &Changes) -> anyhow::Result<Took> {
        self.inner.take(peer, machine, from, batch)
    }
    fn peer(&mut self, peer: &str) -> anyhow::Result<u64> {
        self.inner.peer(peer)
    }
    fn peers(&mut self) -> anyhow::Result<Vec<(String, u64, i64)>> {
        self.inner.peers()
    }
    fn marks(&mut self, session: &str) -> anyhow::Result<Vec<Mark>> {
        self.inner.marks(session)
    }
    fn record(&mut self, session: &str, source: &str, from: u64, limit: usize) -> anyhow::Result<Vec<(u64, String)>> {
        self.inner.record(session, source, from, limit)
    }
    fn unended(&mut self, since: i64) -> anyhow::Result<Vec<Unended>> {
        self.inner.unended(since)
    }
    fn ended(&mut self, after: (i64, &str), limit: usize) -> anyhow::Result<Vec<(String, i64)>> {
        self.inner.ended(after, limit)
    }
    fn squeeze_some(&mut self, limit: usize) -> anyhow::Result<bool> {
        self.inner.squeeze_some(limit)
    }
    fn take_copy(&mut self, peer: &str, from: u64, batch: &Changes) -> anyhow::Result<Took> {
        self.inner.take_copy(peer, from, batch)
    }
    fn end_copy(&mut self) -> anyhow::Result<usize> {
        self.inner.end_copy()
    }
    fn is_empty(&mut self) -> anyhow::Result<bool> {
        self.inner.is_empty()
    }
    fn top(&mut self) -> u64 {
        self.inner.top()
    }
    fn prune_some(&mut self, before: i64, limit: usize) -> anyhow::Result<usize> {
        self.inner.prune_some(before, limit)
    }
    fn compact_some(self: Box<Self>, min_free: u64, step_bytes: usize) -> anyhow::Result<(Box<dyn Engine>, Compacting)> {
        let hold = self.hold;
        let (inner, compacting) = self.inner.compact_some(min_free, step_bytes)?;
        Ok((Box::new(Self { inner, hold }), compacting))
    }
    fn look(&mut self, count: bool) -> anyhow::Result<Look> {
        self.inner.look(count)
    }
    fn release(&mut self) -> anyhow::Result<()> {
        std::thread::sleep(self.hold);
        self.inner.release()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::model::{Body, Event, State};

    fn said(id: &str, seq: u64, text: &str) -> Update {
        Update::Events { events: vec![Event { id: id.into(), seq, at: 1_000 + seq as i64, parent: None, by: None, body: Body::Assistant { text: text.into(), streaming: false } }] }
    }

    #[test]
    fn cp_t3_2_receipt_retry_waits_for_cancelled_call_without_tying_up_other_session_workers() -> anyhow::Result<()> {
        let (_dir, store) = scratch()?;
        crate::rt::block_on(async move {
            let (entered, started) = futures::channel::oneshot::channel();
            let (release, finish) = std::sync::mpsc::channel();
            let first = Box::pin(store.with_outbox_drain("busy", move || { let _ = entered.send(()); finish.recv_timeout(INBOX_WAIT)?; Ok(()) }));
            match futures::future::select(started, first).await {
                futures::future::Either::Left((started, request)) => { started?; drop(request); }
                futures::future::Either::Right(_) => anyhow::bail!("the request returned before its quorum wait"),
            }
            let places = hyper_rt::blocking::occupancy(crate::rt::SHARE_SESSION).ok_or_else(|| anyhow::anyhow!("no session share"))?.places;
            let mut requests = Vec::with_capacity(places);
            for _ in 0..places {
                let mut request = Box::pin(store.with_outbox_drain("busy", || Ok(())));
                anyhow::ensure!(futures::poll!(&mut request).is_pending(), "a cancelled issuer released its in-flight receipt");
                requests.push(request);
            }
            if places > 1 {
                crate::rt::timeout(INBOX_WAIT, store.with_outbox_drain("free", || Ok(()))).await??;
            }
            release.send(())?;
            for request in requests { request.await?; }
            anyhow::ensure!(store.outbox_drains.lock().is_empty(), "a completed session retained its receipt lane");
            Ok(())
        })
    }

    #[test]
    fn cp_t3_2_concurrent_receipts_cannot_pass_a_blocked_write_with_its_tombstone() -> anyhow::Result<()> {
        let (_dir, store) = scratch()?;
        store.enable_inbox_replication()?;
        let _watch = store.watch_outbox();
        let row = |value| {
            Row::Inbox(Box::new(super::super::rows::InboxRow {
                session: "s".into(),
                family: "item".into(),
                key: b"s/m".to_vec(),
                value,
            }))
        };
        store.journal_raft_rows("s", 0, vec![row(Some(b"original".to_vec()))])?;
        let (entered, first_pending) = std::sync::mpsc::sync_channel(0);
        let (release, may_commit) = std::sync::mpsc::sync_channel(0);
        let (attempt, second_pending) = std::sync::mpsc::sync_channel(0);
        let submitted = Arc::new(parking_lot::Mutex::new(Vec::new()));
        std::thread::scope(|threads| -> anyhow::Result<()> {
            let first_store = store.clone();
            let first_log = submitted.clone();
            let first = threads.spawn(move || {
                first_store.replicate_inbox("s", 0, |rows| {
                    entered.send(())?;
                    may_commit.recv_timeout(INBOX_WAIT)?;
                    first_log.lock().extend(rows);
                    Ok(())
                })
            });
            first_pending.recv_timeout(INBOX_WAIT)?;
            // No writer is held by the quorum wait. The next transaction commits locally.
            store.journal_raft_rows("s", 0, vec![row(None)])?;
            let second_store = store.clone();
            let second_log = submitted.clone();
            let second = threads.spawn(move || {
                attempt.send(())?;
                second_store.replicate_inbox("s", 0, |rows| {
                    second_log.lock().extend(rows);
                    Ok(())
                })
            });
            second_pending.recv_timeout(INBOX_WAIT)?;
            release.send(())?;
            first.join().map_err(|_| anyhow::anyhow!("first receipt thread stopped"))??;
            second.join().map_err(|_| anyhow::anyhow!("second receipt thread stopped"))??;
            Ok(())
        })?;
        assert_eq!(submitted.lock().as_slice(), [row(Some(b"original".to_vec())), row(None)]);
        assert!(store.pending_inbox_sessions()?.is_empty());
        assert_eq!(store.take_changed_outbox(), std::collections::HashSet::from(["s".to_owned()]));
        assert!(store.take_changed_outbox().is_empty());
        Ok(())
    }

    #[test]
    fn cp_t3_2_late_reader_detach_routes_reads_and_cannot_overtake_reopen() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let t = super::super::turso::Turso::open(&dir.path().join("conversations.db"))?;
        let replacement = t.reader().ok_or_else(|| anyhow::anyhow!("no reader"))?;
        let store = Store::start(Box::new(t), Upkeep::default())?;
        let route = store.reads.as_ref().ok_or_else(|| anyhow::anyhow!("no reader route"))?;
        let (release, blocked) = mpsc::channel();
        let (done, detached) = mpsc::channel();
        route.send(ReadMsg::Run(Box::new(move |_| { let _ = blocked.recv(); }))).map_err(|_| anyhow::anyhow!("reader stopped"))?;
        route.send(ReadMsg::Detach(done)).map_err(|_| anyhow::anyhow!("reader stopped"))?;
        // The writer remains available even if its reader is still serving the prior job.
        assert_eq!(store.read(|_| Ok(17))?,17);
        assert!(matches!(detached.try_recv(), Err(mpsc::TryRecvError::Empty)));
        route.send(ReadMsg::Use(replacement)).map_err(|_| anyhow::anyhow!("reader stopped"))?;
        let (reply, received) = mpsc::channel();
        route.send(ReadMsg::Run(Box::new(move |_| { let _ = reply.send(()); }))).map_err(|_| anyhow::anyhow!("reader stopped"))?;
        release.send(())?;
        detached.recv_timeout(READ_WAIT)?;
        received.recv_timeout(READ_WAIT)?;
        store.close()?;
        Ok(())
    }

    /// Plan 01a1cc09, step 2: a store's read of what's committed goes beside its writer: one asked while the writer is
    /// held (as a commit to a disk that stalls holds it) answers before the writer is let go.
    #[test]
    fn a_committed_read_answers_while_the_writer_is_held() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Arc::new(Store::start(Box::new(super::super::turso::Turso::open(&dir.path().join("conversations.db"))?), Upkeep::default())?);
        for i in 1..=40u64 {
            store.send("a1", &said(&format!("m{i}"), i, "words"));
        }
        store.sync()?;
        let (held_tx, held_rx) = mpsc::channel::<()>();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let holder = {
            let store = Arc::clone(&store);
            std::thread::spawn(move || {
                store.run(move |_| {
                    let _ = held_tx.send(());
                    let _ = go_rx.recv_timeout(Duration::from_secs(8));
                    Ok(())
                })
            })
        };
        held_rx.recv_timeout(Duration::from_secs(5))?;
        let began = Instant::now();
        let page = store.events_committed("a1", Some(31), 10);
        let took = began.elapsed();
        let _ = go_tx.send(());
        holder.join().map_err(|_| anyhow::anyhow!("the holder's thread panicked"))??;
        assert_eq!(page?.iter().map(|e| e.seq).collect::<Vec<_>>(), (21..=30).collect::<Vec<_>>());
        assert!(took < Duration::from_secs(2), "the read waited for the writer: {took:?}");
        Ok(())
    }

    /// consts-audit B3 (goal 9, plan 01a1a87b2cec step 5): the docs say the store's commit as its writer makes it.
    /// docs/kilndb.md's account of the store as it is, and docs/runtime-lab.md's row for its queue, name no wait to
    /// share a commit (`COMMIT_MS`, gone from the code), and kilndb.md says the commit is self-clocked.
    #[test]
    fn g9_s5_b3_the_docs_say_the_group_commit_is_self_clocked() -> anyhow::Result<()> {
        let doc = |name: &str| std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs").join(name));
        let kilndb = doc("kilndb.md")?;
        let today = kilndb.split("## The design").next().unwrap_or_default();
        anyhow::ensure!(!today.contains("COMMIT_MS") && today.contains("self-clocked"), "docs/kilndb.md's \"Where it starts\" says the commit as the writer makes it");
        let lab = doc("runtime-lab.md")?;
        let row = lab.lines().find(|l| l.starts_with("| `convo_queue` |")).unwrap_or_default();
        anyhow::ensure!(!row.is_empty() && !row.contains("COMMIT_MS"), "docs/runtime-lab.md's convo_queue row: {row}");
        Ok(())
    }

    /// Goal 5, plan 01a1a59c2aae (its top goal): a feed's watch takes no lock (a [`crate::rt::Notify`]; goal 9, plan
    /// 01a1a87b2cec step 5). No word waits before a commit; commits made while its watcher looks elsewhere leave one word,
    /// which it takes, and none more until the next commit; a watcher gone is let go at the next commit, and the one left
    /// still hears it.
    #[test]
    fn g5_a_watchers_word_waits_once_however_many_commits_came() -> anyhow::Result<()> {
        use futures::FutureExt as _;
        let (_dir, store) = scratch()?;
        let watch = store.watch();
        // A word waiting, taken: its wait ends at once.
        let told = |w: &crate::rt::Notify| w.notified().now_or_never().is_some();
        anyhow::ensure!(!told(&watch), "a word before any commit");
        for i in 1..=3u64 {
            store.send("w1", &said(&format!("m{i}"), i, "x"));
            store.sync()?;
        }
        anyhow::ensure!(told(&watch), "no word after three commits");
        anyhow::ensure!(!told(&watch), "more than one word for three commits");
        drop(store.watch());
        anyhow::ensure!(store.watchers.lock().unwrap_or_else(PoisonError::into_inner).len() == 2, "the two watchers listed");
        store.send("w1", &said("m4", 4, "x"));
        store.sync()?;
        anyhow::ensure!(store.watchers.lock().unwrap_or_else(PoisonError::into_inner).len() == 1, "the watcher gone wasn't let go");
        anyhow::ensure!(told(&watch), "the watcher left didn't hear the next commit");
        Ok(())
    }

    /// Goal 9, plan 01a1a87b2cec step 5: what a store's own feeds have to ship is read without asking its writer
    /// ([`Store::grown`]): it grows by the rows put once they're committed, and by a feed's batch taken in, each by its rows'
    /// bytes; a batch that brings nothing new grows it by nothing.
    #[test]
    fn g9_s5_a_store_grows_by_what_it_commits_and_takes() -> anyhow::Result<()> {
        let (_a, runner) = scratch()?;
        let (_b, server) = scratch()?;
        anyhow::ensure!(runner.grown() == 0 && server.grown() == 0, "nothing yet");
        let update = said("m1", 1, "the deadline");
        let bytes: u64 = rows::of("a1", &update, 0).iter().map(|r| u64::try_from(r.bytes()).unwrap_or(u64::MAX)).sum();
        runner.send("a1", &update);
        runner.sync()?;
        anyhow::ensure!(runner.grown() == bytes, "a commit's rows: {} against {bytes}", runner.grown());
        let batch = runner.changes_as(0, 1 << 20, false, true)?;
        let brought = batch_bytes(&batch);
        anyhow::ensure!(brought > 0, "a batch of what it committed");
        let took = server.take("runner", Some("box"), 0, batch.clone())?;
        anyhow::ensure!(took.applied > 0 && server.grown() == brought, "a batch taken in: {} against {brought}", server.grown());
        let again = server.take("runner", Some("box"), took.rev, Changes { rows: Vec::new(), upto: took.rev })?;
        anyhow::ensure!(again.applied == 0 && server.grown() == brought, "a batch that brings nothing: {}", server.grown());
        Ok(())
    }

    /// Consts-audit B3 (goal 9, plan 01a1a87b2cec step 5): the writer's group commit is self-clocked, the next commit once
    /// the last is durable with what came meanwhile as one, where a row waited up to `COMMIT_MS` (50 ms) for others, or for
    /// `COMMIT_ROWS` (2048). Do: a row to an idle writer, five times, each waited for until it's committed; then twenty rows
    /// sent one at a time while a job holds the writer (a slow commit's stand-in), the job let go, the rows waited for.
    /// Expect: each lone row committed on the wake that took it, waiting for nothing more (fast: no added wait), and counted
    /// before its sender is told (as `crate::store`'s groups: read on the writer's thread as it tells, and by a sender once
    /// told); the twenty in one commit, the writer woken for none of them (slow: a larger batch, of itself); every row read
    /// back.
    #[test]
    fn b3_a_lone_row_commits_at_once_and_rows_sent_during_a_commit_go_in_the_next_as_one() -> anyhow::Result<()> {
        let (_d, st) = scratch()?;
        st.sync()?;
        let committed = |st: &Store, commits: u64| {
            let until = Instant::now() + READ_WAIT;
            while st.report().commits < commits && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(1));
            }
            st.report().commits >= commits
        };
        for i in 1..=5u64 {
            let commits = st.report().commits;
            st.send("a1", &said(&format!("m{i}"), i, "alone"));
            anyhow::ensure!(committed(&st, commits + 1), "row {i} never committed");
            st.sync()?;
            let (took, done) = (st.queue.took_on.load(Ordering::Relaxed), st.queue.committed_on.load(Ordering::Relaxed));
            anyhow::ensure!(done == took, "row {i}: taken on the writer's wake {took}, committed on {done}: it waited for more");
            let told = st.queue.counted_when_told.load(Ordering::Relaxed);
            anyhow::ensure!(told == commits + 1, "row {i}: its sender told with {told} commits counted, not its own ({})", commits + 1);
        }
        // A sender on a thread of its own, told its rows are in, finds them counted.
        let commits = st.report().commits;
        anyhow::ensure!(st.put_wait(rows::of("a1", &said("m0", 0, "waited for"), crate::util::now_ms())), "handed over");
        anyhow::ensure!(st.report().commits == commits + 1, "told, its commit not counted: {} of {}", st.report().commits, commits + 1);
        // A job holds the writer while twenty rows come, as a commit that took that long would.
        let (started_tx, started) = mpsc::channel();
        let (release, held) = mpsc::channel::<()>();
        let job = {
            let st = st.clone();
            std::thread::spawn(move || {
                st.run(move |_| {
                    let _ = started_tx.send(());
                    let _ = held.recv_timeout(READ_WAIT);
                    Ok(())
                })
            })
        };
        started.recv_timeout(READ_WAIT)?;
        let (commits, woke) = (st.report().commits, st.queue.woke.load(Ordering::Relaxed));
        for i in 6..=25u64 {
            st.send("a2", &said(&format!("m{i}"), i, "during a commit"));
        }
        let woke_during = st.queue.woke.load(Ordering::Relaxed).saturating_sub(woke);
        release.send(())?;
        job.join().map_err(|_| anyhow::anyhow!("the job's thread"))??;
        anyhow::ensure!(committed(&st, commits + 1), "the twenty never committed");
        st.sync()?;
        anyhow::ensure!(st.report().commits == commits + 1, "the twenty in {} commits", st.report().commits - commits);
        anyhow::ensure!(woke_during == 0, "the writer woke {woke_during} times while the rows came");
        let read = |s: &str| st.kept(s, 100).map(|k| k.map_or(0, |k| k.events.len()));
        anyhow::ensure!((read("a1")?, read("a2")?) == (6, 20), "every row read back");
        Ok(())
    }

    #[test]
    fn a_store_let_go_of_goes_on_in_another_process_folder_with_what_it_wrote_and_its_numbers() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (from, to) = (dir.path().join("old").join(super::super::FILE), dir.path().join("new").join(super::super::FILE));
        std::fs::create_dir_all(dir.path().join("old"))?;
        let st = Store::start(Box::new(super::super::turso::Turso::open(&from)?), Upkeep::default())?;
        st.send("a1", &said("m1", 1, "kept across the upgrade"));
        let (id, top) = (st.id().to_owned(), st.top()?);
        st.close()?;
        // Its files closed by the time it says so: nothing here holds them as they move.
        #[cfg(target_os = "linux")]
        {
            let file = std::fs::canonicalize(&from)?.to_string_lossy().into_owned();
            let open: Vec<std::path::PathBuf> = std::fs::read_dir("/proc/self/fd")?.filter_map(|fd| std::fs::read_link(fd.ok()?.path()).ok()).filter(|p| p.to_string_lossy().starts_with(&file)).collect();
            assert!(open.is_empty(), "still open once let go of: {open:?}");
        }
        // Let go of: nothing more is taken, and asking fails at once.
        st.send("a1", &said("m2", 2, "too late"));
        assert!(st.top().is_err());
        // Moved to the new build's folder and opened there: the same store, numbers and all.
        super::super::move_file(&from, &to)?;
        assert!(!from.exists());
        assert!(super::super::move_file(&from, &to).is_err(), "never over a store that's there");
        let again = Store::start(Box::new(super::super::turso::Turso::open(&to)?), Upkeep::default())?;
        assert_eq!((again.id(), again.top()?), (id.as_str(), top));
        assert_eq!(again.kept("a1", 10)?.map(|k| k.events.into_iter().map(|e| e.text).collect::<Vec<_>>()), Some(vec!["kept across the upgrade".to_owned()]));
        Ok(())
    }

    /// A store that won't open (here, not a database at all) is set aside whole, its log beside it,
    /// never over another set aside before, and a new store takes its place: a new build handed it
    /// keeps conversations all the same.
    #[test]
    fn a_store_that_wont_open_is_set_aside_whole_and_a_new_one_takes_its_place() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (name, junk) = (super::super::FILE, vec![0xab_u8; 8192]);
        let at = |suffix: &str| dir.path().join(format!("{name}{suffix}"));
        std::fs::write(at(""), &junk)?;
        std::fs::write(at("-wal"), b"nor is this a log")?;
        let (st, aside) = super::super::open_or_set_aside(dir.path(), name, Upkeep::default());
        let st = st.ok_or_else(|| anyhow::anyhow!("no new store"))?;
        assert_eq!(aside, Some(at(".unopened")));
        assert_eq!(std::fs::read(at(".unopened"))?, junk);
        assert_eq!(std::fs::read(at(".unopened-wal"))?, b"nor is this a log");
        st.send("a1", &said("m1", 1, "kept in the new one"));
        st.sync()?;
        assert_eq!(st.kept("a1", 10)?.map(|k| k.events.len()), Some(1));
        st.close()?;
        // Another that won't open, set aside beside the first.
        std::fs::write(at(""), &junk)?;
        for side in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(at(side));
        }
        let (st, aside) = super::super::open_or_set_aside(dir.path(), name, Upkeep::default());
        assert!(st.is_some());
        assert_eq!(aside, Some(at(".unopened.2")));
        assert_eq!(std::fs::read(at(".unopened"))?, junk);
        // A store set aside still opens as it is, by its new name, its log by the same name.
        let real = dir.path().join("real.db");
        let st = Store::start(Box::new(super::super::turso::Turso::open(&real)?), Upkeep::default())?;
        st.send("a1", &said("m1", 1, "set aside whole"));
        let id = st.id().to_owned();
        st.close()?;
        let aside = super::super::set_aside(&real)?;
        assert_eq!(aside, dir.path().join("real.db.unopened"));
        let again = Store::start(Box::new(super::super::turso::Turso::open(&aside)?), Upkeep::default())?;
        assert_eq!(again.id(), id);
        assert_eq!(again.kept("a1", 10)?.map(|k| k.events.len()), Some(1));
        Ok(())
    }

    /// Goal 10, plan 01a1a87b2dae step 5: a sender that may let `most` bytes of rows wait (a sessions' owners', as many
    /// as their inboxes hold) goes on while the queue holds no more than that, and past it waits until the writer lets
    /// them go; `/metrics` is told the queue may hold that much.
    #[test]
    fn g10_s5_a_sender_waits_only_past_what_it_may_let_wait() -> anyhow::Result<()> {
        let (_dir, store) = scratch()?;
        let q = store.queue();
        // One that may let nothing wait waits for whatever waits.
        q.pretend_waiting(1_000);
        anyhow::ensure!(!q.has_room_within(0) && q.has_room_within(1_000) && !q.has_room_within(999));
        anyhow::ensure!(futures::FutureExt::now_or_never(store.room_within(1_000)).is_some(), "within what it may let wait: at once");
        let mut past = Box::pin(store.room_within(999));
        anyhow::ensure!(futures::FutureExt::now_or_never(past.as_mut()).is_none(), "past it: it waits");
        q.pretend_written(1_000);
        anyhow::ensure!(futures::FutureExt::now_or_never(past.as_mut()).is_some(), "the writer let them go: it goes on");
        anyhow::ensure!(q.within.load(Ordering::Relaxed) == 1_000, "the most any sender may let wait");
        Ok(())
    }

    #[test]
    fn a_tee_whose_store_comes_later_passes_everything_on_and_keeps_it_all_in_order() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let (out, passed) = async_channel::unbounded();
            let (sink, held) = tee_held(out, None);
            sink.send(("a1".to_owned(), said("m1", 1, "before the store"))).await.map_err(|_| anyhow::anyhow!("closed"))?;
            // It goes on at once, with no store yet.
            let (id, _) = crate::rt::timeout(Duration::from_secs(5), passed.recv()).await??;
            assert_eq!(id, "a1");
            let (_d, st) = scratch()?;
            held.give(st.clone());
            sink.send(("a1".to_owned(), said("m2", 2, "after it"))).await.map_err(|_| anyhow::anyhow!("closed"))?;
            crate::rt::timeout(Duration::from_secs(5), passed.recv()).await??;
            st.sync()?;
            let texts = st.kept("a1", 10)?.map(|k| k.events.into_iter().map(|e| e.text).collect::<Vec<_>>()).unwrap_or_default();
            assert_eq!(texts, vec!["before the store".to_owned(), "after it".to_owned()]);
            Ok(())
        })
    }

    /// Goal 5, plan 01a1a59c2aae (its top goal), the runner's side: sessions on every shard sending at once through the tee,
    /// past the room of what's after it while that takes slowly, each have every update passed on once, in the order sent;
    /// and once its senders are gone, what's after it sees the end.
    #[test]
    fn g5_a_tee_passes_every_shards_updates_on_once_in_order() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let (out, passed) = crate::memory::queue::places::<crate::harness::session::Local>(&crate::memory::owners::CHANNELS, 4);
            let (sink, _held) = tee_held(out, None);
            let (senders, per) = (8usize, 200u64);
            let mut sending = Vec::new();
            for t in 0..senders {
                let sink = sink.clone();
                sending.push(crate::rt::spawn_spread_joined(async move {
                    for n in 0..per {
                        if sink.send((format!("s{t}"), said(&format!("m{n}"), n, "x"))).await.is_err() {
                            return false;
                        }
                    }
                    true
                }));
            }
            drop(sink);
            let mut got = vec![Vec::<u64>::new(); senders];
            loop {
                let next = crate::rt::timeout(Duration::from_secs(30), passed.recv()).await.map_err(|_| anyhow::anyhow!("the senders never ended"))?;
                let Ok(crate::harness::session::Local::Said(id, u)) = next else { break };
                let t: usize = id.trim_start_matches('s').parse()?;
                let Update::Events { events } = u else { anyhow::bail!("not what was sent") };
                got.get_mut(t).ok_or_else(|| anyhow::anyhow!("no session {t}"))?.extend(events.iter().map(|e| e.seq));
                // Slower than its senders now and then, so they wait for room.
                if got.iter().map(Vec::len).sum::<usize>() % 100 == 0 {
                    crate::rt::sleep(Duration::from_millis(2)).await;
                }
            }
            for s in sending {
                anyhow::ensure!(s.await.unwrap_or(false), "a session's update was refused");
            }
            for (t, theirs) in got.iter().enumerate() {
                anyhow::ensure!(theirs.iter().copied().eq(0..per), "session {t}'s: {} of {per}, in order: {}", theirs.len(), theirs.windows(2).all(|w| w.first() < w.get(1)));
            }
            Ok(())
        })
    }

    /// Goal 10, plan 01a1a87b2dae step 5: a runner's session hands its update to the runner's loop through the tee in its own
    /// turn, with no task between them: once its send is done, the update is in the loop's queue and its rows are on their way
    /// to the store, on a thread that's no shard and with nothing else run. The tee was a task of its own, the update handed to
    /// it first: a wake and a turn on a shard, every update (192 to 384 µs at p99 in the Mac's lab).
    #[test]
    fn g10_s5_a_runners_update_reaches_its_loop_in_the_sessions_own_turn() -> anyhow::Result<()> {
        let (_d, st) = scratch()?;
        let (out, passed) = crate::memory::queue::places::<Taken>(&crate::memory::owners::CHANNELS, 64);
        let (sink, _held) = tee_held(out, Some(st.clone()));
        futures::executor::block_on(async {
            for n in 1..=32u64 {
                let sent = Instant::now();
                sink.send(("a1".to_owned(), said(&format!("m{n}"), n, "handed on"))).await.map_err(|_| anyhow::anyhow!("closed"))?;
                let t = passed.try_recv().map_err(|_| anyhow::anyhow!("update {n} isn't in the loop's queue once its send is done"))?;
                anyhow::ensure!(t.session == "a1" && matches!(&t.update, Update::Events { events } if events.first().is_some_and(|e| e.seq == n)), "update {n}, in order: {t:?}");
                anyhow::ensure!(sent <= t.at, "taken in as it was sent");
            }
            anyhow::Ok(())
        })?;
        st.sync()?;
        anyhow::ensure!(st.kept("a1", 100)?.map(|k| k.events.len()) == Some(32), "every update kept, as it went");
        Ok(())
    }

    /// Goal 10, plan 01a1a87b2dae step 5: a runner's tee passes each update on with when its session sent it in, not when it
    /// went on: an update that waited, behind a loop with no room, still says when it was taken in, so its frame counts that
    /// wait as the runner's. Into a sink that keeps no such time (the server's), it passes on as it always did.
    #[test]
    fn g10_s5_a_tee_passes_each_update_on_with_when_it_was_taken_in() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let (out, passed) = crate::memory::queue::places::<Taken>(&crate::memory::owners::CHANNELS, 1);
            let (sink, _held) = tee_held(out, None);
            sink.send(("a1".to_owned(), said("m1", 1, "fills what's after the tee"))).await.map_err(|_| anyhow::anyhow!("closed"))?;
            let before = Instant::now();
            let waiting = {
                let sink = sink.clone();
                crate::rt::spawn_spread_joined(async move { sink.send(("a1".to_owned(), said("m2", 2, "waits for room"))).await.is_ok() })
            };
            // The second waits while what's after the tee has no room.
            let waited = Duration::from_millis(30);
            crate::rt::sleep(waited).await;
            // Taking the first is what frees the room the second waits for.
            let freed = Instant::now();
            let first = crate::rt::timeout(Duration::from_secs(5), passed.recv()).await??;
            let second = crate::rt::timeout(Duration::from_secs(5), passed.recv()).await??;
            anyhow::ensure!(waiting.await.unwrap_or(false), "the second went");
            anyhow::ensure!(first.session == "a1" && matches!(&second.update, Update::Events { events } if events.first().is_some_and(|e| e.id == "m2")), "in order: {first:?} {second:?}");
            anyhow::ensure!(before <= second.at && second.at <= freed, "taken in as it was sent, before what's after the tee had room for it");
            // Into a sink of plain updates, as before.
            let (plain, got) = async_channel::unbounded();
            let (sink, _held) = tee_held(plain, None);
            sink.send(("a2".to_owned(), said("m3", 3, "plain"))).await.map_err(|_| anyhow::anyhow!("closed"))?;
            let (id, u) = crate::rt::timeout(Duration::from_secs(5), got.recv()).await??;
            anyhow::ensure!(id == "a2" && u == said("m3", 3, "plain"), "passed on as it came");
            Ok(())
        })
    }

    #[test]
    fn a_tee_whose_store_is_taken_away_keeps_nothing_more_in_it() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let (out, passed) = async_channel::unbounded();
            let (_d, st) = scratch()?;
            let (sink, held) = tee_held(out, Some(st.clone()));
            sink.send(("a1".to_owned(), said("m1", 1, "kept"))).await.map_err(|_| anyhow::anyhow!("closed"))?;
            crate::rt::timeout(Duration::from_secs(5), passed.recv()).await??;
            let taken = held.take().ok_or_else(|| anyhow::anyhow!("no store"))?;
            assert_eq!(taken.id(), st.id());
            assert!(held.take().is_none(), "taken once");
            // After: it still goes on, and isn't kept.
            sink.send(("a1".to_owned(), said("m2", 2, "not kept"))).await.map_err(|_| anyhow::anyhow!("closed"))?;
            crate::rt::timeout(Duration::from_secs(5), passed.recv()).await??;
            st.sync()?;
            assert_eq!(st.kept("a1", 10)?.map(|k| k.events.into_iter().map(|e| e.text).collect::<Vec<_>>()), Some(vec!["kept".to_owned()]));
            Ok(())
        })
    }

    #[test]
    fn the_writer_lets_go_of_the_records_of_sessions_that_ended_long_ago_while_idle() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::start(Box::new(super::super::turso::Turso::open(&dir.path().join(super::super::FILE))?), Upkeep { keep_closed: Some(Duration::from_secs(60)), compact: None })?;
        let now = crate::util::now_ms();
        let session = |s: &str| Row::Session { session: s.into(), info: Some("{}".into()), meta: None, state: None, changes: None, epoch: None, open: true, at: now };
        let line = |s: &str, n: u64| Row::Record(Box::new(rows::RecordRow { session: s.into(), source: "cc".into(), n, end: n + 1, line: "{}".into(), kept: None }));
        store.put(vec![session("old"), line("old", 0), line("old", 1), Row::Closed { session: "old".into(), at: now - 3_600_000 }]);
        store.put(vec![session("new"), line("new", 0), Row::Closed { session: "new".into(), at: now }]);
        // Asked seldom: each question is the writer's work too, and it lets go only while idle.
        let until = Instant::now() + Duration::from_secs(15);
        while !store.marks("old")?.is_empty() {
            anyhow::ensure!(Instant::now() < until, "the record of a session that ended an hour ago was kept");
            std::thread::sleep(SQUEEZE_EVERY * 3);
        }
        assert_eq!(store.marks("new")?.len(), 1, "a session that ended just now keeps its record");
        Ok(())
    }

    /// CP-T10.1: a hold keeps the records of sessions that ended at or after it, however long ago,
    /// while those that ended before it go; moved past them, they go at once (the server's
    /// transcripts are archived before their records go).
    /// 2026-11-13 07:14Z: what a starting server lists its sessions with is read beside the writer,
    /// never behind what's queued on it: the same answers as the writer's (unended, kept, ended).
    #[test]
    fn a_starting_servers_reads_beside_the_writer_say_what_the_writers_do() -> anyhow::Result<()> {
        let (_d, store) = scratch()?;
        let info = |id: &str| crate::harness::session::Info { id: id.into(), kind: "claude".into(), ..Default::default() };
        store.send("open", &Update::Open { info: Box::new(info("open")), since: None });
        store.send("shut", &Update::Open { info: Box::new(info("shut")), since: None });
        store.send("shut", &Update::Closed);
        store.sync()?;
        let ids = |v: Vec<Unended>| v.into_iter().map(|u| u.id).collect::<Vec<_>>();
        assert_eq!(ids(store.unended_committed(0)?), ids(store.unended(0)?));
        assert_eq!(store.kept_committed("shut", 10)?.map(|k| k.closed_at.is_some()), store.kept("shut", 10)?.map(|k| k.closed_at.is_some()));
        assert!(store.kept_committed("shut", 10)?.is_some_and(|k| k.closed_at.is_some()), "a closed one is kept, and says so");
        assert_eq!(store.ended_committed(None, 10)?, store.ended(None, 10)?);
        Ok(())
    }

    #[test]
    fn a_hold_keeps_the_records_of_sessions_that_ended_at_or_after_it() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::start(Box::new(super::super::turso::Turso::open(&dir.path().join(super::super::FILE))?), Upkeep { keep_closed: Some(Duration::from_secs(60)), compact: None })?;
        let now = crate::util::now_ms();
        let held = now - 3_600_000;
        store.hold_prune(held);
        let session = |s: &str| Row::Session { session: s.into(), info: Some("{}".into()), meta: None, state: None, changes: None, epoch: None, open: true, at: now };
        let line = |s: &str, n: u64| Row::Record(Box::new(rows::RecordRow { session: s.into(), source: "cc".into(), n, end: n + 1, line: "{}".into(), kept: None }));
        store.put(vec![session("before"), line("before", 0), Row::Closed { session: "before".into(), at: held - 60_000 }]);
        store.put(vec![session("held"), line("held", 0), Row::Closed { session: "held".into(), at: held }]);
        let until = Instant::now() + Duration::from_secs(15);
        while !store.marks("before")?.is_empty() {
            anyhow::ensure!(Instant::now() < until, "the record of a session that ended before the hold was kept");
            std::thread::sleep(SQUEEZE_EVERY * 3);
        }
        assert_eq!(store.marks("held")?.len(), 1, "a session that ended at the hold keeps its record");
        store.hold_prune(held + 1);
        // Asked more seldom than the writer waits, idle, before it looks again.
        let until = Instant::now() + Duration::from_secs(30);
        while !store.marks("held")?.is_empty() {
            anyhow::ensure!(Instant::now() < until, "the hold moved past it, the record was still kept");
            std::thread::sleep(LOOK_FILE + SQUEEZE_EVERY);
        }
        Ok(())
    }

    /// CP-T10.1: sessions that ended come a page at a time by close and id together: sessions that
    /// closed in one millisecond each come once across pages, and one not ended never.
    #[test]
    fn ended_sessions_page_by_close_and_id_together() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::start(Box::new(super::super::turso::Turso::open(&dir.path().join(super::super::FILE))?), Upkeep::default())?;
        let t = crate::util::now_ms() - 60_000;
        let session = |s: &str| Row::Session { session: s.into(), info: Some("{}".into()), meta: None, state: None, changes: None, epoch: None, open: true, at: t };
        let closed = |s: &str, at: i64| Row::Closed { session: s.into(), at };
        assert!(store.put_wait(vec![session("s3"), session("s1"), session("s2"), session("s4"), session("open")]));
        assert!(store.put_wait(vec![closed("s3", t), closed("s1", t), closed("s2", t), closed("s4", t + 1)]));
        let first = store.ended(None, 2)?;
        assert_eq!(first, [("s1".to_owned(), t), ("s2".to_owned(), t)]);
        let second = store.ended(Some((t, "s2".to_owned())), 2)?;
        assert_eq!(second, [("s3".to_owned(), t), ("s4".to_owned(), t + 1)]);
        assert!(store.ended(Some((t + 1, "s4".to_owned())), 2)?.is_empty());
        assert_eq!(store.ended(None, 10_000)?.len(), 4, "capped at ENDED_MAX, and every ended one");
        Ok(())
    }

    #[test]
    fn the_writer_makes_the_file_compact_by_itself_once_enough_of_it_is_free_and_goes_on() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(super::super::FILE);
        let store = Store::start(Box::new(super::super::turso::Turso::open(&path)?), Upkeep { keep_closed: Some(Duration::from_secs(60)), compact: Some(1) })?;
        let now = crate::util::now_ms();
        // Lines that hardly compress: a file of a few MB.
        let noise = |n: u64| -> String {
            let mut x = n.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (0..2_000)
                .map(|_| {
                    x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                    char::from(b'a' + u8::try_from((x >> 33) % 26).unwrap_or(0))
                })
                .collect()
        };
        let line = |s: &str, n: u64, text: String| Row::Record(Box::new(rows::RecordRow { session: s.into(), source: "cc".into(), n, end: n + 1, line: text, kept: None }));
        let session = |s: &str| Row::Session { session: s.into(), info: Some("{}".into()), meta: None, state: None, changes: None, epoch: None, open: true, at: now };
        // An agent that ended an hour ago, with a long record: let go, which leaves most of the
        // file free; then the file is made compact.
        store.put(vec![session("old")]);
        for chunk in (0..3_000u64).collect::<Vec<_>>().chunks(500) {
            assert!(store.put_wait(chunk.iter().map(|n| line("old", *n, noise(*n))).collect()));
        }
        store.put(vec![Row::Closed { session: "old".into(), at: now - 3_600_000 }, session("live"), line("live", 0, "{\"kept\":true}".into())]);
        store.sync()?;
        let size = || std::fs::metadata(&path).map_or(0, |m| m.len());
        let (mut most, until) = (size(), Instant::now() + Duration::from_secs(60));
        loop {
            let now = size();
            most = most.max(now);
            if most > 2 << 20 && now * 4 < most {
                break;
            }
            anyhow::ensure!(Instant::now() < until, "the file wasn't made compact: {most} bytes at most, {now} now");
            std::thread::sleep(SQUEEZE_EVERY * 3);
        }
        assert!(!dir.path().join(format!("{}.compact.tmp", super::super::FILE)).exists());
        // The store goes on in the compact file, holding what it held.
        assert_eq!(store.record("live", "cc", 0, 10)?, vec![(0, "{\"kept\":true}".to_owned())]);
        store.put(vec![line("live", 1, "{\"after\":true}".into())]);
        store.sync()?;
        assert_eq!(store.record("live", "cc", 0, 10)?.len(), 2);
        assert!(store.marks("old")?.is_empty());
        Ok(())
    }

    /// Goal 11, plan 01a1a87b2e56 step 3; consts-audit B3: a burst from a thread of its own waits for the writer rather
    /// than piling up in memory: each put waits for the writer to take in what it sent, so what waits never goes past the
    /// one put under way; nothing is lost, and every event is kept, in order.
    #[test]
    fn g11_s3_b3_a_burst_waits_for_the_writer_and_loses_nothing() -> anyhow::Result<()> {
        let (_dir, store) = scratch()?;
        let text = "a reply of a few hundred words, ".repeat(40);
        let (mut most, mut one, n) = (0usize, 0usize, 2_000u64);
        for i in 0..=n {
            let rows = rows::of("burst", &said(&format!("m{i}"), i, &text), crate::util::now_ms());
            let bytes: usize = rows.iter().map(Row::bytes).sum();
            one = one.max(bytes);
            // What waits as this put goes in: what put_wait left, and this put's rows.
            most = most.max(store.queue().bytes() + bytes);
            assert!(store.put_wait(rows));
        }
        assert!(most <= one, "{most} bytes waited, past one put ({one})");
        let all = store.events("burst", None, usize::try_from(n + 1)?)?;
        assert_eq!(all.iter().map(|e| e.seq).collect::<Vec<_>>(), (0..=n).collect::<Vec<_>>(), "every event kept, in order");
        assert_eq!(store.queue().bytes(), 0, "nothing waits once it's all read back");
        Ok(())
    }

    #[test]
    fn what_is_sent_is_kept_and_read_back_in_order() -> anyhow::Result<()> {
        let (_dir, store) = scratch()?;
        store.send("a1", &Update::State { state: Box::new(State { title: "parser".into(), ..State::default() }) });
        for i in 1..=50u64 {
            store.send("a1", &said(&format!("m{i}"), i, &format!("reply {i}")));
        }
        // An event changed later is kept as it is now.
        store.send("a1", &said("m3", 3, "reply three, revised"));
        let k = store.kept("a1", 10)?.ok_or_else(|| anyhow::anyhow!("nothing kept"))?;
        assert!(k.state.as_deref().is_some_and(|s| s.contains("parser")));
        assert_eq!(k.events.len(), 10);
        assert_eq!(k.events.first().map(|e| e.id.as_str()), Some("m41"));
        let older = store.events("a1", Some(41), 5)?;
        assert_eq!(older.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![36, 37, 38, 39, 40]);
        let all = store.events("a1", None, 100)?;
        assert!(all.iter().any(|e| e.id == "m3" && e.text == "reply three, revised"));
        Ok(())
    }

    #[test]
    fn a_search_finds_words_newest_first() -> anyhow::Result<()> {
        let (_dir, store) = scratch()?;
        store.send("a1", &said("m1", 1, "the parser fails on tabs"));
        store.send("a2", &said("m5", 5, "Parser fixed"));
        store.send("a2", &said("m6", 6, "unrelated"));
        let hits = store.search(Query { q: "parser".into(), ..Query::default() })?;
        // Any case; the newer first.
        assert_eq!(hits.iter().map(|e| e.session.as_str()).collect::<Vec<_>>(), vec!["a2", "a1"]);
        let only = store.search(Query { q: "parser tabs".into(), ..Query::default() })?;
        assert_eq!(only.len(), 1);
        Ok(())
    }

    #[test]
    fn a_reset_drops_the_events_from_its_number_on_and_keeps_the_history_before() -> anyhow::Result<()> {
        let (_dir, store) = scratch()?;
        for i in 1..=6u64 {
            store.send("a1", &said(&format!("m{i}"), i, "x"));
        }
        // A restart: the timeline in memory held 4.. (the store holds the rest); it says so again.
        store.send("a1", &Update::Reset { from: Some(4) });
        for i in 4..=6u64 {
            store.send("a1", &said(&format!("m{i}"), i, "x"));
        }
        let ids = |k: Option<Kept>| k.map(|k| k.events.into_iter().map(|e| e.id).collect::<Vec<_>>()).unwrap_or_default();
        assert_eq!(ids(store.kept("a1", 100)?), vec!["m1", "m2", "m3", "m4", "m5", "m6"]);
        // A rewind to m5: from 4 again, but only m4 comes back.
        store.send("a1", &Update::Reset { from: Some(4) });
        store.send("a1", &said("m4", 4, "x"));
        assert_eq!(ids(store.kept("a1", 100)?), vec!["m1", "m2", "m3", "m4"]);
        // From the start: all of it goes.
        store.send("a1", &Update::Reset { from: None });
        store.send("a1", &said("n1", 1, "x"));
        assert_eq!(ids(store.kept("a1", 100)?), vec!["n1"]);
        Ok(())
    }

    #[test]
    fn the_tee_keeps_and_passes_on_in_order() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let (_dir, store) = scratch()?;
            let (sink, out) = async_channel::bounded(4);
            let (tee, _held) = tee_held(sink, Some(store.clone()));
            for i in 1..=3u64 {
                tee.send(("a1".to_owned(), said(&format!("m{i}"), i, "x"))).await?;
            }
            for i in 1..=3u64 {
                let (id, u) = out.recv().await?;
                assert_eq!(id, "a1");
                assert!(matches!(u, Update::Events { events } if events.first().map(|e| e.seq) == Some(i)));
            }
            store.sync()?;
            assert_eq!(store.kept("a1", 10)?.map(|k| k.events.len()), Some(3));
            Ok(())
        })
    }

    #[test]
    fn inbox_commit_advances_grown_and_notifies_watchers_and_failed_apply_returns_false() -> anyhow::Result<()> {
        let (_dir, store) = scratch()?;
        anyhow::ensure!(store.grown() == 0, "fresh store starts at 0 grown bytes");
        let watch = store.watch();
        let tx = kiln_seams::records::Tx {
            conds: Vec::new(),
            writes: vec![kiln_seams::records::Write::Put {
                family: "inbox".into(),
                key: b"sess-1/msg-1".to_vec(),
                value: b"durable-inbox-payload".to_vec(),
            }],
        };
        let store_c = store.clone();
        let committed = crate::rt::block_on(async move { store_c.inbox_commit(tx, vec!["sess-1".into()], None).await })?;
        anyhow::ensure!(committed.is_ok(), "inbox_commit must succeed: {committed:?}");
        anyhow::ensure!(store.grown() > 0, "inbox-only commit must advance Store::grown() so Shipper replicates it");
        // The watcher must be notified by the inbox-only commit (one stored permit).
        let notified = crate::rt::block_on(async move { Ok(crate::rt::timeout(Duration::from_millis(200), watch.notified()).await.is_ok()) })?;
        anyhow::ensure!(notified, "inbox-only commit must notify store watchers");

        // A failing engine must surface failure from put_wait rather than silently claiming success.
        struct FailingApply {
            inner: Box<dyn Engine>,
        }
        impl Engine for FailingApply {
            fn id(&self) -> String { self.inner.id() }
            fn restorable(&mut self, s: &str, l: usize) -> anyhow::Result<Option<Kept>> { self.inner.restorable(s, l) }
            fn apply(&mut self, _rows: &[Row]) -> anyhow::Result<()> { anyhow::bail!("injected disk error") }
            fn kept(&mut self, s: &str, l: usize) -> anyhow::Result<Option<Kept>> { self.inner.kept(s, l) }
            fn events(&mut self, s: &str, b: Option<u64>, l: usize) -> anyhow::Result<Vec<EventRow>> { self.inner.events(s, b, l) }
            fn thread(&mut self, s: &str, p: &str, b: Option<u64>, l: usize) -> anyhow::Result<Vec<EventRow>> { self.inner.thread(s, p, b, l) }
            fn search_some(&mut self, q: &Query, f: Option<SearchFrom>, r: usize, w: usize) -> anyhow::Result<(Vec<EventRow>, Option<SearchFrom>)> { self.inner.search_some(q, f, r, w) }
            fn changes(&mut self, f: u64, m: usize, k: bool, i: bool) -> anyhow::Result<Changes> { self.inner.changes(f, m, k, i) }
            fn take(&mut self, p: &str, m: Option<&str>, f: u64, b: &Changes) -> anyhow::Result<Took> { self.inner.take(p, m, f, b) }
            fn peer(&mut self, p: &str) -> anyhow::Result<u64> { self.inner.peer(p) }
            fn peers(&mut self) -> anyhow::Result<Vec<(String, u64, i64)>> { self.inner.peers() }
            fn marks(&mut self, s: &str) -> anyhow::Result<Vec<Mark>> { self.inner.marks(s) }
            fn record(&mut self, s: &str, src: &str, f: u64, l: usize) -> anyhow::Result<Vec<(u64, String)>> { self.inner.record(s, src, f, l) }
            fn unended(&mut self, since: i64) -> anyhow::Result<Vec<Unended>> { self.inner.unended(since) }
            fn ended(&mut self, after: (i64, &str), l: usize) -> anyhow::Result<Vec<(String, i64)>> { self.inner.ended(after, l) }
            fn squeeze_some(&mut self, l: usize) -> anyhow::Result<bool> { self.inner.squeeze_some(l) }
            fn take_copy(&mut self, p: &str, f: u64, b: &Changes) -> anyhow::Result<Took> { self.inner.take_copy(p, f, b) }
            fn end_copy(&mut self) -> anyhow::Result<usize> { self.inner.end_copy() }
            fn is_empty(&mut self) -> anyhow::Result<bool> { self.inner.is_empty() }
            fn top(&mut self) -> u64 { self.inner.top() }
            fn prune_some(&mut self, b: i64, l: usize) -> anyhow::Result<usize> { self.inner.prune_some(b, l) }
            fn compact_some(self: Box<Self>, _mf: u64, _sb: usize) -> anyhow::Result<(Box<dyn Engine>, Compacting)> { Ok((self, Compacting::Done { before: 0, after: 0 })) }
            fn look(&mut self, c: bool) -> anyhow::Result<Look> { self.inner.look(c) }
        }
        let dir2 = tempfile::tempdir()?;
        let failing = Store::start(Box::new(FailingApply { inner: Box::new(super::super::turso::Turso::open(&dir2.path().join(super::super::FILE))?) }), Upkeep::default())?;
        let ok = failing.put_wait(rows::of("a1", &said("m1", 1, "cannot drop silently"), crate::util::now_ms()));
        anyhow::ensure!(!ok, "put_wait must return false when engine.apply fails");
        Ok(())
    }

    #[test]
    fn inbox_ops_jump_ahead_of_queued_row_bursts_without_starvation() -> anyhow::Result<()> {
        let (_dir, store) = scratch()?;
        // Flood the writer channel with 500 separate row batches (far more than one drain slice),
        // then immediately submit an inbox commit + linearizable read.
        for i in 0..500u64 {
            store.put(rows::of("noisy", &said(&format!("e-{i}"), i + 1, "bulk stream line"), crate::util::now_ms()));
        }
        let store_c = store.clone();
        let (committed, read_back) = crate::rt::block_on(async move {
            let tx = kiln_seams::records::Tx {
                conds: Vec::new(),
                writes: vec![kiln_seams::records::Write::Put {
                    family: "inbox".into(),
                    key: b"sess-prio/msg-1".to_vec(),
                    value: b"urgent".to_vec(),
                }],
            };
            let rev = store_c.inbox_commit(tx, vec!["sess-prio".into()], None).await?;
            let got = store_c.inbox_get("inbox".into(), b"sess-prio/msg-1".to_vec()).await?;
            anyhow::Ok((rev, got))
        })?;
        anyhow::ensure!(committed.is_ok(), "inbox_commit failed under row burst: {committed:?}");
        anyhow::ensure!(read_back.as_ref().map(|(v, _)| v.as_slice()) == Some(b"urgent".as_slice()), "linearizable inbox_get missed priority commit: {read_back:?}");
        store.sync()?;
        anyhow::ensure!(store.kept("noisy", 600)?.map(|k| k.events.len()) == Some(500), "all 500 bulk rows must still be durably committed");
        Ok(())
    }
}
