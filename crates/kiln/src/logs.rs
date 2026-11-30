//! Job logs: one append-only file per step at `<data>/logs/<id[..2]>/<job>/<step>.log`, plus a
//! broadcast channel per live job so any number of UI viewers can tail without touching disk.
//! A per-job byte cap protects the disk from runaway output. Beside each step's log, `<step>.times`
//! notes when each piece of it arrived (its byte offset and unix ms, a line each), for the times
//! Ship's Output puts beside its lines (plan 01a1856fe81375b1bd1d1d86f270a45b, step 9). And
//! `<step>.digests` keeps each chunk the leg sent by its length and digest, with where it's kept
//! (or `-` past the cap), a retry's mark between attempts, so what kiln keeps is checked against
//! the chain the leg signed, a capped log included (docs/ci.md W27-R05, [`kiln_ci::logs`]).

use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU64, Ordering, fence};
use std::time::Duration;

use bytes::Bytes;
use concurrent_queue::ConcurrentQueue;

use crate::rcu::Rcu;

/// Default grace period before reaping an idle subscriber-only `Live` placeholder (no writer
/// spawned and 0 active subscribers).
const DEFAULT_IDLE_GRACE: Duration = Duration::from_secs(30);

/// Hard runaway-chunk ceiling per step for `<step>.digests` (1,000,000 chunks ≈ ~75 MiB max even
/// for multi-GiB floods), preserving full W27-R05 per-chunk cryptographic verification on capped
/// logs while protecting disk space against pathological infinite-chunk jobs.
const MAX_DIGEST_CHUNKS: u64 = 1_000_000;

/// Lock-free lifecycle states for [`Live`].
/// - `STATE_IDLE`: placeholder in `live`, no writer spawned yet.
/// - `STATE_WRITING`: writer task claimed `pending_writer` and is running.
/// - `STATE_REAPING`: `reap_idle_once` is verifying idleness + removing from `live` (rolls back to
///   `STATE_IDLE` if a subscriber arrived concurrently, otherwise transitions to `STATE_REAPED`).
/// - `STATE_REAPED`: removed by `reap_idle_once` with 0 subscribers (not finished; callers retry).
/// - `STATE_FINISHED`: retired by `finish()` without a writer (`subscribe` returns closed).
const STATE_IDLE: u8 = 0;
const STATE_WRITING: u8 = 1;
const STATE_REAPING: u8 = 2;
const STATE_REAPED: u8 = 3;
const STATE_FINISHED: u8 = 4;

#[derive(Debug, Clone)]
pub enum LogEvent {
    Data { idx: u32, data: Bytes },
    Step { idx: u32, status: &'static str },
    End,
}

/// Live chunks a viewer's feed holds before a slow one starts losing the oldest; and the most a live
/// job's writer takes at once, so what one batch tells its viewers fits their feed.
const FEED: usize = 1024;
/// The most of its chunks' bytes a live job's feed holds for a slow viewer (goal 11, plan 01a1a87b2e56
/// step 3: `crate::memory::owners::LOG_FEEDS`): what one batch of its writer tells (`FEED` pieces) of
/// the largest chunks a runner sends. A viewer that falls further behind is told what it skipped, which
/// the job's log file holds.
const FEED_BYTES: usize = FEED * crate::proto::LOG_CHUNK;

/// A piece's place and its bytes, as a live job's feed keeps it for its viewers.
impl crate::memory::queue::Weigh for LogEvent {
    fn weight(&self) -> usize {
        size_of::<Self>().saturating_add(match self {
            LogEvent::Data { data, .. } => data.len(),
            LogEvent::Step { .. } | LogEvent::End => 0,
        })
    }
}

/// Deferred writer endpoints held until the first actual write (`append`/`step`) spawns `writer`,
/// preventing `Logs::subscribe` on a nonexistent or already-finished job from leaking a writer task.
type PendingWriter = (crate::memory::queue::Receiver<Write>, crate::memory::queue::Sender<()>);

/// A live job: its feed to its viewers, and its files' writer (started lazily on first write).
struct Live {
    /// Shared with its writer, which tells it what's written; slow viewers lose its oldest (and are told
    /// so) instead of stalling the writer, past [`FEED`] pieces or [`FEED_BYTES`] of them.
    feed: Arc<crate::memory::ring::Ring<LogEvent>>,
    /// What's to be written to the job's files, in the order sent (its chunks, in order from its runner
    /// through the hub's loop; its steps; its end): one writer, a task of its own, alone holds the files
    /// and writes them on the blocking pool (goal 5 of the API runtime program, plan 01a1a59c2aae step 2:
    /// an owner with messages), so no writer, viewer or shard waits on another for them. Lock-free
    /// ([`Live::new`]).
    writes: crate::memory::queue::Sender<Write>,
    /// Closed once its writer has written all it was sent and let go of the files.
    done: crate::memory::queue::Receiver<()>,
    /// Claimed once: by the first write (to spawn `writer`), or by `finish`/`reap_idle` (to retire
    /// without ever spawning a task).
    pending_writer: ConcurrentQueue<PendingWriter>,
    /// Lock-free lifecycle state (`STATE_IDLE` / `STATE_WRITING` / `STATE_REAPING` /
    /// `STATE_REAPED` / `STATE_FINISHED`).
    state: AtomicU8,
    /// Last activity timestamp (unix ms) used for bounded idle placeholder reaping.
    touched_ms: AtomicI64,
}

/// What a live job's writer is sent ([`Live::writes`]), written in order.
enum Write {
    /// A piece of step `idx`'s log, a chunk its leg sent when it's `taken` (kept by its digest too);
    /// `written` told once it's written.
    Put { idx: u32, data: Bytes, taken: bool, written: Option<futures::channel::oneshot::Sender<()>> },
    /// Step `idx` stands so: its files closed once it's done.
    Step { idx: u32, status: &'static str },
    /// Told once what was sent before it is written.
    Flush(futures::channel::oneshot::Sender<()>),
    /// The job is over: its files closed, its viewers told.
    End,
}

/// What writing a batch tells, in order: the job's viewers, or one waiting for a write.
enum Told {
    Viewers(LogEvent),
    Written(futures::channel::oneshot::Sender<()>),
}

impl Live {
    /// A live job's feed and lazy writer endpoints. Both lock-free (`crate::memory::queue`; goal 4,
    /// plan 01a1a59c2a9c step 5): no writer task is spawned until the job actually writes.
    fn new() -> Self {
        let feed = Arc::new(crate::memory::ring::Ring::new(&crate::memory::owners::LOG_FEEDS, FEED, FEED_BYTES));
        // Unbounded: what's sent is what was written at once before, and the hub's loop waits for each of
        // its runners' chunks to be written ([`Logs::append_written`]) as it waited for the write.
        let (writes, to_write) = crate::memory::queue::unbounded(&crate::memory::owners::CHANNELS);
        // Nothing is sent on it: it closes as the writer goes, and every wait on it ends then.
        let (going, done) = crate::memory::queue::places(&crate::memory::owners::CHANNELS, 1);
        let pending_writer = ConcurrentQueue::bounded(1);
        let _ = pending_writer.push((to_write, going));
        Live {
            feed,
            writes,
            done,
            pending_writer,
            state: AtomicU8::new(STATE_IDLE),
            touched_ms: AtomicI64::new(crate::util::now_ms()),
        }
    }
}

/// Returns an immediately closed subscription without inserting into `live` or spawning any task.
fn closed_subscription() -> crate::memory::ring::Subscription<LogEvent> {
    let ring = crate::memory::ring::Ring::new(&crate::memory::owners::LOG_FEEDS, 1, 0);
    ring.subscribe()
}

/// A live job's open files and how much of its log is kept.
#[derive(Default)]
struct Files {
    files: HashMap<u32, std::fs::File>,
    /// Each step's `<step>.times`, open while it's written.
    times: HashMap<u32, std::fs::File>,
    /// Each step's `<step>.digests`, open while it's written.
    digests: HashMap<u32, std::fs::File>,
    /// Number of digest chunk lines written per step (capped by `Logs::max_digest_chunks`).
    digest_chunks: HashMap<u32, u64>,
    bytes: u64,
    truncated: bool,
}

#[derive(Clone)]
pub struct Logs {
    dir: PathBuf,
    max_bytes: u64,
    idle_grace: Duration,
    max_digest_chunks: u64,
    /// Each live job's, by job: read by every viewer and writer without a lock, a copy swapped in whole
    /// as a job starts and ends (goal 5 of the API runtime program, plan 01a1a59c2aae: `crate::rcu`). What
    /// writes a job's files holds that job's alone, so a slow disk holds up that job's writer, never a
    /// viewer (or another job).
    live: Arc<Rcu<HashMap<String, Arc<Live>>>>,
    /// Jobs over whose writers are still writing what they were sent, by job (a copy, as `live`): what
    /// reads one, and its next attempt's writer (a retry in place), wait for that first.
    ending: Arc<Rcu<HashMap<String, crate::memory::queue::Receiver<()>>>>,
    /// Ensures at most one shared idle-placeholder reaper task runs per `Logs` instance.
    reaper_running: Arc<AtomicBool>,
    /// Count of writer tasks actually spawned (used by tests to verify `subscribe` spawns zero).
    writers_spawned: Arc<AtomicU64>,
}

fn safe(id: &str) -> String {
    id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect()
}

impl Logs {
    pub fn new(dir: PathBuf, max_bytes: u64) -> Self {
        Self::with_limits(dir, max_bytes, DEFAULT_IDLE_GRACE, MAX_DIGEST_CHUNKS)
    }

