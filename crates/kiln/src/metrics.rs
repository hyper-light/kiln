//! Prometheus metrics with no allocation on the hot path: atomics for counters and gauges, fixed
//! bucket histograms, and labelled families keyed by a small string set. Host statistics are read
//! straight from `/proc` on demand (only when scraped or sampled), so idle cost is ~zero. No lock: a
//! labelled family's series are an immutable copy swapped in whole as a series is added (`crate::rcu`),
//! each series' value an atomic (goal 5 of the API runtime program, plan 01a1a59c2aae).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use serde::{Deserialize, Serialize};

use crate::rcu::Rcu;

#[derive(Default)]
pub struct Counter(AtomicU64);

impl Counter {
    pub fn inc(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
    pub fn add(&self, n: u64) {
        self.0.fetch_add(n, Ordering::Relaxed);
    }
    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

#[derive(Default)]
pub struct Gauge(AtomicI64);

impl Gauge {
    pub fn set(&self, v: i64) {
        self.0.store(v, Ordering::Relaxed);
    }
    pub fn add(&self, v: i64) {
        self.0.fetch_add(v, Ordering::Relaxed);
    }
    /// Raises it to `v` when it's below: the most a figure has been.
    pub fn raise(&self, v: i64) {
        self.0.fetch_max(v, Ordering::Relaxed);
    }
    pub fn get(&self) -> i64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// A histogram of seconds, its buckets fixed (build and step durations, sync's latencies).
pub struct Histogram {
    bounds: &'static [f64],
    buckets: Vec<AtomicU64>,
    count: AtomicU64,
    /// Microseconds, so that a millisecond's latencies add up.
    sum_us: AtomicU64,
}

pub const DURATION_BUCKETS: &[f64] =
    &[1.0, 5.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1200.0, 1800.0, 3600.0, 7200.0];
pub const QUEUE_BUCKETS: &[f64] = &[0.1, 0.5, 1.0, 2.0, 5.0, 10.0, 30.0, 60.0, 300.0, 900.0];
/// A millisecond to ten minutes, about 2.5 times apart: sync's commits, transfers and how long a
/// change takes to reach another machine, and a move's waits.
/// 50 µs to 5 s: an in-process delivery (the live feed's publish to a viewer's read) sits well
/// under a millisecond, so the buckets start there (Kiln Metrics, 2026-10-23).
pub const DELIVERY_BUCKETS: &[f64] =
    &[0.00005, 0.0001, 0.00025, 0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0];
pub const LATENCY_BUCKETS: &[f64] =
    &[0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 25.0, 60.0, 150.0, 300.0, 600.0];
/// 50 µs to a minute: [`DELIVERY_BUCKETS`]' steps from where in-process work sits, carried on as
/// [`LATENCY_BUCKETS`]' are to 60 s, so a stall of seconds (production's live feed showed deliveries
/// of 2.5 to 5 s) lands in a bucket of its own rather than past the last: how late a shard ran its
/// ready work, and how long a request waited and took (goal 1, plan 01a1a59c2a68 steps 1 and 2).
pub const STALL_BUCKETS: &[f64] =
    &[0.00005, 0.0001, 0.00025, 0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 25.0, 60.0];

impl Histogram {
    pub fn new(bounds: &'static [f64]) -> Self {
        Self {
            bounds,
            buckets: bounds.iter().map(|_| AtomicU64::new(0)).collect(),
            count: AtomicU64::new(0),
            sum_us: AtomicU64::new(0),
        }
    }

    /// One observation: its own bucket's count (the first bound at or past it; past the last, `+Inf`'s count alone), the
    /// count and the sum. Each bucket keeps the observations that fell in it alone, summed up to each bound as they're
    /// read ([`Histogram::cumulative`], `render`): an observation was added to every bucket at or past it, a locked add
    /// to each (goal 9, plan 01a1a87b2cec step 5: a shard's probe's delay, 40 of its 44 buckets every 10 ms on every
    /// shard; each request's latency classes). The bounds go up, as every family's list does and the exposition wants.
    pub fn observe(&self, secs: f64) {
        self.observe_n(secs, 1);
    }

    /// `n` observations of `secs` at once, as [`Histogram::observe`] adds one: three adds, however many (goal 9, plan
    /// 01a1a87b2cec step 5: a batch of a viewer's frames written with one write was three adds a frame).
    pub fn observe_n(&self, secs: f64, n: u64) {
        if n == 0 {
            return;
        }
        // NaN is at or under no bound: `+Inf`'s alone, as it was.
        let i = if secs.is_nan() { self.bounds.len() } else { self.bounds.partition_point(|b| *b < secs) };
        if let Some(c) = self.buckets.get(i) {
            c.fetch_add(n, Ordering::Relaxed);
        }
        self.count.fetch_add(n, Ordering::Relaxed);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        self.sum_us.fetch_add(((secs.max(0.0) * 1_000_000.0) as u64).saturating_mul(n), Ordering::Relaxed);
    }

    /// Observations so far.
    pub fn count(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
    }

    /// The observations' sum so far, in microseconds.
    pub fn sum_us(&self) -> u64 {
        self.sum_us.load(Ordering::Relaxed)
    }

    /// Observations so far at or under each bound, in the bounds' order (cumulative, as rendered): each bucket's own
    /// summed up to it ([`Histogram::observe`]).
    pub fn cumulative(&self) -> Vec<(f64, u64)> {
        let mut under = 0_u64;
        self.bounds
            .iter()
            .zip(&self.buckets)
            .map(|(b, c)| {
                under = under.saturating_add(c.load(Ordering::Relaxed));
                (*b, under)
            })
            .collect()
    }

    pub(crate) fn render(&self, out: &mut String, name: &str, labels: &str) {
        render_histogram(out, name, labels, &self.cumulative(), self.count(), self.sum_us());
    }
}

/// A histogram's series in the exposition: `cumulative` (each bound's count at or under it), then `+Inf`'s (`n`, every
/// observation), the sum (`sum_us`, microseconds, said in seconds) and the count.
fn render_histogram(out: &mut String, name: &str, labels: &str, cumulative: &[(f64, u64)], n: u64, sum_us: u64) {
    let sep = if labels.is_empty() { "" } else { "," };
    for (b, under) in cumulative {
        let _ = writeln!(out, "{name}_bucket{{{labels}{sep}le=\"{b}\"}} {under}");
    }
    let _ = writeln!(out, "{name}_bucket{{{labels}{sep}le=\"+Inf\"}} {n}");
    #[allow(clippy::cast_precision_loss)]
    let sum = sum_us as f64 / 1_000_000.0;
    let wrap = if labels.is_empty() { String::new() } else { format!("{{{labels}}}") };
    let _ = writeln!(out, "{name}_sum{wrap} {sum}");
    let _ = writeln!(out, "{name}_count{wrap} {n}");
}

/// A histogram the server's shards each observe into a copy of their own, on its own cache line, summed as it's read
/// (goal 9, plan 01a1a87b2cec step 5): every runner's update, request and batch of a viewer's frames is timed into the
/// route classes' and the runner legs' histograms (`crate::route_latency`) on whichever shard did the work, so one
/// histogram's bucket, count and sum lines (and their neighbours', the classes' histograms side by side) went from one
/// shard's cache to another's at nearly every observation: fifteen locked adds an agent's update, each a line taken
/// from another core. A thread that isn't a shard (a test's, the compute pool's) observes into a copy the shards
/// don't. Read and rendered as one histogram ([`Histogram`]'s own form).
pub struct PerShard {
    /// One for each of the most shards a server makes ([`crate::os::alloc::SHARDS`]; a shard past them shares by its id
    /// modulo theirs), then the threads that aren't shards'.
    copies: Box<[Line]>,
}

/// A histogram on cache lines of its own (128 bytes, the largest a target of kiln's has, Apple silicon's: as
/// `crate::shard_health::Shard` and hyper-rt's pulse are).
#[repr(align(128))]
struct Line(Histogram);

impl PerShard {
    pub fn new(bounds: &'static [f64]) -> Self {
        let shards = usize::try_from(crate::os::alloc::SHARDS).unwrap_or(1).max(1);
        Self { copies: (0..=shards).map(|_| Line(Histogram::new(bounds))).collect() }
    }

    /// The copy the calling thread observes into: its shard's, else the last (no shard's).
    fn mine(&self) -> Option<&Histogram> {
        let shards = self.copies.len().saturating_sub(1).max(1);
        let i = hyper_rt::futures::shard_id().map_or(self.copies.len().saturating_sub(1), |s| usize::from(s.0) % shards);
        self.copies.get(i).map(|l| &l.0)
    }

    /// One observation, as [`Histogram::observe`], on the calling shard's copy.
    pub fn observe(&self, secs: f64) {
        if let Some(h) = self.mine() {
            h.observe(secs);
        }
    }

    /// `n` observations of `secs` at once, as [`Histogram::observe_n`], on the calling shard's copy.
    pub fn observe_n(&self, secs: f64, n: u64) {
        if let Some(h) = self.mine() {
            h.observe_n(secs, n);
        }
    }

    /// Observations so far, every copy's.
    pub fn count(&self) -> u64 {
        self.copies.iter().map(|l| l.0.count()).fold(0, u64::saturating_add)
    }

    /// The observations' sum so far, in microseconds, every copy's.
    pub fn sum_us(&self) -> u64 {
        self.copies.iter().map(|l| l.0.sum_us()).fold(0, u64::saturating_add)
    }

    /// Observations so far at or under each bound, every copy's ([`Histogram::cumulative`]).
    pub fn cumulative(&self) -> Vec<(f64, u64)> {
        let mut all: Vec<(f64, u64)> = Vec::new();
        for l in self.copies.iter() {
            let each = l.0.cumulative();
            if all.is_empty() {
                all = each;
                continue;
            }
            for ((_, sum), (_, n)) in all.iter_mut().zip(each) {
                *sum = sum.saturating_add(n);
            }
        }
        all
    }

    pub(crate) fn render(&self, out: &mut String, name: &str, labels: &str) {
        render_histogram(out, name, labels, &self.cumulative(), self.count(), self.sum_us());
    }
}

/// Each runner's machine id and the name people see, by the name kiln knows it by
/// (docs/machines.md): every series of a machine carries both, `machine_id` and `machine_name`, so
/// metrics group by either.
fn machines() -> &'static Rcu<std::collections::HashMap<String, (String, String)>> {
    static M: OnceLock<Rcu<std::collections::HashMap<String, (String, String)>>> = OnceLock::new();
    M.get_or_init(Default::default)
}

/// Runner `key` is machine `machine_id` (empty when kiln doesn't know it), shown as `name`.
pub fn set_machine(key: &str, machine_id: &str, name: &str) {
    machines().update(|m| m.insert(key.to_owned(), (machine_id.to_owned(), name.to_owned())));
}

/// The labels of runner `key`'s machine, to follow a series' own: its id (empty when kiln doesn't
/// know it) and the name people see (`key`, when it has no other).
fn machine_labels(key: &str) -> String {
    let g = machines().load();
    let (id, name) = g.get(key).map_or(("", key), |(i, n)| (i.as_str(), n.as_str()));
    format!(",machine_id=\"{}\",machine_name=\"{}\"", escape(id), escape(name))
}

/// A series' labels, and its machine's when one of them (`machine`, its place in `keys`) is a
/// runner's name.
fn labels_with_machine(keys: &[&str], vals: &[String], machine: Option<usize>) -> String {
    let own = labels(keys, vals);
    match machine.and_then(|i| vals.get(i)) {
        Some(key) => own + &machine_labels(key),
        None => own,
    }
}

/// A label-keyed family, e.g. job results by `(repo, status)`.
pub struct CounterVec {
    keys: &'static [&'static str],
    /// Which label is a runner's name ([`machine_labels`]).
    machine: Option<usize>,
    series: Rcu<BTreeMap<Vec<String>, Arc<AtomicU64>>>,
}

impl CounterVec {
    pub fn new(keys: &'static [&'static str]) -> Self {
        Self { keys, machine: None, series: Rcu::default() }
    }

    /// A family of runners' series (a runner's name at `at` in `keys`): each carries its machine's
    /// id and name too.
    pub fn of_machines(keys: &'static [&'static str], at: usize) -> Self {
        Self { keys, machine: Some(at), series: Rcu::default() }
    }

    pub fn inc(&self, values: &[&str]) {
        self.add(values, 1);
    }

    pub fn add(&self, values: &[&str], n: u64) {
        let key: Vec<String> = values.iter().map(|s| (*s).to_owned()).collect();
        series_of(&self.series, key).fetch_add(n, Ordering::Relaxed);
    }

    /// One series' count (0 before it's counted).
    pub fn get(&self, values: &[&str]) -> u64 {
        let key: Vec<String> = values.iter().map(|s| (*s).to_owned()).collect();
        self.series.load().get(&key).map_or(0, |n| n.load(Ordering::Relaxed))
    }

    /// Every series counted so far: its label values and its count.
    pub fn series(&self) -> Vec<(Vec<String>, u64)> {
        self.series.load().iter().map(|(k, n)| (k.clone(), n.load(Ordering::Relaxed))).collect()
    }

    fn render(&self, out: &mut String, name: &str) {
        for (vals, n) in self.series.load().iter() {
            let _ = writeln!(out, "{name}{{{}}} {}", labels_with_machine(self.keys, vals, self.machine), n.load(Ordering::Relaxed));
        }
    }
}

/// A label-keyed gauge family, measured whole each time: what isn't measured any more (a runner
/// that went) goes from it.
pub struct GaugeVec {
    keys: &'static [&'static str],
    /// Which label is a runner's name ([`machine_labels`]).
    machine: Option<usize>,
    series: Rcu<BTreeMap<Vec<String>, i64>>,
}

impl GaugeVec {
    pub fn new(keys: &'static [&'static str]) -> Self {
        Self { keys, machine: None, series: Rcu::default() }
    }

    /// A family of runners' series (a runner's name at `at` in `keys`): each carries its machine's
    /// id and name too.
    pub fn of_machines(keys: &'static [&'static str], at: usize) -> Self {
        Self { keys, machine: Some(at), series: Rcu::default() }
    }

    /// Every series, as just measured: label values (in `keys` order) and value.
    pub fn replace(&self, series: impl IntoIterator<Item = (Vec<String>, i64)>) {
        self.series.set(series.into_iter().collect());
    }

    /// The series of one publisher, as just measured: those whose first label is one of `owned`
    /// (what it published before, and now) replaced, another publisher's kept (several sync
    /// servers in one process, as tests have them).
    pub fn replace_owned(&self, owned: &BTreeSet<String>, series: impl IntoIterator<Item = (Vec<String>, i64)>) {
        let series: Vec<(Vec<String>, i64)> = series.into_iter().collect();
        self.series.update(|g| {
            g.retain(|k, _| k.first().is_none_or(|first| !owned.contains(first)));
            g.extend(series.iter().cloned());
        });
    }

    fn render(&self, out: &mut String, name: &str) {
        for (vals, v) in self.series.load().iter() {
            let _ = writeln!(out, "{name}{{{}}} {v}", labels_with_machine(self.keys, vals, self.machine));
        }
    }
}

