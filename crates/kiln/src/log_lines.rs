//! kiln's log lines, written by a thread of their own (goal 9, plan 01a1a87b2cec step 3: nothing on a shard waits on a
//! lock or a blocking call; goal 5's lockless hot path). `tracing_subscriber`'s fmt layer wrote each line from the
//! thread that logged it, under stdout's lock and in a `write(2)` of its own: a shard that logged ("took a custody
//! record", for each runner's record; "reach identity", for each runner's hello) waited for every other thread's line
//! and for whoever reads kiln's output, journald behind a disk that stalls among them.
//!
//! Here the line the layer formats, its format and destination as before (stdout: journald on bare metal, or a
//! [`RotatingFileWriter`] when `--log-file` / `KILN_LOG_FILE` / `[logging] file` is set), is pushed onto a lock-free
//! queue ([`concurrent_queue`]) and the thread writes it. Pushing takes no lock and makes no call: the writer, asleep,
//! is woken once for each line that finds it so ([`Thread::unpark`]), never by a line that finds it writing. A
//! thread's lines keep their order; across threads, their timestamps say it. A line past the queue's bound
//! ([`LINES`], [`LINES_BYTES`]) is let go and counted (`kiln_log_lines_dropped_total`), and the writer says how many as
//! it next writes. As the process ends ([`Writing`]) the writer writes all the queue holds before it stops, and a line
//! made after that is written where it's made; a panicking thread first waits for the lines before its panic's to be
//! written ([`PANIC_FLUSH`]), then writes its own, so a crash's last lines aren't left in a queue.

use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering, fence};
use std::thread::Thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use concurrent_queue::{ConcurrentQueue, PopError, PushError};

use crate::memory::Owner;

/// Lines the queue holds at the most: journald's burst, the lines it takes from a service in one of its rate limit's
/// intervals (`RateLimitBurst=10000` in each `RateLimitIntervalSec=30s`, journald.conf(5)'s defaults). Past that
/// journald drops a service's lines itself, so a queue holding more would hold only lines it drops.
pub const LINES: usize = 10_000;

/// The bytes the queue holds at the most: as much as observe's node keeps waiting of a source's log before it takes
/// no more (`crate::observe::ingest::WAITING_LOG_BYTES`), kiln's own log being one more source of lines waiting to be
/// written.
pub const LINES_BYTES: usize = crate::observe::ingest::WAITING_LOG_BYTES;

/// How long a panicking thread waits for the lines before its panic's to be written, at the most: as long as kiln's
/// supervisor gives a server it stops (`supervise`'s grace, 20 s), the longest kiln waits for a process's last words.
/// A writer that keeps up takes microseconds; one behind a stalled reader holds the panic no longer than this.
pub const PANIC_FLUSH: Duration = Duration::from_secs(20);

/// Default maximum age of an active log file before rotation: 24 hours.
pub const DEFAULT_MAX_AGE: Duration = Duration::from_secs(86_400);

/// Default maximum size of an active log file before rotation: 2 GiB (`2 << 30`).
pub const DEFAULT_MAX_BYTES: u64 = 2_147_483_648;

/// Default maximum number of rotated log files retained (`0` = keep all).
pub const DEFAULT_MAX_FILES: usize = 7;

/// Maximum queued lines drained in one writer batch before flushing and checking log rotation.
const FLUSH_BATCH: usize = 64;

/// Backoff after a log rotation rename failure so persistent disk/permission errors don't hammer
/// the filesystem on every line.
const ROTATE_RETRY_BACKOFF: Duration = if cfg!(test) { Duration::from_millis(50) } else { Duration::from_secs(5) };

/// Minimum interval between stderr notices for repeated log rotation failures.
const ROTATE_ERR_NOTICE_INTERVAL: Duration = Duration::from_secs(60);

/// Rotation policy for [`RotatingFileWriter`]: rotate when `bytes_written >= max_bytes` OR
/// `age >= max_age`, whichever comes first (only while `bytes_written > 0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RotationConfig {
    pub max_age: Duration,
    pub max_bytes: u64,
    pub max_files: usize,
}

impl Default for RotationConfig {
    fn default() -> Self {
        Self { max_age: DEFAULT_MAX_AGE, max_bytes: DEFAULT_MAX_BYTES, max_files: DEFAULT_MAX_FILES }
    }
}

