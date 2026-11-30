//! `kiln supervise -- <subcommand...>`: a tiny parent process that keeps a kiln child alive without
//! systemd or Kubernetes. It
//!
//! * restarts the child on any exit that was not requested, with jittered exponential backoff
//!   (reset once the child has been healthy for a minute),
//! * forwards SIGTERM / SIGINT / SIGHUP and gives the child a grace period before SIGKILL (on
//!   Windows: closes the child's stdin to ask it to stop, then kills its process tree),
//! * reaps orphaned zombies so it is safe as PID 1 inside a container,
//! * takes up the binary on disk when it changes: on Linux it re-executes itself and the runner
//!   does the same (in-place upgrades); on macOS, where a process that re-executed itself loses
//!   the local network, the runner hands its terminals over and exits, and the supervisor starts
//!   the new binary as a fresh process ([`HANDOVER_EXIT`]); other children are restarted, and
//! * appends every crash to `<state>/crash.log` for the UI.
//!
//! The supervisor itself does almost nothing, so there is little that can fail; every error it
//! does hit is logged and retried rather than propagated.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use futures::FutureExt as _;
use futures::channel::oneshot;

use crate::os::supervise::ChildControl;
use crate::rt::{Interval, Signals};

const MIN_BACKOFF: Duration = Duration::from_millis(500);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const HEALTHY: Duration = Duration::from_secs(60);
/// Consecutive rapid crashes (each shorter than `HEALTHY`) before rolling back a promoted build to N-1.
const ROLLBACK_CRASH_LIMIT: u32 = 3;
const GRACE: Duration = Duration::from_secs(20);
/// A runner that takes up a new binary itself which still runs the old one this long after: it
/// isn't going to (a build that can't). Restarted once nothing runs under it.
const STALE_LIMIT: Duration = Duration::from_secs(20 * 60);

/// The exit status of a runner that stopped to take up a new binary, its terminals handed to
/// this supervisor first: start the binary on disk at once, giving it the terminals.
pub const HANDOVER_EXIT: u8 = 75;

pub struct Options {
    pub args: Vec<String>,
    pub state_dir: PathBuf,
    /// The binary children run (`--exe`), when it is not this one: a launchd job's launcher (a
    /// copy of kiln upgrades leave alone, so macOS keeps knowing the job) runs the `kiln` that
    /// upgrades replace.
    pub exe: Option<PathBuf>,
    /// Optional log file rotated by this supervisor (or delegated to the child on Linux
    /// `Takes::InPlace` where the supervisor may re-exec while the child keeps running).
    pub log_file: Option<PathBuf>,
    /// Unified `[logging]` rotation settings (default 24h or 2 GiB, whichever comes first).
    pub logging: crate::config::Logging,
}

fn exe_mtime(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

fn crash_log(dir: &Path, rot: crate::log_lines::RotationConfig, line: &str) {
    let path = dir.join("crash.log");
    let res = crate::log_lines::RotatingFileWriter::open(path.clone(), rot).and_then(|mut w| {
        writeln!(w, "{} {line}", crate::util::now_rfc3339())?;
        w.flush()
    });
    if let Err(e) = res {
        tracing::warn!(error = %e, path = %path.display(), "cannot write crash log");
    }
}

/// Environment sentinel set by the supervisor whenever it pipes the child's stdout/stderr into
/// the supervisor's own [`crate::log_lines::RotatingFileWriter`]. Supervised children honor this
/// sentinel by suppressing direct log-file opening so ONLY ONE process ever opens/rotates `kiln.log`.
pub const LOG_PIPED_ENV: &str = "KILN_LOG_PIPED";

/// Whether this supervisor pipes its child's stdout/stderr into its own live rotating log writer.
/// False only for Linux `Takes::InPlace` (where the supervisor re-executes while the child stays
/// alive, so closing pipe readers on `exec` would SIGPIPE the live child; there the child opens
/// the rotating log itself via `KILN_LOG_FILE`).
pub fn pipes_child_logs(args: &[String]) -> bool {
    takes_upgrade(args) != Takes::InPlace
}

/// Distinct log file path for a Linux `Takes::InPlace` blue/green candidate process so retiring
/// and candidate runners never concurrently open and rotate the exact same `kiln.log` file.
fn candidate_log_path(path: &Path) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    match (path.file_stem(), path.extension()) {
        (Some(stem), Some(ext)) => parent.join(format!("{}.candidate.{}", stem.to_string_lossy(), ext.to_string_lossy())),
        (Some(stem), None) => parent.join(format!("{}.candidate", stem.to_string_lossy())),
        _ => path.with_extension("candidate.log"),
    }
}

/// 2-slot log-file alternator (`kiln.log` <-> `kiln.candidate.log`) for consecutive Linux
/// `Takes::InPlace` blue/green upgrades so retiring and candidate processes never share a file.
fn next_candidate_log(primary: Option<&Path>, active: Option<&Path>) -> Option<PathBuf> {
    let primary = primary?;
    let alt = candidate_log_path(primary);
    if active == Some(alt.as_path()) {
        Some(primary.to_path_buf())
    } else {
        Some(alt)
    }
}

fn configure_child_stdio(cmd: &mut std::process::Command, log_file: Option<&Path>, pipe_logs: bool) {
    if pipe_logs {
        cmd.stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .env_remove("KILN_LOG_FILE")
            .env(LOG_PIPED_ENV, "1");
    } else {
        cmd.env_remove(LOG_PIPED_ENV);
        if let Some(path) = log_file {
            cmd.env("KILN_LOG_FILE", path);
        }
    }
}

fn attach_child_pipes(child: &mut std::process::Child) {
    if let Some(out) = child.stdout.take() {
        spawn_pipe_forwarder("kiln-child-out", out);
    }
    if let Some(err) = child.stderr.take() {
        spawn_pipe_forwarder("kiln-child-err", err);
    }
}

fn spawn_pipe_forwarder<R: std::io::Read + Send + 'static>(name: &str, mut reader: R) {
    let _ = std::thread::Builder::new().name(name.to_owned()).spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if let Some(slice) = buf.get(..n) {
                        crate::log_lines::push_raw(slice.to_vec());
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });
}

/// How a child ended: its exit code, if it exited, and a description for the log.
type Ended = (Option<i32>, String);

/// Wait for a child this supervisor adopted across its own re-exec (no `Child` handle, only a pid).
fn spawn_pid_waiter(pid: u32) -> oneshot::Receiver<Ended> {
    let (tx, rx) = oneshot::channel();
    crate::rt::spawn(async move {
        let st = crate::os::proc::wait_pid_exit(pid, || crate::os::try_reap(pid)).await;
        let _ = tx.send(st.unwrap_or_else(|e| (None, format!("wait error: {e}"))));
    });
    rx
}

/// The supervised subcommand (the first argument that is not an option).
fn subcommand(args: &[String]) -> Option<&str> {
    args.iter().map(String::as_str).find(|a| !a.starts_with('-'))
}

/// How a child takes up a new binary on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Takes {
    /// The runner re-executes itself once idle, keeping its terminals; so does this supervisor.
    InPlace,
    /// The runner hands its terminals here once idle and exits ([`HANDOVER_EXIT`]); this
    /// supervisor starts the new binary as a fresh process with them, and never re-executes.
    Successor,
    /// This supervisor restarts the child.
    Restart,
}

fn takes_upgrade(args: &[String]) -> Takes {
    if subcommand(args) != Some("agent") {
        Takes::Restart
    } else if crate::os::UPGRADE_BY_SUCCESSOR {
        Takes::Successor
    } else if crate::os::IN_PLACE_UPGRADE {
        Takes::InPlace
    } else {
        Takes::Restart
    }
}

