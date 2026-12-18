//! Headroom (docs/headroom.md): a machine never gets so busy that what matters on it stops
//! working. The decisions are `kiln_ci::headroom`'s, pure code; this is the runner's side of them:
//! probing the targets at the intervals the engine derives, reading the machine (its disks'
//! counters, its free memory, each group of work's CPU, writes and memory), holding sessions'
//! next turns until the engine lets them start, pacing running groups to the shares it gives, and
//! keeping what it learned so a restart starts from it. It only ever slows what the runner itself
//! started (or what the user's service manager runs for agents), so it needs no privileges, and it
//! runs on the runner alone: with the server away, from settings it kept.

pub mod control;
mod ends;
pub mod messages;
mod pace;
mod probes;
pub mod settings;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use kiln_ci::headroom::{Answer, Engine, Group, Learned, Observation, Target, Waiting};
use parking_lot::{Condvar, Mutex};
use serde::Serialize;

pub use kiln_ci::headroom::Class;
pub use settings::{Push, Settings};
#[cfg(windows)]
pub(crate) use pace::{add_frozen_job_keys, ntpid_key};
pub(crate) use pace::record_frozen_job;

/// Lock-free snapshot of local headroom pressure & learned knees, updated on every `Engine::step`
/// and read directly by `reach::place` and `sense::health` with zero locks on hot paths.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Pressure {
    /// True while any local headroom target is actively alarmed.
    pub alarmed: bool,
    /// Write demand over active write budget (or learned safe knee) in permille (`> 1000` = over budget).
    pub write_pressure_pm: u32,
    /// CPU demand over active CPU budget (or learned safe knee) in permille (`> 1000` = over budget).
    pub cpu_pressure_pm: u32,
    /// Active write budget in bytes/sec (`0` = unlimited).
    pub budget_bps: u64,
    /// Active CPU budget in milli-CPUs (`0` = unlimited).
    pub cpu_budget_milli: u32,
    /// Learned safe write knee in bytes/sec (`0` = unknown).
    pub safe_bps: u64,
    /// Learned safe CPU knee in milli-CPUs (`0` = unknown).
    pub cpu_safe_milli: u32,
    /// Monotonic generation incremented whenever any pressure field changes.
    pub seq: u64,
}

impl Pressure {
    /// Worst pressure ratio across disk and CPU in permille (`>= 1000` means at or over budget).
    pub fn max_pressure_pm(self) -> u32 {
        self.write_pressure_pm.max(self.cpu_pressure_pm)
    }

    /// True while headroom is actively alarming or pacing work (`max_pressure_pm > 1000`).
    pub fn strained(self) -> bool {
        self.alarmed || self.max_pressure_pm() > 1_000
    }

    fn same_values(self, other: Self) -> bool {
        self.alarmed == other.alarmed
            && self.write_pressure_pm == other.write_pressure_pm
            && self.cpu_pressure_pm == other.cpu_pressure_pm
            && self.budget_bps == other.budget_bps
            && self.cpu_budget_milli == other.cpu_budget_milli
            && self.safe_bps == other.safe_bps
            && self.cpu_safe_milli == other.cpu_safe_milli
    }
}

struct AtomicPressure {
    alarmed: AtomicBool,
    write_pressure_pm: AtomicU32,
    cpu_pressure_pm: AtomicU32,
    budget_bps: AtomicU64,
    cpu_budget_milli: AtomicU32,
    safe_bps: AtomicU64,
    cpu_safe_milli: AtomicU32,
    /// Even/odd seqlock counter: odd while a writer is updating fields, even when quiescent.
    seq: AtomicU64,
}

impl AtomicPressure {
    const fn new() -> Self {
        Self {
            alarmed: AtomicBool::new(false),
            write_pressure_pm: AtomicU32::new(0),
            cpu_pressure_pm: AtomicU32::new(0),
            budget_bps: AtomicU64::new(0),
            cpu_budget_milli: AtomicU32::new(0),
            safe_bps: AtomicU64::new(0),
            cpu_safe_milli: AtomicU32::new(0),
            seq: AtomicU64::new(0),
        }
    }

    /// Lock-free seqlock read: loops until two surrounding sequence loads match and are even,
    /// guaranteeing callers never observe a torn snapshot across the 7 fields.
    fn load(&self) -> Pressure {
        loop {
            let s1 = self.seq.load(Ordering::Acquire);
            if s1 & 1 != 0 {
                std::hint::spin_loop();
                continue;
            }
            let p = Pressure {
                alarmed: self.alarmed.load(Ordering::Relaxed),
                write_pressure_pm: self.write_pressure_pm.load(Ordering::Relaxed),
                cpu_pressure_pm: self.cpu_pressure_pm.load(Ordering::Relaxed),
                budget_bps: self.budget_bps.load(Ordering::Relaxed),
                cpu_budget_milli: self.cpu_budget_milli.load(Ordering::Relaxed),
                safe_bps: self.safe_bps.load(Ordering::Relaxed),
                cpu_safe_milli: self.cpu_safe_milli.load(Ordering::Relaxed),
                seq: s1,
            };
            std::sync::atomic::fence(Ordering::Acquire);
            let s2 = self.seq.load(Ordering::Relaxed);
            if s1 == s2 {
                return p;
            }
            std::hint::spin_loop();
        }
    }

    /// Lock-free seqlock write: returns `Some((was_strained, now_strained))` when any value field
    /// changed, or `None` if `p` matches the already-published snapshot.
    fn store(&self, p: Pressure) -> Option<(bool, bool)> {
        if self.load().same_values(p) {
            return None;
        }
        let mut s = self.seq.load(Ordering::Acquire);
        loop {
            if s & 1 != 0 {
                std::hint::spin_loop();
                s = self.seq.load(Ordering::Acquire);
                continue;
            }
            match self.seq.compare_exchange_weak(s, s.wrapping_add(1), Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => break,
                Err(actual) => s = actual,
            }
        }
        let was_strained = self.alarmed.load(Ordering::Relaxed)
            || self.write_pressure_pm.load(Ordering::Relaxed).max(self.cpu_pressure_pm.load(Ordering::Relaxed)) > 1_000;
        std::sync::atomic::fence(Ordering::Release);
        self.alarmed.store(p.alarmed, Ordering::Release);
        self.write_pressure_pm.store(p.write_pressure_pm, Ordering::Release);
        self.cpu_pressure_pm.store(p.cpu_pressure_pm, Ordering::Release);
        self.budget_bps.store(p.budget_bps, Ordering::Release);
        self.cpu_budget_milli.store(p.cpu_budget_milli, Ordering::Release);
        self.safe_bps.store(p.safe_bps, Ordering::Release);
        self.cpu_safe_milli.store(p.cpu_safe_milli, Ordering::Release);
        self.seq.store(s.wrapping_add(2), Ordering::Release);
        Some((was_strained, p.strained()))
    }
}

static PRESSURE: AtomicPressure = AtomicPressure::new();

/// Reads the newest lock-free local headroom pressure snapshot (zero locks, safe on hot paths).
pub fn pressure() -> Pressure {
    PRESSURE.load()
}

/// Completes when local headroom pressure transitions between calm and strained (or changes while
/// strained), allowing placement loops to wake immediately without polling.
pub fn pressure_changed() -> impl std::future::Future<Output = ()> {
    SHARED.pressure_changed.listen()
}

fn publish_pressure_into(cell: &AtomicPressure, notify: &crate::rt::Changed, p: Pressure) {
    if let Some((was_strained, now_strained)) = cell.store(p)
        && (was_strained != now_strained || now_strained)
    {
        notify.notify();
    }
}

fn publish_pressure(p: Pressure) {
    publish_pressure_into(&PRESSURE, &SHARED.pressure_changed, p);
}

#[cfg(test)]
pub(crate) fn set_pressure_for_tests(p: Pressure) {
    publish_pressure(p);
}