/// Cross-platform rotating log file writer (Linux, macOS, Windows).
///
/// Tracks `bytes_written` (initialized from the existing file's length on open) and the file's
/// age across both monotonic uptime (`opened_mono`) and wall/birth/mtime (`opened_wall`), rotating
/// on size OR age (whichever comes first) while never rotating empty files. Always flushes and
/// drops the active [`File`] handle BEFORE calling [`std::fs::rename`] (mandatory on Windows).
pub struct RotatingFileWriter {
    path: PathBuf,
    cfg: RotationConfig,
    file: Option<File>,
    bytes_written: u64,
    opened_mono: Instant,
    opened_wall: SystemTime,
    rotate_retry_after: Option<Instant>,
    last_err_notice: Option<Instant>,
}

impl RotatingFileWriter {
    /// Opens `path` for appending under `cfg`, rotating immediately if an existing non-empty file
    /// already exceeds `cfg.max_bytes` or `cfg.max_age`.
    pub fn open(path: PathBuf, cfg: RotationConfig) -> std::io::Result<Self> {
        Self::open_at(path, cfg, Instant::now(), SystemTime::now())
    }

    /// Like [`Self::open`] with explicit `(mono, wall)` timestamps (used by deterministic tests).
    pub fn open_at(path: PathBuf, cfg: RotationConfig, mono: Instant, wall: SystemTime) -> std::io::Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let mut bytes_written = 0u64;
        let mut opened_wall = wall;
        let mut rotate_retry_after = None;
        let mut last_err_notice = None;
        if let Ok(meta) = std::fs::metadata(&path) {
            let len = meta.len();
            if len > 0 {
                let started = meta.created().or_else(|_| meta.modified()).unwrap_or(wall);
                let age = wall.duration_since(started).unwrap_or(Duration::ZERO);
                if len >= cfg.max_bytes || age >= cfg.max_age {
                    if let Err(e) = rotate_closed_file(&path, cfg.max_files, wall) {
                        let _ = writeln!(std::io::stderr(), "kiln: startup log rotation failed for {}: {e}", path.display());
                        bytes_written = len;
                        opened_wall = started;
                        rotate_retry_after = Some(mono + ROTATE_RETRY_BACKOFF);
                        last_err_notice = Some(mono);
                    }
                } else {
                    bytes_written = len;
                    opened_wall = started;
                }
            }
        }
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        Ok(Self { path, cfg, file: Some(file), bytes_written, opened_mono: mono, opened_wall, rotate_retry_after, last_err_notice })
    }

    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    pub fn config(&self) -> RotationConfig {
        self.cfg
    }

    fn age_at(&self, mono: Instant, wall: SystemTime) -> Duration {
        let mono_age = mono.saturating_duration_since(self.opened_mono);
        let wall_age = wall.duration_since(self.opened_wall).unwrap_or(Duration::ZERO);
        mono_age.max(wall_age)
    }

    fn should_rotate_at(&self, mono: Instant, wall: SystemTime) -> bool {
        self.bytes_written > 0 && (self.bytes_written >= self.cfg.max_bytes || self.age_at(mono, wall) >= self.cfg.max_age)
    }

    fn note_rotation_error(&mut self, mono: Instant, err: &std::io::Error) {
        self.rotate_retry_after = Some(mono + ROTATE_RETRY_BACKOFF);
        let should_warn = self.last_err_notice.is_none_or(|t| mono.saturating_duration_since(t) >= ROTATE_ERR_NOTICE_INTERVAL);
        if should_warn {
            self.last_err_notice = Some(mono);
            let _ = writeln!(std::io::stderr(), "kiln: log rotation failed for {}: {err}", self.path.display());
        }
    }

    /// Rotates the active file if `bytes_written > 0` and either size or age threshold is reached.
    /// Returns `Ok(true)` if a rotation occurred.
    pub fn maybe_rotate_at(&mut self, mono: Instant, wall: SystemTime) -> std::io::Result<bool> {
        if !self.should_rotate_at(mono, wall) {
            return Ok(false);
        }
        if self.rotate_retry_after.is_some_and(|until| mono < until) {
            return Ok(false);
        }
        // Flush and DROP the open handle BEFORE renaming (mandatory on Windows).
        if let Some(mut f) = self.file.take() {
            let _ = f.flush();
            drop(f);
        }
        if let Err(e) = rotate_closed_file(&self.path, self.cfg.max_files, wall) {
            self.note_rotation_error(mono, &e);
            if let Ok(reopened) = OpenOptions::new().create(true).append(true).open(&self.path) {
                self.file = Some(reopened);
            }
            return Err(e);
        }
        let fresh = OpenOptions::new().create(true).append(true).open(&self.path)?;
        self.file = Some(fresh);
        self.bytes_written = 0;
        self.opened_mono = mono;
        self.opened_wall = wall;
        self.rotate_retry_after = None;
        Ok(true)
    }

    /// Writes `buf` at explicit `(mono, wall)` timestamps, rotating first if the active file is
    /// already non-empty and at/past its threshold.
    pub fn write_at(&mut self, buf: &[u8], mono: Instant, wall: SystemTime) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.should_rotate_at(mono, wall) {
            let _ = self.maybe_rotate_at(mono, wall);
        }
        if self.file.is_none() {
            self.file = Some(OpenOptions::new().create(true).append(true).open(&self.path)?);
        }
        let Some(f) = self.file.as_mut() else {
            return Err(std::io::Error::other("rotating log file unavailable"));
        };
        let n = f.write(buf)?;
        self.bytes_written = self.bytes_written.saturating_add(n as u64);
        Ok(n)
    }

    /// Flushes the active file and rotates if the threshold has been reached.
    pub fn flush_at(&mut self, mono: Instant, wall: SystemTime) -> std::io::Result<()> {
        if let Some(f) = self.file.as_mut() {
            f.flush()?;
        }
        let _ = self.maybe_rotate_at(mono, wall)?;
        Ok(())
    }
}

