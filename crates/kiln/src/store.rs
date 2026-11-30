//! Durable state in SQLite (WAL), with no lock between its callers (goal 5 of the API runtime
//! program, plan 01a1a59c2aae): what may write goes as a message to the one connection that writes,
//! owned by a thread of its own ([`Store::call`]), which commits the calls waiting for it together
//! (a group: one transaction, each call in a savepoint of its own); and a read takes a read-only
//! connection of its own on the blocking pool ([`Store::read`]), so reads run side by side, with each
//! other and with the writer, and never wait behind a write. The WAL is checkpointed on a thread of
//! its own, off the writer's. The async runtime is never stalled by disk I/O. Logs are *not* stored
//! here (see `logs.rs`).

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::pipeline::PlannedJob;

pub mod capture;
pub mod group;
pub mod indexes;
pub mod learner;
pub mod migrations;
pub mod runs;
mod storage;

#[derive(Clone)]
pub struct Store {
    inner: Arc<Inner>,
    /// A test build's store whose calls run on the calling task, each after yielding once
    /// ([`Store::in_memory_inline`]): what kiln-sim's models drive under their seeded scheduler, a
    /// crash able to come at each call's wait.
    #[cfg(test)]
    inline: Option<Arc<parking_lot::Mutex<Connection>>>,
}

/// The store's writer, its readers, and with the cluster group what its writes go through.
struct Inner {
    /// The one connection that writes, and the watch its hook writes into, owned by their thread.
    writer: Writer,
    /// What its committed writes have changed, a table at a time ([`Changes`]).
    changes: Arc<Changes>,
    /// The calls and reads it's been asked for ([`Store::asked`]).
    asked: std::sync::atomic::AtomicU64,
    /// Read-only connections to the database's file, for [`Store::read`]; `None` for a store in
    /// memory, whose one connection is the writer's.
    reads: Option<Reads>,
    group: Option<Arc<group::Group>>,
    /// The database's file, with the cluster group (a learner's copy is made from it).
    path: Option<std::path::PathBuf>,
    /// A folder of its own, removed with the store (tests through the group, [`Store::in_memory`]).
    scratch: Option<std::path::PathBuf>,
    /// Its revocations as last read, with their stamp (`crate::identities::revoked`; goal 9, plan 01a1a87b2cec
    /// step 5): none until a check of a custody record first reads them.
    revoked: arc_swap::ArcSwapOption<crate::identities::Revoked>,
    /// Its index migrations not built yet ([`Store::build_indexes`]).
    builds: indexes::Builds,
}

impl Drop for Inner {
    fn drop(&mut self) {
        // The writer's thread ends with its connection, and the readers' close: then the group's
        // thread and connections, then the folder.
        self.writer.stop();
        self.reads.take();
        if let Some(dir) = self.scratch.take() {
            self.group.take();
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// What the writer's thread is sent.
enum Errand {
    /// A call that may write ([`Store::call`]; `local`, [`Store::call_local`]: past the cluster group),
    /// run in its turn in the transaction of the group of calls it's committed with, in a savepoint of
    /// its own ([`Writing::group`]).
    Call { call: Box<dyn Call>, local: bool },
    /// What runs by itself, outside any transaction, once the calls sent before it are committed:
    /// [`Store::now`], and a read of a store in memory, whose one connection is the writer's.
    Alone(Box<dyn FnOnce(&mut Connection) + Send>),
}

/// A job, with when it was sent.
type Sent = (Errand, Instant);

/// A call to the writer's thread, with its caller's answer.
trait Call: Send {
    /// Runs it on `conn`: what it returned kept for its caller until its group's commit is known.
    fn run(self: Box<Self>, conn: &mut Connection) -> Ran;
    /// Answers it without running it: why not.
    fn refuse(self: Box<Self>, why: &anyhow::Error);
}

/// `f`, and where its caller waits for what it returned ([`Store::write`]).
struct Asked<F, R> {
    f: F,
    answer: futures::channel::oneshot::Sender<anyhow::Result<R>>,
}

impl<F, R> Call for Asked<F, R>
where
    F: FnOnce(&mut Connection) -> anyhow::Result<R> + Send + 'static,
    R: Send + 'static,
{
    fn run(self: Box<Self>, conn: &mut Connection) -> Ran {
        let Asked { f, answer } = *self;
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(conn))) {
            Ok(out) => Ran {
                kept: true,
                tell: Box::new(move |told: Told| {
                    let _ = answer.send(told.answer(out));
                }),
            },
            // A call that panics answers with an error, what it wrote taken back; the writer goes on.
            Err(_) => Ran {
                kept: false,
                tell: Box::new(move |_: Told| {
                    let _ = answer.send(Err(anyhow::anyhow!("a store call panicked")));
                }),
            },
        }
    }

    fn refuse(self: Box<Self>, why: &anyhow::Error) {
        let Asked { answer, .. } = *self;
        let _ = answer.send(Err(anyhow::anyhow!("{why:#}")));
    }
}

/// What a call did in its group: whether what it wrote stays (it returned, `Ok` or `Err`, and keeps
/// what it wrote as it left it, as calls always have) or is taken back (it panicked), and how its
/// caller is told once its group's commit is known.
struct Ran {
    kept: bool,
    tell: Tell,
}

/// How a call's caller is told, once its group's commit is known.
type Tell = Box<dyn FnOnce(Told) + Send>;

/// How a call's group ended for it.
enum Told {
    /// Committed: it's answered with what it returned.
    Committed,
    /// What it wrote is gone, for this: one that returned `Ok` is answered with it, one that failed
    /// with its own error.
    Lost(Arc<anyhow::Error>),
}

impl Told {
    fn answer<R>(self, out: anyhow::Result<R>) -> anyhow::Result<R> {
        match (self, out) {
            (Told::Committed, out) | (Told::Lost(_), out @ Err(_)) => out,
            (Told::Lost(why), Ok(_)) => Err(anyhow::anyhow!("{why:#}")),
        }
    }
}

/// How large a group of calls the writer commits together may grow (goal 5, plan 01a1a59c2aae):
/// calls join it while they wait, up to these.
#[derive(Clone, Copy, Debug)]
struct Bounds {
    /// Calls, at most.
    calls: usize,
    /// How long its calls may run before it commits: none joins past it.
    time: Duration,
}

impl Bounds {
    const DEFAULT: Bounds = Bounds { calls: GROUP_CALLS, time: GROUP_TIME };
}

/// A group's calls, at most: the cluster log takes each changed call's change as an entry of its
/// own, from a queue of `group::QUEUED` places (past them `group::Group::append` waits), so a group
/// within it hands its changes over without waiting on room its own changes take, when the log has
/// kept up with the groups before.
const GROUP_CALLS: usize = group::QUEUED;

/// How long a group's calls may run before it commits: goal 10's bar, a millisecond (plan
/// 01a1a87b2dae step 1; docs/runtime-lab.md): the most a call's answer waits, past its own run, for
/// the calls grouped after it (but the one running as the bar passes), where alone it waited for
/// none of them.
const GROUP_TIME: Duration = Duration::from_millis(1);

/// The one connection that writes, owned by a thread of its own (`kiln-store`): every call that may
/// write comes to it as a message, in order, and runs in its turn, as SQLite takes one writer at a
/// time, and the calls waiting are committed together ([`Writing::group`]). Its callers wait for
/// their answer, not on a lock: a thread preempted while it holds the connection is this one, which
/// no shard ever is.
struct Writer {
    tx: Option<std::sync::mpsc::Sender<Sent>>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// The groups of calls it committed, and what it and its WAL's checkpoints' thread share, with one.
    #[cfg(test)]
    seen: (Arc<AtomicU64>, Option<Arc<Checkpointing>>),
}

/// How many statements a connection that writes keeps prepared (rusqlite's cache, 16 by default): a busy
/// server's writer runs some 46 of them, the capture of each table a write touches through the cluster
/// group, and the trail's, custody's and the records seam's own, which 16 can't hold, so a quarter were
/// compiled again as they came round (the DB query audit, 2026-11-06, a busy server's mix simulated: 73%
/// found at 16, all at 48; 1-13 us to compile each on kiln's SQLite, 1.7-25 KB held each, some 230 KB
/// for all 46).
pub(crate) const WRITER_STATEMENTS: usize = 64;

/// How many statements a read connection keeps prepared (rusqlite's cache, 16 by default): kiln's reads
/// cache some 40 statements of their own (the scheduler's, the stats', the trail's, Review's, the goal
/// driver's, the land queue's), which take turns at each of the pool's connections and so would each be
/// compiled again past 16 (the DB query audit, 2026-11-06: 15 of the hottest held already, the last
/// day's figures' five left uncompiled for want of room, 55 us a read to compile).
pub(crate) const READER_STATEMENTS: usize = 64;

/// The most a statement kiln keeps prepared holds, in bytes, for the store's bound on what its
/// connections' statements hold (`crate::memory::owners::SQLITE`): the largest kiln caches measured
/// 25 KB, v1's waiting jobs' 17.5 KB, most 2-10 KB (the DB query audit, 2026-11-05 and -06, on kiln's
/// SQLite, `SQLITE_DBSTATUS_STMT_USED` before and after each is prepared).
pub(crate) const STATEMENT_BYTES: usize = 32 << 10;

impl Writer {
    fn start(writing: Writing) -> anyhow::Result<Self> {
        // Unbounded, and bounded by its callers (goal 11, plan 01a1a87b2e56 step 3): every call is waited
        // for by whoever sent it ([`Store::write`], [`Store::now`]), so it holds at most one call for each
        // task or thread waiting on the store, each the closure that caller would hold anyway, moved here
        // rather than copied. Its count is on `/metrics` (`crate::pool_health`'s store queue).
        let (tx, rx) = std::sync::mpsc::channel::<Sent>();
        #[cfg(test)]
        let seen = (Arc::clone(&writing.committed), writing.checkpoints.as_ref().map(|c| Arc::clone(&c.shared)));
        let thread = std::thread::Builder::new().name("kiln-store".to_owned()).spawn(move || writing.run(&rx)).context("start the store's writer")?;
        Ok(Self {
            tx: Some(tx),
            thread: Some(thread),
            #[cfg(test)]
            seen,
        })
    }

    /// Sends `job` to the thread: counted as waiting until the thread takes it (what goal 6's detector
    /// reads of the writer's backlog, `crate::pool_health::queues`).
    fn send(&self, job: Errand) -> bool {
        crate::pool_health::store_write_queued(1);
        let sent = self.tx.as_ref().is_some_and(|tx| tx.send((job, Instant::now())).is_ok());
        if !sent {
            crate::pool_health::store_write_queued(-1);
        }
        sent
    }

    /// Whether its thread runs, taking calls: what `/readyz` reads of the store without sending it one (goal 6, plan
    /// 01a1a59c2abe step 3).
    fn running(&self) -> bool {
        self.tx.is_some() && self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    /// Ends its thread once the calls sent are done (on the thread itself, as the last of a store
    /// a call held goes: it ends as that call's group is committed).
    fn stop(&mut self) {
        self.tx.take();
        if let Some(t) = self.thread.take()
            && t.thread().id() != std::thread::current().id()
        {
            let _ = t.join();
        }
    }
}

/// The writer's thread's own: its connection; with the cluster group, the watch on what its calls
/// write and the group; what its commits change; and its WAL's checkpoints.
struct Writing {
    // The connection first: it goes before the watch its hook writes into.
    conn: Counted,
    watch: Option<capture::Watch>,
    group: Option<Arc<group::Group>>,
    changes: Arc<Changes>,
    /// Calls committed in groups (a store that writes); else each by itself as it comes, outside
    /// any transaction: a replica's, which only reads (its learner writes the file, and a transaction
    /// here would hold the learner's writes off).
    grouped: bool,
    bounds: Bounds,
    /// Its WAL's checkpoints, on a thread of their own (a database in a file).
    checkpoints: Option<Checkpoints>,
    committed: Arc<AtomicU64>,
}

/// What one call of a group came to ([`Writing::one`]).
enum Came {
    /// Run, and kept or taken back: told once its group's commit is known.
    Ran(Done),
    /// Not run: its savepoint couldn't be opened (told so already).
    Refused,
    /// The group's transaction ended inside it, or its savepoint couldn't be closed: what the calls
    /// before it wrote may be gone with it. SQLite rolls a transaction back itself on a few errors
    /// (the disk full, an I/O error, memory short: https://www.sqlite.org/lang_transaction.html,
    /// "Response To Errors Within A Transaction").
    Ended(Tell, Arc<anyhow::Error>),
}

/// A call run in its group, waiting for the group's commit.
struct Done {
    tell: Tell,
    /// Through the cluster group, its change as it left the rows it touched (none past the group,
    /// or taken back).
    change: Option<capture::Change>,
    /// Taken back for this (its change couldn't be read for the log): told so whatever the commit.
    lost: Option<Arc<anyhow::Error>>,
    /// It changed rows past the cluster group, which moves every table's count ([`Changes::anything`]).
    moved: bool,
}

impl Writing {
    /// The writer of `conn`, in groups within `bounds`; `wal`, the database's file, whose WAL its own
    /// thread then checkpoints ([`Checkpoints`]).
    fn new(conn: Connection, watch: Option<capture::Watch>, group: Option<Arc<group::Group>>, changes: Arc<Changes>, bounds: Bounds, wal: Option<&Path>) -> Self {
        let checkpoints = wal.and_then(|path| match Checkpoints::start(&conn, path) {
            Ok(c) => c,
            Err(e) => {
                // SQLite's own then, in the writer's commits, as before.
                tracing::warn!(error = %format!("{e:#}"), "kiln.db's WAL is checkpointed in its writer's commits: its own thread couldn't start");
                None
            }
        });
        // The writer keeps more statements prepared than rusqlite's 16: its hot ones cycle through more than that (the DB
        // query audit, 2026-11-06: 73% of a busy mix's calls found theirs prepared, 100% with 64).
        conn.set_prepared_statement_cache_capacity(WRITER_STATEMENTS);
        Writing { conn: Counted::new(conn, WRITER_STATEMENTS), watch, group, changes, grouped: true, bounds, checkpoints, committed: Arc::default() }
    }

    /// A replica's writer: each call by itself, outside any transaction (above).
    fn alone(conn: Connection, changes: Arc<Changes>) -> Self {
        conn.set_prepared_statement_cache_capacity(WRITER_STATEMENTS);
        Writing { conn: Counted::new(conn, WRITER_STATEMENTS), watch: None, group: None, changes, grouped: false, bounds: Bounds::DEFAULT, checkpoints: None, committed: Arc::default() }
    }

    fn run(mut self, rx: &std::sync::mpsc::Receiver<Sent>) {
        // A job taken while a group gathered calls, to run once it's committed.
        let mut held: Option<Sent> = None;
        loop {
            let (job, sent) = match held.take() {
                Some(next) => next,
                None => match rx.recv() {
                    Ok(next) => {
                        crate::pool_health::store_write_queued(-1);
                        next
                    }
                    Err(_) => break,
                },
            };
            match job {
                Errand::Alone(f) => self.alone_job(f, sent),
                Errand::Call { call, local } if self.grouped => held = self.group(call, local, sent, rx),
                Errand::Call { call, local } => self.by_itself(call, local, sent),
            }
        }
    }

    /// A job that runs by itself, outside any transaction (the calls before it committed).
    fn alone_job(&mut self, f: Box<dyn FnOnce(&mut Connection) + Send>, sent: Instant) {
        let began = Instant::now();
        // Its own panic is its caller's (`Store::now`, `Store::alone`): this only keeps the writer going.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&mut self.conn.conn)));
        self.conn.look();
        crate::pool_health::store_write(began.saturating_duration_since(sent), began.elapsed());
    }

    /// A call by itself, outside any transaction, as it comes (a replica's writer).
    fn by_itself(&mut self, call: Box<dyn Call>, local: bool, sent: Instant) {
        let began = Instant::now();
        let before = self.conn.conn.total_changes();
        let ran = call.run(&mut self.conn.conn);
        if !local && self.conn.conn.total_changes() != before {
            self.changes.anything();
        }
        (ran.tell)(Told::Committed);
        self.conn.look();
        crate::pool_health::store_write(began.saturating_duration_since(sent), began.elapsed());
    }

    /// Runs `first` and the calls waiting after it as one group (goal 5, plan 01a1a59c2aae): one
    /// transaction, each call in a savepoint of its own ([`Writing::one`]), committed once
    /// ([`Writing::commit`]), its callers told then, in turn. A call joins while it waits and the group
    /// is within its [`Bounds`]; a job met among them that runs alone is given back, to run once the
    /// group is committed. They run in the order they were sent, each seeing what those before it
    /// wrote, as one at a time.
    fn group(&mut self, first: Box<dyn Call>, local: bool, sent: Instant, rx: &std::sync::mpsc::Receiver<Sent>) -> Option<Sent> {
        // IMMEDIATE: the write lock now, so what a call reads is what it writes over (a transaction
        // that read first would be refused its write had another connection, the cluster group's,
        // committed meanwhile).
        if let Err(e) = self.conn.conn.execute_batch("BEGIN IMMEDIATE") {
            first.refuse(&anyhow::Error::from(e).context("kiln.db's writer couldn't begin a transaction"));
            return None;
        }
        let began = Instant::now();
        let (mut done, mut taken, mut after) = (Vec::new(), 0usize, None);
        let mut next = Some((first, local, sent));
        while let Some((call, local, sent)) = next.take() {
            taken += 1;
            let started = Instant::now();
            let step = self.one(call, local);
            crate::pool_health::store_write(started.saturating_duration_since(sent), started.elapsed());
            match step {
                Came::Ran(d) => done.push(d),
                Came::Refused => {}
                Came::Ended(tell, why) => {
                    self.abandon(done, tell, why);
                    return None;
                }
            }
            if taken >= self.bounds.calls || began.elapsed() >= self.bounds.time {
                break;
            }
            match rx.try_recv() {
                Ok((Errand::Call { call, local }, sent)) => {
                    crate::pool_health::store_write_queued(-1);
                    next = Some((call, local, sent));
                }
                Ok(other) => {
                    crate::pool_health::store_write_queued(-1);
                    after = Some(other);
                }
                Err(_) => {}
            }
        }
        self.commit(done);
        after
    }

    /// One call of a group, in a savepoint of its own: kept as it left it (it returned, `Ok` or `Err`,
    /// as calls always have), or taken back (it panicked; or, through the cluster group, its change
    /// can't be read for the log). Only it: the calls around it stand as they are.
    fn one(&mut self, call: Box<dyn Call>, local: bool) -> Came {
        let conn = &mut self.conn.conn;
        if let Err(e) = conn.execute_batch("SAVEPOINT kiln_call") {
            call.refuse(&anyhow::Error::from(e).context("a store call's savepoint couldn't be opened"));
            return Came::Refused;
        }
        let watch = if local { None } else { self.watch.as_ref() };
        if let Some(w) = watch {
            w.begin();
        }
        // Past the cluster group (a store without it), a call that changed rows moves every table's
        // count; through it, its rows say which tables (`Writing::commit`); a local one moves none.
        let counts = !local && self.watch.is_none();
        let before = conn.total_changes();
        let ran = call.run(conn);
        let change = watch.map(|w| w.end(conn));
        let moved = counts && conn.total_changes() != before;
        if conn.is_autocommit() {
            return Came::Ended(ran.tell, Arc::new(anyhow::anyhow!("kiln.db's transaction ended inside a store call grouped with this one: SQLite rolls one back itself on a few errors (the disk full, an I/O error, memory short)")));
        }
        let (change, lost) = match change {
            Some(Ok(c)) => (Some(c), None),
            Some(Err(e)) => (None, Some(Arc::new(e))),
            None => (None, None),
        };
        let keep = ran.kept && lost.is_none();
        if let Err(e) = conn.execute_batch(if keep { "RELEASE kiln_call" } else { "ROLLBACK TO kiln_call; RELEASE kiln_call" }) {
            return Came::Ended(ran.tell, Arc::new(anyhow::Error::from(e).context("a store call's savepoint couldn't be closed")));
        }
        Came::Ran(Done { tell: ran.tell, change: change.filter(|_| keep), lost, moved: keep && moved })
    }

    /// Commits a group: through the cluster group, each changed call's change numbered in turn, the
    /// last number kept with the commit; then, committed, the tables they touched moved ([`Changes`]),
    /// the changes handed to the log in their turn, and each caller told, in turn. A commit that fails
    /// takes every call of the group with it, each told why.
    fn commit(&mut self, mut done: Vec<Done>) {
        let began = Instant::now();
        let calls = done.len();
        let mut numbered = Vec::new();
        match self.keep(&mut done, &mut numbered) {
            Ok(()) => {
                // Committed: the tables its rows are in have changed (goal 10, plan 01a1a87b2dae step 2).
                self.changes.touched(numbered.iter().flat_map(|(_, c): &(u64, capture::Change)| c.rows.iter()).map(|r| match r {
                    capture::Row::Gone { table, .. } | capture::Row::Kept { table, .. } => table.as_str(),
                }));
                if done.iter().any(|d| d.moved) {
                    self.changes.anything();
                }
                if let Some(g) = &self.group {
                    for (seq, change) in numbered {
                        g.append(seq, change);
                    }
                }
                // Counted before its callers are told: one told its group committed finds it counted (counted
                // after, a caller that looked as soon as it was answered found the count from before under load:
                // "the calls waiting were one group, not 0").
                self.committed.fetch_add(1, Ordering::Relaxed);
                for d in done {
                    (d.tell)(d.lost.map_or(Told::Committed, Told::Lost));
                }
                crate::pool_health::store_commit(calls, began.elapsed());
            }
            Err(e) => {
                if !self.conn.conn.is_autocommit() {
                    let _ = self.conn.conn.execute_batch("ROLLBACK");
                }
                let why = Arc::new(e.context(format!("kiln.db didn't commit a group of {calls} store calls")));
                tracing::error!(error = %format!("{why:#}"), "kiln.db's writer lost a group of calls");
                for d in done {
                    (d.tell)(Told::Lost(d.lost.unwrap_or_else(|| Arc::clone(&why))));
                }
            }
        }
        self.conn.look();
        self.checkpoint_due();
    }

    /// The group's transaction committed: through the cluster group with its changes numbered into
    /// `numbered` (an empty one takes no number, as a call that wrote nothing never has).
    fn keep(&mut self, done: &mut [Done], numbered: &mut Vec<(u64, capture::Change)>) -> anyhow::Result<()> {
        if let Some(g) = &self.group {
            let mut seq = g.next_seq();
            for d in done.iter_mut() {
                if let Some(change) = d.change.take().filter(|c| !c.is_empty()) {
                    numbered.push((seq, change));
                    seq = seq.saturating_add(1);
                }
            }
            if let Some((last, _)) = numbered.last() {
                self.conn.conn.execute(&format!("UPDATE {} SET seq = ?1 WHERE one = 1", group::STATE), [i64::try_from(*last)?])?;
            }
        }
        self.conn.conn.execute_batch("COMMIT")?;
        Ok(())
    }

    /// Gives up a group whose transaction ended inside a call (`tell` its caller's), or that the
    /// writer lost track of: rolled back if it's still open, and each call told what it wrote is gone.
    fn abandon(&mut self, done: Vec<Done>, tell: Tell, why: Arc<anyhow::Error>) {
        if !self.conn.conn.is_autocommit() {
            let _ = self.conn.conn.execute_batch("ROLLBACK");
        }
        tracing::error!(error = %format!("{why:#}"), calls = done.len() + 1, "kiln.db's writer gave up a group of calls");
        for d in done {
            (d.tell)(Told::Lost(d.lost.unwrap_or_else(|| Arc::clone(&why))));
        }
        tell(Told::Lost(why));
        self.conn.look();
    }

    /// After a commit: the pages it wrote to the WAL counted, and the checkpoints' thread asked for one
    /// at their mark; and with the WAL grown past [`WAL_BOUND`] frames without starting over, a
    /// checkpoint here, between two groups, so the next starts it over ([`Checkpoints`]).
    fn checkpoint_due(&mut self) {
        let Some(ck) = self.checkpoints.as_mut() else { return };
        ck.written = ck.written.saturating_add(capture::pages_written(&self.conn.conn));
        if ck.written >= ck.mark {
            ck.written = 0;
            ck.ask();
        }
        if ck.shared.long.load(Ordering::Acquire) {
            let began = Instant::now();
            match checkpoint(&self.conn.conn) {
                Ok((false, _)) => ck.shared.long.store(false, Ordering::Release),
                // The checkpoints' thread is at it: tried again after the next group.
                Ok((true, _)) => {}
                Err(e) => tracing::warn!(error = %e, "kiln.db's writer couldn't checkpoint its WAL"),
            }
            ck.shared.inline.fetch_add(1, Ordering::Relaxed);
            crate::pool_health::store_checkpoint(true, began.elapsed());
        }
    }
}

/// The WAL's checkpoints on a thread of their own (`kiln-store-ckpt`), off the writer's (goal 5, plan
/// 01a1a59c2aae). SQLite runs one inside the commit that takes the WAL past `wal_autocheckpoint`
/// pages (1,000 unless set: https://www.sqlite.org/wal.html#automatic_checkpoint): it copies them
/// into the database and syncs both files (`synchronous = NORMAL`:
/// https://www.sqlite.org/pragma.html#pragma_synchronous), and every call waiting behind that commit
/// waits for it too. The writer's connection has that off, and asks this thread at the same mark,
/// counting the pages its commits write to the WAL.
///
/// A checkpoint beside a writer that doesn't stop copies what the WAL held as it began, and the WAL
/// starts over only when a write begins with all of it copied
/// (https://www.sqlite.org/wal.html#avoiding_excessively_large_wal_files). When it has grown past
/// [`WAL_BOUND`] frames without starting over, the writer checkpoints once itself, between two groups,
/// so the next starts it over.
struct Checkpoints {
    /// `wal_autocheckpoint` as the writer's connection had it: the pages written between two.
    mark: u64,
    /// Pages the writer wrote to the WAL since it last asked for one.
    written: u64,
    shared: Arc<Checkpointing>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// What the writer and its WAL's checkpoints' thread share.
#[derive(Default)]
struct Checkpointing {
    /// A checkpoint asked for.
    asked: AtomicBool,
    /// Explicit WAL truncation requested (used on idle lulls / tests).
    truncate_requested: AtomicBool,
    stop: AtomicBool,
    /// The WAL held [`WAL_BOUND`] frames or more as the last checkpoint ended: it hasn't started over.
    long: AtomicBool,
    /// Checkpoints the thread ran, the writer's own, and WAL truncations completed.
    ran: AtomicU64,
    inline: AtomicU64,
    truncated: AtomicU64,
}

/// The WAL's frames past which the writer checkpoints itself ([`Checkpoints`]): SQLite's wal-index
/// finds a page's frame in hash tables of 4,096 frames each (`HASHTABLE_NPAGE` in sqlite3.c;
/// https://www.sqlite.org/walformat.html#the_wal_index_file_format), looking through them newest
/// first, all of them for a page the WAL doesn't hold: past one, every such read looks in two.
const WAL_BOUND: i64 = 4096;
/// Maximum WAL file size SQLite retains after checkpointing (`PRAGMA journal_size_limit`, 64 MiB).
const WAL_JOURNAL_SIZE_LIMIT: i64 = 67_108_864;
/// Active WAL byte threshold above which the checkpoint thread attempts an immediate `TRUNCATE`
/// checkpoint instead of waiting for an idle lull (32 MiB).
const WAL_TRUNCATE_THRESHOLD: u64 = 33_554_432;
/// Idle lull duration after the last checkpoint before truncating a non-empty `-wal` back to 0.
const WAL_IDLE_TRUNCATE: Duration = Duration::from_secs(30);

fn wal_path_for(path: &Path) -> std::path::PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push("-wal");
    std::path::PathBuf::from(os)
}

impl Checkpoints {
    /// The checkpoints of the WAL of the database at `path`, which `writer` writes, at the mark its
    /// connection had: none when it had them off or isn't in WAL mode. Its own are off from then on.
    fn start(writer: &Connection, path: &Path) -> anyhow::Result<Option<Self>> {
        let wal = writer.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))?.eq_ignore_ascii_case("wal");
        let mark: i64 = writer.query_row("PRAGMA wal_autocheckpoint", [], |r| r.get(0))?;
        let mark = u64::try_from(mark).unwrap_or(0);
        if !wal || mark == 0 {
            return Ok(None);
        }
        let conn = Connection::open(path).with_context(|| format!("open {} to checkpoint it", path.display()))?;
        // As the writer's: the WAL synced before a checkpoint and the database after, with bounded
        // journal size limit and short busy timeout so TRUNCATE checkpoints never stall the writer.
        conn.execute_batch(&format!(
            "PRAGMA synchronous = NORMAL; PRAGMA journal_size_limit = {WAL_JOURNAL_SIZE_LIMIT}; PRAGMA busy_timeout = 50;"
        ))?;
        let shared = Arc::new(Checkpointing::default());
        let wal_path = wal_path_for(path);
        let thread = {
            let shared = Arc::clone(&shared);
            std::thread::Builder::new()
                .name("kiln-store-ckpt".to_owned())
                .spawn(move || checkpointing(Counted::new(conn, 0), wal_path, &shared))
                .context("start kiln.db's checkpoints")?
        };
        let checkpoints = Self { mark, written: 0, shared, thread: Some(thread) };
        writer.execute_batch("PRAGMA wal_autocheckpoint = 0")?;
        // Counted from here: what opening the store wrote (its schema, its migrations) isn't the
        // writer's (the first checkpoint comes `mark` pages on).
        capture::pages_written(writer);
        Ok(Some(checkpoints))
    }

    fn ask(&self) {
        self.shared.asked.store(true, Ordering::Release);
        if let Some(t) = &self.thread {
            t.thread().unpark();
        }
    }
}

impl Drop for Checkpoints {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            t.thread().unpark();
            let _ = t.join();
        }
    }
}

/// The checkpoints' thread: one `PASSIVE` checkpoint each time it's asked, plus `TRUNCATE` when
/// `-wal` grows past [`WAL_TRUNCATE_THRESHOLD`] or after an idle lull of [`WAL_IDLE_TRUNCATE`]
/// so `kiln.db-wal` shrinks cleanly back to 0.
fn checkpointing(mut conn: Counted, wal_path: std::path::PathBuf, s: &Checkpointing) {
    let mut needs_truncate = false;
    let mut idle_since: Option<Instant> = None;
    while !s.stop.load(Ordering::Acquire) {
        let asked = s.asked.swap(false, Ordering::AcqRel);
        let truncate_now = s.truncate_requested.swap(false, Ordering::AcqRel);
        if asked {
            let began = Instant::now();
            match checkpoint(&conn) {
                Ok((false, frames)) => s.long.store(frames >= WAL_BOUND, Ordering::Release),
                // Another was running (the writer's own past the bound).
                Ok((true, _)) => {}
                Err(e) => tracing::warn!(error = %e, "kiln.db's WAL couldn't be checkpointed"),
            }
            let wal_len = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
            if wal_len >= WAL_TRUNCATE_THRESHOLD {
                match checkpoint_truncate(&conn) {
                    Ok((false, _)) => {
                        s.long.store(false, Ordering::Release);
                        s.truncated.fetch_add(1, Ordering::Relaxed);
                        let after = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
                        needs_truncate = after > 0;
                        idle_since = needs_truncate.then(Instant::now);
                    }
                    Ok((true, _)) => {
                        needs_truncate = true;
                        idle_since = Some(Instant::now());
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "kiln.db's WAL couldn't be truncated");
                        needs_truncate = true;
                        idle_since = Some(Instant::now());
                    }
                }
            } else if wal_len > 0 {
                needs_truncate = true;
                idle_since = Some(Instant::now());
            } else {
                needs_truncate = false;
                idle_since = None;
            }
            conn.look();
            s.ran.fetch_add(1, Ordering::Relaxed);
            crate::pool_health::store_checkpoint(false, began.elapsed());
            continue;
        }
        if truncate_now {
            match checkpoint_truncate(&conn) {
                Ok((false, _)) => {
                    s.long.store(false, Ordering::Release);
                    s.truncated.fetch_add(1, Ordering::Relaxed);
                    let after = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
                    needs_truncate = after > 0;
                    idle_since = needs_truncate.then(Instant::now);
                }
                Ok((true, _)) => {
                    needs_truncate = true;
                    idle_since = Some(Instant::now());
                }
                Err(e) => tracing::warn!(error = %e, "kiln.db's WAL couldn't be truncated"),
            }
            conn.look();
            continue;
        }
        if needs_truncate {
            let since = *idle_since.get_or_insert_with(Instant::now);
            let elapsed = since.elapsed();
            if elapsed >= WAL_IDLE_TRUNCATE {
                let wal_len = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
                if wal_len == 0 {
                    needs_truncate = false;
                    idle_since = None;
                } else {
                    match checkpoint_truncate(&conn) {
                        Ok((false, _)) => {
                            s.long.store(false, Ordering::Release);
                            s.truncated.fetch_add(1, Ordering::Relaxed);
                            let after = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
                            needs_truncate = after > 0;
                            idle_since = needs_truncate.then(Instant::now);
                        }
                        Ok((true, _)) => {
                            idle_since = Some(Instant::now());
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "kiln.db's WAL idle truncate failed");
                            idle_since = Some(Instant::now());
                        }
                    }
                    conn.look();
                }
                continue;
            }
            std::thread::park_timeout(WAL_IDLE_TRUNCATE.saturating_sub(elapsed));
            continue;
        }
        std::thread::park();
    }
}

/// A checkpoint of as much of the WAL as no read still needs, waiting for no one (`PASSIVE`, as
/// SQLite's own are): whether another was running (and this one didn't), and the frames the WAL holds.
fn checkpoint(c: &Connection) -> rusqlite::Result<(bool, i64)> {
    c.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| Ok((r.get::<_, i64>(0)? != 0, r.get(1)?)))
}

/// Truncating WAL checkpoint (`TRUNCATE`): checkpoints all frames and shrinks `kiln.db-wal` back to
/// 0 bytes once no active reader holds an older snapshot.
fn checkpoint_truncate(c: &Connection) -> rusqlite::Result<(bool, i64)> {
    c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| Ok((r.get::<_, i64>(0)? != 0, r.get(1)?)))
}