/// A label-keyed histogram family, e.g. how long commits take by repo.
pub struct HistogramVec {
    keys: &'static [&'static str],
    bounds: &'static [f64],
    series: Rcu<BTreeMap<Vec<String>, Arc<Histogram>>>,
}

impl HistogramVec {
    pub fn new(keys: &'static [&'static str], bounds: &'static [f64]) -> Self {
        Self { keys, bounds, series: Rcu::default() }
    }

    pub fn observe(&self, values: &[&str], secs: f64) {
        let key: Vec<String> = values.iter().map(|s| (*s).to_owned()).collect();
        let found = self.series.load().get(&key).cloned();
        let h = found.unwrap_or_else(|| self.series.update(|m| Arc::clone(m.entry(key.clone()).or_insert_with(|| Arc::new(Histogram::new(self.bounds))))));
        h.observe(secs);
    }

    fn render(&self, out: &mut String, name: &str) {
        for (vals, h) in self.series.load().iter() {
            h.render(out, name, &labels(self.keys, vals));
        }
    }
}

/// Series `key` of a family whose values are atomics: the one there, else one made, swapped in with it.
fn series_of<V: Default>(series: &Rcu<BTreeMap<Vec<String>, Arc<V>>>, key: Vec<String>) -> Arc<V> {
    if let Some(v) = series.load().get(&key) {
        return Arc::clone(v);
    }
    series.update(|m| Arc::clone(m.entry(key.clone()).or_default()))
}

fn escape(v: &str) -> String {
    v.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n")
}

fn labels(keys: &[&str], vals: &[String]) -> String {
    keys.iter()
        .zip(vals)
        .map(|(k, v)| format!("{k}=\"{}\"", escape(v)))
        .collect::<Vec<_>>()
        .join(",")
}

pub struct Metrics {
    pub runs_started: Counter,
    pub jobs_finished: CounterVec,
    pub steps_finished: CounterVec,
    pub jobs_queued: Gauge,
    pub jobs_running: Gauge,
    pub agents_connected: Gauge,
    pub agent_slots_total: Gauge,
    pub agent_slots_busy: Gauge,
    pub job_duration: Histogram,
    pub queue_wait: Histogram,
    pub log_bytes: Counter,
    pub gitops_polls: CounterVec,
    pub gitops_rate_remaining: Gauge,
    pub gitops_rate_limit: Gauge,
    pub terminal_sessions: Gauge,
    pub ws_clients: Gauge,
    pub supervisor_restarts: Counter,
    pub panics_caught: Counter,
    pub quic_streams: Counter,
    pub k8s_pods_launched: CounterVec,
    /// Each runner, connected (1) or not (0).
    pub runner_up: GaugeVec,
    /// Each runner, behind the newest kiln (1) or not (0).
    pub runner_behind: GaugeVec,
    /// Each runner's update policy (1 for the one it has).
    pub runner_update_policy: GaugeVec,
    /// The kiln each runner runs (1).
    pub runner_version_info: GaugeVec,
    /// What each runner's QUIC layer dropped, by lane and reason, as it last said
    /// (`AgentMsg::NetDrops`).
    pub runner_net_dropped: GaugeVec,
    /// The CI engine's (docs/ci.md W19-R02): cache lookups by result and saves (W08-R13),
    /// attempts by conclusion and failure class, queue seconds by wait reason, and how far
    /// behind the rollups are.
    pub ci_cache: CounterVec,
    pub ci_attempts: CounterVec,
    /// A runner's writes refused for naming a grant that isn't their leg's live one (docs/ci.md
    /// W05-R36), by what they were: `result`, `event`, `step`, `log`.
    pub ci_refused_writes: CounterVec,
    pub ci_wait_seconds: CounterVec,
    pub ci_rollup_lag: Gauge,
    /// W24's (docs/ci.md W24-R28): lookups of recorded work by layer (`leg`, …) and outcome
    /// (`hit`, `miss`, `error`), and the seconds the results taken over had run.
    pub work_lookups: CounterVec,
    pub work_saved_seconds: Counter,
    /// W24-R31: bytes the reaper freed, by store and reason.
    pub work_reaped_bytes: CounterVec,
    /// The work ledger's equivalence classes (W24-R30): merges, splits and hits through a class,
    /// by layer (`leg`, `step`, `test`, `action`).
    pub work_classes: CounterVec,
}

pub fn global() -> &'static Metrics {
    static M: OnceLock<Metrics> = OnceLock::new();
    M.get_or_init(|| Metrics {
        runs_started: Counter::default(),
        jobs_finished: CounterVec::new(&["repo", "status", "executor"]),
        steps_finished: CounterVec::new(&["status"]),
        jobs_queued: Gauge::default(),
        jobs_running: Gauge::default(),
        agents_connected: Gauge::default(),
        agent_slots_total: Gauge::default(),
        agent_slots_busy: Gauge::default(),
        job_duration: Histogram::new(DURATION_BUCKETS),
        queue_wait: Histogram::new(QUEUE_BUCKETS),
        log_bytes: Counter::default(),
        gitops_polls: CounterVec::new(&["result"]),
        gitops_rate_remaining: Gauge::default(),
        gitops_rate_limit: Gauge::default(),
        terminal_sessions: Gauge::default(),
        ws_clients: Gauge::default(),
        supervisor_restarts: Counter::default(),
        panics_caught: Counter::default(),
        quic_streams: Counter::default(),
        k8s_pods_launched: CounterVec::new(&["result"]),
        runner_up: GaugeVec::of_machines(&["runner"], 0),
        runner_behind: GaugeVec::of_machines(&["runner"], 0),
        runner_update_policy: GaugeVec::of_machines(&["runner", "policy"], 0),
        runner_version_info: GaugeVec::of_machines(&["runner", "version"], 0),
        runner_net_dropped: GaugeVec::of_machines(&["runner", "lane", "reason"], 0),
        ci_cache: CounterVec::new(&["result"]),
        ci_attempts: CounterVec::new(&["conclusion", "class"]),
        ci_refused_writes: CounterVec::new(&["what"]),
        ci_wait_seconds: CounterVec::new(&["reason"]),
        ci_rollup_lag: Gauge::default(),
        work_lookups: CounterVec::new(&["layer", "outcome"]),
        work_saved_seconds: Counter::default(),
        work_reaped_bytes: CounterVec::new(&["store", "reason"]),
        work_classes: CounterVec::new(&["layer", "event"]),
    })
}

/// Repo sync's (docs/sync.md, "Watching it"): the server's, as the leader of each synced repo's
/// log; each runner's, as the copies it holds; and agent sessions' moves between machines. `repo`
/// is a synced repo's name; `machine`, a copy's machine (Observe adds `host`, the process's own).
pub struct SyncMetrics {
    /// Steps each repo's log committed and its tree took; the changes they made by `kind`
    /// (`added`, `changed`, `deleted`); and those that met another machine's change (the log kept
    /// its own; the step's version went beside it).
    pub steps_committed: CounterVec,
    pub changes: CounterVec,
    pub conflicts: CounterVec,
    /// What the server let go: `what` a step or a raft `message`, and why.
    pub dropped: CounterVec,
    /// Something done again: by the server (`step_again`, a step sent again; `contents_asked`,
    /// contents asked for again) or a runner (`fetch`, `upload`, `resend`).
    pub retries: CounterVec,
    /// What went wrong, by `kind`: a repo's `group` (server or runner), a copy's `folder` taking
    /// the log, or `look`ing at it (runner).
    pub errors: CounterVec,
    /// From a step's arrival at the server to its commit.
    pub commit_seconds: HistogramVec,
    /// Each copy, as the server last heard of it: log entries its folder hasn't taken, its own
    /// steps not in the log yet, contents it waits for, its state (every state, 1 for the one it's
    /// in), and how long since it said how it is.
    pub copy_lag_steps: GaugeVec,
    pub copy_unsent_steps: GaugeVec,
    pub copy_waiting_blobs: GaugeVec,
    pub copy_state: GaugeVec,
    pub copy_heard_age: GaugeVec,
    /// Conflict copies each repo holds, not resolved yet.
    pub conflict_files: GaugeVec,
    /// Contents machines sent (`up`) and fetched (`down`) at the server, by result, and their bytes.
    pub blob_requests: CounterVec,
    pub blob_bytes: CounterVec,
    /// A runner's: steps its copies proposed and took into their folders; what taking them did to
    /// each file (`applied`, `conflict`, `kept`: changed here and on its way, `refused`).
    pub proposed: CounterVec,
    pub applied: CounterVec,
    pub folder_writes: CounterVec,
    /// Contents moved with the server: `up` or `down`, `ok`, `present` (there already), `gone`
    /// (replaced since) or `failed` (tried again); their bytes, and how long each took.
    pub transfers: CounterVec,
    pub transfer_bytes: CounterVec,
    pub transfer_seconds: HistogramVec,
    /// From a change's look on the machine that made it to its file here (the two clocks apart
    /// add to it).
    pub apply_lag: HistogramVec,
    /// How long a look at a folder for what changed takes.
    pub look_seconds: HistogramVec,
    /// Files each copy's last look left out (too big, or unreadable).
    pub skipped_files: GaugeVec,
    /// Agent sessions moving off this machine, by result; how long a session leaving waited for
    /// its folder's last changes to be in the log, and one arriving for them to be in its folder;
    /// and what its repository carried besides synced files (`git`, `ignored`, `worktree`).
    pub moves: CounterVec,
    pub move_barrier: Histogram,
    pub move_files_wait: Histogram,
    pub move_carried_bytes: CounterVec,
    /// A runner's copies of other runners' trees (docs/reach.md §5.1): how many of each runner's
    /// it holds (`from`) and their bytes; those it let go, by `trigger` (`schedule`, `room`,
    /// `asked`), and their bytes.
    pub reach_copies: GaugeVec,
    pub reach_copies_bytes: GaugeVec,
    pub reach_let_go: CounterVec,
    pub reach_let_go_bytes: CounterVec,
}

pub fn sync() -> &'static SyncMetrics {
    static M: OnceLock<SyncMetrics> = OnceLock::new();
    M.get_or_init(|| SyncMetrics {
        steps_committed: CounterVec::new(&["repo"]),
        changes: CounterVec::new(&["repo", "kind"]),
        conflicts: CounterVec::new(&["repo"]),
        dropped: CounterVec::new(&["repo", "what", "reason"]),
        retries: CounterVec::new(&["repo", "what"]),
        errors: CounterVec::new(&["repo", "kind"]),
        commit_seconds: HistogramVec::new(&["repo"], LATENCY_BUCKETS),
        copy_lag_steps: GaugeVec::of_machines(&["repo", "machine"], 1),
        copy_unsent_steps: GaugeVec::of_machines(&["repo", "machine"], 1),
        copy_waiting_blobs: GaugeVec::of_machines(&["repo", "machine"], 1),
        copy_state: GaugeVec::of_machines(&["repo", "machine", "state"], 1),
        copy_heard_age: GaugeVec::of_machines(&["repo", "machine"], 1),
        conflict_files: GaugeVec::new(&["repo"]),
        blob_requests: CounterVec::of_machines(&["machine", "direction", "result"], 0),
        blob_bytes: CounterVec::of_machines(&["machine", "direction"], 0),
        proposed: CounterVec::new(&["repo"]),
        applied: CounterVec::new(&["repo"]),
        folder_writes: CounterVec::new(&["repo", "outcome"]),
        transfers: CounterVec::new(&["repo", "direction", "result"]),
        transfer_bytes: CounterVec::new(&["repo", "direction"]),
        transfer_seconds: HistogramVec::new(&["direction"], LATENCY_BUCKETS),
        apply_lag: HistogramVec::new(&["repo"], LATENCY_BUCKETS),
        look_seconds: HistogramVec::new(&["repo"], LATENCY_BUCKETS),
        skipped_files: GaugeVec::new(&["repo"]),
        moves: CounterVec::new(&["result"]),
        move_barrier: Histogram::new(LATENCY_BUCKETS),
        move_files_wait: Histogram::new(LATENCY_BUCKETS),
        move_carried_bytes: CounterVec::new(&["what"]),
        reach_copies: GaugeVec::new(&["from"]),
        reach_copies_bytes: GaugeVec::new(&["from"]),
        reach_let_go: CounterVec::new(&["trigger"]),
        reach_let_go_bytes: CounterVec::new(&["trigger"]),
    })
}

/// A tenth of a millisecond to ten seconds: how long a session's inbox takes to take a message.
pub const SEND_BUCKETS: &[f64] = &[0.0001, 0.00025, 0.0005, 0.001, 0.002, 0.003, 0.004, 0.005, 0.0075, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 10.0];

/// Sends (CP-T3.2; docs/sends.md): what sessions' inboxes said of the messages sent them, as the
/// server heard it, and how long taking one took where it was taken.
pub struct SendsMetrics {
    /// UI message destinations superseded by a committed custody decision (CP-T3.2).
    pub stale_target: Counter,
    /// Messages an inbox took, the first time.
    pub accepted: Counter,
    /// Messages an inbox had taken already: answered with the first time's answer, and never
    /// delivered again.
    pub repeated: Counter,
    /// Messages an inbox refused, by reason (`Refusal::reason`).
    pub refused: CounterVec,
    /// Messages the server stopped waiting for an answer to (said to be on their way).
    pub unanswered: Counter,
    /// Messages a host without inboxes handed on (`KILN_INBOX` off, or its records couldn't be
    /// opened): not checked for repeats. Answered at place (`seq`) 0.
    pub unchecked: Counter,
    /// How long a session's inbox took to take a message, on the host that took it.
    pub take_seconds: Histogram,
}

impl SendsMetrics {
    /// One answer, counted.
    pub fn said(&self, said: &crate::harness::inbox::Said) {
        match &said.answer {
            Ok(a) if a.repeat => self.repeated.inc(),
            // No inbox took it (a take's place is a revision, never 0).
            Ok(a) if a.seq == 0 => self.unchecked.inc(),
            Ok(_) => self.accepted.inc(),
            Err(r) => self.refused.inc(&[r.reason()]),
        }
    }
}