impl std::io::Write for RotatingFileWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.write_at(buf, Instant::now(), SystemTime::now())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.flush_at(Instant::now(), SystemTime::now())
    }
}

/// Rotates an existing closed log file at `path` if it is non-empty and meets `cfg`'s size or age
/// threshold (used for one-shot logs such as macOS `reload.log`).
pub fn rotate_file_if_needed(path: &Path, cfg: RotationConfig) -> std::io::Result<bool> {
    let wall = SystemTime::now();
    let Ok(meta) = std::fs::metadata(path) else {
        return Ok(false);
    };
    let len = meta.len();
    if len == 0 {
        return Ok(false);
    }
    let started = meta.created().or_else(|_| meta.modified()).unwrap_or(wall);
    let age = wall.duration_since(started).unwrap_or(Duration::ZERO);
    if len < cfg.max_bytes && age < cfg.max_age {
        return Ok(false);
    }
    rotate_closed_file(path, cfg.max_files, wall)?;
    Ok(true)
}

/// Allocates the next strictly monotonic rotated path `<base>.<stamp>[.<seq>]` in `parent` so
/// rapid rotations within the same wall-clock second never reuse a pruned low sequence number.
fn next_rotated_path(parent: &Path, base: &str, stamp: &str) -> PathBuf {
    let prefix = format!("{base}.");
    let mut max_seq: Option<u32> = None;
    if let Ok(rd) = std::fs::read_dir(parent) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(suffix) = name.strip_prefix(&prefix) else { continue };
            let Some((ts, seq)) = parse_rotated_suffix(suffix) else { continue };
            if ts == stamp {
                max_seq = Some(max_seq.map_or(seq, |m| m.max(seq)));
            }
        }
    }
    match max_seq {
        None => parent.join(format!("{base}.{stamp}")),
        Some(n) => parent.join(format!("{base}.{stamp}.{}", n.saturating_add(1))),
    }
}

/// Renames closed `path` to `<path>.<YYYYMMDD-HHMMSS>[.<seq>]` and prunes oldest rotated files
/// beyond `max_files` (`0` = keep all).
fn rotate_closed_file(path: &Path, max_files: usize, wall: SystemTime) -> std::io::Result<PathBuf> {
    let stamp = format_utc_stamp(wall);
    let base = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "kiln.log".to_owned());
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let target = next_rotated_path(parent, &base, &stamp);
    match std::fs::rename(path, &target) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(target),
        Err(e) => return Err(e),
    }
    if max_files > 0 {
        prune_rotated(parent, &base, max_files);
    }
    Ok(target)
}

