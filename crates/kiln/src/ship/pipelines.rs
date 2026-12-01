//! Ship's Pipelines (docs/ci.md W29-R01 to R03): every workflow, reusable workflow and action at
//! each repository's default-branch head, as Ship's rows by repository, what needs someone first.
//! Where each row stands is `kiln_ci::pipelines`'s to say: this gathers what it decides from (the
//! head's files, their runs on that branch, the runners, the tags), and `kiln_ci::pipelines`
//! shapes the JSON too.
//!
//! The rows are held in memory, as Ship's commits are. A repository's are gathered again once a run
//! or a job of it is heard on the events socket, or a push to it ([`heard`]), and at most
//! [`KEEP_FOR`] after they were. When a repository's rows change, a `pipelines` event names it, so
//! pages ask again.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use http::StatusCode;
use kiln_ci::pipelines::{self as core, Active, Facts, Kind, Outcome, Row};
use kiln_ci::wf;
use serde_json::Value;

use super::Fail;
use crate::http::server::{self as srv, Response};
use crate::hub::Hub;
use crate::store::Repo;

/// The longest a repository's rows are kept with nothing of it heard.
const KEEP_FOR: Duration = Duration::from_secs(30);
/// How many of a branch's newest runs are read to find each workflow's newest.
const RUNS_LOOK: i64 = 500;
/// How many of the head's newest commits are read to say who changed each file last.
const LOG_LOOK: &str = "400";
/// How long after something is heard its repository is gathered again, so a burst gathers once.
const SETTLE: Duration = Duration::from_millis(500);

/// A repository's rows as last gathered, at its default branch's head.
#[derive(Debug, Clone)]
struct Held {
    view: core::Repo,
    at: Instant,
    /// What its rows show, hashed: a gather that changes it sends `pipelines`.
    digest: u64,
}

/// What every repository's rows are gathered against: the server's routing rules, live connected
/// non-draining eligible runners and compiled pools (W05-R20), Kubernetes availability, and
/// whether an eligible runner has each microVM executor.
struct Env {
    rules: Vec<kiln_ci::sched::routing::Rule>,
    views: Vec<kiln_ci::sched::routing::RunnerView>,
    pools: Vec<kiln_ci::sched::pools::Pool>,
    k8s_enabled: bool,
    default_runs_on: Vec<String>,
    firecracker: bool,
    shards: bool,
}

impl Env {
    async fn read(hub: &Hub) -> Env {
        let live: Vec<Arc<crate::hub::AgentLive>> = {
            let pod_executors = hub.pod_executors.load();
            hub.agents
                .load()
                .values()
                .filter(|a| a.connected && !a.draining && !a.ephemeral && !a.outpost && a.slots > 0 && !pod_executors.contains_key(&a.name))
                .cloned()
                .collect()
        };
        let has = |e: &str| live.iter().any(|a| a.facts.as_deref().is_some_and(|f| kiln_ci::sched::routing::has_executor(f, e)));
        let (firecracker, shards) = (has("firecracker"), has("shards"));
        let views = live.iter().map(|a| crate::ci::dispatch::runner_view(hub, a)).collect();
        let (pools, _) = crate::ci::pools::sources(hub).await;
        let k8s_enabled = hub.k8s.get().and_then(Option::as_ref).is_some();
        Env {
            rules: crate::ci::routing::sources(hub).await.effective(),
            views,
            pools,
            k8s_enabled,
            default_runs_on: vec!["k8s".to_owned()],
            firecracker,
            shards,
        }
    }
}

/// Copies swapped in whole (goal 5, plan 01a1a59c2aae): every Pipelines request reads them, and every run's and
/// job's frame marks its repository.
#[derive(Default)]
struct Model {
    held: crate::rcu::Rcu<BTreeMap<String, Arc<Held>>>,
    /// Repositories something was heard of since they were gathered.
    dirty: crate::rcu::Rcu<HashSet<String>>,
    /// Every repository's rows are to be gathered again (frames went unheard).
    all: AtomicBool,
    listening: AtomicBool,
    settling: AtomicBool,
    hub: OnceLock<std::sync::Weak<Hub>>,
}

static MODEL: OnceLock<Arc<Model>> = OnceLock::new();

fn model() -> Arc<Model> {
    Arc::clone(MODEL.get_or_init(|| Arc::new(Model::default())))
}

/// `repo`'s refs moved (a push to a repository kiln hosts): its rows are gathered again.
pub(crate) fn heard(repo: &str) {
    if let Some(m) = MODEL.get() {
        m.mark(repo);
    }
}

/// Fleet, routing rules, or pools changed: every repository's routability is gathered again.
pub(crate) fn heard_fleet() {
    if let Some(m) = MODEL.get() {
        m.all.store(true, Ordering::Release);
        if let Some(hub) = m.hub.get().and_then(std::sync::Weak::upgrade) {
            m.soon(&hub);
        }
    }
}

impl Model {
    /// Hears `hub`'s events for as long as it runs: each run's and job's marks its repository's
    /// rows to be gathered again, soon. Once.
    fn listen(self: &Arc<Self>, hub: &Arc<Hub>) {
        let _ = self.hub.set(Arc::downgrade(hub));
        if self.listening.swap(true, Ordering::AcqRel) {
            return;
        }
        let (me, hub) = (Arc::clone(self), Arc::clone(hub));
        let mut rx = match hub.subscribe_events() {
            Ok(rx) => rx,
            Err(e) => {
                // Asked again at the next listen.
                tracing::warn!(error = %e, "Pipelines can't follow kiln's events now");
                self.listening.store(false, Ordering::Release);
                return;
            }
        };
        crate::rt::spawn(async move {
            use futures::FutureExt as _;
            // Which repository each run heard of is: a job's frame names only its run.
            let mut runs: HashMap<String, String> = HashMap::new();
            loop {
                futures::select_biased! {
                    () = hub.shutdown.cancelled().fuse() => return,
                    m = rx.recv().fuse() => match m {
                        Ok(text) => {
                            if me.hear(&text, &mut runs) {
                                me.soon(&hub);
                            }
                        }
                        // Some went unheard: any of them may have been a run's.
                        Err(async_broadcast::RecvError::Overflowed(_)) => me.all.store(true, Ordering::Release),
                        Err(async_broadcast::RecvError::Closed) => return,
                    },
                }
            }
        });
    }