pub fn sends() -> &'static SendsMetrics {
    static M: OnceLock<SendsMetrics> = OnceLock::new();
    M.get_or_init(|| SendsMetrics {
        stale_target: Counter::default(),
        accepted: Counter::default(),
        repeated: Counter::default(),
        refused: CounterVec::new(&["reason"]),
        unanswered: Counter::default(),
        unchecked: Counter::default(),
        take_seconds: Histogram::new(SEND_BUCKETS),
    })
}

/// A host's records store's durable writes (`crate::records::turso`): for each transaction committed, the sync of the write
/// that held it (its COMMIT, which makes it durable: Turso's WAL with `SyncMode::Full`, F_FULLFSYNC on Apple's systems),
/// and how many transactions that write held. On a runner its transactions are its sessions' inboxes' takes, one a message
/// (`crate::harness::inbox`): beside `kiln_sends_take_seconds`, a message's whole take, they say how much of it was its
/// sync, and how often messages shared one (runner-fan: the share of a message's answer its runner's sync is).
pub struct RecordsMetrics {
    /// Each committed transaction's wait for its write's sync.
    pub sync_seconds: Histogram,
    /// Each committed transaction's group: the transactions its write held.
    pub group_size: Histogram,
}

impl RecordsMetrics {
    /// A durable write of `n` transactions, whose sync took `synced`: each of them waited for it.
    pub fn committed(&self, synced: std::time::Duration, n: u64) {
        self.sync_seconds.observe_n(synced.as_secs_f64(), n);
        self.group_size.observe_n(f64::from(u32::try_from(n).unwrap_or(u32::MAX)), n);
    }
}

/// The records store's families, made by its first durable write: a process that writes no records renders none (goal 11,
/// plan 01a1a87b2e56 step 5's rule for a runner's registry, `crate::route_latency::ROUTES`).
static RECORDS: OnceLock<RecordsMetrics> = OnceLock::new();

pub fn records() -> &'static RecordsMetrics {
    RECORDS.get_or_init(|| RecordsMetrics { sync_seconds: Histogram::new(SEND_BUCKETS), group_size: Histogram::new(crate::records::turso::GROUP_BUCKETS) })
}

/// The records store's families, in the exposition, where they're made ([`RECORDS`]).
fn render_records(o: &mut String) {
    let Some(m) = RECORDS.get() else { return };
    let _ = writeln!(o, "# HELP kiln_records_sync_seconds How long each transaction a host's records store committed waited for its write's sync (on a runner: each message its sessions' inboxes took).\n# TYPE kiln_records_sync_seconds histogram");
    m.sync_seconds.render(o, "kiln_records_sync_seconds", "");
    let _ = writeln!(o, "# HELP kiln_records_group_size How many transactions the durable write that held each committed transaction held.\n# TYPE kiln_records_group_size histogram");
    m.group_size.render(o, "kiln_records_group_size", "");
}

/// Sends' families, in the exposition.
fn render_sends(o: &mut String) {
    let m = sends();
    let help = |o: &mut String, name: &str, kind: &str, h: &str| {
        let _ = writeln!(o, "# HELP {name} {h}\n# TYPE {name} {kind}");
    };
    for (name, h, v) in [
        ("kiln_sends_accepted_total", "Messages a session's inbox took, the first time.", m.accepted.get()),
        ("kiln_sends_repeated_total", "Messages a session's inbox had taken already: answered, never delivered again.", m.repeated.get()),
        ("kiln_sends_unanswered_total", "Messages the server stopped waiting for an inbox's answer to.", m.unanswered.get()),
        ("kiln_sends_stale_target_total", "Message target hints superseded by committed custody.", m.stale_target.get()),
        ("kiln_sends_unchecked_total", "Messages a host without inboxes handed on, not checked for repeats.", m.unchecked.get()),
    ] {
        help(o, name, "counter", h);
        let _ = writeln!(o, "{name} {v}");
    }
    help(o, "kiln_sends_refused_total", "counter", "Messages a session's inbox refused, by reason.");
    m.refused.render(o, "kiln_sends_refused_total");
    help(o, "kiln_sends_take_seconds", "histogram", "How long a session's inbox took to take a message, where it was taken.");
    m.take_seconds.render(o, "kiln_sends_take_seconds", "");
}

/// A family as docs/agents.md ("Metrics") lists it: its name, type, label and that label's values
/// (none: it has no label), and what it counts (its help, word for word the doc's).
pub(crate) struct Family {
    pub name: &'static str,
    pub kind: &'static str,
    pub label: Option<(&'static str, &'static [&'static str])>,
    pub help: &'static str,
}

/// Agents' families (agreed with Observe's owner, 2026-10-20; CP-M2): the goal driver's sends and
/// the goals it saw end, and the harness host's looks and record writes. In this order, they're
/// the fields of [`AgentMetrics`].
pub(crate) const AGENTS: [Family; 4] = [
    Family {
        name: "kiln_goals_sent_total",
        kind: "counter",
        label: Some(("kind", &["start", "reminder"])),
        help: "Goals the goal driver sent an agent: a goal's first send, or afresh once resumed or reworded (start), or again after the agent stopped short of it (reminder).",
    },
    Family {
        name: "kiln_goals_ended_total",
        kind: "counter",
        label: Some(("status", &["met", "skipped"])),
        help: "Goals that ended: met (as its harness, the agent or you said, or with its plan's steps or run), or skipped (cleared in the agent, skipped through goal control, or taken out while under way).",
    },
    Family { name: "kiln_harness_polls_total", kind: "counter", label: None, help: "Looks the harness host's watch took at what its harnesses run (every 10 s)." },
    Family { name: "kiln_harness_records_written_total", kind: "counter", label: None, help: "Writes of the harness host's record of its sessions." },
];

/// The agents' families' counts ([`AGENTS`]): every series there from the start, at 0, so a rate
/// reads from the first scrape. Production counts into [`agents`]; a test into one of its own.
pub struct AgentMetrics {
    pub goals_sent: CounterVec,
    pub goals_ended: CounterVec,
    pub harness_polls: Counter,
    pub harness_records_written: Counter,
}

impl Default for AgentMetrics {
    fn default() -> Self {
        let m = Self { goals_sent: CounterVec::new(&["kind"]), goals_ended: CounterVec::new(&["status"]), harness_polls: Counter::default(), harness_records_written: Counter::default() };
        let [sent, ended, ..] = &AGENTS;
        for (family, v) in [(sent, &m.goals_sent), (ended, &m.goals_ended)] {
            for value in family.label.map_or(&[][..], |(_, values)| values) {
                v.add(&[*value], 0);
            }
        }
        m
    }
}

impl AgentMetrics {
    /// A goal sent to its agent: its first send, or again (`reminder`).
    pub fn goal_sent(&self, reminder: bool) {
        self.goals_sent.inc(&[if reminder { "reminder" } else { "start" }]);
    }

    /// A goal ended: met, or skipped.
    pub fn goal_ended(&self, met: bool) {
        self.goals_ended.inc(&[if met { "met" } else { "skipped" }]);
    }
}

pub fn agents() -> &'static AgentMetrics {
    static M: OnceLock<AgentMetrics> = OnceLock::new();
    M.get_or_init(AgentMetrics::default)
}

/// The agents' families of `m`, in the exposition.
fn render_agents(m: &AgentMetrics, o: &mut String) {
    let [sent, ended, polls, written] = &AGENTS;
    let head = |o: &mut String, f: &Family| {
        let _ = writeln!(o, "# HELP {} {}\n# TYPE {} {}", f.name, f.help, f.name, f.kind);
    };
    head(o, sent);
    m.goals_sent.render(o, sent.name);
    head(o, ended);
    m.goals_ended.render(o, ended.name);
    head(o, polls);
    let _ = writeln!(o, "{} {}", polls.name, m.harness_polls.get());
    head(o, written);
    let _ = writeln!(o, "{} {}", written.name, m.harness_records_written.get());
}

/// What kiln's QUIC layer let go before it reached the wire (`crate::net`, docs/wire.md, "Loss
/// below the channel"), by `lane` (`crate::proto::lane_name`) and `reason`: `shed` (a lane that
/// may lose frames had its queue full: its oldest went), `stuck` (a control lane had its queue
/// full: its connection was closed, and what it held went with it), `refused` (the transport
/// wouldn't take it), `closed` (its connection closed, or its peer wasn't connected, with it
/// queued), `ended` (the net loop started over, or stopped, with it queued) and `chaos` (a test
/// build's fault). The channel sends again what of these it carried. `toward`: the same by peer, for
/// the server's runner pages. `drops`: told each drop, so what makes up for one (a side's `Have`
/// said again, its count told) wakes on it, never on a clock (goal 9).
pub struct NetMetrics {
    pub frames_dropped: CounterVec,
    toward: Rcu<BTreeMap<u64, BTreeMap<(&'static str, &'static str), u64>>>,
    pub drops: crate::rt::Changed,
    /// Frames let go so far, every lane and reason: a waiter compares it with what it saw, after it
    /// listens to `drops`, so none goes by unseen between.
    dropped_n: AtomicU64,
}

impl Default for NetMetrics {
    fn default() -> Self {
        Self { frames_dropped: CounterVec::new(&["lane", "reason"]), toward: Rcu::default(), drops: crate::rt::Changed::new(), dropped_n: AtomicU64::new(0) }
    }
}

impl NetMetrics {
    /// `n` frames of `lane` to `peer` dropped, for `reason`.
    pub fn dropped(&self, peer: u64, lane: u32, reason: &'static str, n: u64) {
        if n == 0 {
            return;
        }
        let lane = crate::proto::lane_name(lane);
        self.frames_dropped.add(&[lane, reason], n);
        self.toward.update(|t| *t.entry(peer).or_default().entry((lane, reason)).or_insert(0) += n);
        self.dropped_n.fetch_add(n, Ordering::SeqCst);
        self.drops.notify();
    }

    /// Frames let go so far, every lane and reason.
    pub fn dropped_so_far(&self) -> u64 {
        self.dropped_n.load(Ordering::SeqCst)
    }

    /// Waits until more frames were let go than `seen`: at once if more were already.
    pub async fn dropped_since(&self, seen: u64) {
        let wait = self.drops.listen();
        if self.dropped_so_far() != seen {
            return;
        }
        wait.await;
    }

    /// What this process dropped, by lane and reason.
    pub fn counts(&self) -> Vec<crate::proto::NetDrop> {
        self.frames_dropped
            .series()
            .into_iter()
            .filter_map(|(k, frames)| match k.as_slice() {
                [lane, reason] => Some(crate::proto::NetDrop { lane: lane.clone(), reason: reason.clone(), frames }),
                _ => None,
            })
            .collect()
    }

    /// The frames dropped toward every runner, as they stand now: a copy swapped in whole at each drop,
    /// so by its identity a read kept in memory knows they changed (`crate::reads::AgentsKey`).
    pub fn toward_all(&self) -> std::sync::Arc<BTreeMap<u64, BTreeMap<(&'static str, &'static str), u64>>> {
        self.toward.get()
    }

    /// What this process dropped of what it had for `peer`, by lane and reason.
    pub fn toward(&self, peer: u64) -> Vec<crate::proto::NetDrop> {
        self.toward
            .load()
            .get(&peer)
            .map(|m| m.iter().map(|((lane, reason), n)| crate::proto::NetDrop { lane: (*lane).to_owned(), reason: (*reason).to_owned(), frames: *n }).collect())
            .unwrap_or_default()
    }
}

/// What the wires couldn't read (`crate::wire::unread`, docs/wire.md "What can't be read"), by
/// `wire` and `code`: every series there from the start. No label says who sent it: the audit log
/// and its runner's or agent's page say that.
pub struct WireMetrics {
    pub refused: CounterVec,
    /// Fields this build doesn't know in payloads it read, taken (`crate::wire::payload`), by
    /// `wire`: one for each such field of each payload looked at, one of a kind (a message's variant)
    /// at a time, the next once the last is done (on a shard, with the compute pool's spare time).
    pub ignored: CounterVec,
    /// The payloads looked at for such fields, by `wire` ([`WireMetrics::ignored`]'s): with it, a rate.
    pub checked: CounterVec,
}

pub fn wire() -> &'static WireMetrics {
    static M: OnceLock<WireMetrics> = OnceLock::new();
    M.get_or_init(|| {
        let (refused, ignored, checked) = (CounterVec::new(&["wire", "code"]), CounterVec::new(&["wire"]), CounterVec::new(&["wire"]));
        for w in crate::wire::WIRES {
            for c in crate::wire::unread::Code::ALL {
                refused.add(&[w.name(), c.name()], 0);
            }
            ignored.add(&[w.name()], 0);
            checked.add(&[w.name()], 0);
        }
        WireMetrics { refused, ignored, checked }
    })
}

fn render_wire(o: &mut String) {
    let _ = writeln!(
        o,
        "# HELP kiln_wire_refused_total Messages kiln couldn't read, refused, by wire and code (unknown, malformed).\n# TYPE kiln_wire_refused_total counter"
    );
    wire().refused.render(o, "kiln_wire_refused_total");
    let _ = writeln!(
        o,
        "# HELP kiln_wire_ignored_fields_total Fields kiln didn't know in a message it read, taken and ignored, by wire: one for each such field of each payload looked at (one of a kind at a time, the next once the last is done; kiln_wire_checked_payloads_total counts them).\n# TYPE kiln_wire_ignored_fields_total counter"
    );
    wire().ignored.render(o, "kiln_wire_ignored_fields_total");
    let _ = writeln!(
        o,
        "# HELP kiln_wire_checked_payloads_total Payloads kiln looked at for fields it didn't know, by wire: one of a kind (a message's variant) at a time, the next once the last is done.\n# TYPE kiln_wire_checked_payloads_total counter"
    );
    wire().checked.render(o, "kiln_wire_checked_payloads_total");
    let _ = writeln!(
        o,
        "# HELP kiln_wire_checks_waiting Payloads read on the shards waiting to be looked at for fields kiln doesn't know, which the compute pool's workers do only with time to spare (as one finds no job): a pool that's never free leaves them waiting.\n# TYPE kiln_wire_checks_waiting gauge\nkiln_wire_checks_waiting {}",
        crate::wire::payload::checks_waiting()
    );
}

/// TLS handshakes on kiln's browser-facing listeners (goal 7 step 3, plan
/// 01a1a832ebbf7327a203df446e16ecac), by `door` (`server`: the server's own listeners with
/// `server.https`; `front_door`: a runner's HTTPS) and `kind` (`full`, `full_hello_retry`,
/// `resumed`): every series there from the start.
pub struct TlsMetrics {
    pub handshakes: CounterVec,
}

/// The doors [`TlsMetrics`] counts.
pub const TLS_DOORS: [&str; 2] = ["server", "front_door"];
/// The kinds of handshake it counts (`crate::http::tls::Stream::handshake`).
pub const TLS_HANDSHAKES: [&str; 3] = ["full", "full_hello_retry", "resumed"];