fn prune_rotated(dir: &Path, base: &str, max_files: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let prefix = format!("{base}.");
    let mut rotated: Vec<(String, u32, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let suffix = name.strip_prefix(&prefix)?;
            let (ts, seq) = parse_rotated_suffix(suffix)?;
            Some((ts.to_owned(), seq, e.path()))
        })
        .collect();
    if rotated.len() <= max_files {
        return;
    }
    rotated.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    let drop_count = rotated.len().saturating_sub(max_files);
    for (_, _, p) in rotated.into_iter().take(drop_count) {
        let _ = std::fs::remove_file(p);
    }
}

fn parse_rotated_suffix(suffix: &str) -> Option<(&str, u32)> {
    let (ts, seq) = match suffix.split_once('.') {
        Some((t, s)) => (t, s.parse::<u32>().ok()?),
        None => (suffix, 0),
    };
    let b = ts.as_bytes();
    if b.len() != 15 || b.get(8) != Some(&b'-') {
        return None;
    }
    if !b.get(..8)?.iter().all(u8::is_ascii_digit) || !b.get(9..)?.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some((ts, seq))
}

/// Formats `wall` as UTC `YYYYMMDD-HHMMSS` using Howard Hinnant's civil-from-days algorithm.
fn format_utc_stamp(wall: SystemTime) -> String {
    let secs = wall.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO).as_secs();
    let days = i64::try_from(secs / 86_400).unwrap_or(0);
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let z = days.saturating_add(719_468);
    let era = z.div_euclid(146_097);
    let doe = u64::try_from(z.rem_euclid(146_097)).unwrap_or(0);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = i64::try_from(yoe).unwrap_or(0).saturating_add(era.saturating_mul(400));
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}{m:02}{d:02}-{hour:02}{min:02}{sec:02}")
}

/// The queue of lines and what the writer thread knows of it.
pub struct Queue {
    lines: ConcurrentQueue<Vec<u8>>,
    /// The lines it holds and their bytes, against its bounds.
    held: AtomicUsize,
    held_bytes: AtomicUsize,
    /// Lines let go at a bound since the writer last said so, and ever.
    dropped: AtomicU64,
    dropped_total: AtomicU64,
    /// Lines queued ever, and written ever: what a flush waits for.
    queued: AtomicU64,
    written: AtomicU64,
    /// The writer, and whether it's asleep (to be woken by the next line).
    writer: OnceLock<Thread>,
    asleep: AtomicBool,
    owner: &'static Owner,
}

impl Queue {
    fn new(owner: &'static Owner) -> Self {
        owner.bound_at(LINES_BYTES);
        Self {
            lines: ConcurrentQueue::unbounded(),
            held: AtomicUsize::new(0),
            held_bytes: AtomicUsize::new(0),
            dropped: AtomicU64::new(0),
            dropped_total: AtomicU64::new(0),
            queued: AtomicU64::new(0),
            written: AtomicU64::new(0),
            writer: OnceLock::new(),
            asleep: AtomicBool::new(false),
            owner,
        }
    }

