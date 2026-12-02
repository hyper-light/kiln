//! The durable store: [`crate::state::Machine`] replicated by hyper-raft, through hyper-durable's
//! shell, on hyper-log.
//!
//! One thread owns the log file and the replica. Callers propose [`Command`]s from any thread
//! (the server's async tasks among them) and get a future that resolves once the command is
//! committed and applied, with whether it applied. Readers read [`Data`] under a lock; followers
//! of the store take [`Change`]s from a channel.
//!
//! A store starts as a group of one voter, which commits alone: that is kiln on one machine.
//! Replicas on other kiln servers join the same group by a configuration change, and their
//! messages travel over the servers' QUIC connections (the next step; [`Store::step`] and
//! [`Store::take_messages`] are where they come in and go out).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::Arc;
use std::task::Wake;
use std::task::Waker;
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use futures::channel::oneshot;
use hyper_block::buf::Alignment;
use hyper_block::file::{CachingRequest, DeviceFile};
use hyper_durable::{Compaction, GroupStore, Output, Replica, Settings, Unbounded};
use hyper_log::{Config as LogConfig, Log, Waits};
use hyper_raft::proto::{ConfState, Message};
use hyper_raft::{Config, Elections, Limits, Stated};
use parking_lot::RwLock;

use crate::state::{Change, Command, Data, Machine};

/// The group deployments keep their state in.
pub const GROUP: u128 = 1;
/// The log's id: "kiln-cd" in ASCII.
const LOG_ID: u128 = 0x006b_696c_6e2d_6364;
/// The largest proposal or message (an app with large inline values fits).
const MESSAGE_BYTES: usize = 4 << 20;
/// Maximum consecutive transient `drive()` / reopen failures before escalating to thread exit.
const MAX_REOPEN_ATTEMPTS: u32 = 5;
const REOPEN_BASE: Duration = if cfg!(test) { Duration::from_millis(10) } else { Duration::from_millis(250) };
const REOPEN_MAX: Duration = if cfg!(test) { Duration::from_millis(80) } else { Duration::from_secs(10) };
const COMPACT_BASE: Duration = if cfg!(test) { Duration::from_millis(10) } else { Duration::from_secs(5) };
const COMPACT_MAX: Duration = if cfg!(test) { Duration::from_millis(100) } else { Duration::from_secs(300) };

/// Bounded exponential backoff with +/-25% deterministic jitter (no external RNG dependency).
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
    // Scale in [75%, 125%] of `nominal`, capped at `cap`.
    let quarter = nanos / 4;
    let offset = x % (quarter.saturating_mul(2).max(1));
    let jittered = nanos.saturating_sub(quarter).saturating_add(offset);
    Duration::from_nanos(jittered).min(cap)
}

fn log_config() -> LogConfig {
    LogConfig {
        segment_bytes: 1 << 20,
        max_segments: 256,
        max_groups: 8,
        group_entries: 1 << 18,
        group_bytes: 1 << 27,
        group_cache: CACHE_BYTES,
        queue_submissions: 32,
        waits: Waits::Measured,
    }
}

/// Recent entries the group's handle keeps in memory: one append, at most a message's bytes (kiln's goal 11,
/// plan 01a1a87b2e56 step 5). The replica keeps past it whatever it has yet to apply and whatever a member in
/// step has yet to acknowledge (hyper-durable's `Replica::keep`, through `LogStore::keep_after`), so it serves
/// only a member out of step, one that dropped and probes or one the apply point has passed: its next append
/// comes from memory, and one further behind takes an append's entries from the file at a time. A sole voter
/// (kiln on one machine) is read by no member. It was 8 MiB, twice the largest append.
const CACHE_BYTES: u64 = MESSAGE_BYTES as u64;

type Member = Replica<GroupStore<DeviceFile>, Machine, Unbounded>;