    /// Whether a frame of the events socket marked a repository's rows to be gathered again.
    fn hear(&self, text: &str, runs: &mut HashMap<String, String>) -> bool {
        // The type comes first: other frames are passed over on their first bytes.
        if !(text.starts_with(r#"{"type":"run""#)
            || text.starts_with(r#"{"type":"job""#)
            || text.starts_with(r#"{"type":"agent""#)
            || text.starts_with(r#"{"type":"runner.offline""#))
        {
            return false;
        }
        let Ok(v) = serde_json::from_str::<Value>(text) else { return false };
        match v.get("type").and_then(Value::as_str) {
            Some("run") => {
                let (Some(id), Some(repo)) = (v.pointer("/run/id").and_then(Value::as_str), v.pointer("/run/repo_name").and_then(Value::as_str)) else { return false };
                if runs.len() > 4096 {
                    runs.clear();
                }
                runs.insert(id.to_owned(), repo.to_owned());
                self.mark(repo);
                true
            }
            Some("job") => match v.pointer("/job/run_id").and_then(Value::as_str).and_then(|id| runs.get(id)) {
                Some(repo) => {
                    self.mark(repo);
                    true
                }
                // A job frame for a run created before this listener started (e.g. across restart):
                // invalidate all repos rather than silently dropping the transition.
                None => {
                    self.all.store(true, Ordering::Release);
                    true
                }
            },
            Some("agent" | "runner.offline") => {
                self.all.store(true, Ordering::Release);
                true
            }
            _ => false,
        }
    }

    /// `repo`'s rows to be gathered again: a new copy only where it isn't marked yet.
    fn mark(&self, repo: &str) {
        if !self.dirty.load().contains(repo) {
            self.dirty.update(|d| d.insert(repo.to_owned()));
        }
    }

    /// Gathers what was heard of after [`SETTLE`], so a page hears `pipelines` without asking.
    fn soon(self: &Arc<Self>, hub: &Arc<Hub>) {
        if self.settling.swap(true, Ordering::AcqRel) {
            return;
        }
        let (me, hub) = (Arc::clone(self), Arc::clone(hub));
        // A clock only while something heard waits to be gathered: its settle time.
        let due = Instant::now() + SETTLE;
        crate::rt::spawn(async move {
            crate::rt::sleep_until(due).await;
            me.settling.store(false, Ordering::Release);
            me.fresh(&hub).await;
        });
    }

    /// Every repository's rows: as held, unless something of it was heard since or they're older
    /// than [`KEEP_FOR`]; else gathered again. A repository whose rows changed gets a `pipelines`
    /// event; one that can't be gathered keeps the rows it had.
    async fn fresh(&self, hub: &Hub) -> Vec<Arc<Held>> {
        let repos = hub.store.repos().await.unwrap_or_default();
        let dirty: HashSet<String> = if self.dirty.load().is_empty() { HashSet::new() } else { self.dirty.update(std::mem::take) };
        let all = self.all.swap(false, Ordering::AcqRel);
        let had: BTreeMap<String, Arc<Held>> = BTreeMap::clone(&self.held.load());
        let stale = |name: &str| all || dirty.contains(name) || had.get(name).is_none_or(|h| h.at.elapsed() >= KEEP_FOR);
        let mut env: Option<Env> = None;
        let mut out: BTreeMap<String, Arc<Held>> = BTreeMap::new();
        for repo in repos.iter().filter(|r| r.enabled) {
            let old = had.get(&repo.name).cloned();
            if !stale(&repo.name)
                && let Some(h) = old.clone()
            {
                out.insert(repo.name.clone(), h);
                continue;
            }
            if env.is_none() {
                env = Some(Env::read(hub).await);
            }
            let Some(e) = env.as_ref() else { continue };
            match gather(hub, repo, e).await {
                Ok(Some(h)) => {
                    if old.as_ref().is_some_and(|o| o.digest != h.digest) {
                        hub.emit(&crate::wire::events::ServerEvent::Pipelines { repo: repo.name.clone() });
                    }
                    out.insert(repo.name.clone(), Arc::new(h));
                }
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!("ship pipelines: {}'s rows kept as they were: {err:#}", repo.name);
                    if let Some(h) = old {
                        out.insert(repo.name.clone(), h);
                    }
                }
            }
        }
        self.held.set(out.clone());
        out.into_values().collect()
    }
}

/// A repository's default branch: its own, else the first it follows, else `main`.
fn default_branch(repo: &Repo) -> String {
    repo.default_branch.clone().or_else(|| repo.branches.first().cloned()).unwrap_or_else(|| "main".to_owned())
}

/// What a commit's rows are read against besides its files: its repository's tags, who changed
/// each file last, and each workflow's newest runs on the default branch.
struct Ctx {
    /// The newest full version.
    released: Option<String>,
    /// Every full version with its commit, newest first (the pane's Versions).
    versions: Vec<(String, String)>,
    changes: Changes,
    by_path: HashMap<String, (Option<Outcome>, Active)>,
    released_outcome: (Option<Outcome>, Active),
}

/// The commit's files, and what its rows are read against.
async fn context(hub: &Hub, repo: &Repo, branch: &str, sha: &str) -> anyhow::Result<(crate::ci::load::Commit, Ctx)> {
    let commit = crate::ci::load::load(hub, repo, sha).await?;
    let dir = crate::gitops::ensure_commit(hub, repo, sha).await?;
    let d = dir.to_string_lossy().into_owned();
    // The tags, each with its commit (an annotated tag's peeled).
    let tags_text = git(hub, &d, &["for-each-ref", "--format=%(refname:strip=2) %(objectname) %(*objectname)", "refs/tags"]).await;
    let tags: Vec<(&str, &str)> = tags_text
        .lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            let name = w.next()?;
            let obj = w.next()?;
            Some((name, w.next().unwrap_or(obj)))
        })
        .collect();
    let versions: Vec<(String, String)> = core::releases(tags.iter().map(|(t, _)| *t)).into_iter().filter_map(|r| tags.iter().find(|(t, _)| *t == r).map(|(t, s)| ((*t).to_owned(), (*s).to_owned()))).collect();
    let released = versions.first().map(|(t, _)| t.clone());
    let released_sha = versions.first().map(|(_, s)| s.clone());
    // Who changed each file last: the commit's newest ancestors, newest first.
    let log = git(hub, &d, &["log", "-n", LOG_LOOK, "--format=%x00%H%x00%an%x00%at", "--name-only", sha, "--", ".github", ".kiln", "action.yml", "action.yaml"]).await;
    let changes = changes_of(&log);
    let (by_path, released_outcome) = runs_of(hub, repo, branch, released_sha.as_deref()).await?;
    Ok((commit, Ctx { released, versions, changes, by_path, released_outcome }))
}

fn yval_scalar(v: &wf::ir::YVal) -> Option<String> {
    match v {
        wf::ir::YVal::Str(t) if !t.has_expr() => Some(t.src.trim().to_owned()),
        wf::ir::YVal::Bool(b) => Some(b.to_string()),
        wf::ir::YVal::Num(n) => Some(kiln_ci::expr::js_number_to_string(*n)),
        _ => None,
    }
}

/// Resolves a template containing only literal text and `${{ matrix.<axis> }}` references present
/// in `combo`; returns `None` if any unresolved `${{ ... }}` expression remains.
fn resolve_matrix_tpl(t: &wf::ir::Tpl, combo: &[(String, String)]) -> Option<String> {
    if !t.has_expr() {
        return Some(t.src.trim().to_owned());
    }
    let mut out = String::new();
    let mut rest = t.src.as_str();
    while let Some((before, after)) = rest.split_once("${{") {
        out.push_str(before);
        let (expr, tail) = after.split_once("}}")?;
        let expr = expr.trim();
        let key = expr.strip_prefix("matrix.").or_else(|| expr.strip_prefix("MATRIX."))?;
        let val = combo.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str())?;
        out.push_str(val);
        rest = tail;
    }
    out.push_str(rest);
    Some(out.trim().to_owned())
}

fn nests_containers(steps: &[wf::ir::Step]) -> bool {
    steps.iter().any(|s| s.run.as_ref().is_some_and(|r| kiln_ci::sched::routing::runs_containers(&r.src)) || nests_containers(&s.parallel))
}

fn has_docker_step(steps: &[wf::ir::Step]) -> bool {
    steps.iter().any(|s| s.uses.as_deref().is_some_and(|u| u.starts_with("docker://")) || has_docker_step(&s.parallel))
}

fn yval_map_entries(v: &wf::ir::YVal, strict_scalars: bool) -> Vec<Vec<(String, String)>> {
    let wf::ir::YVal::Seq(items) = v else { return Vec::new() };
    items
        .iter()
        .filter_map(|item| {
            let wf::ir::YVal::Map(pairs) = item else { return None };
            let mut row = Vec::new();
            for (k, val) in pairs {
                match yval_scalar(val) {
                    Some(s) => row.push((k.clone(), s)),
                    None if strict_scalars => return None,
                    None => {}
                }
            }
            (!row.is_empty()).then_some(row)
        })
        .collect()
}

/// Static `(combo, platform_reqs)` combinations for a job's matrix (capped at 64), honoring static
/// `exclude` and `include` entries.
fn static_matrix_combos(j: &wf::ir::Job) -> Vec<(Vec<(String, String)>, Vec<String>)> {
    const CAP: usize = 64;
    let Some(wf::ir::Matrix::Spec(spec)) = j.strategy.as_ref().and_then(|s| s.matrix.as_ref()) else {
        return vec![(Vec::new(), Vec::new())];
    };
    let mut combos: Vec<(Vec<(String, String)>, Vec<String>)> = if spec.axes.is_empty() && spec.platforms.is_none() {
        Vec::new()
    } else {
        vec![(Vec::new(), Vec::new())]
    };
    let mut axis_names: Vec<String> = Vec::new();
    for (axis, vals) in &spec.axes {
        axis_names.push(axis.clone());
        let wf::ir::Axis::Values(items) = vals else { continue };
        let scalars: Vec<String> = items.iter().filter_map(yval_scalar).collect();
        if scalars.is_empty() {
            continue;
        }
        let mut next = Vec::new();
        for (c, reqs) in &combos {
            for s in &scalars {
                if next.len() >= CAP {
                    break;
                }
                let mut c2 = c.clone();
                c2.push((axis.clone(), s.clone()));
                next.push((c2, reqs.clone()));
            }
        }
        if !next.is_empty() {
            combos = next;
        }
    }
    let has_platforms = spec.platforms.is_some();
    if has_platforms {
        axis_names.push("platform".to_owned());
    }
    if let Some(wf::ir::Axis::Values(items)) = &spec.platforms {
        let plats: Vec<(String, kiln_ci::plan::matrix::Platform)> = items
            .iter()
            .filter_map(yval_scalar)
            .filter_map(|raw| kiln_ci::plan::matrix::Platform::parse(&raw).ok().map(|p| (raw, p)))
            .collect();
        if !plats.is_empty() {
            axis_names.extend(["os".to_owned(), "arch".to_owned()]);
            let mut next = Vec::new();
            for (c, reqs) in &combos {
                for (raw, p) in &plats {
                    if next.len() >= CAP {
                        break;
                    }
                    let mut c2 = c.clone();
                    c2.push(("platform".to_owned(), raw.clone()));
                    c2.push(("os".to_owned(), p.os.clone()));
                    c2.push(("arch".to_owned(), p.arch.clone()));
                    let mut r2 = reqs.clone();
                    r2.push(if spec.emulate.contains(raw) { p.emulated_requirement(raw) } else { p.requirement() });
                    next.push((c2, r2));
                }
            }
            if !next.is_empty() {
                combos = next;
            }
        }
    }
    if let Some(ex) = &spec.exclude {
        let excludes = yval_map_entries(ex, true);
        combos.retain(|(c, _)| {
            !excludes.iter().any(|e| e.iter().all(|(ek, ev)| c.iter().any(|(ck, cv)| ck.eq_ignore_ascii_case(ek) && cv == ev)))
        });
    }
    if let Some(inc) = &spec.include {
        let includes = yval_map_entries(inc, false);
        let originals = combos.len();
        let is_axis = |k: &str| axis_names.iter().any(|a| a.eq_ignore_ascii_case(k));
        let inject_platform = |row: &mut Vec<(String, String)>, reqs: &mut Vec<String>| {
            if let Some((_, raw)) = row.iter().find(|(k, _)| k.eq_ignore_ascii_case("platform")).cloned()
                && let Ok(p) = kiln_ci::plan::matrix::Platform::parse(&raw)
            {
                if !row.iter().any(|(k, _)| k.eq_ignore_ascii_case("os")) {
                    row.push(("os".to_owned(), p.os.clone()));
                }
                if !row.iter().any(|(k, _)| k.eq_ignore_ascii_case("arch")) {
                    row.push(("arch".to_owned(), p.arch.clone()));
                }
                let req = if spec.emulate.contains(&raw) { p.emulated_requirement(&raw) } else { p.requirement() };
                if !reqs.contains(&req) {
                    reqs.push(req);
                }
            }
        };
        for entry in includes {
            let mut fitted = false;
            for (c, _) in combos.iter_mut().take(originals) {
                let fits = entry.iter().all(|(k, v)| !is_axis(k) || c.iter().any(|(ck, cv)| ck.eq_ignore_ascii_case(k) && cv == v));
                if fits {
                    for (k, v) in entry.iter().filter(|(k, _)| !is_axis(k)) {
                        match c.iter_mut().find(|(ck, _)| ck.eq_ignore_ascii_case(k)) {
                            Some(slot) => slot.1.clone_from(v),
                            None => c.push((k.clone(), v.clone())),
                        }
                    }
                    fitted = true;
                }
            }
            if !fitted && combos.len() < CAP {
                let mut row = entry;
                let mut plat_reqs = Vec::new();
                if has_platforms {
                    inject_platform(&mut row, &mut plat_reqs);
                }
                combos.push((row, plat_reqs));
            }
        }
    }
    if combos.is_empty() {
        vec![(Vec::new(), Vec::new())]
    } else {
        combos
    }
}

fn unroutable_why(req: &kiln_ci::sched::routing::Requirement, views: &[kiln_ci::sched::routing::RunnerView]) -> String {
    if views.is_empty() {
        return "No runner connected".to_owned();
    }
    let mut best: Option<Vec<String>> = None;
    for r in views {
        let failing: Vec<String> = kiln_ci::sched::routing::checks(req, r).into_iter().filter(|c| !c.pass).map(|c| c.requirement).collect();
        if best.as_ref().is_none_or(|b| failing.len() < b.len()) {
            best = Some(failing);
        }
    }
    let failing = best.unwrap_or_default();
    if failing.is_empty() {
        "No runner matches this job".to_owned()
    } else {
        format!("No runner matches: {}", failing.join(", "))
    }
}

/// Evaluates live W05-R20 routability of `w` against connected, non-draining runners, routing
/// rules, and compiled pools in `env`. Returns `(all_jobs_routable, per_job_blocked_reason)`.
fn workflow_routability(w: &wf::Workflow, path: &str, repo: &str, env: &Env) -> (bool, HashMap<String, String>) {
    use kiln_ci::sched::routing::{self, LegRoute, Requirement};
    let dialect = w.dialect.unwrap_or_else(|| {
        if wf::file_kind(path) == Some(wf::FileKind::GhaWorkflow) {
            kiln_ci::expr::Dialect::Gha
        } else {
            kiln_ci::expr::Dialect::Kiln
        }
    });
    let events: Vec<String> = if w.on.is_empty() { vec![String::new()] } else { w.on.iter().map(|t| t.event.clone()).collect() };
    let mut all_ok = true;
    let mut blocked: HashMap<String, String> = HashMap::new();
    for j in &w.jobs {
        if j.uses.is_some() {
            continue;
        }
        let uses = j.steps.iter().any(|s| s.uses.as_deref().is_some_and(|u| !u.starts_with("docker://")));
        let docker_steps = has_docker_step(&j.steps);
        let docker = j.container.is_some() || !j.services.is_empty() || docker_steps;
        let caps = u64::from(crate::proto::CAP_CI2)
            | if uses { u64::from(crate::proto::CAP_ACTIONS) } else { 0 }
            | if docker { u64::from(crate::proto::CAP_DOCKER) } else { 0 };
        let nests = nests_containers(&j.steps);
        let job_name = j.name.as_ref().map_or_else(|| j.id.clone(), |n| n.src.clone());
        let combos = static_matrix_combos(j);
        for (combo, plat_reqs) in combos {
            let (labels, group, dynamic_runs_on) = match &j.runs_on {
                Some(wf::ir::RunsOn::Labels(ts)) => {
                    let mut out = Vec::new();
                    let mut dyn_expr = false;
                    for t in ts {
                        match resolve_matrix_tpl(t, &combo) {
                            Some(s) if !s.is_empty() => out.push(s),
                            Some(_) => {}
                            None => dyn_expr = true,
                        }
                    }
                    (out, None, dyn_expr)
                }
                Some(wf::ir::RunsOn::Group { group, labels }) => {
                    let mut dyn_expr = false;
                    let g = match group {
                        Some(t) => match resolve_matrix_tpl(t, &combo) {
                            Some(s) if !s.is_empty() => Some(s),
                            Some(_) => None,
                            None => {
                                dyn_expr = true;
                                None
                            }
                        },
                        None => None,
                    };
                    let mut out = Vec::new();
                    for t in labels {
                        match resolve_matrix_tpl(t, &combo) {
                            Some(s) if !s.is_empty() => out.push(s),
                            Some(_) => {}
                            None => dyn_expr = true,
                        }
                    }
                    (out, g, dyn_expr)
                }
                None if dialect == kiln_ci::expr::Dialect::Kiln => (env.default_runs_on.clone(), None, false),
                None => (Vec::new(), None, false),
            };
            let mut requires = plat_reqs;
            for t in &j.kiln.requires {
                if let Some(s) = resolve_matrix_tpl(t, &combo)
                    && !s.is_empty()
                {
                    requires.push(s);
                }
            }
            // Skip jobs whose `runs-on` depends on a non-matrix runtime expression when they have
            // no static constraints we can evaluate independently.
            if dynamic_runs_on && requires.is_empty() {
                continue;
            }
            let mut combo_ok = false;
            let mut last_why = String::new();
            for event in &events {
                if !dynamic_runs_on
                    && let Some(pool) = env.pools.iter().find(|p| p.serves(&labels))
                {
                    if pool.hosted {
                        if env.k8s_enabled && pool.max > 0 && (!docker_steps || pool.docker) {
                            combo_ok = true;
                            break;
                        }
                        last_why = if !env.k8s_enabled {
                            "Kubernetes is not enabled".to_owned()
                        } else if pool.max == 0 {
                            format!("Pool {} has max 0", pool.name)
                        } else {
                            format!("Pool {} has no Docker sidecar", pool.name)
                        };
                        continue;
                    }
                    let mut constraints = pool.hosts.clone();
                    let mut parse_err = None;
                    for c in &requires {
                        match routing::Constraint::parse(c) {
                            Ok(parsed) => constraints.push((c.clone(), parsed)),
                            Err(e) => {
                                parse_err = Some(e);
                                break;
                            }
                        }
                    }
                    if let Some(e) = parse_err {
                        last_why = e;
                        continue;
                    }
                    let req = Requirement {
                        constraints,
                        caps: caps | pool.caps,
                        executors: vec![pool.executor.clone()],
                        image: pool.image.clone(),
                        pool: Some(pool.name.clone()),
                        ..Requirement::default()
                    };
                    if env.views.iter().any(|r| routing::eligible(&req, r)) {
                        combo_ok = true;
                        break;
                    }
                    last_why = unroutable_why(&req, &env.views);
                    continue;
                }
                let leg = LegRoute {
                    job: j.id.clone(),
                    job_name: job_name.clone(),
                    workflow: w.name.clone().unwrap_or_default(),
                    repo: repo.to_owned(),
                    event: event.clone(),
                    labels: if dynamic_runs_on { Vec::new() } else { labels.clone() },
                    group: group.clone(),
                    requires: requires.clone(),
                    caps,
                    nests_containers: nests,
                    ..LegRoute::default()
                };
                match routing::resolve(&leg, &env.rules) {
                    Ok(req) => {
                        if env.views.iter().any(|r| routing::eligible(&req, r)) {
                            combo_ok = true;
                            break;
                        }
                        last_why = unroutable_why(&req, &env.views);
                    }
                    Err(why) => {
                        last_why = why;
                    }
                }
            }
            if !combo_ok {
                all_ok = false;
                if !last_why.is_empty() {
                    blocked.entry(j.id.clone()).or_insert(last_why);
                }
                break;
            }
        }
    }
    (all_ok, blocked)
}

/// A workflow's row (W29-R02).
fn workflow_row(repo: &Repo, l: &crate::ci::load::Loaded, ctx: &Ctx, env: &Env, github_note: &str) -> Row {
    let stem = stem_of(&l.path);
    let kind = l.workflow.as_ref().map_or(Kind::Workflow, Kind::of_workflow);
    let errors = l.diagnostics.iter().filter(|x| x.severity == wf::Severity::Error).count();
    let routable = l.workflow.as_ref().filter(|_| l.runs || kind == Kind::Reusable).map(|w| workflow_routability(w, &l.path, &repo.name, env).0);
    let seen = ctx.by_path.get(&l.path).or_else(|| ctx.by_path.get(&format!("v1:{stem}"))).copied().unwrap_or_default();
    let facts = Facts {
        kind,
        name: l.workflow.as_ref().and_then(|w| w.name.clone()).unwrap_or_else(|| stem.clone()),
        path: l.path.clone(),
        runs: l.runs,
        errors: u32::try_from(errors).unwrap_or(u32::MAX),
        routable,
        latest: if kind == Kind::Reusable { ctx.released_outcome.0 } else { seen.0 },
        active: if kind == Kind::Reusable { ctx.released_outcome.1 } else { seen.1 },
        released: (kind == Kind::Reusable || l.workflow.as_ref().is_some_and(|w| release_trigger(w, ctx.released.as_deref()))).then(|| ctx.released.clone()).flatten(),
        ..Facts::default()
    };
    let line = workflow_line(l, kind, github_note);
    let (who, when, commit) = ctx.changes.get(&l.path).cloned().map_or((None, None, None), |(w, t, sha)| (Some(w), Some(t), Some(sha)));
    // A code workflow says its language (W29-R27): what it's written in, not what it makes.
    let dialect = match (&l.program, l.dialect) {
        (Some(_), _) if l.path.ends_with(".js") => "js",
        (Some(_), _) => "ts",
        (None, kiln_ci::expr::Dialect::Kiln) => "kiln",
        (None, _) => "gha",
    };
    let mut row = Row::new(facts, Some(dialect), line, who, when);
    row.commit = commit;
    row
}

/// W29-R02, pl-1: a workflow that runs on the newest release's tag shows that tag in its chip.
/// Checks ALL `push` triggers (kiln's `tag:` lowers to a second `push` trigger with `tags:`).
fn release_trigger(w: &wf::Workflow, tag: Option<&str>) -> bool {
    let Some(tag) = tag else { return false };
    w.on.iter()
        .filter(|t| t.event == "push")
        .filter_map(|t| t.tags.as_ref())
        .filter_map(|tags| kiln_ci::trigger::pattern::Patterns::new(tags).ok())
        .any(|tags| tags.matches(tag))
}

/// An action's row (W29-R02), from its `action.yml` as parsed.
fn action_row(path: &str, action: Option<&wf::Action>, diags: &[wf::Diag], ctx: &Ctx, env: &Env) -> Row {
    let kind = action.map_or(Kind::Unknown, Kind::of_action);
    let folder = path.rsplit_once('/').map_or("", |(d, _)| d);
    let errors = diags.iter().filter(|x| x.severity == wf::Severity::Error).count();
    let routable = match kind {
        Kind::Firecracker => Some(env.firecracker),
        Kind::Shards => Some(env.shards),
        _ => None,
    };
    let facts = Facts {
        kind,
        name: action.and_then(|a| a.name.clone()).unwrap_or_else(|| folder.rsplit('/').next().unwrap_or(folder).to_owned()),
        path: path.to_owned(),
        runs: true,
        errors: u32::try_from(errors).unwrap_or(u32::MAX),
        routable,
        latest: ctx.released_outcome.0,
        active: ctx.released_outcome.1,
        released: ctx.released.clone(),
        ..Facts::default()
    };
    let line = action_line(kind, action, errors, routable, ctx.released.as_deref());
    // An action is its folder: a change to any of its files is a change to it.
    let (who, when, commit) = ctx.changes.get_folder(folder).map_or((None, None, None), |(w, t, sha)| (Some(w), Some(t), Some(sha)));
    let mut row = Row::new(facts, None, line, who, when);
    row.commit = commit;
    row
}

/// A repository's rows at its default branch's head, or `None` when the branch has no commit.
async fn gather(hub: &Hub, repo: &Repo, env: &Env) -> anyhow::Result<Option<Held>> {
    let branch = default_branch(repo);
    let Some(sha) = crate::ci::load::resolve(hub, repo, &branch).await? else { return Ok(None) };
    let (commit, ctx) = context(hub, repo, &branch, &sha).await?;
    let mut rows: Vec<Row> = commit.workflows.iter().map(|l| workflow_row(repo, l, &ctx, env, &commit.github_note)).collect();
    for path in &commit.actions {
        let text = crate::ci::load::blob(hub, repo, &sha, path).await.unwrap_or_default();
        let (action, diags) = wf::parse_action(&text);
        rows.push(action_row(path, action.as_ref(), &diags, &ctx, env));
    }
    // Each open draft, a row of its own beside what's published (W29-R10).
    for d in crate::ci::pipeline_drafts::open_in(hub, &repo.name).await.unwrap_or_default() {
        rows.push(draft_row(hub, repo, &d, &ctx, env).await.0);
    }
    let access = crate::ci::sharing::access_of(hub, repo).await;
    let view = core::Repo::new(repo.name.clone(), branch, sha, rows, access);
    let digest = view.digest;
    Ok(Some(Held { view, at: Instant::now(), digest }))
}

/// A draft's row (W29-R10), as its file is at the draft's head, marked with the draft's state,
/// author and change; its Latest is its author's runs of it (W29-R14). With it, the file's text
/// and the head, where kiln can read them: a draft it can't reach still has its row.
async fn draft_row(hub: &Hub, repo: &Repo, d: &crate::ci::pipeline_drafts::Draft, ctx: &Ctx, env: &Env) -> (Row, Option<(String, String, Option<crate::ci::load::Loaded>)>) {
    let mark = core::DraftOf {
        id: d.id.clone(),
        state: if d.state == "review" {
            core::Draft::Review
        } else if d.author.starts_with(kiln_ci::updates::AUTHOR) {
            core::Draft::Update
        } else {
            core::Draft::Unpublished
        },
        author: d.author.clone(),
        change: d.name.clone().map(|name| core::DraftChange { kind: if d.kind == "diff" { "diff" } else { "change" }, name, url: d.url.clone() }),
    };
    let read = async {
        let head = crate::ci::pipeline_drafts::head(hub, repo, d).await?;
        let text = crate::ci::load::blob(hub, repo, &head, &d.path).await?;
        let commit = crate::ci::load::load(hub, repo, &head).await?;
        anyhow::Ok((head, text, commit.workflows.into_iter().find(|l| l.path == d.path)))
    };
    let read = read.await.ok();
    let mut row = match &read {
        Some((_, _, Some(l))) => workflow_row(repo, l, ctx, env, ""),
        Some((_, text, None)) => {
            let (action, diags) = wf::parse_action(text);
            action_row(&d.path, action.as_ref(), &diags, ctx, env)
        }
        None => {
            let kind = if matches!(wf::file_kind(&d.path), Some(wf::FileKind::Action)) { Kind::Unknown } else { Kind::Workflow };
            Row::new(Facts { kind, name: stem_of(&d.path), path: d.path.clone(), runs: true, ..Facts::default() }, None, String::new(), None, None)
        }
    };
    let (latest, active) = draft_runs(hub, &d.id).await.unwrap_or_default();
    row.facts.latest = latest;
    row.facts.active = active;
    row.who = Some(d.author.strip_prefix("user:").unwrap_or(&d.author).to_owned());
    row.when = Some(d.updated_at);
    row.commit = read.as_ref().map(|(head, ..)| head.clone());
    (row.drafted(mark), read)
}

/// The newest outcome of a draft's runs by its author's hand, and the active state of any unfinished one.
async fn draft_runs(hub: &Hub, draft: &str) -> anyhow::Result<(Option<Outcome>, Active)> {
    let draft = draft.to_owned();
    let runs: Vec<(String, String, Active)> = hub
        .store
        .call(move |c| {
            let mut st = c.prepare("SELECT id, status FROM runs WHERE draft = ?1 ORDER BY created_at DESC LIMIT 20")?;
            let raw: Vec<(String, String)> = st.query_map([&draft], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
            let active_ids: Vec<String> = raw.iter().filter(|(_, s)| is_active_status(s)).map(|(id, _)| id.clone()).collect();
            let legs = batch_run_legs(c, &active_ids)?;
            Ok(raw
                .into_iter()
                .map(|(id, status)| {
                    let act = active_of_legs(&status, legs.get(&id).map(Vec::as_slice).unwrap_or(&[]));
                    (id, status, act)
                })
                .collect())
        })
        .await?;
    let mut seen = (None, Active::None);
    for (_, s, act) in &runs {
        fold(&mut seen, s, *act);
    }
    Ok(seen)
}

/// A workflow's newest runs on `branch` (both engines'), newest first, for the pane's Runs.
async fn runs_list(hub: &Hub, repo: &Repo, branch: &str, path: &str) -> anyhow::Result<Vec<core::RunSeen>> {
    let (id, branch, path, stem) = (repo.id.clone(), branch.to_owned(), path.to_owned(), stem_of(path));
    hub.store
        .call(move |c| {
            // Each with its commit, when it was made, and the jobs that failed in it (pl-2's `9e1b2c0 · rust failed`).
            // On v2 runs, `r.workflow_id` stores the workflow path directly (no `ci_workflows` row with id == path).
            let mut st = c.prepare(
                "SELECT r.id, r.number, r.event, r.status, r.sha, r.created_at,
                        (SELECT group_concat(j.key, ', ') FROM jobs j WHERE j.run_id = r.id AND (j.job_id IS NULL OR j.run_attempt = r.attempt) AND j.status IN ('failed', 'timed_out')),
                        (SELECT e.payload FROM ci_events e WHERE e.run_id = r.id), r.error
                 FROM runs r LEFT JOIN ci_workflows w ON w.id = r.workflow_id
                 WHERE r.repo_id = ?1 AND r.branch = ?2 AND r.draft IS NULL
                   AND (w.path = ?3 OR r.workflow_id = ?3 OR (COALESCE(NULLIF(r.workflow_id, ''), '') = '' AND r.pipeline = ?4))
                 ORDER BY r.created_at DESC LIMIT 10",
            )?;
            let raw: Vec<(String, i64, String, String, String, i64, Option<String>, Option<String>, Option<String>)> = st
                .query_map(rusqlite::params![id, branch, path, stem], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, Option<String>>(7)?,
                        r.get::<_, Option<String>>(8)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let active_ids: Vec<String> = raw.iter().filter(|(_, _, _, s, ..)| is_active_status(s)).map(|(rid, ..)| rid.clone()).collect();
            let legs = batch_run_legs(c, &active_ids)?;
            let mut out = Vec::with_capacity(raw.len());
            for (rid, number, event, status, sha, at, failed, payload, error) in raw {
                let act = active_of_legs(&status, legs.get(&rid).map(Vec::as_slice).unwrap_or(&[]));
                let mut seen = (None, Active::None);
                fold(&mut seen, &status, act);
                let failed = failed.map(|f| f.split(", ").map(str::to_owned).collect()).unwrap_or_default();
                let payload = payload.and_then(|p| serde_json::from_str(&p).ok()).unwrap_or_default();
                let subject = core::run_subject(&event, &payload);
                // W29-R23–R26: refused before any job, by the code its startup error opens with.
                let refused = error.as_deref().and_then(core::refusal_code);
                out.push(core::RunSeen { number, event, outcome: seen.0, active: seen.1, sha, at, failed, subject, refused });
            }
            Ok(out)
        })
        .await
}

/// What kiln has seen of workflow `path` beyond its text, for its lines' words as the approved
/// stills have them (W29-R04, pl-2):
/// - each job's time and outcome in the workflow's last finished run on `branch`;
/// - each job's live active state and wait reason in the workflow's newest unfinished run on `branch`;
/// - each use of a repository kiln hosts against its newest release (`v2.4.0 is out`, `newest`);
/// - where each secret and variable it may read is set;
/// - and now, for the runs' ages.
async fn seen_of(hub: &Hub, repo: &Repo, branch: &str, path: &str, w: &wf::Workflow) -> core::Seen {
    let mut seen = core::Seen { now: crate::util::now_unix(), ..core::Seen::default() };
    let (id, b, p, stem) = (repo.id.clone(), branch.to_owned(), path.to_owned(), stem_of(path));
    // Each job's time and outcome in that run, and its commit (the strip's `its last run passed
    // in 18m 40s on a3f2c1d`), plus any active run's per-job state and wait_reason.
    let last = hub
        .store
        .call(move |c| {
            let newest_fin: Option<(String, i64, String)> = c
                .query_row(
                    "SELECT r.id, r.created_at, r.sha FROM runs r LEFT JOIN ci_workflows w ON w.id = r.workflow_id
                     WHERE r.repo_id = ?1 AND r.branch = ?2 AND r.draft IS NULL
                       AND (w.path = ?3 OR r.workflow_id = ?3 OR (COALESCE(NULLIF(r.workflow_id, ''), '') = '' AND r.pipeline = ?4))
                       AND r.finished_at IS NOT NULL
                     ORDER BY r.created_at DESC, r.id DESC LIMIT 1",
                    rusqlite::params![id, b, p, stem],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .ok();
            let (mut secs, mut outcomes, mut sha): (HashMap<String, i64>, HashMap<String, Outcome>, Option<String>) = (HashMap::new(), HashMap::new(), None);
            if let Some((fin_id, _, fin_sha)) = &newest_fin {
                let mut st = c.prepare(
                    "SELECT COALESCE(NULLIF(j.job_id, ''), j.key), j.started_at, j.finished_at, j.status
                     FROM jobs j JOIN runs r ON r.id = j.run_id
                     WHERE (j.job_id IS NULL OR j.run_attempt = r.attempt)
                       AND j.run_id = ?1",
                )?;
                let rows = st.query_map(rusqlite::params![fin_id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, Option<i64>>(2)?, r.get::<_, String>(3)?))
                })?;
                for row in rows {
                    let (k, started, finished, status) = row?;
                    if let (Some(s), Some(f)) = (started, finished) {
                        let dur = f - s;
                        secs.entry(k.clone()).and_modify(|cur| *cur = (*cur).max(dur)).or_insert(dur);
                    }
                    let mut o = (None, Active::None);
                    fold(&mut o, &status, Active::None);
                    if let Some(next) = o.0 {
                        outcomes.entry(k).and_modify(|cur| *cur = merge_outcome(*cur, next)).or_insert(next);
                    }
                    sha = Some(fin_sha.clone());
                }
            }
            // Fetch the newest active (unfinished) run ONLY when it is at least as new as the
            // newest finished run (matching `runs_of`'s newest-first fold).
            let fin_at: Option<i64> = newest_fin.as_ref().map(|(_, at, _)| *at);
            let fin_id_bound: Option<&str> = newest_fin.as_ref().map(|(rid, ..)| rid.as_str());
            let mut st_act = c.prepare(
                "SELECT COALESCE(NULLIF(j.job_id, ''), j.key), j.status, j.wait_reason
                 FROM jobs j JOIN runs r ON r.id = j.run_id
                 WHERE (j.job_id IS NULL OR j.run_attempt = r.attempt)
                   AND j.run_id = (
                     SELECT r.id FROM runs r LEFT JOIN ci_workflows w ON w.id = r.workflow_id
                     WHERE r.repo_id = ?1 AND r.branch = ?2 AND r.draft IS NULL
                       AND (w.path = ?3 OR r.workflow_id = ?3 OR (COALESCE(NULLIF(r.workflow_id, ''), '') = '' AND r.pipeline = ?4))
                       AND r.finished_at IS NULL AND r.status IN ('pending', 'queued', 'running')
                       AND (?5 IS NULL OR r.created_at > ?5 OR (r.created_at = ?5 AND r.id > ?6))
                     ORDER BY r.created_at DESC, r.id DESC LIMIT 1)",
            )?;
            let act_rows = st_act.query_map(rusqlite::params![id, b, p, stem, fin_at, fin_id_bound], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?))
            })?;
            let (mut job_active, mut job_blocked): (HashMap<String, Active>, HashMap<String, String>) = (HashMap::new(), HashMap::new());
            for row in act_rows {
                let (k, status, wait_reason) = row?;
                let act = leg_active(&status, wait_reason.as_deref());
                if act.is_active() {
                    job_active.entry(k.clone()).and_modify(|cur| *cur = cur.merge(act)).or_insert(act);
                }
                if act == Active::Blocked {
                    let (_, note) = super::wait_reason_info(wait_reason.as_deref());
                    if !note.is_empty() {
                        job_blocked.entry(k).or_insert(note);
                    }
                }
            }
            Ok((secs, outcomes, sha, job_active, job_blocked))
        })
        .await;
    (seen.job_secs, seen.job_outcome, seen.last_sha, seen.job_active, seen.job_blocked) = last.unwrap_or_default();
    // Each use of a repository kiln hosts, by the full version it names, against that
    // repository's newest release.
    let hosted = hub.store.repos().await.unwrap_or_default();
    let mut uses: Vec<_> = core::direct_uses(w).into_iter().map(|(u, call)| (u, call, 0)).collect();
    let mut listed = HashSet::new();
    let mut cursor = 0;
    while let Some((u, call, depth)) = uses.get(cursor).cloned() {
        cursor += 1;
        if !listed.insert(u.clone()) {
            continue;
        }
        let Some(r) = crate::ci::actions::Remote::parse(&u) else { continue };
        let other = hosted.iter().find(|x| x.name.eq_ignore_ascii_case(&format!("{}/{}", r.owner, r.repo)));
        let dir = if let Some(other) = other {
            seen.hosted.insert(u.clone());
            crate::ci::hosting::native_path(hub, other).unwrap_or_else(|| crate::gitops::mirror_path(hub, &other.name))
        } else {
            r.mirror(hub)
        };
        let dir = dir.to_string_lossy().into_owned();
        // W29-R04, pl-7: describe the exact cached workflow a job calls, including its own
        // dependencies. Never fetch to open a pane, or read a hosted callee the consumer may
        // not use. Invalid, absent and excessively nested callees leave the direct line alone.
        let allowed = if call && let Some(other) = other {
            kiln_ci::sharing::allows(crate::ci::sharing::access_of(hub, other).await, &other.name, &repo.name).is_ok()
        } else {
            true
        };
        if call && depth < 4 && seen.called.len() < 64 && allowed {
            let source = git(hub, &dir, &["show", &format!("{}:{}", r.git_ref, r.path)]).await;
            let dialect = if r.path.starts_with(".kiln/") { kiln_ci::expr::Dialect::Kiln } else { kiln_ci::expr::Dialect::Gha };
            let (callee, diags) = wf::parse_workflow(&r.path, &source, dialect);
            if let Some(callee) = callee.filter(|_| !diags.iter().any(wf::Diag::is_error)) {
                let facts = core::called_seen(&callee);
                uses.extend(facts.uses.iter().map(|(u, call)| (u.clone(), *call, depth + 1)));
                seen.called.insert(u.clone(), facts);
            }
        }
        match kiln_ci::releases::kind_of(&r.git_ref) {
            kiln_ci::releases::TagKind::Floating => {
                // A read of an existing mirror only: opening a pane never fetches an action or
                // changes its tag. Full releases must point at the floating tag's exact commit.
                let sha = git(hub, &dir, &["rev-parse", "--verify", &format!("refs/tags/{}^{{commit}}", r.git_ref)]).await;
                let sha = sha.trim();
                if !sha.is_empty() {
                    let tags = git(hub, &dir, &["for-each-ref", "--points-at", sha, "--format=%(refname:strip=2)", "refs/tags"]).await;
                    if let Some(words) = core::floating_words(&r.git_ref, tags.lines(), sha) {
                        seen.uses.insert(u, (words, false));
                    }
                }
            }
            kiln_ci::releases::TagKind::Full if other.is_some() => {
                let tags = git(hub, &dir, &["for-each-ref", "--format=%(refname:strip=2)", "refs/tags"]).await;
                if let Some(newest) = core::newest_release(tags.lines()) {
                    let standing = if newest == r.git_ref.as_str() { ("newest".to_owned(), false) } else { (format!("{newest} is out"), true) };
                    seen.uses.insert(u, standing);
                }
            }
            _ => {}
        }
    }
    seen.set_in = crate::ci::secrets::set_in(hub, repo, path).await.unwrap_or_default();
    seen
}