impl TlsMetrics {
    /// One handshake completed on `door`, of `kind`.
    pub fn handshake(&self, door: &'static str, kind: &'static str) {
        self.handshakes.inc(&[door, kind]);
    }
}

pub fn tls() -> &'static TlsMetrics {
    static M: OnceLock<TlsMetrics> = OnceLock::new();
    M.get_or_init(|| {
        let handshakes = CounterVec::new(&["door", "kind"]);
        for door in TLS_DOORS {
            for kind in TLS_HANDSHAKES {
                handshakes.add(&[door, kind], 0);
            }
        }
        TlsMetrics { handshakes }
    })
}

fn render_tls(o: &mut String) {
    let _ = writeln!(
        o,
        "# HELP kiln_tls_handshakes_total TLS handshakes completed on kiln's browser-facing listeners, by door (server, front_door) and kind (full, full_hello_retry, resumed).\n# TYPE kiln_tls_handshakes_total counter"
    );
    tls().handshakes.render(o, "kiln_tls_handshakes_total");
}

pub fn net() -> &'static NetMetrics {
    static M: OnceLock<NetMetrics> = OnceLock::new();
    M.get_or_init(NetMetrics::default)
}

/// The `kiln_net_*` families, in the exposition: this process's drops, and (the server's) what each
/// runner last said its own were.
fn render_net(o: &mut String) {
    let _ = writeln!(
        o,
        "# HELP kiln_net_frames_dropped_total Frames kiln's QUIC layer let go before they reached the wire, by lane and reason (shed, stuck, refused, closed, ended, chaos).\n# TYPE kiln_net_frames_dropped_total counter"
    );
    net().frames_dropped.render(o, "kiln_net_frames_dropped_total");
    let _ = writeln!(o, "# HELP kiln_runner_net_frames_dropped Frames each runner's QUIC layer let go, by lane and reason, as it last said.\n# TYPE kiln_runner_net_frames_dropped gauge");
    global().runner_net_dropped.render(o, "kiln_runner_net_frames_dropped");
}

/// Lock-free hardening telemetry counters and gauges exported from `crate::net`,
/// `crate::reach::quic`, and `crate::http::client` (zero locks on the hot `/metrics` path).
fn render_hardening(o: &mut String) {
    let scalar = |o: &mut String, name: &str, kind: &str, h: &str, v: u64| {
        let _ = writeln!(o, "# HELP {name} {h}\n# TYPE {name} {kind}\n{name} {v}");
    };
    scalar(
        o,
        "kiln_net_outbound_shed_frames_total",
        "counter",
        "Outbound frames immediately dropped by the hub QUIC two-stage load shedder.",
        crate::net::outbound_shed_frames(),
    );
    scalar(
        o,
        "kiln_net_fail_slow_suspect_peers",
        "gauge",
        "Server QUIC peers currently graded fail-slow Suspect.",
        crate::net::fail_slow_suspect_peers(),
    );
    scalar(
        o,
        "kiln_net_fail_slow_drain_peers",
        "gauge",
        "Server QUIC peers currently graded fail-slow Drain.",
        crate::net::fail_slow_drain_peers(),
    );
    scalar(
        o,
        "kiln_net_fail_slow_transitions_total",
        "counter",
        "Fail-slow grade transitions observed on the server QUIC endpoint.",
        crate::net::fail_slow_transitions(),
    );
    scalar(
        o,
        "kiln_net_path_degraded_peers",
        "gauge",
        "QUIC peers whose path currently reports Degrading without Progressing.",
        crate::net::path_degraded_peers(),
    );
    scalar(
        o,
        "kiln_net_path_degrading_events_total",
        "counter",
        "Path Degrading signals observed on hub QUIC connections.",
        crate::net::path_degrading_events(),
    );
    scalar(
        o,
        "kiln_net_path_progressing_events_total",
        "counter",
        "Path Progressing recovery signals observed on hub QUIC connections.",
        crate::net::path_progressing_events(),
    );
    scalar(
        o,
        "kiln_p2p_outbound_shed_frames_total",
        "counter",
        "Outbound P2P frames dropped by the two-stage load shedder or transport Busy refusal.",
        crate::reach::quic::p2p_outbound_shed_frames(),
    );
    scalar(
        o,
        "kiln_p2p_fail_slow_suspect_peers",
        "gauge",
        "Direct P2P QUIC peers currently graded fail-slow Suspect.",
        crate::reach::quic::p2p_fail_slow_suspect_peers(),
    );
    scalar(
        o,
        "kiln_p2p_fail_slow_drain_peers",
        "gauge",
        "Direct P2P QUIC peers currently graded fail-slow Drain.",
        crate::reach::quic::p2p_fail_slow_drain_peers(),
    );
    scalar(
        o,
        "kiln_p2p_fail_slow_transitions_total",
        "counter",
        "Fail-slow grade transitions observed on the direct P2P QUIC endpoint.",
        crate::reach::quic::p2p_fail_slow_transitions(),
    );
    scalar(
        o,
        "kiln_p2p_path_degrading_events_total",
        "counter",
        "Path Degrading signals observed on direct P2P QUIC connections.",
        crate::reach::quic::p2p_path_degrading_events(),
    );
    scalar(
        o,
        "kiln_p2p_path_progressing_events_total",
        "counter",
        "Path Progressing recovery signals observed on direct P2P QUIC connections.",
        crate::reach::quic::p2p_path_progressing_events(),
    );
    scalar(
        o,
        "kiln_p2p_disk_slow_events_total",
        "counter",
        "Peer DiskSlow liveness signals observed on the direct P2P QUIC endpoint.",
        crate::reach::quic::p2p_disk_slow_events(),
    );
    scalar(
        o,
        "kiln_p2p_dial_breaker_trips_total",
        "counter",
        "Per-peer direct P2P QUIC dial circuit breaker open transitions.",
        crate::reach::quic::p2p_dial_breaker_trips(),
    );
    scalar(
        o,
        "kiln_http_client_retry_budget_refused_total",
        "counter",
        "Outbound HTTP/WebSocket retries refused because the per-origin retry budget was exhausted.",
        crate::http::client::retry_budget_refused(),
    );
    scalar(
        o,
        "kiln_http_client_circuit_breaker_refused_total",
        "counter",
        "Outbound HTTP/WebSocket requests refused by an open or probe-limited per-origin circuit breaker.",
        crate::http::client::circuit_breaker_refused(),
    );
    scalar(
        o,
        "kiln_http_client_circuit_breaker_trips_total",
        "counter",
        "Per-origin outbound HTTP/WebSocket circuit breaker open transitions.",
        crate::http::client::circuit_breaker_trips(),
    );
}

/// kiln's bytes behind kiln-seams' `Blobs` (docs/blobs.md), by `store` (`local`, `s3`): requests by
/// `op` and `outcome` (`ok`, `refused`: a typed refusal, `unavailable`: the store couldn't answer);
/// how long each took; the bytes `written` and `read`; objects let go by what keeps them (`kind`:
/// `cas`, `sync`, `recordings`, `transcripts`); and closed conversations whose record couldn't be
/// archived before the conversation store let it go (`crate::harness::archive`).
pub struct BlobsMetrics {
    pub requests: CounterVec,
    pub seconds: HistogramVec,
    pub bytes: CounterVec,
    pub collected: CounterVec,
    pub archives_given_up: Counter,
}

pub fn blobs() -> &'static BlobsMetrics {
    static M: OnceLock<BlobsMetrics> = OnceLock::new();
    M.get_or_init(|| BlobsMetrics {
        requests: CounterVec::new(&["store", "op", "outcome"]),
        seconds: HistogramVec::new(&["store", "op"], LATENCY_BUCKETS),
        bytes: CounterVec::new(&["store", "direction"]),
        collected: CounterVec::new(&["kind"]),
        archives_given_up: Counter::default(),
    })
}

/// The bus kiln's events ride (docs/bus.md): what its live feeds published and were refused, and
/// what its viewers were told they missed.
pub struct BusMetrics {
    /// Frames the live feeds published.
    pub published: Counter,
    /// What the bus refused a live feed, by operation (create, publish, delete).
    pub refused: CounterVec,
    /// Viewers told they fell behind what a feed keeps, and sent back to a snapshot.
    pub lag_notices: Counter,
    /// How long a frame took from its publish to a viewer's read.
    pub delivery_seconds: Histogram,
}

pub fn bus() -> &'static BusMetrics {
    static M: OnceLock<BusMetrics> = OnceLock::new();
    M.get_or_init(|| BusMetrics { published: Counter::default(), refused: CounterVec::new(&["op"]), lag_notices: Counter::default(), delivery_seconds: Histogram::new(DELIVERY_BUCKETS) })
}

/// The bus's figures as the server's node states them when scraped: set by whoever holds the bus.
#[derive(Default)]
pub struct BusGauges {
    pub topics: Gauge,
    pub viewers: Gauge,
    pub memory_bytes: Gauge,
    pub memory_limit_bytes: Gauge,
    /// The most bytes one topic's retention has asked the bus to keep since the server started
    /// (`crate::harness::live`'s feeds raise it as they publish; goal 11, plan 01a1a87b2e56 step 3).
    pub topic_bytes_peak: Gauge,
    /// The most the bus can hold with the topics and subscriptions it holds, never past its limit
    /// (`crate::bus::QuiverBus::bound`; goal 11, plan 01a1a87b2e56 step 3).
    pub memory_bound_bytes: Gauge,
}

pub fn bus_gauges() -> &'static BusGauges {
    static M: OnceLock<BusGauges> = OnceLock::new();
    M.get_or_init(BusGauges::default)
}

/// The bus's row of what the server's memory holds, by owner: its bytes, and its bound once the bus has been
/// observed (its limit is set then; goal 11, plan 01a1a87b2e56 step 3). The bound is the one that binds: the
/// most its topics and subscriptions can hold, never past its limit.
fn bus_memory(g: &BusGauges) -> (u64, Option<u64>) {
    let observed = g.memory_limit_bytes.get() > 0;
    (u64::try_from(g.memory_bytes.get()).unwrap_or(0), observed.then(|| u64::try_from(g.memory_bound_bytes.get()).unwrap_or(0)))
}

/// The `kiln_bus_*` families, in the exposition.
fn render_bus(o: &mut String) {
    let m = bus();
    let g = bus_gauges();
    let help = |o: &mut String, name: &str, kind: &str, h: &str| {
        let _ = writeln!(o, "# HELP {name} {h}\n# TYPE {name} {kind}");
    };
    help(o, "kiln_bus_published_total", "counter", "Frames sessions' live feeds published on the bus.");
    let _ = writeln!(o, "kiln_bus_published_total {}", m.published.get());
    help(o, "kiln_bus_refused_total", "counter", "Operations the bus refused a live feed, by operation (create, publish, delete): each sends the feed's viewers back to a snapshot.");
    m.refused.render(o, "kiln_bus_refused_total");
    help(o, "kiln_bus_lag_notices_total", "counter", "Viewers told they fell behind what a live feed keeps, and sent back to a snapshot.");
    let _ = writeln!(o, "kiln_bus_lag_notices_total {}", m.lag_notices.get());
    help(o, "kiln_bus_delivery_seconds", "histogram", "How long a live feed's frame took from its publish to a viewer's read.");
    m.delivery_seconds.render(o, "kiln_bus_delivery_seconds", "");
    help(o, "kiln_bus_topics", "gauge", "Topics the bus holds.");
    let _ = writeln!(o, "kiln_bus_topics {}", g.topics.get());
    help(o, "kiln_bus_viewers", "gauge", "Viewers reading sessions' live feeds.");
    let _ = writeln!(o, "kiln_bus_viewers {}", g.viewers.get());
    help(o, "kiln_bus_memory_bytes", "gauge", "Bytes the bus's messages take, framing included, until their readers let them go.");
    let _ = writeln!(o, "kiln_bus_memory_bytes {}", g.memory_bytes.get());
    help(o, "kiln_bus_memory_limit_bytes", "gauge", "Bytes the bus's messages may take ([bus] memory).");
    let _ = writeln!(o, "kiln_bus_memory_limit_bytes {}", g.memory_limit_bytes.get());
    help(o, "kiln_bus_topic_bytes_peak", "gauge", "The most bytes one topic has asked the bus to keep since the server started: a live feed's newest frames, as many as it keeps, their keys and payloads as [bus] topic_bytes counts them (past topic_bytes the bus keeps fewer).");
    let _ = writeln!(o, "kiln_bus_topic_bytes_peak {}", g.topic_bytes_peak.get());
}

/// kiln's events (`crate::events`, CP-T2.2 step 8): relayed from the outbox to the bus's persisted
/// topic `kiln.events`, and delivered from it.
pub struct EventsMetrics {
    /// Outbox rows the relay published and let go.
    pub relayed: Counter,
    /// Events published to `kiln.events`.
    pub published: Counter,
    /// Events said that couldn't be recorded, so won't be delivered.
    pub unrecorded: Counter,
    /// Outbox rows of a kind this build doesn't know (a later build's, after a rollback).
    pub unknown_kind: Counter,
    /// Outbox rows waiting to be relayed, as the relay last saw.
    pub outbox_pending: Gauge,
    /// Deliveries the topic's readers logged, by kind (webhook, notify).
    pub logged: CounterVec,
    /// Tries of deliveries, by kind and result (sent, retry, failed, skipped).
    pub attempts: CounterVec,
    /// Events a reader never took, the topic having let them go first, by its deliveries' kind.
    pub missed: CounterVec,
    /// How long a delivery waited from its logging to its sending, by kind.
    pub delivery_wait: HistogramVec,
    /// Deliveries waiting to be sent, by kind, as their senders last counted.
    pub pending: GaugeVec,
}

/// A delivery's wait, from a twentieth of a second (sent at once, where a healthy one's p50 and p99
/// both fall) to a day (tried until given up).
const EVENT_DELIVERY_BUCKETS: &[f64] = &[0.05, 0.25, 1.0, 5.0, 30.0, 60.0, 300.0, 1800.0, 3600.0, 21_600.0, 86_400.0];

pub fn events() -> &'static EventsMetrics {
    static M: OnceLock<EventsMetrics> = OnceLock::new();
    M.get_or_init(|| EventsMetrics {
        relayed: Counter::default(),
        published: Counter::default(),
        unrecorded: Counter::default(),
        unknown_kind: Counter::default(),
        outbox_pending: Gauge::default(),
        logged: CounterVec::new(&["kind"]),
        attempts: CounterVec::new(&["kind", "result"]),
        missed: CounterVec::new(&["kind"]),
        delivery_wait: HistogramVec::new(&["kind"], EVENT_DELIVERY_BUCKETS),
        pending: GaugeVec::new(&["kind"]),
    })
}