/// RAII test guard serializing mutations of process-global [`PRESSURE`] across concurrent unit
/// tests and unconditionally restoring calm [`Pressure::default()`] on drop.
#[cfg(test)]
pub(crate) struct PressureTestGuard {
    _guard: parking_lot::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl Drop for PressureTestGuard {
    fn drop(&mut self) {
        publish_pressure(Pressure::default());
    }
}

#[cfg(test)]
pub(crate) fn pressure_test_guard() -> PressureTestGuard {
    static LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
    let guard = LOCK.lock();
    publish_pressure(Pressure::default());
    PressureTestGuard { _guard: guard }
}

fn pressure_from_status(s: &kiln_ci::headroom::Status) -> Pressure {
    let alarmed = s.active_alarmed;
    let u64_pos = |v: Option<f64>| v.filter(|x| x.is_finite() && *x > 0.0).map_or(0, |x| x.round().min(u64::MAX as f64) as u64);
    let milli_pos = |v: Option<f64>| v.filter(|x| x.is_finite() && *x > 0.0).map_or(0, |x| (x * 1000.0).round().min(f64::from(u32::MAX)) as u32);
    let ratio_pm = |demand: f64, limit: Option<f64>| -> u32 {
        match limit.filter(|l| l.is_finite() && *l > 0.0) {
            Some(l) if demand.is_finite() && demand > 0.0 => ((demand / l) * 1000.0).round().clamp(0.0, f64::from(u32::MAX)) as u32,
            _ => 0,
        }
    };
    let write_demand = s.wanted_bps.max(s.delivered_bps.unwrap_or(0.0));
    let write_limit = s.budget_bps.or(s.safe_bps);
    let cpu_limit = s.cpu_budget.or(s.cpu_safe);
    Pressure {
        alarmed,
        write_pressure_pm: ratio_pm(write_demand, write_limit),
        cpu_pressure_pm: ratio_pm(s.wanted_cpu, cpu_limit),
        budget_bps: u64_pos(s.budget_bps),
        cpu_budget_milli: milli_pos(s.cpu_budget),
        safe_bps: u64_pos(s.safe_bps),
        cpu_safe_milli: milli_pos(s.cpu_safe),
        seq: 0,
    }
}

/// The settings file in the runner's headroom folder.
const SETTINGS: &str = "settings.json";
/// What the engine learned, kept between runs.
const LEARNED: &str = "learned.json";

/// Who may start their next turn.
#[derive(Default)]
struct Admit {
    /// Sessions let in, until their turn ends (or they do).
    granted: HashMap<String, u64>,
    /// Sessions held, since when (µs since the epoch).
    waiting: HashMap<String, u64>,
    /// Sessions whose turn ended since the engine last looked.
    ended: Vec<String>,
    /// Sessions let in whose held work hasn't been woken for yet (each wakes once a grant).
    fresh: std::collections::HashSet<String>,
}

struct Shared {
    /// A runner started headroom in this process (else every session is let in, as before).
    running: AtomicBool,
    enabled: AtomicBool,
    /// Another process of this machine paces; this one only holds work back.
    standby: AtomicBool,
    admit: Mutex<Admit>,
    /// Held sessions wait on this; the engine notifies it when one may start (`crate::rt::Changed`, no lock; goal 5,
    /// plan 01a1a59c2aae, its top goal: it was an event-listener `Event`, its list behind a `Mutex`).
    room: crate::rt::Changed,
    /// Lock-free wakeup for placement/LB loops when local headroom pressure transitions calm <-> strained.
    pressure_changed: crate::rt::Changed,
    kick: (Mutex<bool>, Condvar),
    pushed: Mutex<Option<Settings>>,
    latest: Mutex<Option<String>>,
    changed: crate::rt::Notify,
    /// Sessions a person paused ([`pause`]): their groups held stopped, paced or not.
    paused: Mutex<HashSet<String>>,
    /// Sessions known to be subagents (slowed after child tool calls/reach commands, before primary
    /// agent harnesses).
    subagents: Mutex<HashSet<String>>,
    /// Each host-mode agent session's root harness process `(pid, start)` so spawned child calls
    /// (`cargo`, `rustc`, etc.) are paced first without touching the interactive harness itself,
    /// and recycled OS PIDs can never inherit stale harness immunity.
    harness_pids: Mutex<HashMap<String, pace::Proc>>,
    /// Reach command groups started directly by a person (never slowed).
    person_groups: Mutex<HashSet<String>>,
}

static SHARED: LazyLock<Shared> = LazyLock::new(|| Shared {
    running: AtomicBool::new(false),
    enabled: AtomicBool::new(true),
    standby: AtomicBool::new(false),
    admit: Mutex::new(Admit::default()),
    room: crate::rt::Changed::new(),
    pressure_changed: crate::rt::Changed::new(),
    kick: (Mutex::new(false), Condvar::new()),
    pushed: Mutex::new(None),
    latest: Mutex::new(None),
    changed: crate::rt::Notify::new(),
    paused: Mutex::new(HashSet::new()),
    subagents: Mutex::new(HashSet::new()),
    harness_pids: Mutex::new(HashMap::new()),
    person_groups: Mutex::new(HashSet::new()),
});

/// Marks whether `session` is a subagent so headroom slows it before primary harnesses and after
/// child tool/reach processes.
pub fn mark_subagent(session: &str, is_subagent: bool) {
    if session.is_empty() {
        return;
    }
    let mut s = SHARED.subagents.lock();
    if is_subagent {
        s.insert(session.to_owned());
    } else {
        s.remove(session);
    }
}

/// Records `session`'s host harness root PID (captured with its OS start time) so spawned child
/// builds/tool calls are targeted first and recycled PIDs can never inherit stale immunity.
pub fn set_harness_pid(session: &str, pid: Option<u32>) {
    if session.is_empty() {
        return;
    }
    let proc = pid.and_then(pace::Proc::of);
    let mut h = SHARED.harness_pids.lock();
    match proc {
        Some(p) => {
            h.insert(session.to_owned(), p);
        }
        None => {
            h.remove(session);
        }
    }
}

pub(super) fn clear_harness_pid(session: &str) {
    if !session.is_empty() {
        SHARED.harness_pids.lock().remove(session);
        SHARED.subagents.lock().remove(session);
    }
}

/// Removes stale `harness_pids` entries whose recorded `(pid, start)` is no longer alive so
/// recycled PIDs can never inherit interactive harness immunity.
fn prune_dead_harness_pids() {
    let entries: Vec<(String, pace::Proc)> = SHARED.harness_pids.lock().iter().map(|(s, p)| (s.clone(), p.clone())).collect();
    if entries.is_empty() {
        return;
    }
    let dead: Vec<(String, pace::Proc)> = entries.into_iter().filter(|(_, p)| !p.alive()).collect();
    if dead.is_empty() {
        return;
    }
    let mut h = SHARED.harness_pids.lock();
    for (s, p) in dead {
        if h.get(&s).is_some_and(|cur| cur.same(&p)) {
            h.remove(&s);
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub(super) fn harness_pid(session: &str) -> Option<u32> {
    let proc = SHARED.harness_pids.lock().get(session).cloned()?;
    if proc.alive() {
        return Some(proc.pid);
    }
    let mut h = SHARED.harness_pids.lock();
    if h.get(session).is_some_and(|cur| cur.same(&proc)) {
        h.remove(session);
    }
    None
}

pub(super) fn is_harness_pid(pid: u32) -> bool {
    let matches: Vec<(String, pace::Proc)> = SHARED
        .harness_pids
        .lock()
        .iter()
        .filter(|(_, p)| p.pid == pid)
        .map(|(s, p)| (s.clone(), p.clone()))
        .collect();
    if matches.is_empty() {
        return false;
    }
    let mut alive = false;
    let mut stale = Vec::new();
    for (s, p) in matches {
        if p.alive() {
            alive = true;
        } else {
            stale.push((s, p));
        }
    }
    if !stale.is_empty() {
        let mut h = SHARED.harness_pids.lock();
        for (s, p) in stale {
            if h.get(&s).is_some_and(|cur| cur.same(&p)) {
                h.remove(&s);
            }
        }
    }
    alive
}

/// Marks a `reach` run group started directly by a person (never slowed by headroom).
pub fn mark_person_group(name: &str, active: bool) {
    if name.is_empty() {
        return;
    }
    let mut p = SHARED.person_groups.lock();
    if active {
        p.insert(name.to_owned());
    } else {
        p.remove(name);
    }
}

fn kick() {
    let (lock, cv) = &SHARED.kick;
    *lock.lock() = true;
    cv.notify_one();
}

fn now_us() -> u64 {
    u64::try_from(crate::util::now_ms()).unwrap_or(0).saturating_mul(1000)
}

/// May agent session `session` start its next turn now? A person's own message always may. When
/// it may not, it's held, and [`room`] completes when the engine lets it start. Cheap, and always
/// yes where no runner started headroom.
pub fn admit(session: &str, class: Class) -> bool {
    let s = &*SHARED;
    // W05-R03: an unbound core has no session whose turn can be granted or released, just as
    // `turn_ended` and the message meter ignore it. It must not enter another runner's ledger.
    if session.is_empty() || !s.running.load(Ordering::Acquire) || !s.enabled.load(Ordering::Acquire) || class == Class::Runner {
        return true;
    }
    let now = now_us();
    let mut a = s.admit.lock();
    if a.granted.get(session).is_some_and(|until| *until > now) {
        return true;
    }
    a.granted.remove(session);
    let first = !a.waiting.contains_key(session);
    a.waiting.entry(session.to_owned()).or_insert(now);
    drop(a);
    if first {
        tracing::info!(session, "headroom: held until the engine lets it in");
        kick();
    }
    false
}

/// A session's turn ended: its place goes, and what the turn took is learned.
pub fn turn_ended(session: &str) {
    if session.is_empty() || !SHARED.running.load(Ordering::Acquire) {
        return;
    }
    let mut a = SHARED.admit.lock();
    a.granted.remove(session);
    a.fresh.remove(session);
    a.ended.push(session.to_owned());
}

/// Completes when held work may be worth asking about again: listening starts when this is
/// called, so room given before it's awaited still wakes it.
pub fn room() -> impl std::future::Future<Output = ()> {
    SHARED.room.listen()
}

/// Whether `session` was let in since its held work last woke for it (once a grant: what wakes
/// for it takes it).
pub fn take_grant(session: &str) -> bool {
    SHARED.admit.lock().fresh.remove(session)
}

/// Whether `session` is held now.
pub fn held(session: &str) -> bool {
    SHARED.admit.lock().waiting.contains_key(session)
}

/// A person pauses agent session `session` (`on`), or resumes it: its processes stop where they
/// are, held by the pacer whether or not headroom paces, and its guard starts them again should the
/// runner end (docs/headroom.md, "Failing safe"). Why it can't be paused here, when it can't.
pub fn pause(session: &str, on: bool) -> Result<(), String> {
    let s = &*SHARED;
    if on {
        if !s.running.load(Ordering::Acquire) {
            return Err("its machine's runner doesn't pace its work, so it can't stop an agent's processes".to_owned());
        }
        if pace::how() == "none" {
            return Err("its machine gives kiln no way to stop an agent's processes (no cgroup of kiln's own there)".to_owned());
        }
        s.paused.lock().insert(session.to_owned());
    } else {
        s.paused.lock().remove(session);
    }
    kick();
    Ok(())
}

/// `dir`, a CI job's group, is paused (`crate::runner::freeze`) while `paused`: the pacer never
/// stops it or lets it go on meanwhile, so a pause holds whatever pacing was doing.
pub fn paused_elsewhere(dir: &Path, paused: bool) {
    pace::held_elsewhere(dir, paused);
}

/// The pacer's shares with each group a person paused ([`pause`]) held all the time: at 0 it never
/// runs, and only while a guard runs that will start it again. On macOS/Windows, where automatic
/// pacing only enumerates `tools:<session>` child groups, also target `session:<session>` directly
/// so an explicit human pause stops the session's processes even when zero child tools are active.
fn with_paused(shares: &mut HashMap<PathBuf, f64>, groups: &[pace::Group], paused: &HashSet<String>) {
    for g in groups.iter().filter(|g| g.session.as_ref().is_some_and(|s| paused.contains(s))) {
        shares.insert(g.dir.clone(), 0.0);
    }
    #[cfg(not(target_os = "linux"))]
    for s in paused {
        shares.insert(PathBuf::from(format!("session:{s}")), 0.0);
    }
}

/// What a runner's headroom works from.
#[derive(Clone, Debug)]
pub struct Ctx {
    /// `<state>/headroom`: its settings, what it learned, its note of what it paced.
    pub dir: PathBuf,
    /// The server the runner reports to: its health is a target (`Settings::automatic`).
    pub server_url: String,
    /// The runner's data folder: a sync there is a target (`Settings::automatic`).
    pub data_dir: PathBuf,
}

/// The runner's headroom, for whoever reports it to the server.
#[derive(Clone)]
pub struct Handle;

impl Handle {
    /// What the server sent (`ServerMsg::Headroom`, read by `wire::payload`): applied at once, and
    /// kept for the next start.
    pub fn push(&self, p: Push) {
        match p.settings.validated().map(|s| (s, p.standby)) {
            Ok((s, standby)) => {
                SHARED.standby.store(standby, Ordering::Release);
                *SHARED.pushed.lock() = Some(s);
                kick();
            }
            Err(e) => tracing::warn!(error = %e, "headroom: settings from the server don't read; keeping the ones in use"),
        }
    }

    /// The newest status (JSON [`Status`]).
    pub fn latest(&self) -> Option<String> {
        SHARED.latest.lock().clone()
    }

    /// Completes when the status changed since it was last read through here.
    pub async fn changed(&self) {
        SHARED.changed.notified().await;
    }
}

/// The argument that makes kiln a pacer's guard (`kiln headroom-guard <record>`).
pub const GUARD_ARG: &str = pace::GUARD_ARG;

/// `kiln headroom-guard <record>`: a pacer's guard, which starts again what its pacer stopped once
/// the pacer ends, however it ends (docs/headroom.md, "Failing safe").
pub fn guard_main(record: Option<std::ffi::OsString>) -> std::process::ExitCode {
    match record {
        Some(r) => pace::guard(Path::new(&r)),
        None => std::process::ExitCode::FAILURE,
    }
}

/// Starts headroom for this runner (once per process; later calls get the same).
pub fn start(ctx: Ctx) -> Handle {
    if SHARED.running.swap(true, Ordering::AcqRel) {
        return Handle;
    }
    let settings = read_json::<Settings>(&ctx.dir.join(SETTINGS)).and_then(|s| s.validated().ok()).unwrap_or_default();
    apply_shared(&settings);
    let spawned = std::thread::Builder::new().name("kiln-headroom".into()).spawn(move || run(ctx, settings));
    if let Err(e) = spawned {
        tracing::warn!(error = %e, "headroom: couldn't start; work starts unchecked");
        SHARED.running.store(false, Ordering::Release);
    }
    Handle
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn apply_shared(s: &Settings) {
    SHARED.enabled.store(s.enabled, Ordering::Release);
}

/// The targets probed: the settings' own, and kiln's when `automatic`.
fn targets(s: &Settings, ctx: &Ctx) -> Vec<settings::Target> {
    let server = ctx.server_url.trim_end_matches('/');
    targets_for(s, ctx, server.starts_with("http://") && server_here(server))
}

/// [`targets`], told whether the server the runner reports to runs on this machine (`here`).
fn targets_for(s: &Settings, ctx: &Ctx, here: bool) -> Vec<settings::Target> {
    let mut out = Vec::new();
    if s.automatic {
        out.push(settings::Target { name: "runner disk".into(), probe: settings::Probe::Fsync { path: ctx.data_dir.display().to_string() }, tolerance_ms: None, window_ms: None });
        // Whether messages get through to this runner's agents, whatever their harness (`messages`):
        // measured on what they're handed, never probed, at a person's tolerance (a person's message).
        out.push(settings::Target { name: messages::TARGET.into(), probe: settings::Probe::Messages, tolerance_ms: None, window_ms: None });
        // The server's health, and its delay, only where it runs on this machine: work elsewhere
        // can't slow it, and paced for it anyway it's held for nothing. On 2026-11-05 the Mac
        // runners learned production's latency (its own machine loaded) as harm their builds did,
        // and held every agent's run to about 1% of a CPU (goal 8, plan 01a1a59c2b29 step 5).
        if here && ctx.server_url.starts_with("http://") {
            let server = ctx.server_url.trim_end_matches('/');
            out.push(settings::Target { name: "kiln server".into(), probe: settings::Probe::Http { url: format!("{server}/healthz") }, tolerance_ms: None, window_ms: None });
            // The server's own delay (docs/priority.md; goal 8, plan 01a1a59c2b29 step 5): when its
            // shards run ready work late, the legs and agents beside it are what's slowed first.
            // What it answers is how late, on average, its ready work ran since the last look, so
            // its tolerance is its shards' own clock, their probes' period (ready work a whole
            // period late on average is a server behind), and trouble is caught within the
            // time a person waits, as every other target's is (`settings::DEFAULT_TOLERANCE_MS`).
            let period = u32::try_from(crate::shard_health::PERIOD.as_millis()).unwrap_or(u32::MAX);
            out.push(settings::Target {
                name: SERVER_DELAY.into(),
                probe: settings::Probe::Delay { url: format!("{server}/healthz/delay") },
                tolerance_ms: Some(period),
                window_ms: Some(settings::DEFAULT_TOLERANCE_MS),
            });
        }
    }
    out.extend(s.targets.iter().cloned());
    out
}

/// The target of the server's own delay ([`targets`]).
const SERVER_DELAY: &str = "kiln server delay";

/// Whether the kiln server at `url` (`http://host:port`) runs on this machine, worked out once: an
/// address of its is loopback, or one this machine may bind. Its delay is then what kiln's own work
/// beside it can cause; elsewhere slowing it wouldn't help the server.
fn server_here(url: &str) -> bool {
    static HERE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *HERE.get_or_init(|| {
        use std::net::ToSocketAddrs as _;
        let Some(rest) = url.strip_prefix("http://") else { return false };
        let host = rest.split('/').next().unwrap_or_default();
        let addr = if host.contains(':') && !host.ends_with(']') { host.to_owned() } else { format!("{host}:80") };
        addr.to_socket_addrs().into_iter().flatten().any(|a| a.ip().is_loopback() || std::net::UdpSocket::bind((a.ip(), 0)).is_ok())
    })
}

/// One group of work, as the status shows it.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct GroupStatus {
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    pub cpu_pct: u32,
    pub write_mb_s: u32,
    pub mem_mb: u64,
    /// Its share of time, in percent (100: full speed).
    pub share: u8,
    pub why: String,
}

/// A session held, as the status shows it.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct HeldStatus {
    pub session: String,
    pub since_ms: i64,
    pub why: String,
    /// When it's expected to start (ms since the epoch), when known.
    pub at_ms: Option<i64>,
}

/// What a runner reports (`AgentMsg::HeadroomStatus`).
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Status {
    /// The fingerprint of the settings in use ([`Settings::fingerprint`]).
    pub settings: String,
    pub enabled: bool,
    /// How this machine paces work: `cgroup`, or `none` (work only waits to start).
    pub pacing: &'static str,
    #[serde(flatten)]
    pub engine: kiln_ci::headroom::Status,
    pub probe_every_ms: BTreeMap<String, f64>,
    pub groups: Vec<GroupStatus>,
    pub held: Vec<HeldStatus>,
    /// What changed last, and why.
    pub events: Vec<String>,
}

/// The work volume's write rate from its disks' own counters:
/// - Linux: `/proc/diskstats` (sectors written and busy ms, scoped to the work volume's underlying
///   physical devices where resolved, else all physical whole devices).
/// - macOS: `crate::os::sense_disk_macos::Device` (IOKit `IOBlockStorageDriver` `Statistics` write
///   bytes, eliminating the 80 KB/s fallback).
/// - Windows: `crate::os::sense_disk_windows::Device` (`IOCTL_DISK_PERFORMANCE` write bytes and
///   calibrated busy time).
#[derive(Default)]
struct Disks {
    /// Block device names backing the runner's work volume (`None`: fall back to all physical
    /// whole devices in `/proc/diskstats` on Linux).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    only: Option<HashSet<String>>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    last: Option<(std::time::Instant, BTreeMap<String, (u64, u64)>)>,
    #[cfg(target_os = "macos")]
    macos: Option<crate::os::sense_disk_macos::Device>,
    #[cfg(target_os = "macos")]
    last_macos: Option<(std::time::Instant, u64)>,
    #[cfg(windows)]
    windows: Option<crate::os::sense_disk_windows::Device>,
    #[cfg(windows)]
    last_windows: Option<(std::time::Instant, u64, Option<u64>)>,
}

impl Disks {
    fn for_dir(work_dir: &Path) -> Self {
        #[cfg(target_os = "linux")]
        {
            let only = crate::os::sense_disk_linux::facts(work_dir)
                .filter(|s| !s.network)
                .map(|s| s.devices.into_iter().filter(|d| !d.name.is_empty() && !matches!(d.kind, kiln_ci::facts::DeviceKind::Ram | kiln_ci::facts::DeviceKind::Network)).map(|d| d.name).collect::<HashSet<_>>())
                .filter(|set| !set.is_empty());
            Self { only, last: None }
        }
        #[cfg(target_os = "macos")]
        {
            Self { only: None, last: None, macos: crate::os::sense_disk_macos::Device::of(work_dir), last_macos: None }
        }
        #[cfg(windows)]
        {
            Self { only: None, last: None, windows: crate::os::sense_disk_windows::Device::of(work_dir), last_windows: None }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            let _ = work_dir;
            Self::default()
        }
    }

    /// Each tracked block device's sectors written and milliseconds busy (Linux `/proc/diskstats`).
    #[cfg(target_os = "linux")]
    fn counters(&self) -> Option<BTreeMap<String, (u64, u64)>> {
        let text = std::fs::read_to_string("/proc/diskstats").ok()?;
        let mut out = BTreeMap::new();
        for line in text.lines() {
            let f: Vec<&str> = line.split_whitespace().collect();
            let (Some(name), Some(sectors), Some(busy)) = (f.get(2), f.get(9).and_then(|v| v.parse::<u64>().ok()), f.get(12).and_then(|v| v.parse::<u64>().ok())) else { continue };
            let include = match &self.only {
                Some(names) => names.contains(*name),
                // Whole physical devices only: a partition or a mapper would count the same writes twice.
                None => !name.starts_with("loop") && !name.starts_with("ram") && !name.starts_with("zram") && Path::new("/sys/block").join(name).join("device").exists(),
            };
            if include {
                out.insert((*name).to_owned(), (sectors, busy));
            }
        }
        (!out.is_empty()).then_some(out)
    }

    /// Bytes written a second since the last read, and the shortest idle time (ms; none when none
    /// wrote or OS has no busy counter) of any tracked disk that wrote meanwhile: none on the
    /// first read, or where the system can't say.
    fn rate(&mut self) -> Option<(f64, Option<f64>)> {
        #[cfg(target_os = "linux")]
        {
            let now = std::time::Instant::now();
            let cur = self.counters()?;
            let out = self.last.as_ref().map(|(at, before)| {
                let span = now.duration_since(*at);
                let span_ms = span.as_secs_f64() * 1e3;
                let written: u64 = cur.iter().map(|(d, (s, _))| s.saturating_sub(before.get(d).map_or(*s, |b| b.0))).sum();
                let idle = cur
                    .iter()
                    .filter_map(|(d, (s, busy))| {
                        let (s0, busy0) = before.get(d)?;
                        (s > s0).then(|| (span_ms - busy.saturating_sub(*busy0) as f64).max(0.0))
                    })
                    .fold(None, |m: Option<f64>, i| Some(m.map_or(i, |m| m.min(i))));
                (written as f64 * 512.0 / span.as_secs_f64().max(f64::MIN_POSITIVE), idle)
            });
            self.last = Some((now, cur));
            out
        }
        #[cfg(target_os = "macos")]
        {
            let now = std::time::Instant::now();
            let cur = self.macos.as_mut()?.counters()?;
            let out = self.last_macos.map(|(at, prev_bytes)| {
                let secs = now.duration_since(at).as_secs_f64().max(f64::MIN_POSITIVE);
                (cur.write.bytes.saturating_sub(prev_bytes) as f64 / secs, None)
            });
            self.last_macos = Some((now, cur.write.bytes));
            out
        }
        #[cfg(windows)]
        {
            let now = std::time::Instant::now();
            let cur = self.windows.as_mut()?.counters()?;
            let out = self.last_windows.map(|(at, prev_bytes, prev_busy)| {
                let span = now.duration_since(at);
                let secs = span.as_secs_f64().max(f64::MIN_POSITIVE);
                let span_ms = secs * 1e3;
                let idle = match (cur.write.bytes > prev_bytes, cur.busy_ns, prev_busy) {
                    (true, Some(b1), Some(b0)) => Some((span_ms - b1.saturating_sub(b0) as f64 / 1e6).max(0.0)),
                    _ => None,
                };
                (cur.write.bytes.saturating_sub(prev_bytes) as f64 / secs, idle)
            });
            self.last_windows = Some((now, cur.write.bytes, cur.busy_ns));
            out
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            None
        }
    }
}

/// Memory the machine has free for new work, in bytes: MemAvailable on Linux; on macOS the room its
/// runner's sample and facts read ([`mac_free`]), so this guard holds work where the balancer sees no
/// room; what the system says is available elsewhere (reusing `sys` instead of allocating a fresh
/// `sysinfo::System` on every headroom step).
fn mem_free_with(sys: &mut sysinfo::System) -> f64 {
    #[cfg(target_os = "macos")]
    {
        let _ = sys;
        if let Some((pages, page)) = crate::os::sense::memory_pages() {
            return mac_free(&pages, page);
        }
    }
    #[cfg(target_os = "linux")]
    if let Some(kib) = std::fs::read_to_string("/proc/meminfo").ok().and_then(|t| t.lines().find_map(|l| l.strip_prefix("MemAvailable:")).and_then(|v| v.split_whitespace().next()).and_then(|v| v.parse::<f64>().ok())) {
        return kib * 1024.0;
    }
    sys.refresh_memory_specifics(sysinfo::MemoryRefreshKind::nothing().with_ram());
    sys.available_memory() as f64
}

#[cfg(test)]
fn mem_free() -> f64 {
    let mut sys = sysinfo::System::new();
    mem_free_with(&mut sys)
}

/// A Mac's memory free for new work, read from its pages as its runner's sample and facts read them
/// ([`kiln_ci::facts::VmPages::room`]: its free and purgeable pages and its inactive pages of files'
/// contents, and while its swap is in use no more than its free pages and the inactive ones beyond what
/// its compressor holds; kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 32). This guard read `kern.memorystatus_level`
/// of `hw.memsize` before, which counts pages in use as XNU's available memory does: 79 % of a Mac
/// with 37 GB of swap in use (2026-11-13). Free and inactive pages alone, before that, said 37 GB
/// were free when a Mac's memory ran out (2026-11-05).
#[cfg(any(target_os = "macos", test))]
fn mac_free(pages: &kiln_ci::facts::VmPages, page: u64) -> f64 {
    pages.room(page) as f64
}

/// A group as the engine knows it: a primary/subagent harness by its session id (matching its
/// admission waits), a session's child tool processes by its `dir` (`tools:<session>`) so tools
/// are slowed independently of the harness, and anything else by its `dir`.
fn id_of(g: &pace::Group) -> String {
    match (g.kind, &g.session) {
        (pace::GroupKind::Harness, Some(s)) => s.clone(),
        _ => g.dir.display().to_string(),
    }
}

/// Priority class of a paced group:
/// `Runner` (direct human message delivery or human `reach` run) > `Agent` (primary harness) >
/// `Subagent` (subagent harness) > `Tool` (spawned child tool/build calls, agent `reach` commands,
/// CI jobs, escaped user units) > `Background`.
fn class_of_group(g: &pace::Group, delivering: &HashSet<String>, subagents: &HashSet<String>, person_groups: &HashSet<String>) -> Class {
    if person_groups.contains(&g.label) || g.session.as_ref().is_some_and(|s| person_groups.contains(s)) {
        return Class::Runner;
    }
    match g.kind {
        pace::GroupKind::Tool | pace::GroupKind::Job | pace::GroupKind::Escape => Class::Tool,
        pace::GroupKind::Harness => match &g.session {
            Some(s) if delivering.contains(s) => Class::Runner,
            Some(s) if subagents.contains(s) => Class::Subagent,
            _ => Class::Agent,
        },
    }
}

/// Automatic pacing never freezes a group to `0.0`: every automatically paced share stays at or
/// above [`kiln_ci::headroom::pace::MIN_ACTIVE_SHARE`] (`>= 1%` step). Only explicit human
/// [`pause`] (`with_paused`) sets `0.0`.
fn automatic_share(share: f64) -> f64 {
    share.max(kiln_ci::headroom::pace::MIN_ACTIVE_SHARE)
}

/// The share of the last `span` that a group was let run: all of it less what the pacer held it
/// stopped (`stopped` in all now, `before` at the look before).
fn ran_share(stopped: Option<&Duration>, before: Option<&Duration>, span: Option<Duration>) -> f64 {
    let Some(span) = span.filter(|s| !s.is_zero()) else { return 1.0 };
    let held = stopped.copied().unwrap_or_default().saturating_sub(before.copied().unwrap_or_default());
    (1.0 - held.as_secs_f64() / span.as_secs_f64()).clamp(0.0, 1.0)
}

fn run(ctx: Ctx, mut settings: Settings) {
    let _ = std::fs::create_dir_all(&ctx.dir);
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(kick);
    // Every target but the one measured on what agents are handed (`messages`) is probed.
    let specs = |s: &Settings| -> Vec<probes::Spec> {
        targets(s, &ctx).into_iter().filter(|t| t.probe != settings::Probe::Messages).map(|t| probes::Spec { window: Duration::from_millis(u64::from(t.window_ms())), name: t.name, probe: t.probe }).collect()
    };
    // What one of an fsync probe's syncs makes durable: a page, the least the kernel writes
    // (LB05: with what a sync takes when calm, the least its disks are shown to take).
    #[cfg(unix)]
    fn page_bytes() -> Option<f64> {
        Some(rustix::param::page_size() as f64)
    }
    #[cfg(not(unix))]
    fn page_bytes() -> Option<f64> {
        None
    }
    let engine_targets = |s: &Settings| -> Vec<Target> {
        targets(s, &ctx)
            .into_iter()
            .map(|t| Target {
                tolerance_us: f64::from(t.tolerance_ms()) * 1e3,
                window_us: t.window_ms.map(|w| f64::from(w) * 1e3),
                first: matches!(t.probe, settings::Probe::Delay { .. }),
                sync_bytes: matches!(t.probe, settings::Probe::Fsync { .. }).then(page_bytes).flatten(),
                passive: matches!(t.probe, settings::Probe::Messages),
                name: t.name,
            })
            .collect()
    };
    let learned_path = ctx.dir.join(LEARNED);
    let learned: Learned = read_json(&learned_path).unwrap_or_default();
    let mut engine = Engine::new(settings.policy(), engine_targets(&settings), learned, now_us());
    let mut probes = probes::Probes::start(specs(&settings), Arc::clone(&wake));
    let pacer = pace::Pacer::start(&ctx.dir);
    let mut meter = pace::Meter::default();
    let mut disks = Disks::for_dir(&ctx.data_dir);
    let mut groups: Vec<pace::Group> = Vec::new();
    let mut loads: Vec<pace::Load> = Vec::new();
    // The machine's CPU, all its processes counted: how much of it sat idle since the last look.
    let mut machine_cpu = sysinfo::System::new();
    machine_cpu.refresh_cpu_usage();
    let cpu_baseline_at = std::time::Instant::now();
    let mut cpu_idle: Option<f64> = None;
    let mut measured_at: Option<std::time::Instant> = None;
    let mut delivered: Option<f64> = None;
    let mut disks_idle: Option<f64> = None;
    // What each group was let run of the stretch it was measured over, and how long the pacer had
    // held it stopped in all at the last look.
    let mut ran: HashMap<PathBuf, f64> = HashMap::new();
    let mut held_before: HashMap<PathBuf, Duration> = HashMap::new();
    let mut applied_shares: HashMap<PathBuf, f64> = HashMap::new();
    let mut events: Vec<String> = Vec::new();
    let mut last_status: Option<String> = None;
    tracing::info!(pacing = pace::how(), targets = probes.specs.len(), "headroom: watching this machine");
    // When the engine is due to step with nothing else to tell: the first time at once.
    let mut due: Option<std::time::Instant> = Some(std::time::Instant::now());
    loop {
        {
            let (lock, cv) = &SHARED.kick;
            let mut k = lock.lock();
            if !*k {
                // Woken by a probe going out or answering, a held session, a message waiting, new
                // settings, or at the soonest a probe out would change a decision by its age alone
                // (the engine's `due_us`, for that one probe): nothing else (LB05, G11; it was woken
                // every probe interval to look).
                match due {
                    Some(at) => {
                        cv.wait_until(&mut k, at);
                    }
                    None => cv.wait(&mut k),
                }
            }
            *k = false;
        }
        if let Some(new) = SHARED.pushed.lock().take()
            && new != settings
        {
            if let Err(e) = crate::util::write_secret_unsynced(&ctx.dir.join(SETTINGS), &serde_json::to_vec_pretty(&new).unwrap_or_default(), 0o644) {
                tracing::warn!(error = %e, "headroom: couldn't keep the server's settings; they apply until the runner restarts");
            }
            tracing::info!(enabled = new.enabled, fingerprint = %new.fingerprint(), "headroom: settings from the server");
            settings = new;
            apply_shared(&settings);
            probes = probes::Probes::start(specs(&settings), Arc::clone(&wake));
            let learned = std::mem::take(&mut engine.learned);
            engine = Engine::new(settings.policy(), engine_targets(&settings), learned, now_us());
            SHARED.room.notify();
        }
        // The machine and its groups, measured as often as the fastest probe, and never over less
        // than a pacer's step of the CPU counters' ticks (`pace::measured_over`).
        if measured_at.is_none_or(|m| m.elapsed() >= Duration::from_micros(probes.fastest_us()).max(pace::measured_over())) {
            let at = std::time::Instant::now();
            let last = measured_at.replace(at);
            prune_dead_harness_pids();
            groups = pace::groups(settings.escapes);
            loads = meter.load(&groups);
            // `sysinfo::System::global_cpu_usage()` requires at least ~200 ms between refreshes
            // (`MINIMUM_CPU_UPDATE_INTERVAL`) for valid deltas across Linux, macOS, and Windows.
            if last.map_or_else(|| cpu_baseline_at.elapsed(), |l| at.duration_since(l)) >= Duration::from_millis(250) {
                machine_cpu.refresh_cpu_usage();
                let used = f64::from(machine_cpu.global_cpu_usage());
                cpu_idle = std::thread::available_parallelism().ok().filter(|_| used.is_finite()).map(|n| n.get() as f64 * (1.0 - used / 100.0).clamp(0.0, 1.0));
            }
            let written = disks.rate();
            delivered = written.map(|w| w.0);
            disks_idle = written.and_then(|w| w.1);
            let held = pacer.stopped();
            let span = last.map(|l| at.duration_since(l));
            ran = groups
                .iter()
                .map(|g| {
                    let s = if pacer.is_soft_throttled(&g.dir) {
                        applied_shares.get(&g.dir).copied().unwrap_or(1.0)
                    } else {
                        ran_share(held.get(&g.dir), held_before.get(&g.dir), span)
                    };
                    (g.dir.clone(), s)
                })
                .collect();
            held_before = held;
        }
        let (mut answers, mut inflight) = probes.drain();
        let now = now_us();
        // What agents were handed (`messages`): each wait that ended is an answer, the longest still
        // waiting a probe out, and a session with anything waiting is a person's while it waits.
        let (took, oldest, delivering) = messages::drain(now);
        answers.extend(took.into_iter().map(|us| (messages::TARGET.to_owned(), Answer::Took(us))));
        inflight.extend(oldest.map(|age| (messages::TARGET.to_owned(), age)));
        let subagents = SHARED.subagents.lock().clone();
        let person_groups = SHARED.person_groups.lock().clone();
        let class_of_session = |s: &str| {
            if delivering.contains(s) || person_groups.contains(s) {
                Class::Runner
            } else if subagents.contains(s) {
                Class::Subagent
            } else {
                Class::Agent
            }
        };
        let (waiting, ended) = {
            let mut a = SHARED.admit.lock();
            a.granted.retain(|_, until| *until > now);
            let waiting: Vec<Waiting> = a.waiting.iter().map(|(s, since)| Waiting { id: s.clone(), key: s.clone(), class: class_of_session(s), since_us: *since }).collect();
            (waiting, std::mem::take(&mut a.ended))
        };
        // What a person paused is theirs, not the engine's: exclude it from accounting ONLY when
        // the pacer is actually holding its processes stopped (never hide live un-frozen work).
        let paused = SHARED.paused.lock().clone();
        let is_actually_paused = |g: &pace::Group| -> bool {
            g.session.as_ref().is_some_and(|s| {
                paused.contains(s)
                    && (pacer.is_held(&g.dir) || {
                        #[cfg(not(target_os = "linux"))]
                        {
                            pacer.is_held(Path::new(&format!("session:{s}")))
                        }
                        #[cfg(target_os = "linux")]
                        {
                            false
                        }
                    })
            })
        };
        let running: Vec<Group> = groups
            .iter()
            .zip(&loads)
            .filter(|(g, _)| !is_actually_paused(g))
            .map(|(g, l)| Group {
                id: id_of(g),
                key: g.session.clone().unwrap_or_else(|| g.label.clone()),
                class: class_of_group(g, &delivering, &subagents, &person_groups),
                protected: false,
                write_bps: l.write_rate,
                cpu_cores: l.cpu_pct / 100.0,
                mem_bytes: l.mem_bytes,
                share: ran.get(&g.dir).copied().unwrap_or(1.0),
            })
            .collect();
        // Sessions whose turn ended, or that ended (with processes or without): by the same id
        // they waited and run under.
        let cores = std::thread::available_parallelism().ok().map(|n| n.get() as f64);
        let obs = Observation { now_us: now, answers, inflight, delivered_bps: delivered, disks_idle_ms: disks_idle, mem_free: mem_free_with(&mut machine_cpu), running, waiting, ended, cores, cpu_idle };
        let plan = engine.step(&obs);
        publish_pressure(pressure_from_status(&plan.status));
        due = plan.due_us.map(|at| std::time::Instant::now() + Duration::from_micros(at.saturating_sub(now)));
        for (name, every) in &plan.probe_every_us {
            probes.set_interval(name, *every);
        }
        // Pacing: the engine's shares, unless off or another process of this machine paces.
        // Automatic pacing NEVER escalates to hard freeze (`automatic_share` guarantees >= 1% run
        // floor); explicit human pauses (`with_paused`) alone set `0.0`.
        let pacing = settings.enabled && !SHARED.standby.load(Ordering::Acquire);
        let mut shares: HashMap<PathBuf, f64> = if pacing {
            plan.shares
                .iter()
                .filter(|p| p.share < 1.0)
                .filter_map(|p| {
                    let g = groups.iter().find(|g| id_of(g) == p.id)?;
                    Some((g.dir.clone(), automatic_share(p.share)))
                })
                .collect()
        } else {
            HashMap::new()
        };
        with_paused(&mut shares, &groups, &paused);
        applied_shares.clone_from(&shares);
        pacer.set(shares.iter().map(|(d, s)| (d.clone(), pace::step_of(*s))).collect(), Duration::from_micros(probes.fastest_us()));
        // Admission: who the engine let start.
        // A place holds until the session's turn ends (or it does): how long it was expected to
        // run is the engine's to plan with, not when the place goes.
        let started: Vec<(String, u64)> = plan.decisions.iter().filter(|d| d.start).map(|d| (d.id.clone(), u64::MAX)).collect();
        if !started.is_empty() {
            let mut a = SHARED.admit.lock();
            for (s, until) in &started {
                a.waiting.remove(s);
                a.granted.insert(s.clone(), *until);
                a.fresh.insert(s.clone());
                let why = plan.decisions.iter().find(|d| &d.id == s).map(|d| d.why.clone()).unwrap_or_default();
                tracing::info!(session = %s, why, "headroom: let in");
            }
            drop(a);
            SHARED.room.notify();
        }
        if !plan.events.is_empty() {
            for e in &plan.events {
                tracing::info!(event = %e, "headroom");
            }
            // The status says what changed last; the server keeps the history.
            events.clone_from(&plan.events);
            // What was learned is kept whenever something changed what it decides.
            if let Err(e) = crate::util::write_secret_unsynced(&learned_path, &serde_json::to_vec(&engine.learned).unwrap_or_default(), 0o644) {
                tracing::warn!(error = %e, "headroom: couldn't keep what it learned");
            }
        }
        let held: Vec<HeldStatus> = {
            let a = SHARED.admit.lock();
            plan.decisions
                .iter()
                .filter(|d| !d.start)
                .map(|d| HeldStatus {
                    session: d.id.clone(),
                    since_ms: a.waiting.get(&d.id).map_or(0, |s| i64::try_from(s / 1000).unwrap_or(0)),
                    why: d.why.clone(),
                    at_ms: d.at_us.map(|t| i64::try_from(t / 1000).unwrap_or(0)),
                })
                .collect()
        };
        let status = Status {
            settings: settings.fingerprint(),
            enabled: settings.enabled,
            pacing: pace::how(),
            probe_every_ms: plan.probe_every_us.iter().map(|(k, v)| (k.clone(), (v / 1e3).round())).collect(),
            groups: groups
                .iter()
                .zip(&loads)
                .filter(|(g, l)| l.write_rate > 0.0 || shares.contains_key(&g.dir))
                .map(|(g, l)| GroupStatus {
                    label: g.label.clone(),
                    session: g.session.clone(),
                    cpu_pct: l.cpu_pct.round() as u32,
                    write_mb_s: (l.write_rate / 1e6).round() as u32,
                    mem_mb: (l.mem_bytes / 1e6).round() as u64,
                    share: shares.get(&g.dir).map_or(100, |s| pace::step_of(*s)),
                    why: plan.shares.iter().find(|p| p.id == id_of(g)).map(|p| p.why.clone()).unwrap_or_default(),
                })
                .collect(),
            held,
            events: events.clone(),
            engine: plan.status,
        };
        // Told when what it says changes.
        if let Ok(json) = serde_json::to_string(&status)
            && last_status.as_deref() != Some(json.as_str())
        {
            *SHARED.latest.lock() = Some(json.clone());
            SHARED.changed.notify();
            last_status = Some(json);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn w20_r01_an_anonymous_protocol_core_never_joins_runner_admission() {
        assert!(admit("", Class::Agent));
        assert!(!held(""), "an anonymous core has no runner session to wait for");
    }

    pub(crate) struct Admission {
        session: String,
    }

    impl Admission {
        pub(crate) fn held(session: &str) -> Self {
            SHARED.admit.lock().waiting.insert(session.to_owned(), now_us());
            Self { session: session.to_owned() }
        }

        pub(crate) fn grant(&self) {
            let mut a = SHARED.admit.lock();
            a.waiting.remove(&self.session);
            a.granted.insert(self.session.clone(), u64::MAX);
            a.fresh.insert(self.session.clone());
            drop(a);
            SHARED.room.notify();
        }
    }

    impl Drop for Admission {
        fn drop(&mut self) {
            let mut a = SHARED.admit.lock();
            a.waiting.remove(&self.session);
            a.granted.remove(&self.session);
            a.fresh.remove(&self.session);
        }
    }

    #[test]
    fn without_a_runner_every_session_is_let_in() {
        if !SHARED.running.load(Ordering::Acquire) {
            assert!(admit("s1", Class::Agent));
        }
    }

    #[test]
    fn a_session_a_person_paused_is_held_all_the_time_whatever_the_engine_gave_it() {
        let group = |dir: &str, session: Option<&str>| pace::Group { dir: dir.into(), label: dir.into(), session: session.map(str::to_owned), kind: pace::GroupKind::Harness };
        let groups = [group("/a", Some("a")), group("/b", Some("b")), group("/unit", None)];
        let mut shares: HashMap<PathBuf, f64> = [(PathBuf::from("/b"), 0.5)].into_iter().collect();
        with_paused(&mut shares, &groups, &["a".to_owned()].into_iter().collect());
        assert_eq!(shares.get(Path::new("/a")), Some(&0.0));
        assert_eq!(pace::step_of(0.0), 0, "never a slice: it doesn't run");
        // The others keep what the engine gave them, or run.
        assert_eq!(shares.get(Path::new("/b")), Some(&0.5));
        assert_eq!(shares.get(Path::new("/unit")), None);
        with_paused(&mut shares, &groups, &["b".to_owned()].into_iter().collect());
        assert_eq!(shares.get(Path::new("/b")), Some(&0.0));
    }

    #[test]
    fn without_a_runner_pacing_its_work_nothing_is_paused_and_resuming_always_goes() {
        if !SHARED.running.load(Ordering::Acquire) {
            assert!(pause("s-paused", true).is_err_and(|why| why.contains("can't stop an agent's processes")));
            assert!(!SHARED.paused.lock().contains("s-paused"));
        }
        assert_eq!(pause("s-paused", false), Ok(()));
    }

    #[test]
    fn a_groups_share_is_the_part_of_the_stretch_it_was_let_run() {
        let ms = Duration::from_millis;
        assert!((ran_share(Some(&ms(300)), Some(&ms(100)), Some(ms(1000))) - 0.8).abs() < 1e-9);
        assert_eq!(ran_share(Some(&ms(1100)), Some(&ms(100)), Some(ms(1000))), 0.0);
        assert_eq!(ran_share(Some(&ms(5000)), None, Some(ms(1000))), 0.0);
        // Never held, held and let go since, or the first look: it ran it all as far as is known.
        assert_eq!(ran_share(None, None, Some(ms(1000))), 1.0);
        assert_eq!(ran_share(None, Some(&ms(100)), Some(ms(1000))), 1.0);
        assert_eq!(ran_share(Some(&ms(300)), Some(&ms(100)), None), 1.0);
        assert_eq!(ran_share(Some(&ms(300)), Some(&ms(100)), Some(Duration::ZERO)), 1.0);
    }

    #[test]
    fn automatic_targets_are_the_runner_disk_its_agents_messages_and_its_server_where_it_runs_here() {
        let ctx = Ctx { dir: "/x/headroom".into(), server_url: "http://127.0.0.1:7070".into(), data_dir: "/x".into() };
        let t = targets_for(&Settings::default(), &ctx, true);
        let probes: Vec<_> = t.iter().map(|t| &t.probe).collect();
        assert_eq!(probes.len(), 4, "{probes:?}");
        assert_eq!(probes.get(1), Some(&&settings::Probe::Messages));
        assert_eq!(probes.get(2), Some(&&settings::Probe::Http { url: "http://127.0.0.1:7070/healthz".into() }));
        assert_eq!(probes.get(3), Some(&&settings::Probe::Delay { url: "http://127.0.0.1:7070/healthz/delay".into() }));
        assert!(t.iter().take(3).all(|t| t.tolerance_ms() == settings::DEFAULT_TOLERANCE_MS));
        let off = Settings { automatic: false, ..Settings::default() };
        assert!(targets_for(&off, &ctx, true).is_empty());
    }

    /// Goal 8, plan 01a1a59c2b29 step 5: a runner on another machine than its server paces nothing
    /// for the server (its work can't slow it), only for its own disk.
    #[test]
    fn g8_s5_a_runner_on_another_machine_paces_nothing_for_its_server() {
        let ctx = Ctx { dir: "/x/headroom".into(), server_url: "http://192.168.49.2:30070".into(), data_dir: "/x".into() };
        let t = targets_for(&Settings::default(), &ctx, false);
        assert_eq!(t.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), vec!["runner disk", messages::TARGET]);
    }

    #[test]
    fn the_disks_counters_read_on_linux() {
        if cfg!(target_os = "linux") && Path::new("/proc/diskstats").exists() {
            let mut d = Disks::default();
            assert_eq!(d.rate(), None);
            std::thread::sleep(Duration::from_millis(20));
            assert!(d.rate().is_some_and(|(r, idle)| r >= 0.0 && idle.is_none_or(|i| (0.0..=1_000.0).contains(&i))));
            assert!(mem_free() > 0.0);
        }
    }

    /// Kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 32 (ROOT, 2026-11-13): this guard reads a Mac's
    /// free memory as the balancer does, here from the Macs recorded for `kiln_ci::facts`' test: the
    /// two swapping ones their free pages alone, the others their free pages and the inactive ones
    /// beyond what their compressor holds (their swap in use; their file-backed pages, not recorded, as
    /// many as their inactive ones). Before, it read `kern.memorystatus_level` of `hw.memsize`,
    /// which counts their active, inactive and free pages: 78.3 % of the recorded 06:55Z Mac's (the
    /// kernel said 79), 69.1 % of the desktop's (70) and 86.6 % of the idle Mac's (87).
    #[test]
    fn step32_the_guard_reads_a_macs_free_memory_as_the_balancer_does() {
        use kiln_ci::facts::VmPages;
        let page = 16_384;
        let swapping = VmPages { free: 3_805, active: 769_543, inactive: 750_125, compressor: 2_309_113, file_backed: 750_125, swap_used: Some(61_999 << 20), ..VmPages::default() };
        let crowded = VmPages { free: 3_971 + 31_637, active: 442_304, inactive: 408_933, compressor: 1_287_005, file_backed: 408_933, swap_used: Some(22_584 << 20), ..VmPages::default() };
        let after = VmPages { free: 539_938 + 696_358, active: 1_266_849, inactive: 782_394, compressor: 564_488, file_backed: 782_394, swap_used: Some(37_347 << 20), ..VmPages::default() };
        let desktop = VmPages { free: 337_310 + 472_318, active: 2_731_319, inactive: 2_259_298, compressor: 2_028_728, file_backed: 2_259_298, swap_used: Some(10_745 << 20), ..VmPages::default() };
        let idle = VmPages { free: 563_065 + 132_218, active: 719_425, inactive: 628_564, compressor: 95_903, file_backed: 628_564, swap_used: Some(1_809 << 20), ..VmPages::default() };
        let read = [swapping, crowded, after, desktop, idle].map(|mac| mac_free(&mac, page));
        assert_eq!(read, [3_805, 35_608, 1_454_202, 1_040_198, 1_227_944].map(|pages: u64| (pages * page) as f64));
        assert_eq!(read, [swapping, crowded, after, desktop, idle].map(|mac| mac.room(page) as f64), "the room the runner's sample and facts read");
    }

    #[test]
    fn automatic_pacing_never_freezes_and_pressure_snapshot_is_lock_free() {
        // Automatic pacing floors even 0.0 shares at `MIN_ACTIVE_SHARE` (>= 1% step), never 0.
        assert_eq!(automatic_share(0.0), kiln_ci::headroom::pace::MIN_ACTIVE_SHARE);
        assert!(pace::step_of(automatic_share(0.0)) >= 1);
        assert_eq!(automatic_share(0.35), 0.35);

        // Lock-free pressure snapshot derives write/cpu permille & alarm state from engine status.
        let status = kiln_ci::headroom::Status {
            targets: vec![kiln_ci::headroom::TargetStatus {
                name: "runner disk".into(),
                tolerance_us: 1_000_000.0,
                calm_us: Some(500.0),
                level: 10.0,
                threshold: 5.0,
                alarm: Some(kiln_ci::headroom::detect::Alarm { since_us: 100, harm: true, quiet: false }),
                regime_since_us: 0,
            }],
            active_alarmed: true,
            budget_bps: Some(200_000_000.0),
            safe_bps: Some(150_000_000.0),
            unsafe_bps: Some(400_000_000.0),
            cpu_budget: Some(4.0),
            cpu_safe: Some(3.0),
            cpu_unsafe: Some(8.0),
            lag_us: None,
            delivered_bps: Some(300_000_000.0),
            wanted_bps: 300_000_000.0,
            wanted_cpu: 6.0,
        };
        let p = pressure_from_status(&status);
        assert!(p.alarmed);
        assert!(p.strained());
        assert_eq!(p.write_pressure_pm, 1_500);
        assert_eq!(p.cpu_pressure_pm, 1_500);
        assert_eq!(p.budget_bps, 200_000_000);
        assert_eq!(p.cpu_budget_milli, 4_000);
        let cell = AtomicPressure::new();
        assert_eq!(cell.load().seq, 0);
        assert_eq!(cell.store(p), Some((false, true)));
        let read = cell.load();
        assert!(read.alarmed && read.write_pressure_pm == 1_500 && read.seq == 2 && read.seq.is_multiple_of(2));
        // Unchanged store does not churn seq.
        assert_eq!(cell.store(p), None);
        assert_eq!(cell.load().seq, 2);

        // Regression (Finding #2): a passive `agent messages` target alarm (`active_alarmed: false`)
        // MUST NOT set `Pressure::alarmed = true`.
        let passive_only = kiln_ci::headroom::Status {
            targets: vec![kiln_ci::headroom::TargetStatus {
                name: messages::TARGET.into(),
                tolerance_us: 1_000_000.0,
                calm_us: Some(500.0),
                level: 10.0,
                threshold: 5.0,
                alarm: Some(kiln_ci::headroom::detect::Alarm { since_us: 100, harm: true, quiet: false }),
                regime_since_us: 0,
            }],
            active_alarmed: false,
            budget_bps: None,
            safe_bps: None,
            unsafe_bps: None,
            cpu_budget: None,
            cpu_safe: None,
            cpu_unsafe: None,
            lag_us: None,
            delivered_bps: None,
            wanted_bps: 0.0,
            wanted_cpu: 0.0,
        };
        let p_passive = pressure_from_status(&passive_only);
        assert!(!p_passive.alarmed, "passive agent messages alarm must never set Pressure::alarmed");
        assert!(!p_passive.strained());
    }

    #[test]
    fn atomic_pressure_seqlock_never_tears_under_concurrent_writes() {
        let cell = Arc::new(AtomicPressure::new());
        let done = Arc::new(AtomicBool::new(false));
        let a = Pressure {
            alarmed: false,
            write_pressure_pm: 500,
            cpu_pressure_pm: 600,
            budget_bps: 111_000_000,
            cpu_budget_milli: 2_000,
            safe_bps: 222_000_000,
            cpu_safe_milli: 4_000,
            seq: 0,
        };
        let b = Pressure {
            alarmed: true,
            write_pressure_pm: 2_500,
            cpu_pressure_pm: 1_800,
            budget_bps: 999_000_000,
            cpu_budget_milli: 8_000,
            safe_bps: 777_000_000,
            cpu_safe_milli: 16_000,
            seq: 0,
        };
        let _ = cell.store(a);
        let reader_cell = Arc::clone(&cell);
        let reader_done = Arc::clone(&done);
        let reader = std::thread::spawn(move || {
            let mut reads = 0u64;
            while !reader_done.load(Ordering::Acquire) || reads < 10_000 {
                let snap = reader_cell.load();
                assert!(snap.seq.is_multiple_of(2), "seqlock must never return an odd sequence: {snap:?}");
                assert!(
                    snap.same_values(a) || snap.same_values(b),
                    "observed torn Pressure snapshot across 7 fields: {snap:?}"
                );
                reads += 1;
            }
        });
        for i in 0..5_000u32 {
            let _ = cell.store(if i.is_multiple_of(2) { b } else { a });
        }
        done.store(true, Ordering::Release);
        let _ = reader.join();
    }

    #[test]
    fn pressure_changed_wakes_on_calm_to_strained_and_back() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let cell = AtomicPressure::new();
            let changed = crate::rt::Changed::new();
            let w1 = changed.listen();
            publish_pressure_into(&cell, &changed, Pressure { alarmed: true, write_pressure_pm: 2_000, ..Pressure::default() });
            w1.await;
            let w2 = changed.listen();
            publish_pressure_into(&cell, &changed, Pressure::default());
            w2.await;
            anyhow::Ok(())
        })
    }

    #[test]
    fn harness_pids_prunes_exited_and_recycled_pids() -> anyhow::Result<()> {
        let my_pid = std::process::id();
        let live_sess = format!("harness-live-{my_pid}");
        set_harness_pid(&live_sess, Some(my_pid));
        assert!(is_harness_pid(my_pid), "live harness pid is recognized");
        set_harness_pid(&live_sess, None);
        assert!(!is_harness_pid(my_pid));

        // Simulate OS PID reuse: a stale record holding `my_pid` with a completely different start
        // time (`start: 1`) MUST NOT grant harness immunity and MUST be pruned!
        let stale_sess = format!("harness-recycled-{my_pid}");
        SHARED.harness_pids.lock().insert(stale_sess.clone(), pace::Proc { pid: my_pid, start: 1, name: None });
        assert!(!is_harness_pid(my_pid), "recycled PID with mismatched start time must not inherit harness immunity");
        assert!(!SHARED.harness_pids.lock().contains_key(&stale_sess), "stale recycled PID entry must be pruned");

        // Also test `prune_dead_harness_pids` sweeps dead entries directly.
        SHARED.harness_pids.lock().insert(stale_sess.clone(), pace::Proc { pid: my_pid, start: 1, name: None });
        prune_dead_harness_pids();
        assert!(!SHARED.harness_pids.lock().contains_key(&stale_sess), "sweep must prune stale harness_pids");
        Ok(())
    }

    #[test]
    fn disks_rate_reads_real_os_counters_on_macos_and_windows() -> anyhow::Result<()> {
        if cfg!(any(target_os = "macos", windows)) {
            let dir = tempfile::tempdir()?;
            let mut d = Disks::for_dir(dir.path());
            let _ = d.rate();
            std::thread::sleep(Duration::from_millis(25));
            let r = d.rate();
            assert!(r.is_some_and(|(bps, _)| bps >= 0.0 && bps.is_finite()), "expected real OS disk write rate, got {r:?}");
        }
        Ok(())
    }

    #[test]
    fn granular_group_classification_orders_tools_subagents_agents_and_people() {
        let delivering = HashSet::from(["chatting".to_owned()]);
        let subagents = HashSet::from(["sub1".to_owned()]);
        let persons = HashSet::from(["run-human".to_owned()]);
        let g = |dir: &str, label: &str, session: Option<&str>, kind| pace::Group { dir: dir.into(), label: label.into(), session: session.map(str::to_owned), kind };
        assert_eq!(class_of_group(&g("tools:main1", "main1 (tools)", Some("main1"), pace::GroupKind::Tool), &delivering, &subagents, &persons), Class::Tool);
        assert_eq!(class_of_group(&g("session:run-agent", "run-agent", Some("run-agent"), pace::GroupKind::Tool), &delivering, &subagents, &persons), Class::Tool);
        assert_eq!(class_of_group(&g("session:run-human", "run-human", Some("run-human"), pace::GroupKind::Tool), &delivering, &subagents, &persons), Class::Runner);
        assert_eq!(class_of_group(&g("/job1", "job 1", None, pace::GroupKind::Job), &delivering, &subagents, &persons), Class::Tool);
        assert_eq!(class_of_group(&g("session:sub1", "sub1", Some("sub1"), pace::GroupKind::Harness), &delivering, &subagents, &persons), Class::Subagent);
        assert_eq!(class_of_group(&g("session:main1", "main1", Some("main1"), pace::GroupKind::Harness), &delivering, &subagents, &persons), Class::Agent);
        assert_eq!(class_of_group(&g("session:chatting", "chatting", Some("chatting"), pace::GroupKind::Harness), &delivering, &subagents, &persons), Class::Runner);
    }
}