/// `GET /api/ship/pipelines/:owner/:name?path=&ref=` (W29-R04): one workflow or action opened at
/// `ref` (its repository's default branch unless given), as `kiln_ci::pipelines::pane_json`
/// shapes it: its head, its strip's verbs, its groups and its file. A repository the caller may
/// not read (`runs.read`) is as missing as one that isn't there.
pub async fn get(hub: &Arc<Hub>, owner: &str, name: &str, q: &HashMap<String, String>, caller: &crate::authz::Caller) -> Result<Response, Fail> {
    let full = format!("{owner}/{name}");
    let missing = || (StatusCode::NOT_FOUND, format!("no repository `{full}` you may read"));
    let internal = |e: anyhow::Error| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"));
    if let Some(names) = crate::authz::gate::readable(hub, caller, "runs.read").await
        && !names.iter().any(|n| n == &full)
    {
        return Err(missing());
    }
    let path = q.get("path").map(String::as_str).filter(|p| !p.is_empty()).ok_or_else(|| (StatusCode::BAD_REQUEST, "`path` names the workflow or action to open".to_owned()))?;
    let repo = hub.store.repos().await.map_err(internal)?.into_iter().find(|r| r.name == full).ok_or_else(missing)?;
    let (me, _) = crate::ci::diffs::author_of(&caller.name, Some(caller.kind));
    let scope = crate::authz::Scope::Repo { repo: repo.name.clone() };
    let viewer = core::Viewer { name: &me, can_submit: caller.can("diffs.submit", &scope), can_land: caller.can("diffs.land", &scope) };
    if let Some(id) = q.get("draft").filter(|d| !d.is_empty()) {
        return draft_pane(hub, &repo, id, path, viewer).await;
    }
    let branch = default_branch(&repo);
    let at = q.get("ref").filter(|r| !r.is_empty()).cloned().unwrap_or_else(|| branch.clone());
    if !crate::ci::load::ref_ok(&at) {
        return Err((StatusCode::BAD_REQUEST, format!("`{at}` isn't a branch, tag or commit")));
    }
    let sha = crate::ci::load::resolve(hub, &repo, &at).await.map_err(internal)?.ok_or_else(|| (StatusCode::NOT_FOUND, format!("`{full}` has no `{at}`")))?;
    let (commit, ctx) = context(hub, &repo, &branch, &sha).await.map_err(internal)?;
    let none_there = || (StatusCode::NOT_FOUND, format!("`{full}` has no workflow or action at `{path}` on `{at}`"));
    let is_workflow = commit.workflows.iter().any(|l| l.path == path);
    if !is_workflow && !commit.actions.iter().any(|a| a == path) {
        return Err(none_there());
    }
    let text = crate::ci::load::blob(hub, &repo, &sha, path).await.map_err(|_| none_there())?;
    let env = Env::read(hub).await;
    // What an action or reusable workflow has come to since its newest release: what releasing
    // it changes, and the commits to its files Release would tag (pl-5).
    let loaded = commit.workflows.iter().find(|l| l.path == path);
    let released = loaded.is_none_or(|l| l.workflow.as_ref().is_some_and(|w| Kind::of_workflow(w) == Kind::Reusable));
    let changes = if released { Some(since_release(hub, &repo, path, &text, &ctx.versions).await) } else { None };
    let newest = kiln_ci::pipelines::newest_release(ctx.versions.iter().map(|(t, _)| t.as_str())).filter(|_| released).map(str::to_owned);
    let commits = match &newest {
        Some(tag) => commits_since(hub, &repo, tag, &sha, path).await,
        None => Vec::new(),
    };
    let (row, groups, narrow) = match loaded {
        Some(l) => {
            let row = workflow_row(&repo, l, &ctx, &env, &commit.github_note);
            let runs = runs_list(hub, &repo, &branch, path).await.map_err(internal)?;
            let (access, used) = used_by(hub, &repo, path, false).await;
            let sharing = core::Sharing { repo: &repo.name, access, used_by: &used };
            let (groups, narrow) = match l.workflow.as_ref() {
                Some(w) => {
                    let mut seen = seen_of(hub, &repo, &branch, path, w).await;
                    if l.runs || row.facts.kind == Kind::Reusable {
                        let (_, blocked) = workflow_routability(w, path, &repo.name, &env);
                        for (job_id, why) in blocked {
                            if seen.job_active.get(&job_id) != Some(&Active::Running) {
                                seen.job_blocked.entry(job_id).or_insert(why);
                            }
                        }
                    }
                    seen.newest.clone_from(&newest);
                    seen.lock = Some(crate::ci::locks::pane_facts(hub, &repo, &sha, path, w).await);
                    // R04's pick words: its last run's failed jobs, and what its open drafts change (pl-2).
                    let narrow = core::narrows(w, &runs, &draft_workflows(hub, &repo, path).await);
                    (core::workflow_groups(w, &text, &runs, l.runs, &commit.github_note, Some(&sharing), &seen), narrow)
                }
                None => (Vec::new(), Vec::new()),
            };
            (row, groups, narrow)
        }
        None => {
            let (action, diags) = wf::parse_action(&text);
            let row = action_row(path, action.as_ref(), &diags, &ctx, &env);
            let (access, used) = used_by(hub, &repo, path, true).await;
            let sharing = core::Sharing { repo: &repo.name, access, used_by: &used };
            let seen = core::ActionSeen {
                tag_at: tag_times(hub, &repo, &sha).await,
                since: newest.clone().map(|t| (t, commits.len())),
                added: changes.iter().flatten().filter(|c| c.kind == "input" && c.what == "added").map(|c| c.name.clone()).collect(),
                now: crate::util::now_unix(),
                moved: crate::ci::locks::moved_tags(hub, &repo.name, crate::ci::hosting::native_path(hub, &repo).is_some()).await.map_err(internal)?.into_iter().filter_map(|m| {
                    Some((m.get("ref")?.as_str()?.to_owned(), (m.get("locked")?.as_str()?.to_owned(), m.get("now")?.as_str()?.to_owned())))
                }).collect(),
            };
            let groups = action.as_ref().map(|a| core::action_groups(a, row.facts.kind, &text, &sha, &ctx.versions, &sharing, &seen)).unwrap_or_default();
            (row, groups, Vec::new())
        }
    };
    let by_hand = runs_by_hand(commit.workflows.iter().find(|l| l.path == path));
    let since = newest.as_deref().map(|tag| core::Since { tag, commits: &commits });
    let overlay = overlay_of(hub, &repo, &sha, path).await;
    let overlay = overlay.as_ref().map(|(p, t)| (p.as_str(), t.as_str()));
    // What releasing it changes for those who use it, and the repository's own checks on its
    // head (pl-5's Changes).
    let lines = match (&since, &changes) {
        (Some(_), Some(changes)) => {
            let (outcome, active, jobs) = checks_on(hub, &repo, &sha).await;
            let mut lines = core::change_lines(changes, None);
            lines.push(core::checks_line(&repo.name, &sha, outcome, active, jobs));
            Some(lines)
        }
        _ => None,
    };
    let opened = core::Opened { repo: &full, row: &row, at: &at, sha: &sha, text: &text, viewer, by_hand, changes: changes.as_deref(), since, overlay, said: None, lines, update: None, narrow };
    Ok(srv::json(StatusCode::OK, &core::pane_json(&opened, &groups)))
}