    /// Creates a `Logs` handle with a custom idle-placeholder grace duration (used in tests).
    pub fn with_idle_grace(dir: PathBuf, max_bytes: u64, idle_grace: Duration) -> Self {
        Self::with_limits(dir, max_bytes, idle_grace, MAX_DIGEST_CHUNKS)
    }

    /// Creates a `Logs` handle with custom idle grace and runaway digest-chunk cap (used in tests).
    pub fn with_limits(dir: PathBuf, max_bytes: u64, idle_grace: Duration, max_digest_chunks: u64) -> Self {
        Self {
            dir,
            max_bytes,
            idle_grace,
            max_digest_chunks,
            live: Arc::default(),
            ending: Arc::default(),
            reaper_running: Arc::new(AtomicBool::new(false)),
            writers_spawned: Arc::new(AtomicU64::new(0)),
        }
    }

    fn job_dir(&self, job: &str) -> PathBuf {
        let j = safe(job);
        let shard = j.get(j.len().saturating_sub(2)..).unwrap_or("00").to_owned();
        self.dir.join(shard).join(j)
    }

    fn step_path(&self, job: &str, idx: u32) -> PathBuf {
        self.job_dir(job).join(format!("{idx}.log"))
    }

    fn times_path(&self, job: &str, idx: u32) -> PathBuf {
        self.job_dir(job).join(format!("{idx}.times"))
    }

    fn digests_path(&self, job: &str, idx: u32) -> PathBuf {
        self.job_dir(job).join(format!("{idx}.digests"))
    }

    /// Returns job `job`'s live entry, creating a lightweight placeholder (NO writer task spawned)
    /// if none exists yet.
    fn live_entry(&self, job: &str) -> Arc<Live> {
        if let Some(live) = self.live.load().get(job) {
            return Arc::clone(live);
        }
        let made = Arc::new(Live::new());
        self.live.update(|m| Arc::clone(m.entry(job.to_owned()).or_insert_with(|| Arc::clone(&made))))
    }

    /// Returns job `job`'s live entry with an active writer task, lazily spawning the writer on
    /// first actual write (`append`/`step`).
    fn live_with_writer(&self, job: &str) -> Arc<Live> {
        loop {
            let live = self.live_entry(job);
            match live.state.load(Ordering::Acquire) {
                STATE_WRITING => return live,
                STATE_IDLE => {
                    if live.state.compare_exchange(STATE_IDLE, STATE_WRITING, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                        if let Ok((to_write, going)) = live.pending_writer.pop() {
                            self.writers_spawned.fetch_add(1, Ordering::Relaxed);
                            drop(crate::rt::spawn(writer(
                                self.clone(),
                                job.to_owned(),
                                to_write,
                                Arc::clone(&live.feed),
                                going,
                                live.done.clone(),
                            )));
                        }
                        return live;
                    }
                }
                STATE_REAPING => std::hint::spin_loop(),
                STATE_REAPED | STATE_FINISHED => continue,
                _ => continue,
            }
        }
    }

    /// Schedules the single coalesced idle placeholder reaper if not already running.
    fn ensure_reaper(&self) {
        if self.reaper_running.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            let logs = self.clone();
            drop(crate::rt::spawn(async move {
                logs.reaper_loop().await;
            }));
        }
    }

    #[allow(clippy::disallowed_methods)] // coalesced periodic reaper for writer-less idle placeholders
    async fn reaper_loop(&self) {
        let step = (self.idle_grace / 2).clamp(Duration::from_millis(5), Duration::from_secs(10));
        loop {
            crate::rt::sleep(step).await;
            self.reap_idle_once();
            let has_placeholder = self
                .live
                .load()
                .values()
                .any(|l| matches!(l.state.load(Ordering::Acquire), STATE_IDLE | STATE_REAPING));
            if !has_placeholder {
                self.reaper_running.store(false, Ordering::Release);
                if self
                    .live
                    .load()
                    .values()
                    .any(|l| matches!(l.state.load(Ordering::Acquire), STATE_IDLE | STATE_REAPING))
                    && self.reaper_running.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok()
                {
                    continue;
                }
                break;
            }
        }
    }