/// Whether the process `pid` still runs a binary that is no longer the one at `exe` (it hasn't
/// taken up an upgrade). Linux only, where /proc says which file a process runs; elsewhere never.
fn runs_old_binary(pid: u32, exe: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt as _;
        let (Ok(running), Ok(on_disk)) = (std::fs::metadata(format!("/proc/{pid}/exe")), std::fs::metadata(exe)) else { return false };
        (running.dev(), running.ino()) != (on_disk.dev(), on_disk.ino())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (pid, exe);
        false
    }
}

/// Whether anything still runs under `root` (zombies aside): what restarting it would end.
fn busy_under(root: u32) -> bool {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System};
    let mut sys = System::new();
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing().without_tasks());
    let root = Pid::from_u32(root);
    sys.processes().values().any(|p| {
        if p.status() == ProcessStatus::Zombie {
            return false;
        }
        let mut up = p.parent();
        for _ in 0..64 {
            match up {
                Some(x) if x == root => return true,
                Some(x) => up = sys.process(x).and_then(sysinfo::Process::parent),
                None => return false,
            }
        }
        false
    })
}

/// Wait for the child (in the platform layer: pidfd / poll, plus orphan reaping as PID 1).
fn spawn_waiter(child: std::process::Child) -> oneshot::Receiver<Ended> {
    let (tx, rx) = oneshot::channel();
    crate::rt::spawn(async move {
        let _ = tx.send(crate::os::supervise::wait_child(child).await);
    });
    rx
}

fn lock_path(state_dir: &Path, args: &[String]) -> PathBuf {
    let key = crate::util::sha256_hex(args.join(" ").as_bytes());
    state_dir.join(format!("supervise-{}.lock", key.get(..12).unwrap_or("x")))
}

/// Hold an exclusive lock for this (state dir, args) pair so boot hooks, cron and a manual start
/// can never run two supervisors for the same service. The lock is the returned file's (`flock`
/// on Unix, `LockFileEx` on Windows) and lasts until it is dropped.
fn single_instance(state_dir: &Path, args: &[String]) -> anyhow::Result<Option<std::fs::File>> {
    std::fs::create_dir_all(state_dir)?;
    let path = lock_path(state_dir, args);
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path)?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(anyhow::anyhow!("lock {}: {e}", path.display())),
    }
}

/// Start `kiln supervise [--exe <exe>] --log-file <log> -- <args>` in its own session, detached
/// from the terminal, so the supervisor owns live 24h / 2 GiB (configurable via `[logging]`)
/// rotation on `<state>/kiln.log` instead of inheriting an unrotatable FD. Returns immediately.
pub fn detach(
    args: &[String],
    state_dir: &Path,
    child_exe: Option<&Path>,
    log_file: Option<&Path>,
    config: Option<&Path>,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(state_dir)?;
    let log = log_file.map(Path::to_path_buf).unwrap_or_else(|| state_dir.join("kiln.log"));
    if let Some(parent) = log.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let exe = std::env::current_exe()?;
    let mut cmd = std::process::Command::new(exe);
    if let Some(cfg) = config {
        cmd.arg("--config").arg(cfg);
    }
    cmd.arg("supervise");
    if let Some(e) = child_exe {
        cmd.arg("--exe").arg(e);
    }
    cmd.arg("--log-file")
        .arg(&log)
        .arg("--")
        .args(args)
        .env_remove(LOG_PIPED_ENV)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    crate::os::supervise::spawn_detached(&mut cmd)?;
    tracing::info!(log = %log.display(), "supervisor started in the background");
    Ok(())
}

/// What the supervisor runs as its child: a binary and its arguments.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ChildCmd {
    exe: PathBuf,
    args: Vec<String>,
}

/// Persisted supervisor state (`supervise-<key>.json`): the active promoted build plus explicit
/// `previous_healthy` (`N-1`) for automatic rollback on crash/readiness failure instead of
/// falling back to a stale initial binary.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct SuperviseState {
    current: ChildCmd,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous_healthy: Option<ChildCmd>,
}

impl SuperviseState {
    fn load(path: &Path, own: &ChildCmd) -> Self {
        let Ok(bytes) = std::fs::read(path) else {
            return Self { current: own.clone(), previous_healthy: None };
        };
        if let Ok(st) = serde_json::from_slice::<Self>(&bytes) {
            let current = if st.current.exe.is_file() { st.current } else { st.previous_healthy.clone().filter(|p| p.exe.is_file()).unwrap_or_else(|| own.clone()) };
            let previous_healthy = st.previous_healthy.filter(|p| p.exe.is_file() && *p != current);
            return Self { current, previous_healthy };
        }
        // Legacy format: bare `ChildCmd`.
        if let Ok(cmd) = serde_json::from_slice::<ChildCmd>(&bytes)
            && cmd.exe.is_file()
        {
            return Self { current: cmd, previous_healthy: Some(own.clone()).filter(|o| o.exe.is_file()) };
        }
        Self { current: own.clone(), previous_healthy: None }
    }

    fn save(&self, path: &Path) -> std::io::Result<()> {
        let bytes = serde_json::to_vec(self).map_err(std::io::Error::other)?;
        crate::util::write_secret(path, &bytes, 0o600)
    }

    fn rollback_target(&self, own: &ChildCmd) -> ChildCmd {
        self.previous_healthy
            .as_ref()
            .filter(|p| p.exe.is_file() && **p != self.current)
            .cloned()
            .unwrap_or_else(|| own.clone())
    }
}

/// A new build started beside the child for a blue/green upgrade (`crate::bluegreen`): it becomes
/// the child once promoted and the old one has ended.
struct Candidate {
    pid: u32,
    control: ChildControl,
    exited: oneshot::Receiver<Ended>,
    cmd: ChildCmd,
    promoted: bool,
    started: Instant,
    /// Log file slot assigned to this candidate when `!pipe_logs` (alternates `kiln.log` <-> `kiln.candidate.log`).
    log_file: Option<PathBuf>,
}

/// Deterministic decision for a promoted blue/green candidate exit during retirement.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CandidateCrashPlan {
    cmd: ChildCmd,
    rolled_back: bool,
    delay: Duration,
    next_backoff: Duration,
    next_quick_ends: u32,
}

fn plan_candidate_crash(
    crashed_cmd: &ChildCmd,
    uptime: Duration,
    quick_ends: u32,
    backoff: Duration,
    state: &mut SuperviseState,
    own: &ChildCmd,
) -> CandidateCrashPlan {
    if uptime >= HEALTHY {
        return CandidateCrashPlan {
            cmd: crashed_cmd.clone(),
            rolled_back: false,
            delay: MIN_BACKOFF,
            next_backoff: (MIN_BACKOFF * 2).min(MAX_BACKOFF),
            next_quick_ends: 0,
        };
    }
    let next_quick_ends = quick_ends.saturating_add(1);
    let target = state.rollback_target(own);
    if next_quick_ends >= ROLLBACK_CRASH_LIMIT && target != *crashed_cmd {
        state.current = target.clone();
        state.previous_healthy = None;
        return CandidateCrashPlan {
            cmd: target,
            rolled_back: true,
            delay: MIN_BACKOFF,
            next_backoff: (MIN_BACKOFF * 2).min(MAX_BACKOFF),
            next_quick_ends: 0,
        };
    }
    CandidateCrashPlan {
        cmd: crashed_cmd.clone(),
        rolled_back: false,
        delay: backoff,
        next_backoff: (backoff * 2).min(MAX_BACKOFF),
        next_quick_ends,
    }
}