enum Request {
    Propose(Command, oneshot::Sender<Result<(), String>>),
    Step(Box<Message>),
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

/// The store.
pub struct Store {
    data: Arc<RwLock<Arc<RwLock<Data>>>>,
    tx: mpsc::Sender<Request>,
    thread: Thread,
    join: Option<JoinHandle<()>>,
    changes: parking_lot::Mutex<Option<mpsc::Receiver<Change>>>,
    outbox: Arc<parking_lot::Mutex<Vec<Message>>>,
    leader: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(test)]
    inject_drive_failures: Arc<std::sync::atomic::AtomicU32>,
    #[cfg(test)]
    reopens: Arc<std::sync::atomic::AtomicU32>,
}

fn open_member(
    dir: &Path,
    voters: &[u64],
    settings: &Settings,
) -> Result<(Member, Log<DeviceFile>, Arc<RwLock<Data>>)> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join("cd.log");
    let fresh = !path.exists();
    let align = Alignment::new(4096).map_err(|e| anyhow::anyhow!("block alignment: {e:?}"))?;
    let file = DeviceFile::open(&path, fresh, CachingRequest::PreferDirect, align)
        .map_err(|e| anyhow::anyhow!("opening {}: {e:?}", path.display()))?;
    let log = if fresh {
        Log::create(file, log_config(), LOG_ID).map_err(|e| anyhow::anyhow!("creating the log: {e:?}"))?
    } else {
        let (log, recovery) = Log::open(file, log_config(), LOG_ID).map_err(|e| anyhow::anyhow!("opening the log: {e:?}"))?;
        if !recovery.damaged.is_empty() || !recovery.restored.is_empty() {
            tracing::warn!(
                path = %path.display(),
                frames = recovery.frames,
                damaged = ?recovery.damaged,
                restored = ?recovery.restored,
                "deployments log recovery reported damaged or restored groups"
            );
        }
        log
    };
    let store = GroupStore::claim(&log, GROUP).map_err(|e| anyhow::anyhow!("claiming the log's group: {e:?}"))?;
    let configuration = ConfState { voters: voters.to_vec(), ..ConfState::default() };
    let machine = Machine::open(&dir.join("cd.state"), configuration)?;
    let data = machine.data();
    let replica = Replica::open(settings, store, machine, Unbounded).map_err(|e| anyhow::anyhow!("opening the replica: {e:?}"))?;
    Ok((replica, log, data))
}