    /// Reaps writer-less placeholder entries in `live` that have 0 active subscribers and have been
    /// idle for at least `self.idle_grace`. Uses `STATE_IDLE -> STATE_REAPING -> STATE_REAPED`
    /// with a post-CAS re-check (rolling back to `STATE_IDLE` if a subscriber arrived concurrently).
    fn reap_idle_once(&self) {
        let now_ms = crate::util::now_ms();
        let grace_ms = i64::try_from(self.idle_grace.as_millis()).unwrap_or(i64::MAX);
        let stale: Vec<(String, Arc<Live>)> = self
            .live
            .load()
            .iter()
            .filter(|(_, l)| {
                l.state.load(Ordering::Acquire) == STATE_IDLE
                    && l.feed.receiver_count() == 0
                    && now_ms.saturating_sub(l.touched_ms.load(Ordering::Acquire)) >= grace_ms
            })
            .map(|(k, l)| (k.clone(), Arc::clone(l)))
            .collect();
        for (job, live) in stale {
            if live.state.compare_exchange(STATE_IDLE, STATE_REAPING, Ordering::AcqRel, Ordering::Acquire).is_err() {
                continue;
            }
            // Total-order fence pairs with `subscribe()` updating `touched_ms` + `feed.subscribe()`
            // before observing `state`: if a subscriber arrived concurrently, roll back to IDLE.
            fence(Ordering::SeqCst);
            let check_ms = crate::util::now_ms();
            let still_idle = live.feed.receiver_count() == 0
                && check_ms.saturating_sub(live.touched_ms.load(Ordering::Acquire)) >= grace_ms;
            if !still_idle {
                live.state.store(STATE_IDLE, Ordering::Release);
                continue;
            }
            let _ = live.pending_writer.pop();
            // Remove from `live` BEFORE publishing `STATE_REAPED` so concurrent callers always
            // observe a clean map entry once they see `STATE_REAPED`.
            self.live.update(|m| {
                if m.get(&job).is_some_and(|l| Arc::ptr_eq(l, &live)) {
                    m.remove(&job);
                }
            });
            live.state.store(STATE_REAPED, Ordering::Release);
        }
    }

    /// `w` to job `job`'s writer, written in its turn.
    fn send(&self, job: &str, w: Write) {
        let live = self.live_with_writer(job);
        live.touched_ms.store(crate::util::now_ms(), Ordering::Relaxed);
        // Refused only once every holder of its entry is gone, which this one isn't.
        let _ = live.writes.try_send(w);
    }

    /// Append output for a step. Never fails the caller: disk errors are logged and the data still
    /// reaches live viewers.
    pub fn append(&self, job: &str, idx: u32, data: &[u8]) {
        self.put(job, idx, data, true, None);
    }

    /// Output kiln copies into a step's log from elsewhere (a reused step's, from its source leg,
    /// W24-R07): kept and shown as [`Logs::append`] keeps it, and noted as no chunk of the leg's,
    /// which it wasn't taken from, so the leg's log checks against what the leg itself sent
    /// (docs/ci.md W27-R05).
    pub fn append_copy(&self, job: &str, idx: u32, data: &[u8]) {
        self.put(job, idx, data, false, None);
    }

    /// [`Logs::append`], waited for until it's written: the hub's loop takes its runners' chunks so, a
    /// busy disk holding up its next message, never its shard.
    pub async fn append_written(&self, job: &str, idx: u32, data: &[u8]) {
        let (tx, rx) = futures::channel::oneshot::channel();
        self.put(job, idx, data, true, Some(tx));
        let _ = rx.await;
    }

    /// `data` appended to step `idx`'s log, and noted as a chunk its leg sent when it's `taken`: sent to the
    /// job's writer, `written` told once it's written.
    fn put(&self, job: &str, idx: u32, data: &[u8], taken: bool, written: Option<futures::channel::oneshot::Sender<()>>) {
        crate::metrics::global().log_bytes.add(data.len() as u64);
        self.send(job, Write::Put { idx, data: Bytes::copy_from_slice(data), taken, written });
    }

    pub fn step(&self, job: &str, idx: u32, status: &'static str) {
        self.send(job, Write::Step { idx, status });
    }

    /// The job is over: its writer closes its files and tells its viewers once what was sent before is
    /// written, and what reads it waits for that. If no writer was ever spawned (subscriber-only
    /// placeholder), retires immediately as `STATE_FINISHED` and notifies viewers `End` without
    /// spawning a writer task.
    pub fn finish(&self, job: &str) {
        let Some(live) = self.live.load().get(job).cloned() else { return };
        loop {
            match live.state.load(Ordering::Acquire) {
                STATE_IDLE => {
                    if live.state.compare_exchange(STATE_IDLE, STATE_FINISHED, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                        let _ = live.pending_writer.pop();
                        self.live.update(|m| {
                            if m.get(job).is_some_and(|l| Arc::ptr_eq(l, &live)) {
                                m.remove(job);
                            }
                        });
                        live.feed.send(LogEvent::End);
                        return;
                    }
                }
                STATE_REAPING => std::hint::spin_loop(),
                STATE_REAPED | STATE_FINISHED => {
                    live.feed.send(LogEvent::End);
                    return;
                }
                STATE_WRITING => {
                    // Ending before it's no longer live: a read in between waits for its writer either way.
                    self.ending.update(|m| m.insert(job.to_owned(), live.done.clone()));
                    self.live.update(|m| {
                        if m.get(job).is_some_and(|l| Arc::ptr_eq(l, &live)) {
                            m.remove(job);
                        }
                    });
                    let _ = live.writes.try_send(Write::End);
                    return;
                }
                _ => return,
            }
        }
    }

    /// Waits until what was sent to job `job`'s writer before this is written: at once when it has none
    /// (it's neither live nor ending, or is a subscriber-only placeholder with no writer).
    async fn written(&self, job: &str) {
        let live = self.live.load().get(job).cloned();
        if let Some(live) = live
            && live.state.load(Ordering::Acquire) == STATE_WRITING
        {
            let (tx, rx) = futures::channel::oneshot::channel();
            if live.writes.try_send(Write::Flush(tx)).is_ok() {
                let _ = rx.await;
            }
            return;
        }
        self.after_ending(job, None).await;
    }