/// Per-session conversation Raft WAL replication metrics (`crate::convo::raft`).
pub struct ConvoRaftMetrics {
    pub groups: Gauge,
    pub leading: Gauge,
    pub dropped_proposals: Counter,
    pub corrupt_entries: Counter,
    pub reopened_replicas: Counter,
    pub retired_groups: Counter,
    pub stalled_events: Counter,
    pub snapshots_built: Counter,
    pub owner_fence_failures: Counter,
}

pub fn convo_raft() -> &'static ConvoRaftMetrics {
    static M: OnceLock<ConvoRaftMetrics> = OnceLock::new();
    M.get_or_init(|| ConvoRaftMetrics {
        groups: Gauge::default(),
        leading: Gauge::default(),
        dropped_proposals: Counter::default(),
        corrupt_entries: Counter::default(),
        reopened_replicas: Counter::default(),
        retired_groups: Counter::default(),
        stalled_events: Counter::default(),
        snapshots_built: Counter::default(),
        owner_fence_failures: Counter::default(),
    })
}

fn render_convo_raft(o: &mut String) {
    let m = convo_raft();
    let help = |o: &mut String, name: &str, kind: &str, h: &str| {
        let _ = writeln!(o, "# HELP {name} {h}\n# TYPE {name} {kind}");
    };
    help(o, "kiln_convo_raft_owner_fence_failures_total","counter","Failed durable former-owner fencing attempts on this node.");
    let _ = writeln!(o,"kiln_convo_raft_owner_fence_failures_total {}",m.owner_fence_failures.get());
    help(o, "kiln_convo_raft_groups", "gauge", "Active per-session conversation Raft groups open on this node.");
    let _ = writeln!(o, "kiln_convo_raft_groups {}", m.groups.get());
    help(o, "kiln_convo_raft_leading", "gauge", "Active per-session conversation Raft groups led by this node.");
    let _ = writeln!(o, "kiln_convo_raft_leading {}", m.leading.get());
    help(o, "kiln_convo_raft_dropped_proposals_total", "counter", "Conversation Raft proposals dropped due to non-voter refusal, encoding failure, or unflushable shutdown.");
    let _ = writeln!(o, "kiln_convo_raft_dropped_proposals_total {}", m.dropped_proposals.get());
    help(o, "kiln_convo_raft_corrupt_entries_total", "counter", "Committed conversation Raft WAL entries that failed to decode or reassemble.");
    let _ = writeln!(o, "kiln_convo_raft_corrupt_entries_total {}", m.corrupt_entries.get());
    help(o, "kiln_convo_raft_reopened_replicas_total", "counter", "Fenced conversation Raft replicas reopened from durable state.");
    let _ = writeln!(o, "kiln_convo_raft_reopened_replicas_total {}", m.reopened_replicas.get());
    help(o, "kiln_convo_raft_retired_groups_total", "counter", "Closed conversation Raft groups retired and removed from WAL once replicated.");
    let _ = writeln!(o, "kiln_convo_raft_retired_groups_total {}", m.retired_groups.get());
    help(o, "kiln_convo_raft_stalled_events_total", "counter", "Conversation Raft WAL stall events triggering compaction.");
    let _ = writeln!(o, "kiln_convo_raft_stalled_events_total {}", m.stalled_events.get());
    help(o, "kiln_convo_raft_snapshots_built_total", "counter", "Full-history conversation Raft snapshots built off the owner thread.");
    let _ = writeln!(o, "kiln_convo_raft_snapshots_built_total {}", m.snapshots_built.get());
}

/// Segmented rotating conversation WAL metrics (`crate::convo::wal`).
pub struct ConvoWalMetrics {
    pub segments: Gauge,
    pub total_bytes: Gauge,
    pub live_bytes: Gauge,
    pub active_segment_id: Gauge,
    pub min_live_segment_id: Gauge,
    pub groups: Gauge,
    pub open_sealed_readers: Gauge,
    pub read_cache_bytes: Gauge,
    pub rotations: CounterVec,
    pub flushes: Counter,
    pub frames_written: Counter,
    pub bytes_written: Counter,
    pub gc_relocations: Counter,
    pub gc_segments_deleted: Counter,
    pub gc_bytes_reclaimed: Counter,
    pub read_cache_hits: Counter,
    pub read_cache_misses: Counter,
    pub flush_seconds: Histogram,
}

pub fn convo_wal() -> &'static ConvoWalMetrics {
    static M: OnceLock<ConvoWalMetrics> = OnceLock::new();
    M.get_or_init(|| {
        let rotations = CounterVec::new(&["reason"]);
        rotations.add(&["size"], 0);
        rotations.add(&["age"], 0);
        ConvoWalMetrics {
            segments: Gauge::default(),
            total_bytes: Gauge::default(),
            live_bytes: Gauge::default(),
            active_segment_id: Gauge::default(),
            min_live_segment_id: Gauge::default(),
            groups: Gauge::default(),
            open_sealed_readers: Gauge::default(),
            read_cache_bytes: Gauge::default(),
            rotations,
            flushes: Counter::default(),
            frames_written: Counter::default(),
            bytes_written: Counter::default(),
            gc_relocations: Counter::default(),
            gc_segments_deleted: Counter::default(),
            gc_bytes_reclaimed: Counter::default(),
            read_cache_hits: Counter::default(),
            read_cache_misses: Counter::default(),
            flush_seconds: Histogram::new(DELIVERY_BUCKETS),
        }
    })
}

fn render_convo_wal(o: &mut String) {
    let m = convo_wal();
    let help = |o: &mut String, name: &str, kind: &str, h: &str| {
        let _ = writeln!(o, "# HELP {name} {h}\n# TYPE {name} {kind}");
    };
    help(o, "kiln_convo_wal_segments", "gauge", "Number of conversation WAL segment files currently on disk.");
    let _ = writeln!(o, "kiln_convo_wal_segments {}", m.segments.get());
    help(o, "kiln_convo_wal_total_bytes", "gauge", "Total bytes across all conversation WAL segments on disk.");
    let _ = writeln!(o, "kiln_convo_wal_total_bytes {}", m.total_bytes.get());
    help(o, "kiln_convo_wal_live_bytes", "gauge", "Estimated live bytes across all conversation WAL segments.");
    let _ = writeln!(o, "kiln_convo_wal_live_bytes {}", m.live_bytes.get());
    help(o, "kiln_convo_wal_active_segment_id", "gauge", "Segment ID of the currently active conversation WAL segment.");
    let _ = writeln!(o, "kiln_convo_wal_active_segment_id {}", m.active_segment_id.get());
    help(o, "kiln_convo_wal_min_live_segment_id", "gauge", "Durable GC watermark segment ID below which sealed segments are reclaimable.");
    let _ = writeln!(o, "kiln_convo_wal_min_live_segment_id {}", m.min_live_segment_id.get());
    help(o, "kiln_convo_wal_groups", "gauge", "Live conversation Raft groups tracked in the segmented WAL.");
    let _ = writeln!(o, "kiln_convo_wal_groups {}", m.groups.get());
    help(o, "kiln_convo_wal_open_sealed_readers", "gauge", "Open read-only file handles currently cached for sealed WAL segments.");
    let _ = writeln!(o, "kiln_convo_wal_open_sealed_readers {}", m.open_sealed_readers.get());
    help(o, "kiln_convo_wal_read_cache_bytes", "gauge", "Current bytes held in the shared conversation WAL LRU read cache.");
    let _ = writeln!(o, "kiln_convo_wal_read_cache_bytes {}", m.read_cache_bytes.get());
    help(o, "kiln_convo_wal_rotations_total", "counter", "Conversation WAL segment rotations by reason (size, age).");
    m.rotations.render(o, "kiln_convo_wal_rotations_total");
    help(o, "kiln_convo_wal_flushes_total", "counter", "Conversation WAL group-commit fsync flushes.");
    let _ = writeln!(o, "kiln_convo_wal_flushes_total {}", m.flushes.get());
    help(o, "kiln_convo_wal_frames_written_total", "counter", "Framed KWF1 records written to conversation WAL segments.");
    let _ = writeln!(o, "kiln_convo_wal_frames_written_total {}", m.frames_written.get());
    help(o, "kiln_convo_wal_bytes_written_total", "counter", "Total bytes written to conversation WAL segments.");
    let _ = writeln!(o, "kiln_convo_wal_bytes_written_total {}", m.bytes_written.get());
    help(o, "kiln_convo_wal_gc_relocations_total", "counter", "Sparse-tail copy-forward GC relocation frames written.");
    let _ = writeln!(o, "kiln_convo_wal_gc_relocations_total {}", m.gc_relocations.get());
    help(o, "kiln_convo_wal_gc_segments_deleted_total", "counter", "Sealed conversation WAL segments reclaimed and deleted.");
    let _ = writeln!(o, "kiln_convo_wal_gc_segments_deleted_total {}", m.gc_segments_deleted.get());
    help(o, "kiln_convo_wal_gc_bytes_reclaimed_total", "counter", "Bytes reclaimed by deleting sealed conversation WAL segments.");
    let _ = writeln!(o, "kiln_convo_wal_gc_bytes_reclaimed_total {}", m.gc_bytes_reclaimed.get());
    help(o, "kiln_convo_wal_read_cache_hits_total", "counter", "Conversation WAL shared LRU read cache hits.");
    let _ = writeln!(o, "kiln_convo_wal_read_cache_hits_total {}", m.read_cache_hits.get());
    help(o, "kiln_convo_wal_read_cache_misses_total", "counter", "Conversation WAL shared LRU read cache misses.");
    let _ = writeln!(o, "kiln_convo_wal_read_cache_misses_total {}", m.read_cache_misses.get());
    help(o, "kiln_convo_wal_flush_seconds", "histogram", "Conversation WAL frame write + sync_data latency.");
    m.flush_seconds.render(o, "kiln_convo_wal_flush_seconds", "");
}

/// The `kiln_events_*` families, in the exposition.
fn render_events(o: &mut String) {
    let m = events();
    let help = |o: &mut String, name: &str, kind: &str, h: &str| {
        let _ = writeln!(o, "# HELP {name} {h}\n# TYPE {name} {kind}");
    };
    help(o, "kiln_events_relayed_total", "counter", "Outbox rows the relay published to kiln.events and let go.");
    let _ = writeln!(o, "kiln_events_relayed_total {}", m.relayed.get());
    help(o, "kiln_events_published_total", "counter", "Events published to the persisted topic kiln.events.");
    let _ = writeln!(o, "kiln_events_published_total {}", m.published.get());
    help(o, "kiln_events_unrecorded_total", "counter", "Events said that couldn't be recorded, so won't be delivered.");
    let _ = writeln!(o, "kiln_events_unrecorded_total {}", m.unrecorded.get());
    help(o, "kiln_events_unknown_kind_total", "counter", "Outbox rows of a kind this build doesn't know (a later build's, after a rollback): they make no event.");
    let _ = writeln!(o, "kiln_events_unknown_kind_total {}", m.unknown_kind.get());
    help(o, "kiln_events_outbox_pending", "gauge", "Outbox rows waiting to be relayed to kiln.events, as the relay last saw.");
    let _ = writeln!(o, "kiln_events_outbox_pending {}", m.outbox_pending.get());
    help(o, "kiln_events_deliveries_logged_total", "counter", "Deliveries the readers of kiln.events logged, by kind (webhook, notify).");
    m.logged.render(o, "kiln_events_deliveries_logged_total");
    help(o, "kiln_events_delivery_attempts_total", "counter", "Tries of deliveries made from kiln.events, by kind and result (sent, retry, failed, skipped).");
    m.attempts.render(o, "kiln_events_delivery_attempts_total");
    help(o, "kiln_events_missed_total", "counter", "Events a reader of kiln.events never took, the topic having let them go first, by the kind of its deliveries (webhook, notify).");
    m.missed.render(o, "kiln_events_missed_total");
    help(o, "kiln_events_delivery_wait_seconds", "histogram", "How long a delivery made from kiln.events waited from its logging to its sending, by kind.");
    m.delivery_wait.render(o, "kiln_events_delivery_wait_seconds");
    help(o, "kiln_events_deliveries_pending", "gauge", "Deliveries made from kiln.events waiting to be sent, by kind, as their senders last counted.");
    m.pending.render(o, "kiln_events_deliveries_pending");
}

/// The `kiln_blobs_*` families, in the exposition.
fn render_blobs(o: &mut String) {
    let m = blobs();
    let help = |o: &mut String, name: &str, kind: &str, h: &str| {
        let _ = writeln!(o, "# HELP {name} {h}\n# TYPE {name} {kind}");
    };
    help(o, "kiln_blobs_requests_total", "counter", "Requests to the store kiln keeps its bytes in, by store, operation and outcome (ok, refused, unavailable).");
    m.requests.render(o, "kiln_blobs_requests_total");
    help(o, "kiln_blobs_bytes_total", "counter", "Bytes written to and read from the store kiln keeps its bytes in.");
    m.bytes.render(o, "kiln_blobs_bytes_total");
    help(o, "kiln_blobs_collected_total", "counter", "Objects kiln let go that nothing refers to, by what kept them.");
    m.collected.render(o, "kiln_blobs_collected_total");
    help(o, "kiln_blobs_archives_given_up_total", "counter", "Closed conversations whose record couldn't be archived in the days held past the conversation store's keeping: given up, and let go by the store.");
    let _ = writeln!(o, "kiln_blobs_archives_given_up_total {}", m.archives_given_up.get());
    help(o, "kiln_blobs_request_seconds", "histogram", "How long requests to the store kiln keeps its bytes in took, by store and operation.");
    m.seconds.render(o, "kiln_blobs_request_seconds");
}