    /// Queues `line`, or lets it go at a bound, counted: `Err` with the line once the queue is closed, for the
    /// caller to write itself. No lock, no call but the writer's wake when it's asleep.
    fn put(&self, line: Vec<u8>) -> Result<(), Vec<u8>> {
        let n = line.len();
        let lines = self.held.fetch_add(1, Ordering::AcqRel);
        let bytes = self.held_bytes.fetch_add(n, Ordering::AcqRel);
        if lines >= LINES || bytes.saturating_add(n) > LINES_BYTES {
            self.held.fetch_sub(1, Ordering::AcqRel);
            self.held_bytes.fetch_sub(n, Ordering::AcqRel);
            if self.lines.is_closed() {
                return Err(line);
            }
            self.dropped.fetch_add(1, Ordering::Relaxed);
            self.dropped_total.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        if let Err(PushError::Closed(line) | PushError::Full(line)) = self.lines.push(line) {
            self.held.fetch_sub(1, Ordering::AcqRel);
            self.held_bytes.fetch_sub(n, Ordering::AcqRel);
            return Err(line);
        }
        self.owner.add(n);
        self.queued.fetch_add(1, Ordering::AcqRel);
        // The line queued before the writer's sleep is read: it either finds the line or is woken (`write_to`).
        fence(Ordering::SeqCst);
        if self.asleep.swap(false, Ordering::SeqCst)
            && let Some(t) = self.writer.get()
        {
            t.unpark();
        }
        Ok(())
    }

    /// The writer thread's loop: writes queued lines in batches to `out` (flushing and checking
    /// rotation on every batch flush), noting how many were let go since it last said, if any;
    /// asleep while there's none; until the queue is closed and all it held is written.
    fn write_to(&self, out: &mut impl std::io::Write) {
        let mut in_batch = 0usize;
        loop {
            match self.lines.pop() {
                Ok(line) => {
                    let n = line.len();
                    let _ = out.write_all(&line);
                    let dropped = self.dropped.swap(0, Ordering::Relaxed);
                    if dropped > 0 {
                        let _ = writeln!(out, "kiln: {dropped} log lines let go: the log's writer was behind (its queue holds {LINES} lines, {LINES_BYTES} bytes)");
                    }
                    in_batch += 1;
                    if in_batch >= FLUSH_BATCH || self.lines.is_empty() {
                        let _ = out.flush();
                        in_batch = 0;
                    }
                    self.held.fetch_sub(1, Ordering::AcqRel);
                    self.held_bytes.fetch_sub(n, Ordering::AcqRel);
                    self.owner.sub(n);
                    self.written.fetch_add(1, Ordering::AcqRel);
                }
                Err(PopError::Closed) => {
                    if in_batch > 0 {
                        let _ = out.flush();
                    }
                    return;
                }
                Err(PopError::Empty) => {
                    if in_batch > 0 {
                        let _ = out.flush();
                        in_batch = 0;
                    }
                    // Asleep only once no line came after it said so: a line that finds it asleep wakes it.
                    self.asleep.store(true, Ordering::SeqCst);
                    fence(Ordering::SeqCst);
                    if self.lines.is_empty() && !self.lines.is_closed() {
                        std::thread::park();
                    }
                    self.asleep.store(false, Ordering::SeqCst);
                }
            }
        }
    }

    /// Closes the queue: what it holds is still written, and a line after it is its maker's to write.
    fn close(&self) {
        self.lines.close();
        if let Some(t) = self.writer.get() {
            t.unpark();
        }
    }

    /// Waits until every line queued before it has been written, `within` at the most: whether they were.
    fn flush(&self, within: Duration) -> bool {
        let target = self.queued.load(Ordering::Acquire);
        if let Some(t) = self.writer.get() {
            t.unpark();
        }
        let deadline = Instant::now() + within;
        while self.written.load(Ordering::Acquire) < target {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::yield_now();
        }
        true
    }
}

/// The process's queue, once [`start`] or [`start_with`] has made it.
static LOG: OnceLock<Queue> = OnceLock::new();

/// Configured log file destination (if any), so panic/post-shutdown fallbacks write to the same file.
static LOG_FILE: OnceLock<PathBuf> = OnceLock::new();

/// Where the fmt layer writes its lines ([`tracing_subscriber::fmt::MakeWriter`]): each line to the queue, or, with no
/// queue (or a closed one), where it's made.
#[derive(Clone, Copy, Debug, Default)]
pub struct Lines;

/// Held for as long as the process logs: dropped, it closes the queue and waits for the writer thread to write all
/// it holds.
pub struct Writing {
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Writing {
    fn drop(&mut self) {
        if let Some(q) = LOG.get() {
            q.close();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The log's lines written to stdout by a thread of their own, once a process: the writer for the fmt layer, and
/// what keeps the thread going. With no thread to be had (or a second call), lines are written where they're made.
pub fn start() -> (Lines, Writing) {
    start_with(None)
}

/// Like [`start`], optionally directing lines through a [`RotatingFileWriter`] at `dest`.
pub fn start_with(dest: Option<(PathBuf, RotationConfig)>) -> (Lines, Writing) {
    let fresh = LOG.get().is_none();
    let q = LOG.get_or_init(|| Queue::new(&crate::memory::owners::LOG_LINES));
    if !fresh {
        return (Lines, Writing { thread: None });
    }
    if let Some((path, _)) = &dest {
        let _ = LOG_FILE.set(path.clone());
    }
    // The writer names itself before it can sleep, so a line that finds it asleep can always wake it.
    let thread = std::thread::Builder::new()
        .name("kiln-log".into())
        .spawn(move || {
            let _ = q.writer.set(std::thread::current());
            match dest {
                Some((path, rot)) => match RotatingFileWriter::open(path.clone(), rot) {
                    Ok(mut w) => q.write_to(&mut w),
                    Err(e) => {
                        let _ = writeln!(std::io::stderr(), "kiln: cannot open log file {}: {e}; falling back to stdout", path.display());
                        q.write_to(&mut std::io::stdout());
                    }
                },
                None => q.write_to(&mut std::io::stdout()),
            }
        })
        .ok();
    if thread.is_none() {
        q.close();
    }
    (Lines, Writing { thread })
}

/// Pushes raw pre-formatted bytes (such as a supervised child's stdout/stderr) onto the active log
/// writer queue without blocking, sharing the single [`RotatingFileWriter`] when one is active.
pub fn push_raw(bytes: Vec<u8>) {
    if bytes.is_empty() {
        return;
    }
    match LOG.get() {
        Some(q) => {
            if let Err(bytes) = q.put(bytes) {
                write_here(&bytes);
            }
        }
        None => write_here(&bytes),
    }
}

/// Lines let go at the queue's bound since the process started (`kiln_log_lines_dropped_total`).
pub fn dropped_total() -> u64 {
    LOG.get().map_or(0, |q| q.dropped_total.load(Ordering::Relaxed))
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Lines {
    type Writer = Line;

    fn make_writer(&'a self) -> Self::Writer {
        Line { bytes: Vec::new(), to: LOG.get() }
    }
}

/// One line as the fmt layer writes it, handed to the queue as it's dropped.
pub struct Line {
    bytes: Vec<u8>,
    to: Option<&'static Queue>,
}

impl std::io::Write for Line {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.bytes.extend_from_slice(b);
        Ok(b.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for Line {
    fn drop(&mut self) {
        let bytes = std::mem::take(&mut self.bytes);
        if bytes.is_empty() {
            return;
        }
        let Some(q) = self.to else { return write_here(&bytes) };
        // A panic's word: after the lines before it, and at once, since the process may end before the thread writes it.
        if std::thread::panicking() {
            let _ = q.flush(PANIC_FLUSH);
            return write_here(&bytes);
        }
        if let Err(bytes) = q.put(bytes) {
            write_here(&bytes);
        }
    }
}

/// A line written directly by the thread that made it (to the configured log file when set, else stdout).
fn write_here(bytes: &[u8]) {
    if let Some(path) = LOG_FILE.get()
        && let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path)
    {
        let _ = f.write_all(bytes);
        return;
    }
    let _ = std::io::stdout().lock().write_all(bytes);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Goal 9, plan 01a1a87b2cec step 3: a line is queued, not written by the thread that made it; the writer writes
    /// the lines in their order and says once how many were let go at the bound, which `/metrics` counts; and once
    /// the queue is closed the writer ends with all it held written, a line after that given back to its maker.
    #[test]
    fn g9_s3_log_lines_are_queued_written_in_order_and_dropped_counted() {
        let q = Queue::new(&crate::memory::owners::LOG_LINES);
        for word in ["one\n", "two\n"] {
            assert!(q.put(word.as_bytes().to_vec()).is_ok());
        }
        assert_eq!((q.lines.len(), q.held.load(Ordering::Relaxed)), (2, 2), "both queued, none written");
        // Past the bytes the queue holds: let go and counted.
        assert!(q.put(vec![b'x'; LINES_BYTES]).is_ok());
        assert_eq!((q.lines.len(), q.dropped.load(Ordering::Relaxed), q.dropped_total.load(Ordering::Relaxed)), (2, 1, 1));
        q.close();
        assert_eq!(q.put(b"late\n".to_vec()), Err(b"late\n".to_vec()), "closed: its maker writes it");
        let mut out = Vec::new();
        q.write_to(&mut out);
        let text = String::from_utf8_lossy(&out).into_owned();
        assert!(text.starts_with("one\nkiln: 1 log lines let go"), "{text}");
        assert!(text.ends_with("two\n"), "{text}");
        assert_eq!((q.dropped.load(Ordering::Relaxed), q.dropped_total.load(Ordering::Relaxed)), (0, 1), "said once, counted for good");
        assert_eq!((q.held.load(Ordering::Relaxed), q.held_bytes.load(Ordering::Relaxed), q.written.load(Ordering::Relaxed)), (0, 0, 2));
    }

    /// Goal 9, plan 01a1a87b2cec step 3: past its bound in lines, journald's burst, a line is let go and counted too.
    #[test]
    fn g9_s3_the_queue_holds_journalds_burst_of_lines() {
        let q = Queue::new(&crate::memory::owners::LOG_LINES);
        for _ in 0..LINES {
            assert!(q.put(b"l\n".to_vec()).is_ok());
        }
        assert!(q.put(b"one more\n".to_vec()).is_ok());
        assert_eq!((q.lines.len(), q.dropped_total.load(Ordering::Relaxed)), (LINES, 1));
    }

    /// Goal 9, plan 01a1a87b2cec step 3: the writer thread, asleep, wakes for a line; a flush waits for every line
    /// queued before it to be written; and closing ends the thread with the queue written.
    #[test]
    fn g9_s3_the_writer_wakes_for_a_line_and_a_flush_waits_for_it() -> anyhow::Result<()> {
        let q: &'static Queue = Box::leak(Box::new(Queue::new(&crate::memory::owners::LOG_LINES)));
        let out = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        struct Shared(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Shared {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().map_err(|_| std::io::Error::other("poisoned"))?.extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut shared = Shared(std::sync::Arc::clone(&out));
        let t = std::thread::spawn(move || {
            let _ = q.writer.set(std::thread::current());
            q.write_to(&mut shared);
        });
        // Let it fall asleep, then wake it with a line.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !q.asleep.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(q.put(b"woken\n".to_vec()).is_ok());
        assert!(q.flush(Duration::from_secs(10)), "the line was written");
        assert_eq!(out.lock().map(|o| o.clone()).unwrap_or_default(), b"woken\n".to_vec());
        assert!(q.put(b"last\n".to_vec()).is_ok());
        q.close();
        t.join().map_err(|_| anyhow::anyhow!("the writer panicked"))?;
        assert_eq!(out.lock().map(|o| o.clone()).unwrap_or_default(), b"woken\nlast\n".to_vec(), "what it held is written as it closes");
        Ok(())
    }

    fn rotated_in(dir: &Path, base: &str) -> Vec<String> {
        let prefix = format!("{base}.");
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                let is_rot = n.strip_prefix(&prefix).and_then(parse_rotated_suffix).is_some();
                is_rot.then_some(n)
            })
            .collect();
        names.sort();
        names
    }

    #[test]
    fn rotating_writer_rotates_on_size_and_prunes_past_max_files() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("kiln.log");
        let cfg = RotationConfig { max_age: Duration::from_secs(86_400), max_bytes: 1024, max_files: 3 };
        let mono = Instant::now();
        let mut wall = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let mut w = RotatingFileWriter::open_at(path.clone(), cfg, mono, wall)?;
        // Empty file never rotates even when flush is called repeatedly.
        assert!(!w.maybe_rotate_at(mono + Duration::from_secs(90_000), wall + Duration::from_secs(90_000))?);
        assert!(rotated_in(dir.path(), "kiln.log").is_empty());

        // Trigger 5 size-based rotations (1 KiB each), keeping only the 3 newest rotated files.
        let chunk = vec![b'A'; 600];
        for i in 0..5u64 {
            wall += Duration::from_secs(1);
            w.write_at(&chunk, mono + Duration::from_secs(i), wall)?;
            w.write_at(&chunk, mono + Duration::from_secs(i), wall)?;
            w.flush_at(mono + Duration::from_secs(i), wall)?;
        }
        let rotated = rotated_in(dir.path(), "kiln.log");
        assert_eq!(rotated.len(), 3, "must prune rotated logs to max_files=3: {rotated:?}");
        assert_eq!(w.bytes_written(), 0, "fresh active file starts empty after rotation");
        assert_eq!(std::fs::metadata(&path)?.len(), 0);
        // Active file receives subsequent lines cleanly.
        w.write_at(b"fresh line\n", mono + Duration::from_secs(10), wall + Duration::from_secs(1))?;
        assert_eq!(std::fs::read_to_string(&path)?, "fresh line\n");
        Ok(())
    }

    #[test]
    fn rotating_writer_rotates_on_age_whichever_comes_first_and_handles_same_second_seq() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("kiln.log");
        let cfg = RotationConfig { max_age: Duration::from_millis(50), max_bytes: 2 << 30, max_files: 5 };
        let mono = Instant::now();
        let wall = UNIX_EPOCH + Duration::from_secs(1_700_000_100);
        let mut w = RotatingFileWriter::open_at(path.clone(), cfg, mono, wall)?;
        w.write_at(b"first\n", mono, wall)?;
        // Under both size and age: no rotation.
        assert!(!w.maybe_rotate_at(mono + Duration::from_millis(20), wall + Duration::from_millis(20))?);
        assert!(rotated_in(dir.path(), "kiln.log").is_empty());
        // Past age (50ms) while far below 2 GiB: rotates cleanly.
        assert!(w.maybe_rotate_at(mono + Duration::from_millis(60), wall + Duration::from_millis(60))?);
        assert_eq!(rotated_in(dir.path(), "kiln.log").len(), 1);
        // Second rotation within the exact same wall second appends `.1` without overwriting.
        w.write_at(b"second\n", mono + Duration::from_millis(60), wall + Duration::from_millis(60))?;
        assert!(w.maybe_rotate_at(mono + Duration::from_millis(120), wall + Duration::from_millis(120))?);
        let rotated = rotated_in(dir.path(), "kiln.log");
        assert_eq!(rotated.len(), 2, "{rotated:?}");
        assert!(rotated.iter().any(|n| n.ends_with(".1")), "same-second collision uses .1 suffix: {rotated:?}");

        // Real 50ms wall-clock test via std::io::Write + flush.
        let path2 = dir.path().join("live.log");
        let mut live = RotatingFileWriter::open(path2.clone(), RotationConfig { max_age: Duration::from_millis(50), max_bytes: 2 << 30, max_files: 2 })?;
        live.write_all(b"hello\n")?;
        std::thread::sleep(Duration::from_millis(70));
        live.flush()?;
        assert_eq!(rotated_in(dir.path(), "live.log").len(), 1);
        Ok(())
    }

    #[test]
    fn rotating_writer_defaults_and_stamp_formatting() {
        let def = RotationConfig::default();
        assert_eq!(def.max_age, Duration::from_secs(86_400), "default max_age must be 24h");
        assert_eq!(def.max_bytes, 2_147_483_648, "default max_bytes must be 2 GiB");
        assert_eq!(def.max_files, 7, "default max_files must be 7");
        assert_eq!(format_utc_stamp(UNIX_EPOCH), "19700101-000000");
        assert_eq!(format_utc_stamp(UNIX_EPOCH + Duration::from_secs(1_700_000_000)), "20231114-221320");
    }

    #[test]
    fn rotating_writer_same_second_monotonic_seq_keeps_newest_archives() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("kiln.log");
        let cfg = RotationConfig { max_age: Duration::from_secs(86_400), max_bytes: 16, max_files: 2 };
        let mono = Instant::now();
        let wall = UNIX_EPOCH + Duration::from_secs(1_700_000_500);
        let mut w = RotatingFileWriter::open_at(path.clone(), cfg, mono, wall)?;
        for round in 1u32..=5 {
            let line = format!("generation-{round:02}-payload\n");
            w.write_at(line.as_bytes(), mono, wall)?;
            w.flush_at(mono, wall)?;
        }
        let rotated = rotated_in(dir.path(), "kiln.log");
        assert_eq!(rotated.len(), 2, "must retain only max_files=2: {rotated:?}");
        let mut contents: Vec<String> = Vec::new();
        for name in &rotated {
            contents.push(std::fs::read_to_string(dir.path().join(name))?);
        }
        contents.sort();
        assert_eq!(
            contents,
            vec!["generation-04-payload\n".to_owned(), "generation-05-payload\n".to_owned()],
            "same-second pruning must preserve newest archives, not delete them: {rotated:?}"
        );
        Ok(())
    }
}