/// The open drafts of `path` in `repo`, each as its head has the workflow (with its overlay, as
/// loading reads a GitHub workflow): what R04's `changed in a draft` sets the published file
/// against. A draft whose head can't be read yet is left out.
async fn draft_workflows(hub: &Hub, repo: &Repo, path: &str) -> Vec<wf::Workflow> {
    let mut out = Vec::new();
    for d in crate::ci::pipeline_drafts::open_in(hub, &repo.name).await.unwrap_or_default().iter().filter(|d| d.path == path) {
        let Ok(head) = crate::ci::pipeline_drafts::head(hub, repo, d).await else { continue };
        let Ok(text) = crate::ci::load::blob(hub, repo, &head, path).await else { continue };
        let Some(mut w) = wf::check_model(path, &text, None).1 else { continue };
        if let Some((_, o)) = overlay_of(hub, repo, &head, path).await.filter(|(_, o)| !o.trim().is_empty())
            && let (Some(ov), _) = wf::parse_overlay(&o)
        {
            wf::apply_overlay(&mut w, &ov);
        }
        out.push(w);
    }
    out
}

/// A repository's own checks on `sha`: its runs' outcome as one, their merged active state, and how
/// many jobs they have.
async fn checks_on(hub: &Hub, repo: &Repo, sha: &str) -> (Option<Outcome>, Active, usize) {
    let (id, sha) = (repo.id.clone(), sha.to_owned());
    let runs = hub
        .store
        .call(move |c| {
            let mut st = c.prepare("SELECT r.id, r.status, (SELECT count(DISTINCT COALESCE(j.job_id, j.key)) FROM jobs j WHERE j.run_id = r.id AND (j.job_id IS NULL OR j.run_attempt = r.attempt)) FROM runs r WHERE r.repo_id = ?1 AND r.sha = ?2 AND r.draft IS NULL")?;
            let raw: Vec<(String, String, i64)> = st.query_map(rusqlite::params![id, sha], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
            let active_ids: Vec<String> = raw.iter().filter(|(_, s, _)| is_active_status(s)).map(|(rid, ..)| rid.clone()).collect();
            let legs = batch_run_legs(c, &active_ids)?;
            Ok(raw
                .into_iter()
                .map(|(rid, status, count)| {
                    let act = active_of_legs(&status, legs.get(&rid).map(Vec::as_slice).unwrap_or(&[]));
                    (status, act, count)
                })
                .collect::<Vec<_>>())
        })
        .await
        .unwrap_or_default();
    let pairs: Vec<(String, Active)> = runs.iter().map(|(s, a, _)| (s.clone(), *a)).collect();
    let (outcome, active) = together(&pairs);
    (outcome, active, runs.iter().map(|(_, _, n)| usize::try_from(*n).unwrap_or(0)).sum())
}

/// When each of `repo`'s tags was made (an annotated tag's own date, else its commit's), by name:
/// pl-5's `3d`.
async fn tag_times(hub: &Hub, repo: &Repo, sha: &str) -> HashMap<String, i64> {
    let Ok(dir) = crate::gitops::ensure_commit(hub, repo, sha).await else { return HashMap::new() };
    let out = git(hub, &dir.to_string_lossy(), &["for-each-ref", "--format=%(refname:strip=2) %(creatordate:unix)", "refs/tags"]).await;
    out.lines().filter_map(|l| l.split_once(' ').and_then(|(t, at)| at.trim().parse().ok().map(|at| (t.to_owned(), at)))).collect()
}

/// What releasing `text` (the file at `path` now) changes for the workflows that use it, since
/// the newest of `versions` (W29-R21, R22): nothing where it was never released.
async fn since_release(hub: &Hub, repo: &Repo, path: &str, text: &str, versions: &[(String, String)]) -> Vec<kiln_ci::wf::diff::Change> {
    let Some(newest) = kiln_ci::pipelines::newest_release(versions.iter().map(|(t, _)| t.as_str())) else { return Vec::new() };
    // By its tag's name: an annotated tag's own object isn't a commit to read a file at.
    let dir = crate::ci::hosting::native_path(hub, repo).unwrap_or_else(|| crate::gitops::mirror_path(hub, &repo.name)).to_string_lossy().into_owned();
    let old = git(hub, &dir, &["show", &format!("refs/tags/{newest}:{path}")]).await;
    if old.is_empty() {
        return Vec::new();
    }
    diff_of(path, &old, text)
}

/// kiln's update draft a verb names by its id (`draft`), of `path` in `repo`: the repository's,
/// not an author's (W29-R22). None when the body names none, or a draft that isn't kiln's update.
async fn update_draft(hub: &Hub, repo: &str, path: &str, body: &Value) -> Result<Option<crate::ci::pipeline_drafts::Draft>, Fail> {
    let Some(id) = body.get("draft").and_then(Value::as_str).filter(|d| !d.is_empty()) else { return Ok(None) };
    let d = crate::ci::pipeline_drafts::get(hub, id).await.map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
    Ok(d.filter(|d| d.repo == repo && d.path == path && d.author.starts_with(kiln_ci::updates::AUTHOR)))
}

/// The commits to an action's folder (or a reusable workflow's file) between release `tag` and
/// `sha`, newest first, as pl-5's Changes view lists them.
async fn commits_since(hub: &Hub, repo: &Repo, tag: &str, sha: &str, path: &str) -> Vec<core::SinceCommit> {
    let dir = crate::ci::hosting::native_path(hub, repo).unwrap_or_else(|| crate::gitops::mirror_path(hub, &repo.name)).to_string_lossy().into_owned();
    let what = if path.ends_with("action.yml") || path.ends_with("action.yaml") { path.rsplit_once('/').map_or(path, |(d, _)| d) } else { path };
    let log = git(hub, &dir, &["log", "--max-count=50", "--format=%h%x00%s%x00%an%x00%at", &format!("refs/tags/{tag}..{sha}"), "--", what]).await;
    log.lines()
        .filter_map(|l| {
            let mut f = l.split('\0');
            let (sha, subject, author, at) = (f.next()?, f.next()?, f.next()?, f.next()?);
            Some(core::SinceCommit { sha: sha.to_owned(), subject: subject.to_owned(), author: author.to_owned(), at: at.parse().unwrap_or_default() })
        })
        .collect()
}

/// [`kiln_ci::wf::action_diff`] of a file's two texts, an action's or a reusable workflow's.
fn diff_of(path: &str, old: &str, new: &str) -> Vec<kiln_ci::wf::diff::Change> {
    use kiln_ci::wf::diff::Version;
    if path.ends_with("action.yml") || path.ends_with("action.yaml") {
        let (a, b) = (wf::parse_action(old).0.unwrap_or_default(), wf::parse_action(new).0.unwrap_or_default());
        return kiln_ci::wf::action_diff(Version::Action(&a, old), Version::Action(&b, new));
    }
    let parse = |t: &str| wf::parse_workflow(path, t, kiln_ci::expr::Dialect::Gha).0.unwrap_or_default();
    let (a, b) = (parse(old), parse(new));
    kiln_ci::wf::action_diff(Version::Workflow(&a), Version::Workflow(&b))
}

/// What an update draft changes for its consumer (W29-R22): for each `uses:` it moves (the
/// consumer's file on its trunk, against the draft's head), what the used action or reusable
/// workflow changes between the two versions, read from kiln's copy of it, and how much of its
/// file changed upstream.
async fn update_changes(hub: &Hub, repo: &Repo, path: &str, trunk: &str, text: &str) -> (Vec<kiln_ci::wf::diff::Change>, Vec<(String, String)>, Vec<core::Moved>) {
    let before = crate::ci::load::blob(hub, repo, trunk, path).await.unwrap_or_default();
    let mut changes = Vec::new();
    let mut upstream = Vec::new();
    let mut moved = Vec::new();
    for (name, old, new) in kiln_ci::updates::moved_between(&before, text) {
        let Some(r) = crate::ci::actions::Remote::parse(&format!("{name}@{new}")) else { continue };
        let full = format!("{}/{}", r.owner, r.repo);
        let dir = crate::ci::hosting::path_of(hub, &full).filter(|d| d.join("HEAD").exists()).unwrap_or_else(|| r.mirror(hub)).to_string_lossy().into_owned();
        let file = if r.path.ends_with(".yml") || r.path.ends_with(".yaml") {
            r.path.clone()
        } else {
            let base = if r.path.is_empty() { String::new() } else { format!("{}/", r.path) };
            let yml = format!("{base}action.yml");
            // `rev-parse` names the file's blob where it's there, and nothing where it isn't.
            if git(hub, &dir, &["rev-parse", "--verify", "--quiet", &format!("{new}:{yml}")]).await.trim().is_empty() { format!("{base}action.yaml") } else { yml }
        };
        let (a, b) = (git(hub, &dir, &["show", &format!("{old}:{file}")]).await, git(hub, &dir, &["show", &format!("{new}:{file}")]).await);
        changes.extend(diff_of(&file, &a, &b));
        let stat = git(hub, &dir, &["diff", "--shortstat", &old, &new, "--", r.path.as_str()]).await;
        upstream.push((format!("{full}/{} {old} → {new}", r.path), stat.trim().to_owned()));
        // By its own name, as the pane's Uses says it (`rust-check`), with the commits to it between its versions.
        let own = r.path.rsplit('/').next().filter(|s| !s.is_empty()).unwrap_or(&r.repo);
        let own = own.strip_suffix(".yml").or_else(|| own.strip_suffix(".yaml")).unwrap_or(own).to_owned();
        let commits = git(hub, &dir, &["rev-list", "--count", &format!("{old}..{new}"), "--", r.path.as_str()]).await.trim().parse().unwrap_or(0);
        moved.push(core::Moved { name: own, uses: name, from: old, to: new, commits });
    }
    (changes, upstream, moved)
}

/// What sharing says of `path` in `repo`'s pane (W29-R17, R20): the repository's Access, and which
/// repositories' runs pinned it (an action by its directory, as `uses:` names it; a workflow by
/// its file).
async fn used_by(hub: &Hub, repo: &Repo, path: &str, action: bool) -> (kiln_ci::sharing::Access, Vec<kiln_ci::catalog::Consumer>) {
    let access = crate::ci::sharing::access_of(hub, repo).await;
    let at = if action { path.rsplit_once('/').map_or("", |(dir, _)| dir) } else { path };
    let used = crate::ci::catalog::consumers(hub, &repo.name, Some(at)).await.unwrap_or_else(|e| {
        tracing::warn!(repo = %repo.name, %path, error = %format!("{e:#}"), "who uses it couldn't be read");
        Vec::new()
    });
    (access, used)
}

/// Whether a workflow runs by hand (Bugbash #5): `workflow_dispatch` (kiln's `manual` reads as
/// it), or implicit manual dispatch for non-Kiln push/PR workflows via `matches_manual(..., true)`.
fn runs_by_hand(l: Option<&crate::ci::load::Loaded>) -> bool {
    let probe = kiln_ci::trigger::Event { name: "workflow_dispatch".into(), ..kiln_ci::trigger::Event::default() };
    l.and_then(|l| l.workflow.as_ref()).is_some_and(|w| kiln_ci::trigger::matcher::matches_manual(w, &probe, true).is_ok())
}

/// A draft's pane (`draft=`, W29-R10): its file at the draft's head, its head's DRAFT mark, and
/// the strip's verbs for `viewer`. A draft that isn't open, or isn't this file's, is missing.
async fn draft_pane(hub: &Hub, repo: &Repo, id: &str, path: &str, viewer: core::Viewer<'_>) -> Result<Response, Fail> {
    let gone = || (StatusCode::NOT_FOUND, format!("no open draft {id} of {path} in {}", repo.name));
    let d = crate::ci::pipeline_drafts::get(hub, id).await.map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?.filter(|d| d.repo == repo.name && d.path == path && matches!(d.state.as_str(), "draft" | "review")).ok_or_else(gone)?;
    let branch = default_branch(repo);
    let tip = crate::ci::load::resolve(hub, repo, &branch).await.map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?.unwrap_or_default();
    let (_, ctx) = context(hub, repo, &branch, &tip).await.map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
    let env = Env::read(hub).await;
    let (row, read) = draft_row(hub, repo, &d, &ctx, &env).await;
    let (head, text, loaded) = read.ok_or_else(|| (StatusCode::BAD_GATEWAY, format!("kiln can't read the draft's head on {}'s host yet", repo.name)))?;
    let (access, used) = used_by(hub, repo, path, loaded.is_none()).await;
    let sharing = core::Sharing { repo: &repo.name, access, used_by: &used };
    let mut groups = match &loaded {
        Some(l) => match l.workflow.as_ref() {
            Some(w) => {
                let mut seen = seen_of(hub, repo, &branch, path, w).await;
                if l.runs || row.facts.kind == Kind::Reusable {
                    let (_, blocked) = workflow_routability(w, path, &repo.name, &env);
                    for (job_id, why) in blocked {
                        if seen.job_active.get(&job_id) != Some(&Active::Running) {
                            seen.job_blocked.entry(job_id).or_insert(why);
                        }
                    }
                }
                seen.lock = Some(crate::ci::locks::pane_facts(hub, repo, &head, path, w).await);
                core::workflow_groups(w, &text, &runs_list(hub, repo, &branch, path).await.map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?, true, "", Some(&sharing), &seen)
            }
            None => Vec::new(),
        },
        None => {
            let (action, _) = wf::parse_action(&text);
            action.as_ref().map(|a| core::action_groups(a, row.facts.kind, &text, &head, &ctx.versions, &sharing, &core::ActionSeen::default())).unwrap_or_default()
        }
    };
    // kiln's update draft (W29-R22) in its ordinary groups, the use it moves marked in Uses; what
    // that changes for this repository in its strip and its Changes, with the draft's run and the
    // upstream files' diff (pl-7).
    let (mut said, mut lines, mut update) = (None, None, None);
    if d.author.starts_with(kiln_ci::updates::AUTHOR) {
        let (changes, upstream, moved) = update_changes(hub, repo, path, &tip, &text).await;
        let own = repo.name.rsplit('/').next().unwrap_or(&repo.name);
        core::mark_moved(&mut groups, &moved, d.name.as_deref());
        let mut l = core::change_lines(&changes, Some(own));
        l.extend(core::access_line(&changes));
        if let Some((jobs, outcome, active, secs)) = draft_run(hub, &d.id).await {
            l.push(core::draft_run_line(d.name.as_deref(), &jobs, outcome, active, secs));
        }
        l.extend(core::upstream_lines(&upstream));
        lines = Some(l);
        said = Some(core::update_said(&moved, &changes, row.draft.as_ref().and_then(|x| x.change.as_ref())));
        update = moved.into_iter().next().map(|m| (m.name, m.from, m.to));
    }
    // A lock-change draft (W29-R25): each use whose locked commit it changes marked in Uses, its
    // strip saying whose word the new code waits on, its Changes the upstream code.
    let mut review = crate::ci::locks::proposal_for(hub, repo, &d.id, &head).await?;
    if let Some(review) = review.as_mut().and_then(Value::as_object_mut) {
        let differences: BTreeMap<String, kiln_seams::dependencies::Difference> = review.get("differences").cloned().and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default();
        let accepted = crate::ci::locks::accepted_by(hub, repo, &d.id, &head).await;
        if let Some(w) = loaded.as_ref().and_then(|l| l.workflow.as_ref()) && said.is_none() {
            let relocked: Vec<(String, String, usize)> = kiln_ci::lock::editor::written(w)
                .into_iter()
                .filter_map(|(u, _, _)| {
                    let keys = [kiln_ci::lock::kiln::canonical_key(&u), kiln_ci::lock::github::action_pin(&u)];
                    let (_, diff) = differences.iter().find(|(k, _)| keys.iter().flatten().any(|key| key == *k))?;
                    Some((u, (diff.after.commit.clone(), diff.files.len())))
                })
                .collect::<BTreeMap<_, _>>()
                .into_iter()
                .map(|(u, (to, files))| (u, to, files))
                .collect();
            let pairs: Vec<(String, String)> = relocked.iter().map(|(u, to, _)| (u.clone(), to.clone())).collect();
            core::mark_relocked(&mut groups, &pairs, d.name.as_deref());
            said = Some(core::relock_said(&relocked, accepted.as_deref()));
        }
        review.insert("accepted_by".into(), serde_json::json!(accepted));
    }
    let at = d.branch.clone().or_else(|| d.name.clone()).unwrap_or_else(|| head.clone());
    let overlay = overlay_of(hub, repo, &head, path).await;
    let overlay = overlay.as_ref().map(|(p, t)| (p.as_str(), t.as_str()));
    let opened = core::Opened { repo: &repo.name, row: &row, at: &at, sha: &head, text: &text, viewer, by_hand: runs_by_hand(loaded.as_ref()), changes: None, since: None, overlay, said, lines, update, narrow: Vec::new() };
    let mut pane = core::pane_json(&opened, &groups);
    if let Some(review) = review && let Some(pane) = pane.as_object_mut() { pane.insert("lock_review".into(), review); }
    Ok(srv::json(StatusCode::OK, &pane))
}

/// A draft's newest run: each job's key and status (a job's legs as one: failed, else under way,
/// else blocked, else waiting, else as it ended), its outcome, its active state, and how long it's
/// taken so far. None before it has one.
async fn draft_run(hub: &Hub, draft: &str) -> Option<(Vec<(String, String)>, Option<Outcome>, Active, i64)> {
    let draft = draft.to_owned();
    let run = hub
        .store
        .call(move |c| {
            use rusqlite::OptionalExtension as _;
            let Some((id, status, started, finished, attempt)) = c
                .query_row("SELECT id, status, COALESCE(started_at, created_at), finished_at, attempt FROM runs WHERE draft = ?1 ORDER BY created_at DESC LIMIT 1", [&draft], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, Option<i64>>(3)?, r.get::<_, i64>(4)?))
                })
                .optional()?
            else {
                return Ok(None);
            };
            let mut st = c.prepare("SELECT key, status, wait_reason FROM jobs WHERE run_id = ?1 AND (job_id IS NULL OR run_attempt = ?2) ORDER BY rowid")?;
            let legs = st
                .query_map(rusqlite::params![id, attempt], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(Some((status, started, finished, legs)))
        })
        .await
        .ok()??;
    let (status, started, finished, legs) = run;
    let rank = |s: &str| match s {
        "failed" | "timed_out" => 0,
        "running" => 1,
        "blocked" => 2,
        "queued" | "pending" | "waiting" => 3,
        _ => 4,
    };
    let mut jobs: Vec<(String, String)> = Vec::new();
    let mut leg_pairs: Vec<(String, Option<String>)> = Vec::with_capacity(legs.len());
    for (key, s, wait_reason) in legs {
        let shown = if leg_active(&s, wait_reason.as_deref()) == Active::Blocked { "blocked".to_owned() } else { s.clone() };
        leg_pairs.push((s, wait_reason));
        match jobs.iter_mut().find(|(k, _)| *k == key) {
            Some(had) if rank(&shown) < rank(&had.1) => had.1 = shown,
            Some(_) => {}
            None => jobs.push((key, shown)),
        }
    }
    let act = active_of_legs(&status, &leg_pairs);
    let mut seen = (None, Active::None);
    fold(&mut seen, &status, act);
    Some((jobs, seen.0, seen.1, finished.unwrap_or_else(crate::util::now_unix) - started))
}