/// Repo sync's families, in the exposition.
fn render_sync(o: &mut String) {
    let m = sync();
    let help = |o: &mut String, name: &str, kind: &str, h: &str| {
        let _ = writeln!(o, "# HELP {name} {h}\n# TYPE {name} {kind}");
    };
    for (name, h, v) in [
        ("kiln_sync_steps_committed_total", "Steps a synced repo's log committed.", &m.steps_committed),
        ("kiln_sync_changes_total", "Changes committed steps made, by kind (added, changed, deleted).", &m.changes),
        ("kiln_sync_conflicts_total", "Committed changes that met another machine's: kept beside.", &m.conflicts),
        ("kiln_sync_dropped_total", "Steps and raft messages the server let go, by reason.", &m.dropped),
        ("kiln_sync_retries_total", "Steps, contents and transfers tried again.", &m.retries),
        ("kiln_sync_errors_total", "Sync errors, by kind (group, folder, look).", &m.errors),
        ("kiln_sync_blob_requests_total", "Contents sent (up) and fetched (down) at the server, by machine and result.", &m.blob_requests),
        ("kiln_sync_blob_bytes_total", "Bytes of contents sent (up) and fetched (down) at the server, by machine.", &m.blob_bytes),
        ("kiln_sync_proposed_total", "Steps this machine's copies proposed.", &m.proposed),
        ("kiln_sync_applied_total", "Committed steps this machine's copies took into their folders.", &m.applied),
        ("kiln_sync_folder_writes_total", "What taking committed steps did to each file here, by outcome.", &m.folder_writes),
        ("kiln_sync_transfers_total", "Contents moved with the server, by direction and result.", &m.transfers),
        ("kiln_sync_transfer_bytes_total", "Bytes of contents moved with the server, by direction.", &m.transfer_bytes),
        ("kiln_moves_total", "Agent sessions moving off this machine, by result.", &m.moves),
        ("kiln_move_carried_bytes_total", "What moving sessions carried besides synced files (git, ignored, worktree; home: what their harness keeps for them).", &m.move_carried_bytes),
        ("kiln_reach_copies_let_go_total", "Copies of other runners' trees this machine let go, by trigger (schedule, room, asked).", &m.reach_let_go),
        ("kiln_reach_copies_let_go_bytes_total", "Bytes of the copies of other runners' trees this machine let go, by trigger.", &m.reach_let_go_bytes),
    ] {
        help(o, name, "counter", h);
        v.render(o, name);
    }
    for (name, h, v) in [
        ("kiln_sync_copy_lag_steps", "Log entries a copy's folder hasn't taken yet.", &m.copy_lag_steps),
        ("kiln_sync_copy_unsent_steps", "A copy's own steps not in the log yet.", &m.copy_unsent_steps),
        ("kiln_sync_copy_waiting_blobs", "Contents a copy waits for.", &m.copy_waiting_blobs),
        ("kiln_sync_copy_state", "Each copy's state: 1 for the one it is in, 0 for the others.", &m.copy_state),
        ("kiln_sync_copy_heard_age_seconds", "Seconds since a copy last said how it is.", &m.copy_heard_age),
        ("kiln_sync_conflict_files", "Conflict copies a synced repo holds, not resolved yet.", &m.conflict_files),
        ("kiln_sync_skipped_files", "Files a copy's last look left out.", &m.skipped_files),
        ("kiln_reach_copies", "Copies of other runners' trees this machine holds, by the runner whose tree it is.", &m.reach_copies),
        ("kiln_reach_copies_bytes", "What the copies of other runners' trees take on this machine's disk, as last measured.", &m.reach_copies_bytes),
    ] {
        help(o, name, "gauge", h);
        v.render(o, name);
    }
    for (name, h, v) in [
        ("kiln_sync_commit_seconds", "From a step's arrival at the server to its commit.", &m.commit_seconds),
        ("kiln_sync_transfer_seconds", "How long moving contents with the server took, by direction.", &m.transfer_seconds),
        ("kiln_sync_apply_lag_seconds", "From a change's look on the machine that made it to its file here.", &m.apply_lag),
        ("kiln_sync_look_seconds", "How long a look at a copy's folder took.", &m.look_seconds),
    ] {
        help(o, name, "histogram", h);
        v.render(o, name);
    }
    help(o, "kiln_move_barrier_seconds", "histogram", "How long a session leaving waited for its folder's last changes to be in the log.");
    m.move_barrier.render(o, "kiln_move_barrier_seconds", "");
    help(o, "kiln_move_files_wait_seconds", "histogram", "How long a session arriving waited for its folder's last changes.");
    m.move_files_wait.render(o, "kiln_move_files_wait_seconds", "");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Goal 9: a frame let go below the channel ends a wait on drops at once (a side's Have said
    /// again, its count told: they were said every few seconds).
    #[test]
    fn g9_a_drop_ends_a_wait_on_drops() -> anyhow::Result<()> {
        let seen = net().dropped_so_far();
        net().dropped(u64::MAX, crate::proto::LANE_TERM, "shed", 1);
        anyhow::ensure!(net().dropped_so_far() > seen);
        crate::rt::block_on(async move {
            crate::rt::timeout(std::time::Duration::from_secs(10), net().dropped_since(seen)).await.map_err(|_| anyhow::anyhow!("a drop didn't end the wait"))?;
            Ok(())
        })
    }

    /// W05 (docs/reach.md §2): pressure is a stall file's 10-second figure of the line asked for,
    /// and none where the kernel doesn't say it or says no share; macOS's level is one of its three
    /// dispatch levels, or none.
    #[test]
    fn w05_pressure_is_psi_avg10_of_the_line_asked_for() {
        let cpu = "some avg10=2.45 avg60=11.43 avg300=8.52 total=44076217564\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n";
        assert_eq!((psi_avg10(cpu, "some"), psi_avg10(cpu, "full")), (Some(2.45), Some(0.0)));
        let io = "some avg10=62.54 avg60=46.90 avg300=34.08 total=242189566596\nfull avg10=42.80 avg60=25.37 avg300=18.41 total=171556488716\n";
        assert_eq!(psi_avg10(io, "full"), Some(42.8));
        assert_eq!(psi_avg10("some avg10=1.00 avg60=0.00 avg300=0.00 total=1\n", "full"), None, "a kernel without `full`");
        assert_eq!(psi_avg10("full avg10=nan avg60=0.00\n", "full"), None);
        assert_eq!(psi_avg10("full avg10=-1.00 avg60=0.00\n", "full"), None);
        assert_eq!(psi_avg10("", "some"), None);
        assert_eq!([1, 2, 4, 0, 3, 8].map(MemoryLevel::of_dispatch), [Some(MemoryLevel::Normal), Some(MemoryLevel::Warn), Some(MemoryLevel::Critical), None, None, None]);
    }

    /// W05: this machine says its pressure as its OS has it: with Linux's pressure stall
    /// information, its three figures, each a share; on macOS, its memory pressure level and no
    /// stall figures; on Windows, nothing.
    #[test]
    fn w05_this_machine_says_its_pressure() {
        let p = crate::host::pressure();
        if cfg!(target_os = "linux") && std::path::Path::new("/proc/pressure/io").exists() {
            for v in [p.cpu_some, p.mem_full, p.io_full] {
                assert!(v.is_some_and(|v| (0.0..=100.0).contains(&v)), "{p:?}");
            }
        }
        if cfg!(target_os = "macos") {
            assert!(p.memory.is_some() && p.cpu_some.is_none() && p.mem_full.is_none() && p.io_full.is_none(), "{p:?}");
        } else {
            assert_eq!(p.memory, None, "{p:?}");
        }
        if cfg!(windows) {
            assert_eq!(p, Pressure::default());
        }
    }

    #[test]
    fn a_runners_series_carry_its_machines_id_and_name() {
        set_machine("5f2a9c3e0b1d4e6f8a7c9b0d1e2f3a4b", "5f2a9c3e0b1d4e6f8a7c9b0d1e2f3a4b", "adas-macbook-pro-3.local");
        let up = GaugeVec::of_machines(&["runner"], 0);
        up.replace([(vec!["5f2a9c3e0b1d4e6f8a7c9b0d1e2f3a4b".to_owned()], 1), (vec!["box-never-seen".to_owned()], 0)]);
        let mut out = String::new();
        up.render(&mut out, "kiln_runner_up");
        assert!(out.contains(r#"kiln_runner_up{runner="5f2a9c3e0b1d4e6f8a7c9b0d1e2f3a4b",machine_id="5f2a9c3e0b1d4e6f8a7c9b0d1e2f3a4b",machine_name="adas-macbook-pro-3.local"} 1"#), "{out}");
        // One kiln knows no more of: its name, and no id.
        assert!(out.contains(r#"kiln_runner_up{runner="box-never-seen",machine_id="",machine_name="box-never-seen"} 0"#), "{out}");
        // A family whose runner isn't its first label.
        let lag = GaugeVec::of_machines(&["repo", "machine"], 1);
        lag.replace([(vec!["hyper-light/kiln".to_owned(), "5f2a9c3e0b1d4e6f8a7c9b0d1e2f3a4b".to_owned()], 3)]);
        let mut out = String::new();
        lag.render(&mut out, "kiln_sync_copy_lag_steps");
        assert!(out.contains(r#"{repo="hyper-light/kiln",machine="5f2a9c3e0b1d4e6f8a7c9b0d1e2f3a4b",machine_id="5f2a9c3e0b1d4e6f8a7c9b0d1e2f3a4b",machine_name="adas-macbook-pro-3.local"} 3"#), "{out}");
    }

    /// Goal 9, plan 01a1a87b2cec step 5: an observation adds to its own bucket alone, and the histogram reads and renders
    /// as when it added to every bucket at or past it: each bound's count of observations at or under it, on a bound and
    /// past the last (`+Inf` alone), NaN in none, the count and sum; every bucket list the crate keeps goes up, as
    /// finding the bucket by a binary search needs.
    #[test]
    fn g9_s5_an_observation_adds_to_its_bucket_and_reads_as_before() {
        let shard = crate::shard_health::DELAY_BUCKETS;
        for bounds in [DURATION_BUCKETS, QUEUE_BUCKETS, DELIVERY_BUCKETS, LATENCY_BUCKETS, STALL_BUCKETS, shard] {
            assert!(bounds.windows(2).all(|w| w.first() < w.get(1)), "{bounds:?} go up");
        }
        let h = Histogram::new(shard);
        let seen = [0.0, 0.000005, 0.00001, 0.00012, 0.000125, 0.0002, 0.0009, 0.001, 0.0035, 2.0, 59.9, 60.0, 75.0, f64::NAN, -1.0];
        for s in seen {
            h.observe(s);
        }
        let want: Vec<(f64, u64)> = shard.iter().map(|b| (*b, seen.iter().filter(|s| **s <= *b).count() as u64)).collect();
        assert_eq!(h.cumulative(), want);
        assert_eq!(h.count(), seen.len() as u64);
        let mut out = String::new();
        h.render(&mut out, "d", "s=\"0\"");
        for (b, n) in &want {
            assert!(out.lines().any(|l| l == format!("d_bucket{{s=\"0\",le=\"{b}\"}} {n}")), "{b}: {n} not in\n{out}");
        }
        assert!(out.lines().any(|l| l == format!("d_bucket{{s=\"0\",le=\"+Inf\"}} {}", seen.len())), "{out}");
    }

    /// Goal 9, plan 01a1a87b2cec step 5: a histogram each shard observes into a copy of its own reads and renders as one
    /// histogram of every observation would, wherever each was made (every shard, and a thread that's none's), each copy
    /// on cache lines of its own; and `n` observations at once read as `n` made one by one.
    #[test]
    fn g9_s5_a_histogram_each_shard_keeps_a_copy_of_reads_as_one() -> anyhow::Result<()> {
        let shard = crate::shard_health::DELAY_BUCKETS;
        let (spread, one) = (Arc::new(PerShard::new(shard)), Histogram::new(shard));
        let seen = [0.0, 0.000005, 0.00012, 0.0009, 0.001, 0.0035, 2.0, 75.0, f64::NAN];
        let shards = crate::rt::shard_count();
        anyhow::ensure!(shards > 0, "no shards");
        for i in 0..shards {
            let s = Arc::clone(&spread);
            let (tx, rx) = std::sync::mpsc::sync_channel::<()>(1);
            anyhow::ensure!(
                crate::rt::spawn_on(i, async move {
                    for v in seen {
                        s.observe(v);
                    }
                    s.observe_n(0.0002, 3);
                    let _ = tx.send(());
                }),
                "shard {i} refused"
            );
            rx.recv_timeout(std::time::Duration::from_secs(30)).map_err(|_| anyhow::anyhow!("shard {i} never ran it"))?;
            for v in seen {
                one.observe(v);
            }
            for _ in 0..3 {
                one.observe(0.0002);
            }
        }
        spread.observe(0.5);
        one.observe(0.5);
        anyhow::ensure!(spread.count() == one.count() && spread.sum_us() == one.sum_us() && spread.cumulative() == one.cumulative(), "read as one: {} {}", spread.count(), one.count());
        let (mut a, mut b) = (String::new(), String::new());
        spread.render(&mut a, "d", "s=\"0\"");
        one.render(&mut b, "d", "s=\"0\"");
        anyhow::ensure!(a == b, "rendered as one:\n{a}\nagainst\n{b}");
        anyhow::ensure!(std::mem::align_of::<Line>() >= 128 && std::mem::size_of::<Line>().is_multiple_of(128), "a copy on lines of its own");
        Ok(())
    }

    #[test]
    fn a_labelled_histogram_renders_each_series_whole() {
        let h = HistogramVec::new(&["repo"], LATENCY_BUCKETS);
        h.observe(&["a"], 0.0004);
        h.observe(&["a"], 0.003);
        h.observe(&["b\"q"], 90.0);
        let mut out = String::new();
        h.render(&mut out, "x_seconds");
        assert!(out.contains("x_seconds_bucket{repo=\"a\",le=\"0.001\"} 1"), "{out}");
        assert!(out.contains("x_seconds_bucket{repo=\"a\",le=\"0.005\"} 2"), "{out}");
        assert!(out.contains("x_seconds_bucket{repo=\"a\",le=\"+Inf\"} 2"), "{out}");
        // Microseconds add up where milliseconds would round to nothing.
        assert!(out.contains("x_seconds_sum{repo=\"a\"} 0.0034"), "{out}");
        assert!(out.contains("x_seconds_count{repo=\"a\"} 2"), "{out}");
        assert!(out.contains("x_seconds_bucket{repo=\"b\\\"q\",le=\"60\"} 0"), "escaped, and over the top bucket but one: {out}");
        assert!(out.contains("x_seconds_bucket{repo=\"b\\\"q\",le=\"150\"} 1"), "{out}");
    }

    /// Goal 11, plan 01a1a87b2e56 step 3: the most one topic has asked the bus to keep is a gauge that a
    /// larger figure raises and a smaller one leaves, on `/metrics` with the bus's families.
    #[test]
    fn g11_s3_the_bus_topic_bytes_peak_only_rises_and_renders() {
        let peak = Gauge::default();
        peak.raise(5_000);
        peak.raise(300);
        assert_eq!(peak.get(), 5_000);
        let mut o = String::new();
        render_bus(&mut o);
        assert!(o.contains("# TYPE kiln_bus_topic_bytes_peak gauge\nkiln_bus_topic_bytes_peak "), "{o}");
    }

    /// Goal 11, plan 01a1a87b2e56 step 3: the bus's row of the memory by owner gives the bound that binds
    /// (what its topics can hold, set as the bus is observed), not its limit. Before the bus is observed it
    /// says no bound. Once observed, a bus holding no topic is bound at 0. Its own gauges, not the process's,
    /// which other tests' scrapes set.
    #[test]
    fn g11_s3_the_bus_memory_row_gives_the_bound_that_binds() {
        let g = BusGauges::default();
        g.memory_bytes.set(700);
        assert_eq!(bus_memory(&g), (700, None), "not observed yet");
        g.memory_limit_bytes.set(179_306_496);
        assert_eq!(bus_memory(&g), (700, Some(0)), "observed with nothing to hold");
        g.memory_bound_bytes.set(6_535_168);
        assert_eq!(bus_memory(&g), (700, Some(6_535_168)), "a topic's most, under the limit");
    }

    /// CP-T3.2: the sends families render before anything was sent, as the sync families do.
    #[test]
    fn sends_families_render_even_before_anything_happened() {
        let text = render();
        for name in ["kiln_sends_accepted_total", "kiln_sends_repeated_total", "kiln_sends_refused_total", "kiln_sends_unanswered_total", "kiln_sends_unchecked_total", "kiln_sends_take_seconds"] {
            assert!(text.contains(&format!("# TYPE {name} ")), "{name}");
        }
        assert!(text.contains("kiln_sends_take_seconds_bucket{le=\"0.0001\"} "), "its finest bucket");
        assert!(text.contains("kiln_sends_take_seconds_bucket{le=\"0.003\"} "), "close near the sync floor");
    }

    #[test]
    fn sync_families_render_even_before_anything_happened() {
        let text = render();
        for name in ["kiln_sync_steps_committed_total", "kiln_sync_copy_state", "kiln_sync_transfer_seconds", "kiln_move_barrier_seconds", "kiln_moves_total"] {
            assert!(text.contains(&format!("# TYPE {name} ")), "{name}");
        }
        assert!(text.contains("kiln_move_barrier_seconds_bucket{le=\"600\"} "), "an unlabelled histogram's buckets");
    }

    /// W24-R28's metrics: lookups by layer and outcome, and the seconds reuse saved.
    #[test]
    fn w24_r28_work_families() {
        let m = global();
        m.work_lookups.inc(&["leg", "hit"]);
        m.work_saved_seconds.add(0);
        let text = render();
        for (name, kind) in [("kiln_work_lookups_total", "counter"), ("kiln_work_saved_seconds_total", "counter")] {
            assert!(text.contains(&format!("# TYPE {name} {kind}\n")), "{name}");
        }
        assert!(text.contains("kiln_work_lookups_total{layer=\"leg\",outcome=\"hit\"} "), "{text}");
        assert!(text.contains("\nkiln_work_saved_seconds_total "), "{text}");
    }

    /// What the wires couldn't read (`crate::wire::unread`): every wire and code's series there before
    /// any refusal, far under a family's budget of series.
    #[test]
    fn the_refused_counter_renders_every_series_before_any_refusal() {
        let text = render();
        assert!(text.contains("# TYPE kiln_wire_refused_total counter\n"), "{text}");
        let series = text.lines().filter(|l| l.starts_with("kiln_wire_refused_total{")).count();
        assert_eq!(series, crate::wire::WIRES.len() * crate::wire::unread::Code::ALL.len());
        assert!(series <= 200, "{series} series: past the budget for one family");
        for w in crate::wire::WIRES {
            for c in crate::wire::unread::Code::ALL {
                let line = format!("kiln_wire_refused_total{{wire=\"{}\",code=\"{}\"}} ", w.name(), c.name());
                assert!(text.contains(&line), "{line}");
            }
        }
    }

    #[test]
    fn k4_hardening_telemetry_renders_and_parses_cleanly() -> anyhow::Result<()> {
        let text = render();
        let expected = [
            ("kiln_net_outbound_shed_frames_total", "counter"),
            ("kiln_net_fail_slow_suspect_peers", "gauge"),
            ("kiln_net_fail_slow_drain_peers", "gauge"),
            ("kiln_net_fail_slow_transitions_total", "counter"),
            ("kiln_net_path_degraded_peers", "gauge"),
            ("kiln_net_path_degrading_events_total", "counter"),
            ("kiln_net_path_progressing_events_total", "counter"),
            ("kiln_p2p_outbound_shed_frames_total", "counter"),
            ("kiln_p2p_fail_slow_suspect_peers", "gauge"),
            ("kiln_p2p_fail_slow_drain_peers", "gauge"),
            ("kiln_p2p_fail_slow_transitions_total", "counter"),
            ("kiln_p2p_path_degrading_events_total", "counter"),
            ("kiln_p2p_path_progressing_events_total", "counter"),
            ("kiln_p2p_disk_slow_events_total", "counter"),
            ("kiln_p2p_dial_breaker_trips_total", "counter"),
            ("kiln_http_client_retry_budget_refused_total", "counter"),
            ("kiln_http_client_circuit_breaker_refused_total", "counter"),
            ("kiln_http_client_circuit_breaker_trips_total", "counter"),
        ];
        for (name, kind) in expected {
            anyhow::ensure!(
                text.contains(&format!("# HELP {name} ")),
                "missing # HELP for {name}"
            );
            anyhow::ensure!(
                text.contains(&format!("# TYPE {name} {kind}\n")),
                "missing # TYPE {kind} for {name}"
            );
            anyhow::ensure!(
                text.lines().any(|l| {
                    l.strip_prefix(&format!("{name} "))
                        .is_some_and(|v| v.parse::<u64>().is_ok())
                }),
                "missing numeric sample line for {name}"
            );
        }
        let scraped = kiln_obs::prom::parse(&text, 1_000, &[("host", "k4-test")]);
        for (name, _) in expected {
            anyhow::ensure!(
                scraped.series.iter().any(|(k, _)| {
                    kiln_obs::batch::parse_key(&k.key).is_ok_and(|p| p.metric == name)
                }),
                "kiln_obs::prom::parse did not parse series for {name}"
            );
        }
        Ok(())
    }

    #[test]
    fn convo_wal_rotations_series_render_before_any_rotation() {
        let text = render();
        assert!(text.contains("# TYPE kiln_convo_wal_rotations_total counter\n"), "{text}");
        assert!(text.contains("kiln_convo_wal_rotations_total{reason=\"size\"} "), "{text}");
        assert!(text.contains("kiln_convo_wal_rotations_total{reason=\"age\"} "), "{text}");
    }

    /// CP-M2's counters (docs/agents.md, "Metrics"): every series is there before anything is
    /// counted, at 0, under the help and type the table gives, and in the server's exposition.
    #[test]
    fn the_agents_families_render_every_series_from_the_start() {
        let mut out = String::new();
        render_agents(&AgentMetrics::default(), &mut out);
        for f in &AGENTS {
            assert!(out.contains(&format!("# HELP {} {}\n# TYPE {} {}\n", f.name, f.help, f.name, f.kind)), "{}: {out}", f.name);
            match f.label {
                Some((key, values)) => {
                    for v in values {
                        assert!(out.contains(&format!("{}{{{key}=\"{v}\"}} 0\n", f.name)), "{} {v}: {out}", f.name);
                    }
                }
                None => assert!(out.contains(&format!("\n{} 0\n", f.name)), "{}: {out}", f.name),
            }
        }
        let text = render();
        for f in &AGENTS {
            assert!(text.contains(&format!("# TYPE {} {}\n", f.name, f.kind)), "{}", f.name);
        }
    }

    /// A row of the metrics reference: metric, type, its label and that label's values, and what
    /// it counts.
    type Said = (String, String, Option<(String, Vec<String>)>, String);

    fn said_of(f: &Family) -> Said {
        let label = f.label.map(|(k, vs)| (k.to_owned(), vs.iter().map(|v| (*v).to_owned()).collect()));
        (f.name.to_owned(), f.kind.to_owned(), label, f.help.to_owned())
    }

    /// The rows of a doc's "## Metrics" table, in order: `| `name` | type | `label`: `a`, `b` | counts |`.
    fn metrics_said(doc: &str) -> Option<Vec<Said>> {
        let section = doc.split("\n## ").find(|s| s.starts_with("Metrics\n"))?;
        let rows = section.lines().filter(|l| l.starts_with("| `")).map(|l| {
            let cells: Vec<&str> = l.trim_matches('|').split('|').map(str::trim).collect();
            let [name, kind, labels, counts] = cells.as_slice() else { return (l.to_owned(), String::new(), None, String::new()) };
            let ticked: Vec<String> = labels.split('`').skip(1).step_by(2).map(str::to_owned).collect();
            let label = ticked.split_first().map(|(k, vs)| (k.clone(), vs.to_vec()));
            (name.trim_matches('`').to_owned(), (*kind).to_owned(), label, (*counts).to_owned())
        });
        Some(rows.collect())
    }

    /// The metrics reference (docs/agents.md, "Metrics") is the code's (CP-M2, doc-truth): each
    /// row's metric, type, label and values, and what it counts, in [`AGENTS`]'s order, word for
    /// word.
    #[test]
    fn docs_agents_md_lists_the_agents_metrics_as_the_code_has_them() -> Result<(), String> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/agents.md");
        let doc = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let said = metrics_said(&doc).ok_or("docs/agents.md has no \"## Metrics\" section")?;
        let code: Vec<Said> = AGENTS.iter().map(said_of).collect();
        if said == code { Ok(()) } else { Err(format!("docs/agents.md says\n{said:#?}\nthe code has\n{code:#?}")) }
    }

    /// The check itself: a label value, or a row, the code doesn't have shows; other sections'
    /// tables don't count.
    #[test]
    fn a_row_the_code_doesn_t_have_is_caught() {
        let doc = "# x\n\n## Metrics\n\n| Metric | Type | Labels | Counts |\n| --- | --- | --- | --- |\n| `a_total` | counter | `kind`: `x`, `y` | Xs. |\n| `b_total` | counter | | Bs. |\n\n## Next\n\n| `c_total` | counter | | not this section's |\n";
        let said = metrics_said(doc).unwrap_or_default();
        let a = Family { name: "a_total", kind: "counter", label: Some(("kind", &["x", "y"])), help: "Xs." };
        let b = Family { name: "b_total", kind: "counter", label: None, help: "Bs." };
        assert_eq!(said, vec![said_of(&a), said_of(&b)]);
        let fewer = Family { label: Some(("kind", &["x"])), ..a };
        assert_ne!(said, vec![said_of(&fewer), said_of(&b)], "a label value the code doesn't have");
        assert_ne!(said, vec![said_of(&b)], "a row the code doesn't have");
    }
}

/// Live per-agent host samples, reported by agents and rendered with an `agent` label.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct HostSample {
    pub ts_ms: i64,
    pub cpu_pct: f32,
    pub cpus: u32,
    // The machine's 1-minute load on the `cpus` this process may use (`HostSample::load_on`).
    pub load1: f32,
    pub mem_total: u64,
    pub mem_used: u64,
    pub disk_total: u64,
    pub disk_used: u64,
    pub net_rx: u64,
    pub net_tx: u64,
    pub procs: u32,
}

/// A machine's pressure as its OS says it (docs/reach.md §2): Linux's pressure stall
/// information, each figure the share of the last 10 seconds (`avg10`) in percent, and macOS's
/// memory pressure level. What its OS doesn't say is `None`; Windows says none of it. A runner's
/// admission reads its pressure over its own interval through [`crate::sense`] instead.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Pressure {
    /// The share of time some runnable task waited for a CPU (`/proc/pressure/cpu`'s `some`): time
    /// lost to delay, not to a stall, which placement says but doesn't add (its busy share counts
    /// the CPUs in use).
    pub cpu_some: Option<f64>,
    /// The share of time all its non-idle tasks were stalled on memory at once
    /// (`/proc/pressure/memory`'s `full`): nothing advanced, and the CPU went idle.
    pub mem_full: Option<f64>,
    /// The share of time all its non-idle tasks were stalled on I/O at once (`/proc/pressure/io`'s
    /// `full`).
    pub io_full: Option<f64>,
    /// macOS's memory pressure level (`kern.memorystatus_vm_pressure_level`).
    pub memory: Option<MemoryLevel>,
}

/// macOS's memory pressure, as its kernel's dispatch levels say it (XNU's
/// `doc/vm/memorystatus_notify.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryLevel {
    /// "Device is operating normally."
    Normal,
    /// "Device is beginning to experience memory pressure": it compresses, and its memory is
    /// still available.
    Warn,
    /// "Device is in a critical memory state": even compressed, its working set no longer fits,
    /// and it swaps.
    Critical,
}

impl MemoryLevel {
    /// Its name as facts say it (`normal`, `warn`, `critical`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Warn => "warn",
            Self::Critical => "critical",
        }
    }

    /// The level `kern.memorystatus_vm_pressure_level` reads as: `NOTE_MEMORYSTATUS_PRESSURE_NORMAL`
    /// (1), `_WARN` (2, XNU's warning and urgent alike) or `_CRITICAL` (4); none for any other.
    pub fn of_dispatch(level: u32) -> Option<Self> {
        match level {
            1 => Some(Self::Normal),
            2 => Some(Self::Warn),
            4 => Some(Self::Critical),
            _ => None,
        }
    }
}

/// The `avg10` of line `kind` (`some` or `full`) of a pressure stall file (`some avg10=0.00
/// avg60=0.00 avg300=0.00 total=0`, then the same for `full`), in percent: none where that line
/// isn't there (a kernel without it) or its figure is no share.
pub fn psi_avg10(text: &str, kind: &str) -> Option<f64> {
    let line = text.lines().find(|l| l.split_whitespace().next() == Some(kind))?;
    line.split_whitespace().find_map(|w| w.strip_prefix("avg10=")).and_then(|v| v.parse::<f64>().ok()).filter(|v| v.is_finite() && *v >= 0.0)
}

impl HostSample {
    /// The machine's 1-minute load as the `cpus` a process may use carry it (W05-R03): `load1`, the machine's (each of its
    /// tasks running or waiting), spread over all `host` of its CPUs, the share on those `cpus`. A sample's load is this, so
    /// judged against its `cpus` it's the machine's against its cores, wherever it's judged (a runner's room and being
    /// overloaded, the engine's headroom, the UI). The machine's whole load against a confined runner's few CPUs (an
    /// affinity, a cgroup's quota) read it overloaded, with no room, on a machine with both.
    pub fn load_on(load1: f32, cpus: u32, host: u32) -> f32 {
        if cpus == 0 || host <= cpus {
            return load1;
        }
        #[allow(clippy::cast_precision_loss)]
        let share = cpus as f32 / host as f32;
        load1 * share
    }
}

pub static AGENT_SAMPLES: OnceLock<Rcu<BTreeMap<String, HostSample>>> = OnceLock::new();

pub fn agent_samples() -> &'static Rcu<BTreeMap<String, HostSample>> {
    AGENT_SAMPLES.get_or_init(Rcu::default)
}