impl Store {
    /// Opens the store in `dir`, creating it on first use, as member `id` of a group whose
    /// voters are `voters` (just `[id]` for a single server).
    pub fn open(dir: &Path, id: u64, voters: &[u64]) -> Result<Store> {
        let limits = Limits::derive(Stated {
            message: MESSAGE_BYTES + hyper_raft::wire::MESSAGE_RECORD_FIXED_BYTES,
            members: voters.len().max(1),
            memory: usize::try_from(log_config().group_bytes).unwrap_or(usize::MAX),
            depth: 1,
        })
        .map_err(|e| anyhow::anyhow!("raft limits: {e:?}"))?;
        let settings = Settings {
            core: Config {
                max_size_per_msg: MESSAGE_BYTES as u64,
                check_quorum: true,
                pre_vote: true,
                seed: id,
                ..Config::new(id, limits)
            },
            // Driven by events: a commit nobody wrote yet is written at the first lull.
            quiet: Duration::ZERO,
            elections: Elections::Suspicion,
            // Today's: a member's heartbeats wait on its flush proof, and a leader applies only
            // what a majority's disks hold, its own among them (hyper-durable's `Disk`).
            disk: hyper_durable::Disk::Flushed,
        };
        let (replica, log, initial_data) = open_member(dir, voters, &settings)?;
        let data = Arc::new(RwLock::new(initial_data));
        let (tx, rx) = mpsc::channel();
        let (ctx, crx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();
        let outbox = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let leader = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (out2, lead2, data2) = (outbox.clone(), leader.clone(), data.clone());
        let sole = voters == [id];
        let dir_owned = dir.to_path_buf();
        let voters_owned = voters.to_vec();
        #[cfg(test)]
        let inject_drive_failures = Arc::new(std::sync::atomic::AtomicU32::new(0));
        #[cfg(test)]
        let inject2 = inject_drive_failures.clone();
        #[cfg(test)]
        let reopens = Arc::new(std::sync::atomic::AtomicU32::new(0));
        #[cfg(test)]
        let reopens2 = reopens.clone();
        let join = thread::Builder::new()
            .name("kiln-cd-store".into())
            .spawn(move || {
                let waker = Waker::from(Arc::new(Unpark(thread::current())));
                let mut d = Driver {
                    member: Some((replica, log)),
                    dir: dir_owned,
                    voters: voters_owned,
                    settings,
                    data: data2,
                    waker,
                    rx,
                    changes: ctx,
                    pending: HashMap::new(),
                    next: 1,
                    start: Instant::now(),
                    outbox: out2,
                    leader: lead2,
                    reopen_failures: 0,
                    compact_watermark: 0,
                    compact_failures: 0,
                    compact_retry_after: None,
                    #[cfg(test)]
                    inject_drive_failures: inject2,
                    #[cfg(test)]
                    reopens: reopens2,
                };
                d.run(sole, ready_tx);
            })
            .context("starting the store's thread")?;
        let thread = join.thread().clone();
        match ready_rx.recv_timeout(Duration::from_secs(30)) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e),
            Err(_) => bail!("the store did not start within 30 s"),
        }
        Ok(Store {
            data,
            tx,
            thread,
            join: Some(join),
            changes: parking_lot::Mutex::new(Some(crx)),
            outbox,
            leader,
            #[cfg(test)]
            inject_drive_failures,
            #[cfg(test)]
            reopens,
        })
    }

    /// The changes the store applies, for one follower (the first caller).
    pub fn changes(&self) -> Option<mpsc::Receiver<Change>> {
        self.changes.lock().take()
    }

    /// Proposes a command; the answer comes once it is committed and applied.
    pub fn submit(&self, cmd: Command) -> oneshot::Receiver<Result<(), String>> {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(Request::Propose(cmd, tx)).is_ok() {
            self.thread.unpark();
        }
        rx
    }

    /// Proposes a command and waits for its answer (for callers that may block).
    pub fn propose(&self, cmd: Command) -> Result<(), String> {
        match futures::executor::block_on(self.submit(cmd)) {
            Ok(r) => r,
            Err(_) => Err("the store stopped".into()),
        }
    }

    /// Reads the applied state.
    pub fn read<T>(&self, f: impl FnOnce(&Data) -> T) -> T {
        let current = Arc::clone(&self.data.read());
        f(&current.read())
    }

    /// Whether this member leads its group (and so may propose).
    pub fn is_leader(&self) -> bool {
        self.leader.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// A message from another member, for this one.
    pub fn step(&self, message: Message) {
        if self.tx.send(Request::Step(Box::new(message))).is_ok() {
            self.thread.unpark();
        }
    }

    /// Messages for other members, to send.
    pub fn take_messages(&self) -> Vec<Message> {
        std::mem::take(&mut *self.outbox.lock())
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        self.tx.send(Request::Stop).ok();
        self.thread.unpark();
        if let Some(j) = self.join.take() {
            j.join().ok();
        }
    }
}

struct Driver {
    /// Active `(replica, log)` pair; `replica` MUST be declared before `log` so `replica` drops
    /// before `log`, and wrapped in `Option` so a fenced reopen closes the file BEFORE reopening.
    member: Option<(Member, Log<DeviceFile>)>,
    dir: PathBuf,
    voters: Vec<u64>,
    settings: Settings,
    data: Arc<RwLock<Arc<RwLock<Data>>>>,
    waker: Waker,
    rx: mpsc::Receiver<Request>,
    changes: mpsc::Sender<Change>,
    pending: HashMap<u64, oneshot::Sender<Result<(), String>>>,
    next: u64,
    start: Instant,
    outbox: Arc<parking_lot::Mutex<Vec<Message>>>,
    leader: Arc<std::sync::atomic::AtomicBool>,
    reopen_failures: u32,
    compact_watermark: u64,
    compact_failures: u32,
    compact_retry_after: Option<Instant>,
    #[cfg(test)]
    inject_drive_failures: Arc<std::sync::atomic::AtomicU32>,
    #[cfg(test)]
    reopens: Arc<std::sync::atomic::AtomicU32>,
}