fn key_of(args: &[String]) -> String {
    let key = crate::util::sha256_hex(args.join(" ").as_bytes());
    key.get(..12).unwrap_or("x").to_owned()
}

/// Where the build a runner was last promoted to (plus its `N-1` rollback target) is kept.
fn current_path(state_dir: &Path, args: &[String]) -> PathBuf {
    state_dir.join(format!("supervise-{}.json", key_of(args)))
}

/// Where the child (or local CLI upgrade) asks this supervisor to start, promote or stop a new
/// build (Unix socket on Linux/macOS, owner-DACL Named Pipe on Windows).
pub fn control_path(state_dir: &Path, args: &[String]) -> PathBuf {
    crate::os::handover::control_path(state_dir, args)
}

fn spawn_cmd(c: &ChildCmd, generation: u64, control: Option<&Path>, env: &[(String, String)]) -> std::process::Command {
    let mut cmd = std::process::Command::new(&c.exe);
    cmd.args(&c.args).env("KILN_SUPERVISED", "1").env("KILN_GENERATION", generation.to_string()).env_remove("KILN_SUPERVISE_CHILD");
    if let Some(p) = control {
        cmd.env(crate::bluegreen::SUPERVISOR_ENV, p);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd
}

#[allow(clippy::disallowed_methods)] // (b) restarts on a jittered doubling backoff; (c) its upgrade looked for every 10 s
pub async fn run(opts: Options) -> anyhow::Result<()> {
    let Some(_lock) = single_instance(&opts.state_dir, &opts.args)? else {
        tracing::info!(args = ?opts.args, "already running under another supervisor; nothing to do");
        return Ok(());
    };
    // The binary children run: `--exe` (a launcher keeps itself), else this one.
    let exe = opts.exe.clone().unwrap_or_else(|| std::env::current_exe().unwrap_or_else(|_| PathBuf::from("kiln")));
    let takes = takes_upgrade(&opts.args);
    let rot = opts.logging.rotation().unwrap_or_else(|e| {
        tracing::warn!(error = %e, "invalid [logging] settings; using defaults");
        crate::log_lines::RotationConfig::default()
    });
    let pipe_logs = opts.log_file.is_some() && pipes_child_logs(&opts.args);
    let signals = Signals::new(&[crate::rt::SIGTERM, crate::rt::SIGINT, crate::rt::SIGHUP])?;
    let mut backoff = MIN_BACKOFF;
    let mut generation: u64 = 0;
    // A previous image of this supervisor re-executed itself into a new binary and left us its
    // running child ("<pid>:<generation>"): take it over instead of starting another.
    let mut inherited: Option<(u32, u64)> = std::env::var("KILN_SUPERVISE_CHILD").ok().and_then(|v| {
        let (pid, generation) = v.split_once(':')?;
        Some((pid.parse().ok()?, generation.parse().ok()?))
    });
    // The child it runs: its own binary, or the build a runner was last promoted to, alongside
    // `previous_healthy` (`N-1`) for automatic rollback.
    let own = ChildCmd { exe: exe.clone(), args: opts.args.clone() };
    let saved = current_path(&opts.state_dir, &opts.args);
    let mut state = SuperviseState::load(&saved, &own);
    let control_at = control_path(&opts.state_dir, &opts.args);
    let ctl = control::listen(&control_at).map_err(|e| tracing::warn!(error = %format!("{e:#}"), "no control endpoint: upgrades of the child aren't blue/green")).ok();
    let ctl_path = ctl.as_ref().map(|_| control_at.as_path());
    let mut candidate: Option<Candidate> = None;
    let mut candidate_respawn: Option<(Instant, ChildCmd)> = None;
    let mut candidate_backoff = MIN_BACKOFF;
    let mut candidate_quick_ends = 0u32;
    let mut quick_ends = 0u32;
    if inherited.is_some() && takes == Takes::Successor {
        // An older kiln re-executed this supervisor in place, which on macOS can cut its whole
        // process tree off from the local network; the runner has launchd start it afresh once
        // it is idle.
        tracing::warn!("an older kiln re-executed this supervisor in place; the runner has launchd start it afresh once it is idle");
    }
    // Terminals the last runner process handed over, for the next one.
    let mut handed: Option<crate::os::supervise::Terminals> = None;
    // Active child's log file slot when `!pipe_logs` (alternates across consecutive InPlace upgrades).
    let mut active_log: Option<PathBuf> = opts.log_file.clone();
    // Whether kiln on disk was a whole kiln when it last changed (its modification time then): it's judged once each time.
    let mut judged: Option<(Option<SystemTime>, bool)> = None;

    loop {
        generation += 1;
        let started_mtime = exe_mtime(&exe);
        let adopted = inherited
            .take()
            .filter(|(pid, _)| crate::os::pid_alive(*pid))
            .and_then(|(pid, g)| ChildControl::adopt(pid).map(|c| (pid, g, c)));
        let mut handover = None;
        let (mut exited, mut control) = if let Some((pid, g, control)) = adopted {
            generation = g;
            tracing::info!(generation, pid, "supervising the child carried over from the previous binary");
            (spawn_pid_waiter(pid), control)
        } else {
            active_log = opts.log_file.clone();
            let mut cmd = spawn_cmd(&state.current, generation, ctl_path, &[]);
            configure_child_stdio(&mut cmd, active_log.as_deref(), pipe_logs);
            if takes == Takes::Successor {
                handover = crate::os::supervise::Handover::for_child(&mut cmd);
                if let Some(t) = &handed
                    && let Err(e) = t.pass_to(&mut cmd)
                {
                    tracing::warn!(error = %e, "cannot pass the terminals on; they end with this upgrade");
                }
            }
            match ChildControl::spawn(&mut cmd) {
                Ok((mut child, control)) => {
                    if pipe_logs {
                        attach_child_pipes(&mut child);
                    }
                    if let Some(h) = &mut handover {
                        h.started(control.pid().and_then(|p| u32::try_from(p).ok()).unwrap_or(0));
                    }
                    // The child holds them now: close this process's copies.
                    if let Some(t) = handed.take()
                        && !t.is_empty()
                    {
                        tracing::info!(terminals = t.len(), "terminals handed to the new runner process");
                    }
                    (spawn_waiter(child), control)
                }
                Err(e) => {
                    tracing::error!(error = %e, exe = %state.current.exe.display(), "spawn failed");
                    crash_log(&opts.state_dir, rot, &format!("spawn failed: {e}"));
                    // A promoted build that can't start: roll back to N-1 (`previous_healthy`), or `own`.
                    let target = state.rollback_target(&own);
                    if target != state.current {
                        tracing::warn!(from = %state.current.exe.display(), to = %target.exe.display(), "rolling back unstartable build to N-1");
                        state.current = target;
                        state.previous_healthy = None;
                        let _ = state.save(&saved);
                    }
                    crate::rt::sleep(crate::sup::jitter(backoff)).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    continue;
                }
            }
        };
        tracing::info!(generation, pid = ?control.pid(), exe = %state.current.exe.display(), "child started");
        let mut started = Instant::now();
        let mut upgrade_check = Interval::new(Duration::from_secs(10));
        // Since when the child has run a binary that isn't the one on disk, and whether that was said.
        let mut stale_since: Option<Instant> = None;
        let mut stale_said = false;

        enum Exit {
            Child(Ended),
            RetiringFinished { delay: Option<Duration>, next_backoff: Duration },
            Shutdown(&'static str),
            Upgrade,
        }
        enum Ev {
            Exited(Ended),
            Signal(Option<i32>),
            UpgradeCheck,
            CandidateExited(String),
            CandidateRespawn,
            Control(Option<control::Stream>),
        }
        let mut noticed = false;
        let exit = loop {
            let respawn_at = candidate_respawn.as_ref().map(|(at, _)| *at);
            let ev = futures::select_biased! {
                st = (&mut exited).fuse() => Ev::Exited(st.unwrap_or_else(|_| (None, "waiter lost".to_owned()))),
                sig = signals.next().fuse() => Ev::Signal(sig),
                st = candidate_exit(&mut candidate).fuse() => Ev::CandidateExited(st),
                () = candidate_respawn_due(respawn_at).fuse() => Ev::CandidateRespawn,
                c = control::accept(ctl.as_ref()).fuse() => Ev::Control(c),
                () = upgrade_check.tick().fuse() => Ev::UpgradeCheck,
            };
            match ev {
                Ev::Exited(status) => {
                    // The old runner ended after handing everything to the new build: it is the
                    // child from now on.
                    if candidate.as_ref().is_some_and(|c| c.promoted)
                        && let Some(c) = candidate.take()
                    {
                        tracing::info!(pid = c.pid, status = %status.1, "the old runner ended; the new build is the runner now");
                        control = c.control;
                        exited = c.exited;
                        state.current = c.cmd;
                        active_log = c.log_file;
                        candidate_respawn = None;
                        started = c.started;
                        quick_ends = candidate_quick_ends;
                        backoff = candidate_backoff;
                        stale_since = None;
                        continue;
                    }
                    // The old runner ended while a promoted/fallback candidate was waiting out its
                    // crash backoff: carry the remaining backoff cleanly into the outer loop.
                    if let Some((at, cmd)) = candidate_respawn.take() {
                        tracing::info!(status = %status.1, exe = %cmd.exe.display(), "retiring runner finished while candidate awaited backoff");
                        state.current = cmd;
                        quick_ends = candidate_quick_ends;
                        break Exit::RetiringFinished {
                            delay: at.checked_duration_since(Instant::now()),
                            next_backoff: candidate_backoff,
                        };
                    }
                    // It ended mid-upgrade: the new build, not ready, goes too.
                    if let Some(mut c) = candidate.take() {
                        tracing::warn!(pid = c.pid, "the runner ended before its new build took over: stopping that");
                        stop_child(&mut c.exited, &mut c.control).await;
                    }
                    break Exit::Child(status);
                }
                Ev::CandidateExited(status) => {
                    if let Some(c) = candidate.take() {
                        let msg = format!("the new build's runner (pid {}) exited ({status}){}", c.pid, if c.promoted { " after it took over" } else { " before it took over" });
                        tracing::warn!("{msg}");
                        crash_log(&opts.state_dir, rot, &msg);
                        if c.promoted {
                            let plan = plan_candidate_crash(&c.cmd, c.started.elapsed(), candidate_quick_ends, candidate_backoff, &mut state, &own);
                            if plan.rolled_back {
                                tracing::error!(
                                    from = %c.cmd.exe.display(),
                                    to = %plan.cmd.exe.display(),
                                    crashes = ROLLBACK_CRASH_LIMIT,
                                    "promoted candidate crashed rapidly during retirement; rolling back to N-1"
                                );
                                let _ = state.save(&saved);
                            }
                            candidate_quick_ends = plan.next_quick_ends;
                            candidate_backoff = plan.next_backoff;
                            let delay = crate::sup::jitter(plan.delay);
                            tracing::info!(exe = %plan.cmd.exe.display(), delay = ?delay, crashes = candidate_quick_ends, "scheduling promoted candidate respawn after backoff");
                            candidate_respawn = Some((Instant::now() + delay, plan.cmd));
                        }
                    }
                }
                Ev::CandidateRespawn => {
                    if let Some((_, cmd)) = candidate_respawn.take() {
                        let mut spawn = spawn_cmd(&cmd, generation, ctl_path, &[]);
                        let cand_log = (!pipe_logs).then(|| next_candidate_log(opts.log_file.as_deref(), active_log.as_deref())).flatten();
                        configure_child_stdio(&mut spawn, cand_log.as_deref(), pipe_logs);
                        match ChildControl::spawn(&mut spawn) {
                            Ok((mut child, fb_control)) => {
                                if pipe_logs {
                                    attach_child_pipes(&mut child);
                                }
                                let pid = child.id();
                                tracing::info!(pid, exe = %cmd.exe.display(), "restarted promoted candidate while old runner retires");
                                candidate = Some(Candidate { pid, control: fb_control, exited: spawn_waiter(child), cmd, promoted: true, started: Instant::now(), log_file: cand_log });
                            }
                            Err(e) => {
                                tracing::error!(error = %e, exe = %cmd.exe.display(), "couldn't restart promoted candidate");
                                crash_log(&opts.state_dir, rot, &format!("promoted candidate spawn failed ({}): {e}", cmd.exe.display()));
                                let plan = plan_candidate_crash(&cmd, Duration::ZERO, candidate_quick_ends, candidate_backoff, &mut state, &own);
                                if plan.rolled_back {
                                    let _ = state.save(&saved);
                                }
                                candidate_quick_ends = plan.next_quick_ends;
                                candidate_backoff = plan.next_backoff;
                                let delay = crate::sup::jitter(plan.delay);
                                candidate_respawn = Some((Instant::now() + delay, plan.cmd));
                            }
                        }
                    }
                }
                Ev::Control(Some(stream)) => {
                    let peer_pid = stream.peer_pid();
                    let active_pid = control.pid().and_then(|p| u32::try_from(p).ok());
                    let req = stream.request().await;
                    let was_promoted = candidate.as_ref().is_some_and(|c| c.promoted);
                    let cand_log = (!pipe_logs).then(|| next_candidate_log(opts.log_file.as_deref(), active_log.as_deref())).flatten();
                    let answer = match req {
                        Ok(r) => handle(r, peer_pid, active_pid, &mut candidate, &mut state, &saved, started.elapsed() >= HEALTHY, generation, ctl_path, cand_log.as_deref(), pipe_logs).await,
                        Err(e) => serde_json::json!({ "ok": false, "error": format!("{e:#}") }),
                    };
                    if !was_promoted && candidate.as_ref().is_some_and(|c| c.promoted) {
                        candidate_quick_ends = 0;
                        candidate_backoff = MIN_BACKOFF;
                        candidate_respawn = None;
                    }
                    stream.answer(&answer).await;
                }
                Ev::Control(None) => {}
                Ev::Signal(Some(crate::rt::SIGHUP)) => {
                    // HUP = reload: forward to the child, which re-reads its config.
                    control.reload();
                }
                Ev::Signal(Some(crate::rt::SIGINT)) => break Exit::Shutdown("interrupt"),
                Ev::Signal(_) => break Exit::Shutdown("terminate"),
                // Runs a promoted build (blue/green): if the base binary on disk was swapped by
                // hand (`~/.local/bin/kiln`), verify it statically and keep re-checking until idle
                // before switching `state.current` and triggering `Exit::Upgrade` (never stalling
                // busy manual swaps on `Takes::Successor`).
                Ev::UpgradeCheck if state.current != own => {
                    let changed = exe_mtime(&exe);
                    if changed != started_mtime && started.elapsed() > Duration::from_secs(5) {
                        let whole = match &judged {
                            Some((at, verdict)) if *at == changed => *verdict,
                            _ => {
                                let verdict = crate::updates::whole_kiln(&exe).await;
                                if let Err(why) = &verdict {
                                    let msg = format!("kiln on disk changed, but it isn't a whole kiln, so it isn't taken up: {why}");
                                    tracing::error!("{msg}");
                                    crash_log(&opts.state_dir, rot, &msg);
                                }
                                judged = Some((changed, verdict.is_ok()));
                                verdict.is_ok()
                            }
                        };
                        if whole {
                            if !std::mem::replace(&mut noticed, true) {
                                tracing::info!(exe = %exe.display(), "base kiln binary replaced on disk; will switch once runner is idle with N-1 rollback preserved");
                            }
                            if candidate.is_none()
                                && candidate_respawn.is_none()
                                && !crate::rt::blocking({
                                    let pid = control.pid().and_then(|p| u32::try_from(p).ok()).unwrap_or(0);
                                    move || pid != 0 && busy_under(pid)
                                })
                                .await
                                .unwrap_or(true)
                            {
                                if started.elapsed() >= HEALTHY || state.previous_healthy.is_none() {
                                    state.previous_healthy = Some(state.current.clone());
                                }
                                state.current = own.clone();
                                let _ = state.save(&saved);
                                break Exit::Upgrade;
                            }
                        }
                    }
                }
                Ev::UpgradeCheck => {
                    let changed = exe_mtime(&exe);
                    // What's on disk now is taken up only once it's a whole kiln (`updates::whole_kiln`), judged once each
                    // time it changes: one cut short, empty or still being written is left alone, said once, and the
                    // child goes on as it is (an empty build installed on a Mac, 2026-11-21, ended its runner).
                    let whole = if changed != started_mtime && started.elapsed() > Duration::from_secs(5) {
                        match &judged {
                            Some((at, verdict)) if *at == changed => *verdict,
                            _ => {
                                let verdict = crate::updates::whole_kiln(&exe).await;
                                if let Err(why) = &verdict {
                                    let msg = format!("kiln on disk changed, but it isn't a whole kiln, so it isn't taken up: {why}");
                                    tracing::error!("{msg}");
                                    crash_log(&opts.state_dir, rot, &msg);
                                }
                                judged = Some((changed, verdict.is_ok()));
                                verdict.is_ok()
                            }
                        }
                    } else {
                        false
                    };
                    if whole {
                        match takes {
                            // The runner takes it up once idle, as a fresh process started here;
                            // if it never hands itself over after `STALE_LIMIT`, restart once idle.
                            Takes::Successor => {
                                if !noticed {
                                    noticed = true;
                                    stale_since = Some(Instant::now());
                                    tracing::info!("binary changed on disk; the runner takes it up as a fresh process once it is idle");
                                } else if candidate.is_none()
                                    && stale_since.is_some_and(|s| s.elapsed() >= STALE_LIMIT)
                                    && !crate::rt::blocking({
                                        let pid = control.pid().and_then(|p| u32::try_from(p).ok()).unwrap_or(0);
                                        move || pid != 0 && busy_under(pid)
                                    })
                                    .await
                                    .unwrap_or(true)
                                {
                                    break Exit::Upgrade;
                                }
                            }
                            Takes::InPlace => {
                                if let Some(pid) = control.pid() {
                                    // The child takes up the new binary itself (keeping its
                                    // terminals); this supervisor does the same and keeps
                                    // supervising it.
                                    tracing::info!(pid, "binary changed on disk; the child upgrades itself in place, re-executing the supervisor");
                                    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
                                    let err = crate::os::reexec(&exe, &args, &[("KILN_SUPERVISE_CHILD", format!("{pid}:{generation}"))]);
                                    tracing::error!(error = %err, "supervisor re-exec failed; restarting the child instead");
                                }
                                break Exit::Upgrade;
                            }
                            Takes::Restart => break Exit::Upgrade,
                        }
                    }
                    // A child that takes up new binaries itself but still runs an old one long
                    // after (a build that never does): restarted once nothing runs under it, so
                    // nothing it runs is cut short.
                    if takes == Takes::InPlace
                        && let Some(pid) = control.pid().and_then(|p| u32::try_from(p).ok())
                    {
                        if runs_old_binary(pid, &exe) {
                            let since = *stale_since.get_or_insert_with(Instant::now);
                            if since.elapsed() >= STALE_LIMIT {
                                if !std::mem::replace(&mut stale_said, true) {
                                    let msg = format!("the runner (pid {pid}) still runs the binary it started with, {} minutes after a new one was installed: it restarts into the new one once nothing runs under it", STALE_LIMIT.as_secs() / 60);
                                    tracing::warn!("{msg}");
                                    crash_log(&opts.state_dir, rot, &msg);
                                }
                                if !crate::rt::blocking(move || busy_under(pid)).await.unwrap_or(true) {
                                    break Exit::Upgrade;
                                }
                            }
                        } else {
                            stale_since = None;
                            stale_said = false;
                        }
                    }
                }
            }
        };

        match exit {
            Exit::Shutdown(sig) => {
                tracing::info!(signal = sig, "shutdown requested; stopping child");
                if let Some(mut c) = candidate.take() {
                    stop_child(&mut c.exited, &mut c.control).await;
                }
                stop_child(&mut exited, &mut control).await;
                sweep();
                return Ok(());
            }
            Exit::Upgrade => {
                tracing::info!("binary changed on disk; restarting child into new version");
                stop_child(&mut exited, &mut control).await;
                backoff = MIN_BACKOFF;
                continue;
            }
            Exit::RetiringFinished { delay, next_backoff } => {
                if let Some(d) = delay.filter(|d| !d.is_zero()) {
                    let pause = crate::rt::sleep(d).fuse();
                    futures::pin_mut!(pause);
                    loop {
                        futures::select_biased! {
                            sig = signals.next().fuse() => match sig {
                                Some(crate::rt::SIGHUP) => {}
                                _ => {
                                    sweep();
                                    return Ok(());
                                }
                            },
                            () = pause => break,
                        }
                    }
                }
                backoff = next_backoff;
                continue;
            }
            Exit::Child((code, _)) if takes == Takes::Successor && code == Some(i32::from(HANDOVER_EXIT)) => {
                // The runner stopped to take up the new binary, its terminals handed over.
                handed = match handover {
                    Some(h) => h.finish().await,
                    None => None,
                };
                tracing::info!(
                    generation,
                    terminals = handed.as_ref().map_or(0, crate::os::supervise::Terminals::len),
                    "the runner stopped to take up the new binary; starting it as a fresh process"
                );
                backoff = MIN_BACKOFF;
            }
            Exit::Child((_, status)) => {
                if started.elapsed() >= HEALTHY {
                    backoff = MIN_BACKOFF;
                    quick_ends = 0;
                    if state.previous_healthy.as_ref() != Some(&state.current) {
                        // Mark current healthy so future upgrades can roll back to it (N-1).
                        let _ = state.save(&saved);
                    }
                } else {
                    let target = state.rollback_target(&own);
                    if target != state.current {
                        quick_ends += 1;
                        if quick_ends >= ROLLBACK_CRASH_LIMIT {
                            let msg = format!(
                                "the build the runner was upgraded to ({}) ended {quick_ends} times soon after it started: rolling back to N-1 ({})",
                                state.current.exe.display(),
                                target.exe.display()
                            );
                            tracing::error!("{msg}");
                            crash_log(&opts.state_dir, rot, &msg);
                            state.current = target;
                            state.previous_healthy = None;
                            let _ = state.save(&saved);
                            quick_ends = 0;
                        }
                    }
                }
                let msg = format!(
                    "generation {generation} exited ({status}) after {:?}; restarting in ~{:?}",
                    started.elapsed(),
                    backoff
                );
                tracing::error!("{msg}");
                crash_log(&opts.state_dir, rot, &msg);
                let pause = crate::rt::sleep(crate::sup::jitter(backoff)).fuse();
                futures::pin_mut!(pause);
                loop {
                    futures::select_biased! {
                        sig = signals.next().fuse() => match sig {
                            Some(crate::rt::SIGHUP) => {}
                            _ => {
                                sweep();
                                return Ok(());
                            }
                        },
                        () = pause => break,
                    }
                }
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
        }
    }
}

/// The supervisor's unit let go of as it stops, its child stopped: what's left of it killed but Slates' anchor and
/// daemons, which outlive it with every workspace volume they hold ([`crate::os::supervise::sweep_unit`]).
fn sweep() {
    let killed = crate::os::supervise::sweep_unit();
    if killed > 0 {
        tracing::info!(killed, "processes left in the unit as it stops, killed: Slates' anchor goes on with its workspaces");
    }
}

/// How the candidate ended, when there is one (never, else).
async fn candidate_exit(c: &mut Option<Candidate>) -> String {
    match c {
        Some(c) => (&mut c.exited).await.map_or_else(|_| "waiter lost".to_owned(), |(_, d)| d),
        None => std::future::pending().await,
    }
}

/// Fires when a delayed promoted-candidate respawn becomes due (never, when none is scheduled).
async fn candidate_respawn_due(at: Option<Instant>) {
    match at {
        Some(deadline) => crate::rt::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// What the child (or same-user local CLI upgrade) asks of its supervisor (`crate::bluegreen::Supervisor`).
#[derive(serde::Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    #[serde(alias = "start_candidate")]
    Start {
        exe: PathBuf,
        args: Vec<String>,
        #[serde(default)]
        env: Vec<(String, String)>,
    },
    Promote {
        pid: u32,
    },
    Stop {
        pid: u32,
        /// At once (SIGKILL / TerminateProcess), not asked to shut down: a rollback.
        #[serde(default)]
        kill: bool,
    },
}

#[allow(clippy::too_many_arguments)]
async fn handle(
    r: Request,
    peer_pid: Option<u32>,
    active_pid: Option<u32>,
    candidate: &mut Option<Candidate>,
    state: &mut SuperviseState,
    saved: &Path,
    active_healthy: bool,
    generation: u64,
    ctl: Option<&Path>,
    candidate_log: Option<&Path>,
    pipe_logs: bool,
) -> serde_json::Value {
    use serde_json::json;
    // ALL mutating supervisor control RPCs (`Start`, `Promote`, `Stop`) MUST fail CLOSED unless
    // an active supervised child PID is known AND the OS-authenticated peer PID strictly matches it.
    let Some(active) = active_pid else {
        tracing::warn!(?peer_pid, "refused supervisor control request while active child pid is unknown");
        return json!({ "ok": false, "error": "unauthorized: supervisor has no active child pid" });
    };
    if peer_pid != Some(active) {
        tracing::warn!(?peer_pid, active, "refused supervisor control request from unauthenticated or non-active pid");
        return json!({ "ok": false, "error": format!("unauthorized caller pid {peer_pid:?} (active child is {active})") });
    }
    match r {
        Request::Start { exe, args, env } => {
            if let Some(c) = candidate.as_ref() {
                if crate::os::pid_alive(c.pid) {
                    return json!({ "ok": false, "error": format!("a new build is already starting (pid {})", c.pid) });
                }
                tracing::warn!(pid = c.pid, "cleaning up exited blue/green candidate before starting next candidate");
                *candidate = None;
            }
            let cmd = ChildCmd { exe, args };
            let mut spawn = spawn_cmd(&cmd, generation, ctl, &env);
            let cand_log = (!pipe_logs).then(|| candidate_log.map(Path::to_path_buf)).flatten();
            configure_child_stdio(&mut spawn, cand_log.as_deref(), pipe_logs);
            match ChildControl::spawn(&mut spawn) {
                Ok((mut child, control)) => {
                    if pipe_logs {
                        attach_child_pipes(&mut child);
                    }
                    let pid = child.id();
                    tracing::info!(pid, exe = %cmd.exe.display(), "a new build started beside the runner");
                    *candidate = Some(Candidate { pid, control, exited: spawn_waiter(child), cmd, promoted: false, started: Instant::now(), log_file: cand_log });
                    json!({ "ok": true, "pid": pid })
                }
                Err(e) => json!({ "ok": false, "error": format!("couldn't start {}: {e}", cmd.exe.display()) }),
            }
        }
        Request::Promote { pid } => match candidate {
            Some(c) if c.pid == pid => {
                c.promoted = true;
                c.started = Instant::now();
                if active_healthy || state.previous_healthy.is_none() {
                    state.previous_healthy = Some(state.current.clone());
                }
                state.current = c.cmd.clone();
                if let Err(e) = state.save(saved) {
                    tracing::warn!(error = %e, "couldn't remember the promoted build: a restart of the supervisor starts its own");
                }
                tracing::info!(pid, previous = ?state.previous_healthy.as_ref().map(|p| p.exe.display().to_string()), "the new build is promoted: it is the runner once the old one ends");
                json!({ "ok": true })
            }
            _ => json!({ "ok": false, "error": format!("no new build with pid {pid}") }),
        },
        Request::Stop { pid, kill } => match candidate.take() {
            Some(mut c) if c.pid == pid => {
                if kill {
                    c.control.kill().await;
                    let _ = crate::rt::timeout(Duration::from_secs(5), &mut c.exited).await;
                } else {
                    stop_child(&mut c.exited, &mut c.control).await;
                }
                tracing::info!(pid, kill, "the new build was stopped: the runner goes on as it was");
                json!({ "ok": true })
            }
            other => {
                *candidate = other;
                json!({ "ok": false, "error": format!("no new build with pid {pid}") })
            }
        },
    }
}

/// Cross-platform supervisor control endpoint (Unix domain socket on Linux/macOS, owner-DACL Named
/// Pipe on Windows), with OS-authenticated peer PID on every connection.
mod control {
    use std::path::Path;

    pub type Listener = crate::os::handover::ControlListener;

    pub struct Stream(crate::os::handover::ControlStream);

    pub fn listen(path: &Path) -> anyhow::Result<Listener> {
        Listener::bind(path)
    }

    /// The next connection (`None` on a failed accept); never, without a listener.
    pub async fn accept(l: Option<&Listener>) -> Option<Stream> {
        match l {
            Some(l) => l.accept().await.map(Stream),
            None => std::future::pending().await,
        }
    }

    impl Stream {
        pub fn peer_pid(&self) -> Option<u32> {
            self.0.peer_pid()
        }

        pub async fn request(&self) -> anyhow::Result<super::Request> {
            self.0.read_json().await
        }

        pub async fn answer(self, v: &serde_json::Value) {
            self.0.write_json(v).await;
        }
    }
}

async fn stop_child(exited: &mut oneshot::Receiver<Ended>, control: &mut ChildControl) {
    control.stop();
    if crate::rt::timeout(GRACE, &mut *exited).await.is_err() {
        tracing::warn!("child ignored the stop request for {GRACE:?}; killing");
        control.kill().await;
        let _ = crate::rt::timeout(Duration::from_secs(5), exited).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use anyhow::Context as _;

    #[cfg(unix)]
    #[test]
    fn a_new_build_is_started_promoted_and_killed_as_the_runner_asks() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let saved = dir.path().join("supervise-x.json");
            let v1 = dir.path().join("kiln-v1");
            std::fs::write(&v1, b"v1")?;
            let own = ChildCmd { exe: v1.clone(), args: vec!["agent".into()] };
            let mut state = SuperviseState { current: own.clone(), previous_healthy: None };
            let mut candidate = None;
            let ask = |json: &str| serde_json::from_str::<Request>(json).map_err(anyhow::Error::from);
            let start = ask(r#"{"op":"start_candidate","exe":"/bin/sleep","args":["60"],"env":[["KILN_TAKE_OVER_FROM","/x.sock"]]}"#)?;
            let v = handle(start, Some(100), Some(100), &mut candidate, &mut state, &saved, true, 1, None, None, false).await;
            let pid = v.get("pid").and_then(serde_json::Value::as_u64).and_then(|p| u32::try_from(p).ok()).context("no pid")?;
            assert!(crate::os::pid_alive(pid));
            // One live candidate at a time.
            let again = handle(ask(r#"{"op":"start","exe":"/bin/sleep","args":["60"]}"#)?, Some(100), Some(100), &mut candidate, &mut state, &saved, true, 1, None, None, false).await;
            assert_eq!(again.get("ok"), Some(&serde_json::Value::Bool(false)));
            // Peer-PID authentication fails CLOSED: rejects both wrong PID and missing (`None`) peer PID.
            let unauth = handle(ask(&format!(r#"{{"op":"promote","pid":{pid}}}"#))?, Some(999), Some(100), &mut candidate, &mut state, &saved, true, 1, None, None, false).await;
            assert_eq!(unauth.get("ok"), Some(&serde_json::Value::Bool(false)));
            let none_promote = handle(ask(&format!(r#"{{"op":"promote","pid":{pid}}}"#))?, None, Some(100), &mut candidate, &mut state, &saved, true, 1, None, None, false).await;
            assert_eq!(none_promote.get("ok"), Some(&serde_json::Value::Bool(false)), "peer_pid == None must fail closed on Promote");
            let none_stop = handle(ask(&format!(r#"{{"op":"stop","pid":{pid},"kill":true}}"#))?, None, Some(100), &mut candidate, &mut state, &saved, true, 1, None, None, false).await;
            assert_eq!(none_stop.get("ok"), Some(&serde_json::Value::Bool(false)), "peer_pid == None must fail closed on Stop");
            // Only the process it started is promoted; that is remembered along with N-1 rollback target.
            let wrong = handle(ask(&format!(r#"{{"op":"promote","pid":{}}}"#, pid + 1))?, Some(100), Some(100), &mut candidate, &mut state, &saved, true, 1, None, None, false).await;
            assert_eq!(wrong.get("ok"), Some(&serde_json::Value::Bool(false)));
            let ok = handle(ask(&format!(r#"{{"op":"promote","pid":{pid}}}"#))?, Some(100), Some(100), &mut candidate, &mut state, &saved, true, 1, None, None, false).await;
            assert_eq!(ok.get("ok"), Some(&serde_json::Value::Bool(true)));
            let loaded = SuperviseState::load(&saved, &own);
            assert_eq!(loaded.current, ChildCmd { exe: "/bin/sleep".into(), args: vec!["60".into()] });
            assert_eq!(loaded.previous_healthy, Some(own.clone()));
            assert_eq!(loaded.rollback_target(&ChildCmd { exe: PathBuf::from("/ancient"), args: vec![] }), own);
            // A rollback kills it outright.
            let stop = ask(&format!(r#"{{"op":"stop","pid":{pid},"kill":true}}"#))?;
            assert!(matches!(stop, Request::Stop { kill: true, .. }));
            let v = handle(stop, Some(100), Some(100), &mut candidate, &mut state, &saved, true, 1, None, None, false).await;
            assert_eq!(v.get("ok"), Some(&serde_json::Value::Bool(true)));
            assert!(candidate.is_none() && !crate::os::pid_alive(pid));
            assert!(matches!(ask(r#"{"op":"stop","pid":1}"#)?, Request::Stop { kill: false, .. }));
            Ok(())
        })
    }

    #[cfg(unix)]
    #[test]
    fn dead_candidate_is_cleaned_up_and_n_minus_1_rollback_prefers_previous_healthy() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let saved = dir.path().join("supervise-n1.json");
            let v0 = dir.path().join("v0");
            let v1 = dir.path().join("v1");
            let v2 = dir.path().join("v2");
            for p in [&v0, &v1, &v2] {
                std::fs::write(p, b"bin")?;
            }
            let own = ChildCmd { exe: v0, args: vec!["agent".into()] };
            let prev = ChildCmd { exe: v1, args: vec!["agent".into()] };
            let bad = ChildCmd { exe: v2, args: vec!["agent".into()] };
            let mut st = SuperviseState { current: bad.clone(), previous_healthy: Some(prev.clone()) };
            st.save(&saved)?;
            let loaded = SuperviseState::load(&saved, &own);
            assert_eq!(loaded.rollback_target(&own), prev, "rollback must choose N-1 (v1), not ancient v0");

            // A candidate that immediately exits must not block subsequent start_candidate calls.
            let mut candidate = None;
            let req1: Request = serde_json::from_str(r#"{"op":"start_candidate","exe":"/usr/bin/true","args":[]}"#)?;
            let r1 = handle(req1, Some(10), Some(10), &mut candidate, &mut st, &saved, true, 1, None, None, false).await;
            assert_eq!(r1.get("ok"), Some(&serde_json::Value::Bool(true)));
            if let Some(c) = candidate.as_mut() {
                let _ = crate::rt::timeout(Duration::from_secs(5), &mut c.exited).await;
            }
            let req2: Request = serde_json::from_str(r#"{"op":"start_candidate","exe":"/bin/sleep","args":["30"]}"#)?;
            let r2 = handle(req2, Some(10), Some(10), &mut candidate, &mut st, &saved, true, 1, None, None, false).await;
            assert_eq!(r2.get("ok"), Some(&serde_json::Value::Bool(true)), "dead candidate must not block next start: {r2}");
            if let Some(pid) = r2.get("pid").and_then(serde_json::Value::as_u64).and_then(|p| u32::try_from(p).ok()) {
                let stop: Request = serde_json::from_str(&format!(r#"{{"op":"stop","pid":{pid},"kill":true}}"#))?;
                let _ = handle(stop, Some(10), Some(10), &mut candidate, &mut st, &saved, true, 1, None, None, false).await;
            }
            Ok(())
        })
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_child_still_on_a_replaced_binary_is_seen_and_so_is_what_runs_under_it() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let exe = dir.path().join("prog");
        std::fs::copy("/bin/sh", &exe)?;
        // A child running `exe` that starts a process of its own.
        use std::os::unix::process::CommandExt as _;
        let spawn = || std::process::Command::new(&exe).args(["-c", "sleep 30 & wait"]).process_group(0).spawn();
        // A file just written can't be run while a process another test forks meanwhile still holds
        // it open for writing (until that process runs its own program): try again then.
        let mut started = spawn();
        for _ in 0..100 {
            match &started {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                    std::thread::sleep(Duration::from_millis(20));
                    started = spawn();
                }
                _ => break,
            }
        }
        let mut child = started?;
        let pid = child.id();
        // Until its sleep has started (a loaded machine may take a while).
        let until = |want: bool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while busy_under(pid) != want && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            busy_under(pid) == want
        };
        assert!(until(true), "its sleep runs under it");
        assert!(!runs_old_binary(pid, &exe), "it runs the binary on disk");
        // A new binary installed where it was (a new file, renamed into place): the child runs the old one.
        let next = dir.path().join("prog.next");
        std::fs::copy("/bin/sh", &next)?;
        std::fs::rename(&next, &exe)?;
        assert!(runs_old_binary(pid, &exe));
        // It and its sleep, as a group.
        let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(i32::try_from(pid)?), nix::sys::signal::Signal::SIGKILL);
        let _ = child.wait();
        assert!(until(false), "nothing runs under a process that is gone");
        Ok(())
    }

    #[test]
    fn how_children_take_up_a_new_binary() {
        let args = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(takes_upgrade(&args(&["server"])), Takes::Restart);
        // A runner takes up a new binary in place on Linux, and as a fresh process its supervisor
        // starts on macOS (where a process that re-executed itself loses the local network) and on
        // Windows (which has no exec), its agent sessions handed to the supervisor first (A1).
        let runner = if cfg!(any(target_os = "macos", windows)) { Takes::Successor } else { Takes::InPlace };
        assert_eq!(takes_upgrade(&args(&["--config=/c.toml", "agent", "--name", "x"])), runner);
    }

    #[test]
    fn control_requests_fail_closed_for_start_promote_and_stop() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let saved = dir.path().join("supervise-auth.json");
            let v1 = dir.path().join("v1");
            std::fs::write(&v1, b"bin")?;
            let own = ChildCmd { exe: v1, args: vec!["agent".into()] };
            let mut state = SuperviseState { current: own, previous_healthy: None };
            let mut candidate = None;
            let reqs = [
                r#"{"op":"start_candidate","exe":"/bin/sleep","args":["60"]}"#,
                r#"{"op":"promote","pid":42}"#,
                r#"{"op":"stop","pid":42,"kill":true}"#,
            ];
            let unauthorized_pairs = [(None, Some(100)), (Some(100), None), (None, None), (Some(999), Some(100))];
            for raw in reqs {
                for (peer_pid, active_pid) in unauthorized_pairs {
                    let req: Request = serde_json::from_str(raw)?;
                    let resp = handle(req, peer_pid, active_pid, &mut candidate, &mut state, &saved, true, 1, None, None, false).await;
                    assert_eq!(
                        resp.get("ok"),
                        Some(&serde_json::Value::Bool(false)),
                        "request {raw} with peer={peer_pid:?}, active={active_pid:?} must fail closed: {resp}"
                    );
                }
            }
            assert!(candidate.is_none());
            Ok(())
        })
    }

    #[test]
    fn promoted_candidate_crash_plan_enforces_rollback_limit_and_backoff() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let v0 = dir.path().join("v0");
        let v1 = dir.path().join("v1");
        let v2 = dir.path().join("v2");
        for p in [&v0, &v1, &v2] {
            std::fs::write(p, b"bin")?;
        }
        let own = ChildCmd { exe: v0, args: vec!["agent".into()] };
        let prev = ChildCmd { exe: v1, args: vec!["agent".into()] };
        let cand = ChildCmd { exe: v2, args: vec!["agent".into()] };
        let mut state = SuperviseState { current: cand.clone(), previous_healthy: Some(prev.clone()) };
        let quick = Duration::from_secs(2);

        // Crash #1: increment quick_ends to 1, stay on candidate, wait MIN_BACKOFF, double next backoff.
        let p1 = plan_candidate_crash(&cand, quick, 0, MIN_BACKOFF, &mut state, &own);
        assert!(!p1.rolled_back && p1.cmd == cand && p1.next_quick_ends == 1 && p1.delay == MIN_BACKOFF);
        assert_eq!(p1.next_backoff, MIN_BACKOFF * 2);

        // Crash #2: increment quick_ends to 2, stay on candidate, backoff doubled.
        let p2 = plan_candidate_crash(&cand, quick, p1.next_quick_ends, p1.next_backoff, &mut state, &own);
        assert!(!p2.rolled_back && p2.cmd == cand && p2.next_quick_ends == 2 && p2.delay == MIN_BACKOFF * 2);
        assert_eq!(p2.next_backoff, MIN_BACKOFF * 4);

        // Crash #3: hits ROLLBACK_CRASH_LIMIT (3), rolls back to N-1 (`prev`), non-zero delay.
        let p3 = plan_candidate_crash(&cand, quick, p2.next_quick_ends, p2.next_backoff, &mut state, &own);
        assert!(p3.rolled_back && p3.cmd == prev && p3.next_quick_ends == 0 && p3.delay == MIN_BACKOFF);
        assert_eq!(state.current, prev);
        assert_eq!(state.previous_healthy, None);

        // If `own` itself crashes repeatedly, NEVER spin with zero delay; back off up to MAX_BACKOFF.
        state.current = own.clone();
        let mut qe = 0u32;
        let mut bo = MIN_BACKOFF;
        for _ in 0..10 {
            let p = plan_candidate_crash(&own, quick, qe, bo, &mut state, &own);
            assert!(!p.rolled_back && p.cmd == own);
            assert!(p.delay >= MIN_BACKOFF && p.delay <= MAX_BACKOFF, "delay must never be zero: {:?}", p.delay);
            qe = p.next_quick_ends;
            bo = p.next_backoff;
        }
        assert_eq!(bo, MAX_BACKOFF);

        // Healthy uptime resets quick_ends and backoff.
        let ph = plan_candidate_crash(&own, HEALTHY, qe, bo, &mut state, &own);
        assert!(!ph.rolled_back && ph.next_quick_ends == 0 && ph.delay == MIN_BACKOFF && ph.next_backoff == MIN_BACKOFF * 2);
        Ok(())
    }

    #[test]
    fn crash_log_rotates_and_prunes_by_logging_config() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let rot = crate::log_lines::RotationConfig {
            max_age: Duration::from_secs(86_400),
            max_bytes: 120,
            max_files: 2,
        };
        for i in 0..8 {
            crash_log(dir.path(), rot, &format!("generation {i} exited unexpectedly with diagnostic payload"));
        }
        let mut archives = Vec::new();
        for e in std::fs::read_dir(dir.path())?.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with("crash.log.") {
                archives.push(e.path());
            }
        }
        assert!(dir.path().join("crash.log").exists(), "active crash.log must remain present");
        assert_eq!(archives.len(), 2, "crash.log archives must rotate and prune to max_files=2: {archives:?}");
        let mut combined = std::fs::read_to_string(dir.path().join("crash.log"))?;
        for a in &archives {
            combined.push_str(&std::fs::read_to_string(a)?);
        }
        assert!(combined.contains("generation 7"), "newest crash generation must be preserved: {combined}");
        assert!(combined.contains("generation 6"), "recent crash generation must be preserved: {combined}");
        assert!(!combined.contains("generation 0"), "oldest crash generation must be pruned: {combined}");
        Ok(())
    }

    #[test]
    fn pipes_child_logs_and_candidate_log_path_prevent_dual_writers() {
        let args = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert!(pipes_child_logs(&args(&["server"])), "server supervisor always pipes child logs");
        let agent_pipes = cfg!(any(target_os = "macos", windows));
        assert_eq!(pipes_child_logs(&args(&["agent"])), agent_pipes);
        let primary = Path::new("/var/log/kiln/kiln.log");
        let alt = PathBuf::from("/var/log/kiln/kiln.candidate.log");
        assert_eq!(candidate_log_path(primary), alt);
        assert_eq!(candidate_log_path(Path::new("/var/log/kiln/kilnlog")), PathBuf::from("/var/log/kiln/kilnlog.candidate"));
        // Consecutive Linux InPlace upgrades alternate kiln.log <-> kiln.candidate.log cleanly.
        let upgrade1 = next_candidate_log(Some(primary), Some(primary));
        assert_eq!(upgrade1.as_deref(), Some(alt.as_path()), "upgrade #1 moves candidate to kiln.candidate.log");
        let upgrade2 = next_candidate_log(Some(primary), upgrade1.as_deref());
        assert_eq!(upgrade2.as_deref(), Some(primary), "upgrade #2 moves candidate back to kiln.log");
        let upgrade3 = next_candidate_log(Some(primary), upgrade2.as_deref());
        assert_eq!(upgrade3.as_deref(), Some(alt.as_path()), "upgrade #3 alternates back to kiln.candidate.log");
        assert_eq!(next_candidate_log(None, Some(primary)), None);
    }
}