/// The conversation stores' metrics (`crate::convo::board`): name, type and help of each, in the
/// order [`set_convo`] measures them.
const CONVO: [(&str, &str, &str); 13] = [
    ("kiln_convo_store_up", "gauge", "Conversation stores linked to the server (1) or not (0)."),
    ("kiln_convo_store_bytes", "gauge", "Each conversation store's file size."),
    ("kiln_convo_store_free_bytes", "gauge", "The part of each store's file free for what comes next."),
    ("kiln_convo_store_wal_bytes", "gauge", "Each store's log (WAL) size."),
    ("kiln_convo_store_rev", "gauge", "Each store's last write number: how many writes it has had."),
    ("kiln_convo_store_sessions", "gauge", "Sessions each store holds."),
    ("kiln_convo_store_behind_rows", "gauge", "Rows a store's feed hasn't delivered yet (a runner's to the server, the server's to a mirror)."),
    ("kiln_convo_store_commits_total", "counter", "Commits of each store's writer, since its kiln started."),
    ("kiln_convo_store_busy_milliseconds_total", "counter", "Time each store's writer was busy, since its kiln started."),
    ("kiln_convo_store_dropped_total", "counter", "Updates each store dropped while its writer couldn't keep up."),
    ("kiln_convo_store_read_timeouts_total", "counter", "Reads of each store that got no answer in time."),
    ("kiln_convo_feed_batches_total", "counter", "Feed batches: taken by the server, from a runner's store; sent to a mirror."),
    ("kiln_convo_feed_bytes_total", "counter", "Feed bytes on the wire, as for kiln_convo_feed_batches_total."),
];