impl Driver {
    fn now(&self) -> u64 {
        u64::try_from(self.start.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    fn replica(&self) -> Option<&Member> {
        self.member.as_ref().map(|(r, _)| r)
    }

    fn replica_mut(&mut self) -> Option<&mut Member> {
        self.member.as_mut().map(|(r, _)| r)
    }

    fn elect_sole(&mut self) -> Result<()> {
        let Some(replica) = self.replica_mut() else {
            bail!("replica unavailable");
        };
        replica.campaign().map_err(|e| anyhow::anyhow!("campaigning: {e:?}"))?;
        // One voter may lead the moment it campaigns; its term and vote still need writing.
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            self.drive_once()?;
            if self.replica().is_some_and(Member::is_leader) || Instant::now() >= until {
                break;
            }
            thread::park_timeout(Duration::from_millis(1));
        }
        if !self.replica().is_some_and(Member::is_leader) {
            bail!("the store's sole voter did not elect itself");
        }
        Ok(())
    }

    /// Drops the fenced replica & log handles completely before reopening from disk, replays
    /// committed Raft entries into `fresh_data` (re-electing if running as a sole voter), and
    /// publishes the live `Data` handle ONLY once replay succeeds.
    fn reopen(&mut self, sole: bool) -> Result<()> {
        self.leader.store(false, std::sync::atomic::Ordering::Relaxed);
        // Drop old replica and log handle FIRST (mandatory on Windows before reopening DeviceFile).
        drop(self.member.take());
        let (replica, log, fresh_data) = open_member(&self.dir, &self.voters, &self.settings)?;
        self.member = Some((replica, log));
        self.compact_watermark = 0;
        self.compact_failures = 0;
        self.compact_retry_after = None;
        if sole {
            self.elect_sole()?;
        } else {
            self.drive_once()?;
        }
        // Publish `fresh_data` ONLY after committed Raft entries have been replayed into it.
        *self.data.write() = fresh_data;
        let is_leader = self.replica().is_some_and(Member::is_leader);
        self.leader.store(is_leader, std::sync::atomic::Ordering::Relaxed);
        #[cfg(test)]
        self.reopens.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    fn run(&mut self, sole: bool, ready: mpsc::Sender<Result<()>>) {
        // A sole voter elects itself; a member of a larger group waits to hear its leader.
        if sole && let Err(e) = self.elect_sole() {
            ready.send(Err(e)).ok();
            return;
        }
        self.leader.store(self.replica().is_some_and(Member::is_leader), std::sync::atomic::Ordering::Relaxed);
        ready.send(Ok(())).ok();
        let mut stopping = false;
        loop {
            while let Ok(req) = self.rx.try_recv() {
                match req {
                    Request::Propose(cmd, reply) => self.propose(cmd, reply),
                    Request::Step(m) => {
                        if let Some(replica) = self.replica_mut() {
                            replica.step(*m).ok();
                        }
                    }
                    Request::Stop => stopping = true,
                }
            }
            if let Err(e) = self.drive() {
                self.leader.store(false, std::sync::atomic::Ordering::Relaxed);
                for (_, reply) in self.pending.drain() {
                    reply.send(Err(format!("the store hit a transient error and is recovering: {e:#}"))).ok();
                }
                if stopping {
                    tracing::warn!(error = %format!("{e:#}"), "deployments store hit error during shutdown; stopping");
                    return;
                }
                if !self.recover_from_error(sole, &e, &mut stopping) {
                    return;
                }
                continue;
            }
            if self.reopen_failures > 0 {
                tracing::info!(recovered_after = self.reopen_failures, "deployments store recovered cleanly");
                self.reopen_failures = 0;
            }
            self.maybe_compact();
            if stopping {
                // Finish what was proposed (a sole voter commits within its next writes).
                if self.pending.is_empty() {
                    if let Some(replica) = self.replica_mut() {
                        replica.machine_mut().persist_now();
                    }
                    return;
                }
            }
            let wait = self
                .replica()
                .and_then(Member::deadline)
                .map(|d| Duration::from_nanos(d.saturating_sub(self.now())))
                .unwrap_or(Duration::from_millis(100))
                .min(Duration::from_millis(100));
            thread::park_timeout(wait.max(Duration::from_micros(50)));
        }
    }

    /// Bounded fenced-replica reopen with jittered exponential backoff; returns `false` only after
    /// exhausting [`MAX_REOPEN_ATTEMPTS`] consecutive failures or on stop request.
    fn recover_from_error(&mut self, sole: bool, err: &anyhow::Error, stopping: &mut bool) -> bool {
        let mut last_err = format!("{err:#}");
        loop {
            self.reopen_failures = self.reopen_failures.saturating_add(1);
            if self.reopen_failures > MAX_REOPEN_ATTEMPTS {
                tracing::error!(
                    attempts = MAX_REOPEN_ATTEMPTS,
                    error = %last_err,
                    "deployments store exhausted bounded reopen attempts; stopping"
                );
                return false;
            }
            let delay = jittered_backoff(REOPEN_BASE, REOPEN_MAX, self.reopen_failures - 1, self.now());
            tracing::warn!(
                attempt = self.reopen_failures,
                max_attempts = MAX_REOPEN_ATTEMPTS,
                ?delay,
                error = %last_err,
                "deployments store hit transient error; backing off before fenced replica reopen"
            );
            let until = Instant::now() + delay;
            while Instant::now() < until {
                while let Ok(req) = self.rx.try_recv() {
                    match req {
                        Request::Propose(_, reply) => {
                            reply.send(Err("the deployments store is recovering; retry".into())).ok();
                        }
                        Request::Step(_) => {}
                        Request::Stop => {
                            *stopping = true;
                            return false;
                        }
                    }
                }
                let rem = until.saturating_duration_since(Instant::now());
                if !rem.is_zero() {
                    thread::park_timeout(rem.min(Duration::from_millis(20)));
                }
            }
            match self.reopen(sole) {
                Ok(()) => {
                    tracing::info!(attempt = self.reopen_failures, "deployments store reopened fenced replica");
                    return true;
                }
                Err(re) => {
                    last_err = format!("{re:#}");
                }
            }
        }
    }

    /// Compacts the log when due, logging errors and backing off with a progress watermark so
    /// repeated failures while stalled never tight-spin or silently vanish.
    fn maybe_compact(&mut self) {
        let now = self.now();
        let waker = self.waker.clone();
        let Some((replica, _)) = self.member.as_mut() else { return };
        if !replica.compaction_due(Compaction { expansion: 4 }) {
            self.compact_retry_after = None;
            self.compact_failures = 0;
            return;
        }
        let keep = replica.applied().index;
        if keep == 0 {
            self.compact_retry_after = None;
            self.compact_failures = 0;
            return;
        }
        if keep != self.compact_watermark {
            self.compact_retry_after = None;
            self.compact_failures = 0;
        }
        if keep == self.compact_watermark && self.compact_retry_after.is_some_and(|at| Instant::now() < at) {
            return;
        }
        match replica.compact(keep, now, &waker) {
            Ok(true) => {
                self.compact_watermark = keep;
                self.compact_failures = 0;
                self.compact_retry_after = None;
            }
            Ok(false) => {
                self.compact_failures = self.compact_failures.saturating_add(1);
                let delay = jittered_backoff(COMPACT_BASE, COMPACT_MAX, self.compact_failures - 1, now);
                self.compact_watermark = keep;
                self.compact_retry_after = Some(Instant::now() + delay);
            }
            Err(e) => {
                self.compact_failures = self.compact_failures.saturating_add(1);
                let delay = jittered_backoff(COMPACT_BASE, COMPACT_MAX, self.compact_failures - 1, now);
                self.compact_watermark = keep;
                self.compact_retry_after = Some(Instant::now() + delay);
                tracing::warn!(
                    keep,
                    failures = self.compact_failures,
                    ?delay,
                    error = ?e,
                    "deployments store compaction failed; backing off"
                );
            }
        }
    }

    fn propose(&mut self, cmd: Command, reply: oneshot::Sender<Result<(), String>>) {
        let Some((replica, _)) = self.member.as_mut() else {
            reply.send(Err("the deployments store is recovering".into())).ok();
            return;
        };
        if !replica.is_leader() {
            reply.send(Err("this server doesn't lead the deployments group".into())).ok();
            return;
        }
        let data = match serde_json::to_vec(&cmd) {
            Ok(d) => d,
            Err(e) => {
                reply.send(Err(format!("unencodable command: {e}"))).ok();
                return;
            }
        };
        if data.len() > MESSAGE_BYTES - 1024 {
            reply.send(Err(format!("the command is {} bytes; the most is {}", data.len(), MESSAGE_BYTES - 1024))).ok();
            return;
        }
        let id = self.next;
        self.next += 1;
        match replica.propose(id.to_le_bytes().to_vec(), data) {
            Ok(()) => {
                self.pending.insert(id, reply);
            }
            Err(e) => {
                reply.send(Err(format!("refused: {e:?}"))).ok();
            }
        }
    }

    /// Drives the replica until it rests, answering what applied.
    fn drive(&mut self) -> Result<()> {
        #[cfg(test)]
        {
            let mut cur = self.inject_drive_failures.load(std::sync::atomic::Ordering::Acquire);
            while cur > 0 {
                match self.inject_drive_failures.compare_exchange(
                    cur,
                    cur - 1,
                    std::sync::atomic::Ordering::AcqRel,
                    std::sync::atomic::Ordering::Acquire,
                ) {
                    Ok(_) => bail!("injected transient drive error"),
                    Err(next) => cur = next,
                }
            }
        }
        self.drive_once()
    }

    fn drive_once(&mut self) -> Result<()> {
        let mut out: Output<crate::state::Answer> = Output::default();
        for _ in 0..1024 {
            out.clear();
            let now = self.now();
            let waker = self.waker.clone();
            let Some((replica, _)) = self.member.as_mut() else {
                bail!("replica unavailable");
            };
            let driven = replica.drive(now, &waker, &mut out).map_err(|e| anyhow::anyhow!("driving the replica: {e:?}"))?;
            for (id, result) in out.answers.drain(..) {
                if let Some(reply) = self.pending.remove(&id) {
                    reply.send(result).ok();
                }
            }
            if !out.messages.is_empty() {
                self.outbox.lock().append(&mut out.messages);
            }
            for c in replica.machine_mut().take_changes() {
                self.changes.send(c).ok();
            }
            if !driven.more {
                break;
            }
        }
        let is_leader = self.replica().is_some_and(Member::is_leader);
        self.leader.store(is_leader, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{ClusterDef, Command};

    /// The group's handle keeps one append of recent entries in memory, the largest a member is sent; nothing else
    /// of the log's layout moves, so a log made with the 8 MiB cache reopens with this one (kiln's goal 11, plan
    /// 01a1a87b2e56 step 5).
    #[test]
    fn g11_s5_the_cd_log_keeps_one_append_in_memory() {
        let config = log_config();
        assert_eq!(config.group_cache, MESSAGE_BYTES as u64, "the largest append");
        assert_eq!((config.segment_bytes, config.max_segments, config.max_groups), (1 << 20, 256, 8), "the file's layout as it was");
    }

    #[test]
    fn a_sole_member_commits_and_reopens_with_what_it_committed() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        {
            let s = Store::open(tmp.path(), 1, &[1])?;
            assert!(s.is_leader());
            let changes = s.changes().context("changes")?;
            for i in 0..50 {
                let c = ClusterDef { name: format!("c{i}"), server: format!("https://k{i}:6443"), ..ClusterDef::default() };
                s.propose(Command::PutCluster(Box::new(c))).map_err(|e| anyhow::anyhow!(e))?;
            }
            assert_eq!(s.read(|d| d.clusters.len()), 50);
            assert!(s.propose(Command::DeleteCluster("nope".into())).is_err(), "a command that doesn't apply says why");
            assert_eq!(changes.try_iter().count(), 50);
        }
        // Reopened: the image and the log give back everything committed.
        let s = Store::open(tmp.path(), 1, &[1])?;
        assert_eq!(s.read(|d| d.clusters.get("c49").map(|c| c.server.clone())), Some("https://k49:6443".into()));
        s.propose(Command::DeleteCluster("c0".into())).map_err(|e| anyhow::anyhow!(e))?;
        assert_eq!(s.read(|d| d.clusters.len()), 49);
        Ok(())
    }

    #[test]
    fn transient_drive_error_recovers_via_bounded_fenced_reopen() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let s = Store::open(tmp.path(), 1, &[1])?;
        let c1 = ClusterDef { name: "before".into(), server: "https://k1:6443".into(), ..ClusterDef::default() };
        s.propose(Command::PutCluster(Box::new(c1))).map_err(|e| anyhow::anyhow!(e))?;
        assert_eq!(s.read(|d| d.clusters.len()), 1);

        // Inject 2 transient drive errors and wake the store thread.
        s.inject_drive_failures.store(2, std::sync::atomic::Ordering::Release);
        s.thread.unpark();

        // Wait until both transient errors have recovered via fenced reopen and leadership is restored.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if s.inject_drive_failures.load(std::sync::atomic::Ordering::Acquire) == 0
                && s.reopens.load(std::sync::atomic::Ordering::Acquire) >= 2
                && s.is_leader()
            {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(s.reopens.load(std::sync::atomic::Ordering::Acquire) >= 2, "expected fenced reopens");
        assert!(s.is_leader(), "store must recover leadership after transient errors");
        assert_eq!(s.read(|d| d.clusters.get("before").map(|c| c.server.clone())), Some("https://k1:6443".into()));

        // Store stays alive and continues committing new proposals cleanly.
        let c2 = ClusterDef { name: "after".into(), server: "https://k2:6443".into(), ..ClusterDef::default() };
        s.propose(Command::PutCluster(Box::new(c2))).map_err(|e| anyhow::anyhow!(e))?;
        assert_eq!(s.read(|d| d.clusters.len()), 2);
        Ok(())
    }

    #[test]
    fn exhausted_reopen_attempts_escalate_cleanly() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let s = Store::open(tmp.path(), 1, &[1])?;
        s.inject_drive_failures.store(MAX_REOPEN_ATTEMPTS + 2, std::sync::atomic::Ordering::Release);
        s.thread.unpark();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if s.join.as_ref().is_some_and(JoinHandle::is_finished) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(s.join.as_ref().is_some_and(JoinHandle::is_finished), "store must escalate cleanly after exhausting bounded reopen attempts");
        assert!(!s.is_leader());
        let c = ClusterDef { name: "dead".into(), server: "https://dead:6443".into(), ..ClusterDef::default() };
        assert!(s.propose(Command::PutCluster(Box::new(c))).is_err());
        Ok(())
    }

    #[test]
    fn jittered_backoff_stays_bounded() {
        let base = Duration::from_millis(100);
        let cap = Duration::from_secs(1);
        for attempt in 0..12 {
            let d = jittered_backoff(base, cap, attempt, 42 + u64::from(attempt));
            assert!(d <= cap, "backoff {d:?} exceeded cap {cap:?}");
            assert!(d >= Duration::from_millis(75), "backoff {d:?} below 75% of base");
        }
    }
}