/// What SQLite counts beside each cached page's own bytes, at most (`sqlite3PagerMemUsed`): its `PgHdr`, the
/// btree's `MemPage` and five pointers: 256 bytes on a 64-bit machine (what
/// `memory::owners::tests::g11_s3_a_cached_pages_header_is_within_the_bound` measures), and room for a
/// wider one.
const PAGE_HEADER: i64 = 512;

/// A connection's share of the most SQLite's page caches hold, in bytes (goal 11, plan 01a1a87b2e56 step 3;
/// the caches share one group, so a connection may hold more while others hold less, the sum bounded): its
/// main database's `cache_size` pages (or, negative, that many KiB of pages: SQLite's default, -2000, about
/// 2 MB; https://www.sqlite.org/pragma.html#pragma_cache_size), each with its header ([`PAGE_HEADER`]), and
/// its pager's own buffer and record, a page each at most; then as much again for a temp database, which a
/// statement may make (its cache as large). What `SQLITE_DBSTATUS_CACHE_USED` counts.
pub(crate) fn cache_bound(c: &Connection) -> usize {
    let page: i64 = c.query_row("PRAGMA page_size", [], |r| r.get(0)).unwrap_or(0).max(1);
    let size: i64 = c.query_row("PRAGMA cache_size", [], |r| r.get(0)).unwrap_or(0);
    let pages = if size < 0 { size.saturating_neg().saturating_mul(1024) / page } else { size };
    let one = pages.saturating_mul(page.saturating_add(PAGE_HEADER)).saturating_add(page.saturating_mul(2));
    usize::try_from(one.saturating_mul(2)).unwrap_or(0)
}

/// A connection, its page cache and its prepared statements counted on `/metrics`
/// (`crate::memory::owners::SQLITE`): what they held when last looked at, after each use, and their bound
/// ([`cache_bound`], and `statements` of [`STATEMENT_BYTES`] each: as many as rusqlite's cache of it
/// keeps), both given back as it closes.
struct Counted {
    conn: Connection,
    held: usize,
    bound: usize,
}

impl Counted {
    fn new(conn: Connection, statements: usize) -> Self {
        let bound = cache_bound(&conn).saturating_add(statements.saturating_mul(STATEMENT_BYTES));
        crate::memory::owners::SQLITE.bound_add(bound);
        let mut c = Self { conn, held: 0, bound };
        c.look();
        c
    }

    /// Its cache and statements counted as they are now.
    fn look(&mut self) {
        let now = capture::cache_used(&self.conn).saturating_add(capture::statements_used(&self.conn));
        if now >= self.held {
            crate::memory::owners::SQLITE.add(now - self.held);
        } else {
            crate::memory::owners::SQLITE.sub(self.held - now);
        }
        self.held = now;
    }
}

impl std::ops::Deref for Counted {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        &self.conn
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        crate::memory::owners::SQLITE.sub(self.held);
        crate::memory::owners::SQLITE.bound_sub(self.bound);
    }
}

/// A level's time before it first ended (`Level::ended_ms`).
const NEVER: u64 = u64::MAX;

/// One level of [`Reads`]' reads at once: the `n`-th read running beside `n - 1` others reaches level `n`, which
/// place `n - 1`'s connection serves (goal 11's audit, row B17). What's learned of it from the reads' own times, in
/// milliseconds since the places were made.
struct Level {
    /// When the reads at once last fell below it, so that its quiet began: [`NEVER`] before it first ended.
    ended_ms: AtomicU64,
    /// One past the longest it was quiet before reads came back to it: 0 while none has come back. What its
    /// connection is kept open across.
    back_ms: AtomicU64,
}

impl Level {
    fn new() -> Self {
        Self { ended_ms: AtomicU64::new(NEVER), back_ms: AtomicU64::new(0) }
    }

    /// The longest it was quiet before reads came back to it, in milliseconds: none while none has.
    fn back(&self) -> Option<u64> {
        self.back_ms.load(Ordering::Acquire).checked_sub(1)
    }
}

/// Read-only connections to the database's file ([`Store::read`]), each taken by one read at a time
/// and given back as it ends: a place each for those not in use, as many as the blocking pool's
/// `store` share runs reads at once. One taken when none is free (a read past them) is opened then.
///
/// A read takes the connection of the lowest place that has one, and one given back takes the lowest
/// place free, so the `n`-th read at once is served by place `n - 1` ([`Level`]). Each connection holds
/// kiln.db's whole schema parsed besides its page cache (604 KB for its 202 tables and 283 indexes, and 62
/// KB more opened: SQLite 3.51 on a lab round's kiln.db, `sqlite3_memory_used`), and a read past the open
/// connections opens one and parses the schema again: 2.0 ms at the median of 30 on fedora, on the read's
/// own job (goal 11, plan 01a1a87b2e56 step 5). So the connections a level of reads comes back to stay open
/// (goal 11's audit, row B17: a reopen's 2.0 ms is latency, which no memory is saved at): each level learns,
/// from the reads' own times, the longest it was quiet before reads came back to it, and its connection is
/// kept for as long as its quiet is within that. What's kept is the floor: every level up to the highest
/// still expected back. Above it a read giving its connection back closes the highest place's (one a read,
/// never place 0's, a lone read's), off the read's path ([`close`]). A level that has never come back is kept
/// as long as the reads at any level have ever stayed away and come back, and while none has, it's kept: nothing
/// says yet that it won't be needed. A level that comes back after a quiet longer than it ever had costs that
/// read an open, once, and is kept across such quiets from then on.
struct Reads {
    path: std::path::PathBuf,
    /// A connection not in use, if any, each a lock-free queue of one.
    places: Box<[concurrent_queue::ConcurrentQueue<Counted>]>,
    /// One a place.
    levels: Box<[Level]>,
    /// The reads running now.
    busy: std::sync::atomic::AtomicUsize,
    /// When the places were made: what the levels' times count from.
    made: Instant,
    /// Connections opened, all told.
    opened: AtomicU64,
}

impl Reads {
    fn new(path: &Path) -> Self {
        Self::with_places(path, crate::rt::profile().pool.1.max(1))
    }

    fn with_places(path: &Path, places: usize) -> Self {
        let places = places.max(1);
        Self {
            path: path.to_path_buf(),
            places: (0..places).map(|_| concurrent_queue::ConcurrentQueue::bounded(1)).collect(),
            levels: (0..places).map(|_| Level::new()).collect(),
            busy: std::sync::atomic::AtomicUsize::new(0),
            made: Instant::now(),
            opened: AtomicU64::new(0),
        }
    }

    /// Milliseconds since the places were made, short of [`NEVER`].
    fn now_ms(&self) -> u64 {
        u64::try_from(self.made.elapsed().as_millis()).unwrap_or(NEVER).min(NEVER - 1)
    }

    fn take(&self) -> anyhow::Result<Counted> {
        self.take_at(self.now_ms())
    }

    /// A connection for a read beginning at `now`: the lowest place's, else one opened. The read reaches the
    /// level of the reads running with it, which, back after a quiet, learns how long it can be away.
    fn take_at(&self, now: u64) -> anyhow::Result<Counted> {
        let reached = self.busy.fetch_add(1, Ordering::AcqRel);
        if let Some(level) = self.levels.get(reached) {
            let ended = level.ended_ms.load(Ordering::Acquire);
            if ended != NEVER {
                level.back_ms.fetch_max(now.saturating_sub(ended).saturating_add(1), Ordering::AcqRel);
            }
        }
        if let Some(c) = self.places.iter().find_map(|place| place.pop().ok()) {
            return Ok(c);
        }
        self.open().inspect_err(|_| self.end(now))
    }

    fn open(&self) -> anyhow::Result<Counted> {
        let c = Connection::open(&self.path).with_context(|| format!("open {}", self.path.display()))?;
        c.execute_batch("PRAGMA query_only = ON; PRAGMA busy_timeout = 5000; PRAGMA temp_store = MEMORY;")?;
        self.opened.fetch_add(1, Ordering::Relaxed);
        c.set_prepared_statement_cache_capacity(READER_STATEMENTS);
        Ok(Counted::new(c, READER_STATEMENTS))
    }

    /// A read ending at `now`: the level of the reads that ran with it ends.
    fn end(&self, now: u64) {
        let running = self.busy.fetch_sub(1, Ordering::AcqRel);
        if let Some(level) = running.checked_sub(1).and_then(|at| self.levels.get(at)) {
            level.ended_ms.store(now, Ordering::Release);
        }
    }

    fn give(&self, c: Counted, reuse: bool) {
        self.give_at(c, reuse, self.now_ms());
    }

    /// `c` back from a read ending at `now`, its cache counted as the read left it, in the lowest place free;
    /// closed where none is free, or where the read left it inside a transaction (not `reuse`d). Then the
    /// connection of a level past the floor, if one is ([`Reads::sweep`]), closed. Every close is off the read's
    /// path ([`close`]).
    fn give_at(&self, mut c: Counted, reuse: bool, now: u64) {
        self.end(now);
        if reuse {
            c.look();
            if let Some(past) = self.put(c) {
                close(past);
            }
        } else {
            close(c);
        }
        if let Some(stale) = self.sweep(now) {
            close(stale);
        }
    }

    /// `c` into the lowest place free; given back where every place holds one.
    fn put(&self, mut c: Counted) -> Option<Counted> {
        for place in self.places.iter() {
            match place.push(c) {
                Ok(()) => return None,
                Err(full) => c = full.into_inner(),
            }
        }
        Some(c)
    }

    /// The connection of the highest place that holds one, taken out to be closed, where its level is past the
    /// floor at `now`: no read reaches it now, and it has been quiet longer than its bound ([`Reads::bound`]).
    /// Place 0's, a lone read's, is never taken, and none where the level has no bound yet.
    fn sweep(&self, now: u64) -> Option<Counted> {
        let (at, place) = self.places.iter().enumerate().skip(1).rev().find(|(_, place)| !place.is_empty())?;
        if self.busy.load(Ordering::Acquire) > at {
            return None;
        }
        let ended = self.levels.get(at)?.ended_ms.load(Ordering::Acquire);
        let bound = self.bound(at)?;
        if ended == NEVER || now.saturating_sub(ended) <= bound {
            return None;
        }
        place.pop().ok()
    }

    /// How long the level at `at` may be quiet with its connection kept, in milliseconds: the longest it was
    /// quiet before reads came back to it; for a level none came back to yet, the longest any level was. None
    /// while no level has come back.
    fn bound(&self, at: usize) -> Option<u64> {
        self.levels.get(at)?.back().or_else(|| self.levels.iter().filter_map(Level::back).max())
    }

    /// The connections open and not in use.
    #[cfg(test)]
    fn kept(&self) -> usize {
        self.places.iter().filter(|place| !place.is_empty()).count()
    }
}

/// `c` closed off the read that let it go: SQLite frees its schema and cache on a job of the blocking pool's
/// own, so no read's answer waits for it (goal 11's audit, row B17); where the pool takes no job, here.
fn close(c: Counted) {
    let _ = hyper_rt::blocking::run(crate::rt::SHARE_FS, move || drop(c));
}

/// An inline store's call yields once first (the wait a crash can come at, [`Store::in_memory_inline`]).
#[cfg(test)]
async fn yield_once() {
    let mut yielded = false;
    futures::future::poll_fn(|cx| {
        if std::mem::replace(&mut yielded, true) {
            return std::task::Poll::Ready(());
        }
        cx.waker().wake_by_ref();
        std::task::Poll::Pending
    })
    .await;
}

/// A read on a connection that also writes (a store in memory's one): read-only while `f` runs, as a
/// read connection is, so a read that would write is refused here as it is there.
fn read_on<R>(c: &Connection, f: impl FnOnce(&Connection) -> anyhow::Result<R>) -> anyhow::Result<R> {
    struct Writable<'c>(&'c Connection);
    impl Drop for Writable<'_> {
        fn drop(&mut self) {
            let _ = self.0.execute_batch("PRAGMA query_only = OFF");
        }
    }
    c.execute_batch("PRAGMA query_only = ON")?;
    let _after = Writable(c);
    in_snapshot(c, f)
}

/// Runs `f` in one read transaction: every statement it makes sees the database as one write left
/// it, as when a call held the store's one connection (WAL: a write committed meanwhile isn't seen).
fn in_snapshot<R>(c: &Connection, f: impl FnOnce(&Connection) -> anyhow::Result<R>) -> anyhow::Result<R> {
    c.execute_batch("BEGIN")?;
    let out = f(c);
    let ended = c.execute_batch(if out.is_ok() { "COMMIT" } else { "ROLLBACK" });
    match (out, ended) {
        (Ok(v), Ok(())) => Ok(v),
        (Ok(_), Err(e)) => Err(e.into()),
        (Err(e), _) => Err(e),
    }
}

/// Tables this node keeps for itself: its log search index, built from its own logs, with
/// `ci_log_pending` and `ci_log_cursor`, which only this node writes; and its audit log's search, built
/// from audit2 (`crate::audit::keep_search`). Written with [`Store::call_local`], past the cluster group;
/// a write through the group must not touch them.
pub const LOCAL: &[&str] = &[
    "ci_log_indexed",
    "ci_log_index_data",
    "ci_log_index_idx",
    "ci_log_index_content",
    "ci_log_index_docsize",
    "ci_log_index_config",
    "ci_log_pending",
    "ci_log_cursor",
    "audit2_indexed",
    "audit2_search_data",
    "audit2_search_idx",
    "audit2_search_docsize",
    "audit2_search_config",
];

/// Writes a copy of the database at `db` to `dest`, from one snapshot of it: every table but this
/// node's own ([`LOCAL`]) and the virtual ones (its log and audit searches), each row with its rowid, then
/// their indexes, triggers and views. Only what replicates is read: a log search of gigabytes stays
/// where it is.
fn copy_tables(db: &Path, dest: &Path) -> anyhow::Result<()> {
    std::fs::remove_file(dest).ok();
    if let Some(d) = dest.parent() {
        std::fs::create_dir_all(d)?;
    }
    let src = Connection::open(db)?;
    let kept = |name: &str, sql: &str| !name.starts_with("sqlite_") && !LOCAL.contains(&name) && !sql.to_ascii_uppercase().starts_with("CREATE VIRTUAL TABLE");
    // What there is, as of the snapshot the rows are read in.
    let schema = |c: &Connection| -> rusqlite::Result<Vec<(String, String, String, String)>> {
        let mut st = c.prepare("SELECT type, name, tbl_name, sql FROM main.sqlite_schema WHERE sql IS NOT NULL ORDER BY rowid")?;
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect()
    };
    let (page_size, user_version): (i64, i64) = (src.query_row("PRAGMA page_size", [], |r| r.get(0))?, src.query_row("PRAGMA user_version", [], |r| r.get(0))?);
    let tables: Vec<(String, String)> = schema(&src)?.into_iter().filter(|(kind, name, _, sql)| kind == "table" && kept(name, sql)).map(|(_, name, _, sql)| (name, sql)).collect();
    {
        let d = Connection::open(dest)?;
        d.execute_batch(&format!("PRAGMA page_size = {page_size}; PRAGMA journal_mode = OFF; PRAGMA synchronous = OFF; PRAGMA user_version = {user_version};"))?;
        for (_, sql) in &tables {
            d.execute_batch(sql)?;
        }
    }
    src.execute("ATTACH DATABASE ?1 AS copy", [dest.to_string_lossy()])?;
    src.execute_batch("PRAGMA copy.journal_mode = OFF; PRAGMA copy.synchronous = OFF; BEGIN")?;
    let copied = (|| -> anyhow::Result<Vec<(String, String, String, String)>> {
        // In the snapshot: the schema again, so what's created after is what the rows were read with.
        let objects = schema(&src)?;
        let known = capture::copy_columns(&src)?;
        for (name, _) in &tables {
            let (cols, own_rowids) = known.get(name).with_context(|| format!("table {name}"))?;
            // Rows keep their rowids: kiln reads them (runs' are GitHub's ids, jobs' order legs).
            let cols = if *own_rowids { format!("rowid, {}", cols.join(", ")) } else { cols.join(", ") };
            let q = name.replace('"', "\"\"");
            src.execute(&format!("INSERT INTO copy.\"{q}\" ({cols}) SELECT {cols} FROM main.\"{q}\""), [])?;
        }
        // AUTOINCREMENT's counters as kiln.db has them: the inserts above left one for every such
        // table, empty or not.
        if src.query_row("SELECT COUNT(*) FROM copy.sqlite_schema WHERE name = 'sqlite_sequence'", [], |r| r.get::<_, i64>(0))? > 0 {
            src.execute_batch("DELETE FROM copy.sqlite_sequence")?;
            let local = LOCAL.iter().map(|t| format!("'{t}'")).collect::<Vec<_>>().join(", ");
            src.execute_batch(&format!("INSERT INTO copy.sqlite_sequence SELECT * FROM main.sqlite_sequence WHERE name NOT IN ({local})"))?;
        }
        Ok(objects)
    })();
    let objects = match copied {
        Ok(o) => {
            src.execute_batch("COMMIT")?;
            o
        }
        Err(e) => {
            src.execute_batch("ROLLBACK").ok();
            return Err(e);
        }
    };
    src.execute_batch("DETACH DATABASE copy")?;
    let names: std::collections::HashSet<&str> = tables.iter().map(|(n, _)| n.as_str()).collect();
    let d = Connection::open(dest)?;
    // P2: no journal and no sync, as the passes above. Each connection sets them (they're its own, not the file's), or
    // each index, trigger and view is a commit with fsyncs of its own: 19 s a copy on a busy disk (2026-11-23). The copy
    // counts for nothing until `group::stand` makes it durable, all of it at once.
    d.execute_batch("PRAGMA journal_mode = OFF; PRAGMA synchronous = OFF;")?;
    for (kind, _, table, sql) in &objects {
        if kind == "view" || (kind != "table" && names.contains(table.as_str())) {
            d.execute_batch(sql)?;
        }
    }
    d.execute_batch("PRAGMA journal_mode = DELETE; PRAGMA synchronous = FULL;")?;
    Ok(())
}

/// A transaction that nests: a SQLite savepoint. At the top it opens one as `BEGIN DEFERRED`
/// would; inside another (the one a write runs in while the cluster group takes it, docs/p2p.md
/// P1) it becomes part of that. [`Tx::commit`] keeps what it did; dropped without, it's undone.
pub struct Tx<'c> {
    conn: &'c Connection,
    open: bool,
}

/// Opens a [`Tx`] on `conn`: what every write that needs its statements together uses, rather than
/// rusqlite's transactions, which can't be opened inside another.
pub fn tx(conn: &Connection) -> rusqlite::Result<Tx<'_>> {
    conn.execute_batch("SAVEPOINT kiln_tx")?;
    Ok(Tx { conn, open: true })
}

impl Tx<'_> {
    /// Keeps what it did: commits it at the top, makes it part of the one around it inside one.
    pub fn commit(mut self) -> rusqlite::Result<()> {
        self.open = false;
        self.conn.execute_batch("RELEASE kiln_tx")
    }
}

impl Drop for Tx<'_> {
    fn drop(&mut self) {
        if self.open {
            let _ = self.conn.execute_batch("ROLLBACK TO kiln_tx; RELEASE kiln_tx");
        }
    }
}

impl std::ops::Deref for Tx<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        self.conn
    }
}

/// `f` with the connection of a store whose calls run inline ([`Store::in_memory_inline`]): when it
/// changed rows, every table's count moves ([`Changes`]), its rows not told apart.
#[cfg(test)]
fn counted<R>(conn: &mut Connection, changes: &Changes, f: impl FnOnce(&mut Connection) -> anyhow::Result<R>) -> anyhow::Result<R> {
    let before = conn.total_changes();
    let out = f(conn);
    if conn.total_changes() != before {
        changes.anything();
    }
    out
}

/// What the store's committed writes have changed, a count for each table they touched (goal 10, plan
/// 01a1a87b2dae step 2): what a read keeps in memory of some tables (`crate::reads::Kept`: the plans'
/// list, the goal stacks) answers only while their count is the one it was made at, and is made again,
/// off the request path, once it moves. A write through the cluster group says which tables it
/// touched (its captured rows); any other that changed rows ([`Store::open`], a store in memory) moves
/// every table's count. Moved by the writer's thread alone, after the write commits; read without a
/// lock.
#[derive(Default)]
pub struct Changes {
    /// Each table's count, swapped in whole as one moves (one thread moves them).
    tables: arc_swap::ArcSwap<std::collections::HashMap<Arc<str>, u64>>,
    /// Writes that didn't say which tables they touched: every table's count moves with them.
    any: std::sync::atomic::AtomicU64,
    /// Each told after every committed write that touched one of its tables, or said none ([`Changes::watch`]).
    watches: arc_swap::ArcSwap<Vec<(Box<[Arc<str>]>, Arc<crate::rt::Notify>)>>,
}

impl Changes {
    /// Where `tables` stand: a count that moves with each committed write that touched one of them.
    pub fn of(&self, tables: &[&str]) -> u64 {
        let counts = self.tables.load();
        tables.iter().fold(self.any.load(std::sync::atomic::Ordering::Acquire), |n, t| n.wrapping_add(counts.get(*t).copied().unwrap_or(0)))
    }

    /// Told after every committed write that touches one of `tables`, or says none: a wait for their rows to change,
    /// at the write (goal 9, plan 01a1a87b2cec step 5: the scheduler, for the jobs, looked every second; the plans'
    /// driver, for its runs, every two).
    pub fn watch(&self, tables: &[&str]) -> Arc<crate::rt::Notify> {
        let told = Arc::new(crate::rt::Notify::new());
        let tables: Box<[Arc<str>]> = tables.iter().map(|t| Arc::from(*t)).collect();
        self.watches.rcu(|w| {
            let mut w = Vec::clone(w);
            w.push((tables.clone(), Arc::clone(&told)));
            w
        });
        told
    }

    /// One committed write's tables (each as often as its rows name it).
    fn touched<'a>(&self, tables: impl IntoIterator<Item = &'a str>) {
        let mut tables = tables.into_iter().peekable();
        if tables.peek().is_none() {
            return;
        }
        let before = self.tables.load_full();
        let mut counts = std::collections::HashMap::clone(&before);
        for t in tables {
            match counts.get_mut(t) {
                Some(n) => *n = n.wrapping_add(1),
                None => {
                    counts.insert(Arc::from(t), 1);
                }
            }
        }
        self.tables.store(Arc::new(counts));
        let now = self.tables.load();
        for (tables, told) in self.watches.load().iter() {
            if tables.iter().any(|t| now.get(&**t) != before.get(&**t)) {
                told.notify();
            }
        }
    }

    /// A committed write that changed rows without saying which tables they're in.
    fn anything(&self) {
        self.any.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        for (_, told) in self.watches.load().iter() {
            told.notify();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(rename = "RunStatus"))]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pending,
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
    Skipped,
    TimedOut,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Skipped => "skipped",
            Self::TimedOut => "timed_out",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "queued" => Self::Queued,
            "running" => Self::Running,
            "succeeded" => Self::Succeeded,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            "skipped" => Self::Skipped,
            "timed_out" => Self::TimedOut,
            _ => Self::Pending,
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Cancelled | Self::Skipped | Self::TimedOut
        )
    }

    pub fn is_success(self) -> bool {
        matches!(self, Self::Succeeded | Self::Skipped)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Repo {
    pub id: String,
    /// `owner/name`.
    pub name: String,
    pub clone_url: String,
    pub branches: Vec<String>,
    pub poll_seconds: u32,
    pub enabled: bool,
    pub created_at: i64,
    pub last_polled_at: Option<i64>,
    pub last_error: Option<String>,
    /// `upstream` (kiln follows `clone_url`) or `native` (kiln hosts it, docs/ci.md W14-R01).
    #[serde(default = "upstream")]
    pub mode: String,
    /// A native repository's trunk when it was made.
    #[serde(default)]
    pub default_branch: Option<String>,
    /// A native repository's upstream, its trunk pushed there after each land (W14-R01).
    #[serde(default)]
    pub mirror: Option<String>,
}

fn upstream() -> String {
    "upstream".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Run {
    pub id: String,
    pub repo_id: String,
    pub repo_name: String,
    pub number: i64,
    pub pipeline: String,
    pub event: String,
    pub branch: String,
    pub sha: String,
    pub message: String,
    pub author: String,
    pub status: Status,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub error: Option<String>,
    pub concurrency_group: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Job {
    pub id: String,
    pub run_id: String,
    pub key: String,
    pub display: String,
    pub status: Status,
    pub labels: Vec<String>,
    pub needs: Vec<String>,
    pub agent: Option<String>,
    pub executor: Option<String>,
    pub attempt: u32,
    pub queued_at: Option<i64>,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    pub peak_rss: Option<u64>,
    pub cpu_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub spec: Option<PlannedJob>,
    pub steps: Vec<Step>,
    /// A CI matrix leg's values, by axis: where it sits in its job's grid on the run graph
    /// (docs/ci.md W21-R04).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional, type = "Record<string, unknown>"))]
    pub matrix: Option<serde_json::Value>,
    /// Where a person's retry asked it to run (docs/ci.md W05-R28).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<kiln_ci::sched::Placement>,
    /// Paused since then (unix seconds; docs/ci.md W26-R22): waiting, it isn't dispatched; running,
    /// it's frozen where it runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub paused_at: Option<i64>,
    /// How long it was paused before, all told: its time limit didn't run then.
    #[serde(default, skip)]
    #[cfg_attr(test, ts(skip))]
    pub paused_ms: i64,
}

impl Job {
    /// How long it has been paused, all told, the while it is now included (seconds).
    pub fn paused_s(&self, now: i64) -> i64 {
        self.paused_ms / 1000 + self.paused_at.map_or(0, |at| (now - at).max(0))
    }
}

/// What v1's scheduler reads each turn ([`Store::scheduling`]), as one read saw the store.
#[derive(Debug, Clone, Default)]
pub struct Scheduling {
    /// The v1 jobs waiting for an agent, oldest first (the CI engine's legs are its dispatcher's): a run of
    /// a concurrency group waits while an older run of the group is active, one of a group at a time.
    pub queued: Vec<Job>,
    /// How many v1 jobs run.
    pub running: i64,
    /// The runs of the waiting jobs that have a spec, by id: a run that's gone isn't here.
    pub runs: std::collections::HashMap<String, Run>,
}

/// A v1 job running past its time limit ([`Store::timed_out`]): its id, its runner, and its limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimedOut {
    pub id: String,
    pub agent: Option<String>,
    pub minutes: i64,
}

/// One of a run's jobs as Pause and Resume see it (docs/ci.md W26-R22).
#[derive(Debug, Clone)]
pub struct PauseTarget {
    pub id: String,
    pub key: String,
    pub status: Status,
    pub agent: Option<String>,
    pub paused_at: Option<i64>,
    /// The CI engine's leg, not v1's job.
    pub engine: bool,
}

/// What [`Store::retry_job`] did (docs/ci.md W05-R28).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobRetry {
    /// Its new attempt, and the jobs that need it sent back to wait for it.
    Again { run: String, attempt: u32, waiting: Vec<String> },
    NoSuchJob,
    /// Why it can't run again now.
    Refused(String),
}

/// What [`Store::cancel_jobs`] did to one job (docs/ci.md W26-R21).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobCancel {
    Cancelled,
    NoSuchJob,
    /// Why it wasn't cancelled: it had finished.
    Refused(String),
}

/// What [`Store::cancel_jobs`] did: each job named and what became of it; the ones that were
/// running, with the runner each ran on, to be told to stop; and the jobs skipped because a job
/// they need was cancelled.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobsCancelled {
    pub jobs: Vec<(String, JobCancel)>,
    pub running: Vec<(String, Option<String>)>,
    pub skipped: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(rename = "JobStep"))]
pub struct Step {
    pub idx: u32,
    pub name: String,
    pub status: Status,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub exit_code: Option<i32>,
    /// The order it started in among the job's steps (CI legs; docs/ci.md W21).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub seq: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentRow {
    pub name: String,
    pub labels: Vec<String>,
    pub slots: u32,
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub version: String,
    pub ephemeral: bool,
    pub connected: bool,
    pub last_seen: i64,
    pub enrolled_at: i64,
}

pub(crate) const SCHEMA: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA checkpoint_fullfsync = ON;
PRAGMA temp_store = MEMORY;
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 5000;
PRAGMA journal_size_limit = 67108864;
CREATE TABLE IF NOT EXISTS repos (
  id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE, clone_url TEXT NOT NULL,
  branches TEXT NOT NULL DEFAULT '[]', poll_seconds INTEGER NOT NULL DEFAULT 60,
  enabled INTEGER NOT NULL DEFAULT 1, created_at INTEGER NOT NULL,
  last_polled_at INTEGER, last_error TEXT, etag TEXT
);
CREATE TABLE IF NOT EXISTS refs (
  repo_id TEXT NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
  name TEXT NOT NULL, sha TEXT NOT NULL, PRIMARY KEY (repo_id, name)
);
CREATE TABLE IF NOT EXISTS runs (
  id TEXT PRIMARY KEY, repo_id TEXT NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
  number INTEGER NOT NULL, pipeline TEXT NOT NULL, event TEXT NOT NULL, branch TEXT NOT NULL,
  sha TEXT NOT NULL, message TEXT NOT NULL DEFAULT '', author TEXT NOT NULL DEFAULT '',
  status TEXT NOT NULL, created_at INTEGER NOT NULL, started_at INTEGER, finished_at INTEGER,
  error TEXT, concurrency_group TEXT, UNIQUE (repo_id, number)
);
CREATE INDEX IF NOT EXISTS runs_created ON runs (created_at DESC);
CREATE INDEX IF NOT EXISTS runs_status ON runs (status);
CREATE TABLE IF NOT EXISTS jobs (
  id TEXT PRIMARY KEY, run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
  key TEXT NOT NULL, display TEXT NOT NULL, status TEXT NOT NULL, labels TEXT NOT NULL,
  needs TEXT NOT NULL, spec TEXT NOT NULL, agent TEXT, executor TEXT,
  attempt INTEGER NOT NULL DEFAULT 0, queued_at INTEGER, started_at INTEGER, finished_at INTEGER,
  exit_code INTEGER, error TEXT, peak_rss INTEGER, cpu_seconds REAL
);
CREATE INDEX IF NOT EXISTS jobs_run ON jobs (run_id);
CREATE INDEX IF NOT EXISTS jobs_status ON jobs (status);
CREATE TABLE IF NOT EXISTS steps (
  job_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE, idx INTEGER NOT NULL,
  name TEXT NOT NULL, status TEXT NOT NULL, started_at INTEGER, finished_at INTEGER,
  exit_code INTEGER, PRIMARY KEY (job_id, idx)
);
CREATE TABLE IF NOT EXISTS agents (
  name TEXT PRIMARY KEY, labels TEXT NOT NULL, slots INTEGER NOT NULL, hostname TEXT NOT NULL,
  os TEXT NOT NULL, arch TEXT NOT NULL, version TEXT NOT NULL, ephemeral INTEGER NOT NULL,
  connected INTEGER NOT NULL DEFAULT 0, last_seen INTEGER NOT NULL, enrolled_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS audit (
  id INTEGER PRIMARY KEY AUTOINCREMENT, ts INTEGER NOT NULL, actor TEXT NOT NULL,
  action TEXT NOT NULL, detail TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS kv (k TEXT PRIMARY KEY, v TEXT NOT NULL);
"#;

/// The least text after every text that starts with `prefix`, in SQLite's binary order (UTF-8's bytes,
/// the order of code points): `prefix` up to its last character that has a next one, that one as its
/// next. None for an empty prefix, or one of U+10FFFF alone, where every text from `prefix` on starts
/// with it.
fn prefix_end(prefix: &str) -> Option<String> {
    let mut chars: Vec<char> = prefix.chars().collect();
    while let Some(last) = chars.pop() {
        let next = if last == '\u{D7FF}' { Some('\u{E000}') } else { u32::from(last).checked_add(1).and_then(char::from_u32) };
        if let Some(next) = next {
            chars.push(next);
            return Some(chars.into_iter().collect());
        }
    }
    None
}

fn json<T: Serialize>(v: &T) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "null".to_owned())
}

fn from_json<T: for<'de> Deserialize<'de> + Default>(s: &str) -> T {
    serde_json::from_str(s).unwrap_or_default()
}