    /// Waits for the writer of job `job` that's ending, when one is, unless it's `mine`.
    async fn after_ending(&self, job: &str, mine: Option<&crate::memory::queue::Receiver<()>>) {
        let ending = self.ending.load().get(job).cloned();
        if let Some(done) = ending.filter(|d| mine.is_none_or(|m| !d.same_channel(m))) {
            // Never sent on: it ends as its writer goes.
            let _ = done.recv().await;
        }
    }

    /// Records a single chunk digest line in `<step>.digests` up to `self.max_digest_chunks`,
    /// preserving full W27-R05 cryptographic verification for normal capped logs while protecting
    /// disk space from pathological runaway floods (>1M chunks).
    fn record_digest_piece(&self, job: &str, files: &mut Files, idx: u32, path: &Path, p: &kiln_ci::logs::Piece) {
        let count = files.digest_chunks.entry(idx).or_insert(0);
        if *count >= self.max_digest_chunks {
            if *count == self.max_digest_chunks {
                *count = count.saturating_add(1);
                tracing::warn!(job, step = idx, limit = self.max_digest_chunks, "step digest chunk limit reached; stopping .digests growth for runaway job");
            }
            return;
        }
        *count = count.saturating_add(1);
        note_piece(files, idx, path, p);
    }

    /// A batch of writes to job `job`'s `files`, in order (on the blocking pool): what it tells, in order.
    fn write(&self, job: &str, files: &mut Files, batch: Vec<Write>) -> Vec<Told> {
        let mut told = Vec::with_capacity(batch.len());
        for w in batch {
            match w {
                Write::Put { idx, data, taken, written } => {
                    if let Some(e) = self.write_piece(job, files, idx, data, taken) {
                        told.push(Told::Viewers(e));
                    }
                    if let Some(w) = written {
                        told.push(Told::Written(w));
                    }
                }
                Write::Step { idx, status } => {
                    if status != "running" {
                        files.files.remove(&idx);
                        files.times.remove(&idx);
                        files.digests.remove(&idx);
                        files.digest_chunks.remove(&idx);
                    }
                    told.push(Told::Viewers(LogEvent::Step { idx, status }));
                }
                Write::Flush(w) => told.push(Told::Written(w)),
                Write::End => {
                    files.files.clear();
                    files.times.clear();
                    files.digests.clear();
                    files.digest_chunks.clear();
                    told.push(Told::Viewers(LogEvent::End));
                }
            }
        }
        told
    }

    /// A piece of step `idx`'s log written (the cap's notice in its place once it would pass the cap, and
    /// nothing after), noted by its digest when it's `taken` (W27-R05, bounded by `max_digest_chunks`),
    /// and when it came: what its viewers are told.
    fn write_piece(&self, job: &str, live: &mut Files, idx: u32, data: Bytes, taken: bool) -> Option<LogEvent> {
        let path = self.step_path(job, idx);
        let times_path = self.times_path(job, idx);
        let digests_path = self.digests_path(job, idx);
        let max = self.max_bytes;
        let notice: &'static [u8] = b"\r\n\x1b[33m[kiln] log size limit reached; further output discarded\x1b[0m\r\n";
        // The chunk as the leg sent it, kept by its digest even past the cap (W27-R05) up to the
        // hard runaway safety ceiling `max_digest_chunks`.
        let (len, digest) = (data.len() as u64, kiln_ci::logs::digest(&data));
        if live.truncated {
            if taken {
                self.record_digest_piece(job, live, idx, &digests_path, &kiln_ci::logs::Piece { at: None, len, digest });
            }
            return None;
        }
        let (chunk, truncate_now) = if live.bytes + data.len() as u64 > max { (Bytes::from_static(notice), true) } else { (data, false) };
        live.bytes += chunk.len() as u64;
        live.truncated = truncate_now;
        let file = match live.files.entry(idx) {
            std::collections::hash_map::Entry::Occupied(o) => Some(o.into_mut()),
            std::collections::hash_map::Entry::Vacant(v) => {
                let opened = path.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| std::fs::OpenOptions::new().create(true).append(true).open(&path));
                match opened {
                    Ok(f) => Some(v.insert(f)),
                    Err(e) => {
                        tracing::warn!(error = %e, path = %path.display(), "cannot open log");
                        None
                    }
                }
            }
        };
        // Where this piece starts in the step's log (whatever else wrote to it, a retry's mark), noted
        // with when it came once it's written.
        let at = file.as_ref().and_then(|f| f.metadata().ok()).map(|m| m.len());
        let wrote = match file {
            Some(f) => match f.write_all(&chunk) {
                Ok(()) => true,
                Err(e) => {
                    tracing::warn!(error = %e, "log write failed");
                    false
                }
            },
            None => false,
        };
        if taken {
            let kept = (!truncate_now && wrote).then_some(at).flatten();
            self.record_digest_piece(job, live, idx, &digests_path, &kiln_ci::logs::Piece { at: kept, len, digest });
        }
        // A piece that holds no bytes holds no line: nothing to note.
        if let (true, Some(at), false) = (wrote, at, chunk.is_empty()) {
            let times = match live.times.entry(idx) {
                std::collections::hash_map::Entry::Occupied(o) => Some(o.into_mut()),
                std::collections::hash_map::Entry::Vacant(v) => match std::fs::OpenOptions::new().create(true).append(true).open(&times_path) {
                    Ok(f) => Some(v.insert(f)),
                    Err(e) => {
                        tracing::warn!(error = %e, path = %times_path.display(), "cannot open log times");
                        None
                    }
                },
            };
            if let Some(t) = times
                && let Err(e) = writeln!(t, "{at} {}", crate::util::now_ms())
            {
                tracing::warn!(error = %e, "log times write failed");
            }
        }
        Some(LogEvent::Data { idx, data: chunk })
    }

    /// Subscribe to a job's live output. Subscribe *before* reading the backlog so nothing falls
    /// in between (viewers may see a few bytes twice at the seam, never miss any).
    ///
    /// Never spawns a `writer` task (avoiding leaked permanent tasks on nonexistent or finished
    /// jobs): if the job is already ending or finished, returns a closed subscription immediately;
    /// otherwise subscribes to a lightweight placeholder reaped automatically once idle with 0
    /// subscribers.
    pub fn subscribe(&self, job: &str) -> crate::memory::ring::Subscription<LogEvent> {
        if self.ending.load().contains_key(job) && !self.live.load().contains_key(job) {
            return closed_subscription();
        }
        loop {
            let live = self.live_entry(job);
            live.touched_ms.store(crate::util::now_ms(), Ordering::Release);
            let sub = live.feed.subscribe();
            // Total-order fence pairs with `reap_idle_once()` transitioning `IDLE -> REAPING`
            // before re-checking `receiver_count()` and `touched_ms`.
            fence(Ordering::SeqCst);
            let mut st = live.state.load(Ordering::Acquire);
            while st == STATE_REAPING {
                std::hint::spin_loop();
                st = live.state.load(Ordering::Acquire);
            }
            match st {
                STATE_IDLE => {
                    self.ensure_reaper();
                    return sub;
                }
                STATE_WRITING => return sub,
                STATE_FINISHED => {
                    drop(sub);
                    return closed_subscription();
                }
                STATE_REAPED => {
                    drop(sub);
                    if self.ending.load().contains_key(job) {
                        return closed_subscription();
                    }
                    continue;
                }
                _ => {
                    drop(sub);
                    return closed_subscription();
                }
            }
        }
    }