/// A GitHub workflow's overlay at `sha` (W02-R07): its path and text, or where Flow would write
/// one and nothing, when it has none yet (W29-R06). None for what isn't a GitHub workflow.
async fn overlay_of(hub: &Hub, repo: &Repo, sha: &str, path: &str) -> Option<(String, String)> {
    if wf::file_kind(path) != Some(wf::FileKind::GhaWorkflow) {
        return None;
    }
    let stem = stem_of(path);
    for ext in ["yaml", "yml"] {
        let at = format!(".kiln/overlays/{stem}.{ext}");
        if let Ok(text) = crate::ci::load::blob(hub, repo, sha, &at).await {
            return Some((at, text));
        }
    }
    Some((format!(".kiln/overlays/{stem}.yaml"), String::new()))
}

/// What `git -C dir <args>` prints, or nothing when it fails: what it reads is the repository's
/// mirror, and a row without its tags or its last change still shows.
async fn git(hub: &Hub, dir: &str, args: &[&str]) -> String {
    let mut a: Vec<&str> = vec!["-C", dir];
    a.extend_from_slice(args);
    crate::gitops::run_git(hub, &a, crate::gitops::LS_REMOTE_TIMEOUT).await.map(|o| String::from_utf8_lossy(&o).into_owned()).unwrap_or_default()
}


/// A file's name without its folder and extension: `.kiln/ci.yaml` is `ci`.
fn stem_of(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.').map_or(name, |(s, _)| s).to_owned()
}

/// Who changed each file last and at which commit (W29-R02), from `git log --format=%x00%H%x00%an%x00%at --name-only`, newest first.
#[derive(Debug, Default)]
struct Changes {
    first: HashMap<String, (String, i64, String)>,
    /// Each commit's author, time and files, newest first.
    commits: Vec<(String, i64, String, Vec<String>)>,
}

impl Changes {
    fn get(&self, path: &str) -> Option<&(String, i64, String)> {
        self.first.get(path)
    }

    /// The newest change to any file under `folder`.
    fn get_folder(&self, folder: &str) -> Option<(String, i64, String)> {
        let prefix = format!("{folder}/");
        self.commits.iter().find(|(_, _, _, files)| files.iter().any(|f| folder.is_empty() || f.starts_with(&prefix))).map(|(w, t, sha, _)| (w.clone(), *t, sha.clone()))
    }
}

fn changes_of(log: &str) -> Changes {
    let mut out = Changes::default();
    // Each commit is `\0sha\0name\0time\n\nfile\nfile\n`: split on NUL after the empty first part.
    let parts: Vec<&str> = log.split('\0').skip(1).collect();
    for block in parts.chunks(3) {
        let [sha, who, rest] = block else { continue };
        let mut lines = rest.lines();
        let when = lines.next().and_then(|t| t.trim().parse::<i64>().ok()).unwrap_or_default();
        let files: Vec<String> = lines.map(str::trim).filter(|f| !f.is_empty()).map(str::to_owned).collect();
        for f in &files {
            out.first.entry(f.clone()).or_insert_with(|| ((*who).to_owned(), when, (*sha).to_owned()));
        }
        out.commits.push(((*who).to_owned(), when, (*sha).to_owned(), files));
    }
    out
}

fn merge_outcome(cur: Outcome, next: Outcome) -> Outcome {
    match (cur, next) {
        (Outcome::Failed, _) | (_, Outcome::Failed) => Outcome::Failed,
        (Outcome::Passed, _) | (_, Outcome::Passed) => Outcome::Passed,
        (Outcome::Cancelled, Outcome::Cancelled) => Outcome::Cancelled,
    }
}

fn is_active_status(status: &str) -> bool {
    matches!(status, "pending" | "queued" | "running")
}

fn leg_active(status: &str, wait_reason: Option<&str>) -> Active {
    match status {
        "running" | "in_progress" => Active::Running,
        "blocked" => Active::Blocked,
        "queued" | "waiting" | "pending" => {
            if super::wait_reason_info(wait_reason).0 {
                Active::Blocked
            } else {
                Active::Queued
            }
        }
        _ => Active::None,
    }
}

fn active_of_legs(run_status: &str, legs: &[(String, Option<String>)]) -> Active {
    if !is_active_status(run_status) {
        return Active::None;
    }
    let mut act = Active::None;
    for (status, wait_reason) in legs {
        act = act.merge(leg_active(status, wait_reason.as_deref()));
    }
    if act.is_active() {
        act
    } else if run_status == "running" {
        Active::Running
    } else {
        Active::Queued
    }
}

fn batch_run_legs(c: &rusqlite::Connection, active_ids: &[String]) -> rusqlite::Result<HashMap<String, Vec<(String, Option<String>)>>> {
    if active_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let json = serde_json::to_string(active_ids).unwrap_or_else(|_| "[]".to_owned());
    let mut st = c.prepare_cached(
        "SELECT j.run_id, j.status, j.wait_reason
         FROM jobs j JOIN runs r ON r.id = j.run_id
         WHERE j.run_id IN (SELECT value FROM json_each(?1))
           AND (j.job_id IS NULL OR j.run_attempt = r.attempt)",
    )?;
    let mut out: HashMap<String, Vec<(String, Option<String>)>> = HashMap::new();
    for row in st.query_map([json], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?)))? {
        let (run_id, status, wait_reason) = row?;
        out.entry(run_id).or_default().push((status, wait_reason));
    }
    Ok(out)
}