/// Each store's labels (`store`, `role`, `machine`) and its [`CONVO`] values (None: not known).
type ConvoRow = ([String; 3], [Option<i64>; 13]);
static CONVO_ROWS: OnceLock<Rcu<Vec<ConvoRow>>> = OnceLock::new();

fn convo_rows() -> &'static Rcu<Vec<ConvoRow>> {
    CONVO_ROWS.get_or_init(Rcu::default)
}

/// The conversation stores as the board just sampled them.
pub fn set_convo(status: &crate::convo::board::Status) {
    let n = |v: u64| Some(i64::try_from(v).unwrap_or(i64::MAX));
    let rows = status
        .stores
        .iter()
        .filter(|s| s.id.is_some())
        .map(|s| {
            let r = s.report.as_ref();
            let behind = s.feed.as_ref().and_then(|f| f.behind).or(s.mirror.as_ref().and_then(|m| m.behind));
            let (batches, bytes) = match (&s.feed, &s.mirror) {
                (Some(f), _) => (f.intake.as_ref().map(|i| i.batches), f.intake.as_ref().map(|i| i.bytes)),
                (None, Some(m)) => (Some(m.ship.batches), Some(m.ship.bytes)),
                // The server's: what it took from every feed.
                (None, None) => {
                    let feeds = status.stores.iter().filter_map(|x| x.feed.as_ref()?.intake.as_ref());
                    let (b, w) = feeds.fold((0, 0), |(b, w), i| (b + i.batches, w + i.bytes));
                    (Some(b), Some(w))
                }
            };
            (
                [s.key.clone(), s.role.to_owned(), s.machine.clone()],
                [
                    Some(i64::from(s.connected)),
                    r.and_then(|r| n(r.file.bytes)),
                    r.and_then(|r| n(r.file.free)),
                    r.and_then(|r| n(r.file.wal)),
                    r.and_then(|r| n(r.file.top)),
                    r.and_then(|r| r.file.sessions).and_then(n),
                    behind.and_then(n),
                    r.and_then(|r| n(r.commits)),
                    r.and_then(|r| n(r.busy_ms)),
                    r.and_then(|r| n(r.dropped)),
                    r.and_then(|r| n(r.timeouts)),
                    batches.and_then(n),
                    bytes.and_then(n),
                ],
            )
        })
        .collect();
    convo_rows().set(rows);
}

pub fn render() -> String {
    let m = global();
    let mut o = String::with_capacity(8192);
    let help = |o: &mut String, name: &str, kind: &str, h: &str| {
        let _ = writeln!(o, "# HELP {name} {h}\n# TYPE {name} {kind}");
    };
    macro_rules! scalar {
        ($name:literal, $kind:literal, $help:literal, $v:expr) => {{
            help(&mut o, $name, $kind, $help);
            let _ = writeln!(o, "{} {}", $name, $v);
        }};
    }
    scalar!("kiln_runs_started_total", "counter", "Pipeline runs created.", m.runs_started.get());
    scalar!("kiln_jobs_queued", "gauge", "Jobs waiting for an agent.", m.jobs_queued.get());
    scalar!("kiln_jobs_running", "gauge", "Jobs currently executing.", m.jobs_running.get());
    scalar!("kiln_agents_connected", "gauge", "Agents with a live session.", m.agents_connected.get());
    scalar!("kiln_agent_slots_total", "gauge", "Job slots offered by agents.", m.agent_slots_total.get());
    scalar!("kiln_agent_slots_busy", "gauge", "Job slots in use.", m.agent_slots_busy.get());
    scalar!("kiln_log_bytes_total", "counter", "Bytes of job log ingested.", m.log_bytes.get());
    scalar!("kiln_github_rate_remaining", "gauge", "GitHub API requests remaining.", m.gitops_rate_remaining.get());
    scalar!("kiln_github_rate_limit", "gauge", "GitHub API request quota per window.", m.gitops_rate_limit.get());
    scalar!("kiln_terminal_sessions", "gauge", "Open PTY sessions.", m.terminal_sessions.get());
    scalar!("kiln_ws_clients", "gauge", "Connected UI websocket clients.", m.ws_clients.get());
    scalar!("kiln_supervisor_restarts_total", "counter", "Supervised subsystem restarts.", m.supervisor_restarts.get());
    scalar!("kiln_panics_caught_total", "counter", "Panics contained at task boundaries.", m.panics_caught.get());
    // Goal 9, plan 01a1a87b2cec step 3: kiln's own log lines let go at their queue's bound (`crate::log_lines`).
    scalar!("kiln_log_lines_dropped_total", "counter", "kiln's own log lines let go at their writer's queue's bound, each said in the log as the writer next writes.", crate::log_lines::dropped_total());
    scalar!("kiln_quic_streams_total", "counter", "QUIC streams accepted.", m.quic_streams.get());

    help(&mut o, "kiln_jobs_finished_total", "counter", "Finished jobs.");
    m.jobs_finished.render(&mut o, "kiln_jobs_finished_total");
    help(&mut o, "kiln_steps_finished_total", "counter", "Finished steps.");
    m.steps_finished.render(&mut o, "kiln_steps_finished_total");
    help(&mut o, "kiln_gitops_polls_total", "counter", "Repository polls by result.");
    m.gitops_polls.render(&mut o, "kiln_gitops_polls_total");
    help(&mut o, "kiln_k8s_pods_total", "counter", "Agent pods launched.");
    m.k8s_pods_launched.render(&mut o, "kiln_k8s_pods_total");
    help(&mut o, "kiln_runner_up", "gauge", "Runners connected (1) or not (0).");
    m.runner_up.render(&mut o, "kiln_runner_up");
    help(&mut o, "kiln_runner_behind", "gauge", "Runners behind the newest kiln (1) or not (0).");
    m.runner_behind.render(&mut o, "kiln_runner_behind");
    help(&mut o, "kiln_runner_update_policy", "gauge", "Each runner's update policy: auto, notify or off (1).");
    m.runner_update_policy.render(&mut o, "kiln_runner_update_policy");
    help(&mut o, "kiln_runner_version_info", "gauge", "The kiln each runner runs: its commit, else its build (1).");
    m.runner_version_info.render(&mut o, "kiln_runner_version_info");
    help(&mut o, "kiln_ci_cache_total", "counter", "CI cache lookups (hit, miss) and saves.");
    m.ci_cache.render(&mut o, "kiln_ci_cache_total");
    help(&mut o, "kiln_ci_attempts_total", "counter", "CI leg attempts by conclusion and failure class.");
    m.ci_attempts.render(&mut o, "kiln_ci_attempts_total");
    help(&mut o, "kiln_ci_refused_writes_total", "counter", "Runners' writes refused for naming a grant that isn't their leg's live one, by what they were.");
    m.ci_refused_writes.render(&mut o, "kiln_ci_refused_writes_total");
    help(&mut o, "kiln_ci_wait_seconds_total", "counter", "Seconds CI legs waited, by wait reason.");
    m.ci_wait_seconds.render(&mut o, "kiln_ci_wait_seconds_total");
    scalar!("kiln_ci_rollup_lag_seconds", "gauge", "How far behind the CI insights rollups are.", m.ci_rollup_lag.get());
    help(&mut o, "kiln_work_lookups_total", "counter", "Lookups of recorded work (W24), by layer (leg, ...) and outcome (hit, miss, error).");
    m.work_lookups.render(&mut o, "kiln_work_lookups_total");
    help(&mut o, "kiln_work_classes_total", "counter", "The work ledger's equivalence classes (W24-R30), by layer and event (merge, split, hit).");
    m.work_classes.render(&mut o, "kiln_work_classes_total");
    scalar!("kiln_work_saved_seconds_total", "counter", "Seconds of work saved: what the results reuse took over had run.", m.work_saved_seconds.get());
    help(&mut o, "kiln_work_reaped_bytes_total", "counter", "Bytes the reaper freed (W24-R31), by store (warm, projects, ...) and reason (max_age, target, floor, pressure).");
    m.work_reaped_bytes.render(&mut o, "kiln_work_reaped_bytes_total");
    help(&mut o, "kiln_job_duration_seconds", "histogram", "Job wall time.");
    m.job_duration.render(&mut o, "kiln_job_duration_seconds", "");
    help(&mut o, "kiln_queue_wait_seconds", "histogram", "Time from queued to started.");
    m.queue_wait.render(&mut o, "kiln_queue_wait_seconds", "");
    render_sync(&mut o);
    render_sends(&mut o);
    render_records(&mut o);
    render_agents(agents(), &mut o);
    render_blobs(&mut o);
    render_bus(&mut o);
    render_convo_raft(&mut o);
    render_convo_wal(&mut o);
    render_events(&mut o);
    render_net(&mut o);
    render_hardening(&mut o);
    render_wire(&mut o);
    render_tls(&mut o);
    crate::live::render(&mut o);
    crate::shard_health::render(&mut o);
    crate::nudge::render(&mut o);
    crate::route_latency::render(&mut o);
    crate::overload::render(&mut o);
    crate::pool_health::render(&mut o);
    // What the server's memory holds, by owner (goal 11, plan 01a1a87b2e56 step 3): the bus keeps its own
    // count, and the most it can hold with what it holds, never past [bus] memory.
    let bus = bus_memory(bus_gauges());
    let segments = u64::try_from(crate::harness::copies::SEGMENT_BYTES.load(std::sync::atomic::Ordering::Relaxed)).unwrap_or(0);
    // kiln-search's open indexes, every one in the process (goal 11, plan 01a1a87b2e56 step 3).
    let search = kiln_search::memory();
    let search = (u64::try_from(search.0).unwrap_or(u64::MAX), u64::try_from(search.1).ok().filter(|b| *b > 0));
    // session_segments: what a copy keeps packed in memory once its spills land, for each copy there is: its
    // newest page's sealed chunks at the largest segment packed so far (`crate::harness::copies::segments_bound`;
    // goal 11, plan 01a1a87b2e56 step 3, learned: goal 11 audit A4).
    let segments_bound = Some(crate::harness::copies::segments_bound()).filter(|b| *b > 0);
    crate::memory::render(&mut o, &[("bus", bus.0, bus.1), ("session_segments", segments, segments_bound), ("search_indexes", search.0, search.1)]);
    // What the copies keep on disk rather than in memory (goal 11, plan 01a1a87b2e56 step 5).
    crate::harness::spill::render(&mut o);

    let samples = agent_samples().load();
    if !samples.is_empty() {
        for (name, kind, h) in [
            ("kiln_agent_cpu_percent", "gauge", "Agent host CPU utilisation."),
            ("kiln_agent_load1", "gauge", "Agent host 1m load, on the CPUs the agent may use."),
            ("kiln_agent_memory_used_bytes", "gauge", "Agent host memory in use."),
            ("kiln_agent_memory_total_bytes", "gauge", "Agent host memory."),
            ("kiln_agent_disk_used_bytes", "gauge", "Agent work volume used."),
            ("kiln_agent_disk_total_bytes", "gauge", "Agent work volume size."),
            ("kiln_agent_net_rx_bytes_total", "counter", "Agent host bytes received."),
            ("kiln_agent_net_tx_bytes_total", "counter", "Agent host bytes sent."),
        ] {
            help(&mut o, name, kind, h);
            for (agent, s) in samples.iter() {
                let v: f64 = match name {
                    "kiln_agent_cpu_percent" => f64::from(s.cpu_pct),
                    "kiln_agent_load1" => f64::from(s.load1),
                    #[allow(clippy::cast_precision_loss)]
                    "kiln_agent_memory_used_bytes" => s.mem_used as f64,
                    #[allow(clippy::cast_precision_loss)]
                    "kiln_agent_memory_total_bytes" => s.mem_total as f64,
                    #[allow(clippy::cast_precision_loss)]
                    "kiln_agent_disk_used_bytes" => s.disk_used as f64,
                    #[allow(clippy::cast_precision_loss)]
                    "kiln_agent_disk_total_bytes" => s.disk_total as f64,
                    #[allow(clippy::cast_precision_loss)]
                    "kiln_agent_net_rx_bytes_total" => s.net_rx as f64,
                    #[allow(clippy::cast_precision_loss)]
                    _ => s.net_tx as f64,
                };
                let _ = writeln!(o, "{name}{{agent=\"{}\"{}}} {v}", escape(agent), machine_labels(agent));
            }
        }
    }
    let convo = convo_rows().load();
    if !convo.is_empty() {
        for (i, (name, kind, h)) in CONVO.iter().enumerate() {
            help(&mut o, name, kind, h);
            for (l, values) in convo.iter() {
                if let Some(v) = values.get(i).copied().flatten() {
                    let _ = writeln!(o, "{name}{{{}}} {v}", labels_with_machine(&["store", "role", "machine"], l, Some(2)));
                }
            }
        }
    }
    drop(convo);
    let p = crate::host::process_self();
    scalar!("process_resident_memory_bytes", "gauge", "Server RSS.", p.rss_bytes);
    scalar!("process_cpu_seconds_total", "counter", "Server CPU time.", p.cpu_seconds);
    scalar!("process_open_fds", "gauge", "Open file descriptors.", p.open_fds);
    o
}