impl Store {
    /// The store at `path`, written to directly (no cluster group): tools that run with the server
    /// stopped, and setups that turn the group off (`[cluster] group = false`).
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        Self::open_with(path, None, Bounds::DEFAULT)
    }

    /// The store at `path` with its writes through the cluster group, its log in `cluster`
    /// (docs/p2p.md, P1). What the log holds past the database is replayed into it first.
    pub fn open_grouped(path: &Path, cluster: &Path) -> anyhow::Result<Self> {
        Self::open_with(path, Some(cluster), Bounds::DEFAULT)
    }

    /// [`Store::open`], or with `cluster` [`Store::open_grouped`], its writer's groups of calls
    /// within `bounds`.
    fn open_with(path: &Path, cluster: Option<&Path>, bounds: Bounds) -> anyhow::Result<Self> {
        let (conn, later) = Self::connect(path)?;
        let (group, watch) = match cluster {
            Some(cluster) => {
                let group = group::Group::open(path, cluster).context("the cluster group")?;
                (Some(Arc::new(group)), Some(capture::Watch::install(&conn, LOCAL)?))
            }
            None => (None, None),
        };
        let changes = Arc::<Changes>::default();
        let writer = Writer::start(Writing::new(conn, watch, group.clone(), Arc::clone(&changes), bounds, Some(path)))?;
        Ok(Self::of(Inner {
            changes,
            asked: AtomicU64::new(0),
            writer,
            reads: Some(Reads::new(path)),
            path: group.as_ref().map(|_| path.to_path_buf()),
            group,
            scratch: None,
            revoked: arc_swap::ArcSwapOption::empty(),
            builds: indexes::Builds::new(later),
        }))
    }

    /// A runner's replica of kiln.db (docs/p2p.md, P2), to read: its learner alone writes it, so
    /// this connection only reads (`query_only`), and the schema is the copy's, as the server made
    /// it.
    pub fn open_replica(path: &Path) -> anyhow::Result<Self> {
        let conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        conn.execute_batch("PRAGMA query_only = ON; PRAGMA busy_timeout = 5000;")?;
        let changes = Arc::<Changes>::default();
        let writer = Writer::start(Writing::alone(conn, Arc::clone(&changes)))?;
        Ok(Self::of(Inner { changes, asked: AtomicU64::new(0), writer, reads: Some(Reads::new(path)), group: None, path: None, scratch: None, revoked: arc_swap::ArcSwapOption::empty(), builds: indexes::Builds::default() }))
    }

    fn of(inner: Inner) -> Self {
        Self { inner: Arc::new(inner), #[cfg(test)] inline: None }
    }

    /// The connection that writes, its database migrated but for the index migrations, which come with it
    /// for the store's builder (`store::indexes`).
    fn connect(path: &Path) -> anyhow::Result<(Connection, Vec<indexes::Later>)> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d).with_context(|| format!("create {}", d.display()))?;
        }
        let mut conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        // Refused before anything is written: a newer kiln migrated it past what this one reads.
        migrations::check(&conn)?;
        conn.execute_batch(SCHEMA).context("apply schema")?;
        let (_, later) = migrations::apply(&mut conn).context("apply migrations")?;
        if !later.is_empty() {
            let names: Vec<&str> = later.iter().map(|l| l.migration.as_str()).collect();
            tracing::info!(migrations = ?names, indexes = later.iter().map(|l| l.indexes.len()).sum::<usize>(), "kiln.db: index migrations are built once kiln serves (store::indexes)");
        }
        Ok((conn, later))
    }

    /// A store of its own for tests: in memory, or with `KILN_STORE_GROUP=1` a database in a scratch
    /// folder with its writes through the cluster group, so the whole suite can run that way. Its tables
    /// empty and nothing served from it yet, its index migrations are built as it's made
    /// ([`Store::build_now`]).
    pub fn in_memory() -> anyhow::Result<Self> {
        if std::env::var("KILN_STORE_GROUP").is_ok_and(|v| v == "1") {
            let dir = std::env::temp_dir().join(format!("kiln-store-{}", crate::util::new_id()));
            let mut store = Self::open_grouped(&dir.join("kiln.db"), &dir.join("cluster"))?;
            if let Some(inner) = Arc::get_mut(&mut store.inner) {
                inner.scratch = Some(dir);
            }
            store.build_now()?;
            return Ok(store);
        }
        Self::memory(Bounds::DEFAULT)
    }

    /// A store in memory, its writer's groups of calls within `bounds`.
    fn memory(bounds: Bounds) -> anyhow::Result<Self> {
        let mut conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        let (_, later) = migrations::apply(&mut conn)?;
        let changes = Arc::<Changes>::default();
        let writer = Writer::start(Writing::new(conn, None, None, Arc::clone(&changes), bounds, None))?;
        let store = Self::of(Inner { changes, asked: AtomicU64::new(0), writer, reads: None, group: None, path: None, scratch: None, revoked: arc_swap::ArcSwapOption::empty(), builds: indexes::Builds::new(later) });
        store.build_now()?;
        Ok(store)
    }

    /// An in-memory store whose calls run on the calling task, each after yielding once: kiln-sim's
    /// models drive it under their seeded scheduler, so a crash can come at each call (CP-T6.1).
    /// Never the cluster group's, whatever `KILN_STORE_GROUP` says. Its connection is the calling
    /// task's while it runs a call, behind a lock only the simulation's one thread takes.
    #[cfg(test)]
    pub fn in_memory_inline() -> anyhow::Result<Self> {
        let mut conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        let (_, later) = migrations::apply(&mut conn)?;
        let idle = Connection::open_in_memory()?;
        let changes = Arc::<Changes>::default();
        let writer = Writer::start(Writing::new(idle, None, None, Arc::clone(&changes), Bounds::DEFAULT, None))?;
        let inner = Inner { changes, asked: AtomicU64::new(0), writer, reads: None, group: None, path: None, scratch: None, revoked: arc_swap::ArcSwapOption::empty(), builds: indexes::Builds::new(later) };
        let store = Self { inner: Arc::new(inner), inline: Some(Arc::new(parking_lot::Mutex::new(conn))) };
        store.build_now()?;
        Ok(store)
    }

    /// Run `f` with the connection, this thread waiting for it: for what's read once as the server
    /// starts, before anything else runs (a constructor that can't wait). Only reads: a write here
    /// would go past the cluster group. It runs by itself, outside any transaction, once the calls
    /// sent before it are committed.
    pub fn now<R: Send + 'static>(&self, f: impl FnOnce(&mut Connection) -> anyhow::Result<R> + Send + 'static) -> anyhow::Result<R> {
        #[cfg(test)]
        if let Some(c) = &self.inline {
            return f(&mut c.lock());
        }
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let job = Errand::Alone(Box::new(move |conn| {
            let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(conn))).unwrap_or_else(|_| Err(anyhow::anyhow!("a read of the store panicked")));
            let _ = tx.send(out);
        }));
        anyhow::ensure!(self.inner.writer.send(job), "the store's writer has stopped");
        rx.recv().map_err(|_| anyhow::anyhow!("the store's writer let a call go unanswered"))?
    }

    /// Whether this store's writes go through the cluster group.
    pub fn grouped(&self) -> bool {
        self.inner.group.is_some()
    }

    /// With the cluster group, where it stands: kiln.db's last write and the last entry applied.
    pub fn group_standing(&self) -> Option<(u64, u64)> {
        self.inner.group.as_deref().map(group::Group::standing)
    }

    /// The database's size on disk, with its write-ahead log (with the cluster group).
    pub fn file_bytes(&self) -> Option<u64> {
        let path = self.inner.path.as_ref()?;
        let wal = std::path::PathBuf::from(format!("{}-wal", path.display()));
        Some(std::fs::metadata(path).ok()?.len() + std::fs::metadata(wal).map_or(0, |m| m.len()))
    }

    /// The cluster group, with it: its messages to the runners' learners, and theirs to it.
    pub fn group(&self) -> Option<&group::Group> {
        self.inner.group.as_deref()
    }

    /// A copy of kiln.db for a runner's learner, written to `dest`: the database as it is now,
    /// standing at the group's last applied entry (every entry up to it is in it, and one after it
    /// the learner gets again is skipped by its `seq`), without this node's own tables.
    pub async fn copy_for_learner(&self, dest: std::path::PathBuf) -> anyhow::Result<()> {
        let (Some(g), Some(db)) = (&self.inner.group, self.inner.path.clone()) else { anyhow::bail!("kiln.db's writes don't go through the cluster group") };
        // Made once kiln.db's index migrations are built (`store::indexes`): a copy has its indexes, and
        // the learner, whose replica only the group's log writes, never builds one.
        self.indexes_built().await?;
        let (at, conf) = g.point();
        crate::rt::blocking(move || -> anyhow::Result<()> {
            copy_tables(&db, &dest)?;
            group::stand(&Connection::open(&dest)?, at, &conf)
        })
        .await?
    }

    /// Waits until every write so far is in the cluster group's log (tests; a clean stop).
    pub fn flush_group(&self) -> anyhow::Result<()> {
        match &self.inner.group {
            Some(g) => g.flush(),
            None => Ok(()),
        }
    }

    /// Runs `f` with the connection that writes, on its own thread, in its turn after the calls sent
    /// before it, and answers once it's committed: the calls waiting for the writer are committed
    /// together (goal 5, plan 01a1a59c2aae: one transaction, each call in a savepoint of its own, so
    /// one that panics is taken back alone; one that fails keeps what it wrote, as calls always have).
    /// With the cluster group, what `f` writes goes through it: the rows it touches are noted, and
    /// their state (its change) goes to the group's log with the write's number, which a restart
    /// replays. What only reads is [`Store::read`]'s, which never waits behind a write.
    pub async fn call<R, F>(&self, f: F) -> anyhow::Result<R>
    where
        F: FnOnce(&mut Connection) -> anyhow::Result<R> + Send + 'static,
        R: Send + 'static,
    {
        self.inner.asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        crate::reads::trace::asked();
        #[cfg(test)]
        if let Some(c) = &self.inline {
            yield_once().await;
            return counted(&mut c.lock(), &self.inner.changes, f);
        }
        self.write(false, f).await
    }

    /// Whether its writer's thread runs, taking calls (goal 6, plan 01a1a59c2abe step 3: `/readyz`, answered from
    /// what the server knows rather than a call sent through the writer, which waited behind every write before it).
    pub fn writer_running(&self) -> bool {
        self.inner.writer.running()
    }

    /// What its committed writes have changed, a table at a time (goal 10, plan 01a1a87b2dae step 2).
    pub fn changes(&self) -> &Changes {
        &self.inner.changes
    }

    /// Its revocations as last read, with their stamp (`crate::identities::revoked`), if they were.
    pub(crate) fn revoked_kept(&self) -> Option<Arc<crate::identities::Revoked>> {
        self.inner.revoked.load_full()
    }

    /// Keeps `revoked`, read just now, for the reads after it (`crate::identities::revoked_now`): what it kept before comes
    /// back, for its caller to let go of off the shards (every revocation, freed one by one where it's dropped).
    pub(crate) fn keep_revoked(&self, revoked: Arc<crate::identities::Revoked>) -> Option<Arc<crate::identities::Revoked>> {
        self.inner.revoked.swap(Some(revoked))
    }

    /// How many calls and reads it's been asked for, ever: what shows a read answered without it
    /// (goal 10, plan 01a1a87b2dae step 2, `api::tests::g10_s2_the_labs_reads_never_ask_the_store`).
    pub fn asked(&self) -> u64 {
        self.inner.asked.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Runs `f` with the connection that writes, past the cluster group: for this node's own tables
    /// ([`LOCAL`]).
    pub async fn call_local<R, F>(&self, f: F) -> anyhow::Result<R>
    where
        F: FnOnce(&mut Connection) -> anyhow::Result<R> + Send + 'static,
        R: Send + 'static,
    {
        self.inner.asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        crate::reads::trace::asked();
        #[cfg(test)]
        if let Some(c) = &self.inline {
            yield_once().await;
            return f(&mut c.lock());
        }
        self.write(true, f).await
    }

    /// Runs `f`, which only reads, with a read-only connection of its own on the blocking pool's
    /// `store` share, in one read transaction (its statements see the database as one write left it).
    /// Reads run side by side, with each other and with the writer, and none waits behind a write: a
    /// write committed before it begins is in what it sees. A store in memory has one connection, the
    /// writer's, which its reads take their turn at.
    pub async fn read<R, F>(&self, f: F) -> anyhow::Result<R>
    where
        F: FnOnce(&Connection) -> anyhow::Result<R> + Send + 'static,
        R: Send + 'static,
    {
        self.inner.asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        crate::reads::trace::asked();
        #[cfg(test)]
        if let Some(c) = &self.inline {
            yield_once().await;
            return read_on(&c.lock(), f);
        }
        if self.inner.reads.is_none() {
            return self.alone(move |conn| read_on(conn, f)).await;
        }
        let inner = self.inner.clone();
        crate::rt::blocking_in(crate::rt::SHARE_STORE, move || {
            let reads = inner.reads.as_ref().ok_or_else(|| anyhow::anyhow!("the store has no read connections"))?;
            let conn = reads.take()?;
            let out = in_snapshot(&conn, f);
            // One left inside a transaction (its end refused) is closed, not reused.
            let reuse = conn.is_autocommit();
            reads.give(conn, reuse);
            out
        })
        .await?
    }

    /// Sends `f` to the writer's thread, to run in its turn in a group of calls (`local`: past the
    /// cluster group), and waits for its answer: once its group is committed.
    async fn write<R, F>(&self, local: bool, f: F) -> anyhow::Result<R>
    where
        F: FnOnce(&mut Connection) -> anyhow::Result<R> + Send + 'static,
        R: Send + 'static,
    {
        let (answer, rx) = futures::channel::oneshot::channel();
        anyhow::ensure!(self.inner.writer.send(Errand::Call { call: Box::new(Asked { f, answer }), local }), "the store's writer has stopped");
        rx.await.map_err(|_| anyhow::anyhow!("the store's writer let a call go unanswered"))?
    }

    /// Sends `f` to the writer's thread to run by itself, outside any transaction, once the calls
    /// sent before it are committed (a read of a store in memory), and waits for its answer.
    async fn alone<R, F>(&self, f: F) -> anyhow::Result<R>
    where
        F: FnOnce(&mut Connection) -> anyhow::Result<R> + Send + 'static,
        R: Send + 'static,
    {
        let (tx, rx) = futures::channel::oneshot::channel();
        let job = Errand::Alone(Box::new(move |conn| {
            let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(conn))).unwrap_or_else(|_| Err(anyhow::anyhow!("a store call panicked")));
            let _ = tx.send(out);
        }));
        anyhow::ensure!(self.inner.writer.send(job), "the store's writer has stopped");
        rx.await.map_err(|_| anyhow::anyhow!("the store's writer let a call go unanswered"))?
    }

    /// Groups of calls its writer committed (goal 5, plan 01a1a59c2aae).
    #[cfg(test)]
    fn groups(&self) -> u64 {
        self.inner.writer.seen.0.load(Ordering::Relaxed)
    }

    /// What its writer and its WAL's checkpoints' thread share, with one (goal 5, plan 01a1a59c2aae).
    #[cfg(test)]
    fn checkpointing(&self) -> Option<&Checkpointing> {
        self.inner.writer.seen.1.as_deref()
    }

    /// Runners connected just before this server started: those still marked connected (a server
    /// that was killed didn't mark them gone), or gone within `within_s` (its shutdown, a restart).
    /// Not a job's own pod, which doesn't come back. Read before [`Store::recover`]; how many
    /// return is a deploy's check (`/healthz/server`).
    pub async fn runners_before(&self, within_s: i64) -> anyhow::Result<u64> {
        Ok(u64::try_from(self.runners_named_before(within_s).await?.len()).unwrap_or(u64::MAX))
    }

    /// [`Store::runners_before`]'s runners, by name: those that may come back as the server starts, which an attach to
    /// an agent session it has no copy of yet waits for (`crate::harness::returning`).
    pub async fn runners_named_before(&self, within_s: i64) -> anyhow::Result<Vec<String>> {
        let since = crate::util::now_unix() - within_s;
        self.read(move |c| {
            let mut q = c.prepare("SELECT name FROM agents WHERE ephemeral = 0 AND (connected = 1 OR last_seen >= ?1)")?;
            let names = q.query_map([since], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
            Ok(names)
        })
        .await
    }

    /// After a server restart every agent is marked disconnected until it reconnects. Running jobs
    /// are left alone: agents keep executing through a server outage and reclaim their jobs in
    /// `Hello`; whatever is not reclaimed within the grace period is requeued by the scheduler.
    /// Returns how many jobs are awaiting reclamation.
    pub async fn recover(&self) -> anyhow::Result<usize> {
        self.call(|c| {
            c.execute("UPDATE agents SET connected = 0", [])?;
            let n: i64 = c.query_row("SELECT COUNT(*) FROM jobs WHERE status = 'running'", [], |r| r.get(0))?;
            Ok(usize::try_from(n).unwrap_or(0))
        })
        .await
    }

    /// Put a claimed job back in the queue *without* spending an attempt (the agent declined it
    /// before doing any work).
    pub async fn unclaim_job(&self, id: String, note: String) -> anyhow::Result<()> {
        self.call(move |c| {
            let tx = crate::store::tx(c)?;
            tx.execute(
                "UPDATE jobs SET status = 'queued', agent = NULL, executor = NULL, started_at = NULL,
                   error = ?2 WHERE id = ?1 AND status = 'running'",
                params![id, note],
            )?;
            tx.execute(
                "UPDATE steps SET status = 'pending', started_at = NULL, finished_at = NULL,
                   exit_code = NULL WHERE job_id = ?1",
                [&id],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    // ---------------------------------------------------------------- repos

    /// Add a repository, or update it by name. One that moved to another remote forgets the
    /// branches and tags it saw at the old one: its next poll adopts the new remote's as they are,
    /// rather than building every ref that differs between the two.
    pub async fn upsert_repo(&self, r: Repo) -> anyhow::Result<Repo> {
        self.call(move |c| {
            let before: Option<(String, String)> = c
                .query_row("SELECT id, clone_url FROM repos WHERE name = ?1", [&r.name], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional()?;
            if let Some((id, url)) = &before
                && url != &r.clone_url
            {
                c.execute("DELETE FROM refs WHERE repo_id = ?1", [id])?;
                tracing::info!(repo = %r.name, from = %url, to = %r.clone_url, "repository moved: adopting its new remote's branches and tags as they are");
            }
            c.execute(
                "INSERT INTO repos (id, name, clone_url, branches, poll_seconds, enabled, created_at, mode, default_branch, mirror)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(name) DO UPDATE SET clone_url = excluded.clone_url,
                   branches = excluded.branches, poll_seconds = excluded.poll_seconds,
                   enabled = excluded.enabled, mode = excluded.mode,
                   default_branch = COALESCE(excluded.default_branch, repos.default_branch), mirror = excluded.mirror",
                params![
                    r.id,
                    r.name,
                    r.clone_url,
                    json(&r.branches),
                    r.poll_seconds,
                    r.enabled,
                    r.created_at,
                    r.mode,
                    r.default_branch,
                    r.mirror
                ],
            )?;
            let id: String =
                c.query_row("SELECT id FROM repos WHERE name = ?1", [&r.name], |row| row.get(0))?;
            Ok(Repo { id, ..r })
        })
        .await
    }

    /// Whether a native repository is public: anyone may read it over git (W14-R01).
    pub async fn repo_public(&self, id: String) -> anyhow::Result<bool> {
        self.read(move |c| Ok(c.query_row("SELECT public FROM repos WHERE id = ?1", [&id], |r| r.get::<_, bool>(0)).optional()?.unwrap_or(false))).await
    }

    /// The public repositories' ids.
    pub async fn public_repos(&self) -> anyhow::Result<std::collections::HashSet<String>> {
        self.read(|c| {
            let mut st = c.prepare("SELECT id FROM repos WHERE public = 1")?;
            let ids = st.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<_, _>>()?;
            Ok(ids)
        })
        .await
    }

    pub async fn set_repo_public(&self, id: String, public: bool) -> anyhow::Result<()> {
        self.call(move |c| {
            c.execute("UPDATE repos SET public = ?2 WHERE id = ?1", params![id, public])?;
            Ok(())
        })
        .await
    }

    /// Whether repository `id` requires a push's commits to be signed where its policy doesn't say
    /// (docs/ci.md W27-R03): `required`, else it warns.
    pub async fn repo_requires_signatures(&self, id: String) -> anyhow::Result<bool> {
        self.read(move |c| Ok(c.query_row("SELECT signatures FROM repos WHERE id = ?1", [&id], |r| r.get::<_, String>(0)).optional()?.is_some_and(|s| s == "required"))).await
    }

    /// Says whether repository `id` requires a push's commits to be signed (`required`, else
    /// `warn`), as a new one is made.
    pub async fn set_repo_signatures(&self, id: String, required: bool) -> anyhow::Result<()> {
        self.call(move |c| {
            c.execute("UPDATE repos SET signatures = ?2 WHERE id = ?1", params![id, if required { "required" } else { "warn" }])?;
            Ok(())
        })
        .await
    }

    pub async fn delete_repo(&self, id: String) -> anyhow::Result<()> {
        self.call(move |c| {
            c.execute("DELETE FROM repos WHERE id = ?1 OR name = ?1", [id])?;
            Ok(())
        })
        .await
    }

    pub async fn repos(&self) -> anyhow::Result<Vec<Repo>> {
        self.read(|c| {
            let mut st = c.prepare(
                "SELECT id, name, clone_url, branches, poll_seconds, enabled, created_at,
                        last_polled_at, last_error, mode, default_branch, mirror FROM repos ORDER BY name",
            )?;
            let rows = st.query_map([], |r| {
                Ok(Repo {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    clone_url: r.get(2)?,
                    branches: from_json(&r.get::<_, String>(3)?),
                    poll_seconds: r.get(4)?,
                    enabled: r.get(5)?,
                    created_at: r.get(6)?,
                    last_polled_at: r.get(7)?,
                    last_error: r.get(8)?,
                    mode: r.get(9)?,
                    default_branch: r.get(10)?,
                    mirror: r.get(11)?,
                })
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
    }

    pub async fn repo_polled(&self, id: String, error: Option<String>) -> anyhow::Result<()> {
        self.call(move |c| {
            c.execute(
                "UPDATE repos SET last_polled_at = ?2, last_error = ?3 WHERE id = ?1",
                params![id, crate::util::now_unix(), error],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn repo_etag(&self, id: String) -> anyhow::Result<Option<String>> {
        self.read(move |c| {
            Ok(c.query_row("SELECT etag FROM repos WHERE id = ?1", [id], |r| r.get(0))
                .optional()?
                .flatten())
        })
        .await
    }

    pub async fn set_repo_etag(&self, id: String, etag: Option<String>) -> anyhow::Result<()> {
        self.call(move |c| {
            c.execute("UPDATE repos SET etag = ?2 WHERE id = ?1", params![id, etag])?;
            Ok(())
        })
        .await
    }

    pub async fn refs(&self, repo_id: String) -> anyhow::Result<Vec<(String, String)>> {
        self.read(move |c| {
            let mut st = c.prepare("SELECT name, sha FROM refs WHERE repo_id = ?1")?;
            let rows = st.query_map([repo_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
    }

    /// Records that `name` is now at `sha`, unless it already was: whether this call moved it. The
    /// sources that watch refs (polls, webhooks) call this, so a move triggers once.
    pub async fn advance_ref(&self, repo_id: String, name: String, sha: String) -> anyhow::Result<bool> {
        self.call(move |c| {
            let n = c.execute(
                "INSERT INTO refs (repo_id, name, sha) VALUES (?1, ?2, ?3)
                 ON CONFLICT(repo_id, name) DO UPDATE SET sha = excluded.sha WHERE refs.sha IS NOT excluded.sha",
                params![repo_id, name, sha],
            )?;
            Ok(n > 0)
        })
        .await
    }

    pub async fn set_ref(&self, repo_id: String, name: String, sha: String) -> anyhow::Result<()> {
        self.call(move |c| {
            c.execute(
                "INSERT INTO refs (repo_id, name, sha) VALUES (?1, ?2, ?3)
                 ON CONFLICT(repo_id, name) DO UPDATE SET sha = excluded.sha",
                params![repo_id, name, sha],
            )?;
            Ok(())
        })
        .await
    }

    // ---------------------------------------------------------------- runs

    /// Insert a run with its planned jobs atomically. Jobs with no `needs` start queued.
    pub async fn create_run(&self, mut run: Run, jobs: Vec<PlannedJob>) -> anyhow::Result<Run> {
        self.call(move |c| {
            let tx = crate::store::tx(c)?;
            let number: i64 = tx.query_row(
                "SELECT COALESCE(MAX(number), 0) + 1 FROM runs WHERE repo_id = ?1",
                [&run.repo_id],
                |r| r.get(0),
            )?;
            run.number = number;
            let now = crate::util::now_unix();
            run.status = if jobs.is_empty() { Status::Skipped } else { Status::Queued };
            tx.execute(
                "INSERT INTO runs (id, repo_id, number, pipeline, event, branch, sha, message,
                   author, status, created_at, error, concurrency_group, finished_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                params![
                    run.id,
                    run.repo_id,
                    number,
                    run.pipeline,
                    run.event,
                    run.branch,
                    run.sha,
                    crate::util::truncate(&run.message, 4000),
                    run.author,
                    run.status.as_str(),
                    now,
                    run.error,
                    run.concurrency_group,
                    if jobs.is_empty() { Some(now) } else { None },
                ],
            )?;
            for j in &jobs {
                let status = if j.needs.is_empty() { Status::Queued } else { Status::Pending };
                let id = crate::util::new_id();
                tx.execute(
                    "INSERT INTO jobs (id, run_id, key, display, status, labels, needs, spec, queued_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![
                        id,
                        run.id,
                        j.key,
                        j.display,
                        status.as_str(),
                        json(&j.labels),
                        json(&j.needs),
                        json(j),
                        if status == Status::Queued { Some(now) } else { None },
                    ],
                )?;
                for (i, s) in j.steps.iter().enumerate() {
                    let name = s.name.clone().unwrap_or_else(|| {
                        crate::util::truncate(s.run.lines().next().unwrap_or("step"), 80).to_owned()
                    });
                    tx.execute(
                        "INSERT INTO steps (job_id, idx, name, status) VALUES (?1, ?2, ?3, 'pending')",
                        params![id, i64::try_from(i).unwrap_or(i64::MAX), name],
                    )?;
                }
            }
            tx.commit()?;
            run.created_at = now;
            Ok(run)
        })
        .await
    }

    pub async fn runs(&self, repo: Option<String>, limit: u32, before: Option<i64>) -> anyhow::Result<Vec<Run>> {
        self.read(move |c| runs_on(c, repo.as_deref(), limit, before)).await
    }

    /// [`Self::runs`], of the repositories named only.
    pub async fn runs_among(&self, names: Vec<String>, repo: Option<String>, limit: u32, before: Option<i64>) -> anyhow::Result<Vec<Run>> {
        let names = serde_json::to_string(&names)?;
        self.read(move |c| {
            let mut st = c.prepare(
                "SELECT r.id, r.repo_id, p.name, r.number, r.pipeline, r.event, r.branch, r.sha,
                        r.message, r.author, r.status, r.created_at, r.started_at, r.finished_at,
                        r.error, r.concurrency_group
                 FROM runs r JOIN repos p ON p.id = r.repo_id
                 WHERE (?1 IS NULL OR p.id = ?1 OR p.name = ?1)
                   AND (?3 IS NULL OR r.created_at < ?3)
                   AND p.name IN (SELECT value FROM json_each(?4))
                 ORDER BY r.created_at DESC, r.number DESC LIMIT +?2",
            )?;
            let rows = st.query_map(params![repo, limit.min(500), before, names], row_run)?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
    }

    /// Runs in another order than newest first (the runs list's sort, W21-R03): `oldest`, or
    /// `longest` and `shortest` (a running one's time so far), from `offset` on; `among` the
    /// repositories a person may read, when narrowed.
    /// The runners and executors each of `ids`'s legs ran on (W21-R03's facets), by run.
    pub async fn run_hosts(&self, ids: Vec<String>) -> anyhow::Result<std::collections::HashMap<String, (Vec<String>, Vec<String>)>> {
        if ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        self.read(move |c| run_hosts_on(c, &ids)).await
    }

    pub async fn runs_sorted(&self, among: Option<Vec<String>>, repo: Option<String>, order: &str, limit: u32, offset: u32) -> anyhow::Result<Vec<Run>> {
        const TOOK: &str = "(COALESCE(r.finished_at, CAST(strftime('%s', 'now') AS INTEGER)) - COALESCE(r.started_at, r.created_at))";
        let by = match order {
            "oldest" => "r.created_at ASC, r.number ASC".to_owned(),
            "longest" => format!("{TOOK} DESC, r.created_at DESC"),
            "shortest" => format!("{TOOK} ASC, r.created_at DESC"),
            _ => "r.created_at DESC, r.number DESC".to_owned(),
        };
        let names = among.map(|n| serde_json::to_string(&n).unwrap_or_default());
        self.read(move |c| {
            let mut st = c.prepare(&format!(
                "SELECT r.id, r.repo_id, p.name, r.number, r.pipeline, r.event, r.branch, r.sha,
                        r.message, r.author, r.status, r.created_at, r.started_at, r.finished_at,
                        r.error, r.concurrency_group
                 FROM runs r JOIN repos p ON p.id = r.repo_id
                 WHERE (?1 IS NULL OR p.id = ?1 OR p.name = ?1)
                   AND (?4 IS NULL OR p.name IN (SELECT value FROM json_each(?4)))
                 ORDER BY {by} LIMIT +?2 OFFSET ?3"
            ))?;
            let rows = st.query_map(params![repo, limit.min(500), offset, names], row_run)?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
    }

    pub async fn run(&self, id: String) -> anyhow::Result<Option<Run>> {
        self.read(move |c| {
            Ok(c.query_row(
                "SELECT r.id, r.repo_id, p.name, r.number, r.pipeline, r.event, r.branch, r.sha,
                        r.message, r.author, r.status, r.created_at, r.started_at, r.finished_at,
                        r.error, r.concurrency_group
                 FROM runs r JOIN repos p ON p.id = r.repo_id WHERE r.id = ?1",
                [id],
                row_run,
            )
            .optional()?)
        })
        .await
    }

    pub async fn jobs(&self, run_id: String, with_spec: bool) -> anyhow::Result<Vec<Job>> {
        self.jobs_at(run_id, with_spec, None).await
    }

    /// The leg a CI rerun's kept leg keeps the result of (docs/ci.md W05-R17).
    pub async fn reused_from(&self, job: String) -> anyhow::Result<Option<String>> {
        self.read(move |c| Ok(c.query_row("SELECT reused_from FROM jobs WHERE id = ?1", [&job], |r| r.get::<_, Option<String>>(0)).optional()?.flatten())).await
    }

    /// A run's jobs; for a CI run, the legs of `attempt` (the current one when `None`, docs/ci.md
    /// W05-R17). v1's jobs have no job_id and no attempts.
    pub async fn jobs_at(&self, run_id: String, with_spec: bool, attempt: Option<i64>) -> anyhow::Result<Vec<Job>> {
        self.read(move |c| jobs_at_on(c, &run_id, with_spec, attempt)).await
    }

    /// A run and its jobs read in one consistent read-pool snapshot (`reads::run`).
    pub async fn run_with_jobs_at(&self, run_id: String, with_spec: bool, attempt: Option<i64>) -> anyhow::Result<Option<(Run, Vec<Job>)>> {
        self.read(move |c| {
            let Some(run) = c
                .prepare_cached(
                    "SELECT r.id, r.repo_id, p.name, r.number, r.pipeline, r.event, r.branch, r.sha,
                            r.message, r.author, r.status, r.created_at, r.started_at, r.finished_at,
                            r.error, r.concurrency_group
                     FROM runs r JOIN repos p ON p.id = r.repo_id WHERE r.id = ?1",
                )?
                .query_row([&run_id], row_run)
                .optional()?
            else {
                return Ok(None);
            };
            let jobs = jobs_at_on(c, &run_id, with_spec, attempt)?;
            Ok(Some((run, jobs)))
        })
        .await
    }

    pub async fn job(&self, id: String) -> anyhow::Result<Option<Job>> {
        self.read(move |c| {
            let j = c.query_row(&format!("{JOB_SELECT} WHERE id = ?1"), [&id], row_job).optional()?;
            match j {
                Some(mut j) => {
                    j.steps = steps_of(c, &j.id)?;
                    Ok(Some(j))
                }
                None => Ok(None),
            }
        })
        .await
    }

    /// The v1 jobs running on runner `agent`, by id (the CI engine's legs are its dispatcher's), in the order
    /// they were made: what a runner's hello reconciles what it says it runs with.
    pub async fn running_on(&self, agent: String) -> anyhow::Result<Vec<String>> {
        self.read(move |c| Ok(c.prepare_cached("SELECT id FROM jobs WHERE status = 'running' AND job_id IS NULL AND agent = ?1 ORDER BY rowid")?.query_map([agent], |r| r.get(0))?.collect::<Result<_, _>>()?)).await
    }

    /// Every v1 job running, by id, with the runner it's on, in the order they were made: what the
    /// scheduler's check for jobs no runner holds decides on, every 5 s.
    pub async fn running_holders(&self) -> anyhow::Result<Vec<(String, Option<String>)>> {
        self.read(|c| Ok(c.prepare_cached("SELECT id, agent FROM jobs WHERE status = 'running' AND job_id IS NULL ORDER BY rowid")?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?)).await
    }

    /// The v1 jobs running at `now` past their time limit, in the order they were made: their spec's
    /// `timeout_minutes`, a whole number (none, no limit), against how long they've run with their pauses
    /// left out (W26-R22). What the scheduler acts on once the first falls due ([`Store::next_timeout`]), read
    /// alone: each running job's start, pauses and limit (the DB query audit, 2026-11-06: where it read every
    /// running job whole and parsed its spec).
    pub async fn timed_out(&self, now: i64) -> anyhow::Result<Vec<TimedOut>> {
        self.read(move |c| {
            let mut st = c.prepare_cached(
                "SELECT id, agent, minutes FROM (
                   SELECT rowid AS made, id, agent, started_at, paused_at, paused_ms,
                          CASE WHEN json_valid(spec) THEN CASE WHEN json_type(spec, '$.timeout_minutes') = 'integer' THEN json_extract(spec, '$.timeout_minutes') END END AS minutes
                   FROM jobs WHERE status = 'running' AND job_id IS NULL AND started_at IS NOT NULL)
                 WHERE ?1 - started_at - (paused_ms / 1000 + COALESCE(max(?1 - paused_at, 0), 0)) > minutes * 60 ORDER BY made",
            )?;
            Ok(st.query_map([now], |r| Ok(TimedOut { id: r.get(0)?, agent: r.get(1)?, minutes: r.get(2)? }))?.collect::<Result<Vec<_>, _>>()?)
        })
        .await
    }

    /// When the first v1 job running unpaused passes its time limit after unix second `after`, by
    /// [`Store::timed_out`]'s rule (the first second it would return it): none while none will. The scheduler's
    /// deadline for its timeouts, where it looked for them every few seconds (goal 9, plan 01a1a87b2cec step 5).
    pub async fn next_timeout(&self, after: i64) -> anyhow::Result<Option<i64>> {
        self.read(move |c| {
            Ok(c.prepare_cached(
                "SELECT MIN(due) FROM (
                   SELECT started_at + paused_ms / 1000 + minutes * 60 + 1 AS due FROM (
                     SELECT started_at, paused_ms,
                            CASE WHEN json_valid(spec) THEN CASE WHEN json_type(spec, '$.timeout_minutes') = 'integer' THEN json_extract(spec, '$.timeout_minutes') END END AS minutes
                     FROM jobs WHERE status = 'running' AND job_id IS NULL AND started_at IS NOT NULL AND paused_at IS NULL)
                   WHERE minutes IS NOT NULL)
                 WHERE due > ?1",
            )?
            .query_row([after], |r| r.get::<_, Option<i64>>(0))?)
        })
        .await
    }

    /// What v1's scheduler reads each turn, in one read ([`Scheduling`]; the DB query audit, 2026-11-06: two
    /// reads and one more for each run, 150 -> 43 us at production's size): the jobs waiting for an agent,
    /// `limit` of them, how many run, and the runs of the waiting jobs it may place.
    pub async fn scheduling(&self, limit: u32) -> anyhow::Result<Scheduling> {
        self.read(move |c| {
            let queued = queued_on(c, limit)?;
            let running = c.prepare_cached("SELECT COUNT(*) FROM jobs WHERE status = 'running' AND job_id IS NULL")?.query_row([], |r| r.get(0))?;
            // The ones it may place have a spec: one without is passed over before its run is looked at.
            let mut ids: Vec<&str> = queued.iter().filter(|j| j.spec.is_some()).map(|j| j.run_id.as_str()).collect();
            ids.sort_unstable();
            ids.dedup();
            let runs: std::collections::HashMap<String, Run> = if ids.is_empty() {
                std::collections::HashMap::new()
            } else {
                c.prepare_cached(
                    "SELECT r.id, r.repo_id, p.name, r.number, r.pipeline, r.event, r.branch, r.sha,
                            r.message, r.author, r.status, r.created_at, r.started_at, r.finished_at,
                            r.error, r.concurrency_group
                     FROM runs r JOIN repos p ON p.id = r.repo_id WHERE r.id IN (SELECT value FROM json_each(?1))",
                )?
                .query_map([serde_json::to_string(&ids)?], row_run)?
                .map(|r| r.map(|run| (run.id.clone(), run)))
                .collect::<Result<_, _>>()?
            };
            Ok(Scheduling { queued, running, runs })
        })
        .await
    }

    /// Which of `ids` are the CI engine's legs (rows of a workflow's job), not v1's jobs.
    pub async fn ci_legs(&self, ids: Vec<String>) -> anyhow::Result<std::collections::HashSet<String>> {
        if ids.is_empty() {
            return Ok(std::collections::HashSet::new());
        }
        self.read(move |c| {
            let json = serde_json::to_string(&ids)?;
            let mut st = c.prepare_cached("SELECT id FROM jobs WHERE id IN (SELECT value FROM json_each(?1)) AND job_id IS NOT NULL")?;
            let rows = st.query_map([json], |r| r.get::<_, String>(0))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .await
    }

    /// Atomically claim a queued job for an agent. Returns false if someone else got it.
    pub async fn claim_job(&self, id: String, agent: String, executor: String) -> anyhow::Result<bool> {
        self.call(move |c| {
            let tx = crate::store::tx(c)?;
            let now = crate::util::now_unix();
            let n = tx.execute(
                "UPDATE jobs SET status = 'running', agent = ?2, executor = ?3, started_at = ?4,
                   finished_at = NULL, exit_code = NULL, error = NULL
                 WHERE id = ?1 AND status = 'queued'",
                params![id, agent, executor, now],
            )?;
            if n == 1 {
                tx.execute(
                    "UPDATE runs SET status = 'running', started_at = COALESCE(started_at, ?2)
                     WHERE id = (SELECT run_id FROM jobs WHERE id = ?1)",
                    params![id, now],
                )?;
            }
            tx.commit()?;
            Ok(n == 1)
        })
        .await
    }

    pub async fn step_update(
        &self,
        job_id: String,
        idx: u32,
        status: Status,
        exit_code: Option<i32>,
    ) -> anyhow::Result<()> {
        self.call(move |c| {
            let now = crate::util::now_unix();
            if status == Status::Running {
                c.execute(
                    "UPDATE steps SET status = ?3, started_at = ?4 WHERE job_id = ?1 AND idx = ?2",
                    params![job_id, idx, status.as_str(), now],
                )?;
            } else {
                c.execute(
                    "UPDATE steps SET status = ?3, finished_at = ?4, exit_code = ?5,
                       started_at = COALESCE(started_at, ?4)
                     WHERE job_id = ?1 AND idx = ?2",
                    params![job_id, idx, status.as_str(), now, exit_code],
                )?;
            }
            Ok(())
        })
        .await
    }

    /// Finish a job, then advance its run: unblock dependants, skip the ones whose dependency
    /// failed, and settle the run status once everything is terminal. Returns the run id and the
    /// run's new status if the run finished.
    pub async fn finish_job(
        &self,
        id: String,
        status: Status,
        exit_code: Option<i32>,
        error: Option<String>,
        peak_rss: Option<u64>,
        cpu_seconds: Option<f64>,
    ) -> anyhow::Result<(String, Option<Status>)> {
        self.call(move |c| {
            let tx = crate::store::tx(c)?;
            let now = crate::util::now_unix();
            tx.execute(
                "UPDATE jobs SET status = ?2, finished_at = ?3, exit_code = ?4, error = ?5,
                   peak_rss = ?6, cpu_seconds = ?7 WHERE id = ?1",
                params![
                    id,
                    status.as_str(),
                    now,
                    exit_code,
                    error,
                    peak_rss.and_then(|v| i64::try_from(v).ok()),
                    cpu_seconds
                ],
            )?;
            tx.execute(
                "UPDATE steps SET status = 'skipped' WHERE job_id = ?1 AND status IN ('pending','running')",
                [&id],
            )?;
            let run_id: String =
                tx.query_row("SELECT run_id FROM jobs WHERE id = ?1", [&id], |r| r.get(0))?;
            let settled = advance_run(&tx, &run_id, now)?;
            tx.commit()?;
            Ok((run_id, settled))
        })
        .await
    }

    /// Put a running job back in the queue (agent lost) or fail it when out of retries.
    pub async fn requeue_job(&self, id: String, reason: String) -> anyhow::Result<bool> {
        self.call(move |c| {
            let tx = crate::store::tx(c)?;
            let (attempt, spec): (u32, String) = tx.query_row(
                "SELECT attempt, spec FROM jobs WHERE id = ?1",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let retries = serde_json::from_str::<PlannedJob>(&spec).map(|s| s.retries).unwrap_or(0);
            let now = crate::util::now_unix();
            let requeued = attempt < retries.max(2);
            if requeued {
                tx.execute(
                    "UPDATE jobs SET status = 'queued', agent = NULL, attempt = attempt + 1,
                       queued_at = ?2, error = ?3 WHERE id = ?1 AND status = 'running'",
                    params![id, now, reason],
                )?;
                tx.execute(
                    "UPDATE steps SET status = 'pending', started_at = NULL, finished_at = NULL,
                       exit_code = NULL WHERE job_id = ?1",
                    [&id],
                )?;
            } else {
                tx.execute(
                    "UPDATE jobs SET status = 'failed', finished_at = ?2, error = ?3 WHERE id = ?1",
                    params![id, now, reason],
                )?;
                let run_id: String =
                    tx.query_row("SELECT run_id FROM jobs WHERE id = ?1", [&id], |r| r.get(0))?;
                advance_run(&tx, &run_id, now)?;
            }
            tx.commit()?;
            Ok(requeued)
        })
        .await
    }

    /// Cancel every non-terminal job of a run. Returns the ids of jobs that were running so the
    /// caller can tell their agents to stop.
    pub async fn cancel_run(&self, run_id: String, reason: String) -> anyhow::Result<Vec<(String, Option<String>)>> {
        self.call(move |c| {
            let tx = crate::store::tx(c)?;
            let now = crate::util::now_unix();
            let running: Vec<(String, Option<String>)> = {
                let mut st = tx.prepare(
                    "SELECT id, agent FROM jobs WHERE run_id = ?1 AND status = 'running'",
                )?;
                st.query_map([&run_id], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<Result<Vec<_>, _>>()?
            };
            tx.execute(
                "UPDATE jobs SET status = 'cancelled', finished_at = ?2, error = ?3
                 WHERE run_id = ?1 AND status IN ('pending','queued','running')",
                params![run_id, now, reason],
            )?;
            tx.execute(
                "UPDATE steps SET status = 'cancelled' WHERE status IN ('pending','running')
                   AND job_id IN (SELECT id FROM jobs WHERE run_id = ?1)",
                [&run_id],
            )?;
            tx.execute(
                "UPDATE runs SET status = 'cancelled', finished_at = ?2, error = COALESCE(error, ?3)
                 WHERE id = ?1 AND status NOT IN ('succeeded','failed','cancelled','skipped','timed_out')",
                params![run_id, now, reason],
            )?;
            tx.commit()?;
            Ok(running)
        })
        .await
    }

    /// Re-run a finished run's failed (or all) jobs as a fresh attempt.
    pub async fn retry_run(&self, run_id: String, only_failed: bool) -> anyhow::Result<u32> {
        self.call(move |c| {
            let tx = crate::store::tx(c)?;
            let now = crate::util::now_unix();
            let filter = if only_failed {
                "status IN ('failed','cancelled','timed_out','skipped')"
            } else {
                "1 = 1"
            };
            let n = tx.execute(
                &format!(
                    "UPDATE jobs SET status = CASE WHEN needs = '[]' THEN 'queued' ELSE 'pending' END,
                       attempt = attempt + 1, agent = NULL, started_at = NULL, finished_at = NULL,
                       exit_code = NULL, error = NULL, queued_at = ?2, placement = NULL
                     WHERE run_id = ?1 AND {filter}"
                ),
                params![run_id, now],
            )?;
            tx.execute(
                "UPDATE steps SET status = 'pending', started_at = NULL, finished_at = NULL, exit_code = NULL
                 WHERE job_id IN (SELECT id FROM jobs WHERE run_id = ?1 AND status IN ('queued','pending'))",
                [&run_id],
            )?;
            tx.execute(
                "UPDATE runs SET status = 'queued', finished_at = NULL, error = NULL WHERE id = ?1",
                [&run_id],
            )?;
            // Pending jobs whose needs already succeeded become queued immediately.
            advance_run(&tx, &run_id, now)?;
            tx.commit()?;
            Ok(u32::try_from(n).unwrap_or(u32::MAX))
        })
        .await
    }

    /// A finished v1 job run again in place (docs/ci.md W05-R28): its next attempt, placed as
    /// asked, queued once what it needs has succeeded; and every job that needs it, directly or
    /// not, back to wait for it (one that had finished, on a new attempt of its own). Its run, if
    /// it had finished, goes on again; one still going keeps going. A job yet to finish, a skipped
    /// one (its retry is that of the job it needs) and one a running job needs are refused.
    pub async fn retry_job(&self, id: String, placement: Option<kiln_ci::sched::Placement>) -> anyhow::Result<JobRetry> {
        self.call(move |c| {
            let tx = crate::store::tx(c)?;
            let out = retry_job_in(&tx, &id, placement, crate::util::now_unix(), None)?;
            if matches!(out, JobRetry::Again { .. }) {
                tx.commit()?;
            }
            Ok(out)
        })
        .await
    }

    /// Whether `run` is the CI engine's (it has a plan), finished or not: its jobs are legs, run
    /// again and stopped through the engine (docs/ci.md W26-R21).
    pub async fn is_engine_run(&self, run: String) -> anyhow::Result<bool> {
        self.read(move |c| Ok(c.query_row("SELECT EXISTS(SELECT 1 FROM ci_plans WHERE run_id = ?1)", [&run], |r| r.get::<_, bool>(0))?)).await
    }

    /// Jobs of run `run_id` as Pause and Resume see them (docs/ci.md W26-R22), either engine's: each
    /// named, and what it is, `None` for one that isn't the run's.
    pub async fn pause_targets(&self, run_id: String, jobs: Vec<String>) -> anyhow::Result<Vec<(String, Option<PauseTarget>)>> {
        if jobs.is_empty() {
            return Ok(Vec::new());
        }
        self.read(move |c| {
            let json = serde_json::to_string(&jobs)?;
            let mut st = c.prepare_cached(
                "SELECT id, key, status, agent, paused_at, job_id IS NOT NULL FROM jobs WHERE run_id = ?1 AND id IN (SELECT value FROM json_each(?2))",
            )?;
            let mut found: std::collections::HashMap<String, PauseTarget> = st
                .query_map(params![run_id, json], |r| {
                    let id: String = r.get(0)?;
                    Ok((
                        id.clone(),
                        PauseTarget {
                            id,
                            key: r.get(1)?,
                            status: Status::parse(&r.get::<_, String>(2)?),
                            agent: r.get::<_, Option<String>>(3)?.filter(|a| !a.is_empty() && a != "-"),
                            paused_at: r.get(4)?,
                            engine: r.get(5)?,
                        },
                    ))
                })?
                .collect::<Result<_, _>>()?;
            Ok(jobs.into_iter().map(|id| {
                let t = found.remove(&id);
                (id, t)
            }).collect())
        })
        .await
    }

    /// Job `job` paused at `now` (docs/ci.md W26-R22), or resumed, the while it was paused added to
    /// its total, and to the life of its job tokens (`GITHUB_TOKEN`): a job doesn't age while it's
    /// paused. Whether it changed: one paused already isn't paused again.
    pub async fn set_paused(&self, job: String, paused: bool, now: i64) -> anyhow::Result<bool> {
        self.call(move |c| {
            if paused {
                return Ok(c.execute("UPDATE jobs SET paused_at = ?2 WHERE id = ?1 AND paused_at IS NULL", params![job, now])? > 0);
            }
            let tx = crate::store::tx(c)?;
            let Some(at) = tx.query_row("SELECT paused_at FROM jobs WHERE id = ?1", [&job], |r| r.get::<_, Option<i64>>(0)).optional()?.flatten() else { return Ok(false) };
            let while_s = (now - at).max(0);
            tx.execute("UPDATE jobs SET paused_ms = paused_ms + ?2 * 1000, paused_at = NULL WHERE id = ?1", params![job, while_s])?;
            tx.execute("UPDATE tokens SET expires_at = expires_at + ?2 WHERE kind = 'job' AND principal = ?1 AND revoked_at IS NULL AND expires_at IS NOT NULL", params![job, while_s])?;
            tx.commit()?;
            Ok(true)
        })
        .await
    }

    /// Jobs of one v1 run run again together (docs/ci.md W26-R21), each as [`Store::retry_job`]
    /// runs one, passed ones too, in one transaction: a job before the jobs that need it, so one
    /// the set names that an earlier retry in it already sent back to wait is again with it, not
    /// refused for not having finished. Each job named, and what became of it.
    pub async fn retry_jobs(&self, run_id: String, jobs: Vec<String>) -> anyhow::Result<Vec<(String, JobRetry)>> {
        self.call(move |c| {
            let tx = crate::store::tx(c)?;
            let now = crate::util::now_unix();
            // The run's jobs, to put each named one after those it needs, directly or not.
            let all: Vec<(String, String, Vec<String>)> = {
                let mut st = tx.prepare("SELECT id, key, needs FROM jobs WHERE run_id = ?1 AND job_id IS NULL")?;
                let rows = st.query_map([&run_id], |r| Ok((r.get(0)?, r.get(1)?, from_json::<Vec<String>>(&r.get::<_, String>(2)?))))?;
                rows.collect::<Result<_, _>>()?
            };
            let needs_of: std::collections::HashMap<&str, &Vec<String>> = all.iter().map(|(_, k, n)| (k.as_str(), n)).collect();
            let depth = |key: &str| {
                let mut seen: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
                let mut next = vec![key];
                while let Some(k) = next.pop() {
                    for n in needs_of.get(k).map(|v| v.as_slice()).unwrap_or_default() {
                        if seen.insert(n.as_str()) {
                            next.push(n.as_str());
                        }
                    }
                }
                seen.len()
            };
            let key_of: std::collections::HashMap<&str, &str> = all.iter().map(|(id, k, _)| (id.as_str(), k.as_str())).collect();
            let mut order: Vec<(usize, usize, String)> = jobs.into_iter().enumerate().map(|(i, id)| (key_of.get(id.as_str()).map_or(0, |k| depth(k)), i, id)).collect();
            order.sort();
            let mut sent_back: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
            let mut out = Vec::new();
            for (_, _, id) in order {
                if sent_back.contains(&id) {
                    let attempt: u32 = tx.query_row("SELECT attempt FROM jobs WHERE id = ?1", [&id], |r| r.get(0))?;
                    out.push((id, JobRetry::Again { run: run_id.clone(), attempt, waiting: Vec::new() }));
                    continue;
                }
                let r = retry_job_in(&tx, &id, None, now, Some(&run_id))?;
                if let JobRetry::Again { waiting, .. } = &r {
                    sent_back.extend(waiting.iter().cloned());
                }
                out.push((id, r));
            }
            if out.iter().any(|(_, r)| matches!(r, JobRetry::Again { .. })) {
                tx.commit()?;
            }
            Ok(out)
        })
        .await
    }

    /// Jobs of one v1 run stopped (docs/ci.md W26-R21): each named one that hasn't finished is
    /// cancelled with `reason`, the jobs waiting on them are skipped ("dependency cancelled"), and
    /// the run's other jobs go on. A job that already finished is refused, saying how it ended.
    pub async fn cancel_jobs(&self, run_id: String, jobs: Vec<String>, reason: String) -> anyhow::Result<JobsCancelled> {
        self.call(move |c| {
            let tx = crate::store::tx(c)?;
            let now = crate::util::now_unix();
            let skipped_before: std::collections::BTreeSet<String> = {
                let mut st = tx.prepare("SELECT id FROM jobs WHERE run_id = ?1 AND status = 'skipped'")?;
                let rows = st.query_map([&run_id], |r| r.get(0))?;
                rows.collect::<Result<_, _>>()?
            };
            let mut out = JobsCancelled::default();
            for id in jobs {
                let found: Option<(String, String, Option<String>)> = tx
                    .query_row("SELECT key, status, agent FROM jobs WHERE id = ?1 AND run_id = ?2 AND job_id IS NULL", params![id, run_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                    .optional()?;
                let Some((key, status, agent)) = found else {
                    out.jobs.push((id, JobCancel::NoSuchJob));
                    continue;
                };
                let status = Status::parse(&status);
                if status.is_terminal() {
                    out.jobs.push((id, JobCancel::Refused(format!("`{key}` already finished: it's {}", status.as_str()))));
                    continue;
                }
                if status == Status::Running {
                    out.running.push((id.clone(), agent));
                }
                tx.execute("UPDATE jobs SET status = 'cancelled', finished_at = ?2, error = ?3 WHERE id = ?1", params![id, now, reason])?;
                tx.execute("UPDATE steps SET status = 'cancelled' WHERE job_id = ?1 AND status IN ('pending','running')", [&id])?;
                out.jobs.push((id, JobCancel::Cancelled));
            }
            if out.jobs.iter().any(|(_, r)| *r == JobCancel::Cancelled) {
                advance_run(&tx, &run_id, now)?;
                let mut st = tx.prepare("SELECT id FROM jobs WHERE run_id = ?1 AND status = 'skipped'")?;
                let now_skipped: Vec<String> = st.query_map([&run_id], |r| r.get(0))?.collect::<Result<_, _>>()?;
                out.skipped = now_skipped.into_iter().filter(|j| !skipped_before.contains(j)).collect();
                drop(st);
                tx.commit()?;
            }
            Ok(out)
        })
        .await
    }

    /// The runs of `group` that run `new` supersedes, as GitHub's concurrency groups have it: with
    /// `cancel-in-progress`, every older run still active; without it, the older ones waiting, as the
    /// oldest active goes on and `new` waits for it ([`Scheduling::queued`]).
    pub async fn superseded_in_group(&self, group: String, new: String, cancel_in_progress: bool) -> anyhow::Result<Vec<String>> {
        self.read(move |c| {
            let mut st = c.prepare(
                "SELECT id FROM runs WHERE concurrency_group = ?1 AND id != ?2
                   AND status IN ('queued','running','pending') ORDER BY created_at, rowid",
            )?;
            let older = st.query_map(params![group, new], |r| r.get(0))?.collect::<Result<Vec<String>, _>>()?;
            Ok(older.into_iter().skip(usize::from(!cancel_in_progress)).collect())
        })
        .await
    }

    /// The last day's runs and jobs (the overview's), every repository's or `among` these (by name:
    /// a person of some repositories, W10).
    pub async fn stats(&self, among: Option<Vec<String>>) -> anyhow::Result<serde_json::Value> {
        let among = among.map(|names| serde_json::to_string(&names).unwrap_or_default());
        self.read(move |c| stats_in(c, crate::util::now_unix() - 86_400, among.as_deref())).await
    }

    /// How many jobs of these repositories (by name) wait and run: a person of some repositories'
    /// queue (W10), where the server's counts are everyone's.
    pub async fn queue_among(&self, names: Vec<String>) -> anyhow::Result<serde_json::Value> {
        let names = serde_json::to_string(&names)?;
        self.read(move |c| {
            let (queued, running): (i64, i64) = c.query_row(
                "SELECT COALESCE(SUM(j.status = 'queued'), 0), COALESCE(SUM(j.status = 'running'), 0) FROM jobs j JOIN runs r ON r.id = j.run_id JOIN repos p ON p.id = r.repo_id
                 WHERE j.status IN ('queued', 'running') AND p.name IN (SELECT value FROM json_each(?1))",
                [&names],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            Ok(serde_json::json!({ "queued": queued, "running": running }))
        })
        .await
    }

    /// Settle a run that has no jobs (e.g. its pipeline failed to parse).
    pub async fn finish_job_less_run(&self, id: String, status: Status) -> anyhow::Result<()> {
        self.call(move |c| {
            c.execute(
                "UPDATE runs SET status = ?2, finished_at = COALESCE(finished_at, ?3) WHERE id = ?1",
                params![id, status.as_str(), crate::util::now_unix()],
            )?;
            Ok(())
        })
        .await
    }

    // ---------------------------------------------------------------- agents

    pub async fn upsert_agent(&self, a: AgentRow) -> anyhow::Result<()> {
        self.call(move |c| {
            c.execute(
                "INSERT INTO agents (name, labels, slots, hostname, os, arch, version, ephemeral,
                   connected, last_seen, enrolled_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                 ON CONFLICT(name) DO UPDATE SET labels = excluded.labels, slots = excluded.slots,
                   hostname = excluded.hostname, os = excluded.os, arch = excluded.arch,
                   version = excluded.version, ephemeral = excluded.ephemeral,
                   connected = excluded.connected, last_seen = excluded.last_seen",
                params![
                    a.name,
                    json(&a.labels),
                    a.slots,
                    a.hostname,
                    a.os,
                    a.arch,
                    a.version,
                    a.ephemeral,
                    a.connected,
                    a.last_seen,
                    a.enrolled_at
                ],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn agent_disconnected(&self, name: String) -> anyhow::Result<()> {
        self.call(move |c| {
            c.execute(
                "UPDATE agents SET connected = 0, last_seen = ?2 WHERE name = ?1",
                params![name, crate::util::now_unix()],
            )?;
            // Ephemeral (pod) agents are forgotten once gone.
            c.execute("DELETE FROM agents WHERE name = ?1 AND ephemeral = 1", [name])?;
            Ok(())
        })
        .await
    }

    pub async fn agents(&self) -> anyhow::Result<Vec<AgentRow>> {
        self.read(agents_on).await
    }

    pub async fn delete_agent(&self, name: String) -> anyhow::Result<()> {
        self.call(move |c| {
            c.execute("DELETE FROM agents WHERE name = ?1", [name])?;
            Ok(())
        })
        .await
    }

    /// The names machines' certificates carried before kiln knew them by their ids, each with its
    /// machine id (docs/machines.md, "One record a machine").
    pub async fn machine_names(&self) -> anyhow::Result<std::collections::HashMap<String, String>> {
        self.read(|c| {
            let mut st = c.prepare_cached("SELECT name, machine_id FROM machine_names")?;
            let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .await
    }

    /// Machine `id` forgotten: the names its certificates carried go with it. Those names.
    pub async fn forget_machine_names(&self, id: String) -> anyhow::Result<Vec<String>> {
        self.call(move |c| {
            let t = tx(c)?;
            let names: Vec<String> = {
                let mut st = t.prepare("SELECT name FROM machine_names WHERE machine_id = ?1 ORDER BY name")?;
                let rows = st.query_map([&id], |r| r.get::<_, String>(0))?;
                rows.collect::<Result<_, _>>()?
            };
            t.execute("DELETE FROM machine_names WHERE machine_id = ?1", [&id])?;
            t.commit()?;
            Ok(names)
        })
        .await
    }

    /// The machine agent `name` is, as its runner says ([`crate::os::machine_id`]): kept with the
    /// name, so a machine joining with the same host name isn't taken for it
    /// ([`crate::join::free_name`]). Unchanged, nothing is written.
    pub async fn set_agent_machine(&self, name: String, machine_id: String) -> anyhow::Result<()> {
        self.call(move |c| {
            c.execute("UPDATE agents SET machine_id = ?2 WHERE name = ?1 AND machine_id IS NOT ?2", params![name, machine_id])?;
            Ok(())
        })
        .await
    }

    /// The name people see for agent `name`, which kiln knows by its machine id
    /// (docs/machines.md). An agent not connected yet gets a row of its own, with `hostname`, until
    /// its runner connects and says the rest; its connecting never changes its label.
    pub async fn set_agent_label(&self, name: String, label: String, hostname: String) -> anyhow::Result<()> {
        self.call(move |c| {
            c.execute(
                "INSERT INTO agents (name, labels, slots, hostname, os, arch, version, ephemeral, connected, last_seen, enrolled_at, label)
                 VALUES (?1, '[]', 0, ?3, '', '', '', 0, 0, ?4, ?4, ?2)
                 ON CONFLICT(name) DO UPDATE SET label = excluded.label",
                params![name, label, hostname, crate::util::now_unix()],
            )?;
            Ok(())
        })
        .await
    }

    /// Runner `from`'s rows, kept under `to` from now on (docs/machines.md: a machine known by its
    /// name moving to its machine id), shown as `label` unless `to` has a label of its own: its
    /// agent row, the jobs it ran and the ones a retry asked to run on it or anywhere but it, its
    /// attempts, its insights, its preview removals, its reap policy, its grants, who enrolled it,
    /// and what kiln keeps for it under `prefixes` and its name (`front_door/`, …). What `to` has already wins over
    /// `from`'s; `to` ends with a row, one of its own (with `hostname`) when neither had one.
    ///
    /// `to` may have a row already: a second record of the same machine folding into its id
    /// (docs/machines.md, "Duplicates fold into the machine's id"). Then the two merge: `to`'s row,
    /// label, settings, policy and enrollment stay; the insights both kept for one hour add up
    /// (kiln_ci's `Rollup::merge`, the runner's time summed); a grant both had is kept once.
    pub async fn move_runner(&self, from: String, to: String, label: String, hostname: String, prefixes: Vec<&'static str>) -> anyhow::Result<()> {
        self.call(move |c| {
            let t = tx(c)?;
            merge_runner_insights(&t, &from, &to)?;
            // A grant `to` has already isn't kept twice.
            t.execute(
                "DELETE FROM grants WHERE scope = 'runner:' || ?1 AND EXISTS (SELECT 1 FROM grants g WHERE g.scope = 'runner:' || ?2
                   AND g.principal = grants.principal AND g.what = grants.what AND g.deny = grants.deny)",
                params![from, to],
            )?;
            t.execute("UPDATE OR IGNORE agents SET name = ?2 WHERE name = ?1", params![from, to])?;
            t.execute("DELETE FROM agents WHERE name = ?1", [&from])?;
            t.execute(
                "INSERT INTO agents (name, labels, slots, hostname, os, arch, version, ephemeral, connected, last_seen, enrolled_at, label, machine_id)
                 VALUES (?1, '[]', 0, ?3, '', '', '', 0, 0, ?4, ?4, ?2, ?1)
                 ON CONFLICT(name) DO UPDATE SET label = COALESCE(agents.label, excluded.label), machine_id = excluded.machine_id",
                params![to, label, hostname, crate::util::now_unix()],
            )?;
            // The name it went by is the machine's from now on: a runner whose certificate says it
            // is keyed by the id as it connects (docs/machines.md, "One record a machine").
            if crate::join::is_machine_key(&to) && !crate::join::is_machine_key(&from) {
                t.execute(
                    "INSERT INTO machine_names (name, machine_id, at) VALUES (?1, ?2, ?3) ON CONFLICT(name) DO UPDATE SET machine_id = excluded.machine_id",
                    params![from, to, crate::util::now_unix()],
                )?;
            }
            t.execute("UPDATE machine_names SET machine_id = ?2 WHERE machine_id = ?1", params![from, to])?;
            t.execute("UPDATE jobs SET agent = ?2 WHERE agent = ?1", params![from, to])?;
            for at in ["$.runner", "$.avoid"] {
                t.execute(&format!("UPDATE jobs SET placement = json_set(placement, '{at}', ?2) WHERE json_extract(placement, '{at}') = ?1"), params![from, to])?;
            }
            t.execute("UPDATE ci_attempts SET runner = ?2 WHERE runner = ?1", params![from, to])?;
            for table in ["ci_rollups", "ci_runner_time", "ci_preview_removals"] {
                t.execute(&format!("UPDATE OR IGNORE {table} SET runner = ?2 WHERE runner = ?1"), params![from, to])?;
                t.execute(&format!("DELETE FROM {table} WHERE runner = ?1"), [&from])?;
            }
            t.execute("UPDATE OR IGNORE work_reap_policies SET target = ?2 WHERE scope = 'runner' AND target = ?1", params![from, to])?;
            t.execute("DELETE FROM work_reap_policies WHERE scope = 'runner' AND target = ?1", [&from])?;
            t.execute("UPDATE grants SET scope = 'runner:' || ?2 WHERE scope = 'runner:' || ?1", params![from, to])?;
            // Who enrolled it (W27-R01), which its runner processes' certificates name.
            t.execute("UPDATE OR IGNORE enrollments SET machine = ?2 WHERE machine = ?1", params![from, to])?;
            t.execute("DELETE FROM enrollments WHERE machine = ?1", [&from])?;
            for prefix in &prefixes {
                let (was, now) = (format!("{prefix}{from}"), format!("{prefix}{to}"));
                t.execute("UPDATE OR IGNORE kv SET k = ?2 WHERE k = ?1", params![was, now])?;
                t.execute("DELETE FROM kv WHERE k = ?1", [&was])?;
            }
            t.commit()?;
            Ok(())
        })
        .await
    }

    /// Job pods' records (ephemeral runners, `kiln agent --ephemeral`) kiln forgets: not
    /// connected, not in `keep` (connected again, or still inside their reconnect grace), with no
    /// job of theirs still pending, queued or running (docs/machines.md, "Finished job pods are
    /// forgotten"). Their jobs, attempts and insights keep their names. The ones forgotten.
    pub async fn forget_finished_pods(&self, keep: Vec<String>) -> anyhow::Result<Vec<String>> {
        self.call(move |c| {
            let t = tx(c)?;
            let done: Vec<String> = {
                let mut st = t.prepare(
                    "SELECT name FROM agents WHERE ephemeral = 1 AND connected = 0
                       AND NOT EXISTS (SELECT 1 FROM jobs WHERE jobs.status IN ('pending', 'queued', 'running') AND jobs.agent = agents.name)
                     ORDER BY name",
                )?;
                let rows = st.query_map([], |r| r.get::<_, String>(0))?;
                rows.collect::<Result<Vec<_>, _>>()?.into_iter().filter(|n| !keep.contains(n)).collect()
            };
            for name in &done {
                t.execute("DELETE FROM agents WHERE name = ?1 AND ephemeral = 1 AND connected = 0", [name])?;
            }
            t.commit()?;
            Ok(done)
        })
        .await
    }

    /// The name people see for agent `name`, if it has one other than its name.
    pub async fn agent_label(&self, name: String) -> anyhow::Result<Option<String>> {
        self.read(move |c| Ok(c.query_row("SELECT label FROM agents WHERE name = ?1", [name], |r| r.get::<_, Option<String>>(0)).optional()?.flatten())).await
    }

    /// Each agent's label, by name: those that have one.
    pub async fn agent_labels(&self) -> anyhow::Result<std::collections::HashMap<String, String>> {
        self.read(agent_labels_on).await
    }

    /// Each agent's machine, by name: those whose runner said it.
    pub async fn agent_machines(&self) -> anyhow::Result<std::collections::HashMap<String, String>> {
        self.read(agent_machines_on).await
    }

    // ---------------------------------------------------------------- key/value

    /// The value stored under `key`.
    pub async fn kv_get(&self, key: String) -> anyhow::Result<Option<String>> {
        self.read(move |c| {
            let v = c.query_row("SELECT v FROM kv WHERE k = ?1", [key], |r| r.get::<_, String>(0)).optional()?;
            Ok(v)
        })
        .await
    }

    /// Store `value` under `key` (replacing what was there).
    pub async fn kv_set(&self, key: String, value: String) -> anyhow::Result<()> {
        self.call(move |c| {
            c.execute("INSERT INTO kv (k, v) VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET v = excluded.v", params![key, value])?;
            Ok(())
        })
        .await
    }

    pub async fn kv_delete(&self, key: String) -> anyhow::Result<()> {
        self.call(move |c| {
            c.execute("DELETE FROM kv WHERE k = ?1", [key])?;
            Ok(())
        })
        .await
    }

    /// Every key starting with `prefix`, with its value, in key order.
    pub async fn kv_prefix(&self, prefix: String) -> anyhow::Result<Vec<(String, String)>> {
        self.read(move |c| {
            // The keys that start with `prefix` are the range from it to the least text after them all
            // ([`prefix_end`]), sought on the key (the DB query audit, 2026-11-06: a substr of each key
            // read every one, 10-17x slower); `%` and `_` are characters like any other.
            let row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<(String, String)> { Ok((r.get(0)?, r.get(1)?)) };
            let rows = match prefix_end(&prefix) {
                Some(end) => c.prepare_cached("SELECT k, v FROM kv WHERE k >= ?1 AND k < ?2 ORDER BY k")?.query_map(params![prefix, end], row)?.collect::<Result<Vec<_>, _>>()?,
                None => c.prepare_cached("SELECT k, v FROM kv WHERE k >= ?1 ORDER BY k")?.query_map([prefix], row)?.collect::<Result<Vec<_>, _>>()?,
            };
            Ok(rows)
        })
        .await
    }

    // ---------------------------------------------------------------- misc

    /// Records what `actor` did (docs/ci.md W19-R05). Within a request that changes
    /// something, it becomes part of that request's one row; elsewhere (a leg reading secrets, a
    /// background exchange, a GET's terminal session) it is a row of its own.
    pub async fn audit(&self, actor: String, action: String, detail: String) {
        if crate::audit::note(&actor, &action, &detail) {
            return;
        }
        let (principal, on_behalf_of) = match actor.split_once(" for ").or_else(|| actor.split_once(" of ")) {
            Some((p, b)) => (p.to_owned(), Some(b.to_owned())),
            None => (actor, None),
        };
        crate::audit::write(self, crate::audit::Entry { principal, on_behalf_of, action, result: "ok".into(), detail, ..Default::default() }).await;
    }

    /// Delete runs (and their logs, via the returned job ids) older than `days`.
    pub async fn prune(&self, days: u32) -> anyhow::Result<Vec<String>> {
        self.call(move |c| {
            let cutoff = crate::util::now_unix() - i64::from(days) * 86_400;
            let tx = crate::store::tx(c)?;
            let ids: Vec<String> = {
                let mut st = tx.prepare(
                    "SELECT j.id FROM jobs j JOIN runs r ON r.id = j.run_id
                     WHERE r.created_at < ?1 AND r.status NOT IN ('queued','running','pending')",
                )?;
                st.query_map([cutoff], |r| r.get(0))?.collect::<Result<Vec<_>, _>>()?
            };
            tx.execute(
                "DELETE FROM runs WHERE created_at < ?1 AND status NOT IN ('queued','running','pending')",
                [cutoff],
            )?;
            tx.commit()?;
            Ok(ids)
        })
        .await
    }
}

/// Runner `from`'s insights that `to` has for the same hour too, merged into `to`'s
/// ([`Store::move_runner`] folding a second record of a machine into its id): its legs' rollups
/// by kiln_ci's `Rollup::merge`, its connected, slot and busy seconds summed. What's left of
/// `from`'s moves as before.
fn merge_runner_insights(t: &Connection, from: &str, to: &str) -> anyhow::Result<()> {
    let both: Vec<(i64, i64, String, String)> = {
        let mut st = t.prepare(
            "SELECT f.rowid, k.rowid, f.data, k.data FROM ci_rollups f JOIN ci_rollups k
               ON k.grain = f.grain AND k.bucket = f.bucket AND k.repo_id = f.repo_id AND k.workflow = f.workflow
              AND k.job = f.job AND k.step = f.step AND k.executor = f.executor AND k.runner = ?2
             WHERE f.runner = ?1",
        )?;
        let rows = st.query_map(params![from, to], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    for (was, kept, theirs, ours) in both {
        // One that doesn't read stays `to`'s as it is.
        if let (Ok(theirs), Ok(mut ours)) = (serde_json::from_str::<kiln_ci::insights::Rollup>(&theirs), serde_json::from_str::<kiln_ci::insights::Rollup>(&ours)) {
            ours.merge(&theirs);
            t.execute("UPDATE ci_rollups SET data = ?2 WHERE rowid = ?1", params![kept, serde_json::to_string(&ours)?])?;
        }
        t.execute("DELETE FROM ci_rollups WHERE rowid = ?1", [was])?;
    }
    t.execute(
        "UPDATE ci_runner_time SET
           connected = connected + (SELECT f.connected FROM ci_runner_time f WHERE f.runner = ?1 AND f.bucket = ci_runner_time.bucket),
           slot_seconds = slot_seconds + (SELECT f.slot_seconds FROM ci_runner_time f WHERE f.runner = ?1 AND f.bucket = ci_runner_time.bucket),
           busy_seconds = busy_seconds + (SELECT f.busy_seconds FROM ci_runner_time f WHERE f.runner = ?1 AND f.bucket = ci_runner_time.bucket)
         WHERE runner = ?2 AND bucket IN (SELECT bucket FROM ci_runner_time WHERE runner = ?1)",
        params![from, to],
    )?;
    t.execute("DELETE FROM ci_runner_time WHERE runner = ?1 AND bucket IN (SELECT bucket FROM ci_runner_time WHERE runner = ?2)", params![from, to])?;
    Ok(())
}

const JOB_SELECT: &str = "SELECT id, run_id, key, display, status, labels, needs, agent, executor,
    attempt, queued_at, started_at, finished_at, exit_code, error, peak_rss, cpu_seconds, spec, matrix, placement, paused_at, paused_ms FROM jobs";

fn row_run(r: &rusqlite::Row<'_>) -> rusqlite::Result<Run> {
    Ok(Run {
        id: r.get(0)?,
        repo_id: r.get(1)?,
        repo_name: r.get(2)?,
        number: r.get(3)?,
        pipeline: r.get(4)?,
        event: r.get(5)?,
        branch: r.get(6)?,
        sha: r.get(7)?,
        message: r.get(8)?,
        author: r.get(9)?,
        status: Status::parse(&r.get::<_, String>(10)?),
        created_at: r.get(11)?,
        started_at: r.get(12)?,
        finished_at: r.get(13)?,
        error: r.get(14)?,
        concurrency_group: r.get(15)?,
    })
}

fn row_job(r: &rusqlite::Row<'_>) -> rusqlite::Result<Job> {
    Ok(Job {
        id: r.get(0)?,
        run_id: r.get(1)?,
        key: r.get(2)?,
        display: r.get(3)?,
        status: Status::parse(&r.get::<_, String>(4)?),
        labels: from_json(&r.get::<_, String>(5)?),
        needs: from_json(&r.get::<_, String>(6)?),
        agent: r.get(7)?,
        executor: r.get(8)?,
        attempt: r.get(9)?,
        queued_at: r.get(10)?,
        started_at: r.get(11)?,
        finished_at: r.get(12)?,
        exit_code: r.get(13)?,
        error: r.get(14)?,
        peak_rss: r.get::<_, Option<i64>>(15)?.and_then(|v| u64::try_from(v).ok()),
        cpu_seconds: r.get(16)?,
        spec: serde_json::from_str(&r.get::<_, String>(17)?).ok(),
        steps: Vec::new(),
        matrix: r
            .get::<_, Option<String>>(18)?
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .filter(|v| v.as_object().is_some_and(|o| !o.is_empty())),
        placement: r.get::<_, Option<String>>(19)?.and_then(|s| serde_json::from_str::<kiln_ci::sched::Placement>(&s).ok()).filter(|p| !p.is_empty()),
        paused_at: r.get(20)?,
        paused_ms: r.get(21)?,
    })
}

/// v1 jobs waiting for an agent, oldest first, `limit` of them ([`Scheduling::queued`]). `LIMIT +?1`:
/// a bound LIMIT SQLite reads as it plans, and so plans again each time it's bound, cached or not
/// (3.53's `computeLimitRegisters`); its value taken as the statement runs, the one cached is run as
/// it was planned (the DB query audit, 2026-11-06: 80 -> 40 us a turn at production's size).
fn queued_on(c: &Connection, limit: u32) -> rusqlite::Result<Vec<Job>> {
    let mut st = c.prepare_cached(&format!(
        "{JOB_SELECT} WHERE status = 'queued' AND job_id IS NULL AND paused_at IS NULL AND NOT EXISTS (
           SELECT 1 FROM runs r JOIN runs o ON o.concurrency_group = r.concurrency_group
           WHERE r.id = jobs.run_id AND o.id != r.id AND o.status IN ('queued','running','pending')
             AND (o.created_at < r.created_at OR (o.created_at = r.created_at AND o.rowid < r.rowid)))
         ORDER BY queued_at, rowid LIMIT +?1"
    ))?;
    st.query_map([limit], row_job)?.collect()
}

fn jobs_at_on(c: &Connection, run_id: &str, with_spec: bool, attempt: Option<i64>) -> anyhow::Result<Vec<Job>> {
    let mut st = c.prepare_cached(&format!(
        "{JOB_SELECT} WHERE run_id = ?1 AND (job_id IS NULL OR run_attempt = COALESCE(?2, (SELECT attempt FROM runs WHERE id = ?1))) ORDER BY rowid"
    ))?;
    let mut jobs: Vec<Job> = st.query_map(params![run_id, attempt], row_job)?.collect::<Result<Vec<_>, _>>()?;
    if !jobs.is_empty() {
        let mut by_job = steps_of_many(c, &jobs.iter().map(|j| j.id.as_str()).collect::<Vec<_>>())?;
        for j in &mut jobs {
            j.steps = by_job.remove(&j.id).unwrap_or_default();
            if !with_spec {
                j.spec = None;
            }
        }
    }
    Ok(jobs)
}

fn steps_of_many(c: &Connection, job_ids: &[&str]) -> anyhow::Result<std::collections::HashMap<String, Vec<Step>>> {
    let mut out: std::collections::HashMap<String, Vec<Step>> = std::collections::HashMap::with_capacity(job_ids.len());
    if job_ids.is_empty() {
        return Ok(out);
    }
    let json = serde_json::to_string(job_ids)?;
    let mut st = c.prepare_cached(
        "SELECT job_id, idx, name, status, started_at, finished_at, exit_code, started_seq FROM steps
         WHERE job_id IN (SELECT value FROM json_each(?1)) ORDER BY job_id, idx",
    )?;
    let rows = st.query_map([json], |r| {
        Ok((
            r.get::<_, String>(0)?,
            Step {
                idx: r.get(1)?,
                name: r.get(2)?,
                status: Status::parse(&r.get::<_, String>(3)?),
                started_at: r.get(4)?,
                finished_at: r.get(5)?,
                exit_code: r.get(6)?,
                seq: r.get(7)?,
            },
        ))
    })?;
    for row in rows {
        let (job_id, step) = row?;
        out.entry(job_id).or_default().push(step);
    }
    Ok(out)
}

fn steps_of(c: &Connection, job_id: &str) -> rusqlite::Result<Vec<Step>> {
    let mut st = c.prepare_cached(
        "SELECT idx, name, status, started_at, finished_at, exit_code, started_seq FROM steps
         WHERE job_id = ?1 ORDER BY idx",
    )?;
    st.query_map([job_id], |r| {
        Ok(Step {
            idx: r.get(0)?,
            name: r.get(1)?,
            status: Status::parse(&r.get::<_, String>(2)?),
            started_at: r.get(3)?,
            finished_at: r.get(4)?,
            exit_code: r.get(5)?,
            seq: r.get(6)?,
        })
    })?
    .collect()
}

/// Promote pending jobs whose dependencies all succeeded, skip those with a failed dependency, and
/// settle the run when every job is terminal.
/// [`Store::retry_job`]'s work in the caller's transaction (it commits): the job `id` again,
/// and every job that needs it back to wait for it. `in_run`: the run it must belong to.
fn retry_job_in(tx: &Connection, id: &str, placement: Option<kiln_ci::sched::Placement>, now: i64, in_run: Option<&str>) -> anyhow::Result<JobRetry> {
    let found: Option<(String, String, String, u32)> =
        tx.query_row("SELECT run_id, key, status, attempt FROM jobs WHERE id = ?1 AND job_id IS NULL", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).optional()?;
    let Some((run_id, key, status, attempt)) = found.filter(|(r, ..)| in_run.is_none_or(|want| want == r)) else { return Ok(JobRetry::NoSuchJob) };
    let status = Status::parse(&status);
    if !status.is_terminal() {
        return Ok(JobRetry::Refused(format!("`{key}` hasn't finished: it's {}", status.as_str())));
    }
    if status == Status::Skipped {
        return Ok(JobRetry::Refused(format!("`{key}` was skipped: retry the job it needs, or the run")));
    }
    let jobs: Vec<(String, String, Status, Vec<String>)> = {
        let mut st = tx.prepare("SELECT id, key, status, needs FROM jobs WHERE run_id = ?1")?;
        let rows = st.query_map([&run_id], |r| Ok((r.get(0)?, r.get(1)?, Status::parse(&r.get::<_, String>(2)?), from_json::<Vec<String>>(&r.get::<_, String>(3)?))))?;
        rows.collect::<Result<_, _>>()?
    };
    // Every job that needs it, directly or not, by key.
    let mut needing: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut next = vec![key.clone()];
    while let Some(k) = next.pop() {
        for (_, jk, _, needs) in &jobs {
            if needs.contains(&k) && needing.insert(jk.clone()) {
                next.push(jk.clone());
            }
        }
    }
    if let Some((_, k, ..)) = jobs.iter().find(|(_, k, s, _)| needing.contains(k) && *s == Status::Running) {
        return Ok(JobRetry::Refused(format!("`{k}` needs `{key}` and is running: wait for it, or cancel the run")));
    }
    const AGAIN: &str = "status = 'pending', attempt = attempt + 1, agent = NULL, executor = NULL, queued_at = NULL, started_at = NULL,
        finished_at = NULL, exit_code = NULL, error = NULL, peak_rss = NULL, cpu_seconds = NULL";
    let placement = placement.filter(|p| !p.is_empty()).map(|p| json(&p));
    tx.execute(&format!("UPDATE jobs SET {AGAIN}, placement = ?2 WHERE id = ?1"), params![id, placement])?;
    let mut waiting = Vec::new();
    for (jid, _, s, _) in jobs.iter().filter(|(_, k, ..)| needing.contains(k)) {
        if s.is_terminal() {
            tx.execute(&format!("UPDATE jobs SET {AGAIN}, placement = NULL WHERE id = ?1"), [jid])?;
        } else if *s == Status::Queued {
            tx.execute("UPDATE jobs SET status = 'pending', queued_at = NULL WHERE id = ?1", [jid])?;
        } else {
            continue;
        }
        waiting.push(jid.clone());
    }
    let id = id.to_owned();
    let again: Vec<&String> = std::iter::once(&id).chain(&waiting).collect();
    tx.execute(
        "UPDATE steps SET status = 'pending', started_at = NULL, finished_at = NULL, exit_code = NULL WHERE job_id IN (SELECT value FROM json_each(?1))",
        [json(&again)],
    )?;
    tx.execute("UPDATE runs SET status = 'queued', finished_at = NULL, error = NULL WHERE id = ?1 AND status IN ('succeeded','failed','cancelled','skipped','timed_out')", [&run_id])?;
    // It, its needs succeeded, is queued at once.
    advance_run(tx, &run_id, now)?;
    Ok(JobRetry::Again { run: run_id, attempt: attempt.saturating_add(1), waiting })
}

const DEP_FAILED: &str = "dependency failed";
/// Why a job is skipped when every job it needs that didn't succeed was cancelled (docs/ci.md W26-R21).
const DEP_CANCELLED: &str = "dependency cancelled";

fn advance_run(tx: &Connection, run_id: &str, now: i64) -> anyhow::Result<Option<Status>> {
    loop {
        let jobs: Vec<(String, String, &str)> = {
            let mut st = tx.prepare("SELECT id, key, status, needs, COALESCE(error, '') FROM jobs WHERE run_id = ?1")?;
            let rows = st.query_map([run_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })?;
            let mut v = Vec::new();
            let mut status_by_key = std::collections::HashMap::new();
            for row in rows {
                let (id, key, status, needs, error) = row?;
                let mut st = Status::parse(&status);
                // A job skipped because its own dependency failed propagates the failure.
                if st == Status::Skipped && error == DEP_FAILED {
                    st = Status::Failed;
                } else if st == Status::Skipped && error == DEP_CANCELLED {
                    st = Status::Cancelled;
                }
                status_by_key.insert(key.clone(), st);
                v.push((id, key, status, needs));
            }
            let mut changes = Vec::new();
            for (id, _key, status, needs) in v {
                if Status::parse(&status) != Status::Pending {
                    continue;
                }
                let needs: Vec<String> = from_json(&needs);
                let states: Vec<Status> = needs
                    .iter()
                    .map(|n| status_by_key.get(n).copied().unwrap_or(Status::Succeeded))
                    .collect();
                if states.iter().any(|s| s.is_terminal() && !s.is_success()) {
                    let cancelled = states.iter().all(|s| !s.is_terminal() || s.is_success() || *s == Status::Cancelled);
                    changes.push((id, "skipped".to_owned(), if cancelled { DEP_CANCELLED } else { DEP_FAILED }));
                } else if states.iter().all(|s| s.is_success()) {
                    changes.push((id, "queued".to_owned(), DEP_FAILED));
                }
            }
            changes
        };
        if jobs.is_empty() {
            break;
        }
        for (id, status, why) in &jobs {
            if status == "queued" {
                tx.execute(
                    "UPDATE jobs SET status = 'queued', queued_at = ?2 WHERE id = ?1",
                    params![id, now],
                )?;
            } else {
                tx.execute(
                    "UPDATE jobs SET status = 'skipped', finished_at = ?2, error = ?3 WHERE id = ?1",
                    params![id, now, why],
                )?;
                tx.execute("UPDATE steps SET status = 'skipped' WHERE job_id = ?1", [id])?;
            }
        }
    }
    let statuses: Vec<Status> = {
        let mut st = tx.prepare("SELECT status FROM jobs WHERE run_id = ?1")?;
        st.query_map([run_id], |r| r.get::<_, String>(0))?
            .map(|s| s.map(|s| Status::parse(&s)))
            .collect::<Result<Vec<_>, _>>()?
    };
    if statuses.iter().all(|s| s.is_terminal()) {
        let status = if statuses.contains(&Status::Cancelled) {
            Status::Cancelled
        } else if statuses.contains(&Status::TimedOut) {
            Status::TimedOut
        } else if statuses.iter().any(|s| !s.is_success()) {
            Status::Failed
        } else {
            Status::Succeeded
        };
        tx.execute(
            "UPDATE runs SET status = ?2, finished_at = ?3 WHERE id = ?1",
            params![run_id, status.as_str(), now],
        )?;
        return Ok(Some(status));
    }
    Ok(None)
}

// ------------------------------------------------------- reads kept in memory (goal 10, plan 01a1a87b2dae step 2)

/// Every agent's row, connected first ([`Store::agents`]).
fn agents_on(c: &Connection) -> anyhow::Result<Vec<AgentRow>> {
    let mut st = c.prepare(
        "SELECT name, labels, slots, hostname, os, arch, version, ephemeral, connected,
                last_seen, enrolled_at FROM agents ORDER BY connected DESC, COALESCE(label, name)",
    )?;
    let rows = st.query_map([], |r| {
        Ok(AgentRow {
            name: r.get(0)?,
            labels: from_json(&r.get::<_, String>(1)?),
            slots: r.get(2)?,
            hostname: r.get(3)?,
            os: r.get(4)?,
            arch: r.get(5)?,
            version: r.get(6)?,
            ephemeral: r.get(7)?,
            connected: r.get(8)?,
            last_seen: r.get(9)?,
            enrolled_at: r.get(10)?,
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// Each agent's label, by name: those with one ([`Store::agent_labels`]).
fn agent_labels_on(c: &Connection) -> anyhow::Result<std::collections::HashMap<String, String>> {
    let mut st = c.prepare("SELECT name, label FROM agents WHERE label IS NOT NULL")?;
    let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Each agent's machine, by name: those whose runner said it ([`Store::agent_machines`]).
fn agent_machines_on(c: &Connection) -> anyhow::Result<std::collections::HashMap<String, String>> {
    let mut st = c.prepare("SELECT name, machine_id FROM agents WHERE machine_id IS NOT NULL")?;
    let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The tables the runners' rows are in: `agents` alone, written as a runner connects, goes, is
/// labelled or says its machine, never as it's heard from (its live record has that).
pub const AGENT_ROWS_FROM: &[&str] = &["agents"];

/// What `GET /api/agents` and the overview read of the store ([`crate::hub::Hub::agent_list`]): every
/// agent's row, label and machine, kept in memory (`crate::reads::Kept`).
#[derive(Debug, Clone, Default)]
pub struct AgentRows {
    pub rows: Vec<AgentRow>,
    pub labels: std::collections::HashMap<String, String>,
    pub machines: std::collections::HashMap<String, String>,
}

/// The runners' rows as the store holds them now, in one read.
pub fn agent_rows(c: &Connection) -> anyhow::Result<AgentRows> {
    Ok(AgentRows { rows: agents_on(c)?, labels: agent_labels_on(c)?, machines: agent_machines_on(c)? })
}

/// Runs, newest first: of repository `repo` (its id or name) or all, created before `before` when
/// given, `limit` of them (500 at most) ([`Store::runs`]).
pub fn runs_on(c: &Connection, repo: Option<&str>, limit: u32, before: Option<i64>) -> anyhow::Result<Vec<Run>> {
    let mut st = c.prepare(
        "SELECT r.id, r.repo_id, p.name, r.number, r.pipeline, r.event, r.branch, r.sha,
                r.message, r.author, r.status, r.created_at, r.started_at, r.finished_at,
                r.error, r.concurrency_group
         FROM runs r JOIN repos p ON p.id = r.repo_id
         WHERE (?1 IS NULL OR p.id = ?1 OR p.name = ?1)
           AND (?3 IS NULL OR r.created_at < ?3)
         ORDER BY r.created_at DESC, r.number DESC LIMIT +?2",
    )?;
    let rows = st.query_map(params![repo, limit.min(500), before], row_run)?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// The runners and executors the legs of each run `ids` names ran on, by run ([`Store::run_hosts`]).
pub fn run_hosts_on(c: &Connection, ids: &[String]) -> anyhow::Result<std::collections::HashMap<String, (Vec<String>, Vec<String>)>> {
    let mut out: std::collections::HashMap<String, (Vec<String>, Vec<String>)> = std::collections::HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    let mut st = c.prepare("SELECT run_id, agent, executor FROM jobs WHERE run_id IN (SELECT value FROM json_each(?1)) AND (agent IS NOT NULL OR executor IS NOT NULL) ORDER BY run_id")?;
    let rows = st.query_map([serde_json::to_string(ids)?], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?)))?;
    for row in rows {
        let (run, agent, executor) = row?;
        let hosts = out.entry(run).or_default();
        for (list, v) in [(&mut hosts.0, agent), (&mut hosts.1, executor)] {
            if let Some(v) = v.filter(|v| !v.is_empty())
                && !list.contains(&v)
            {
                list.push(v);
            }
        }
    }
    Ok(out)
}

/// The statements of the last day's figures ([`stats_in`]): its jobs by status, its jobs by hour, its runs,
/// and its jobs' durations in order. `?1`: when the day began; `?2`: the repositories (their names, a JSON
/// array), or NULL for all of them.
fn stats_sql() -> [String; 4] {
    // A run is theirs by its repository, and a job by its run's, looked up for each job a figure reads,
    // where a list of every run of theirs was made first: as long as the day's jobs take, not as long as
    // the repositories' history (the DB query audit, 2026-11-06: among two repositories the jobs by
    // status 3.3 ms -> 98 us at production's size, 65 ms -> 253 us at ten times it).
    const RUNS_IN: &str = "(?2 IS NULL OR repo_id IN (SELECT id FROM repos WHERE name IN (SELECT value FROM json_each(?2))))";
    const JOBS_IN: &str = "(?2 IS NULL OR (SELECT r.repo_id FROM runs r WHERE r.id = jobs.run_id) IN (SELECT id FROM repos WHERE name IN (SELECT value FROM json_each(?2))))";
    [
        // The day's jobs (those that finished in it, and those that haven't that were queued in it) and
        // those queued or running from before it: each of the three sought on an index (when it finished,
        // its not having, its status), where every job was read for an expression none has (the DB query
        // audit: 3.5 ms -> 87 us at production's size, 79 ms -> 188 us at ten times it). `+status`: grouped
        // once found, not walked in its index's order.
        format!(
            "SELECT status, COUNT(*) FROM jobs
             WHERE (finished_at >= ?1 OR (finished_at IS NULL AND queued_at >= ?1) OR status IN ('queued','running'))
               AND {JOBS_IN} GROUP BY +status"
        ),
        format!(
            "SELECT (finished_at / 3600) * 3600 AS h,
                    SUM(status = 'succeeded'), SUM(status IN ('failed','timed_out')),
                    AVG(finished_at - started_at)
             FROM jobs WHERE finished_at >= ?1 AND {JOBS_IN} GROUP BY h ORDER BY h"
        ),
        // The day's runs, and how many of them failed and how many succeeded, in one pass over them
        // sought by when they were made (the DB query audit: three statements as one, the status read
        // off each run rather than an index of it walked).
        format!("SELECT COUNT(*), COALESCE(SUM(status IN ('failed','timed_out')), 0), COALESCE(SUM(status = 'succeeded'), 0) FROM runs WHERE created_at >= ?1 AND {RUNS_IN}"),
        // The median is the one at half their count: one pass over the day's jobs, where an OFFSET
        // counted them in another first.
        format!("SELECT finished_at - started_at AS d FROM jobs WHERE finished_at >= ?1 AND started_at IS NOT NULL AND {JOBS_IN} ORDER BY d"),
    ]
}

/// The last day's runs and jobs ([`Store::stats`]) from `since` on, every repository's or `among` these
/// (their names, as a JSON array).
fn stats_in(c: &Connection, since: i64, among: Option<&str>) -> anyhow::Result<serde_json::Value> {
    // Each kept prepared, on a read connection of the pool's (the DB query audit, 2026-11-06: 55 us a read
    // compiling the five of them, the day's figures and their end).
    let [by_status_sql, hourly_sql, runs_sql, durations_sql] = stats_sql();
    let mut by_status = serde_json::Map::new();
    {
        let mut st = c.prepare_cached(&by_status_sql)?;
        let rows = st.query_map(params![since, among], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        for row in rows {
            let (s, n) = row?;
            by_status.insert(s, n.into());
        }
    }
    let mut hourly = Vec::new();
    {
        let mut st = c.prepare_cached(&hourly_sql)?;
        let rows = st.query_map(params![since, among], |r| {
            Ok(serde_json::json!({
                "ts": r.get::<_, i64>(0)?,
                "succeeded": r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                "failed": r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                "avg_seconds": r.get::<_, Option<f64>>(3)?.unwrap_or(0.0),
            }))
        })?;
        let mut found = std::collections::HashMap::new();
        for row in rows {
            let v = row?;
            found.insert(v.get("ts").and_then(serde_json::Value::as_i64).unwrap_or(0), v);
        }
        // A fixed 24-bucket series (zero-filled) so charts keep a real time axis.
        let first = (since / 3600 + 1) * 3600;
        for h in 0..24 {
            let ts = first + h * 3600;
            hourly.push(found.remove(&ts).unwrap_or_else(|| {
                serde_json::json!({ "ts": ts, "succeeded": 0, "failed": 0, "avg_seconds": 0.0 })
            }));
        }
    }
    let (runs, failed, succeeded): (i64, i64, i64) = c.prepare_cached(&runs_sql)?.query_row(params![since, among], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    let durations: Vec<i64> = c.prepare_cached(&durations_sql)?.query_map(params![since, among], |r| r.get(0))?.collect::<Result<_, _>>()?;
    Ok(serde_json::json!({
        "runs_24h": runs,
        "runs_failed_24h": failed,
        "runs_succeeded_24h": succeeded,
        "median_job_seconds": durations.get(durations.len() / 2).copied().unwrap_or(0),
        "jobs_by_status": by_status,
        "hourly": hourly,
    }))
}

/// The tables the last day's figures are made of.
pub const STATS_FROM: &[&str] = &["runs", "jobs", "repos"];

/// The last day's figures of every repository ([`Store::stats`]), kept in memory (`crate::reads::Kept`)
/// with the seconds they hold through whatever isn't written: made at `made_at`, they're what a read
/// at any second up to `until` would say, the window then (the day up to that second) having lost
/// none of the rows it counted and its hours being the same ([`stats_now`]).
#[derive(Debug, Clone)]
pub struct Stats {
    pub json: serde_json::Value,
    pub made_at: i64,
    pub until: i64,
}

impl Stats {
    /// Whether they're what a read now would say (the store's tables aside).
    pub fn holds_now(&self) -> bool {
        (self.made_at..=self.until).contains(&crate::util::now_unix())
    }
}

/// The last day's figures of every repository as the store holds them now, and until when they hold
/// ([`stats_at`]).
pub fn stats_now(c: &Connection) -> anyhow::Result<Stats> {
    stats_at(c, crate::util::now_unix())
}

/// The last day's figures of every repository at second `now`, and until when they hold. A read at second
/// `t` counts the rows of the day before it (from `t - 86400` on) and buckets their hours from the one after
/// `t - 86400`'s: past `now`, the window loses rows only as the oldest counted by its time leaves it (a
/// second after it's a day old: a run by when it was made, a job by when it finished, or was queued for one
/// that hasn't), and its hours change only with `t`'s hour.
fn stats_at(c: &Connection, now: i64) -> anyhow::Result<Stats> {
    let since = now - 86_400;
    let json = stats_in(c, since, None)?;
    // Each arm on an index: the runs by when they were made, the unfinished jobs by their not having, the
    // finished by when they did (the DB query audit, 2026-11-06: 133x faster at production's size, where
    // every job was read for an expression no index has).
    let oldest: Option<i64> = c
        .prepare_cached(
            "SELECT MIN(x) FROM (SELECT MIN(created_at) AS x FROM runs WHERE created_at >= ?1
                             UNION ALL SELECT MIN(queued_at) FROM jobs WHERE finished_at IS NULL AND queued_at >= ?1
                             UNION ALL SELECT MIN(finished_at) FROM jobs WHERE finished_at >= ?1)",
        )?
        .query_row([since], |r| r.get(0))?;
    let hour_ends = now.div_euclid(3600) * 3600 + 3599;
    Ok(Stats { json, made_at: now, until: oldest.map_or(hour_ends, |x| hour_ends.min(x + 86_400)) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline;

    /// A read of its own on `reads` from `at`, given back a millisecond later.
    fn b17_lone(reads: &Reads, at: u64) -> anyhow::Result<()> {
        let c = reads.take_at(at)?;
        let n: i64 = c.query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))?;
        anyhow::ensure!(n > 0, "kiln.db's schema read");
        reads.give_at(c, true, at.saturating_add(1));
        Ok(())
    }

    /// `n` reads at once on `reads` from `at`, given back two milliseconds later: the connections they opened.
    fn b17_burst(reads: &Reads, n: usize, at: u64) -> anyhow::Result<u64> {
        let before = reads.opened.load(Ordering::Relaxed);
        let taken = (0..n).map(|_| reads.take_at(at)).collect::<anyhow::Result<Vec<Counted>>>()?;
        for c in taken {
            reads.give_at(c, true, at.saturating_add(2));
        }
        Ok(reads.opened.load(Ordering::Relaxed).saturating_sub(before))
    }

    /// Goal 11's audit, row B17: the levels of reads that come back find their connections open, however long
    /// they were away. Production's shape: a lone read each second, and a burst of three each minute. The first
    /// burst opens three. Nothing is learned of its levels yet, so they're kept as long as the reads have stayed
    /// away and come back (the lone reads' second), and close between the first two bursts, one a read, highest
    /// first. The second burst opens them again and learns the minute. Every burst after finds its three open, a
    /// minute after the last: where the 5 s idle close (bb60a0d0013) reopened two at every burst, 2.0 ms each.
    /// Place 0's, the lone read's, is never closed. Times are given, not waited for.
    #[test]
    fn g11_b17_a_burst_that_comes_back_finds_its_connections_open() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("kiln.db");
        drop(Store::open(&path)?);
        let reads = Reads::with_places(&path, 4);
        let (mut opens, mut kept) = (Vec::new(), Vec::new());
        for minute in 0..5u64 {
            let start = minute * 60_000;
            opens.push(b17_burst(&reads, 3, start)?);
            kept.push(reads.kept());
            for second in 1..60u64 {
                b17_lone(&reads, start + second * 1000)?;
            }
            kept.push(reads.kept());
        }
        anyhow::ensure!(opens == [3, 2, 0, 0, 0], "connections each burst opened: {opens:?}");
        anyhow::ensure!(kept == [3, 1, 3, 3, 3, 3, 3, 3, 3, 3], "connections kept after each burst and each minute: {kept:?}");
        // Away longer than ever: the burst's levels close, and the lone read's place is kept.
        let late = 5 * 60_000 + 10 * 60_000;
        for second in 0..3u64 {
            b17_lone(&reads, late + second * 1000)?;
        }
        anyhow::ensure!(reads.kept() == 1 && reads.places.first().is_some_and(|p| !p.is_empty()), "{} kept", reads.kept());
        // Back after ten minutes: an open each, once, and kept across ten minutes from then on.
        anyhow::ensure!(b17_burst(&reads, 3, late + 5000)? == 2);
        for second in 1..600u64 {
            b17_lone(&reads, late + 5000 + second * 1000)?;
        }
        anyhow::ensure!(b17_burst(&reads, 3, late + 5000 + 600_000)? == 0, "ten minutes away: kept");
        Ok(())
    }

    /// Goal 11's audit, row B17: a burst that doesn't come back gives its connections back. A burst of four at
    /// the start, then a lone read each second: the burst's levels, none of which came back, are kept as long as
    /// the lone reads stayed away and came back, then each read giving its connection back closes the highest
    /// place's, one a read, until the lone read's is left. While no level has come back, nothing closes.
    #[test]
    fn g11_b17_a_burst_that_never_comes_back_gives_its_connections_back() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("kiln.db");
        drop(Store::open(&path)?);
        let reads = Reads::with_places(&path, 4);
        anyhow::ensure!(b17_burst(&reads, 4, 0)? == 4);
        // No level has come back yet: a close can't be told from a reopen to come.
        anyhow::ensure!(reads.sweep(1_000_000).is_none() && reads.kept() == 4, "{} kept", reads.kept());
        let mut kept = Vec::new();
        for second in 1..6u64 {
            b17_lone(&reads, second * 1000)?;
            kept.push(reads.kept());
        }
        anyhow::ensure!(kept == [3, 2, 1, 1, 1], "connections kept after each lone read: {kept:?}");
        anyhow::ensure!(reads.places.first().is_some_and(|p| !p.is_empty()), "the lone read's is kept");
        Ok(())
    }

    /// Goal 11's audit, row B17: a level's connection is kept while its quiet is within its bound and closed past
    /// it, the lone read's place never; and none whose level reads reach now, as reads racing for the lowest place
    /// may leave one in a place above them.
    #[test]
    fn g11_b17_a_level_is_kept_within_its_bound_and_while_reached() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("kiln.db");
        drop(Store::open(&path)?);
        let reads = Reads::with_places(&path, 4);
        anyhow::ensure!(b17_burst(&reads, 2, 0)? == 2);
        anyhow::ensure!(b17_burst(&reads, 2, 1000)? == 0, "back after a second: both kept");
        // Level 2 came back after 998 ms, its bound, and has been quiet since 1002, while one read runs.
        let a = reads.take_at(1500)?;
        anyhow::ensure!(reads.sweep(1900).is_none() && reads.kept() == 1, "within its bound: kept");
        let stale = reads.sweep(2100);
        anyhow::ensure!(stale.is_some() && reads.kept() == 0, "past it: closed");
        drop(stale);
        reads.give_at(a, true, 2101);
        anyhow::ensure!(reads.kept() == 1 && reads.sweep(1 << 40).is_none(), "the lone read's place is never closed");
        // Three reads at once, and a connection in place 2 as a race can leave one: level 3 is reached, so it's kept.
        let three = (0..3).map(|_| reads.take_at(3000)).collect::<anyhow::Result<Vec<Counted>>>()?;
        let raced = reads.open()?;
        anyhow::ensure!(reads.places.get(2).is_some_and(|p| p.push(raced).is_ok()), "place 2 was free");
        anyhow::ensure!(reads.sweep(1 << 40).is_none(), "level 3 is reached now: kept");
        for c in three {
            reads.give_at(c, true, 3001);
        }
        anyhow::ensure!(reads.kept() == 4 && reads.busy.load(Ordering::Relaxed) == 0, "{} kept", reads.kept());
        Ok(())
    }

    /// The DB query audit (2026-11-06): a read connection keeps 64 statements prepared, not rusqlite's 16
    /// (forty statements apart, each still held), and its statements are counted with its page cache, the
    /// bound of them as many of [`STATEMENT_BYTES`] as it keeps; the last day's figures' statements, cached,
    /// are each within it.
    #[test]
    fn dbq_r4_read_connections_keep_their_statements_counted() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("kiln.db");
        drop(Store::open(&path)?);
        let reads = Reads::new(&path);
        let mut c = reads.take()?;
        anyhow::ensure!(c.bound == cache_bound(&c) + READER_STATEMENTS * STATEMENT_BYTES, "{}", c.bound);
        let bare = capture::statements_used(&c);
        c.prepare_cached("SELECT 0 + 1")?;
        let one = capture::statements_used(&c).saturating_sub(bare);
        for n in 2..=40 {
            c.prepare_cached(&format!("SELECT 0 + {n}"))?;
        }
        let forty = capture::statements_used(&c).saturating_sub(bare);
        anyhow::ensure!(one > 0 && forty >= 36 * one, "forty statements held, not sixteen: {forty} bytes, {one} each");
        let before = c.held;
        for sql in stats_sql() {
            let was = capture::statements_used(&c);
            c.prepare_cached(&sql)?;
            let each = capture::statements_used(&c).saturating_sub(was);
            anyhow::ensure!(each > 0 && each <= STATEMENT_BYTES, "{each} bytes: {sql}");
        }
        c.look();
        anyhow::ensure!(c.held > before, "the statements are counted: {} then {}", before, c.held);
        Ok(())
    }

    /// Goal 5, plan 01a1a59c2aae step 2: a store's reads take read-only connections of their own,
    /// alongside its writer: a read sees each write committed before it, many run at once while a
    /// write holds the writer, and one that would write is refused, in a file's store and in memory.
    #[test]
    fn g5_reads_run_beside_the_writer_and_never_write() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        crate::rt::block_on(async move {
            for s in [Store::open(&dir.path().join("kiln.db"))?, Store::in_memory()?] {
                s.kv_set("k".into(), "one".into()).await?;
                anyhow::ensure!(s.kv_get("k".into()).await?.as_deref() == Some("one"), "a read sees the write before it");
                let refused = s.read(|c| Ok(c.execute("INSERT INTO kv (k, v) VALUES ('x', 'y')", [])?)).await;
                anyhow::ensure!(refused.is_err(), "a read that writes is refused: {refused:?}");
                s.call(|c| Ok(c.execute("INSERT INTO kv (k, v) VALUES ('x', 'y')", [])?)).await?;
                anyhow::ensure!(s.kv_get("x".into()).await?.as_deref() == Some("y"), "the writer writes after a refused read");
            }
            // A file's: reads at once while the writer holds a transaction open, each seeing what was
            // committed before it.
            let s = Store::open(&dir.path().join("held.db"))?;
            s.kv_set("k".into(), "before".into()).await?;
            let (held_tx, held) = futures::channel::oneshot::channel::<()>();
            let (go_tx, go) = std::sync::mpsc::channel::<()>();
            let writer = s.call(move |c| {
                let t = tx(c)?;
                t.execute("UPDATE kv SET v = 'during' WHERE k = 'k'", [])?;
                let _ = held_tx.send(());
                let _ = go.recv_timeout(std::time::Duration::from_secs(30));
                t.commit()?;
                Ok(())
            });
            let readers = async {
                let _ = held.await;
                let reads: Vec<_> = (0..8).map(|_| s.kv_get("k".into())).collect();
                let seen = futures::future::try_join_all(reads).await;
                let _ = go_tx.send(());
                seen
            };
            let (wrote, seen) = futures::join!(writer, readers);
            wrote?;
            anyhow::ensure!(seen?.iter().all(|v| v.as_deref() == Some("before")), "reads ran beside the open write, seeing what was committed");
            anyhow::ensure!(s.kv_get("k".into()).await?.as_deref() == Some("during"), "and the write once committed");
            anyhow::Ok(())
        })
    }

    /// Groups wide enough that a test says what's in each (goal 5, plan 01a1a59c2aae).
    const WIDE: Bounds = Bounds { calls: 1024, time: Duration::from_secs(60) };

    /// The stores a group commit is tried on: in memory, in a file, and in a file through the cluster
    /// group, each writer's groups within `bounds`.
    fn three(dir: &Path, bounds: Bounds) -> anyhow::Result<Vec<(&'static str, Store)>> {
        Ok(vec![
            ("in memory", Store::memory(bounds)?),
            ("in a file", Store::open_with(&dir.join("file.db"), None, bounds)?),
            ("through the cluster group", Store::open_with(&dir.join("grouped.db"), Some(dir.join("cluster").as_path()), bounds)?),
        ])
    }

    /// Runs `calls` on `s` with its writer held first (by a job that runs alone), so that every one is
    /// waiting as it's let go: each sent in turn while it's held (a join of fewer than 30 polls its
    /// futures in turn, each sending its call the first time), then the writer let go. What each
    /// returned, in turn.
    async fn queued<T, Fut: std::future::Future<Output = T>>(s: &Store, calls: Vec<Fut>) -> anyhow::Result<Vec<T>> {
        let (held_tx, held) = futures::channel::oneshot::channel::<()>();
        let (go_tx, go) = std::sync::mpsc::channel::<()>();
        let holder = s.alone(move |_| {
            let _ = held_tx.send(());
            let _ = go.recv_timeout(Duration::from_secs(30));
            Ok(())
        });
        let rest = async {
            let _ = held.await;
            let go = async {
                let _ = go_tx.send(());
            };
            futures::join!(futures::future::join_all(calls), go).0
        };
        let (held, out) = futures::join!(holder, rest);
        held?;
        Ok(out)
    }

    /// A call that does nothing and, as its caller is told how its group ended, reads how many groups its
    /// writer has counted (on the writer's thread, in that moment), and says so.
    struct Counting {
        counted: Arc<AtomicU64>,
        found: std::sync::mpsc::Sender<u64>,
    }

    impl Call for Counting {
        fn run(self: Box<Self>, _conn: &mut Connection) -> Ran {
            let Counting { counted, found } = *self;
            Ran {
                kept: true,
                tell: Box::new(move |_: Told| {
                    let _ = found.send(counted.load(Ordering::SeqCst));
                }),
            }
        }

        fn refuse(self: Box<Self>, _why: &anyhow::Error) {}
    }

    /// Goal 5, plan 01a1a59c2aae step 2, and the flaky tests under load (2026-11-06): a group is counted
    /// before its callers are told it committed, so a caller that looks as soon as it's answered finds
    /// its group among those counted. Told first and counted after, the writer let a loaded machine's
    /// caller find the count from before ("the calls waiting were one group, not 0"); here the call reads
    /// the count as it's told, on the writer's thread, which the old order failed every time: in memory,
    /// in a file, and through the cluster group.
    #[test]
    fn g5_s2_a_group_is_counted_before_its_callers_are_told() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        for (kind, s) in three(dir.path(), WIDE)? {
            let before = s.groups();
            let (found, told) = std::sync::mpsc::channel();
            let call = Counting { counted: Arc::clone(&s.inner.writer.seen.0), found };
            anyhow::ensure!(s.inner.writer.send(Errand::Call { call: Box::new(call), local: false }), "{kind}: the writer has stopped");
            // The bound only ends a hang.
            let counted = told.recv_timeout(Duration::from_secs(300)).map_err(|_| anyhow::anyhow!("{kind}: never told"))?;
            anyhow::ensure!(counted == before + 1, "{kind}: told its group committed with {counted} groups counted, {before} before it: told before it was counted");
        }
        Ok(())
    }

    /// Goal 5, plan 01a1a59c2aae step 2 (group commit): the calls waiting for the writer are committed
    /// together, in one group, in the order they were sent, each seeing what those before it wrote,
    /// and each caller answered with what its own returned: in memory, in a file, and through the
    /// cluster group, where each write still has its number.
    #[test]
    fn g5_s2_a_group_commits_the_calls_waiting_in_the_order_they_were_sent() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let stores = three(dir.path(), WIDE)?;
        crate::rt::block_on(async move {
            for (kind, s) in stores {
                let before = s.groups();
                let n: i64 = 24;
                let calls: Vec<_> = (0..n)
                    .map(|i| {
                        s.call(move |c| {
                            // The calls kept before it: its place, when they ran in turn.
                            let seen: i64 = c.query_row("SELECT COUNT(*) FROM kv WHERE k LIKE 'order-%'", [], |r| r.get(0))?;
                            c.execute("INSERT INTO kv (k, v) VALUES (?1, ?2)", params![format!("order-{i:02}"), seen.to_string()])?;
                            Ok(seen)
                        })
                    })
                    .collect();
                let seen = queued(&s, calls).await?.into_iter().collect::<anyhow::Result<Vec<i64>>>()?;
                anyhow::ensure!(seen == (0..n).collect::<Vec<_>>(), "{kind}: each saw those sent before it: {seen:?}");
                anyhow::ensure!(s.groups() - before == 1, "{kind}: the calls waiting were one group, not {}", s.groups() - before);
                for i in 0..n {
                    let kept = s.kv_get(format!("order-{i:02}")).await?;
                    anyhow::ensure!(kept == Some(i.to_string()), "{kind}: order-{i:02} kept as {kept:?}");
                }
                if s.grouped() {
                    s.flush_group()?;
                    anyhow::ensure!(s.group_standing().map(|(seq, _)| seq) == Some(u64::try_from(n)?), "{kind}: each write its number: {:?}", s.group_standing());
                }
            }
            anyhow::Ok(())
        })
    }

    /// A panic injected into a store call, as a bug would raise it.
    #[allow(clippy::panic)]
    fn injected() -> anyhow::Result<()> {
        panic!("injected into a store call")
    }

    /// Goal 5, plan 01a1a59c2aae step 2 (group commit): one call's failure is its own. In one group, a
    /// call that panics is taken back (what it wrote is gone) and answered so; one that fails keeps
    /// what it wrote, as calls always have, and is answered with its own error; through the cluster
    /// group, one whose change can't be logged (it touched this node's own tables) is taken back; and
    /// the calls around them are committed and answered with what they returned.
    #[test]
    fn g5_s2_one_calls_failure_is_its_own() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let stores = three(dir.path(), WIDE)?;
        crate::rt::block_on(async move {
            for (kind, s) in stores {
                let before = s.groups();
                let calls: Vec<futures::future::BoxFuture<'_, anyhow::Result<&'static str>>> = vec![
                    Box::pin(s.call(|c| {
                        c.execute("INSERT INTO kv (k, v) VALUES ('before', 'x')", [])?;
                        Ok("before")
                    })),
                    Box::pin(s.call(|c| {
                        c.execute("INSERT INTO kv (k, v) VALUES ('panicked', 'x')", [])?;
                        injected()?;
                        Ok("panicked")
                    })),
                    Box::pin(s.call(|c| -> anyhow::Result<&'static str> {
                        c.execute("INSERT INTO kv (k, v) VALUES ('failed', 'x')", [])?;
                        anyhow::bail!("failed after writing")
                    })),
                    Box::pin(s.call_local(|c| {
                        c.execute("INSERT INTO ci_log_indexed (leg, at, bytes) VALUES ('local', 1, 2)", [])?;
                        Ok("local")
                    })),
                    Box::pin(s.call(|c| {
                        c.execute("INSERT INTO ci_log_indexed (leg, at, bytes) VALUES ('stray', 1, 2)", [])?;
                        Ok("stray")
                    })),
                    Box::pin(s.call(|c| {
                        c.execute("INSERT INTO kv (k, v) VALUES ('after', 'x')", [])?;
                        Ok("after")
                    })),
                ];
                let out: Vec<Result<&str, String>> = queued(&s, calls).await?.into_iter().map(|r| r.map_err(|e| format!("{e:#}"))).collect();
                anyhow::ensure!(s.groups() - before == 1, "{kind}: one group, not {}", s.groups() - before);
                let grouped = s.grouped();
                let fits = match out.as_slice() {
                    [Ok("before"), Err(panicked), Err(failed), Ok("local"), stray, Ok("after")] => {
                        panicked.contains("panicked")
                            && failed.contains("failed after writing")
                            && match stray {
                                Err(e) => grouped && e.contains("this node's own tables"),
                                Ok(s) => !grouped && *s == "stray",
                            }
                    }
                    _ => false,
                };
                anyhow::ensure!(fits, "{kind}: each answered with its own: {out:?}");
                for (k, kept) in [("before", true), ("panicked", false), ("failed", true), ("after", true)] {
                    anyhow::ensure!(s.kv_get(k.into()).await?.is_some() == kept, "{kind}: {k} {}", if kept { "kept" } else { "taken back" });
                }
                let legs: Vec<String> = s.read(|c| Ok(c.prepare("SELECT leg FROM ci_log_indexed ORDER BY leg")?.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?)).await?;
                anyhow::ensure!(legs == if grouped { vec!["local"] } else { vec!["local", "stray"] }, "{kind}: this node's own rows {legs:?}");
                if grouped {
                    s.flush_group()?;
                    anyhow::ensure!(s.group_standing().map(|(seq, _)| seq) == Some(3), "{kind}: before, failed and after numbered: {:?}", s.group_standing());
                }
            }
            anyhow::Ok(())
        })
    }

    /// Goal 5, plan 01a1a59c2aae step 2 (group commit): a group's transaction that ends inside a call
    /// (SQLite rolls one back itself on a few errors; here the call's own `ROLLBACK`) takes what the
    /// calls before it in the group wrote with it, and each of them is told so; the calls after it are
    /// a group of their own.
    #[test]
    fn g5_s2_a_transaction_ended_inside_a_call_is_told_to_each_call_it_took() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let stores = three(dir.path(), WIDE)?;
        crate::rt::block_on(async move {
            for (kind, s) in stores {
                let calls: Vec<futures::future::BoxFuture<'_, anyhow::Result<()>>> = vec![
                    Box::pin(s.kv_set("lost".into(), "x".into())),
                    Box::pin(s.call(|c| Ok(c.execute_batch("ROLLBACK")?))),
                    Box::pin(s.kv_set("kept".into(), "x".into())),
                ];
                let out: Vec<Result<(), String>> = queued(&s, calls).await?.into_iter().map(|r| r.map_err(|e| format!("{e:#}"))).collect();
                let told = |r: &Result<(), String>| r.as_ref().is_err_and(|e| e.contains("transaction ended inside a store call"));
                anyhow::ensure!(matches!(out.as_slice(), [a, b, Ok(())] if told(a) && told(b)), "{kind}: {out:?}");
                anyhow::ensure!(s.kv_get("lost".into()).await?.is_none() && s.kv_get("kept".into()).await?.is_some(), "{kind}: what was told");
            }
            anyhow::Ok(())
        })
    }

    /// Goal 5, plan 01a1a59c2aae step 2 (group commit): a call answered is on disk. Each caller of a
    /// group, as it's answered, finds its row from a connection of its own to the file; and the store
    /// opened again has every one, through the cluster group with each its number.
    #[test]
    fn g5_s2_a_call_answered_is_on_disk() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let cluster = dir.path().join("cluster");
        for grouped in [false, true] {
            let db = dir.path().join(if grouped { "grouped.db" } else { "file.db" });
            let s = Store::open_with(&db, grouped.then_some(cluster.as_path()), WIDE)?;
            let n: i64 = 20;
            let groups = crate::rt::block_on({
                let (s, db) = (s.clone(), db.clone());
                async move {
                    let before = s.groups();
                    let calls: Vec<_> = (0..n)
                        .map(|i| {
                            let (s, db) = (s.clone(), db.clone());
                            async move {
                                let k = format!("durable-{i:02}");
                                s.kv_set(k.clone(), "x".into()).await?;
                                // Answered, so committed: a connection of its own to the file sees it.
                                let v: Option<String> = Connection::open(db.as_path())?.query_row("SELECT v FROM kv WHERE k = ?1", [&k], |r| r.get(0)).optional()?;
                                anyhow::ensure!(v.as_deref() == Some("x"), "{k} answered but not on disk");
                                anyhow::Ok(())
                            }
                        })
                        .collect();
                    for r in queued(&s, calls).await? {
                        r?;
                    }
                    anyhow::Ok(s.groups() - before)
                }
            })?;
            anyhow::ensure!(groups == 1, "grouped {grouped}: one group, not {groups}");
            drop(s);
            let again = if grouped { Store::open_grouped(&db, &cluster)? } else { Store::open(&db)? };
            let kept: i64 = crate::rt::block_on({
                let again = again.clone();
                async move { again.read(|c| Ok(c.query_row("SELECT COUNT(*) FROM kv WHERE k LIKE 'durable-%'", [], |r| r.get(0))?)).await }
            })?;
            anyhow::ensure!(kept == n, "grouped {grouped}: {kept} of {n} kept once opened again");
            if grouped {
                let seq: i64 = Connection::open(db.as_path())?.query_row(&format!("SELECT seq FROM {}", group::STATE), [], |r| r.get(0))?;
                anyhow::ensure!(seq == n, "each write its number: {seq}");
            }
        }
        Ok(())
    }

    /// Goal 5, plan 01a1a59c2aae step 2 (group commit): a write is read after its answer. Each caller
    /// of a group reads its own write once answered, from a read connection of its own
    /// (`Store::read`), and its table's count ([`Changes`], what reads kept in memory go by) has
    /// moved by then.
    #[test]
    fn g5_s2_a_write_is_read_after_its_answer() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let stores = three(dir.path(), WIDE)?;
        crate::rt::block_on(async move {
            for (kind, s) in stores {
                let at = s.changes().of(&["kv"]);
                let calls: Vec<_> = (0..20)
                    .map(|i| {
                        let s = s.clone();
                        async move {
                            let k = format!("ryw-{i:02}");
                            s.kv_set(k.clone(), i.to_string()).await?;
                            anyhow::ensure!(s.changes().of(&["kv"]) != at, "{kind}: kv's count moved before {k} was answered");
                            let read = s.kv_get(k.clone()).await?;
                            anyhow::ensure!(read == Some(i.to_string()), "{kind}: {k} read as {read:?} after its answer");
                            anyhow::Ok(())
                        }
                    })
                    .collect();
                for r in queued(&s, calls).await? {
                    r?;
                }
            }
            anyhow::Ok(())
        })
    }

    /// Goal 5, plan 01a1a59c2aae step 2 (group commit): a group holds at most its calls and its time.
    /// Nine calls waiting, three a group at most, are three groups; with no time at all, nine, each
    /// call its own.
    #[test]
    fn g5_s2_a_group_holds_at_most_its_calls_and_its_time() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            for (bounds, groups) in [(Bounds { calls: 3, time: Duration::from_secs(60) }, 3), (Bounds { calls: 1024, time: Duration::ZERO }, 9)] {
                let s = Store::memory(bounds)?;
                let before = s.groups();
                let calls: Vec<_> = (0..9).map(|i| s.kv_set(format!("b{i}"), "x".into())).collect();
                for r in queued(&s, calls).await? {
                    r?;
                }
                anyhow::ensure!(s.groups() - before == groups, "{bounds:?}: {} groups, not {groups}", s.groups() - before);
            }
            anyhow::Ok(())
        })
    }

    /// Goal 5, plan 01a1a59c2aae step 2 (group commit): what runs alone (a read of a store in memory,
    /// `Store::now`) waits for the calls sent before it to be committed, and sees them; the calls
    /// after it are a group of their own.
    #[test]
    fn g5_s2_what_runs_alone_waits_for_the_calls_before_it() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let s = Store::memory(WIDE)?;
            let before = s.groups();
            let calls: Vec<futures::future::BoxFuture<'_, anyhow::Result<Option<String>>>> = vec![
                Box::pin(async { s.kv_set("first".into(), "1".into()).await.map(|()| None::<String>) }),
                Box::pin(s.kv_get("first".into())),
                Box::pin(async { s.kv_set("second".into(), "2".into()).await.map(|()| None::<String>) }),
            ];
            let out: Vec<Result<Option<String>, String>> = queued(&s, calls).await?.into_iter().map(|r| r.map_err(|e| format!("{e:#}"))).collect();
            anyhow::ensure!(matches!(out.as_slice(), [Ok(None), Ok(Some(v)), Ok(None)] if v == "1"), "{out:?}");
            anyhow::ensure!(s.groups() - before == 2, "the calls before and after it: {} groups", s.groups() - before);
            anyhow::Ok(())
        })
    }

    /// Goal 5, plan 01a1a59c2aae step 2 (audit writes batched by the group commit): audit rows written
    /// at once (docs/ci.md W19-R05: requests' rows, a socket's) are committed together, one group, in
    /// the order they came.
    #[test]
    fn g5_s2_audit_rows_written_at_once_are_one_commit() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let s = Store::memory(WIDE)?;
            let before = s.groups();
            let rows: Vec<_> = (0..16).map(|i| crate::audit::write(&s, crate::audit::Entry { principal: "user:ada".into(), action: format!("row-{i:02}"), result: "ok".into(), ..Default::default() })).collect();
            queued(&s, rows).await?;
            anyhow::ensure!(s.groups() - before == 1, "{} groups for 16 rows", s.groups() - before);
            let actions: Vec<String> = s.read(|c| Ok(c.prepare("SELECT action FROM audit2 ORDER BY id")?.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?)).await?;
            anyhow::ensure!(actions == (0..16).map(|i| format!("row-{i:02}")).collect::<Vec<_>>(), "in the order they came: {actions:?}");
            anyhow::Ok(())
        })
    }

    /// W21-R02 (a send's time is its turn at this writer): a call makes no temporary file. Each call runs in a
    /// savepoint of its own, and SQLite keeps the pages a savepoint changes, as they were, in a journal: built as it
    /// comes, 64 KiB of it in memory (15 pages), and past that in a temporary file it makes, writes page by page and
    /// removes at the commit (https://www.sqlite.org/tempfiles.html, 2.5), so a call that changed more pages made one
    /// (a feed batch's two custody records change 34 to 66). kiln's SQLite keeps the journal in memory
    /// (`.cargo/config.toml`). In a process of its own, SQLite's temporary files given a folder of their own
    /// (`SQLITE_TMPDIR`, read as SQLite starts), a call that rewrites 64 pages leaves that folder as it was. A
    /// temporary table grown past its cache, which SQLite does keep in a file, changes it: the folder shows a file
    /// made in it.
    #[cfg(unix)]
    #[test]
    fn w21_r02_a_call_makes_no_temporary_file() -> anyhow::Result<()> {
        const FOLDER: &str = "SQLITE_TMPDIR";
        const ALONE: &str = "KILN_TEST_STORE_JOURNAL";
        /// The pages the call rewrites: well past the 15 that SQLite, as it comes, keeps of a journal in memory.
        const ROWS: usize = 64;
        if std::env::var_os(ALONE).is_none() {
            let temp = tempfile::tempdir()?;
            let me = "store::tests::w21_r02_a_call_makes_no_temporary_file";
            let out = std::process::Command::new(std::env::current_exe()?).args(["--exact", me, "--nocapture", "--test-threads=1"]).env(ALONE, "1").env(FOLDER, temp.path()).output()?;
            let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            anyhow::ensure!(out.status.success() && said.contains("1 passed"), "in a process of its own:\n{said}");
            return Ok(());
        }
        let temp = std::path::PathBuf::from(std::env::var_os(FOLDER).ok_or_else(|| anyhow::anyhow!("no folder for SQLite's temporary files"))?);
        let dir = tempfile::tempdir()?;
        let (db, cluster) = (dir.path().join("kiln.db"), dir.path().join("cluster"));
        let s = Store::open_with(&db, Some(cluster.as_path()), Bounds::DEFAULT)?;
        // Its rows, each on a page of its own (a value of most of a page), kept by a call before.
        crate::rt::block_on({
            let s = s.clone();
            async move {
                s.call(|c| {
                    let tx = tx(c)?;
                    for i in 0..ROWS {
                        tx.execute("INSERT INTO kv (k, v) VALUES (?1, ?2)", params![format!("journal-{i:02}"), "a".repeat(3000)])?;
                    }
                    Ok(tx.commit()?)
                })
                .await
            }
        })?;
        // The folder stamped with a time of its own: whatever is made in it, or removed from it, moves its stamp to now.
        let stamped = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        let stamp = |folder: &Path| -> anyhow::Result<std::time::SystemTime> { Ok(std::fs::metadata(folder)?.modified()?) };
        std::fs::File::open(&temp)?.set_modified(stamped)?;
        anyhow::ensure!(stamp(&temp)? == stamped, "the folder keeps the stamp it's given");
        let rewritten = crate::rt::block_on({
            let s = s.clone();
            async move {
                s.call(|c| {
                    let tx = tx(c)?;
                    let n = tx.execute("UPDATE kv SET v = replace(v, 'a', 'b') WHERE k LIKE 'journal-%'", [])?;
                    tx.commit()?;
                    Ok(n)
                })
                .await
            }
        })?;
        anyhow::ensure!(rewritten == ROWS, "the call rewrote its {ROWS} rows: {rewritten}");
        anyhow::ensure!(stamp(&temp)? == stamped, "a call that rewrote {ROWS} pages made a temporary file: SQLite's folder for them changed");
        // What the folder shows when SQLite does make one.
        let other = Connection::open_in_memory()?;
        other.execute_batch("CREATE TEMP TABLE grown (v BLOB); INSERT INTO grown SELECT randomblob(4000) FROM (WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 2000) SELECT i FROM n);")?;
        anyhow::ensure!(stamp(&temp)? != stamped, "a temporary table of 8 MB left SQLite's folder as it was: the folder doesn't show its temporary files");
        Ok(())
    }

    /// Goal 5, plan 01a1a59c2aae step 2 (checkpoints off the writer): the writer's connection
    /// checkpoints nothing itself (`wal_autocheckpoint` 0); with the WAL said to be past its bound, the
    /// writer checkpoints once itself, between two groups, and the write after starts the WAL over (it
    /// writes at the WAL's start: the file doesn't grow); and past SQLite's mark of WAL pages, the
    /// checkpoints' own thread checkpoints.
    #[test]
    fn g5_s2_the_wal_is_checkpointed_off_the_writer() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let cluster = dir.path().join("cluster");
        for grouped in [false, true] {
            let db = dir.path().join(if grouped { "grouped.db" } else { "file.db" });
            let wal = dir.path().join(if grouped { "grouped.db-wal" } else { "file.db-wal" });
            let s = Store::open_with(&db, grouped.then_some(cluster.as_path()), Bounds::DEFAULT)?;
            let own: i64 = s.now(|c| Ok(c.query_row("PRAGMA wal_autocheckpoint", [], |r| r.get(0))?))?;
            anyhow::ensure!(own == 0, "grouped {grouped}: the writer's own checkpoints off: {own}");
            let ck = s.checkpointing().ok_or_else(|| anyhow::anyhow!("a file's store has its checkpoints' thread"))?;
            let set = |k: &'static str, v: String| {
                let s = s.clone();
                crate::rt::block_on(async move { s.kv_set(k.into(), v).await })
            };
            // Its thread never asked yet (a few pages written), the WAL said to be past its bound. A
            // caller is answered before its commit's checkpoint (which it doesn't wait for), and the
            // writer takes the next call once that's done: so with "over" answered, "bound"'s is.
            set("first", "x".into())?;
            ck.long.store(true, Ordering::Release);
            set("bound", "x".into())?;
            let before = std::fs::metadata(wal.as_path())?.len();
            set("over", "x".into())?;
            let after = std::fs::metadata(wal.as_path())?.len();
            anyhow::ensure!(ck.inline.load(Ordering::Relaxed) == 1 && !ck.long.load(Ordering::Acquire), "grouped {grouped}: the writer checkpointed once ({} times), the WAL no longer said to be long", ck.inline.load(Ordering::Relaxed));
            anyhow::ensure!(after == before, "grouped {grouped}: the WAL started over, its file {before} bytes then {after}");
            anyhow::ensure!(ck.ran.load(Ordering::Relaxed) == 0, "grouped {grouped}: its thread not asked yet");
            // Past the mark (1,000 pages): 64 KiB values, each on pages of its own.
            crate::rt::block_on({
                let s = s.clone();
                async move {
                    for i in 0..70 {
                        s.kv_set(format!("big-{i:02}"), "v".repeat(64 << 10)).await?;
                    }
                    anyhow::Ok(())
                }
            })?;
            let deadline = Instant::now() + Duration::from_secs(30);
            while ck.ran.load(Ordering::Relaxed) == 0 {
                anyhow::ensure!(Instant::now() < deadline, "grouped {grouped}: no checkpoint ran on its thread");
                std::thread::sleep(Duration::from_millis(10));
            }
            anyhow::ensure!(ck.inline.load(Ordering::Relaxed) == 1, "grouped {grouped}: the writer checkpointed only past the bound");
        }
        Ok(())
    }

    #[test]
    fn a_repository_that_moves_adopts_its_new_remote() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let s = Store::in_memory()?;
            let at = |url: &str| Repo {
                id: crate::util::new_id(),
                name: "hyper-light/kiln".into(),
                clone_url: url.into(),
                branches: vec![],
                poll_seconds: 60,
                enabled: true,
                created_at: 0,
                last_polled_at: None,
                last_error: None,
                mode: "upstream".into(),
                default_branch: None,
                mirror: None,
            };
            let repo = s.upsert_repo(at("http://kiln-git/kiln.git")).await?;
            s.set_ref(repo.id.clone(), "refs/heads/main".into(), "a1".into()).await?;
            // Re-read from the same remote (every discovery does): what it saw stays.
            let same = s.upsert_repo(at("http://kiln-git/kiln.git")).await?;
            anyhow::ensure!(same.id == repo.id && s.refs(repo.id.clone()).await?.len() == 1, "refs lost on a plain re-read");
            // Moved to GitHub: same repository, nothing seen yet there (its next poll adopts it).
            let moved = s.upsert_repo(at("https://github.com/hyper-light/kiln.git")).await?;
            anyhow::ensure!(moved.id == repo.id, "a moved repository keeps its id (and its runs)");
            anyhow::ensure!(s.refs(repo.id.clone()).await?.is_empty(), "refs from the old remote survived the move");
            anyhow::Ok(())
        })
    }

    /// The runners a server counts as connected just before it started, so a deploy can check
    /// they came back: still marked connected, or gone in the last minutes; not a job's pod.
    #[test]
    fn runners_connected_before_a_start() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let s = Store::in_memory()?;
            let now = crate::util::now_unix();
            let runner = |name: &str, connected: bool, last_seen: i64, ephemeral: bool| AgentRow {
                name: name.into(),
                labels: vec![],
                slots: 1,
                hostname: name.into(),
                os: "linux".into(),
                arch: "x86_64".into(),
                version: "1".into(),
                ephemeral,
                connected,
                last_seen,
                enrolled_at: 0,
            };
            s.upsert_agent(runner("killed-with-its-server", true, now - 86_400, false)).await?;
            s.upsert_agent(runner("gone-at-its-shutdown", false, now - 30, false)).await?;
            s.upsert_agent(runner("asleep-for-hours", false, now - 7_200, false)).await?;
            s.upsert_agent(runner("a-jobs-pod", false, now - 30, true)).await?;
            anyhow::ensure!(s.runners_before(900).await? == 2);
            // By name, for the attaches that wait for them as the server starts (`crate::harness::returning`).
            let mut named = s.runners_named_before(900).await?;
            named.sort();
            anyhow::ensure!(named == ["gone-at-its-shutdown", "killed-with-its-server"], "{named:?}");
            s.recover().await?;
            anyhow::ensure!(s.runners_before(900).await? == 1, "recovering marks them all gone; read it first");
            anyhow::Ok(())
        })
    }

    /// The machine each runner's name belongs to, as its runner said (W13-R01's `machine_id`): kept
    /// across its reconnects, changed when it says another, gone with the name.
    #[test]
    fn w13_r01_a_runners_machine_is_kept_with_its_name() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let s = Store::in_memory()?;
            let runner = |name: &str| AgentRow {
                name: name.into(),
                labels: vec![],
                slots: 1,
                hostname: "Adas-MacBook-Pro.local".into(),
                os: "macos".into(),
                arch: "aarch64".into(),
                version: "1".into(),
                ephemeral: false,
                connected: true,
                last_seen: 0,
                enrolled_at: 0,
            };
            s.upsert_agent(runner("mbp")).await?;
            s.upsert_agent(runner("old")).await?;
            anyhow::ensure!(s.agent_machines().await?.is_empty(), "no runner said its machine yet");
            s.set_agent_machine("mbp".into(), "aaaa".into()).await?;
            s.set_agent_machine("nobody".into(), "bbbb".into()).await?;
            // Connecting again doesn't forget it.
            s.upsert_agent(runner("mbp")).await?;
            let m = s.agent_machines().await?;
            anyhow::ensure!(m.len() == 1 && m.get("mbp").map(String::as_str) == Some("aaaa"), "{m:?}");
            s.set_agent_machine("mbp".into(), "cccc".into()).await?;
            anyhow::ensure!(s.agent_machines().await?.get("mbp").map(String::as_str) == Some("cccc"));
            s.delete_agent("mbp".into()).await?;
            anyhow::ensure!(s.agent_machines().await?.is_empty(), "forgotten with its name");
            anyhow::Ok(())
        })
    }

    /// A runner kiln knows by its machine id has a label, the name people see (docs/machines.md):
    /// kept from its approval, before it connects, across its connecting, until it's renamed.
    #[test]
    fn a_runner_known_by_its_machine_id_is_shown_by_its_label() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let s = Store::in_memory()?;
            let id = "5f2a9c3e0b1d4e6f8a7c9b0d1e2f3a4b".to_owned();
            // Approved: a row of its own, before its runner connects.
            s.set_agent_label(id.clone(), "adas-macbook-pro-3.local".into(), "Adas-MacBook-Pro-3.local".into()).await?;
            anyhow::ensure!(s.agents().await?.iter().any(|a| a.name == id && !a.connected), "listed before it connects");
            anyhow::ensure!(s.agent_label(id.clone()).await?.as_deref() == Some("adas-macbook-pro-3.local"));
            // Its runner connects: what it says fills the row, its label stays.
            let row = AgentRow {
                name: id.clone(),
                labels: vec!["macos".into()],
                slots: 3,
                hostname: "Adas-MacBook-Pro-3.local".into(),
                os: "macos".into(),
                arch: "aarch64".into(),
                version: "1".into(),
                ephemeral: false,
                connected: true,
                last_seen: 1,
                enrolled_at: 1,
            };
            s.upsert_agent(row).await?;
            anyhow::ensure!(s.agent_label(id.clone()).await?.as_deref() == Some("adas-macbook-pro-3.local"), "connecting keeps its label");
            anyhow::ensure!(s.agents().await?.iter().any(|a| a.name == id && a.os == "macos" && a.slots == 3));
            // Renamed.
            s.set_agent_label(id.clone(), "studio-desk".into(), String::new()).await?;
            let labels = s.agent_labels().await?;
            anyhow::ensure!(labels.len() == 1 && labels.get(&id).map(String::as_str) == Some("studio-desk"), "{labels:?}");
            // A runner known by its name has none.
            anyhow::ensure!(s.agent_label("old-box".into()).await?.is_none());
            s.delete_agent(id.clone()).await?;
            anyhow::ensure!(s.agent_labels().await?.is_empty(), "forgotten with it");
            anyhow::Ok(())
        })
    }

    /// docs/machines.md: a runner known by its name moves to its machine id, its rows with it, and
    /// its name becomes its label; another runner's stay where they are.
    #[test]
    fn a_runner_moves_to_its_machine_id_with_its_rows() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let s = Store::in_memory()?;
            let row = |name: &str| AgentRow {
                name: name.into(),
                labels: vec![],
                slots: 2,
                hostname: "Adas-MacBook-Pro.local".into(),
                os: "macos".into(),
                arch: "aarch64".into(),
                version: "1".into(),
                ephemeral: false,
                connected: false,
                last_seen: 5,
                enrolled_at: 1,
            };
            s.upsert_agent(row("adas-macbook-pro.local")).await?;
            s.upsert_agent(row("box")).await?;
            s.call(|c| {
                c.execute_batch(
                    "INSERT INTO ci_runner_time (bucket, runner, connected) VALUES (1, 'adas-macbook-pro.local', 1.0), (1, 'box', 1.0);
                     INSERT INTO ci_preview_removals (runner, kind, repo, environment, created_at) VALUES ('adas-macbook-pro.local', 'container', 'acme/app', 'pr-1', 1);
                     INSERT INTO work_reap_policies (scope, target, policy, updated_at, updated_by) VALUES ('runner', 'adas-macbook-pro.local', '{}', 1, 'ada');
                     INSERT INTO grants (principal, what, scope, created_at, created_by) VALUES ('user:1', 'viewer', 'runner:adas-macbook-pro.local', 1, 'ada');
                     INSERT INTO enrollments (machine, enrolled_by, at) VALUES ('adas-macbook-pro.local', 'ada', 1);
                     INSERT INTO kv (k, v) VALUES ('front_door/adas-macbook-pro.local', '{}'), ('front_door/box', '{}');",
                )?;
                Ok(())
            })
            .await?;
            let id = "5f2a9c3e0b1d4e6f8a7c9b0d1e2f3a4b";
            s.move_runner("adas-macbook-pro.local".into(), id.into(), "adas-macbook-pro.local".into(), String::new(), vec!["front_door/"]).await?;
            let agents = s.agents().await?;
            anyhow::ensure!(agents.iter().any(|a| a.name == id && a.slots == 2 && a.last_seen == 5), "its row moved whole: {agents:?}");
            anyhow::ensure!(!agents.iter().any(|a| a.name == "adas-macbook-pro.local") && agents.iter().any(|a| a.name == "box"));
            anyhow::ensure!(s.agent_label(id.into()).await?.as_deref() == Some("adas-macbook-pro.local"), "its name is its label");
            anyhow::ensure!(s.agent_machines().await?.get(id).map(String::as_str) == Some(id));
            let count = |sql: String| s.call(move |c| Ok(c.query_row(&sql, [], |r| r.get::<_, i64>(0))?));
            for table in ["ci_runner_time WHERE runner", "ci_preview_removals WHERE runner", "work_reap_policies WHERE scope = 'runner' AND target"] {
                anyhow::ensure!(count(format!("SELECT COUNT(*) FROM {table} = '{id}'")).await? == 1, "{table}: moved");
                anyhow::ensure!(count(format!("SELECT COUNT(*) FROM {table} = 'adas-macbook-pro.local'")).await? == 0, "{table}: none left");
            }
            anyhow::ensure!(count(format!("SELECT COUNT(*) FROM grants WHERE scope = 'runner:{id}'")).await? == 1);
            // Who enrolled it (W27-R01) goes with it.
            anyhow::ensure!(count(format!("SELECT COUNT(*) FROM enrollments WHERE machine = '{id}' AND enrolled_by = 'ada'")).await? == 1);
            anyhow::ensure!(count("SELECT COUNT(*) FROM enrollments WHERE machine = 'adas-macbook-pro.local'".to_owned()).await? == 0);
            anyhow::ensure!(count("SELECT COUNT(*) FROM ci_runner_time WHERE runner = 'box'".into()).await? == 1, "another runner's stay");
            anyhow::ensure!(s.kv_get(format!("front_door/{id}")).await?.is_some() && s.kv_get("front_door/adas-macbook-pro.local".into()).await?.is_none());
            // Moved again (its runner asked twice): nothing more to move, and its label stays its own.
            s.set_agent_label(id.into(), "studio".into(), String::new()).await?;
            s.move_runner("adas-macbook-pro.local".into(), id.into(), "adas-macbook-pro.local".into(), String::new(), vec!["front_door/"]).await?;
            anyhow::ensure!(s.agent_label(id.into()).await?.as_deref() == Some("studio"));
            anyhow::Ok(())
        })
    }

    /// docs/machines.md, "Duplicates fold into the machine's id": a second record of a machine
    /// moves into the id it already has a row under, and the two merge: the id's row, label,
    /// settings and enrollment stay; the insights both kept for one hour add up; a grant both had
    /// is kept once; the rest of the duplicate's moves; its row is gone.
    #[test]
    fn machines_a_second_record_merges_into_the_id_it_folds_into() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let s = Store::in_memory()?;
            let id = "5f2a9c3e0b1d4e6f8a7c9b0d1e2f3a4b";
            let row = |name: &str, slots: u32| AgentRow {
                name: name.into(),
                labels: vec![],
                slots,
                hostname: "fedora.attlocal.net".into(),
                os: "linux".into(),
                arch: "x86_64".into(),
                version: "1".into(),
                ephemeral: false,
                connected: false,
                last_seen: 5,
                enrolled_at: 1,
            };
            s.upsert_agent(row(id, 32)).await?;
            s.set_agent_label(id.into(), "kiln-a094a12d.attlocal.net".into(), String::new()).await?;
            s.upsert_agent(row("fedora.attlocal.net", 4)).await?;
            let rollup = |count: u64| serde_json::to_string(&kiln_ci::insights::Rollup { count, success: count, ..Default::default() });
            let (two, three, five) = (rollup(2)?, rollup(3)?, rollup(5)?);
            s.call(move |c| {
                c.execute_batch(&format!(
                    "INSERT INTO ci_runner_time (bucket, runner, connected, slot_seconds, busy_seconds) VALUES (1, 'fedora.attlocal.net', 10, 40, 4), (1, '{id}', 20, 640, 8), (2, 'fedora.attlocal.net', 7, 28, 0);
                     INSERT INTO ci_rollups (grain, bucket, repo_id, workflow, job, step, executor, runner, data) VALUES
                       ('hour', 1, 'r', 'ci', 'build', '', 'baremetal', 'fedora.attlocal.net', '{two}'),
                       ('hour', 1, 'r', 'ci', 'build', '', 'baremetal', '{id}', '{three}'),
                       ('hour', 2, 'r', 'ci', 'build', '', 'baremetal', 'fedora.attlocal.net', '{five}');
                     INSERT INTO grants (principal, what, scope, created_at, created_by) VALUES
                       ('user:1', 'viewer', 'runner:fedora.attlocal.net', 1, 'ada'), ('user:1', 'viewer', 'runner:{id}', 1, 'ada'),
                       ('user:2', 'viewer', 'runner:fedora.attlocal.net', 1, 'ada');
                     INSERT INTO enrollments (machine, enrolled_by, at) VALUES ('fedora.attlocal.net', 'bob', 1), ('{id}', 'ada', 1);
                     INSERT INTO kv (k, v) VALUES ('front_door/fedora.attlocal.net', 'theirs'), ('front_door/{id}', 'ours'), ('agent_limit/fedora.attlocal.net', '2');"
                ))?;
                Ok(())
            })
            .await?;
            s.move_runner("fedora.attlocal.net".into(), id.into(), "fedora.attlocal.net".into(), String::new(), vec!["front_door/", "agent_limit/"]).await?;
            let agents = s.agents().await?;
            anyhow::ensure!(agents.len() == 1 && agents.iter().any(|a| a.name == id && a.slots == 32), "the id's row stays, the duplicate's is gone: {agents:?}");
            anyhow::ensure!(s.agent_label(id.into()).await?.as_deref() == Some("kiln-a094a12d.attlocal.net"), "the id's label stays");
            let read = |sql: String| s.call(move |c| Ok(c.query_row(&sql, [], |r| r.get::<_, String>(0))?));
            let count = |sql: String| s.call(move |c| Ok(c.query_row(&sql, [], |r| r.get::<_, i64>(0))?));
            // The hour both had adds up; the hour only the duplicate had moves.
            anyhow::ensure!(read(format!("SELECT connected || ',' || slot_seconds || ',' || busy_seconds FROM ci_runner_time WHERE runner = '{id}' AND bucket = 1")).await? == "30.0,680.0,12.0");
            anyhow::ensure!(count(format!("SELECT COUNT(*) FROM ci_runner_time WHERE runner = '{id}' AND bucket = 2")).await? == 1);
            let merged: kiln_ci::insights::Rollup = serde_json::from_str(&read(format!("SELECT data FROM ci_rollups WHERE runner = '{id}' AND bucket = 1")).await?)?;
            anyhow::ensure!(merged.count == 5 && merged.success == 5, "rolled up as one: {merged:?}");
            anyhow::ensure!(count(format!("SELECT COUNT(*) FROM ci_rollups WHERE runner = '{id}'")).await? == 2);
            for table in ["ci_runner_time", "ci_rollups"] {
                anyhow::ensure!(count(format!("SELECT COUNT(*) FROM {table} WHERE runner = 'fedora.attlocal.net'")).await? == 0, "{table}: none left");
            }
            // A grant both had is kept once; one only the duplicate had moves.
            anyhow::ensure!(count(format!("SELECT COUNT(*) FROM grants WHERE scope = 'runner:{id}' AND principal = 'user:1'")).await? == 1);
            anyhow::ensure!(count(format!("SELECT COUNT(*) FROM grants WHERE scope = 'runner:{id}' AND principal = 'user:2'")).await? == 1);
            anyhow::ensure!(count("SELECT COUNT(*) FROM grants WHERE scope = 'runner:fedora.attlocal.net'".into()).await? == 0);
            // The id's settings and enrollment win; what only the duplicate had set moves.
            anyhow::ensure!(read(format!("SELECT enrolled_by FROM enrollments WHERE machine = '{id}'")).await? == "ada");
            anyhow::ensure!(s.kv_get(format!("front_door/{id}")).await?.as_deref() == Some("ours"));
            anyhow::ensure!(s.kv_get(format!("agent_limit/{id}")).await?.as_deref() == Some("2"));
            anyhow::ensure!(s.kv_prefix("front_door/fedora".into()).await?.is_empty() && s.kv_get("agent_limit/fedora.attlocal.net".into()).await?.is_none());
            anyhow::Ok(())
        })
    }

    /// docs/machines.md, "Finished job pods are forgotten": a job pod's record goes once it's not
    /// connected and its jobs have ended; one whose job still runs, one connected, one the hub
    /// keeps (inside its grace) and a machine's record stay. The pod's finished job keeps its name.
    #[test]
    fn machines_a_finished_job_pods_record_is_forgotten() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let s = Store::in_memory()?;
            let row = |name: &str, ephemeral: bool, connected: bool| AgentRow {
                name: name.into(),
                labels: vec![],
                slots: 1,
                hostname: name.into(),
                os: "linux".into(),
                arch: "x86_64".into(),
                version: "1".into(),
                ephemeral,
                connected,
                last_seen: 5,
                enrolled_at: 1,
            };
            for (name, ephemeral, connected) in [("kiln-done-1", true, false), ("kiln-busy-1", true, false), ("kiln-live-1", true, true), ("kiln-grace-1", true, false), ("box", false, false)] {
                s.upsert_agent(row(name, ephemeral, connected)).await?;
            }
            // The jobs' run and its repository with them: a call runs inside its group's transaction,
            // where `PRAGMA foreign_keys` changes nothing (goal 5, plan 01a1a59c2aae).
            s.call(|c| {
                c.execute_batch(
                    "INSERT INTO repos (id, name, clone_url, created_at) VALUES ('repo', 'acme/app', 'https://example.invalid/acme/app.git', 0);
                     INSERT INTO runs (id, repo_id, number, pipeline, event, branch, sha, status, created_at) VALUES ('r', 'repo', 1, 'ci', 'push', 'main', 'abc', 'running', 0);
                     INSERT INTO jobs (id, run_id, key, display, status, labels, needs, spec, agent) VALUES
                       ('j1', 'r', 'build', 'build', 'succeeded', '[]', '[]', '{}', 'kiln-done-1'),
                       ('j2', 'r', 'test', 'test', 'running', '[]', '[]', '{}', 'kiln-busy-1');",
                )?;
                Ok(())
            })
            .await?;
            let gone = s.forget_finished_pods(vec!["kiln-grace-1".into()]).await?;
            anyhow::ensure!(gone == ["kiln-done-1"], "{gone:?}");
            let left: Vec<String> = s.agents().await?.into_iter().map(|a| a.name).collect();
            for name in ["kiln-busy-1", "kiln-live-1", "kiln-grace-1", "box"] {
                anyhow::ensure!(left.iter().any(|n| n == name), "{name} stays: {left:?}");
            }
            let agent = s.call(|c| Ok(c.query_row("SELECT agent FROM jobs WHERE id = 'j1'", [], |r| r.get::<_, String>(0))?)).await?;
            anyhow::ensure!(agent == "kiln-done-1", "its job's history keeps its name");
            anyhow::ensure!(s.forget_finished_pods(Vec::new()).await? == ["kiln-grace-1"], "once the hub keeps it no more");
            anyhow::Ok(())
        })
    }

    #[test]
    fn key_values_are_kept_and_listed_by_prefix() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let s = Store::in_memory()?;
            assert_eq!(s.kv_get("front_door/box".into()).await?, None);
            s.kv_set("front_door/box".into(), "{}".into()).await?;
            s.kv_set("front_door/box".into(), r#"{"domain":"kiln.home"}"#.into()).await?;
            s.kv_set("front_door/a_b".into(), "1".into()).await?;
            s.kv_set("front_doorX".into(), "no".into()).await?;
            assert_eq!(s.kv_get("front_door/box".into()).await?.as_deref(), Some(r#"{"domain":"kiln.home"}"#));
            let all = s.kv_prefix("front_door/".into()).await?;
            assert_eq!(all.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), ["front_door/a_b", "front_door/box"]);
            // `_` and `%` in a prefix are plain characters.
            assert_eq!(s.kv_prefix("front_door/a_".into()).await?.len(), 1);
            assert!(s.kv_prefix("front_door/a%".into()).await?.is_empty());
            // At the range's edges: the prefix itself, one past it by the greatest character, the next
            // prefix, the last before the surrogates, a prefix ending in the greatest character, one of it
            // alone, and an empty prefix (every key).
            for k in ["front_door", "front_door/\u{10FFFF}", "front_door0", "front_doo\u{D7FF}/", "\u{10FFFF}z"] {
                s.kv_set(k.into(), "x".into()).await?;
            }
            assert_eq!(s.kv_prefix("front_door/".into()).await?.len(), 3);
            assert_eq!(s.kv_prefix("front_door".into()).await?.len(), 6, "front_doorX too");
            assert_eq!(s.kv_prefix("front_doo\u{D7FF}".into()).await?.len(), 1);
            assert_eq!(s.kv_prefix("front_door/\u{10FFFF}".into()).await?.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), ["front_door/\u{10FFFF}"]);
            assert_eq!(s.kv_prefix("\u{10FFFF}".into()).await?.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), ["\u{10FFFF}z"]);
            let every: i64 = s.read(|c| Ok(c.query_row("SELECT COUNT(*) FROM kv", [], |r| r.get(0))?)).await?;
            assert_eq!(i64::try_from(s.kv_prefix(String::new()).await?.len())?, every);
            assert_eq!((prefix_end("ab"), prefix_end("a\u{D7FF}"), prefix_end("a\u{10FFFF}"), prefix_end("")), (Some("ac".into()), Some("a\u{E000}".into()), Some("b".into()), None));
            let plan: Vec<String> = s.read(|c| Ok(c.prepare("EXPLAIN QUERY PLAN SELECT k, v FROM kv WHERE k >= ?1 AND k < ?2 ORDER BY k")?.query_map(["a", "b"], |r| r.get(3))?.collect::<Result<_, _>>()?)).await?;
            assert!(plan.iter().any(|p| p.contains("SEARCH kv")), "{plan:?}");
            for k in ["front_door", "front_door/\u{10FFFF}", "front_door0", "front_doo\u{D7FF}/", "\u{10FFFF}z"] {
                s.kv_delete(k.into()).await?;
            }
            s.kv_delete("front_door/box".into()).await?;
            assert_eq!(s.kv_get("front_door/box".into()).await?, None);
            anyhow::Ok(())
        })
    }

    #[test]
    fn run_lifecycle() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
        let s = Store::in_memory()?;
        let repo = s
            .upsert_repo(Repo {
                id: "r1".into(),
                name: "hyper-light/x".into(),
                clone_url: "https://example/x".into(),
                branches: vec![],
                poll_seconds: 60,
                enabled: true,
                created_at: 0,
                last_polled_at: None,
                last_error: None,
                mode: "upstream".into(),
                default_branch: None,
                mirror: None,
            })
            .await?;
        let p = pipeline::parse(
            "name: ci\njobs:\n  a: {steps: [{run: x}]}\n  b: {needs: [a], steps: [{run: y}]}\n  c: {needs: [b], steps: [{run: z}]}\n",
        )?;
        let planned = pipeline::plan(&p, &pipeline::Context::default())?;
        let run = s
            .create_run(
                Run {
                    id: "run1".into(),
                    repo_id: repo.id.clone(),
                    repo_name: repo.name.clone(),
                    number: 0,
                    pipeline: "ci".into(),
                    event: "push".into(),
                    branch: "main".into(),
                    sha: "abc".into(),
                    message: String::new(),
                    author: String::new(),
                    status: Status::Queued,
                    created_at: 0,
                    started_at: None,
                    finished_at: None,
                    error: None,
                    concurrency_group: None,
                },
                planned,
            )
            .await?;
        assert_eq!(run.number, 1);
        let q = s.scheduling(10).await?.queued;
        assert_eq!(q.len(), 1);
        let a = q.first().map(|j| j.id.clone()).unwrap_or_default();
        assert!(s.claim_job(a.clone(), "ag".into(), "baremetal".into()).await?);
        assert!(!s.claim_job(a.clone(), "ag2".into(), "baremetal".into()).await?);
        // A declined job goes back to the queue without spending an attempt.
        s.unclaim_job(a.clone(), "declined".into()).await?;
        let back = s.job(a.clone()).await?.ok_or_else(|| anyhow::anyhow!("job vanished"))?;
        assert_eq!((back.status, back.attempt), (Status::Queued, 0));
        // Running jobs survive a server restart untouched, awaiting reclamation by their agent.
        assert!(s.claim_job(a.clone(), "ag".into(), "baremetal".into()).await?);
        assert_eq!(s.recover().await?, 1);
        assert_eq!(s.job(a.clone()).await?.map(|j| j.status), Some(Status::Running));
        let (_, settled) = s.finish_job(a, Status::Failed, Some(1), None, None, None).await?;
        assert_eq!(settled, Some(Status::Failed));
        let jobs = s.jobs("run1".into(), false).await?;
        assert!(jobs.iter().filter(|j| j.key != "a").all(|j| j.status == Status::Skipped));
        // retry only failed: a goes back to queued, b/c pending again.
        s.retry_run("run1".into(), true).await?;
        assert_eq!(s.scheduling(10).await?.queued.len(), 1);
        Ok(())
    })
    }

    /// W05-R28: a v1 job retried in place: its next attempt queued with its placement, the jobs
    /// that need it back to wait for it, its finished run going again; refused for a job yet to
    /// finish, a skipped one, and one a running job needs.
    #[test]
    fn w05_r28_a_job_retried_in_place() -> anyhow::Result<()> {
        use kiln_ci::sched::Placement;
        crate::rt::block_on(async move {
            let s = Store::in_memory()?;
            let repo = s
                .upsert_repo(Repo { id: "r1".into(), name: "acme/x".into(), clone_url: "https://example/x".into(), branches: vec![], poll_seconds: 60, enabled: true, created_at: 0, last_polled_at: None, last_error: None, mode: "upstream".into(), default_branch: None, mirror: None })
                .await?;
            let p = pipeline::parse("name: ci\njobs:\n  a: {steps: [{run: x}]}\n  b: {needs: [a], steps: [{run: y}]}\n  c: {steps: [{run: z}]}\n")?;
            let planned = pipeline::plan(&p, &pipeline::Context::default())?;
            let run = Run {
                id: "run1".into(),
                repo_id: repo.id.clone(),
                repo_name: repo.name.clone(),
                number: 0,
                pipeline: "ci".into(),
                event: "push".into(),
                branch: "main".into(),
                sha: "abc".into(),
                message: String::new(),
                author: String::new(),
                status: Status::Queued,
                created_at: 0,
                started_at: None,
                finished_at: None,
                error: None,
                concurrency_group: None,
            };
            s.create_run(run, planned).await?;
            let jobs = s.jobs("run1".into(), false).await?;
            let id = |k: &str| jobs.iter().find(|j| j.key == k).map(|j| j.id.clone()).unwrap_or_default();
            let (a, b, c) = (id("a"), id("b"), id("c"));
            let job = |j: &str| {
                let (s, j) = (s.clone(), j.to_owned());
                async move { s.job(j).await?.ok_or_else(|| anyhow::anyhow!("no job")) }
            };
            let refused = |r: JobRetry, says: &str| matches!(r, JobRetry::Refused(why) if why.contains(says));
            // a fails on ag1 (b is skipped with it) while c runs.
            assert!(s.claim_job(a.clone(), "ag1".into(), "baremetal".into()).await?);
            s.finish_job(a.clone(), Status::Failed, Some(1), None, None, None).await?;
            assert!(s.claim_job(c.clone(), "ag2".into(), "baremetal".into()).await?);
            assert!(refused(s.retry_job(b.clone(), None).await?, "skipped"));
            assert!(refused(s.retry_job(c.clone(), None).await?, "hasn't finished"));
            assert_eq!(s.retry_job("nope".into(), None).await?, JobRetry::NoSuchJob);
            // Anywhere but ag1: queued at once, b back to wait for it, the run still running c.
            let elsewhere = Placement { runner: None, avoid: Some("ag1".into()) };
            assert_eq!(s.retry_job(a.clone(), Some(elsewhere.clone())).await?, JobRetry::Again { run: "run1".into(), attempt: 1, waiting: vec![b.clone()] });
            let (ja, jb) = (job(&a).await?, job(&b).await?);
            assert_eq!((ja.status, ja.attempt, ja.agent.as_deref(), ja.placement.as_ref()), (Status::Queued, 1, None, Some(&elsewhere)));
            assert!(ja.steps.iter().all(|st| st.status == Status::Pending), "{:?}", ja.steps);
            assert_eq!((jb.status, jb.attempt, jb.error.as_deref()), (Status::Pending, 1, None));
            assert_eq!(s.run("run1".into()).await?.map(|r| r.status), Some(Status::Running));
            // It passes on ag2 and b is queued; retried on ag3 before b starts, b waits again.
            s.finish_job(c.clone(), Status::Succeeded, Some(0), None, None, None).await?;
            assert!(s.claim_job(a.clone(), "ag2".into(), "baremetal".into()).await?);
            s.finish_job(a.clone(), Status::Succeeded, Some(0), None, None, None).await?;
            assert_eq!(job(&b).await?.status, Status::Queued);
            let on = Placement { runner: Some("ag3".into()), avoid: None };
            assert_eq!(s.retry_job(a.clone(), Some(on.clone())).await?, JobRetry::Again { run: "run1".into(), attempt: 2, waiting: vec![b.clone()] });
            assert_eq!((job(&a).await?.placement, job(&b).await?.status), (Some(on), Status::Pending));
            // While b runs, a can't run again under it.
            assert!(s.claim_job(a.clone(), "ag3".into(), "baremetal".into()).await?);
            s.finish_job(a.clone(), Status::Succeeded, Some(0), None, None, None).await?;
            assert!(s.claim_job(b.clone(), "ag3".into(), "baremetal".into()).await?);
            assert!(refused(s.retry_job(a.clone(), None).await?, "`b` needs `a` and is running"));
            // The run finished, c retried: the run goes on again, c on any runner.
            let (_, settled) = s.finish_job(b.clone(), Status::Succeeded, Some(0), None, None, None).await?;
            assert_eq!(settled, Some(Status::Succeeded));
            assert_eq!(s.retry_job(c.clone(), None).await?, JobRetry::Again { run: "run1".into(), attempt: 1, waiting: vec![] });
            let jc = job(&c).await?;
            assert_eq!((jc.status, jc.placement), (Status::Queued, None));
            assert_eq!(s.run("run1".into()).await?.map(|r| (r.status, r.finished_at)), Some((Status::Queued, None)));
            Ok(())
        })
    }

    /// A v1 run with `yaml`'s jobs, on a store of its own: the store, and each job's id by key.
    async fn w26_r21_run(yaml: &str) -> anyhow::Result<(Store, std::collections::HashMap<String, String>)> {
        let s = Store::in_memory()?;
        let repo = s
            .upsert_repo(Repo { id: "r1".into(), name: "acme/x".into(), clone_url: "https://example/x".into(), branches: vec![], poll_seconds: 60, enabled: true, created_at: 0, last_polled_at: None, last_error: None, mode: "upstream".into(), default_branch: None, mirror: None })
            .await?;
        let p = pipeline::parse(yaml)?;
        let planned = pipeline::plan(&p, &pipeline::Context::default())?;
        let run = Run {
            id: "run1".into(),
            repo_id: repo.id.clone(),
            repo_name: repo.name.clone(),
            number: 0,
            pipeline: "ci".into(),
            event: "push".into(),
            branch: "main".into(),
            sha: "abc".into(),
            message: String::new(),
            author: String::new(),
            status: Status::Queued,
            created_at: 0,
            started_at: None,
            finished_at: None,
            error: None,
            concurrency_group: None,
        };
        s.create_run(run, planned).await?;
        let ids = s.jobs("run1".into(), false).await?.into_iter().map(|j| (j.key, j.id)).collect();
        Ok((s, ids))
    }

    /// W26-R21: some of a v1 run's jobs run again together, a passed one too: each on its next
    /// attempt with the jobs that need it back to wait; one the set names that another named
    /// one's retry already sent back is again with it, not refused; an unknown one is refused.
    #[test]
    fn w26_r21_a_set_of_jobs_retried_together() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let (s, ids) = w26_r21_run("name: ci\njobs:\n  a: {steps: [{run: x}]}\n  b: {needs: [a], steps: [{run: y}]}\n  c: {steps: [{run: z}]}\n  d: {needs: [c], steps: [{run: w}]}\n").await?;
            let id = |k: &str| ids.get(k).cloned().unwrap_or_default();
            let (a, b, c, d) = (id("a"), id("b"), id("c"), id("d"));
            // a fails (b is skipped with it); c and then d pass: the run fails.
            assert!(s.claim_job(a.clone(), "ag1".into(), "baremetal".into()).await?);
            s.finish_job(a.clone(), Status::Failed, Some(1), None, None, None).await?;
            assert!(s.claim_job(c.clone(), "ag1".into(), "baremetal".into()).await?);
            s.finish_job(c.clone(), Status::Succeeded, Some(0), None, None, None).await?;
            assert!(s.claim_job(d.clone(), "ag1".into(), "baremetal".into()).await?);
            let (_, settled) = s.finish_job(d.clone(), Status::Succeeded, Some(0), None, None, None).await?;
            assert_eq!(settled, Some(Status::Failed));
            // b, the failed a, the passed c and one that isn't the run's, together.
            let out: std::collections::HashMap<String, JobRetry> = s.retry_jobs("run1".into(), vec![b.clone(), a.clone(), c.clone(), "nope".into()]).await?.into_iter().collect();
            assert_eq!(out.get(&a), Some(&JobRetry::Again { run: "run1".into(), attempt: 1, waiting: vec![b.clone()] }));
            assert_eq!(out.get(&c), Some(&JobRetry::Again { run: "run1".into(), attempt: 1, waiting: vec![d.clone()] }));
            assert_eq!(out.get(&b), Some(&JobRetry::Again { run: "run1".into(), attempt: 1, waiting: vec![] }), "b was sent back by a's retry");
            assert_eq!(out.get("nope"), Some(&JobRetry::NoSuchJob));
            let status = |j: &str| {
                let (s, j) = (s.clone(), j.to_owned());
                async move { s.job(j).await?.map(|j| (j.status, j.attempt)).ok_or_else(|| anyhow::anyhow!("no job")) }
            };
            assert_eq!(status(&a).await?, (Status::Queued, 1));
            assert_eq!(status(&c).await?, (Status::Queued, 1));
            assert_eq!(status(&b).await?, (Status::Pending, 1));
            assert_eq!(status(&d).await?, (Status::Pending, 1));
            assert_eq!(s.run("run1".into()).await?.map(|r| (r.status, r.finished_at)), Some((Status::Queued, None)));
            // Nothing the set names can run again: nothing changes.
            assert!(matches!(s.retry_jobs("run1".into(), vec![a.clone()]).await?.as_slice(), [(_, JobRetry::Refused(why))] if why.contains("hasn't finished")));
            Ok(())
        })
    }

    /// W26-R21: some of a v1 run's jobs stopped, the run going on: a running one and a queued one
    /// cancelled (the running one's runner to be told), the jobs that need them skipped with
    /// "dependency cancelled", a finished one refused saying how it ended, the others going on.
    #[test]
    fn w26_r21_a_set_of_jobs_cancelled_the_run_going_on() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let (s, ids) = w26_r21_run("name: ci\njobs:\n  a: {steps: [{run: x}]}\n  b: {needs: [a], steps: [{run: y}]}\n  c: {steps: [{run: z}]}\n  d: {needs: [c], steps: [{run: w}]}\n  e: {steps: [{run: v}]}\n  f: {steps: [{run: u}]}\n").await?;
            let id = |k: &str| ids.get(k).cloned().unwrap_or_default();
            let (a, b, c, d, e, f) = (id("a"), id("b"), id("c"), id("d"), id("e"), id("f"));
            // a runs on ag1; e has passed; c and f wait in the queue.
            assert!(s.claim_job(a.clone(), "ag1".into(), "baremetal".into()).await?);
            assert!(s.claim_job(e.clone(), "ag2".into(), "baremetal".into()).await?);
            s.finish_job(e.clone(), Status::Succeeded, Some(0), None, None, None).await?;
            let done = s.cancel_jobs("run1".into(), vec![a.clone(), c.clone(), e.clone(), "nope".into()], "cancelled by ada".into()).await?;
            let each: std::collections::HashMap<String, JobCancel> = done.jobs.into_iter().collect();
            assert_eq!(each.get(&a), Some(&JobCancel::Cancelled));
            assert_eq!(each.get(&c), Some(&JobCancel::Cancelled));
            assert!(matches!(each.get(&e), Some(JobCancel::Refused(why)) if why.contains("already finished: it's succeeded")), "{:?}", each.get(&e));
            assert_eq!(each.get("nope"), Some(&JobCancel::NoSuchJob));
            assert_eq!(done.running, vec![(a.clone(), Some("ag1".to_owned()))]);
            let mut skipped = done.skipped.clone();
            skipped.sort();
            let mut want = vec![b.clone(), d.clone()];
            want.sort();
            assert_eq!(skipped, want);
            let job = |j: &str| {
                let (s, j) = (s.clone(), j.to_owned());
                async move { s.job(j).await?.ok_or_else(|| anyhow::anyhow!("no job")) }
            };
            let (ja, jb, jd, jf) = (job(&a).await?, job(&b).await?, job(&d).await?, job(&f).await?);
            assert_eq!((ja.status, ja.error.as_deref()), (Status::Cancelled, Some("cancelled by ada")));
            assert_eq!((jb.status, jb.error.as_deref()), (Status::Skipped, Some("dependency cancelled")));
            assert_eq!((jd.status, jd.error.as_deref()), (Status::Skipped, Some("dependency cancelled")));
            // The run goes on: f is still queued, and the run ends once it does.
            assert_eq!(jf.status, Status::Queued);
            assert_eq!(s.run("run1".into()).await?.map(|r| r.status), Some(Status::Running));
            assert!(s.claim_job(f.clone(), "ag2".into(), "baremetal".into()).await?);
            let (_, settled) = s.finish_job(f.clone(), Status::Succeeded, Some(0), None, None, None).await?;
            assert_eq!(settled, Some(Status::Cancelled));
            // A failed need beside a cancelled one: the job is skipped as a failure's.
            let (s, ids) = w26_r21_run("name: ci\njobs:\n  a: {steps: [{run: x}]}\n  c: {steps: [{run: z}]}\n  g: {needs: [a, c], steps: [{run: y}]}\n").await?;
            let id = |k: &str| ids.get(k).cloned().unwrap_or_default();
            assert!(s.claim_job(id("a"), "ag1".into(), "baremetal".into()).await?);
            s.finish_job(id("a"), Status::Failed, Some(1), None, None, None).await?;
            // g was skipped by a's failure already; nothing for the cancel of c to change there.
            s.cancel_jobs("run1".into(), vec![id("c")], "cancelled".into()).await?;
            assert_eq!(s.job(id("g")).await?.and_then(|j| j.error), Some("dependency failed".to_owned()));
            Ok(())
        })
    }

    /// W26-R22: a waiting job paused isn't dispatched until it's resumed, the others going on; a
    /// running one paused keeps its runner, and the while it was paused is kept so its time limit
    /// leaves it out; paused twice, nothing changes; resumed when it isn't paused, nothing either.
    #[test]
    fn w26_r22_a_paused_job_waits_and_its_paused_time_is_kept() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let (s, ids) = w26_r21_run("name: ci\njobs:\n  a: {steps: [{run: x}]}\n  b: {steps: [{run: y}]}\n  c: {steps: [{run: z}]}\n").await?;
            let id = |k: &str| ids.get(k).cloned().unwrap_or_default();
            let (b, c) = (id("b"), id("c"));
            let queued = || {
                let s = s.clone();
                async move {
                    let mut q: Vec<String> = s.scheduling(100).await?.queued.into_iter().map(|j| j.key).collect();
                    q.sort();
                    anyhow::Ok(q)
                }
            };
            assert_eq!(queued().await?, ["a", "b", "c"]);
            // b waits, paused; c runs on ag1, paused at 1000.
            assert!(s.set_paused(b.clone(), true, 1000).await?);
            assert!(!s.set_paused(b.clone(), true, 1001).await?, "paused already: nothing changes");
            assert_eq!(queued().await?, ["a", "c"], "a paused waiting job isn't dispatched");
            assert!(s.claim_job(c.clone(), "ag1".into(), "baremetal".into()).await?);
            assert!(s.set_paused(c.clone(), true, 1000).await?);
            let t = s.pause_targets("run1".into(), vec![b.clone(), c.clone(), "nope".into()]).await?;
            let t: std::collections::HashMap<String, Option<PauseTarget>> = t.into_iter().collect();
            let tc = t.get(&c).cloned().flatten().ok_or_else(|| anyhow::anyhow!("no c"))?;
            assert_eq!((tc.status, tc.agent.as_deref(), tc.paused_at, tc.engine), (Status::Running, Some("ag1"), Some(1000), false));
            assert_eq!(t.get(&b).cloned().flatten().map(|t| (t.status, t.paused_at)), Some((Status::Queued, Some(1000))));
            assert!(t.get("nope").is_some_and(Option::is_none), "not the run's");
            // Its job token (`GITHUB_TOKEN`) lives the paused while longer.
            let c2 = c.clone();
            s.call(move |db| Ok(db.execute("INSERT INTO tokens (id, kind, principal, hash, scopes, created_at, expires_at) VALUES ('t1', 'job', ?1, 'h1', '{}', 900, 5000)", [&c2])?)).await?;
            // Paused 30 s, then again 12 s: 42 s it doesn't count, and while it is, the time since.
            assert!(s.set_paused(c.clone(), false, 1030).await?);
            assert!(!s.set_paused(c.clone(), false, 1031).await?, "not paused: nothing changes");
            assert!(s.set_paused(c.clone(), true, 1100).await?);
            let jc = s.job(c.clone()).await?.ok_or_else(|| anyhow::anyhow!("no c"))?;
            assert_eq!((jc.paused_at, jc.paused_ms, jc.paused_s(1105)), (Some(1100), 30_000, 35));
            assert!(s.set_paused(c.clone(), false, 1112).await?);
            let jc = s.job(c.clone()).await?.ok_or_else(|| anyhow::anyhow!("no c"))?;
            assert_eq!((jc.paused_at, jc.paused_s(2000), jc.status, jc.agent.as_deref()), (None, 42, Status::Running, Some("ag1")));
            let expires: i64 = s.call(|db| Ok(db.query_row("SELECT expires_at FROM tokens WHERE id = 't1'", [], |r| r.get(0))?)).await?;
            assert_eq!(expires, 5042, "its job token lives the 42 s longer");
            // b resumed: dispatched again.
            assert!(s.set_paused(b.clone(), false, 1200).await?);
            assert_eq!(queued().await?, ["a", "b"]);
            assert_eq!(s.job(b.clone()).await?.map(|j| j.paused_at), Some(None));
            Ok(())
        })
    }

    /// Goal 10, plan 01a1a87b2dae step 2: a committed write through the cluster group moves the counts
    /// of the tables its rows are in and no other's; one that changed nothing (a read through `call`,
    /// a write taken back) moves none; past the group, any write that changed rows moves them all.
    #[test]
    fn g10_s2_writes_move_the_counts_of_the_tables_they_touched() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let grouped = Store::open_grouped(&dir.path().join("kiln.db"), &dir.path().join("cluster"))?;
        crate::rt::block_on(async move {
            let c = grouped.changes();
            let (kv, plans) = (c.of(&["kv"]), c.of(&["plans", "plan_runs"]));
            grouped.kv_set("a".into(), "1".into()).await?;
            assert!(c.of(&["kv"]) > kv, "kv's count moved");
            assert_eq!(c.of(&["plans", "plan_runs"]), plans, "the plans' didn't");
            let kv = c.of(&["kv"]);
            grouped.call(|c| Ok(c.query_row("SELECT COUNT(*) FROM kv", [], |r| r.get::<_, i64>(0))?)).await?;
            grouped.call(|c| Ok(c.execute("DELETE FROM kv WHERE k = 'nothing'", [])?)).await?;
            assert_eq!(c.of(&["kv"]), kv, "nothing changed: nothing moved");
            let asked = grouped.asked();
            grouped.read(|c| Ok(c.query_row("SELECT COUNT(*) FROM kv", [], |r| r.get::<_, i64>(0))?)).await?;
            assert_eq!(grouped.asked(), asked + 1, "a read is counted among what it was asked");
            let plain = Store::open(&dir.path().join("plain.db"))?;
            let p = plain.changes();
            let (kv, plans) = (p.of(&["kv"]), p.of(&["plans"]));
            plain.kv_set("a".into(), "1".into()).await?;
            assert!(p.of(&["kv"]) > kv && p.of(&["plans"]) > plans, "past the group, every table's");
            let plans = p.of(&["plans"]);
            plain.call(|c| Ok(c.query_row("SELECT COUNT(*) FROM kv", [], |r| r.get::<_, i64>(0))?)).await?;
            assert_eq!(p.of(&["plans"]), plans, "a read through call moves nothing");
            anyhow::Ok(())
        })
    }

    /// A learner's copy holds every table that replicates, row for row with its rowids, and their
    /// indexes, and none of this node's own (its log and audit searches).
    #[test]
    fn a_learner_s_copy_is_the_database_but_this_node_s_own_tables() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("kiln.db");
        let s = Store::open_grouped(&db, &dir.path().join("cluster"))?;
        let copy = dir.path().join("copy.db");
        crate::rt::block_on({
            let (s, copy) = (s.clone(), copy.clone());
            async move {
                for i in 0..50 {
                    s.kv_set(format!("k{i}"), format!("v{i}")).await?;
                }
                s.call(|c| {
                    // A rowid table without an alias keeps its rowids, gaps and all.
                    c.execute_batch("DELETE FROM kv WHERE k IN ('k3', 'k7')")?;
                    Ok(())
                })
                .await?;
                s.call_local(|c| Ok(c.execute_batch("INSERT INTO ci_log_indexed (leg, at, bytes) VALUES ('leg', 1, 2); INSERT INTO ci_log_index (text, leg, step, line) VALUES ('a line', 'leg', 0, 0);")?)).await?;
                crate::audit::write(&s, crate::audit::Entry { principal: "admin".into(), action: "POST /api/x".into(), result: "200".into(), ..Default::default() }).await;
                s.call_local(|c| crate::audit::index_some(c, 10).map(|_| ())).await?;
                s.copy_for_learner(copy).await
            }
        })?;
        let (a, b) = (Connection::open(&db)?, Connection::open(&copy)?);
        // This node's own: its tables, and the searches' virtual tables they're under.
        let own = |table: &str| LOCAL.contains(&table) || ["ci_log_index", "audit2_search"].contains(&table);
        let objects = |c: &Connection, kind: &str| -> anyhow::Result<Vec<String>> {
            let mut st = c.prepare("SELECT name, tbl_name FROM sqlite_schema WHERE type = ?1 ORDER BY name")?;
            let all: Vec<(String, String)> = st.query_map([kind], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
            Ok(all.into_iter().filter(|(_, table)| !own(table)).map(|(name, _)| name).collect())
        };
        assert_eq!(objects(&a, "table")?, objects(&b, "table")?, "every table that replicates");
        assert_eq!(objects(&a, "index")?, objects(&b, "index")?, "and their indexes");
        let dump = |c: &Connection, t: &str| -> anyhow::Result<Vec<String>> {
            let mut st = c.prepare(&format!("SELECT * FROM \"{t}\""))?;
            let n = st.column_count();
            let rows = st.query_map([], |r| Ok((0..n).map(|i| r.get_ref(i).map_or_else(|e| e.to_string(), |v| format!("{v:?}"))).collect::<Vec<_>>().join("|")))?;
            let mut out: Vec<String> = rows.collect::<Result<_, _>>()?;
            out.sort();
            Ok(out)
        };
        for t in objects(&a, "table")? {
            if t != group::STATE && t != group::CONF && t != group::MARK {
                assert_eq!(dump(&a, &t)?, dump(&b, &t)?, "table {t}");
            }
        }
        let rowids = |c: &Connection| -> anyhow::Result<Vec<(i64, String)>> {
            let mut st = c.prepare("SELECT rowid, k FROM kv ORDER BY rowid")?;
            Ok(st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?)
        };
        assert_eq!(rowids(&a)?, rowids(&b)?, "rows keep their rowids");
        let left: Vec<String> = b.prepare("SELECT tbl_name FROM sqlite_schema")?.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
        let searched: i64 = a.query_row("SELECT COUNT(*) FROM audit2_search WHERE audit2_search MATCH '\"POS\"'", [], |r| r.get(0))?;
        assert_eq!((left.iter().filter(|t| own(t)).count(), searched), (0, 1), "this node's log and audit searches stay behind");
        Ok(())
    }

    /// How long a learner's copy of a large store takes (`KILN_BENCH_DIR`, else the temporary
    /// folder), with a log search the copy leaves behind: `cargo test -p kiln --lib
    /// how_long_a_copy_takes -- --ignored --nocapture`, under the server's memory limit.
    #[test]
    #[ignore = "a measure, not a check: run by hand"]
    fn how_long_a_copy_takes() -> anyhow::Result<()> {
        let base = std::env::var("KILN_BENCH_DIR").map(std::path::PathBuf::from).unwrap_or_else(|_| std::env::temp_dir());
        let dir = base.join(format!("kiln-copy-bench-{}", crate::util::new_id()));
        let db = dir.join("kiln.db");
        let rows: i64 = std::env::var("KILN_BENCH_ROWS").ok().and_then(|v| v.parse().ok()).unwrap_or(400_000);
        {
            let s = Store::open_grouped(&db, &dir.join("cluster"))?;
            let c = Connection::open(&db)?;
            let t = std::time::Instant::now();
            c.execute_batch(&format!(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {rows})
                 INSERT INTO kv (k, v) SELECT 'k' || i, hex(randomblob(250)) FROM n;
                 WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {rows})
                 INSERT INTO ci_log_index (text, leg, step, line) SELECT hex(randomblob(250)), 'leg', 0, i FROM n;"
            ))?;
            eprintln!("made {} MB in {:?}", std::fs::metadata(&db)?.len() >> 20, t.elapsed());
            let copy = dir.join("copy.db");
            let t = std::time::Instant::now();
            crate::rt::block_on({
                let (s, copy) = (s.clone(), copy.clone());
                async move { s.copy_for_learner(copy).await }
            })?;
            eprintln!("copied {} MB of a {} MB store in {:?}", std::fs::metadata(&copy)?.len() >> 20, std::fs::metadata(&db)?.len() >> 20, t.elapsed());
        }
        std::fs::remove_dir_all(&dir).ok();
        Ok(())
    }

    /// A concurrency group runs one run at a time: a newer run waits for the one under way, and a
    /// newer one still drops the one waiting (the image pipeline built seven at once without it).
    #[test]
    fn a_group_runs_one_at_a_time() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let s = Store::in_memory()?;
            let repo = s
                .upsert_repo(Repo {
                    id: "r1".into(),
                    name: "hyper-light/x".into(),
                    clone_url: "https://example/x".into(),
                    branches: vec![],
                    poll_seconds: 60,
                    enabled: true,
                    created_at: 0,
                    last_polled_at: None,
                    last_error: None,
                    mode: "upstream".into(),
                    default_branch: None,
                    mirror: None,
                })
                .await?;
            let p = pipeline::parse("name: image\njobs:\n  image: {steps: [{run: x}]}\n")?;
            let run = |id: &str, at: i64, group: Option<&str>| Run {
                id: id.into(),
                repo_id: repo.id.clone(),
                repo_name: repo.name.clone(),
                number: 0,
                pipeline: "image".into(),
                event: "push".into(),
                branch: "main".into(),
                sha: id.into(),
                message: String::new(),
                author: String::new(),
                status: Status::Queued,
                created_at: at,
                started_at: None,
                finished_at: None,
                error: None,
                concurrency_group: group.map(str::to_owned),
            };
            for (id, at, group) in [("a", 1, Some("x:image")), ("b", 2, Some("x:image")), ("c", 2, Some("x:image")), ("free", 3, None)] {
                s.create_run(run(id, at, group), pipeline::plan(&p, &pipeline::Context::default())?).await?;
            }
            let waiting = |s: Store| async move { anyhow::Ok(s.scheduling(10).await?.queued.into_iter().map(|j| j.run_id).collect::<Vec<_>>()) };
            // The oldest of the group goes, and a run of no group; b and c wait.
            assert_eq!(waiting(s.clone()).await?, ["a", "free"]);
            // c, the newest, drops b (waiting) and leaves a (under way), or cancels both.
            assert_eq!(s.superseded_in_group("x:image".into(), "c".into(), false).await?, ["b"]);
            assert_eq!(s.superseded_in_group("x:image".into(), "c".into(), true).await?, ["a", "b"]);
            s.cancel_run("b".into(), "superseded by a newer run".into()).await?;
            let a = s.jobs("a".into(), false).await?.first().map(|j| j.id.clone()).unwrap_or_default();
            assert!(s.claim_job(a.clone(), "ag".into(), "baremetal".into()).await?);
            assert_eq!(waiting(s.clone()).await?, ["free"], "c waits while a runs");
            s.finish_job(a, Status::Succeeded, Some(0), None, None, None).await?;
            assert_eq!(waiting(s.clone()).await?, ["c", "free"], "c goes once a is done");
            Ok(())
        })
    }

    /// A store of one run whose v1 jobs are each a shape the scheduler's checks every 5 s and a runner's
    /// hello meet, by key, in the order they were made (`(key, status, runner, started, paused at, paused
    /// for (ms), spec)`, times from `now`); and a leg of the CI engine running beside them.
    fn running_shapes(now: i64) -> anyhow::Result<Store> {
        let limit = |m: &str| format!(r#"{{"key":"k","timeout_minutes":{m}}}"#);
        let jobs: Vec<(&str, &str, Option<&str>, Option<i64>, Option<i64>, i64, String)> = vec![
            ("over", "running", Some("ag-a"), Some(now - 121), None, 0, limit("2")),
            ("at", "running", Some("ag-b"), Some(now - 120), None, 0, limit("2")),
            ("paused-now", "running", Some("ag-a"), Some(now - 300), Some(now - 200), 0, limit("2")),
            ("paused-before", "running", None, Some(now - 200), None, 70_000, limit("2")),
            ("pausing-later", "running", Some("ag-a"), Some(now - 200), Some(now + 10), 1_500, limit("2")),
            ("no-limit", "running", Some("ag-b"), Some(now - 10_000), None, 0, "{}".to_owned()),
            ("not-json", "running", Some("ag-b"), Some(now - 10_000), None, 0, "not json".to_owned()),
            ("half-minutes", "running", Some("ag-a"), Some(now - 10_000), None, 0, limit("1.5")),
            ("unstarted", "running", Some("ag-a"), None, None, 0, limit("1")),
            ("dash", "running", Some("-"), Some(now - 61), None, 0, limit("1")),
            ("waiting", "queued", Some("ag-a"), None, None, 0, limit("1")),
            ("done", "succeeded", Some("ag-a"), Some(now - 10_000), None, 0, limit("1")),
        ];
        crate::rt::block_on(async move {
            let s = Store::in_memory()?;
            s.call(move |c| {
                let t = tx(c)?;
                t.execute("INSERT INTO repos (id, name, clone_url, created_at) VALUES ('r1', 'acme/x', '', 0)", [])?;
                t.execute("INSERT INTO runs (id, repo_id, number, pipeline, event, branch, sha, status, created_at) VALUES ('run1', 'r1', 1, 'ci', 'push', 'main', 'abc', 'running', 0)", [])?;
                for (key, status, agent, started, paused_at, paused_ms, spec) in jobs {
                    t.execute(
                        "INSERT INTO jobs (id, run_id, key, display, status, labels, needs, spec, agent, started_at, paused_at, paused_ms) VALUES (?1, 'run1', ?1, ?1, ?2, '[]', '[]', ?3, ?4, ?5, ?6, ?7)",
                        params![key, status, spec, agent, started, paused_at, paused_ms],
                    )?;
                }
                t.execute("INSERT INTO jobs (id, run_id, key, display, status, labels, needs, spec, agent, started_at, job_id) VALUES ('leg', 'run1', 'leg', 'leg', 'running', '[]', '[]', ?1, 'ag-a', ?2, 'leg')", params![limit("1"), now - 10_000])?;
                t.commit()?;
                Ok(())
            })
            .await?;
            Ok(s)
        })
    }

    /// The DB query audit (2026-11-06): the scheduler's checks every 5 s and a runner's hello read what they
    /// decide on alone. Past their limit at a second: a v1 job running longer than its spec's whole number
    /// of minutes, its pauses left out (one paused now counts to its pause; one paused before, less that
    /// pause), with its runner and its limit; one without a limit, a start or a spec of JSON never is. The
    /// running jobs' runners, and a runner's jobs, are the v1 jobs running. Each in the order they were made,
    /// read off the status index.
    #[test]
    fn dbq_r4_the_running_jobs_reads_say_what_they_decide_on() -> anyhow::Result<()> {
        const NOW: i64 = 1_793_900_000;
        let s = running_shapes(NOW)?;
        crate::rt::block_on(async move {
            let past = |s: Store, now: i64| async move { anyhow::Ok(s.timed_out(now).await?.into_iter().map(|t| (t.id, t.agent, t.minutes)).collect::<Vec<_>>()) };
            let one = |id: &str, agent: Option<&str>, minutes: i64| (id.to_owned(), agent.map(str::to_owned), minutes);
            let now = vec![one("over", Some("ag-a"), 2), one("paused-before", None, 2), one("pausing-later", Some("ag-a"), 2), one("dash", Some("-"), 1)];
            anyhow::ensure!(past(s.clone(), NOW).await? == now, "at its second: {:?}", past(s.clone(), NOW).await?);
            let mut later = now.clone();
            later.insert(1, one("at", Some("ag-b"), 2));
            anyhow::ensure!(past(s.clone(), NOW + 1).await? == later, "a second on, at its limit no longer: {:?}", past(s.clone(), NOW + 1).await?);
            anyhow::ensure!(past(s.clone(), NOW - 2).await? == [one("paused-before", None, 2), one("pausing-later", Some("ag-a"), 2)], "two seconds before");
            let running = ["over", "at", "paused-now", "paused-before", "pausing-later", "no-limit", "not-json", "half-minutes", "unstarted", "dash"];
            let runners = [Some("ag-a"), Some("ag-b"), Some("ag-a"), None, Some("ag-a"), Some("ag-b"), Some("ag-b"), Some("ag-a"), Some("ag-a"), Some("-")];
            let holders: Vec<(String, Option<String>)> = running.iter().zip(runners).map(|(id, a)| ((*id).to_owned(), a.map(str::to_owned))).collect();
            anyhow::ensure!(s.running_holders().await? == holders, "{:?}", s.running_holders().await?);
            anyhow::ensure!(s.running_on("ag-a".into()).await? == ["over", "paused-now", "pausing-later", "half-minutes", "unstarted"]);
            anyhow::ensure!(s.running_on("ag-b".into()).await? == ["at", "no-limit", "not-json"] && s.running_on("-".into()).await? == ["dash"] && s.running_on("nobody".into()).await?.is_empty());
            let plans: Vec<String> = s
                .read(|c| {
                    let mut out = Vec::new();
                    for (sql, n) in [
                        ("SELECT id FROM jobs WHERE status = 'running' AND job_id IS NULL AND agent = ?1 ORDER BY rowid", 1),
                        ("SELECT id, agent FROM jobs WHERE status = 'running' AND job_id IS NULL ORDER BY rowid", 0),
                    ] {
                        let plan: Vec<String> = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?.query_map(rusqlite::params_from_iter(std::iter::repeat_n("x", n)), |r| r.get(3))?.collect::<Result<_, _>>()?;
                        out.push(plan.join(" | "));
                    }
                    Ok(out)
                })
                .await?;
            anyhow::ensure!(plans.iter().all(|p| p.contains("jobs_status") && !p.contains("TEMP B-TREE")), "{plans:?}");
            Ok(())
        })
    }

    /// The DB query audit (2026-11-06): v1's scheduler's one read each turn says which jobs wait, in their
    /// order and as many as asked (a run of a concurrency group behind its older one; a job waiting on
    /// another not yet), how many run, and the runs of the waiting jobs with a spec, at each turn of a
    /// group's runs.
    #[test]
    fn the_schedulers_one_read_says_what_waits_and_runs() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let s = Store::in_memory()?;
            let repo = s
                .upsert_repo(Repo { id: "r1".into(), name: "acme/x".into(), clone_url: "https://example/x".into(), branches: vec![], poll_seconds: 60, enabled: true, created_at: 0, last_polled_at: None, last_error: None, mode: "upstream".into(), default_branch: None, mirror: None })
                .await?;
            let p = pipeline::parse("name: ci\njobs:\n  a: {steps: [{run: x}]}\n  b: {steps: [{run: y}]}\n  c: {needs: [a], steps: [{run: z}]}\n")?;
            for (id, at, group) in [("g1", 1, Some("x:ci")), ("g2", 2, Some("x:ci")), ("free", 3, None), ("nospec", 4, None)] {
                let run = Run { id: id.into(), repo_id: repo.id.clone(), repo_name: repo.name.clone(), number: at, pipeline: "ci".into(), event: "push".into(), branch: "main".into(), sha: id.into(), message: String::new(), author: String::new(), status: Status::Queued, created_at: at, started_at: None, finished_at: None, error: None, concurrency_group: group.map(str::to_owned) };
                s.create_run(run, pipeline::plan(&p, &pipeline::Context::default())?).await?;
            }
            // Queued in the order they were made, a second apart; nospec's jobs' specs unreadable, b's gone.
            s.call(|c| {
                c.execute("UPDATE jobs SET queued_at = rowid WHERE queued_at IS NOT NULL", [])?;
                c.execute("UPDATE jobs SET spec = 'not json' WHERE run_id = 'nospec'", [])?;
                c.execute("DELETE FROM jobs WHERE run_id = 'nospec' AND key != 'a'", [])?;
                Ok(())
            })
            .await?;
            let turn = |s: Store, limit: u32| async move {
                let one = s.scheduling(limit).await?;
                let waiting: Vec<String> = one.queued.iter().map(|j| format!("{}.{}", j.run_id, j.key)).collect();
                let mut runs: Vec<String> = one.runs.keys().cloned().collect();
                runs.sort();
                anyhow::Ok((waiting, one.running, runs))
            };
            let words = |w: &[&str]| w.iter().map(|x| (*x).to_owned()).collect::<Vec<String>>();
            // g2 waits behind g1; c behind a.
            assert_eq!(turn(s.clone(), 10).await?, (words(&["g1.a", "g1.b", "free.a", "free.b", "nospec.a"]), 0, words(&["free", "g1"])));
            assert_eq!(turn(s.clone(), 1).await?, (words(&["g1.a"]), 0, words(&["g1"])), "as many as asked, and their runs alone");
            let a = s.jobs("g1".into(), false).await?.into_iter().find(|j| j.key == "a").map(|j| j.id).unwrap_or_default();
            assert!(s.claim_job(a.clone(), "ag".into(), "baremetal".into()).await?);
            assert_eq!(turn(s.clone(), 10).await?, (words(&["g1.b", "free.a", "free.b", "nospec.a"]), 1, words(&["free", "g1"])), "one running");
            s.finish_job(a, Status::Succeeded, Some(0), None, None, None).await?;
            assert_eq!(turn(s.clone(), 10).await?, (words(&["g1.b", "free.a", "free.b", "nospec.a", "g1.c"]), 0, words(&["free", "g1"])), "c waits once a is done, last");
            Ok(())
        })
    }

    /// The DB query audit (2026-11-06): the last day's figures of known runs and jobs, for every repository
    /// and among some: the jobs of the day (finished in it, or queued in it and not finished) and those
    /// queued or running from before it, by status; the day's runs, failed and succeeded; the middle of
    /// its jobs' durations (the upper of two); each of its 24 hours from the one after its start (that
    /// partial hour's jobs counted, not charted), the jobs that succeeded, failed and their mean; and until
    /// when they hold, as its oldest counted row leaves it. Each statement sought on an index.
    #[test]
    fn the_days_figures_are_what_its_runs_and_jobs_say() -> anyhow::Result<()> {
        // An hour's start, and the day's half an hour into it.
        const H0: i64 = 1_793_811_600;
        const SINCE: i64 = H0 + 1800;
        crate::rt::block_on(async move {
            let s = Store::in_memory()?;
            s.call(|c| {
                let t = tx(c)?;
                for (id, name) in [("r1", "a/x"), ("r2", "b/y")] {
                    t.execute("INSERT INTO repos (id, name, clone_url, created_at) VALUES (?1, ?2, '', 0)", params![id, name])?;
                }
                for (number, (id, repo, status, at)) in [("run1", "r1", "succeeded", SINCE - 10), ("run2", "r1", "succeeded", SINCE + 30), ("run3", "r2", "failed", SINCE + 100), ("run4", "r1", "timed_out", SINCE + 200), ("run5", "r2", "running", SINCE + 300)].into_iter().enumerate() {
                    t.execute("INSERT INTO runs (id, repo_id, number, pipeline, event, branch, sha, status, created_at) VALUES (?1, ?2, ?5, 'ci', 'push', 'main', ?1, ?3, ?4)", params![id, repo, status, at, i64::try_from(number)?])?;
                }
                for (id, run, status, queued, started, finished) in [
                    ("j1", "run1", "succeeded", Some(SINCE - 100), Some(SINCE - 90), Some(SINCE - 50)),
                    ("j2", "run2", "succeeded", Some(SINCE + 10), Some(SINCE + 20), Some(SINCE + 80)),
                    ("j3", "run3", "failed", Some(SINCE + 3600), Some(SINCE + 3700), Some(SINCE + 3900)),
                    ("j4", "run4", "succeeded", Some(SINCE + 3500), Some(SINCE + 3600), Some(SINCE + 3700)),
                    ("j5", "run2", "timed_out", Some(SINCE + 7000), Some(SINCE + 7200), Some(SINCE + 7300)),
                    ("j6", "run5", "running", Some(SINCE - 5000), Some(SINCE - 4000), None),
                    ("j7", "run1", "queued", Some(SINCE - 6000), None, None),
                    ("j8", "run3", "queued", Some(SINCE + 50), None, None),
                    ("j9", "run1", "pending", None, None, None),
                    ("j10", "run4", "cancelled", Some(SINCE + 100), None, Some(SINCE + 150)),
                    ("j11", "run5", "skipped", None, None, Some(SINCE + 86_000)),
                ] {
                    t.execute(
                        "INSERT INTO jobs (id, run_id, key, display, status, labels, needs, spec, queued_at, started_at, finished_at) VALUES (?1, ?2, 'k', 'k', ?3, '[]', '[]', '{}', ?4, ?5, ?6)",
                        params![id, run, status, queued, started, finished],
                    )?;
                }
                t.commit()?;
                Ok(())
            })
            .await?;
            let hours = |charted: &[(usize, i64, i64, f64)]| -> Vec<serde_json::Value> {
                (0..24_usize)
                    .map(|h| {
                        let ts = H0 + 3600 + i64::try_from(h).unwrap_or(0) * 3600;
                        let (s, f, a) = charted.iter().find(|c| c.0 == h).map_or((0, 0, 0.0), |c| (c.1, c.2, c.3));
                        serde_json::json!({ "ts": ts, "succeeded": s, "failed": f, "avg_seconds": a })
                    })
                    .collect()
            };
            let every = serde_json::json!({
                "runs_24h": 4, "runs_failed_24h": 2, "runs_succeeded_24h": 1, "median_job_seconds": 100,
                "jobs_by_status": { "cancelled": 1, "failed": 1, "queued": 2, "running": 1, "skipped": 1, "succeeded": 2, "timed_out": 1 },
                "hourly": hours(&[(0, 1, 1, 150.0), (1, 0, 1, 100.0)]),
            });
            let theirs = serde_json::json!({
                "runs_24h": 2, "runs_failed_24h": 1, "runs_succeeded_24h": 1, "median_job_seconds": 100,
                "jobs_by_status": { "cancelled": 1, "queued": 1, "succeeded": 2, "timed_out": 1 },
                "hourly": hours(&[(0, 1, 0, 100.0), (1, 0, 1, 100.0)]),
            });
            let none = serde_json::json!({ "runs_24h": 0, "runs_failed_24h": 0, "runs_succeeded_24h": 0, "median_job_seconds": 0, "jobs_by_status": {}, "hourly": hours(&[]) });
            s.read(move |c| {
                for (among, want) in [(None, &every), (Some(r#"["a/x"]"#), &theirs), (Some(r#"["a/x", "a/x"]"#), &theirs), (Some("[]"), &none), (Some(r#"["nobody/none"]"#), &none)] {
                    let got = stats_in(c, SINCE, among)?;
                    anyhow::ensure!(&got == want, "among {among:?}: {got} against {want}");
                }
                // The oldest row counted by its time is run2, made 30 s into the day: they hold until it's a
                // day old, before the hour ends.
                let now = SINCE + 86_400;
                let at = stats_at(c, now)?;
                anyhow::ensure!(at.json == every && at.made_at == now && at.until == SINCE + 30 + 86_400, "until {}", at.until);
                for sql in stats_sql() {
                    let plan: Vec<String> = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?.query_map(params![SINCE, None::<String>], |r| r.get(3))?.collect::<Result<_, _>>()?;
                    anyhow::ensure!(!plan.iter().any(|p| p.starts_with("SCAN jobs") || p.starts_with("SCAN runs")), "{plan:?}: {sql}");
                }
                Ok(())
            })
            .await
        })
    }

    #[test]
    fn sqlite_wal_sets_journal_size_limit_and_truncates_cleanly() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let db_path = dir.path().join("kiln.db");
            let wal_path = wal_path_for(&db_path);
            let s = Store::open(&db_path)?;
            let limit: i64 = s.now(|c| Ok(c.query_row("PRAGMA journal_size_limit", [], |r| r.get(0))?))?;
            assert_eq!(limit, WAL_JOURNAL_SIZE_LIMIT, "journal_size_limit must be 64 MiB");
            // Write enough data into kv to ensure the WAL file is non-empty.
            let payload = "x".repeat(64 * 1024);
            s.call(move |c| {
                for i in 0..8u32 {
                    c.execute("INSERT OR REPLACE INTO kv (k, v) VALUES (?1, ?2)", params![format!("wal-{i}"), payload])?;
                }
                Ok(())
            })
            .await?;
            let before = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
            assert!(before > 0, "expected non-empty WAL after writes");
            let (busy, _frames) = s.now(|c| Ok(checkpoint_truncate(c)?))?;
            assert!(!busy, "TRUNCATE checkpoint must complete cleanly without busy readers");
            let after = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
            assert_eq!(after, 0, "WAL file must shrink back to 0 bytes after TRUNCATE checkpoint");
            Ok(())
        })
    }
}