/// The newest finished outcome, and the active state of any unfinished run, of each workflow on
/// `branch` (v2 runs by their workflow's path, v1 runs as `v1:<pipeline>`); and of the runs at
/// `released`'s commit, all together: an action's or a reusable workflow's newest tag's own checks.
async fn runs_of(hub: &Hub, repo: &Repo, branch: &str, released: Option<&str>) -> anyhow::Result<(HashMap<String, (Option<Outcome>, Active)>, (Option<Outcome>, Active))> {
    let (id, branch, released) = (repo.id.clone(), branch.to_owned(), released.map(str::to_owned));
    hub.store
        .call(move |c| {
            // On v2 runs, `r.workflow_id` holds the workflow path string directly; fall back to
            // `v1:<pipeline>` ONLY when `r.workflow_id` is NULL or empty.
            let mut st = c.prepare(
                "SELECT r.id, r.pipeline, COALESCE(NULLIF(w.path, ''), NULLIF(r.workflow_id, ''), ''), r.status
                 FROM runs r LEFT JOIN ci_workflows w ON w.id = r.workflow_id
                 WHERE r.repo_id = ?1 AND r.branch = ?2 AND r.draft IS NULL ORDER BY r.created_at DESC, r.id DESC LIMIT ?3",
            )?;
            let raw: Vec<(String, String, String, String)> = st
                .query_map(rusqlite::params![id, branch, RUNS_LOOK], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut active_ids: Vec<String> = raw.iter().filter(|(_, _, _, s)| is_active_status(s)).map(|(rid, ..)| rid.clone()).collect();
            let mut tag_raw: Vec<(String, String)> = Vec::new();
            if let Some(sha) = released {
                let mut st = c.prepare("SELECT id, status FROM runs WHERE repo_id = ?1 AND sha = ?2 AND draft IS NULL ORDER BY created_at DESC LIMIT 100")?;
                for row in st.query_map(rusqlite::params![id, sha], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
                    let (rid, status) = row?;
                    if is_active_status(&status) && !active_ids.contains(&rid) {
                        active_ids.push(rid.clone());
                    }
                    tag_raw.push((rid, status));
                }
            }
            let legs = batch_run_legs(c, &active_ids)?;
            let mut by: HashMap<String, (Option<Outcome>, Active)> = HashMap::new();
            for (rid, pipeline, path, status) in raw {
                let key = if path.is_empty() { format!("v1:{pipeline}") } else { path };
                let act = active_of_legs(&status, legs.get(&rid).map(Vec::as_slice).unwrap_or(&[]));
                let seen = by.entry(key).or_insert((None, Active::None));
                fold(seen, &status, act);
            }
            let tag_pairs: Vec<(String, Active)> = tag_raw
                .into_iter()
                .map(|(rid, status)| {
                    let act = active_of_legs(&status, legs.get(&rid).map(Vec::as_slice).unwrap_or(&[]));
                    (status, act)
                })
                .collect();
            let tag = together(&tag_pairs);
            Ok((by, tag))
        })
        .await
}

/// A workflow's newest runs, newest first, folded into its newest finished outcome and the active
/// state of any newer unfinished run.
fn fold(seen: &mut (Option<Outcome>, Active), status: &str, active: Active) {
    if seen.0.is_some() {
        return;
    }
    match status {
        "succeeded" => seen.0 = Some(Outcome::Passed),
        "failed" | "timed_out" => seen.0 = Some(Outcome::Failed),
        "cancelled" => seen.0 = Some(Outcome::Cancelled),
        "pending" | "queued" | "running" => {
            let next = if active.is_active() { active } else if status == "running" { Active::Running } else { Active::Queued };
            seen.1 = seen.1.merge(next);
        }
        _ => {}
    }
}

/// A commit's runs as one outcome: failed if any failed, passed if every finished one passed, plus
/// the merged active state of any unfinished runs.
fn together(runs: &[(String, Active)]) -> (Option<Outcome>, Active) {
    let mut active = Active::None;
    for (s, a) in runs {
        if is_active_status(s) {
            let next = if a.is_active() { *a } else if s == "running" { Active::Running } else { Active::Queued };
            active = active.merge(next);
        }
    }
    let failed = runs.iter().any(|(s, _)| matches!(s.as_str(), "failed" | "timed_out"));
    let passed = runs.iter().any(|(s, _)| s == "succeeded");
    let outcome = if failed {
        Some(Outcome::Failed)
    } else if passed {
        Some(Outcome::Passed)
    } else if runs.iter().any(|(s, _)| s == "cancelled") {
        Some(Outcome::Cancelled)
    } else {
        None
    };
    (outcome, active)
}

/// A workflow's line: what starts it and how many jobs it has; a reusable workflow's inputs; a
/// GitHub workflow that doesn't run here, why.
fn workflow_line(l: &crate::ci::load::Loaded, kind: Kind, github_note: &str) -> String {
    let Some(w) = &l.workflow else { return format!("{} · can't be read", l.path) };
    if !l.runs && kind == Kind::Workflow {
        return format!("{} · {github_note}", l.path);
    }
    let jobs = match w.jobs.len() {
        1 => "1 job".to_owned(),
        n => format!("{n} jobs"),
    };
    if kind == Kind::Reusable {
        let inputs: Vec<&str> = w.trigger("workflow_call").map(|t| t.inputs.iter().map(|i| i.name.as_str()).collect()).unwrap_or_default();
        return if inputs.is_empty() { format!("reusable workflow · {jobs}") } else { format!("reusable workflow · inputs: {} · {jobs}", inputs.join(", ")) };
    }
    let mut on: Vec<String> = Vec::new();
    for t in &w.on {
        let words = core::trigger_line(t).words;
        if !on.contains(&words) {
            on.push(words);
        }
    }
    if on.is_empty() { jobs } else { format!("{} · {jobs}", on.join(", ")) }
}

/// An action's line: its kind, what it says it does, why it can't run, and its newest release.
fn action_line(kind: Kind, action: Option<&wf::Action>, errors: usize, routable: Option<bool>, released: Option<&str>) -> String {
    let mut parts = vec![kind.words().to_owned()];
    match (kind, routable) {
        (Kind::Shards, Some(false)) => parts.push("no machine runs shards microVMs yet".to_owned()),
        (Kind::Firecracker, Some(false)) => parts.push("no machine with KVM is connected".to_owned()),
        _ => {}
    }
    if errors > 0 {
        parts.push(if errors == 1 { "1 problem".to_owned() } else { format!("{errors} problems") });
    } else if let Some(d) = action.and_then(|a| a.description.as_deref()).map(str::trim).filter(|d| !d.is_empty()) {
        parts.push(d.to_owned());
    }
    if let Some(r) = released {
        parts.push(r.to_owned());
    }
    parts.join(" · ")
}

/// `GET /api/ship/pipelines?q=&repo=` (W29-R03): the repositories the caller may read
/// (`runs.read`), each with its heading's words and its rows, from memory.
pub async fn list(hub: &Arc<Hub>, q: &HashMap<String, String>, caller: &crate::authz::Caller) -> Result<Response, Fail> {
    let only = crate::authz::gate::readable(hub, caller, "runs.read").await;
    let m = model();
    m.listen(hub);
    let held = m.fresh(hub).await;
    let repo = q.get("repo").map(String::as_str).filter(|r| !r.is_empty());
    let text = q.get("q").map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty());
    // Each repository's JSON was rendered when it was gathered: the list joins them.
    // Drafts name their authors as diffs do (`user:ada`): so does the viewer.
    let (me, _) = crate::ci::diffs::author_of(&caller.name, Some(caller.kind));
    let body = core::list_text(held.iter().map(|h| &h.view), only.as_deref(), repo, text.as_deref(), Some(me.as_str()));
    Ok(srv::response(StatusCode::OK, "application/json", srv::full(body)))
}