    pub fn is_live(&self, job: &str) -> bool {
        self.live.load().contains_key(job)
    }

    pub async fn read(&self, job: &str, idx: u32) -> Vec<u8> {
        self.written(job).await;
        let p = self.step_path(job, idx);
        crate::rt::blocking(move || std::fs::read(p).unwrap_or_default()).await.unwrap_or_default()
    }

    /// When each piece of a step's log arrived, oldest first: its byte offset in the log and unix
    /// ms. A log written before kiln noted them has none.
    pub async fn times(&self, job: &str, idx: u32) -> Vec<(u64, i64)> {
        self.written(job).await;
        let p = self.times_path(job, idx);
        crate::rt::blocking(move || std::fs::read_to_string(p).map(|s| times_of(&s)).unwrap_or_default()).await.unwrap_or_default()
    }

    /// Each attempt's pieces of a step's log, oldest first, as `<step>.digests` keeps them: a log
    /// written before kiln kept them has one attempt of none.
    pub async fn pieces(&self, job: &str, idx: u32) -> Vec<Vec<kiln_ci::logs::Piece>> {
        self.written(job).await;
        let p = self.digests_path(job, idx);
        crate::rt::blocking(move || std::fs::read_to_string(p).map(|s| kiln_ci::logs::parse(&s)).unwrap_or_else(|_| kiln_ci::logs::parse("")))
            .await
            .unwrap_or_else(|_| kiln_ci::logs::parse(""))
    }

    /// The steps of `job` whose chunks kiln keeps by digest (a `<step>.digests` beside each log), in
    /// order: each step its leg sent a log of since kiln kept digests.
    pub async fn kept_steps(&self, job: &str) -> Vec<u32> {
        self.written(job).await;
        let dir = self.job_dir(job);
        crate::rt::blocking(move || {
            let mut steps: Vec<u32> = std::fs::read_dir(&dir).into_iter().flatten().flatten().filter_map(|e| e.file_name().to_str()?.strip_suffix(".digests")?.parse().ok()).collect();
            steps.sort_unstable();
            steps
        })
        .await
        .unwrap_or_default()
    }

    /// A step's log as kiln keeps it against `signed`, the chain its leg signed for its latest
    /// attempt (docs/ci.md W27-R05).
    pub async fn check(&self, job: &str, idx: u32, signed: &kiln_ci::logs::Chain) -> kiln_ci::logs::Verdict {
        let log = self.read(job, idx).await;
        let pieces = self.pieces(job, idx).await;
        kiln_ci::logs::check(&log, pieces.last().map(Vec::as_slice).unwrap_or_default(), signed)
    }

    /// The last `max` bytes of a step's log on disk (all of it when it's shorter).
    pub async fn tail(&self, job: &str, idx: u32, max: u64) -> Vec<u8> {
        self.written(job).await;
        let p = self.step_path(job, idx);
        crate::rt::blocking(move || tail_of(&p, max).unwrap_or_default()).await.unwrap_or_default()
    }

    /// A line after what a step's log holds, where one attempt ends and the next begins: a job
    /// retried in place keeps its logs (docs/ci.md W05-R28). Written to the file only; a step
    /// with no log yet gets none.
    pub async fn mark(&self, job: &str, idx: u32, line: &str) {
        self.written(job).await;
        let path = self.step_path(job, idx);
        let digests = self.digests_path(job, idx);
        let text = format!("\r\n\x1b[33m[kiln] {line}\x1b[0m\r\n");
        let boundary = kiln_ci::logs::boundary(line);
        let r = crate::rt::blocking(move || -> std::io::Result<()> {
            if std::fs::metadata(&path).map_or(0, |m| m.len()) == 0 {
                return Ok(());
            }
            std::fs::OpenOptions::new().append(true).open(&path)?.write_all(text.as_bytes())?;
            // The next attempt's pieces start after it: each attempt is a leg of its own.
            match std::fs::OpenOptions::new().append(true).open(&digests) {
                Ok(mut f) => writeln!(f, "{boundary}"),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            }
        })
        .await;
        if let Ok(Err(e)) | Err(e) = r.map_err(|e| std::io::Error::other(format!("{e:#}"))) {
            tracing::warn!(error = %e, job, "a retry's mark in the log failed");
        }
    }

    /// Size of the backlog already on disk (for the UI's "download" affordance).
    pub async fn size(&self, job: &str, idx: u32) -> u64 {
        self.written(job).await;
        let p = self.step_path(job, idx);
        crate::rt::blocking(move || std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)).await.unwrap_or(0)
    }

    pub async fn remove(&self, jobs: Vec<String>) {
        let dirs: Vec<PathBuf> = jobs.iter().map(|j| self.job_dir(j)).collect();
        let r = crate::rt::blocking(move || {
            for d in dirs {
                if let Err(e) = std::fs::remove_dir_all(&d)
                    && e.kind() != std::io::ErrorKind::NotFound
                {
                    tracing::warn!(error = %e, dir = %d.display(), "log prune failed");
                }
            }
        })
        .await;
        if let Err(e) = r {
            tracing::warn!(error = %e, "log prune task failed");
        }
    }
}

/// A live job's writer ([`Live::writes`]): it alone holds the job's files, writing what it's sent in
/// order, a batch at a time on the blocking pool, and telling the job's viewers what's written, until
/// the job's entry and every holder of it are gone. A previous attempt's writer of the job still
/// writing (a retry in place), it goes after that one.
async fn writer(logs: Logs, job: String, to_write: crate::memory::queue::Receiver<Write>, viewers: Arc<crate::memory::ring::Ring<LogEvent>>, going: crate::memory::queue::Sender<()>, done: crate::memory::queue::Receiver<()>) {
    logs.after_ending(&job, Some(&done)).await;
    let mut files = Some(Files::default());
    while let Ok(first) = to_write.recv().await {
        let mut batch = vec![first];
        while batch.len() < FEED {
            let Ok(w) = to_write.try_recv() else { break };
            batch.push(w);
        }
        let Some(mut held) = files.take() else { break };
        let (l, j) = (logs.clone(), job.clone());
        let Ok((back, told)) = crate::rt::blocking(move || {
            let told = l.write(&j, &mut held, batch);
            (held, told)
        })
        .await
        else {
            // The blocking pool is gone: the server's going.
            break;
        };
        files = Some(back);
        for t in told {
            match t {
                Told::Viewers(e) => viewers.send(e),
                Told::Written(w) => {
                    let _ = w.send(());
                }
            }
        }
    }
    drop(files);
    logs.ending.update(|m| {
        if m.get(&job).is_some_and(|d| d.same_channel(&done)) {
            m.remove(&job);
        }
    });
    drop(going);
}