/// `POST /api/ship/pipelines { repo, path, verb, … }` (docs/ci.md W29-R04, AC04): one of a
/// strip's verbs on the caller's own work, each as its own operation and with that operation's
/// right on the repository:
/// - `save_draft` (`content`, `title`): `ci.workflows.edit` with `draft` (W29-R11);
/// - `ready`: the caller's draft of the file asks for review (W29-R12);
/// - `discard`: the caller's draft of it is gone (W29-R13);
/// - `run` (`event`, `jobs`, `inputs`, `ref`, `sha`): the caller's draft of it as their test, or the
///   published workflow by hand (`ci.runs.trigger`, W29-R14).
pub async fn act(hub: &Arc<Hub>, caller: &crate::authz::Caller, body: &Value) -> Result<Response, Fail> {
    let text = |k: &str| body.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let need = |k: &str| text(k).ok_or_else(|| (StatusCode::BAD_REQUEST, format!("`{k}` is required")));
    let (name, verb) = (need("repo")?, need("verb")?);
    // New names no path: it makes one (W29-R08).
    let path = if verb == "new" { text("path").unwrap_or_default() } else { need("path")? };
    let missing = || (StatusCode::NOT_FOUND, format!("no repository `{name}` you may read"));
    let repo = hub.store.repos().await.map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?.into_iter().find(|r| r.name == name).ok_or_else(missing)?;
    let scope = crate::authz::Scope::Repo { repo: repo.name.clone() };
    if !caller.can("runs.read", &scope) {
        return Err(missing());
    }
    let out = match verb {
        "save_draft" => {
            let mut ask = body.clone();
            if let Some(o) = ask.as_object_mut() {
                o.insert("draft".into(), Value::Bool(true));
            }
            crate::ci::workflows::edit(hub, caller, &repo.name, path, &ask).await?
        }
        "ready" | "discard" => {
            if !caller.can("diffs.submit", &scope) {
                return Err((StatusCode::FORBIDDEN, format!("a draft of {} is its author's to {verb}, with `diffs.submit`", repo.name)));
            }
            let mut d = update_draft(hub, &repo.name, path, body).await?;
            if d.is_none() {
                let (author, _) = crate::ci::diffs::author_of(&caller.name, Some(caller.kind));
                d = crate::ci::pipeline_drafts::open_for(hub, &repo.name, path, &author).await.map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
            }
            let mut d = d.ok_or_else(|| (StatusCode::NOT_FOUND, format!("you have no draft of {path} in {}", repo.name)))?;
            if verb == "ready" { crate::ci::pipeline_drafts::ready(hub, caller, &repo, &mut d).await? } else { crate::ci::pipeline_drafts::discard(hub, caller, &repo, &mut d).await? }
        }
        "run" => {
            // Bugbash #9: explicit `run_draft: false` (or boolean `draft: false`) ALWAYS runs the
            // published workflow without being shadowed by an open draft, while keeping string
            // `draft?: string` for update/lock draft IDs and preserving backward-compat when omitted.
            let explicit_draft = body.get("run_draft").and_then(Value::as_bool).or_else(|| body.get("draft").and_then(Value::as_bool));
            // kiln's update draft runs by the hand of whoever may submit to its repository (pl-7),
            // unless the caller explicitly asked to run the published workflow (`run_draft: false`).
            if explicit_draft != Some(false)
                && let Some(d) = update_draft(hub, &repo.name, path, body).await?
            {
                if !caller.can("diffs.submit", &scope) {
                    return Err((StatusCode::FORBIDDEN, format!("running kiln's update draft of {path} needs `diffs.submit` on {}", repo.name)));
                }
                let jobs: Vec<String> = body.get("jobs").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default();
                let inputs = body.get("inputs").and_then(Value::as_object).cloned().unwrap_or_default();
                let event = text("event").unwrap_or("push");
                let out = crate::ci::uploads::draft_run(hub, &repo, &d, caller, event, &jobs, inputs).await?;
                heard(&repo.name);
                return Ok(srv::json(StatusCode::OK, &out));
            }
            // The caller's draft of the file runs as their test (when `run_draft` is omitted or
            // `true`); explicit `run_draft: false` runs the published workflow by hand (W29-R14).
            let drafted = match explicit_draft {
                Some(flag) => flag,
                None => {
                    let (author, _) = crate::ci::diffs::author_of(&caller.name, Some(caller.kind));
                    crate::ci::pipeline_drafts::open_for(hub, &repo.name, path, &author).await.map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?.is_some()
                }
            };
            let mut ask = body.clone();
            if let Some(o) = ask.as_object_mut() {
                o.insert("workflow".into(), Value::String(path.to_owned()));
                o.insert("draft".into(), Value::Bool(drafted));
            }
            crate::ci::events::by_hand(hub, caller, &repo, &ask).await?
        }
        // Release by tag (W29-R21), as `ci.releases.tag`: `sha`, `tag`, `major`, `confirm`.
        "release" => {
            if !caller.can("diffs.land", &scope) {
                return Err((StatusCode::FORBIDDEN, format!("releasing {} needs `diffs.land`, as pushing a tag does (W29-R21)", repo.name)));
            }
            crate::ci::releases::tag(hub, caller, &repo.name, body).await?
        }
        // W29-R25's "lock it": the editor's file and overlay saved with their locks, in the caller's draft.
        "lock" => {
            let mut ask = serde_json::Map::new();
            ask.insert("path".into(), Value::from(path));
            for k in ["content", "files"] {
                if let Some(v) = body.get(k) {
                    ask.insert(k.into(), v.clone());
                }
            }
            crate::ci::locks::update(hub, caller, &repo.name, &Value::Object(ask)).await?
        }
        // A person's word on a lock-change draft's upstream code, as its head and evidence stand (W29-R25).
        "accept" => {
            let ask = serde_json::json!({ "draft": need("draft")?, "head": need("head")?, "evidence_sha256": need("evidence_sha256")? });
            crate::ci::locks::accept(hub, caller, &repo.name, &ask).await?
        }
        // New (W29-R08): a workflow's or action's first files, saved as the caller's draft; `dry` says them.
        "new" => {
            if body.get("dry").and_then(Value::as_bool) != Some(true) && !caller.can("diffs.submit", &scope) {
                return Err((StatusCode::FORBIDDEN, format!("a new workflow or action in {} is saved as a draft, which needs `diffs.submit`", repo.name)));
            }
            crate::ci::workflows::new_draft(hub, caller, &repo.name, body).await?
        }
        other => return Err((StatusCode::BAD_REQUEST, format!("`verb` is save_draft, ready, discard, run, release, new, lock or accept, not `{other}`"))),
    };
    heard(&repo.name);
    Ok(srv::json(StatusCode::OK, &out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn w29_r02_who_changed_what_last() {
        let log = "\0a3f2c1d\0ada\x001700000300\n.kiln/ci.yaml\n.github/actions/setup/action.yml\n\n\0b07d1e9\0sam\x001700000200\n.github/actions/setup/run.sh\n.kiln/ci.yaml\n";
        let c = changes_of(log);
        assert_eq!(c.get(".kiln/ci.yaml"), Some(&("ada".to_owned(), 1_700_000_300, "a3f2c1d".to_owned())));
        assert_eq!(c.get_folder(".github/actions/setup"), Some(("ada".to_owned(), 1_700_000_300, "a3f2c1d".to_owned())));
        assert_eq!(c.get(".github/actions/setup/run.sh"), Some(&("sam".to_owned(), 1_700_000_200, "b07d1e9".to_owned())));
        assert_eq!(c.get_folder(".kiln/actions/none"), None);
        assert!(changes_of("").commits.is_empty());
    }

    #[test]
    fn w29_r02_a_release_workflow_names_the_tag_it_runs_on() {
        let parse = |s: &str| wf::check_model(".kiln/release.yaml", s, None).1.unwrap_or_default();
        let tags = parse("on:\n  push:\n    tags: ['v*', '!v*-rc*']\njobs: {}\n");
        assert!(release_trigger(&tags, Some("v0.2.0")));
        assert!(!release_trigger(&tags, Some("v0.2.0-rc1")));
        assert!(!release_trigger(&tags, None));
        assert!(!release_trigger(&parse("on: push\njobs: {}\n"), Some("v0.2.0")), "an ordinary workflow keeps its branch");
    }

    #[test]
    fn w29_r02_newest_runs_fold() {
        let mut seen = (None, Active::None);
        for (s, a) in [("running", Active::Running), ("failed", Active::None), ("succeeded", Active::None)] {
            fold(&mut seen, s, a);
        }
        assert_eq!(seen, (Some(Outcome::Failed), Active::Running), "the newest finished, and one under way after it");
        assert_eq!(together(&[("succeeded".into(), Active::None), ("failed".into(), Active::None)]), (Some(Outcome::Failed), Active::None));
        assert_eq!(together(&[("succeeded".into(), Active::None), ("queued".into(), Active::Queued)]), (Some(Outcome::Passed), Active::Queued));
        assert_eq!(together(&[("succeeded".into(), Active::None), ("queued".into(), Active::Blocked)]), (Some(Outcome::Passed), Active::Blocked));
        assert_eq!(together(&[]), (None, Active::None));
    }

    /// Bugbash #9: `run_draft: false` (and boolean `draft: false`) ALWAYS runs the published
    /// workflow without being shadowed by an open draft, while preserving string `draft?: string`
    /// for update/lock draft lookup and backward-compat when `run_draft` is omitted.
    #[test]
    fn bugbash_09_run_draft_false_runs_published_workflow_without_draft_shadowing() -> anyhow::Result<()> {
        use http_body_util::BodyExt as _;
        use serde_json::json;
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub_with(|cfg| cfg.ci.enabled = true).await?;
            crate::ci::dispatch::spawn(Arc::clone(&hub));
            struct Stop(Arc<Hub>);
            impl Drop for Stop {
                fn drop(&mut self) {
                    self.0.shutdown.cancel();
                }
            }
            let _stop = Stop(Arc::clone(&hub));
            let path = crate::ci::hosting::create(&hub, "acme/bb9-draft", "main", None).await?;
            let bare = path.to_string_lossy().into_owned();
            let dir = tempfile::tempdir()?;
            let work = dir.path().join("work");
            let w = work.to_string_lossy().into_owned();
            let wf_path = ".github/workflows/ci.yml";
            let wf_yaml = "name: CI\non: [push]\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo published\n";
            crate::gitops::run_git(&hub, &["init", "-q", "-b", "main", &w], crate::gitops::LS_REMOTE_TIMEOUT).await?;
            std::fs::create_dir_all(work.join(".github/workflows"))?;
            std::fs::write(work.join(wf_path), wf_yaml)?;
            crate::gitops::run_git(&hub, &["-C", &w, "-c", "user.name=T", "-c", "user.email=t@x", "-c", "commit.gpgsign=false", "add", "."], crate::gitops::LS_REMOTE_TIMEOUT).await?;
            crate::gitops::run_git(&hub, &["-C", &w, "-c", "user.name=T", "-c", "user.email=t@x", "-c", "commit.gpgsign=false", "commit", "-qm", "add ci"], crate::gitops::LS_REMOTE_TIMEOUT).await?;
            crate::gitops::run_git(&hub, &["-C", &w, "push", "-q", &bare, "main"], crate::gitops::LS_REMOTE_TIMEOUT).await?;
            let repo = hub
                .store
                .upsert_repo(Repo {
                    id: crate::util::new_id(),
                    name: "acme/bb9-draft".into(),
                    clone_url: bare,
                    branches: Vec::new(),
                    poll_seconds: 60,
                    enabled: true,
                    created_at: crate::util::now_unix(),
                    last_polled_at: None,
                    last_error: None,
                    mode: "native".into(),
                    default_branch: Some("main".into()),
                    mirror: None,
                })
                .await?;
            let caller = crate::authz::Caller::owner();

            // Open a draft owned by the caller for the exact same workflow path!
            let (author, _) = crate::ci::diffs::author_of(&caller.name, Some(caller.kind));
            let now = crate::util::now_unix();
            let draft = crate::ci::pipeline_drafts::Draft {
                id: crate::util::new_id(),
                repo: repo.name.clone(),
                path: wf_path.to_owned(),
                author,
                title: "broken draft".into(),
                kind: "diff".into(),
                branch: None,
                head: None,
                number: None,
                name: None,
                url: None,
                change: Some("missing-change-id".into()),
                state: "draft".into(),
                created_at: now,
                updated_at: now,
            };
            crate::ci::pipeline_drafts::put(&hub, &draft).await?;

            // 1) Explicit `run_draft: false` bypasses the open draft and dispatches the published workflow!
            let resp = act(&hub, &caller, &json!({ "repo": repo.name, "path": wf_path, "verb": "run", "run_draft": false }))
                .await
                .map_err(|(s, m)| anyhow::anyhow!("run_draft=false failed: {s}: {m}"))?;
            assert_eq!(resp.status(), StatusCode::OK);
            let v: Value = serde_json::from_slice(&resp.into_body().collect().await?.to_bytes())?;
            assert_eq!(v.get("dispatched"), Some(&json!(true)));

            // 2) Explicit boolean `draft: false` also runs the published workflow!
            let resp2 = act(&hub, &caller, &json!({ "repo": repo.name, "path": wf_path, "verb": "run", "draft": false }))
                .await
                .map_err(|(s, m)| anyhow::anyhow!("draft=false failed: {s}: {m}"))?;
            assert_eq!(resp2.status(), StatusCode::OK);

            // 3) Omitted `run_draft` preserves legacy open-draft lookup (attempts to run the open draft,
            // failing on its intentionally missing diff rather than silently bypassing it!).
            let legacy = act(&hub, &caller, &json!({ "repo": repo.name, "path": wf_path, "verb": "run" })).await;
            assert!(legacy.is_err(), "omitted run_draft should still target the caller's open draft");

            Ok(())
        })
    }

    #[test]
    fn ship_plumbing_pipelines_sql_joins_live_routability_active_state_and_hear() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub_with(|cfg| cfg.ci.enabled = true).await?;
            let path = crate::ci::hosting::create(&hub, "acme/plumb", "main", None).await?;
            let bare = path.to_string_lossy().into_owned();
            let dir = tempfile::tempdir()?;
            let work = dir.path().join("work");
            let w = work.to_string_lossy().into_owned();
            crate::gitops::run_git(&hub, &["init", "-q", "-b", "main", &w], crate::gitops::LS_REMOTE_TIMEOUT).await?;
            std::fs::create_dir_all(work.join(".github/workflows"))?;
            std::fs::create_dir_all(work.join(".kiln"))?;
            std::fs::write(
                work.join(".github/workflows/ci.yml"),
                "name: GHA CI\non:\n  push:\n    branches: [main]\njobs:\n  linux_job:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo linux\n",
            )?;
            std::fs::write(
                work.join(".github/workflows/mac.yml"),
                "name: Mac CI\non:\n  push:\n    branches: [main]\njobs:\n  mac_job:\n    runs-on: macos-latest\n    steps:\n      - run: echo mac\n",
            )?;
            std::fs::write(
                work.join(".github/workflows/release.yml"),
                "name: GHA Release\non:\n  push:\n    tags: ['v*']\njobs:\n  rel:\n    runs-on: macos-latest\n    steps:\n      - run: echo rel\n",
            )?;
            std::fs::write(
                work.join(".kiln/ci.yaml"),
                "name: Kiln CI\non:\n  push: { branches: [main] }\njobs:\n  rust:\n    runs-on: [baremetal]\n    requires: ['os == linux']\n    steps:\n      - run: echo rust\n",
            )?;
            std::fs::write(
                work.join(".kiln/release.yaml"),
                "name: Kiln Release\non:\n  push: { branches: [main] }\n  tag: { branches: ['v*'] }\njobs:\n  mac:\n    runs-on: macos-latest\n    steps:\n      - run: echo mac\n",
            )?;
            crate::gitops::run_git(&hub, &["-C", &w, "-c", "user.name=T", "-c", "user.email=t@x", "-c", "commit.gpgsign=false", "add", "."], crate::gitops::LS_REMOTE_TIMEOUT).await?;
            crate::gitops::run_git(&hub, &["-C", &w, "-c", "user.name=T", "-c", "user.email=t@x", "-c", "commit.gpgsign=false", "commit", "-qm", "init"], crate::gitops::LS_REMOTE_TIMEOUT).await?;
            crate::gitops::run_git(&hub, &["-C", &w, "tag", "v0.1.0"], crate::gitops::LS_REMOTE_TIMEOUT).await?;
            crate::gitops::run_git(&hub, &["-C", &w, "push", "-q", &bare, "main", "v0.1.0"], crate::gitops::LS_REMOTE_TIMEOUT).await?;
            let sha = String::from_utf8_lossy(&crate::gitops::run_git(&hub, &["-C", &w, "rev-parse", "HEAD"], crate::gitops::LS_REMOTE_TIMEOUT).await?).trim().to_owned();

            let repo = hub
                .store
                .upsert_repo(Repo {
                    id: "plumb-repo".into(),
                    name: "acme/plumb".into(),
                    clone_url: bare,
                    branches: vec!["main".into()],
                    poll_seconds: 60,
                    enabled: true,
                    created_at: 1_700_000_000,
                    last_polled_at: None,
                    last_error: None,
                    mode: "native".into(),
                    default_branch: Some("main".into()),
                    mirror: None,
                })
                .await?;

            // Insert v2 runs with workflow_id = workflow path (no ci_workflows table row with id == path!):
            // - .github/workflows/ci.yml has an active queued+unroutable run
            // - .github/workflows/mac.yml has an older finished matrix run (leg 1 failed 120s, leg 2 succeeded 30s)
            //   plus an active queued (capacity) run, plus a draft run that must be excluded by runs_list/seen_of!
            // - .kiln/ci.yaml has NO runs (must NOT be contaminated by .github/workflows/ci.yml!)
            let unroutable = r#"{"reason":"unroutable","failing":["os == linux","arch == x86_64"]}"#;
            let capacity = r#"{"reason":"capacity","eligible":1,"busy":1}"#;
            let sql = format!(
                "INSERT INTO runs (id, repo_id, number, pipeline, workflow_id, event, branch, sha, message, author, status, created_at, finished_at, attempt, draft) VALUES
                   ('gha-mac-fin', 'plumb-repo', 1, 'mac', '.github/workflows/mac.yml', 'push', 'main', '{sha}', 'init', 'ada', 'failed', 1700000050, 1700000090, 1, NULL),
                   ('gha-ci-1', 'plumb-repo', 2, 'ci', '.github/workflows/ci.yml', 'push', 'main', '{sha}', 'init', 'ada', 'queued', 1700000100, NULL, 1, NULL),
                   ('gha-mac-1', 'plumb-repo', 3, 'mac', '.github/workflows/mac.yml', 'push', 'main', '{sha}', 'init', 'ada', 'queued', 1700000101, NULL, 1, NULL),
                   ('gha-mac-draft', 'plumb-repo', 4, 'mac', '.github/workflows/mac.yml', 'push', 'main', '{sha}', 'draft', 'ada', 'succeeded', 1700000105, 1700000110, 1, 'draft-1');
                 INSERT INTO jobs (id, run_id, key, display, job_id, run_attempt, status, wait_reason, labels, needs, spec, started_at, finished_at) VALUES
                   ('j-mac-m1', 'gha-mac-fin', 'mac_job-1', 'mac_job (1)', 'mac_job', 1, 'failed', NULL, '[]', '[]', '{{}}', 1700000050, 1700000170),
                   ('j-mac-m2', 'gha-mac-fin', 'mac_job-2', 'mac_job (2)', 'mac_job', 1, 'succeeded', NULL, '[]', '[]', '{{}}', 1700000050, 1700000080),
                   ('j-gha-ci', 'gha-ci-1', 'linux_job', 'linux_job', 'linux_job', 1, 'queued', '{unroutable}', '[]', '[]', '{{}}', NULL, NULL),
                   ('j-gha-mac', 'gha-mac-1', 'mac_job', 'mac_job', 'mac_job', 1, 'queued', '{capacity}', '[]', '[]', '{{}}', NULL, NULL),
                   ('j-mac-draft', 'gha-mac-draft', 'mac_job', 'mac_job', 'mac_job', 1, 'succeeded', NULL, '[]', '[]', '{{}}', 1700000105, 1700000110);"
            );
            hub.store.call(move |c| Ok(c.execute_batch(&sql)?)).await?;

            let mk_agent = |name: &str, connected: bool, os: &str, arch: &str, labels: Vec<String>, facts: kiln_ci::facts::RunnerFacts| crate::hub::AgentLive {
                name: name.to_owned(),
                label: None,
                peer: None,
                labels,
                slots: 2,
                hostname: name.to_owned(),
                os: os.to_owned(),
                arch: arch.to_owned(),
                version: "0.0.0-test".to_owned(),
                ephemeral: false,
                connected,
                last_seen: 1_700_000_100,
                enrolled_at: 1_700_000_000,
                running: Vec::new(),
                busy: 0,
                draining: false,
                sample: None,
                sampled_at: None,
                battery: None,
                dropped: Vec::new(),
                dropped_toward: Vec::new(),
                refused: None,
                terminal: false,
                outpost: false,
                exclusive: false,
                held: Vec::new(),
                lost_at: None,
                facts: Some(Box::new(facts)),
                instances: Vec::new(),
                transport: None,
                link: None,
                stale: false,
            };
            // Connect ONE live macOS arm64 runner (with CAP_CI2) and several NON-ELIGIBLE Linux runners
            // (offline, ephemeral pod, 0-slot outpost, pod_executors member) — ALL must be ignored!
            let mac_facts = kiln_ci::facts::RunnerFacts { os: "macos".into(), arch: "aarch64".into(), ..Default::default() };
            hub.put_agent(mk_agent("mac-1", true, "macos", "aarch64", vec!["local".into()], mac_facts));
            let linux_facts = kiln_ci::facts::RunnerFacts { os: "linux".into(), arch: "x86_64".into(), ..Default::default() };
            hub.put_agent(mk_agent("linux-offline", false, "linux", "x86_64", vec!["baremetal".into()], linux_facts.clone()));
            let mut ephem = mk_agent("linux-pod", true, "linux", "x86_64", vec!["baremetal".into()], linux_facts.clone());
            ephem.ephemeral = true;
            hub.put_agent(ephem);
            let mut outpost = mk_agent("linux-outpost", true, "linux", "x86_64", vec!["baremetal".into()], linux_facts.clone());
            outpost.outpost = true;
            outpost.slots = 0;
            hub.put_agent(outpost);
            hub.put_agent(mk_agent("linux-pool-pod", true, "linux", "x86_64", vec!["baremetal".into()], linux_facts));
            hub.pod_executors.update(|m| {
                m.insert("linux-pool-pod".to_owned(), "exec-1".to_owned());
            });
            // Register CAP_CI2 on mac-1 (and even on the ineligible Linux runners) so only eligibility filtering excludes them!
            hub.instances.update(|i| {
                for (peer, name, os, arch) in [(1, "mac-1", "macos", "aarch64"), (2, "linux-pod", "linux", "x86_64"), (3, "linux-outpost", "linux", "x86_64"), (4, "linux-pool-pod", "linux", "x86_64")] {
                    let hello = crate::proto::Hello {
                        protocol: 1,
                        name: name.into(),
                        labels: vec!["local".into()],
                        slots: 2,
                        hostname: name.into(),
                        os: os.into(),
                        arch: arch.into(),
                        version: "0.0.0-test".into(),
                        ephemeral: name == "linux-pod",
                        dedicated_job: None,
                        running: Vec::new(),
                        terminal: false,
                    };
                    i.join(peer, name, hello, 0);
                    i.set_wide(peer, u64::from(crate::proto::CAP_CI2) | u64::from(crate::proto::CAP_ACTIONS));
                }
            });

            // 1) runs_list MUST find v2 run for .github/workflows/ci.yml with Active::Blocked, exclude drafts, and NOT leak to .kiln/ci.yaml!
            let gha_runs = runs_list(&hub, &repo, "main", ".github/workflows/ci.yml").await?;
            assert_eq!(gha_runs.len(), 1, "runs_list must match r.workflow_id == path: {gha_runs:?}");
            assert_eq!(gha_runs.first().map(|r| r.active), Some(Active::Blocked), "unroutable queued run must be Active::Blocked: {gha_runs:?}");
            let mac_runs = runs_list(&hub, &repo, "main", ".github/workflows/mac.yml").await?;
            assert_eq!(mac_runs.len(), 2, "runs_list must exclude draft runs: {mac_runs:?}");
            let kiln_runs = runs_list(&hub, &repo, "main", ".kiln/ci.yaml").await?;
            assert!(kiln_runs.is_empty(), ".kiln/ci.yaml must NOT be contaminated by .github/workflows/ci.yml: {kiln_runs:?}");

            // 1b) seen_of MUST populate active job state & wait_reason without leaking across workflows,
            // exclude draft runs, and merge finished matrix legs worst-wins (Failed > Passed) with max duration!
            let (commit, ctx) = context(&hub, &repo, "main", &sha).await?;
            let gha_ci_wf = commit.workflows.iter().find(|l| l.path == ".github/workflows/ci.yml").and_then(|l| l.workflow.as_ref()).ok_or_else(|| anyhow::anyhow!("missing gha ci wf"))?;
            let gha_seen = seen_of(&hub, &repo, "main", ".github/workflows/ci.yml", gha_ci_wf).await;
            assert_eq!(gha_seen.job_active.get("linux_job"), Some(&Active::Blocked), "seen_of must capture active blocked job: {:?}", gha_seen.job_active);
            assert!(gha_seen.job_blocked.get("linux_job").is_some_and(|m| m.contains("os == linux")), "seen_of must capture wait_reason note: {:?}", gha_seen.job_blocked);
            let gha_mac_wf = commit.workflows.iter().find(|l| l.path == ".github/workflows/mac.yml").and_then(|l| l.workflow.as_ref()).ok_or_else(|| anyhow::anyhow!("missing gha mac wf"))?;
            let mac_seen = seen_of(&hub, &repo, "main", ".github/workflows/mac.yml", gha_mac_wf).await;
            assert_eq!(mac_seen.job_outcome.get("mac_job"), Some(&Outcome::Failed), "matrix failed+succeeded must stay Failed (not clobbered by succeeded leg or draft run): {:?}", mac_seen.job_outcome);
            assert_eq!(mac_seen.job_secs.get("mac_job"), Some(&120), "matrix duration must keep max(120, 30): {:?}", mac_seen.job_secs);

            // 2) Gather rows with live fleet (enable github_workflows = "all" by testing workflow_row / gather).
            let env = Env::read(&hub).await;
            let find_row = |p: &str| {
                commit
                    .workflows
                    .iter()
                    .find(|l| l.path == p)
                    .map(|l| {
                        let mut l = l.clone();
                        l.runs = true;
                        workflow_row(&repo, &l, &ctx, &env, "")
                    })
            };
            let gha_ci = find_row(".github/workflows/ci.yml").ok_or_else(|| anyhow::anyhow!("missing gha ci"))?;
            assert_eq!(gha_ci.standing.pips, ["passed", "blocked", "blocked"], "ubuntu-latest must be unroutable and queued+unroutable active run must show blocked pip: {:?}", gha_ci.standing);
            assert_eq!((gha_ci.standing.stand, gha_ci.standing.word), ("needs_you", "Can't run"));

            let gha_mac = find_row(".github/workflows/mac.yml").ok_or_else(|| anyhow::anyhow!("missing gha mac"))?;
            assert_eq!(gha_mac.standing.pips, ["passed", "passed", "queued"], "macos-latest must be routable on connected mac-1 and capacity-queued run must show queued pip: {:?}", gha_mac.standing);
            assert_eq!((gha_mac.standing.stand, gha_mac.standing.word), ("waiting", "Queued"));

            let kiln_ci = find_row(".kiln/ci.yaml").ok_or_else(|| anyhow::anyhow!("missing kiln ci"))?;
            assert_eq!(kiln_ci.standing.pips.get(2), Some(&"none"), ".kiln/ci.yaml has no runs and must not inherit .github/workflows/ci.yml's run: {:?}", kiln_ci.standing);

            let gha_rel = find_row(".github/workflows/release.yml").ok_or_else(|| anyhow::anyhow!("missing gha release"))?;
            assert_ne!(gha_rel.standing.word, "Released", "regular workflow with matching tag must not stand as Released");
            assert_eq!(gha_rel.facts.released.as_deref(), Some("v0.1.0"));

            let kiln_rel = find_row(".kiln/release.yaml").ok_or_else(|| anyhow::anyhow!("missing kiln release"))?;
            assert_eq!(kiln_rel.facts.released.as_deref(), Some("v0.1.0"), "second push trigger (tag) must match v0.1.0 chip");
            assert_ne!(kiln_rel.standing.word, "Released");

            // Draining mac-1 must make macos-latest unroutable!
            hub.change_agent("mac-1", |a| a.draining = true);
            let env_draining = Env::read(&hub).await;
            let gha_mac_draining = commit
                .workflows
                .iter()
                .find(|l| l.path == ".github/workflows/mac.yml")
                .map(|l| {
                    let mut l = l.clone();
                    l.runs = true;
                    workflow_row(&repo, &l, &ctx, &env_draining, "")
                })
                .ok_or_else(|| anyhow::anyhow!("missing gha mac"))?;
            assert_eq!(gha_mac_draining.standing.pips.get(1), Some(&"blocked"), "draining runner must not count as routable");

            // Blocker #6: a k8s pool when Kubernetes is not enabled must NOT count as routable!
            let k8s_pool = kiln_ci::sched::pools::PoolSpec { name: "k8s-default".into(), executor: "k8s".into(), labels: vec!["k8s".into()], max: Some(4), ..Default::default() }
                .pool()
                .map_err(|e| anyhow::anyhow!(e))?;
            let env_k8s_disabled = Env { pools: vec![k8s_pool.clone()], k8s_enabled: false, rules: env.rules.clone(), views: env.views.clone(), default_runs_on: env.default_runs_on.clone(), firecracker: env.firecracker, shards: env.shards };
            let (_, k8s_wf) = wf::check_model(".kiln/k8s.yaml", "name: k8s\non: push\njobs:\n  j:\n    steps: [{ run: echo hi }]\n", None);
            let k8s_wf = k8s_wf.ok_or_else(|| anyhow::anyhow!("missing k8s wf"))?;
            let (ok, blocked) = workflow_routability(&k8s_wf, ".kiln/k8s.yaml", "acme/plumb", &env_k8s_disabled);
            assert!(!ok, "k8s pool without hub.k8s enabled must be unroutable");
            assert_eq!(blocked.get("j").map(String::as_str), Some("Kubernetes is not enabled"));

            // Round-2 P2 #5: dynamic runs-on `[k8s, "${{ inputs.extra }}"]` with unsatisfiable requires must NOT falsely match the k8s pool!
            let env_k8s_enabled = Env { pools: vec![k8s_pool], k8s_enabled: true, rules: env.rules.clone(), views: env.views.clone(), default_runs_on: env.default_runs_on.clone(), firecracker: env.firecracker, shards: env.shards };
            let (_, dyn_wf) = wf::check_model(
                ".kiln/dyn.yaml",
                "name: dyn\non: workflow_dispatch\njobs:\n  j:\n    runs-on: [k8s, \"${{ inputs.extra }}\"]\n    requires:\n      - os == linux\n    steps: [{ run: echo hi }]\n",
                None,
            );
            let dyn_wf = dyn_wf.ok_or_else(|| anyhow::anyhow!("missing dyn wf"))?;
            let (dyn_ok, dyn_blocked) = workflow_routability(&dyn_wf, ".kiln/dyn.yaml", "acme/plumb", &env_k8s_enabled);
            assert!(!dyn_ok, "dynamic runs-on with unsatisfiable requires must not falsely match k8s pool");
            assert!(dyn_blocked.get("j").is_some_and(|m| m.contains("os == linux")), "expected os == linux block: {dyn_blocked:?}");

            // Round-3 P2 #2: hosted k8s pool with docker == false MUST allow job container: + services:
            // natively, while blocking docker:// steps (both direct and nested in parallel:).
            let (_, k8s_native_wf) = wf::check_model(
                ".kiln/k8s-native.yaml",
                "name: k8s-native\non: push\njobs:\n  j:\n    runs-on: k8s\n    container: alpine:3\n    services:\n      db:\n        image: postgres:16\n    steps: [{ run: echo hi }]\n",
                None,
            );
            let k8s_native_wf = k8s_native_wf.ok_or_else(|| anyhow::anyhow!("missing k8s_native_wf"))?;
            let (native_ok, native_blocked) = workflow_routability(&k8s_native_wf, ".kiln/k8s-native.yaml", "acme/plumb", &env_k8s_enabled);
            assert!(native_ok && native_blocked.is_empty(), "hosted k8s pool without DinD must still route container+services: {native_blocked:?}");

            let (_, k8s_docker_step_wf) = wf::check_model(
                ".kiln/k8s-dind.yaml",
                "name: k8s-dind\non: push\njobs:\n  direct:\n    runs-on: k8s\n    steps: [{ uses: 'docker://alpine:3' }]\n  nested:\n    runs-on: k8s\n    steps:\n      - parallel:\n          - uses: 'docker://alpine:3'\n",
                None,
            );
            let k8s_docker_step_wf = k8s_docker_step_wf.ok_or_else(|| anyhow::anyhow!("missing k8s_docker_step_wf"))?;
            let (dind_ok, dind_blocked) = workflow_routability(&k8s_docker_step_wf, ".kiln/k8s-dind.yaml", "acme/plumb", &env_k8s_enabled);
            assert!(!dind_ok, "docker:// steps on hosted k8s pool without pool.docker must be blocked");
            assert_eq!(dind_blocked.get("direct").map(String::as_str), Some("Pool k8s-default has no Docker sidecar"));
            assert_eq!(dind_blocked.get("nested").map(String::as_str), Some("Pool k8s-default has no Docker sidecar"));

            // Round-2 P2 #6 + Round-3 P2 #3: matrix include with non-scalar auxiliary fields, AND platform injection gated strictly on spec.platforms.is_some()!
            let (_, inc_aux_wf) = wf::check_model(
                ".github/workflows/inc-aux.yml",
                "name: inc-aux\non: push\njobs:\n  j:\n    strategy:\n      matrix:\n        include:\n          - os: ubuntu-latest\n            features: [\"x\"]\n    runs-on: ${{ matrix.os }}\n    steps: [{ run: echo hi }]\n",
                None,
            );
            let inc_aux_wf = inc_aux_wf.ok_or_else(|| anyhow::anyhow!("missing inc_aux_wf"))?;
            let (aux_ok, aux_blocked) = workflow_routability(&inc_aux_wf, ".github/workflows/inc-aux.yml", "acme/plumb", &env);
            assert!(!aux_ok, "include entry with non-scalar auxiliary field must still evaluate scalar os: {aux_blocked:?}");
            assert!(aux_blocked.contains_key("j"), "{aux_blocked:?}");

            // With `platforms:` declared, include `{ platform: linux/arm64 }` injects platform constraint and fails on macOS-only fleet.
            let (_, inc_plat_wf) = wf::check_model(
                ".kiln/inc-plat.yaml",
                "name: inc-plat\non: push\njobs:\n  j:\n    strategy:\n      matrix:\n        platforms: [darwin/arm64]\n        include:\n          - platform: linux/arm64\n    runs-on: local\n    steps: [{ run: echo hi }]\n",
                None,
            );
            let inc_plat_wf = inc_plat_wf.ok_or_else(|| anyhow::anyhow!("missing inc_plat_wf"))?;
            let (plat_ok, plat_blocked) = workflow_routability(&inc_plat_wf, ".kiln/inc-plat.yaml", "acme/plumb", &env);
            assert!(!plat_ok, "include entry with platform: linux/arm64 under platforms: must inject platform requirement and fail on macOS-only fleet");
            assert!(plat_blocked.get("j").is_some_and(|m| m.contains("linux") && m.contains("aarch64")), "{plat_blocked:?}");

            // Without `platforms:` (plain GHA matrix axis named `platform`), include `{ platform: linux/arm64 }` on `runs-on: macos-latest` MUST stay routable!
            let (_, plain_plat_wf) = wf::check_model(
                ".github/workflows/plain-plat.yml",
                "name: plain-plat\non: push\njobs:\n  j:\n    strategy:\n      matrix:\n        include:\n          - platform: linux/arm64\n    runs-on: macos-latest\n    steps: [{ run: echo hi }]\n",
                None,
            );
            let plain_plat_wf = plain_plat_wf.ok_or_else(|| anyhow::anyhow!("missing plain_plat_wf"))?;
            let (plain_ok, plain_blocked) = workflow_routability(&plain_plat_wf, ".github/workflows/plain-plat.yml", "acme/plumb", &env);
            assert!(plain_ok && plain_blocked.is_empty(), "plain matrix axis named platform without spec.platforms must NOT inject platform constraint: {plain_blocked:?}");

            // Round-4 P3: dynamic `platforms: ${{ inputs.p }}` + 2 include platforms must yield independent combos (never fusing contradictory requirements).
            let (_, dyn_plat_wf) = wf::check_model(
                ".kiln/dyn-plat.yaml",
                "name: dyn-plat\non: workflow_dispatch\njobs:\n  j:\n    strategy:\n      matrix:\n        platforms: ${{ inputs.p }}\n        include:\n          - platform: linux/arm64\n          - platform: darwin/arm64\n    runs-on: local\n    steps: [{ run: echo hi }]\n",
                None,
            );
            let dyn_plat_job = dyn_plat_wf.as_ref().and_then(|w| w.jobs.first()).ok_or_else(|| anyhow::anyhow!("missing dyn_plat_job"))?;
            let dyn_combos = static_matrix_combos(dyn_plat_job);
            assert!(dyn_combos.iter().all(|(_, reqs)| reqs.len() <= 1), "include platforms under dynamic platforms: must stay independent: {dyn_combos:?}");
            assert!(dyn_combos.iter().any(|(_, reqs)| reqs.iter().any(|r| r.contains("linux") && r.contains("aarch64"))), "{dyn_combos:?}");
            assert!(dyn_combos.iter().any(|(_, reqs)| reqs.iter().any(|r| r.contains("macos") && r.contains("aarch64"))), "{dyn_combos:?}");

            // Round-3 P2 #4: stale older unfinished run behind a newer finished run must NOT leak into seen_of!
            let sql_stale = format!(
                "INSERT INTO runs (id, repo_id, number, pipeline, workflow_id, event, branch, sha, message, author, status, created_at, finished_at, attempt, draft) VALUES
                   ('gha-ci-new-fin', 'plumb-repo', 9, 'ci', '.github/workflows/ci.yml', 'push', 'main', '{sha}', 'fixed', 'ada', 'succeeded', 1700000200, 1700000250, 1, NULL);
                 INSERT INTO jobs (id, run_id, key, display, job_id, run_attempt, status, wait_reason, labels, needs, spec, started_at, finished_at) VALUES
                   ('j-gha-ci-fin', 'gha-ci-new-fin', 'linux_job', 'linux_job', 'linux_job', 1, 'succeeded', NULL, '[]', '[]', '{{}}', 1700000200, 1700000240);"
            );
            hub.store.call(move |c| Ok(c.execute_batch(&sql_stale)?)).await?;
            let ci_seen_after = seen_of(&hub, &repo, "main", ".github/workflows/ci.yml", gha_ci_wf).await;
            assert!(ci_seen_after.job_active.is_empty(), "older unfinished gha-ci-1 behind newer finished gha-ci-new-fin must not leak into job_active: {:?}", ci_seen_after.job_active);
            assert!(ci_seen_after.job_blocked.is_empty(), "older blocked gha-ci-1 behind newer finished gha-ci-new-fin must not leak into job_blocked: {:?}", ci_seen_after.job_blocked);
            assert_eq!(ci_seen_after.job_outcome.get("linux_job"), Some(&Outcome::Passed));

            // 3) Model::hear must invalidate all on agent/runner.offline events and unknown job run_id!
            let m = Model::default();
            let mut runs_map = HashMap::new();
            assert!(m.hear(r#"{"type":"agent","agent":{"name":"mac-1"}}"#, &mut runs_map), "agent event must trigger refresh");
            assert!(m.all.swap(false, Ordering::AcqRel), "agent event must set all=true");
            assert!(m.hear(r#"{"type":"runner.offline","runner":{"name":"mac-1"}}"#, &mut runs_map), "runner.offline must trigger refresh");
            assert!(m.all.swap(false, Ordering::AcqRel), "runner.offline must set all=true");
            assert!(m.hear(r#"{"type":"job","job":{"run_id":"pre-restart-run"}}"#, &mut runs_map), "unknown run_id job frame must trigger refresh");
            assert!(m.all.swap(false, Ordering::AcqRel), "unknown run_id job frame must set all=true");

            Ok(())
        })
    }
}