/// Notes the leg's chunk `p` in its step's `<step>.digests` (opened once, kept open while the step
/// writes). Never fails the caller: a disk error is logged.
fn note_piece(live: &mut Files, idx: u32, path: &Path, p: &kiln_ci::logs::Piece) {
    let file = match live.digests.entry(idx) {
        std::collections::hash_map::Entry::Occupied(o) => Some(o.into_mut()),
        std::collections::hash_map::Entry::Vacant(v) => match path.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| std::fs::OpenOptions::new().create(true).append(true).open(path)) {
            Ok(f) => Some(v.insert(f)),
            Err(e) => {
                tracing::warn!(error = %e, path = %path.display(), "cannot open log digests");
                None
            }
        },
    };
    if let Some(f) = file
        && let Err(e) = writeln!(f, "{}", kiln_ci::logs::line(p))
    {
        tracing::warn!(error = %e, "log digests write failed");
    }
}

/// `<step>.times` read: a line each, its offset and its ms; a line torn by a crash is left out.
fn times_of(s: &str) -> Vec<(u64, i64)> {
    s.lines()
        .filter_map(|l| {
            let (at, ms) = l.split_once(' ')?;
            Some((at.parse().ok()?, ms.parse().ok()?))
        })
        .collect()
}

/// [`Logs::tail`]'s read, from where the last `max` bytes start.
fn tail_of(p: &std::path::Path, max: u64) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(p)?;
    let len = f.metadata()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(max)))?;
    let mut out = Vec::new();
    f.take(max).read_to_end(&mut out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Goal 11, plan 01a1a87b2e56 step 3: a live job's feed is bounded in bytes as well as in pieces, on
    /// `/metrics` as the log feeds'; a piece weighs its bytes; and its viewers get every piece in order
    /// while they keep up.
    #[test]
    fn g11_s3_a_live_jobs_feed_is_bounded_in_bytes() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let logs = Logs::new(dir.path().to_path_buf(), 1 << 30);
            let mut rx = logs.subscribe("job1");
            let bound = FEED * crate::memory::ring::place::<LogEvent>() + FEED_BYTES;
            anyhow::ensure!(logs.live_entry("job1").feed.bound() == bound);
            anyhow::ensure!(crate::memory::owners::LOG_FEEDS.bound().is_some_and(|b| b >= bound));
            let piece = |n: usize| LogEvent::Data { idx: 0, data: Bytes::from(vec![0u8; n]) };
            use crate::memory::queue::Weigh as _;
            anyhow::ensure!(piece(crate::proto::LOG_CHUNK).weight() - piece(0).weight() == crate::proto::LOG_CHUNK);
            for n in 0..3u8 {
                logs.append("job1", 0, &[n; 100]);
            }
            logs.finish("job1");
            let mut got = Vec::new();
            while let Ok(ev) = rx.recv().await {
                match ev {
                    LogEvent::Data { data, .. } => got.push(data.first().copied()),
                    LogEvent::End => break,
                    LogEvent::Step { .. } => {}
                }
            }
            anyhow::ensure!(got == vec![Some(0), Some(1), Some(2)], "{got:?}");
            Ok(())
        })
    }

    #[test]
    fn append_tail_and_cap() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
        let dir = tempfile::tempdir()?;
        let logs = Logs::new(dir.path().to_path_buf(), 16);
        let mut rx = logs.subscribe("job1");
        logs.append("job1", 0, b"hello ");
        logs.append("job1", 0, b"world");
        logs.append("job1", 0, b"this exceeds the cap");
        logs.append("job1", 0, b"dropped");
        logs.finish("job1");
        let on_disk = logs.read("job1", 0).await;
        assert!(on_disk.starts_with(b"hello world"));
        assert!(String::from_utf8_lossy(&on_disk).contains("limit reached"));
        // Its end, for what a failed step lacked (toolfix): the last bytes, or all of a short one.
        assert_eq!(Some(logs.tail("job1", 0, 5).await.as_slice()), on_disk.get(on_disk.len().saturating_sub(5)..));
        assert_eq!(logs.tail("job1", 0, 1 << 20).await, on_disk);
        assert!(logs.tail("job2", 0, 5).await.is_empty());
        let mut n = 0;
        while let Ok(ev) = rx.recv().await {
            n += 1;
            if matches!(ev, LogEvent::End) {
                break;
            }
        }
        assert_eq!(n, 4);
        Ok(())
    })
    }

    /// W27-R05: each chunk is recorded by digest even past `max_bytes`, so a capped log still
    /// verifies cryptographically against the chain the leg signed (`Verdict::Verified`), while
    /// tampering on disk, differing content, or missing chunks are caught.
    #[test]
    fn w27_r05_the_server_keeps_each_chunk_by_digest_past_its_cap() -> anyhow::Result<()> {
        use kiln_ci::logs::{Chain, Verdict};
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let logs = Logs::new(dir.path().to_path_buf(), 24);
            let sent: [&[u8]; 4] = [b"$ cargo test\n", b"ok 1\n", b"this crosses the cap\n", b"dropped\n"];
            for c in sent {
                logs.append("job1", 0, c);
            }
            logs.step("job1", 0, "success");
            let [first, second, _, _] = sent;
            let signed = Chain::of(sent);
            let kept = (first.len() + second.len()) as u64;
            // All 4 per-chunk digests are preserved (2 kept + 2 dropped), verifying cleanly!
            assert_eq!(logs.pieces("job1", 0).await.first().map(Vec::len), Some(4));
            assert_eq!(logs.check("job1", 0, &signed).await, Verdict::Verified { kept, dropped: 2 });
            assert_eq!(logs.check("job1", 0, &Chain::of([first, b"ok 2\n".as_slice()])).await, Verdict::Differs);
            let mut more = signed;
            more.push(b"never arrived\n");
            assert_eq!(logs.check("job1", 0, &more).await, Verdict::Incomplete { have: 4, want: 5 });
            let path = logs.step_path("job1", 0);
            let mut on_disk = std::fs::read(&path)?;
            if let Some(b) = on_disk.get_mut(first.len() + 1) {
                *b ^= 0x20;
            }
            std::fs::write(&path, &on_disk)?;
            assert_eq!(logs.check("job1", 0, &signed).await, Verdict::Altered { piece: 1, at: first.len() as u64 });
            // A retry in place: its pieces are the next attempt's, checked against its own chain.
            let logs = Logs::new(dir.path().to_path_buf(), 1 << 20);
            logs.append("job2", 0, b"attempt one\n");
            logs.step("job2", 0, "failure");
            logs.mark("job2", 0, "attempt 2").await;
            logs.append("job2", 0, b"attempt two\n");
            logs.finish("job2");
            let attempts = logs.pieces("job2", 0).await;
            assert_eq!(attempts.iter().map(Vec::len).collect::<Vec<_>>(), vec![1, 1]);
            let second_attempt = Chain::of([b"attempt two\n".as_slice()]);
            assert_eq!(logs.check("job2", 0, &second_attempt).await, Verdict::Verified { kept: 12, dropped: 0 });
            assert_eq!(logs.check("job2", 0, &Chain::of([b"attempt one\n".as_slice()])).await, Verdict::Differs);
            // A log from before kiln kept digests has no pieces: a signed chain finds none of it.
            assert_eq!(logs.check("job3", 0, &signed).await, Verdict::Incomplete { have: 0, want: 4 });
            Ok(())
        })
    }

    #[test]
    fn digests_respect_runaway_chunk_ceiling_while_normal_capped_logs_verify() -> anyhow::Result<()> {
        use kiln_ci::logs::{Chain, Verdict};
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let logs = Logs::with_limits(dir.path().to_path_buf(), 16, DEFAULT_IDLE_GRACE, 64);
            // Normal capped log well under max_digest_chunks verifies cryptographically.
            let mut chain = Chain::new();
            for i in 0..10u32 {
                let line = format!("normal line {i:02}\n");
                chain.push(line.as_bytes());
                logs.append("normal-capped", 0, line.as_bytes());
            }
            logs.finish("normal-capped");
            assert!(matches!(logs.check("normal-capped", 0, &chain).await, Verdict::Verified { dropped: d, .. } if d > 0));

            // Runaway job exceeding max_digest_chunks (= 64) stops growing .digests cleanly.
            for i in 0..500u32 {
                let line = format!("flood line {i:04} exceeds cap\n");
                logs.append("runaway", 0, line.as_bytes());
            }
            logs.finish("runaway");
            let pieces = logs.pieces("runaway", 0).await;
            let attempt = pieces.first().ok_or_else(|| anyhow::anyhow!("missing attempt"))?;
            assert_eq!(attempt.len(), 64, "runaway .digests must cap cleanly at max_digest_chunks=64");
            Ok(())
        })
    }

    #[test]
    fn subscribe_reap_and_finish_races_never_recreate_zombie_placeholders() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let logs = Logs::with_idle_grace(dir.path().to_path_buf(), 1 << 20, Duration::ZERO);
            // 1. Reaping while a subscriber holds an active feed must roll back cleanly (never drop live sub).
            let mut rx = logs.subscribe("held-job");
            logs.reap_idle_once();
            assert!(logs.is_live("held-job"), "entry with active subscriber must not be reaped");
            logs.append("held-job", 0, b"still alive\n");
            logs.finish("held-job");
            let mut got_data = false;
            let mut got_end = false;
            while let Ok(ev) = rx.recv().await {
                match ev {
                    LogEvent::Data { data, .. } if data.as_ref() == b"still alive\n" => got_data = true,
                    LogEvent::End => {
                        got_end = true;
                        break;
                    }
                    _ => {}
                }
            }
            assert!(got_data && got_end, "subscriber must observe data and End");

            // 2. Concurrent subscribe + finish + reap stress across threads must leave zero zombies.
            let logs_shared = logs.clone();
            let t1 = std::thread::spawn({
                let l = logs_shared.clone();
                move || {
                    for i in 0..200 {
                        let sub = l.subscribe(&format!("race-{i}"));
                        drop(sub);
                    }
                }
            });
            let t2 = std::thread::spawn({
                let l = logs_shared.clone();
                move || {
                    for i in 0..200 {
                        l.finish(&format!("race-{i}"));
                        l.reap_idle_once();
                    }
                }
            });
            let _ = t1.join();
            let _ = t2.join();
            logs.reap_idle_once();
            assert!(logs.live.load().is_empty(), "all idle/finished race entries must be cleaned up, left: {}", logs.live.load().len());
            assert_eq!(logs.writers_spawned.load(Ordering::Relaxed), 1, "only held-job wrote data");
            Ok(())
        })
    }

    #[test]
    #[allow(clippy::disallowed_methods)] // waits for short test idle-grace reap window
    fn subscribe_does_not_leak_writer_tasks_and_reaps_idle_placeholders() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let logs = Logs::with_idle_grace(dir.path().to_path_buf(), 1 << 20, Duration::from_millis(25));
            // Subscribing to many nonexistent/finished jobs must spawn ZERO writer tasks.
            for i in 0..50 {
                let sub = logs.subscribe(&format!("ghost-{i}"));
                drop(sub);
            }
            assert_eq!(logs.writers_spawned.load(Ordering::Relaxed), 0, "subscribe must never spawn a writer task");
            // Wait past idle grace: every 0-subscriber placeholder must be reaped cleanly.
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while !logs.live.load().is_empty() && std::time::Instant::now() < deadline {
                crate::rt::sleep(Duration::from_millis(10)).await;
            }
            assert!(logs.live.load().is_empty(), "idle placeholders must be reaped, remaining: {}", logs.live.load().len());
            // A subscriber held open while a real job finishes without ever writing still receives End cleanly.
            let mut rx = logs.subscribe("silent-job");
            logs.finish("silent-job");
            assert!(matches!(rx.recv().await, Ok(LogEvent::End)));
            assert_eq!(logs.writers_spawned.load(Ordering::Relaxed), 0, "finish without writes must not spawn a writer");
            // Only an actual write spawns a writer task.
            logs.append("real-job", 0, b"hi\n");
            logs.finish("real-job");
            assert_eq!(logs.writers_spawned.load(Ordering::Relaxed), 1);
            assert_eq!(logs.read("real-job", 0).await, b"hi\n");
            Ok(())
        })
    }

    /// W27-R05: what kiln copies into a step's log (a reused step's, from its source leg) is kept
    /// and read as the rest is, and is no chunk of the leg's: the step's log checks against what the
    /// leg itself sent, and the steps kept by digest are those the leg sent a log of.
    #[test]
    fn w27_r05_a_copy_kiln_makes_is_kept_and_no_chunk_of_the_legs() -> anyhow::Result<()> {
        use kiln_ci::logs::{Chain, Verdict};
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let logs = Logs::new(dir.path().to_path_buf(), 1 << 20);
            let note: &[u8] = b"memo: reused from run #1\n";
            logs.append_copy("job1", 0, b"built 1 as 7f3a\n");
            logs.append("job1", 0, note);
            logs.append_copy("job1", 1, b"tested\n");
            logs.finish("job1");
            assert_eq!(logs.read("job1", 0).await, [b"built 1 as 7f3a\n".as_slice(), note].concat());
            assert_eq!(logs.check("job1", 0, &Chain::of([note])).await, Verdict::Verified { kept: note.len() as u64, dropped: 0 });
            assert_eq!(logs.kept_steps("job1").await, [0]);
            Ok(())
        })
    }

    /// Goal 5, plan 01a1a59c2aae step 2: a live job's files have one writer, so what threads append to
    /// one step at once (four, as many as `crate::rcu`'s tests race, fifty pieces each) is all written,
    /// each piece whole and each thread's in the order it sent them, a digest a piece, and a read after
    /// the job's end has every byte.
    #[test]
    fn g5_pieces_appended_at_once_are_each_written_whole_by_the_jobs_one_writer() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let logs = Logs::new(dir.path().to_path_buf(), 1 << 20);
            // Its entry and writer made here, on the runtime: the threads' pieces only go to it.
            logs.step("job1", 0, "running");
            let (threads, each) = (4, 50);
            let appenders: Vec<_> = (0..threads)
                .map(|t| {
                    let logs = logs.clone();
                    std::thread::spawn(move || {
                        for i in 0..each {
                            logs.append("job1", 0, format!("[{t}:{i}]\n").as_bytes());
                        }
                    })
                })
                .collect();
            for a in appenders {
                a.join().map_err(|_| anyhow::anyhow!("an appender panicked"))?;
            }
            logs.finish("job1");
            let log = String::from_utf8(logs.read("job1", 0).await)?;
            let lines: Vec<&str> = log.lines().collect();
            anyhow::ensure!(lines.len() == threads * each, "{} lines", lines.len());
            for t in 0..threads {
                let mine: Vec<&str> = lines.iter().copied().filter(|l| l.starts_with(&format!("[{t}:"))).collect();
                let sent: Vec<String> = (0..each).map(|i| format!("[{t}:{i}]")).collect();
                anyhow::ensure!(mine == sent, "thread {t}: {mine:?}");
            }
            anyhow::ensure!(logs.pieces("job1", 0).await.first().map(Vec::len) == Some(threads * each), "a digest a piece");
            Ok(())
        })
    }

    /// Goal 4, plan 01a1a59c2a9c step 5: a live job's writes, on a lock-free queue now (`crate::memory::queue`),
    /// sent from every shard at once, each waited for until it's written as the hub's loop waits for its
    /// runners' chunks: all written, each shard's in the order it sent them, none lost or doubled. Its next
    /// attempt at once (a retry in place) is written after them, its writer waiting for the one ending, and a
    /// read waits for both.
    #[test]
    fn g4_s5_a_live_jobs_writes_from_every_shard_keep_their_order() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let logs = Logs::new(dir.path().to_path_buf(), 1 << 30);
            logs.step("job1", 0, "running");
            let (senders, each) = (8usize, 200usize);
            let mut sending = Vec::new();
            for s in 0..senders {
                let logs = logs.clone();
                sending.push(crate::rt::spawn_spread_joined(async move {
                    for i in 0..each {
                        logs.append_written("job1", 0, format!("[{s}:{i}]\n").as_bytes()).await;
                    }
                }));
            }
            for s in sending {
                s.await.map_err(|_| anyhow::anyhow!("a sender ended before its writes"))?;
            }
            logs.finish("job1");
            logs.append("job1", 0, b"[again]\n");
            logs.finish("job1");
            let log = String::from_utf8(logs.read("job1", 0).await)?;
            let lines: Vec<&str> = log.lines().collect();
            anyhow::ensure!(lines.len() == senders * each + 1, "{} lines of {}", lines.len(), senders * each + 1);
            anyhow::ensure!(lines.last() == Some(&"[again]"), "the next attempt's after the first's: {:?}", lines.last());
            for s in 0..senders {
                let mine: Vec<&str> = lines.iter().copied().filter(|l| l.starts_with(&format!("[{s}:"))).collect();
                let sent: Vec<String> = (0..each).map(|i| format!("[{s}:{i}]")).collect();
                anyhow::ensure!(mine == sent, "shard sender {s}'s, {} of {each}: lost, doubled or out of order", mine.len());
            }
            anyhow::ensure!(!logs.is_live("job1") && logs.ending.load().get("job1").is_none(), "its writers went once they'd written all");
            Ok(())
        })
    }

    /// Plan 01a1856fe81375b1bd1d1d86f270a45b, step 9: each piece of a step's log is noted with
    /// where it starts and when it came, as written, in order; a retry's mark between pieces
    /// moves the next one's offset, and a torn line in the file is left out.
    #[test]
    fn each_piece_of_a_log_is_noted_with_where_it_starts_and_when() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let logs = Logs::new(dir.path().to_path_buf(), 1 << 20);
            let before = crate::util::now_ms();
            logs.append("job1", 0, b"$ cargo clippy\n");
            logs.append("job1", 0, b"    Checking kiln\n");
            logs.mark("job1", 0, "attempt 2").await;
            logs.append("job1", 0, b"done\n");
            logs.append("job1", 1, b"step two\n");
            logs.finish("job1");
            let log = logs.read("job1", 0).await;
            let times = logs.times("job1", 0).await;
            let offsets: Vec<u64> = times.iter().map(|(at, _)| *at).collect();
            let done = log.windows(5).position(|w| w == b"done\n").and_then(|i| u64::try_from(i).ok());
            assert_eq!(offsets, vec![0, 15, done.unwrap_or(u64::MAX)]);
            assert!(times.iter().all(|(_, ms)| *ms >= before) && times.windows(2).all(|w| w.first().map(|a| a.1) <= w.get(1).map(|b| b.1)), "{times:?}");
            assert_eq!(logs.times("job1", 1).await.iter().map(|(at, _)| *at).collect::<Vec<_>>(), vec![0]);
            assert!(logs.times("job2", 0).await.is_empty());
            assert_eq!(times_of("0 1700000000000\n12 17000000\nnot a line\n40"), vec![(0, 1_700_000_000_000), (12, 17_000_000)]);
            Ok(())
        })
    }
}
