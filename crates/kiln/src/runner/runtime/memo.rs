//! Step reuse on the runner (docs/ci.md W24-R07): a step that says `memo:` is made a unit before it
//! runs (`kiln_ci::work::memo`), which the server's work ledger keys and looks up on its one path
//! (W24-R30; `/_kiln/work/v1/`, `crate::ci::services::memo`) with the leg's runtime token, as
//! `kiln/cache@v1` reaches the server's cache (`runner::cache`). A hit isn't run: the server gives
//! the step its source's log, summary, annotations and test reports, and here its outputs, the
//! variables it set, what it put on `PATH` and its `run.env` lines are replayed; the files it kept
//! (`memo.outputs`) are put in place only once a later step runs. A miss runs, and a success is
//! kept: its files as a tree in the content store, then its result. A failure, a cancellation or a
//! timeout never is. Each memo step says in its log which of these it was, and why.
//!
//! Only the leg's own steps are keyed: a background step or a composite action's step runs as any
//! other, but what earlier hits left is put in place before it does.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Command;
use std::time::{Duration, Instant};

use futures::FutureExt as _;
use kiln_ci::runner::envfiles::{self, PrependPath};
use kiln_ci::wf::ir::Step;
use kiln_ci::wire::Conclusion;
use kiln_ci::work::key::{self, PathSet, Platform, Read, Unit};
use kiln_ci::work::memo::{self, Definition, Digest, Entry, Facts, Memo, Replay, Tree};
use serde_json::{Value, json};

use super::{Leg, State};

/// The largest tree a step's files make, and the most bytes they hold.
const MAX_TREE: u64 = 64 << 20;
const MAX_BYTES: u64 = 16 << 30;
/// Files up to this size are fetched whole.
const WHOLE: u64 = 8 << 20;
/// Uploads and downloads at once (a batch of `join_all`, well under the 30 it polls with the task's
/// own waker).
const AT_ONCE: usize = 4;
/// Digests one `missing` asks about (the server takes up to 200,000).
const ASK_AT_ONCE: usize = 100_000;
/// Upper bound on how long a sampled background 2% audit re-execution may run (AD-2 Round-2 Blocker #2).
const AUDIT_MAX_TIMEOUT: Duration = Duration::from_secs(300);

/// A request under way, boxed so a batch of them is [`Send`].
type Call<'a> = Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>>;

/// Runs a batch of calls together; the first error is theirs. `join_all`, not `buffer_unordered`:
/// hyper-rt's sockets know the task polling them by its waker, which `FuturesUnordered` replaces
/// with one of its own (`cd::live`'s `bounded` says more).
async fn together(calls: Vec<Call<'_>>) -> anyhow::Result<()> {
    futures::future::join_all(calls).await.into_iter().collect()
}

/// Builds the host version-probe [`Command`] with missing login-shell vars, job/step `env`, and
/// `PATH = path`, matching [`Leg::exec`] so shims (`rustup`, `mise`, `asdf`, …) resolve the same
/// toolchain version that the step will execute.
fn probe_command_with(
    tool: &str,
    path: &str,
    wd: &Path,
    step_env: &BTreeMap<String, String>,
    login_env: Option<&[(String, String)]>,
    login_path: &str,
    is_set: impl FnMut(&str) -> bool,
) -> Command {
    // The program as the step's `PATH` finds it; else where a login shell's `PATH`, or the usual
    // toolchain folders, have it (a launchd service's `PATH` has none of them, and a step that
    // adds them to its own `PATH` does so in its script).
    let home = crate::os::home_dir();
    let usual = [home.join(".cargo/bin"), PathBuf::from("/opt/homebrew/bin"), PathBuf::from("/usr/local/bin")];
    let found = std::env::split_paths(path)
        .chain(std::env::split_paths(login_path))
        .chain(usual)
        .flat_map(|d| [d.join(tool), d.join(format!("{tool}.exe"))])
        .find(|p| p.is_file());
    let mut c = Command::new(found.as_deref().unwrap_or_else(|| Path::new(tool)));
    if let Some(login) = login_env {
        for (k, v) in super::missing_host_login_env_with(login, step_env, is_set) {
            c.env(k, v);
        }
    }
    c.args(memo::version_args(tool)).current_dir(wd).envs(step_env).env("PATH", path);
    c
}

/// What `tool` says of its version (W28-R71: `rustc -vV`, else `--version`), run where the step
/// runs with the step's `PATH`, missing login-shell environment, and job/step `env`; why not when
/// it can't be asked.
async fn probe(tool: &str, path: &str, wd: &Path, step_env: &BTreeMap<String, String>) -> Result<String, String> {
    let login_path = crate::reach::serve::login_path().unwrap_or_default();
    let login_env = crate::reach::serve::login_said();
    let c = probe_command_with(tool, path, wd, step_env, login_env.as_deref(), &login_path, |k| std::env::var_os(k).is_some());
    match crate::proc::output(c, crate::proc::VERSION_WITHIN).await {
        Ok(o) if o.status.success() => Ok(String::from_utf8_lossy(&o.stdout).into_owned()),
        Ok(o) => Err(format!("`{tool}` didn't say its version: {}", String::from_utf8_lossy(&o.stderr).trim())),
        Err(e) => Err(format!("`{tool}` couldn't be asked its version: {e:#}")),
    }
}

/// Merges missing host login-shell variables that affect memo keys (`TOOLCHAIN_ENV` or explicitly
/// declared in `memo.env`) into `all`, preserving precedence (`step_env` > `self.env_vars` >
/// runner process `std::env` > login shell) and omitting login vars on container runs.
fn merge_host_memo_login_env(
    all: &mut BTreeMap<String, String>,
    in_container: bool,
    login: Option<&[(String, String)]>,
    memo_env: &[String],
    step_env: &BTreeMap<String, String>,
    is_set: impl FnMut(&str) -> bool,
) {
    if in_container {
        return;
    }
    let Some(login) = login else { return };
    for (k, v) in super::missing_host_login_env_with(login, step_env, is_set) {
        if toolchain_var(k) || memo_env.iter().any(|e| e == k) {
            all.entry(k.to_owned()).or_insert_with(|| v.to_owned());
        }
    }
}

/// What a request sends: bytes, or a file read as it goes.
enum Body {
    Bytes(Vec<u8>),
    File(PathBuf),
}

/// `git` in the workspace: what it printed, when it succeeded.
async fn git_out(ws: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let mut c = Command::new("git");
    c.args(["-c", "safe.directory=*", "-C"]).arg(ws).args(args).env("GIT_TERMINAL_PROMPT", "0").env("GIT_OPTIONAL_LOCKS", "0");
    match crate::proc::output(c, Duration::from_secs(300)).await {
        Ok(o) if o.status.success() => Some(o.stdout),
        _ => None,
    }
}

/// Shared leg-lifetime guard held behind `Arc` on [`Chain`]: clones of `State` (for `background:`
/// and `parallel:` steps) keep the guard alive until the final `Chain` drops at leg exit, at which
/// point any still-running background audit is cancelled and active-leg chunk leases are released
/// (P1 #5).
struct LegMemoGuard {
    pin_id: String,
    audit_stop: crate::rt::Shutdown,
}

impl std::fmt::Debug for LegMemoGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LegMemoGuard")
            .field("pin_id", &self.pin_id)
            .field("cancelled", &self.audit_stop.is_cancelled())
            .finish()
    }
}

impl Drop for LegMemoGuard {
    fn drop(&mut self) {
        self.audit_stop.cancel();
        crate::runner::cache::release_leg_chunks(&self.pin_id);
    }
}

/// What a leg keeps of its memo steps (W24-R03, R07).
#[derive(Debug, Clone, Default)]
pub(super) struct Chain {
    /// What earlier memo steps left, as later steps' keys take it: `step.<n>` to its [`Replay`]'s
    /// digest, or to how it ended when nothing was kept.
    upstream: BTreeMap<String, String>,
    /// Their `memo.outputs`: no later step's inputs read these from the workspace WHILE intact
    /// against `output_digests` (if an intervening non-memo step mutates them, they re-enter
    /// inputs so downstream keys invalidate; AD-2 Blocker #13).
    outputs: Vec<String>,
    /// Recorded file snapshots per prior memo output root (`root -> { rel_path -> digest_or_link }`)
    /// used to detect intervening non-memo mutations before excluding prior outputs.
    output_digests: BTreeMap<String, BTreeMap<String, String>>,
    /// Hits whose files aren't in place yet, oldest first.
    pending: VecDeque<Pending>,
    /// The variables the leg had as its first step began (kiln's and the workflow's): those earlier
    /// steps set besides them are a key's too.
    base: Option<BTreeSet<String>>,
    /// Why memo steps run without the ledger, once the server said it has none.
    off: Option<String>,
    /// Memo steps that left a result, by their own key, for portable steps' keys (W28-R70).
    earlier: Vec<memo::Earlier>,
    /// Shared leg-lifetime guard pinning active-leg chunks and cancelling background audits when
    /// the final `Chain` clone drops at leg exit (P1 #5).
    leg_guard: Option<std::sync::Arc<LegMemoGuard>>,
}

impl Chain {
    fn ensure_leg_guard(&mut self, job_id: &str) -> std::sync::Arc<LegMemoGuard> {
        std::sync::Arc::clone(self.leg_guard.get_or_insert_with(|| {
            std::sync::Arc::new(LegMemoGuard {
                pin_id: format!("memo-leg-{job_id}"),
                audit_stop: crate::rt::Shutdown::new(),
            })
        }))
    }
}

#[derive(Debug, Clone)]
struct Pending {
    tree: Digest,
    /// `run #3 (<id>)`.
    from: String,
    /// Declared `memo.outputs` roots associated with this tree (for post-materialization digest snapshots).
    outputs: Vec<String>,
}

/// Sampled 2% stochastic background audit job triggered on a cache hit (AD-2 Round-2 Blocker #2; P1 #5).
struct AuditJob {
    unit: Unit,
    reads: PathSet,
    step: u32,
    script: String,
    shell: Option<String>,
    wd_rel: PathBuf,
    /// Original live workspace path so audit outputs/env/path normalize `clone_ws -> orig_ws`.
    orig_ws: PathBuf,
    /// Full step execution environment (merged with `env_vars`, `gh_env`, `leg_path`, `KILN_LEG`)
    /// before workspace vars, temp vars, command files, and live tokens are isolated for `_audit/<id>`.
    env: BTreeMap<String, String>,
    /// Leg's `st.env` prior to this step (for exact `memo_keep` env-diff parity).
    base_env: BTreeMap<String, String>,
    /// Leg's `st.path` prior to this step (for exact `memo_keep` `PrependPath` diff parity).
    base_path: PrependPath,
    /// Original leg temp dir so `TMPDIR`/`TEMP`/`TMP` matching it redirect to `_audit/<id>/tmp`
    /// and parsed audit outputs normalize `audit_tmp -> orig_temp`.
    orig_temp: PathBuf,
    /// Snapshot of the leg's secret masker (updated in-audit on `::add-mask::`) so no masked
    /// secret is ever POSTed to `/_kiln/work/v1/audit` (P1 #5).
    masker: kiln_ci::runner::mask::Masker,
    /// Ephemeral leg tokens (`github_token`, `runtime_token`, `id_token_request_token`) blanked
    /// in the audit subprocess and stripped in `audit_secret_in` parity checks.
    own_tokens: Vec<String>,
    outputs: Vec<String>,
    /// Bounded timeout for the audit subprocess (capped to `AUDIT_MAX_TIMEOUT` and step/job deadline).
    timeout: Duration,
}

/// RAII cleanup guard ensuring `<work_dir>/_audit/<id>` is registered in `workspaces::IN_USE` +
/// flocked while active (so `workspaces::sweep` never deletes an active audit dir) and
/// unconditionally removed on completion, error, cancellation, timeout, or task drop
/// (AD-2 Round-2 Blocker #2; P1 #5).
struct AuditDirGuard {
    dir: Option<PathBuf>,
}

impl AuditDirGuard {
    fn new(dir: PathBuf) -> Self {
        Self { dir: Some(dir) }
    }

    async fn cleanup(mut self) {
        if let Some(dir) = self.dir.take() {
            let _ = crate::rt::blocking(move || crate::runner::workspaces::release_audit(&dir)).await;
        }
    }
}

impl Drop for AuditDirGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.dir.take() {
            crate::runner::workspaces::release_audit(&dir);
        }
    }
}

/// Synchronously O(1) CoW-snapshotted audit workspace ready for async background execution.
struct StagedAudit {
    guard: AuditDirGuard,
    clone_ws: PathBuf,
    audit_tmp: PathBuf,
    audit_cmd: PathBuf,
    job: AuditJob,
}

/// What a step is to do, looked up.
pub(super) enum Prepared {
    /// Recorded before: replay it.
    Hit(Box<Hit>),
    /// Run it: keyed, its success is kept.
    Run(Option<Box<Keyed>>),
    /// It can't run: what an earlier hit left couldn't be put in place.
    Fail(String),
}

/// A memo step that runs, and the leg as it found it, to tell what it changed.
pub(super) struct Keyed {
    /// Its unit, as the server's ledger keys it (W24-R30).
    unit: Unit,
    /// Observed workspace path-set (including `.gitignore`d files) bound into the strong key (AD-2).
    reads: PathSet,
    /// The lease it executes under, other legs' identical steps waiting on it (W28-R72), and what
    /// renews it while it runs.
    lease: Option<String>,
    renewal: Option<Renewal>,
    memo: Memo,
    started: Instant,
    env: BTreeMap<String, String>,
    path: Vec<String>,
    run_env: usize,
    masks: usize,
}

/// A recorded success for a step's key.
pub(super) struct Hit {
    key: String,
    /// The step's own weak key, as portable steps after it name it (W28-R70).
    weak: String,
    replay: Replay,
    memo: Memo,
    source: Value,
    /// The class it was found in, when through equivalence rather than its own key (W24-R30).
    class: Option<String>,
    /// Nondeterminism / audit warning surfaced by the server (AD-2).
    warning: Option<String>,
    /// Background 2% stochastic re-execution job when `audit_sample == true` (AD-2 Blocker #7).
    audit_job: Option<AuditJob>,
}

/// Renews a lease every quarter of its life while the step runs (W28-R72); dropped, it stops.
pub(super) struct Renewal {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for Renewal {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// How often a lease is renewed: a quarter of its life.
const RENEW_EVERY: Duration = Duration::from_millis(kiln_ci::work::flight::LEASE_TTL_MS.unsigned_abs() / 4);

fn short(key: &str) -> &str {
    key.get(..12).unwrap_or(key)
}

/// What the server said: its services put it in `message`, its routes' errors in `error` (an older
/// server's `not found` among them).
fn said(v: &Value) -> String {
    v.get("message").or_else(|| v.get("error")).and_then(Value::as_str).unwrap_or("no reason given").to_owned()
}

/// Whether `name` is a variable a toolchain reads ([`memo::TOOLCHAIN_ENV`]).
fn toolchain_var(name: &str) -> bool {
    memo::TOOLCHAIN_ENV.iter().any(|t| t.strip_suffix('*').map_or(*t == name, |prefix| name.starts_with(prefix)))
}

impl Leg {
    /// `/_kiln/work/v1/<what>`, as this leg reaches the server.
    fn work_url(&self, what: &str) -> String {
        format!("{}/_kiln/work/v1/{what}", crate::runner::artifacts::Service::origin_of(&self.a.runtime.results_url))
    }

    pub(super) async fn work_post(&self, what: &str, body: &Value, wait: Duration) -> anyhow::Result<(u16, Value)> {
        let resp = self.http.post(&self.work_url(what)).bearer(&self.a.runtime.runtime_token).json(body).timeout(wait).send().await?;
        let status = resp.status();
        let v = if status == 204 { Value::Null } else { resp.json(64 << 20).await.unwrap_or_default() };
        Ok((status, v))
    }

    /// Whether `text` holds a secret: anything the leg masks but kiln's own tokens for it, which
    /// every step gets and no key keeps (W24-R05).
    fn memo_secret_in(&self, st: &State, text: &str) -> bool {
        let rt = &self.a.runtime;
        let own = [Some(&rt.github_token), Some(&rt.runtime_token), rt.id_token_request_token.as_ref()];
        let t = own.into_iter().flatten().filter(|x| !x.is_empty()).fold(text.to_owned(), |t, x| t.replace(x.as_str(), ""));
        st.masker.mask(&t) != t
    }

    /// Before a step runs (W24-R07): a memo step's key looked up, a hit to replay; else whatever
    /// earlier hits left put in place, as the step may read it.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn memo_prepare(&self, st: &mut State, idx: u32, step: &Step, nested: bool, env: &BTreeMap<String, String>, wd: &Path, shell: Option<&str>, script: Option<&str>, with: &BTreeMap<String, String>, wait_until: Instant) -> Prepared {
        if nested {
            return Prepared::Run(None);
        }
        if st.memo.base.is_none() {
            st.memo.base = Some(st.env.keys().cloned().collect());
        }
        let memo = match step.kiln.memo.as_ref().map(Memo::from_yval) {
            None | Some(Ok(None)) => None,
            Some(Ok(Some(m))) => Some(m),
            Some(Err(e)) => {
                self.annotate(idx, "warning", &format!("memo: {e}: the step runs as any other")).await;
                None
            }
        };
        let mut keyed = None;
        if let Some(m) = memo {
            if let Some(why) = st.memo.off.clone() {
                self.note(idx, &format!("memo: {why}: the step runs")).await;
            } else if st.stop.is_some() {
                self.note(idx, "memo: a background step runs as any other: only the leg's own steps are reused (docs/ci.md W24-R07)").await;
            } else if !usize::try_from(idx).is_ok_and(|i| i < self.a.steps.len()) {
                // Its log's index is past the job's steps: a step rerun in place (W17-R04).
                self.note(idx, "memo: a step rerun in place runs as any other, and isn't kept (docs/ci.md W24-R07)").await;
            } else {
                match self.memo_key(st, step, &m, env, wd, shell, script, with).await {
                    Err(why) => self.note(idx, &format!("memo: {why}: the step runs")).await,
                    Ok((unit, reads)) => {
                        // The ledger keys the unit on its one path (W24-R30); its weak key names it here.
                        let weak = key::weak(&unit);
                        // A miss is a turn among the legs that reach the same step now (W28-R72): one
                        // executes it, the others wait for it (W28-R75), as long as the job may.
                        let ask = json!({ "unit": unit, "step": idx, "max_age": m.max_age, "flight": true, "reads": reads });
                        let mut answer = self.work_post("lookup", &ask, Duration::from_secs(60)).await;
                        let mut waited: Option<(String, Instant)> = None;
                        while let Ok((202, v)) = &answer {
                            let said = v.pointer("/in_flight/said").and_then(Value::as_str).unwrap_or("another leg's step").to_owned();
                            if waited.as_ref().is_none_or(|(w, _)| *w != said) {
                                let turn = v.pointer("/in_flight/turn").and_then(Value::as_bool).unwrap_or(false);
                                let why = if turn { format!("waiting for {said} to take its turn at the same work, ahead of this one") } else { format!("waiting on {said}: the same work in flight") };
                                self.note(idx, &format!("memo: {why} (key {})", short(&weak.hex()))).await;
                                waited = Some((said, waited.map_or_else(Instant::now, |(_, t)| t)));
                            }
                            if Instant::now() >= wait_until {
                                self.note(idx, "memo: the job's time ran out waiting for the same work in flight: the step runs").await;
                                answer = Ok((204, Value::Null));
                                break;
                            }
                            answer = self.work_post("wait", &ask, Duration::from_secs(60)).await;
                        }
                        if let Some((said, since)) = &waited {
                            self.note(idx, &format!("memo: waited {:.1} s on {said}", since.elapsed().as_secs_f64())).await;
                        }
                        let mut lease = None;
                        match answer {
                            Ok((200, v)) => {
                                let replay = serde_json::from_value::<BTreeMap<String, String>>(v.get("outputs").cloned().unwrap_or_default()).map_err(|e| e.to_string()).and_then(|o| Replay::decode(&o));
                                match replay {
                                    Ok(replay) => {
                                        let key = v.get("key").and_then(Value::as_str).unwrap_or_default().to_owned();
                                        let (warning, audit_sample, throwaway_clone) = parse_lookup_hit_meta(&v);
                                        if let Some(tree) = &replay.files {
                                            let guard = st.memo.ensure_leg_guard(&self.a.job_id);
                                            crate::runner::cache::pin_leg_chunks(&guard.pin_id, std::slice::from_ref(&tree.hash));
                                        }
                                        let is_host = st.containers.as_ref().is_none_or(|c| c.job.is_none())
                                            && matches!(self.a.executor.kind.as_str(), "" | "host")
                                            && step.kiln.tests.is_none()
                                            && step.uses.is_none();
                                        let audit_job = if audit_sample && !throwaway_clone {
                                            script.and_then(|sc| {
                                                // Merge full leg env + gh_env + leg_path BEFORE calling
                                                // `audit_step_eligible` so workspace-bearing vars from
                                                // `env_vars(st)` are checked accurately (P1 #5).
                                                let mut audit_env = env.clone();
                                                for (k, v) in self.env_vars(st) {
                                                    audit_env.entry(k).or_insert(v);
                                                }
                                                super::gh_env(&mut audit_env, &self.a.runtime.github_token, &self.a.runtime.facade_url);
                                                audit_env.insert("KILN_LEG".into(), self.a.job_id.clone());
                                                audit_env.insert("PATH".into(), super::leg_path(st, audit_env.get("PATH").map(String::as_str)));
                                                let wd_rel = audit_step_eligible(is_host, st.memo.pending.is_empty(), &st.layout.workspace, wd, sc, &audit_env)?;
                                                let timeout = wait_until.saturating_duration_since(Instant::now()).min(AUDIT_MAX_TIMEOUT).max(Duration::from_secs(1));
                                                let rt = &self.a.runtime;
                                                let own_tokens: Vec<String> = [Some(&rt.github_token), Some(&rt.runtime_token), rt.id_token_request_token.as_ref()]
                                                    .into_iter()
                                                    .flatten()
                                                    .filter(|t| !t.is_empty())
                                                    .cloned()
                                                    .collect();
                                                Some(AuditJob {
                                                    unit: unit.clone(),
                                                    reads: reads.clone(),
                                                    step: idx,
                                                    script: sc.to_owned(),
                                                    shell: shell.map(str::to_owned),
                                                    wd_rel,
                                                    orig_ws: st.layout.workspace.clone(),
                                                    env: audit_env,
                                                    base_env: st.env.clone(),
                                                    base_path: st.path.clone(),
                                                    orig_temp: st.layout.temp.clone(),
                                                    masker: st.masker.clone(),
                                                    own_tokens,
                                                    outputs: m.outputs.clone(),
                                                    timeout,
                                                })
                                            })
                                        } else {
                                            None
                                        };
                                        return Prepared::Hit(Box::new(Hit {
                                            key,
                                            weak: weak.hex(),
                                            replay,
                                            memo: m,
                                            source: v.get("source").cloned().unwrap_or_default(),
                                            class: v.get("class").and_then(Value::as_str).map(str::to_owned),
                                            warning,
                                            audit_job,
                                        }));
                                    }
                                    Err(e) => self.note(idx, &format!("memo: the recorded result doesn't read ({e}): the step runs")).await,
                                }
                            }
                            Ok((201, v)) => {
                                lease = v.get("lease").and_then(Value::as_str).map(str::to_owned);
                                self.note(idx, &format!("memo: no earlier success with these inputs (key {}): the step runs, and the same step elsewhere waits on it", short(&weak.hex()))).await;
                            }
                            Ok((204, _)) => self.note(idx, &format!("memo: no earlier success with these inputs (key {}): the step runs", short(&weak.hex()))).await,
                            Ok((404, v)) if said(&v) == "not found" => {
                                st.memo.off = Some("the server keeps no steps' results (it's older than docs/ci.md W24-R07)".into());
                                self.note(idx, "memo: the server keeps no steps' results (it's older than docs/ci.md W24-R07): the step runs").await;
                            }
                            Ok((status, v)) => self.note(idx, &format!("memo: the lookup failed (HTTP {status}: {}): the step runs", said(&v))).await,
                            Err(e) => self.note(idx, &format!("memo: the work ledger couldn't be reached ({e:#}): the step runs")).await,
                        }
                        if st.memo.off.is_none() {
                            let renewal = lease.clone().map(|l| self.renew_while_running(l));
                            keyed = Some(Box::new(Keyed { unit, reads, lease, renewal, memo: m, started: Instant::now(), env: st.env.clone(), path: st.path.entries().to_vec(), run_env: st.run_env.len(), masks: st.masks_added.len() }));
                        }
                    }
                }
            }
        }
        match self.memo_materialize(st, idx).await {
            Ok(()) => Prepared::Run(keyed),
            Err(e) => {
                if let Some(l) = keyed.and_then(|k| k.lease) {
                    self.release(&l).await;
                }
                Prepared::Fail(e)
            }
        }
    }

    /// Renews `lease` until the step ends (W28-R72): its waiters wait as long as it runs, and take
    /// their turn within a lease's life if its runner is lost.
    #[allow(clippy::disallowed_methods)] // (d) a memo's lease renewed every RENEW_EVERY
    fn renew_while_running(&self, lease: String) -> Renewal {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (flag, http, url, token) = (std::sync::Arc::clone(&stop), std::sync::Arc::clone(&self.http), self.work_url("renew"), self.a.runtime.runtime_token.clone());
        crate::rt::spawn(async move {
            loop {
                crate::rt::sleep(RENEW_EVERY).await;
                if flag.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                let held = match http.post(&url).bearer(&token).json(&json!({ "lease": lease })).timeout(Duration::from_secs(30)).send().await {
                    Ok(r) if r.status() == 200 => r.json(1 << 16).await.ok().and_then(|v: Value| v.get("held").and_then(Value::as_bool)).unwrap_or(true),
                    _ => true,
                };
                if !held {
                    tracing::debug!(lease, "a step's lease lapsed while it ran: another leg may run it too");
                    return;
                }
            }
        });
        Renewal { stop }
    }

    /// Lets a lease go without a success, so the next leg waiting takes its turn (W28-R73).
    async fn release(&self, lease: &str) {
        if let Err(e) = self.work_post("release", &json!({ "lease": lease }), Duration::from_secs(30)).await {
            tracing::debug!(lease, error = %format!("{e:#}"), "a step's lease couldn't be let go: it lapses");
        }
    }

    /// The step's unit (W24-R01), which the server's ledger keys (W24-R30): the step evaluated, the
    /// environment the rules keep, the platform, its inputs' git trees, what came before it and its
    /// trust. Why not, when it can't be keyed: it receives secrets (W24-R05), or its inputs can't be
    /// known.
    #[allow(clippy::too_many_arguments)]
    async fn memo_key(&self, st: &State, step: &Step, m: &Memo, env: &BTreeMap<String, String>, wd: &Path, shell: Option<&str>, script: Option<&str>, with: &BTreeMap<String, String>) -> Result<(Unit, PathSet), String> {
        let a = &self.a;
        if !step.kiln.with_secrets.is_empty() || step.uses.as_ref().and_then(|u| a.actions.get(u)).is_some_and(|x| !x.secrets.is_empty()) {
            return Err("it's given secrets, so it isn't reused (W24-R05's `memo.secrets: hmac` isn't built yet)".into());
        }
        if !step.kiln.integrations.is_empty() {
            return Err("it authenticates to integrations, so it isn't reused (W24-R05)".into());
        }
        if step.uses.as_deref().is_some_and(|u| u.starts_with("docker://") && !u.contains("@sha256:")) {
            return Err("its image is named by a tag, which may move, so it isn't reused: name it by digest (`docker://image@sha256:…`)".into());
        }
        let (l, rt) = (&st.layout, &a.runtime);
        // The leg's own paths and its own tokens, as names: every leg has its own, and they don't
        // change what the step does (W24-R05).
        let mut places = vec![(l.workspace.to_string_lossy().into_owned(), "workspace"), (l.temp.to_string_lossy().into_owned(), "temp"), (l.tool_cache.to_string_lossy().into_owned(), "tools"), (l.runner_workspace.to_string_lossy().into_owned(), "runner")];
        places.extend([(rt.github_token.clone(), "github.token"), (rt.runtime_token.clone(), "runtime.token")]);
        let un = |s: &str| memo::unplaced(s, &places);
        let working_directory = wd.strip_prefix(&l.workspace).map(|p| p.to_string_lossy().replace('\\', "/")).unwrap_or_else(|_| un(&wd.to_string_lossy()));
        let definition = Definition {
            uses: step.uses.clone(),
            pin: step.uses.as_ref().and_then(|u| a.actions.get(u)).map(|r| format!("{}@{}:{}", r.repo, r.sha, r.path)),
            run: script.map(un),
            shell: shell.map(un),
            with: with.iter().map(|(k, v)| (k.clone(), un(v))).collect(),
            env: step.env.iter().filter_map(|(k, _)| env.get(k).map(|v| (k.clone(), un(v)))).collect(),
            working_directory,
            test_results: step.kiln.test_results.as_ref().and_then(|t| serde_json::to_string(t).ok()),
            outputs: m.outputs.clone(),
        };
        // What the step gets: the runner's toolchain variables, missing host login-shell variables
        // (matching `Leg::exec`), kiln's and GitHub's, the job's and its own.
        let in_container = st.containers.as_ref().is_some_and(|c| c.job.is_some());
        let mut step_env = self.env_vars(st);
        step_env.extend(env.iter().map(|(k, v)| (k.clone(), v.clone())));
        let mut all: BTreeMap<String, String> = std::env::vars().filter(|(k, _)| toolchain_var(k)).collect();
        let login_env = (!in_container).then(crate::reach::serve::login_said).flatten();
        merge_host_memo_login_env(&mut all, in_container, login_env.as_deref(), &m.env, &step_env, |k| std::env::var_os(k).is_some());
        all.extend(step_env.iter().map(|(k, v)| (k.clone(), v.clone())));
        let text = serde_json::to_string(&(script, shell, with, &definition.env)).unwrap_or_default();
        if self.memo_secret_in(st, &text) || all.iter().any(|(k, v)| !key::per_run(k) && self.memo_secret_in(st, v)) {
            return Err("it receives a secret, so it isn't reused (W24-R05's `memo.secrets: hmac` isn't built yet)".into());
        }
        let all: BTreeMap<String, String> = all.into_iter().map(|(k, v)| (k, un(&v))).collect();
        let base = st.memo.base.clone().unwrap_or_default();
        let mut declared: BTreeSet<String> = a.workflow_env.iter().chain(a.job_env.iter()).chain(step.env.iter()).map(|(k, _)| k.clone()).collect();
        declared.extend(a.env_from.iter().map(|(k, _)| k.clone()));
        declared.extend(m.env.iter().cloned());
        declared.extend(st.env.keys().filter(|k| !base.contains(*k)).cloned());
        let image = match &st.containers {
            Some(c) if c.job.is_some() => c.images().await.into_iter().find(|(role, _, _)| role == "job").map(|(_, _, id)| id),
            _ => None,
        };
        let platform = Platform {
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            libc: (if cfg!(target_os = "linux") { if super::musl_here(st) { "musl" } else { "gnu" } } else { "" }).into(),
            executor: if a.executor.kind.is_empty() { "host".into() } else { a.executor.kind.clone() },
            image,
            toolchains: BTreeMap::new(),
        };
        let mut upstream = st.memo.upstream.clone();
        if a.contexts.needs.as_object().is_some_and(|n| !n.is_empty()) {
            upstream.insert("needs".into(), memo::digest_json(&a.contexts.needs));
        }
        if let Some(e) = a.contexts.run.get("env").filter(|e| e.as_object().is_some_and(|o| !o.is_empty())) {
            upstream.insert("run".into(), memo::digest_json(e));
        }
        // A local action's own files are part of what the step does, whatever its inputs say.
        let mut declared_inputs = m.inputs.clone();
        if let Some(dir) = step.uses.as_deref().and_then(|u| u.strip_prefix("./")).map(|d| d.trim_end_matches('/')).filter(|d| !d.is_empty() && !declared_inputs.is_empty()) {
            declared_inputs.push(dir.to_owned());
        }
        let (inputs, reads) = self.memo_inputs(st, &declared_inputs, &m.outputs).await?;
        if m.platform.is_some() {
            // A portable step (W28-R70, R71): its toolchains' identities, at the precision it gives.
            let mut platform = platform;
            for (tool, precision) in &m.tools {
                if st.containers.as_ref().is_some_and(|c| c.job.is_some()) {
                    return Err(format!("`memo.tools` are asked on the runner, and this step runs in a job container, where `{tool}` may differ"));
                }
                let text = probe(tool, &super::leg_path(st, env.get("PATH").map(String::as_str)), wd, &step_env).await?;
                let id = memo::identity(*precision, &text).ok_or_else(|| format!("`{tool}` names no version (it said `{}`)", text.trim()))?;
                platform.toolchains.insert(tool.clone(), id);
            }
            let facts = Facts { definition, env: all, declared, platform, inputs, upstream, trusted: a.trusted };
            return Ok((memo::portable_unit(&facts, m, &st.memo.earlier), reads));
        }
        let facts = Facts { definition, env: all, declared, platform, inputs, upstream, trusted: a.trusted };
        Ok((memo::unit(&facts), reads))
    }

    /// The step's inputs (W24-R01; AD-2): its declared paths' git trees at `HEAD` PLUS all dirty,
    /// untracked, AND `.gitignore`d files in scope (eliminating `.gitignore` blindness so mutating a
    /// `.gitignore`d input/output always invalidates the strong key with zero stale hits). Memo
    /// steps' outputs (its own and earlier ones') are left out because their digests stand for them.
    async fn memo_inputs(&self, st: &State, declared: &[String], own: &[String]) -> Result<(BTreeMap<String, String>, PathSet), String> {
        let ws = st.layout.workspace.clone();
        let not_git = "the workspace isn't a git checkout, so its inputs can't be keyed";
        let tree = git_out(&ws, &["rev-parse", "--verify", "--quiet", "HEAD^{tree}"]).await.ok_or(not_git)?;
        let tree = String::from_utf8_lossy(&tree).trim().to_owned();
        let listing = if declared.is_empty() { Vec::new() } else { git_out(&ws, &["ls-tree", "-r", "--full-tree", "HEAD"]).await.ok_or(not_git)? };
        // `--ignored=matching` includes `.gitignore`d files so generated/ignored inputs never produce stale hits.
        let status = git_out(&ws, &["status", "--porcelain=v1", "-z", "--ignored=matching", "--untracked-files=all", "--no-renames"]).await.ok_or(not_git)?;
        let prior_outputs = st.memo.outputs.clone();
        let prior_digests = st.memo.output_digests.clone();
        let own_outputs = own.to_vec();
        let declared_owned = declared.to_vec();
        let listing_str = String::from_utf8_lossy(&listing).into_owned();
        crate::rt::blocking(move || {
            let outputs = intact_excluded_outputs(&ws, &prior_outputs, &prior_digests, &own_outputs);
            collect_workspace_inputs(&ws, &declared_owned, &outputs, &tree, &listing_str, &status)
        })
        .await
        .map_err(|e| format!("its inputs: {e:#}"))?
    }

    /// A hit, replayed (W24-R07): what it left for the steps after it, its files put in place once
    /// one runs; and where it came from, said in its log and as a notice. Its outputs.
    pub(super) async fn memo_replay(&self, st: &mut State, idx: u32, hit: Hit) -> BTreeMap<String, String> {
        let Hit { key, weak, replay, memo: m, source, class, warning, audit_job } = hit;
        if let Some(w) = &warning {
            self.note(idx, &format!("memo: {w}")).await;
            self.annotate(idx, "warning", w).await;
        }
        if let Some(job) = audit_job {
            // Snapshot the workspace synchronously via O(1) same-volume CoW BEFORE returning so
            // later steps in this leg cannot mutate the workspace before the audit begins
            // (AD-2 Round-2 Blocker #2). Tie background audit lifetime to `LegMemoGuard::audit_stop`
            // so leg exit cancels any still-running audit cleanly (P1 #5).
            let audit_stop = st.memo.ensure_leg_guard(&self.a.job_id).audit_stop.clone();
            if let Some(staged) = self.stage_audit_clone(&st.layout.workspace, job).await {
                self.spawn_background_audit(staged, audit_stop);
            }
        }
        for (k, v) in &replay.env {
            st.env.insert(k.clone(), v.clone());
        }
        for p in &replay.path {
            st.path.add(p);
        }
        st.run_env.extend(replay.run_env.iter().cloned());
        st.step_json = replay.json.iter().filter_map(|(k, t)| serde_json::from_str(t).ok().map(|v| (k.clone(), v))).collect();
        let text = |k: &str| source.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
        let from = format!("run #{} ({})", source.get("number").and_then(Value::as_i64).unwrap_or_default(), text("run"));
        if let Some(tree) = &replay.files {
            st.memo.pending.push_back(Pending { tree: tree.clone(), from: from.clone(), outputs: m.outputs.clone() });
        } else {
            // Empty-output memo hits record empty snapshots so a later non-memo step creating files
            // under `m.outputs` invalidates downstream strong keys instead of staying excluded (P3 #8).
            record_output_snapshots(&mut st.memo.output_digests, &m.outputs, &[]);
        }
        st.memo.upstream.insert(format!("step.{idx}"), replay.digest());
        st.memo.earlier.push(memo::Earlier { key: weak, outputs: m.outputs.clone(), digest: replay.digest() });
        st.memo.outputs.extend(m.outputs.iter().cloned());
        // Received by the leg from the server, by its replay's digest (docs/ci.md W27-R05): W24's
        // own scheme over its outputs and files, so not filed as a SHA-256 of bytes.
        let mut what = crate::runner::signed::thing(format!("reused/{idx}"), [("kiln-replay-v1", replay.digest())]);
        what.annotations.insert("key".into(), key.clone().into());
        crate::runner::signed::received(&self.a.job_id, what, crate::runner::signed::Giver::Server, &format!("step {idx}'s result, reused from {from}"));
        let runner = Some(text("runner")).filter(|r| !r.is_empty()).map(|r| format!(" on {r}")).unwrap_or_default();
        let took = source.get("ms").and_then(Value::as_u64).map(|ms| format!(", in {:.1} s", ms as f64 / 1000.0)).unwrap_or_default();
        let files = if replay.files.is_some() { "; its files are put in place when a later step runs" } else { "" };
        let why = match &class {
            // Found by its class (W24-R30): another definition the rules make one with it.
            Some(c) => format!("Reused through equivalence with {from}: a step its rewrite rules make one with this one succeeded there{runner}{took} (class {}, key {}), so it isn't run again: its log above is that run's{files}.", short(c.trim_start_matches("sha256:")), short(&key)),
            None => format!("Reused from {from}: this step succeeded there with the same inputs{runner}{took} (key {}), so it isn't run again: its log above is that run's{files}.", short(&key)),
        };
        self.note(idx, &format!("memo: {why}")).await;
        self.annotate(idx, "notice", &why).await;
        replay.outputs
    }

    /// After a memo step ran (W24-R07): a success kept (its files first), anything else not, and
    /// what it left as the keys of the steps after it take it. Only where its digest stands for
    /// its files (it took them in) do the keys after it leave those files out of their inputs; else
    /// they read them as any other.
    pub(super) async fn memo_record(&self, st: &mut State, idx: u32, mut k: Keyed, outcome: Conclusion, outputs: &BTreeMap<String, String>) {
        let (lease, renewal) = (k.lease.clone(), k.renewal.take());
        self.memo_keep(st, idx, k, outcome, outputs).await;
        drop(renewal);
        // Kept, the server let the lease go with it; anything else lets it go here (W28-R73).
        if let Some(l) = lease {
            self.release(&l).await;
        }
    }

    async fn memo_keep(&self, st: &mut State, idx: u32, k: Keyed, outcome: Conclusion, outputs: &BTreeMap<String, String>) {
        let at = format!("step.{idx}");
        if outcome != Conclusion::Success {
            st.memo.upstream.insert(at, format!("{} (not kept)", super::word(outcome)));
            self.note(idx, &format!("memo: not kept for reuse: the step's outcome is {}, and only a success is kept (docs/ci.md W24-R07)", super::word(outcome))).await;
            return;
        }
        let mut replay = Replay {
            outputs: outputs.clone(),
            json: st.step_json.iter().map(|(n, v)| (n.clone(), v.to_string())).collect(),
            env: st.env.iter().filter(|(n, v)| k.env.get(*n) != Some(*v)).map(|(n, v)| (n.clone(), v.clone())).collect(),
            path: st.path.entries().iter().filter(|p| !k.path.contains(*p)).cloned().collect(),
            run_env: st.run_env.get(k.run_env..).map(<[(String, String)]>::to_vec).unwrap_or_default(),
            files: None,
        };
        // A secret never goes into the ledger.
        if st.masks_added.len() > k.masks || replay.encode().values().any(|v| self.memo_secret_in(st, v)) {
            st.memo.upstream.insert(at, "secret (not kept)".into());
            self.note(idx, "memo: not kept for reuse: what the step left holds a secret (W24-R05)").await;
            return;
        }
        let mut stored = true;
        let mut recorded_entries: Vec<Entry> = Vec::new();
        if !k.memo.outputs.is_empty() {
            let (ws, given) = (st.layout.workspace.clone(), k.memo.outputs.clone());
            let walked = crate::rt::blocking(move || walk(&ws, &given)).await.and_then(|r| r);
            let made = walked.and_then(|(list, files)| {
                let tree = memo::tree(&list).map_err(|e| anyhow::anyhow!(e))?;
                Ok((serde_json::to_vec(&tree)?, list, files))
            });
            match made {
                Ok((_, list, _)) if list.is_empty() => {}
                Ok((bytes, list, _)) if bytes.len() as u64 > MAX_TREE => {
                    stored = false;
                    replay.files = Some(Digest::of(&bytes));
                    self.note(idx, &format!("memo: not kept for reuse: its outputs' {} entries make a tree of {} MiB, more than the {} MiB one holds", list.len(), bytes.len() >> 20, MAX_TREE >> 20)).await;
                }
                Ok((bytes, list, files)) => {
                    let n = list.len();
                    recorded_entries = list;
                    let digest = Digest::of(&bytes);
                    replay.files = Some(digest.clone());
                    match self.memo_upload(bytes, &digest, &files).await {
                        Ok(sent) => self.note(idx, &format!("memo: its outputs kept as a tree of {n} entries ({sent} objects sent, the rest already kept)")).await,
                        Err(e) => {
                            stored = false;
                            self.note(idx, &format!("memo: not kept for reuse: its outputs couldn't be stored: {e:#}")).await;
                        }
                    }
                }
                Err(e) => {
                    st.memo.upstream.insert(at, "unread outputs (not kept)".into());
                    self.note(idx, &format!("memo: not kept for reuse: its outputs couldn't be read: {e:#}")).await;
                    return;
                }
            }
        }
        st.memo.upstream.insert(at, replay.digest());
        st.memo.earlier.push(memo::Earlier { key: key::weak(&k.unit).hex(), outputs: k.memo.outputs.clone(), digest: replay.digest() });
        st.memo.outputs.extend(k.memo.outputs.iter().cloned());
        record_output_snapshots(&mut st.memo.output_digests, &k.memo.outputs, &recorded_entries);
        if !stored {
            return;
        }
        let ms = u64::try_from(k.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let body = json!({ "unit": k.unit, "step": idx, "ms": ms, "max_age": k.memo.max_age, "outputs": replay.encode(), "reads": k.reads, "lease": k.lease });
        match self.work_post("record", &body, Duration::from_secs(120)).await {
            Ok((201, _)) => self.note(idx, &format!("memo: kept for reuse (key {})", short(&key::weak(&k.unit).hex()))).await,
            Ok((status, v)) => self.note(idx, &format!("memo: not kept for reuse: the server said HTTP {status}: {}", said(&v))).await,
            Err(e) => self.note(idx, &format!("memo: not kept for reuse: the work ledger couldn't be reached ({e:#})")).await,
        }
    }

    /// The tree's files the server lacks, sent a few at a time, then the tree itself: how many.
    async fn memo_upload(&self, tree: Vec<u8>, digest: &Digest, files: &BTreeMap<String, PathBuf>) -> anyhow::Result<usize> {
        let asked: Vec<&String> = files.keys().chain(std::iter::once(&digest.hash)).collect();
        let mut missing: BTreeSet<String> = BTreeSet::new();
        for some in asked.chunks(ASK_AT_ONCE) {
            let (status, v) = self.work_post("missing", &json!({ "digests": some }), Duration::from_secs(120)).await?;
            anyhow::ensure!(status == 200, "HTTP {status}: {}", said(&v));
            missing.extend(v.get("missing").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned));
        }
        let todo: Vec<(&String, &PathBuf)> = files.iter().filter(|(d, _)| missing.contains(*d)).collect();
        for batch in todo.chunks(AT_ONCE) {
            let mut calls: Vec<Call<'_>> = Vec::with_capacity(batch.len());
            for (d, p) in batch {
                calls.push(Box::pin(self.memo_put(d, Body::File(p.to_path_buf()))));
            }
            together(calls).await?;
        }
        let mut n = todo.len();
        if missing.contains(&digest.hash) {
            self.memo_put(&digest.hash, Body::Bytes(tree)).await?;
            n += 1;
        }
        // Kept in this runner's content store too (W24-R08), so a hit here puts them in place
        // without asking the server, and its LAN peers may ask for them (W24-R27).
        let paths: Vec<PathBuf> = files.values().cloned().collect();
        self.local_keep(paths).await;
        Ok(n)
    }

    /// This runner's content store (W24-R08's cache service), and the scope this leg holds objects
    /// in there: its repository and domain.
    async fn local_store(&self) -> Option<(std::sync::Arc<crate::runner::work::store::Store>, crate::runner::work::store::Scope)> {
        let svc = crate::runner::work::service::ensure().await?;
        Some((std::sync::Arc::clone(svc.store()), crate::runner::work::store::Scope::new(&self.a.repo, if self.a.trusted { "trusted" } else { "untrusted" })))
    }

    /// Files put in the runner's content store, held for the leg's scope; what can't be is said.
    async fn local_keep(&self, paths: Vec<PathBuf>) {
        let Some((store, scope)) = self.local_store().await else { return };
        let kept = crate::rt::blocking(move || -> anyhow::Result<()> {
            for p in paths {
                let (digest, _) = store.put_file(&p)?;
                store.hold(&scope, &digest)?;
            }
            Ok(())
        })
        .await
        .and_then(|r| r);
        if let Err(e) = kept {
            tracing::debug!(error = %format!("{e:#}"), "a memo step's files weren't kept in the runner's content store");
        }
    }

    async fn memo_put(&self, digest: &str, body: Body) -> anyhow::Result<()> {
        let req = self.http.put(&self.work_url(&format!("blobs/{digest}"))).bearer(&self.a.runtime.runtime_token).header("content-type", "application/octet-stream").timeout(Duration::from_secs(1800));
        let req = match body {
            Body::Bytes(b) => req.body(b),
            // Read from its start for each send: one the server shed goes again whole (goal 6, plan 01a1a59c2abe step 4).
            Body::File(p) => req.body_file(p),
        };
        let resp = req.send().await?;
        let status = resp.status();
        anyhow::ensure!((200..300).contains(&status), "{digest}: HTTP {status}: {}", said(&resp.json(1 << 20).await.unwrap_or_default()));
        Ok(())
    }

    /// What earlier hits left (their files' trees), put in place in the workspace before a step
    /// runs: only what isn't there as the tree has it is fetched (W24-R07).
    pub(super) async fn memo_materialize(&self, st: &mut State, idx: u32) -> Result<(), String> {
        while let Some(p) = st.memo.pending.front().cloned() {
            let (n, entries) = self.memo_put_in_place(&st.layout.workspace, &p).await.map_err(|e| format!("memo: the files reused from {} couldn't be put in place: {e:#}", p.from))?;
            st.memo.pending.pop_front();
            record_output_snapshots(&mut st.memo.output_digests, &p.outputs, &entries);
            self.note(idx, &format!("memo: the files reused from {} put in place first ({n} fetched)", p.from)).await;
        }
        Ok(())
    }

    /// Synchronously performs an O(1) same-volume CoW snapshot of `ws` into
    /// `<work_dir>/_audit/<id>/ws` before `memo_replay` returns (AD-2 Round-2 Blocker #2).
    async fn stage_audit_clone(&self, ws: &Path, job: AuditJob) -> Option<StagedAudit> {
        let work_dir = self.work_dir.clone();
        let ws = ws.to_path_buf();
        crate::rt::blocking(move || stage_audit_clone_in(&work_dir, &ws, job, true)).await.ok().flatten()
    }

    /// Spawns a non-blocking 2% stochastic background verification re-execution against the already
    /// O(1) CoW-snapshotted `staged` clone, racing against `self.cancel`/`self.kill`/`audit_stop`
    /// and bounded timeout with process-group termination and unconditional `_audit/<id>` RAII
    /// cleanup (AD-2 Round-2 Blocker #2; P1 #5).
    fn spawn_background_audit(&self, staged: StagedAudit, audit_stop: crate::rt::Shutdown) {
        let http = std::sync::Arc::clone(&self.http);
        let url = self.work_url("audit");
        let token = self.a.runtime.runtime_token.clone();
        let cancel = self.cancel.clone();
        let kill = self.kill.clone();
        crate::rt::spawn(async move {
            let started = Instant::now();
            let step = staged.job.step;
            let unit = staged.job.unit.clone();
            let reads = staged.job.reads.clone();
            let outcome = execute_staged_audit(&staged, &cancel, &kill, &audit_stop).await;
            let StagedAudit { guard, .. } = staged;
            guard.cleanup().await;
            let Ok(Some(replay)) = outcome else {
                tracing::debug!(step, "background stochastic audit re-execution skipped or cancelled");
                return;
            };
            if cancel.is_cancelled() || kill.is_cancelled() || audit_stop.is_cancelled() {
                return;
            }
            let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let body = json!({
                "unit": unit,
                "step": step,
                "ms": ms,
                "outputs": replay.encode(),
                "reads": reads,
            });
            match http.post(&url).bearer(&token).json(&body).timeout(Duration::from_secs(60)).send().await {
                Ok(resp) if resp.status() == 200 => {
                    if let Ok(v) = resp.json::<Value>(1 << 20).await
                        && v.get("quarantined").and_then(Value::as_bool) == Some(true)
                    {
                        tracing::warn!(step, warning = ?v.get("warning"), "stochastic 2% audit detected mismatch and quarantined entry (AD-2)");
                    }
                }
                Ok(resp) => tracing::debug!(step, status = resp.status(), "stochastic audit POST returned non-200"),
                Err(e) => tracing::debug!(step, error = %format!("{e:#}"), "stochastic audit POST failed"),
            }
        });
    }

    async fn memo_put_in_place(&self, ws: &Path, p: &Pending) -> anyhow::Result<(usize, Vec<Entry>)> {
        let resp = self.http.get(&self.work_url(&format!("blobs/{}", p.tree.hash))).bearer(&self.a.runtime.runtime_token).timeout(Duration::from_secs(120)).send().await?;
        anyhow::ensure!(resp.is_success(), "its tree: HTTP {}", resp.status());
        let bytes = resp.bytes(usize::try_from(MAX_TREE).unwrap_or(usize::MAX)).await?;
        anyhow::ensure!(Digest::of(&bytes) == p.tree, "its tree arrived corrupted");
        let tree: Tree = serde_json::from_slice(&bytes)?;
        let list = memo::entries(&tree).map_err(|e| anyhow::anyhow!(e))?;
        let (at, l) = (ws.to_path_buf(), list.clone());
        let need = crate::rt::blocking(move || plan(&at, &l)).await??;
        for batch in need.chunks(AT_ONCE) {
            let mut calls: Vec<Call<'_>> = Vec::with_capacity(batch.len());
            for (to, digest, executable) in batch {
                calls.push(Box::pin(self.memo_fetch(digest, to, *executable)));
            }
            together(calls).await?;
        }
        let at = ws.to_path_buf();
        let list_links = list.clone();
        crate::rt::blocking(move || links(&at, &list_links)).await??;
        Ok((need.len(), list))
    }

    /// One file of a tree, fetched beside where it goes, checked, then put there; nothing is left
    /// behind when it can't be.
    async fn memo_fetch(&self, d: &Digest, to: &Path, executable: bool) -> anyhow::Result<()> {
        let name = to.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let part = to.with_file_name(format!(".{name}.kiln-memo-{}", crate::util::new_id()));
        let placed = match self.memo_download(d, &part).await {
            Ok(wrote) => {
                let (p, t, want) = (part.clone(), to.to_path_buf(), d.clone());
                crate::rt::blocking(move || -> anyhow::Result<()> {
                    anyhow::ensure!(wrote == want.size_bytes && crate::sync::blobs::hash_file(&p)? == want.hash, "it arrived corrupted");
                    if t.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                        std::fs::remove_dir_all(&t)?;
                    }
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt as _;
                        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(if executable { 0o755 } else { 0o644 }))?;
                    }
                    #[cfg(not(unix))]
                    let _ = executable;
                    std::fs::rename(&p, &t)?;
                    Ok(())
                })
                .await
                .and_then(|r| r)
            }
            Err(e) => Err(e),
        };
        if placed.is_err() {
            let p = part.clone();
            let _ = crate::rt::blocking(move || std::fs::remove_file(p)).await;
        }
        placed.map_err(|e| e.context(format!("`{}`", to.display())))
    }

    /// A stored object's bytes, into `part`: how many. A small one comes whole and is written
    /// without a sync (the workspace goes with the leg anyway); a large one is written as it comes.
    async fn memo_download(&self, d: &Digest, part: &Path) -> anyhow::Result<u64> {
        // The runner's content store first (W24-R08): an object this runner kept or fetched before.
        if let Some((store, _)) = self.local_store().await {
            let (hash, p) = (d.hash.clone(), part.to_path_buf());
            if crate::rt::blocking(move || store.copy_to(&hash, &p)).await.and_then(|r| r).unwrap_or(false) {
                return Ok(d.size_bytes);
            }
        }
        let wrote = self.memo_download_from_server(d, part).await?;
        self.local_keep(vec![part.to_path_buf()]).await;
        Ok(wrote)
    }

    async fn memo_download_from_server(&self, d: &Digest, part: &Path) -> anyhow::Result<u64> {
        let mut resp = self.http.get(&self.work_url(&format!("blobs/{}", d.hash))).bearer(&self.a.runtime.runtime_token).timeout(Duration::from_secs(600)).send().await?;
        anyhow::ensure!(resp.is_success(), "HTTP {}", resp.status());
        if d.size_bytes <= WHOLE {
            let bytes = resp.bytes(usize::try_from(d.size_bytes).unwrap_or(usize::MAX)).await?;
            let p = part.to_path_buf();
            return Ok(crate::rt::blocking(move || std::fs::write(&p, &bytes).map(|()| bytes.len() as u64)).await??);
        }
        let (tx, done) = crate::rt::file_sink(part.to_path_buf(), d.size_bytes)?;
        while let Some(c) = resp.chunk().await? {
            if tx.send(c).await.is_err() {
                break;
            }
        }
        drop(tx);
        done.await
    }
}

/// What a step's `memo.outputs` hold: entries from the workspace, and each file's path by its
/// digest. Links are kept as links; what isn't there is left out.
fn walk(ws: &Path, given: &[String]) -> anyhow::Result<(Vec<Entry>, BTreeMap<String, PathBuf>)> {
    let (mut entries, mut files, mut total) = (Vec::new(), BTreeMap::new(), 0u64);
    let mut stack: Vec<(String, PathBuf)> = given.iter().map(|g| (g.clone(), ws.join(g))).collect();
    while let Some((rel, full)) = stack.pop() {
        let Ok(meta) = std::fs::symlink_metadata(&full) else { continue };
        let kind = meta.file_type();
        if kind.is_symlink() {
            entries.push(Entry::Link { path: rel, target: std::fs::read_link(&full)?.to_string_lossy().into_owned() });
        } else if kind.is_dir() {
            for e in std::fs::read_dir(&full)? {
                let e = e?;
                stack.push((format!("{rel}/{}", e.file_name().to_string_lossy()), e.path()));
            }
            entries.push(Entry::Dir { path: rel });
        } else if kind.is_file() {
            let digest = Digest { hash: crate::sync::blobs::hash_file(&full)?, size_bytes: meta.len() };
            total = total.saturating_add(digest.size_bytes);
            anyhow::ensure!(total <= MAX_BYTES, "they hold more than {} GiB", MAX_BYTES >> 30);
            #[cfg(unix)]
            let executable = std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o111 != 0;
            #[cfg(not(unix))]
            let executable = false;
            files.entry(digest.hash.clone()).or_insert(full);
            entries.push(Entry::File { path: rel, digest, executable });
        }
        anyhow::ensure!(entries.len() <= memo::MAX_ENTRIES, "they hold more than {} entries", memo::MAX_ENTRIES);
    }
    Ok((entries, files))
}

/// A tree's directories made in the workspace (a link where one goes replaced, never followed), and
/// the files it holds that aren't there as it has them: where each goes, its digest, and whether
/// it's executable. Nothing lands outside the workspace.
fn plan(ws: &Path, entries: &[Entry]) -> anyhow::Result<Vec<(PathBuf, Digest, bool)>> {
    std::fs::create_dir_all(ws)?;
    let root = ws.canonicalize()?;
    let inside = |p: &Path| p.parent().is_some_and(|d| super::stays_inside(&root, d));
    let mut need = Vec::new();
    for e in entries {
        let to = ws.join(e.path());
        anyhow::ensure!(inside(&to), "`{}` would land outside the workspace", e.path());
        match e {
            Entry::Dir { .. } => {
                if to.symlink_metadata().is_ok_and(|m| !m.is_dir()) {
                    std::fs::remove_file(&to)?;
                }
                std::fs::create_dir_all(&to)?;
            }
            Entry::File { digest, executable, .. } => {
                let there = to.symlink_metadata().is_ok_and(|m| m.is_file() && m.len() == digest.size_bytes) && crate::sync::blobs::hash_file(&to).is_ok_and(|h| h == digest.hash);
                if !there {
                    need.push((to, digest.clone(), *executable));
                }
            }
            Entry::Link { .. } => {}
        }
    }
    Ok(need)
}

/// A tree's links made in the workspace, once its files are there.
fn links(ws: &Path, entries: &[Entry]) -> anyhow::Result<()> {
    let root = ws.canonicalize()?;
    for e in entries {
        let Entry::Link { path, target } = e else { continue };
        let to = ws.join(path);
        anyhow::ensure!(to.parent().is_some_and(|d| super::stays_inside(&root, d)), "`{path}` would land outside the workspace");
        if std::fs::read_link(&to).is_ok_and(|t| t == Path::new(target)) {
            continue;
        }
        match to.symlink_metadata() {
            Ok(m) if m.is_dir() => std::fs::remove_dir_all(&to)?,
            Ok(_) => std::fs::remove_file(&to)?,
            Err(_) => {}
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, &to)?;
    }
    Ok(())
}

/// Parses `(warning, audit_sample, throwaway_clone)` metadata from a `/_kiln/work/v1/lookup` hit.
fn parse_lookup_hit_meta(v: &Value) -> (Option<String>, bool, bool) {
    let warning = v.get("warning").and_then(Value::as_str).map(str::to_owned);
    let audit_sample = v.get("audit_sample").and_then(Value::as_bool).unwrap_or(false);
    let throwaway_clone = v.get("throwaway_clone").and_then(Value::as_bool).unwrap_or(false);
    (warning, audit_sample, throwaway_clone)
}

/// Returns whether a sampled hit is eligible for background CoW audit re-execution: host step,
/// no unmaterialized pending files, working directory inside `ws`, and neither `script` nor
/// non-rewritten step env hardcodes the raw live `ws` path (AD-2 Round-2 Blocker #2; P1 #5).
fn audit_step_eligible(
    is_host: bool,
    pending_empty: bool,
    ws: &Path,
    wd: &Path,
    script: &str,
    env: &BTreeMap<String, String>,
) -> Option<PathBuf> {
    if !is_host || !pending_empty {
        return None;
    }
    let wd_rel = wd.strip_prefix(ws).ok()?.to_path_buf();
    let ws_str = ws.to_string_lossy();
    if ws_str.is_empty() || script.contains(ws_str.as_ref()) {
        return None;
    }
    if env.iter().any(|(k, v)| {
        !matches!(k.as_str(), "GITHUB_WORKSPACE" | "KILN_WORKSPACE" | "RUNNER_WORKSPACE" | "PATH")
            && v.contains(ws_str.as_ref())
    }) {
        return None;
    }
    Some(wd_rel)
}

/// Rewrites any `PATH` entry rooted at `orig_ws` (raw or canonicalized) to the equivalent path
/// inside `clone_ws` so audited subprocesses never resolve binaries from the live workspace (P1 #5).
fn rewrite_audit_path(path_val: &str, orig_ws: &Path, clone_ws: &Path) -> String {
    let orig_canon = orig_ws.canonicalize().ok();
    let rewritten: Vec<PathBuf> = std::env::split_paths(path_val)
        .map(|entry| {
            if let Ok(rel) = entry.strip_prefix(orig_ws) {
                return if rel.as_os_str().is_empty() { clone_ws.to_path_buf() } else { clone_ws.join(rel) };
            }
            if let Some(canon) = orig_canon.as_deref()
                && let Ok(rel) = entry.strip_prefix(canon)
            {
                return if rel.as_os_str().is_empty() { clone_ws.to_path_buf() } else { clone_ws.join(rel) };
            }
            entry
        })
        .collect();
    std::env::join_paths(rewritten)
        .ok()
        .and_then(|os| os.into_string().ok())
        .unwrap_or_else(|| path_val.to_owned())
}

/// Builds `(from, to)` path normalization pairs (longest needle first) mapping `clone_ws -> orig_ws`
/// and `audit_tmp -> orig_temp` (raw, canonicalized, and `/` variants on Windows) so deterministic
/// steps echoing `$GITHUB_WORKSPACE`/`$PWD`/`$RUNNER_TEMP` match live `Replay` cleanly (P1 #5).
fn build_audit_path_replacements(
    clone_ws: &Path,
    orig_ws: &Path,
    audit_tmp: &Path,
    orig_temp: &Path,
) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut push_pair = |from: String, to: String| {
        if from.is_empty() || from == to {
            return;
        }
        if !pairs.iter().any(|(f, _)| f == &from) {
            pairs.push((from, to));
        }
    };
    for (src, dst) in [(clone_ws, orig_ws), (audit_tmp, orig_temp)] {
        let src_raw = src.to_string_lossy().into_owned();
        let dst_raw = dst.to_string_lossy().into_owned();
        if let Ok(src_canon) = src.canonicalize() {
            let dst_canon = dst.canonicalize().unwrap_or_else(|_| dst.to_path_buf());
            let sc = src_canon.to_string_lossy().into_owned();
            let dc = dst_canon.to_string_lossy().into_owned();
            push_pair(sc.clone(), dc.clone());
            if cfg!(windows) {
                push_pair(sc.replace('\\', "/"), dc.replace('\\', "/"));
            }
        }
        push_pair(src_raw.clone(), dst_raw.clone());
        if cfg!(windows) {
            push_pair(src_raw.replace('\\', "/"), dst_raw.replace('\\', "/"));
        }
    }
    pairs.sort_by_key(|a| std::cmp::Reverse(a.0.len()));
    pairs
}

fn normalize_audit_str(input: &str, replacements: &[(String, String)]) -> String {
    let mut out = input.to_owned();
    for (from, to) in replacements {
        if out.contains(from.as_str()) {
            out = out.replace(from.as_str(), to.as_str());
        }
    }
    out
}

fn normalize_audit_json(v: &mut Value, replacements: &[(String, String)]) {
    match v {
        Value::String(s) => *s = normalize_audit_str(s, replacements),
        Value::Array(arr) => {
            for item in arr {
                normalize_audit_json(item, replacements);
            }
        }
        Value::Object(map) => {
            for val in map.values_mut() {
                normalize_audit_json(val, replacements);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// Scans `path` streamingly (64 KiB buffer with sliding overlap) to detect whether any audit
/// workspace/temp path needle was baked into an output file (P1 #5).
fn file_contains_any_needle(path: &Path, needles: &[Vec<u8>]) -> std::io::Result<bool> {
    use std::io::Read as _;
    let max_len = needles.iter().map(Vec::len).filter(|l| *l > 0).max().unwrap_or(0);
    if max_len == 0 {
        return Ok(false);
    }
    let overlap = max_len.saturating_sub(1);
    let mut f = std::fs::File::open(path)?;
    let mut buf = Vec::with_capacity(65_536 + overlap);
    let mut chunk = [0u8; 65_536];
    loop {
        let n = f.read(&mut chunk)?;
        if n == 0 {
            return Ok(false);
        }
        if let Some(slice) = chunk.get(..n) {
            buf.extend_from_slice(slice);
        }
        if needles.iter().any(|needle| !needle.is_empty() && buf.windows(needle.len()).any(|w| w == needle.as_slice())) {
            return Ok(true);
        }
        if buf.len() > overlap {
            let drain = buf.len() - overlap;
            buf.drain(..drain);
        }
    }
}

/// Parity check with `Leg::memo_secret_in`: returns true if `text` holds any masked secret
/// (excluding the leg's own ephemeral tokens).
fn audit_secret_in(masker: &kiln_ci::runner::mask::Masker, own_tokens: &[String], text: &str) -> bool {
    let t = own_tokens
        .iter()
        .filter(|x| !x.is_empty())
        .fold(text.to_owned(), |acc, tok| acc.replace(tok.as_str(), ""));
    masker.mask(&t) != t
}

/// Parses complete stdout/stderr lines from `line_buf` through `proc` so `::add-mask::` commands
/// emitted during background audit re-execution update `masker` and flag `masks_added` (P1 #5).
fn drain_audit_mask_lines(
    line_buf: &mut Vec<u8>,
    proc: &mut kiln_ci::runner::commands::Processor,
    masker: &mut kiln_ci::runner::mask::Masker,
    masks_added: &mut bool,
    flush_tail: bool,
) {
    loop {
        let pos = line_buf.iter().position(|b| *b == b'\n');
        let Some(end) = pos.or_else(|| (flush_tail && !line_buf.is_empty()).then_some(line_buf.len())) else {
            break;
        };
        let raw_line: Vec<u8> = if pos.is_some() {
            let mut l: Vec<u8> = line_buf.drain(..=end).collect();
            let _ = l.pop(); // trailing '\n'
            l
        } else {
            std::mem::take(line_buf)
        };
        let trimmed = raw_line.strip_suffix(b"\r").unwrap_or(&raw_line);
        let text = String::from_utf8_lossy(trimmed);
        if let kiln_ci::runner::commands::Line::Command(kiln_ci::runner::commands::Command::AddMask(secret)) = proc.line(&text)
            && !secret.is_empty()
        {
            let _ = masker.add(&secret);
            *masks_added = true;
        }
    }
}

/// Stages an isolated audit workspace under `<work_dir>/_audit/<id>` on the SAME volume as
/// `work_dir` (NEVER `/tmp`), registering + flocking it in `workspaces::claim_audit` so concurrent
/// sweeps never remove active audit dirs. When `require_cow` is true (production), checks
/// `warm::clones` and uses strictly O(1) `warm::clone_tree` so non-CoW or cross-mount layouts skip
/// cleanly instead of copying multi-GiB trees.
fn stage_audit_clone_in(work_dir: &Path, ws: &Path, job: AuditJob, require_cow: bool) -> Option<StagedAudit> {
    let audit_root = work_dir.join("_audit");
    std::fs::create_dir_all(&audit_root).ok()?;
    if require_cow && crate::runner::warm::clones(&audit_root) != kiln_ci::work::slots::Clones::Cow {
        return None;
    }
    let audit_dir = audit_root.join(crate::util::new_id());
    crate::runner::workspaces::claim_audit(&audit_dir);
    let guard = AuditDirGuard::new(audit_dir.clone());
    let clone_ws = audit_dir.join("ws");
    let audit_tmp = audit_dir.join("tmp");
    let audit_cmd = audit_dir.join("cmd");
    std::fs::create_dir_all(&audit_tmp).ok()?;
    std::fs::create_dir_all(&audit_cmd).ok()?;
    let cloned = if require_cow {
        crate::runner::warm::clone_tree(ws, &clone_ws).map(|_| ())
    } else {
        crate::runner::warm::clone_tree_or_copy(ws, &clone_ws).map(|_| ())
    };
    if cloned.is_err() {
        drop(guard);
        return None;
    }
    Some(StagedAudit { guard, clone_ws, audit_tmp, audit_cmd, job })
}

/// Executes a synchronously CoW-snapshotted [`StagedAudit`] asynchronously via
/// [`crate::proc::spawn_group_at`] with exact `runner/runtime.rs` shell, env, and command-file
/// (`GITHUB_OUTPUT`, `KILN_OUTPUT`, `GITHUB_ENV`, `KILN_RUN_ENV`, `GITHUB_PATH`, `KILN_OUTPUT_JSON`)
/// parity, hermetic token blanking, workspace/temp path isolation & normalization, `::add-mask::`
/// scanning + secret scrub, bounded by `job.timeout` and raced against `cancel`/`kill`/`audit_stop`.
/// Returns `Ok(None)` when cancelled, killed, timed out, non-zero exit, path-baked into files, or
/// secret-bearing so transient aborts and secrets NEVER cause false quarantine or secret leaks (P1 #5).
async fn execute_staged_audit(
    staged: &StagedAudit,
    cancel: &crate::rt::Shutdown,
    kill: &crate::rt::Shutdown,
    audit_stop: &crate::rt::Shutdown,
) -> anyhow::Result<Option<Replay>> {
    let job = &staged.job;
    let id = crate::util::new_id();
    let (ext, body) = super::script_file(job.shell.as_deref(), &job.script);
    let script_path = staged.audit_tmp.join(format!("audit-{id}{ext}"));
    let files: Vec<(&str, PathBuf)> = ["GITHUB_ENV", "GITHUB_OUTPUT", "GITHUB_PATH", "GITHUB_STATE", "GITHUB_STEP_SUMMARY", "KILN_OUTPUT_JSON", "KILN_RUN_ENV", "KILN_METRICS"]
        .iter()
        .map(|k| (*k, staged.audit_cmd.join(format!("{}_{id}", k.to_ascii_lowercase()))))
        .collect();
    let wd = if job.wd_rel.as_os_str().is_empty() {
        staged.clone_ws.clone()
    } else {
        staged.clone_ws.join(&job.wd_rel)
    };

    {
        let script_f = script_path.clone();
        let file_paths: Vec<PathBuf> = files.iter().map(|(_, p)| p.clone()).collect();
        let wd_mk = wd.clone();
        crate::rt::blocking(move || -> std::io::Result<()> {
            std::fs::write(&script_f, body)?;
            for p in file_paths {
                std::fs::write(p, b"")?;
            }
            std::fs::create_dir_all(wd_mk)
        })
        .await??;
    }

    let clone_ws_str = staged.clone_ws.to_string_lossy().into_owned();
    let mut env = job.env.clone();
    // Isolate all workspace variables and workspace-prefixed PATH entries into `clone_ws` (P1 #5).
    env.insert("GITHUB_WORKSPACE".into(), clone_ws_str.clone());
    env.insert("KILN_WORKSPACE".into(), clone_ws_str.clone());
    env.insert("RUNNER_WORKSPACE".into(), clone_ws_str);
    if let Some(path_val) = env.get("PATH").cloned() {
        env.insert("PATH".into(), rewrite_audit_path(&path_val, &job.orig_ws, &staged.clone_ws));
    }
    // Blank live mutation tokens and service endpoints so background audits are strictly hermetic (P1 #5).
    for k in [
        "KILN_TOKEN",
        "ACTIONS_RUNTIME_TOKEN",
        "ACTIONS_RUNTIME_URL",
        "ACTIONS_CACHE_URL",
        "ACTIONS_RESULTS_URL",
        "ACTIONS_ID_TOKEN_REQUEST_TOKEN",
        "ACTIONS_ID_TOKEN_REQUEST_URL",
    ] {
        env.insert(k.to_owned(), String::new());
    }
    for k in ["GH_TOKEN", "GITHUB_TOKEN", "GH_ENTERPRISE_TOKEN"] {
        if env.get(k).is_some_and(|v| !v.is_empty() && job.own_tokens.iter().any(|t| t == v)) {
            env.insert(k.to_owned(), String::new());
        }
    }
    let audit_tmp_str = staged.audit_tmp.to_string_lossy().into_owned();
    env.insert("RUNNER_TEMP".into(), audit_tmp_str.clone());
    let orig_temp_str = job.orig_temp.to_string_lossy();
    if !orig_temp_str.is_empty() {
        for k in ["TMPDIR", "TEMP", "TMP"] {
            if env.get(k).is_some_and(|v| v == orig_temp_str.as_ref()) {
                env.insert(k.to_owned(), audit_tmp_str.clone());
            }
        }
    }
    for (k, p) in &files {
        env.insert((*k).to_owned(), p.to_string_lossy().into_owned());
    }
    if let Some((_, p)) = files.iter().find(|(k, _)| *k == "GITHUB_OUTPUT") {
        env.insert("KILN_OUTPUT".into(), p.to_string_lossy().into_owned());
    }

    let (prog, args) = super::shell_command(job.shell.as_deref(), &script_path).map_err(anyhow::Error::msg)?;
    let mut cmd = super::shell_program(&prog, &args, job.shell.as_deref());
    if let Some(login) = crate::reach::serve::login_said() {
        super::apply_host_login_env(&mut cmd, &login, &env);
    }
    cmd.current_dir(&wd).envs(&env);

    let home = crate::rt::shard_index();
    let mut running = crate::rt::blocking(move || crate::proc::spawn_group_at(cmd, home)).await??;
    let deadline = Instant::now() + job.timeout;
    let mut output_done = false;
    let mut exit_code: Option<Option<i32>> = None;
    let mut masker = job.masker.clone();
    let mut cmd_proc = kiln_ci::runner::commands::Processor::new(false);
    let mut line_buf: Vec<u8> = Vec::new();
    let mut masks_added = false;
    loop {
        if exit_code.is_some() && output_done {
            break;
        }
        if exit_code.is_some() {
            match crate::rt::timeout(Duration::from_secs(2), running.output.recv()).await {
                Ok(Ok(bytes)) => {
                    line_buf.extend_from_slice(&bytes);
                    drain_audit_mask_lines(&mut line_buf, &mut cmd_proc, &mut masker, &mut masks_added, false);
                    continue;
                }
                Ok(Err(_)) | Err(_) => {
                    output_done = true;
                    continue;
                }
            }
        }
        enum AuditEv {
            Chunk(Option<Vec<u8>>),
            Exit(Option<i32>),
            Cancel,
            Kill,
            Timeout,
        }
        let ev = futures::select_biased! {
            c = super::recv_if(&running.output, !output_done).fuse() => AuditEv::Chunk(c),
            code = (&mut running.exit).fuse() => AuditEv::Exit(code.ok().flatten()),
            () = kill.cancelled().fuse() => AuditEv::Kill,
            () = cancel.cancelled().fuse() => AuditEv::Cancel,
            () = audit_stop.cancelled().fuse() => AuditEv::Cancel,
            () = crate::rt::sleep_until(deadline).fuse() => AuditEv::Timeout,
        };
        match ev {
            AuditEv::Chunk(Some(bytes)) => {
                line_buf.extend_from_slice(&bytes);
                drain_audit_mask_lines(&mut line_buf, &mut cmd_proc, &mut masker, &mut masks_added, false);
            }
            AuditEv::Chunk(None) => output_done = true,
            AuditEv::Exit(code) => exit_code = Some(code),
            AuditEv::Kill => {
                running.kill_group();
                return Ok(None);
            }
            AuditEv::Cancel | AuditEv::Timeout => {
                crate::proc::terminate_group(&mut running, Duration::from_secs(5)).await;
                return Ok(None);
            }
        }
    }
    drain_audit_mask_lines(&mut line_buf, &mut cmd_proc, &mut masker, &mut masks_added, true);
    if exit_code != Some(Some(0)) || cancel.is_cancelled() || kill.is_cancelled() || audit_stop.is_cancelled() || masks_added {
        return Ok(None);
    }

    let get = |k: &str| files.iter().find(|(x, _)| *x == k).map(|(_, p)| p.clone()).unwrap_or_default();
    let (envf, outf, pathf, jsonf, runf) = (get("GITHUB_ENV"), get("GITHUB_OUTPUT"), get("GITHUB_PATH"), get("KILN_OUTPUT_JSON"), get("KILN_RUN_ENV"));
    let clone_ws = staged.clone_ws.clone();
    let orig_ws = job.orig_ws.clone();
    let audit_tmp = staged.audit_tmp.clone();
    let orig_temp = job.orig_temp.clone();
    let declared_outputs = job.outputs.clone();
    let base_env = job.base_env.clone();
    let base_path = job.base_path.clone();
    let own_tokens = job.own_tokens.clone();

    let replay = crate::rt::blocking(move || -> anyhow::Result<Option<Replay>> {
        let replacements = build_audit_path_replacements(&clone_ws, &orig_ws, &audit_tmp, &orig_temp);
        let read = |p: &Path| std::fs::read_to_string(p).unwrap_or_default();
        let (env_t, out_t, path_t, json_t, run_t) = (read(&envf), read(&outf), read(&pathf), read(&jsonf), read(&runf));

        let mut outputs = BTreeMap::new();
        let mut json_out = BTreeMap::new();
        for line in json_t.lines().filter(|l| !l.trim().is_empty()) {
            let Ok(mut v) = serde_json::from_str::<Value>(line.trim()) else { return Ok(None) };
            let Some(name) = v.get("name").and_then(Value::as_str).map(str::to_owned) else {
                return Ok(None);
            };
            let Some(value) = v.get_mut("value") else {
                return Ok(None);
            };
            normalize_audit_json(value, &replacements);
            outputs.insert(name.clone(), super::json_text(value));
            json_out.insert(name, value.to_string());
        }
        let Ok(raw_run_env) = envfiles::env(&run_t) else { return Ok(None) };
        let run_env: Vec<(String, String)> = raw_run_env
            .into_iter()
            .map(|(k, v)| (k, normalize_audit_str(&v, &replacements)))
            .collect();
        let Ok(env_pairs) = envfiles::env(&env_t) else { return Ok(None) };
        let mut after_env = base_env.clone();
        for (k, v) in env_pairs {
            after_env.insert(k, normalize_audit_str(&v, &replacements));
        }
        let diff_env: BTreeMap<String, String> = after_env
            .into_iter()
            .filter(|(k, v)| base_env.get(k) != Some(v))
            .collect();
        let Ok(out_pairs) = envfiles::pairs(&out_t) else { return Ok(None) };
        for (k, v) in out_pairs {
            outputs.insert(k, normalize_audit_str(&v, &replacements));
        }

        let mut after_path = base_path.clone();
        for d in envfiles::path_lines(&path_t) {
            after_path.add(&normalize_audit_str(&d, &replacements));
        }
        let base_entries = base_path.entries();
        let diff_path: Vec<String> = after_path
            .entries()
            .iter()
            .filter(|p| !base_entries.contains(*p))
            .cloned()
            .collect();

        let files_digest = if declared_outputs.is_empty() {
            None
        } else {
            let (entries, walked_files) = walk(&clone_ws, &declared_outputs)?;
            if entries.is_empty() {
                None
            } else {
                // If any output symlink or file embeds `clone_ws` or `audit_tmp`, skip audit cleanly
                // rather than risking a false quarantine from an absolute-path-embedding build (P1 #5).
                let needles: Vec<Vec<u8>> = replacements.iter().map(|(from, _)| from.as_bytes().to_vec()).collect();
                for e in &entries {
                    if let Entry::Link { target, .. } = e
                        && replacements.iter().any(|(from, _)| target.contains(from.as_str()))
                    {
                        return Ok(None);
                    }
                }
                for p in walked_files.values() {
                    if file_contains_any_needle(p, &needles)? {
                        return Ok(None);
                    }
                }
                let tree = memo::tree(&entries).map_err(|e| anyhow::anyhow!(e))?;
                let bytes = serde_json::to_vec(&tree)?;
                Some(Digest::of(&bytes))
            }
        };
        let replay = Replay {
            outputs,
            json: json_out,
            env: diff_env,
            path: diff_path,
            run_env,
            files: files_digest,
        };
        // Never POST an audit Replay containing any masked secret (P1 #5).
        if replay.encode().values().any(|v| audit_secret_in(&masker, &own_tokens, v)) {
            return Ok(None);
        }
        Ok(Some(replay))
    })
    .await??;
    Ok(replay)
}

/// Records expected file digest snapshots per output root from `entries` so later `memo_inputs`
/// calls can verify that no intervening non-memo step mutated prior memo outputs (AD-2 Blocker #13).
fn record_output_snapshots(dest: &mut BTreeMap<String, BTreeMap<String, String>>, roots: &[String], entries: &[Entry]) {
    for root in roots {
        let clean = root.trim().trim_start_matches("./").trim_end_matches('/').replace('\\', "/");
        if clean.is_empty() {
            continue;
        }
        let mut snap = BTreeMap::new();
        for e in entries {
            if memo::under(e.path(), &clean) {
                match e {
                    Entry::File { path, digest, .. } => {
                        snap.insert(path.clone(), digest.hash.clone());
                    }
                    Entry::Link { path, target } => {
                        snap.insert(path.clone(), format!("link {target}"));
                    }
                    Entry::Dir { .. } => {}
                }
            }
        }
        dest.insert(clean, snap);
    }
}

/// Returns whether a prior memo output root on disk still matches its recorded snapshot exactly
/// (no files added, deleted, or modified by an intervening non-memo step).
fn prior_output_intact(ws: &Path, root: &str, expected: Option<&BTreeMap<String, String>>) -> bool {
    let Some(expected) = expected else {
        // Unmaterialized pending hit has no non-memo step between hit and now; keep excluded.
        return true;
    };
    let clean = root.trim().trim_start_matches("./").trim_end_matches('/').replace('\\', "/");
    let Ok((entries, _)) = walk(ws, std::slice::from_ref(&clean)) else {
        return false;
    };
    let mut current = BTreeMap::new();
    for e in entries {
        match e {
            Entry::File { path, digest, .. } => {
                current.insert(path, digest.hash);
            }
            Entry::Link { path, target } => {
                current.insert(path, format!("link {target}"));
            }
            Entry::Dir { .. } => {}
        }
    }
    current == *expected
}

/// Filters `prior_outputs` to only those whose on-disk files are still intact against
/// `prior_digests`, plus `own_outputs` (which the current step produces).
fn intact_excluded_outputs(
    ws: &Path,
    prior_outputs: &[String],
    prior_digests: &BTreeMap<String, BTreeMap<String, String>>,
    own_outputs: &[String],
) -> Vec<String> {
    let mut out = Vec::new();
    for o in prior_outputs {
        let clean = o.trim().trim_start_matches("./").trim_end_matches('/').replace('\\', "/");
        if prior_output_intact(ws, &clean, prior_digests.get(&clean)) {
            out.push(o.clone());
        }
    }
    out.extend(own_outputs.iter().cloned());
    out
}

/// Parses clean git-tracked paths from `git ls-tree -r --full-tree HEAD` output.
fn parse_tracked_paths(listing: &str) -> BTreeSet<String> {
    listing
        .lines()
        .filter_map(|line| line.split_once('\t').map(|(_, path)| path.replace('\\', "/")))
        .collect()
}

/// Validates that a declared path stays strictly inside `ws` (no `..`, root, or drive escape).
fn safe_relative_declared(pattern: &str) -> Option<String> {
    let clean = pattern.trim().trim_start_matches("./").trim_end_matches('/');
    if clean.is_empty() || clean.contains(['*', '?', '[']) {
        return None;
    }
    let rel = Path::new(clean);
    if !rel.components().all(|c| matches!(c, std::path::Component::Normal(_))) {
        return None;
    }
    Some(clean.replace('\\', "/"))
}

/// Walks a declared workspace path (file or directory) including `.gitignore`d files while
/// SKIPPING clean git-tracked files already captured by `tracked` (AD-2 Blocker #13), rejecting
/// path escapes (`..` / symlink escapes outside `ws`), `.git`, and intact prior memo `outputs`.
fn collect_declared_disk_paths(
    ws: &Path,
    ws_canon: Option<&Path>,
    pattern: &str,
    outputs: &[String],
    tracked: &BTreeSet<String>,
    dirty: &BTreeSet<String>,
    out: &mut BTreeSet<String>,
) {
    let Some(clean) = safe_relative_declared(pattern) else { return };
    let root = ws.join(&clean);
    let Ok(meta) = std::fs::symlink_metadata(&root) else { return };
    if let Some(ws_root) = ws_canon
        && !super::stays_inside(ws_root, root.parent().unwrap_or(ws))
    {
        return;
    }
    if meta.is_file() || meta.file_type().is_symlink() {
        if !outputs.iter().any(|o| memo::under(&clean, o)) && !tracked.contains(&clean) && !dirty.contains(&clean) {
            out.insert(clean);
        }
        return;
    }
    if !meta.is_dir() {
        return;
    }
    if let Some(ws_root) = ws_canon
        && !super::stays_inside(ws_root, &root)
    {
        return;
    }
    let mut stack = vec![root];
    while let Some(dir) = stack.pop() {
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let p = e.path();
            if e.file_name() == ".git" {
                continue;
            }
            let rel = p.strip_prefix(ws).unwrap_or(&p).to_string_lossy().replace('\\', "/");
            if outputs.iter().any(|o| memo::under(&rel, o)) {
                continue;
            }
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                stack.push(p);
            } else if (ft.is_file() || ft.is_symlink()) && !tracked.contains(&rel) && !dirty.contains(&rel) {
                out.insert(rel);
            }
        }
    }
}

/// Computes memo inputs and the phase-2 `PathSet` from the git tree/listing,
/// `git status --ignored=matching`, and a direct disk walk of declared paths, ensuring `.gitignore`d
/// inputs and outputs always enter both the weak input digest and the strong key without hashing
/// clean git-tracked files (AD-2 Blocker #13).
pub(crate) fn collect_workspace_inputs(
    ws: &Path,
    declared: &[String],
    outputs: &[String],
    tree: &str,
    listing: &str,
    status_z: &[u8],
) -> Result<(BTreeMap<String, String>, PathSet), String> {
    let tracked = parse_tracked_paths(listing);
    let ws_canon = ws.canonicalize().ok();
    let mut dirty_paths: BTreeSet<String> = BTreeSet::new();
    let mut ignored_paths: BTreeSet<String> = BTreeSet::new();
    for entry in status_z.split(|b| *b == 0) {
        let Some(code) = entry.get(..2) else { continue };
        let Some(raw) = entry.get(3..) else { continue };
        if raw.is_empty() {
            continue;
        }
        let path = String::from_utf8_lossy(raw).replace('\\', "/");
        let path = path.trim_end_matches('/').to_owned();
        if path.is_empty() || path == ".git" || path.starts_with(".git/") || outputs.iter().any(|o| memo::under(&path, o)) {
            continue;
        }
        if code == b"!!" {
            ignored_paths.insert(path);
        } else {
            dirty_paths.insert(path);
        }
    }
    // Also walk explicitly declared non-glob paths on disk so `.gitignore`d files inside them are
    // always captured even if git elided them, skipping clean git-tracked files already in `listing`.
    for pat in declared {
        collect_declared_disk_paths(ws, ws_canon.as_deref(), pat, outputs, &tracked, &dirty_paths, &mut ignored_paths);
    }

    let in_scope = |p: &str| -> bool {
        if declared.is_empty() {
            return true;
        }
        declared.iter().any(|pat| {
            let pat = pat.trim().trim_start_matches("./").trim_end_matches('/');
            if pat.contains(['*', '?', '[']) {
                crate::ci::resources::glob_match(pat, p)
            } else {
                memo::under(p, pat)
            }
        })
    };

    let mut changed: BTreeMap<String, String> = BTreeMap::new();
    let mut reads: PathSet = PathSet::new();
    for p in dirty_paths.iter().filter(|p| in_scope(p)) {
        let full = ws.join(p);
        let (d, r) = hash_workspace_path(&full);
        changed.insert(p.clone(), d);
        reads.insert(p.clone(), r);
    }
    let has_glob = declared.iter().any(|pat| pat.contains(['*', '?', '[']));
    for p in ignored_paths {
        let full = ws.join(&p);
        if full.is_dir() {
            if !declared.is_empty() && !in_scope(&p) && !has_glob {
                continue;
            }
            let mut sub = BTreeSet::new();
            collect_declared_disk_paths(ws, ws_canon.as_deref(), &p, outputs, &tracked, &dirty_paths, &mut sub);
            for sp in sub.into_iter().filter(|sp| in_scope(sp)) {
                let (d, r) = hash_workspace_path(&ws.join(&sp));
                changed.insert(sp.clone(), d);
                reads.insert(sp, r);
            }
        } else if in_scope(&p) {
            let (d, r) = hash_workspace_path(&full);
            changed.insert(p.clone(), d);
            reads.insert(p, r);
        }
    }
    let inputs = memo::inputs_with_vfs(declared, tree, listing, &changed, &reads)?;
    Ok((inputs, reads))
}

fn hash_workspace_path(full: &Path) -> (String, Read) {
    match std::fs::symlink_metadata(full) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let target = std::fs::read_link(full).map(|t| format!("link {}", t.to_string_lossy())).unwrap_or_else(|_| "-".into());
            let digest = crate::util::sha256_hex(target.as_bytes());
            (target, Read::File(digest))
        }
        Ok(meta) if meta.is_file() => match crate::sync::blobs::hash_file(full) {
            Ok(h) => (h.clone(), Read::File(h)),
            Err(_) => ("-".into(), Read::Absent),
        },
        _ => ("-".into(), Read::Absent),
    }
}

#[cfg(test)]
mod gitignore_tests {
    use super::*;

    fn run_git(ws: &Path, args: &[&str]) -> anyhow::Result<Vec<u8>> {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
            .arg(ws)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()?;
        anyhow::ensure!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        Ok(out.stdout)
    }

    /// AD-2: `.gitignore`d input/output strong-key invalidation — mutating a `.gitignore`d file
    /// (invisible to plain `git status --porcelain`) MUST invalidate both weak input digest and
    /// strong key (0 stale hits!).
    #[test]
    fn ad2_gitignored_input_and_output_strong_key_invalidation_zero_stale_hits() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let ws = dir.path();
        run_git(ws, &["init", "-q"])?;
        std::fs::write(ws.join(".gitignore"), "*.gen\nbuild_cache/\n")?;
        std::fs::create_dir_all(ws.join("src"))?;
        std::fs::write(ws.join("src/main.rs"), "fn main() {}\n")?;
        run_git(ws, &["add", ".gitignore", "src/main.rs"])?;
        run_git(ws, &["commit", "-q", "-m", "init"])?;

        // Write `.gitignore`d input file and `.gitignore`d cached output file.
        std::fs::write(ws.join("src/generated.gen"), "gen-v1")?;
        std::fs::create_dir_all(ws.join("build_cache"))?;
        std::fs::write(ws.join("build_cache/artifact.bin"), "art-v1")?;

        // Confirm plain `git status --porcelain=v1` is completely blind to both `.gitignore`d files!
        let plain_status = run_git(ws, &["status", "--porcelain=v1", "-z", "--untracked-files=all", "--no-renames"])?;
        assert!(plain_status.is_empty(), "plain git status must ignore *.gen and build_cache/");

        let tree = String::from_utf8_lossy(&run_git(ws, &["rev-parse", "HEAD^{tree}"])?).trim().to_owned();
        let listing = String::from_utf8_lossy(&run_git(ws, &["ls-tree", "-r", "--full-tree", "HEAD"])?).into_owned();

        let compute_strong = |declared: &[String]| -> anyhow::Result<key::Key> {
            let status_z = run_git(ws, &["status", "--porcelain=v1", "-z", "--ignored=matching", "--untracked-files=all", "--no-renames"])?;
            let (inputs, reads) = collect_workspace_inputs(ws, declared, &[], &tree, &listing, &status_z).map_err(anyhow::Error::msg)?;
            let unit = Unit {
                kind: key::Kind::Step,
                definition: "build".into(),
                secrets: BTreeSet::new(),
                env: BTreeMap::new(),
                platform: Platform::default(),
                inputs,
                upstream: BTreeMap::new(),
                trust: "trusted:main".into(),
            };
            Ok(key::strong(&key::weak(&unit), &reads))
        };

        let k1 = compute_strong(&[])?;

        // Mutate `.gitignore`d input -> MUST invalidate strong key (0 stale hits).
        std::fs::write(ws.join("src/generated.gen"), "gen-v2")?;
        let k2 = compute_strong(&[])?;
        assert_ne!(k1, k2, "mutating a .gitignored input must invalidate strong key");

        // Mutate `.gitignore`d build output -> MUST invalidate strong key too.
        std::fs::write(ws.join("build_cache/artifact.bin"), "art-v2")?;
        let k3 = compute_strong(&[])?;
        assert_ne!(k2, k3, "mutating a .gitignored output must invalidate strong key");

        // Also works with explicitly declared input directory containing `.gitignore`d files.
        let d_src = vec!["src".to_owned()];
        let kd1 = compute_strong(&d_src)?;
        std::fs::write(ws.join("src/generated.gen"), "gen-v3")?;
        let kd2 = compute_strong(&d_src)?;
        assert_ne!(kd1, kd2, "mutating a .gitignored file inside declared input dir must invalidate strong key");

        // Restoring original contents yields exact original strong key.
        std::fs::write(ws.join("src/generated.gen"), "gen-v1")?;
        std::fs::write(ws.join("build_cache/artifact.bin"), "art-v1")?;
        assert_eq!(compute_strong(&[])?, k1);
        Ok(())
    }

    /// AD-2 Blocker #13: Clean git-tracked files in declared dirs are NOT re-hashed into `reads`,
    /// `..` escape patterns cannot read outside `ws`, and mutating a prior memo step's output via
    /// an intervening non-memo step invalidates the downstream step's strong key.
    #[test]
    fn ad2_clean_tracked_skipped_escape_rejected_and_mutated_prior_output_invalidates() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join("src"))?;
        std::fs::write(dir.path().join("outside_secret.txt"), "secret-outside")?;
        run_git(&ws, &["init", "-q"])?;
        std::fs::write(ws.join(".gitignore"), "*.gen\nout/\n")?;
        std::fs::write(ws.join("src/clean.rs"), "pub fn clean() {}\n")?;
        run_git(&ws, &["add", ".gitignore", "src/clean.rs"])?;
        run_git(&ws, &["commit", "-q", "-m", "init"])?;
        std::fs::write(ws.join("src/extra.gen"), "ignored-input")?;

        let tree = String::from_utf8_lossy(&run_git(&ws, &["rev-parse", "HEAD^{tree}"])?).trim().to_owned();
        let listing = String::from_utf8_lossy(&run_git(&ws, &["ls-tree", "-r", "--full-tree", "HEAD"])?).into_owned();
        let status_z = run_git(&ws, &["status", "--porcelain=v1", "-z", "--ignored=matching", "--untracked-files=all", "--no-renames"])?;

        // 1. Clean tracked `src/clean.rs` must NOT be hashed into `reads`; only `.gitignore`d `src/extra.gen` is.
        let declared = vec!["src".to_owned(), "../outside_secret.txt".to_owned()];
        let (_, reads) = collect_workspace_inputs(&ws, &declared, &[], &tree, &listing, &status_z).map_err(anyhow::Error::msg)?;
        assert!(reads.contains_key("src/extra.gen"), "ignored file in declared dir captured");
        assert!(!reads.contains_key("src/clean.rs"), "clean git-tracked file must NOT be re-hashed from disk");
        assert!(!reads.keys().any(|k| k.contains("outside_secret")), "path traversal outside ws must be rejected");

        // 2. Prior memo output `out/bin`: excluded while intact, INCLUDED once a non-memo step mutates it!
        std::fs::create_dir_all(ws.join("out"))?;
        std::fs::write(ws.join("out/bin"), "memo-v1")?;
        let (entries, _) = walk(&ws, &["out".to_owned()])?;
        let mut snapshots = BTreeMap::new();
        record_output_snapshots(&mut snapshots, &["out".to_owned()], &entries);

        let status_out = run_git(&ws, &["status", "--porcelain=v1", "-z", "--ignored=matching", "--untracked-files=all", "--no-renames"])?;
        let intact_excl = intact_excluded_outputs(&ws, &["out".to_owned()], &snapshots, &[]);
        assert_eq!(intact_excl, vec!["out".to_owned()], "intact prior memo output stays excluded");
        let (_, reads_intact) = collect_workspace_inputs(&ws, &[], &intact_excl, &tree, &listing, &status_out).map_err(anyhow::Error::msg)?;
        assert!(!reads_intact.contains_key("out/bin"), "intact prior output omitted from reads");

        // Intervening non-memo step mutates `out/bin`!
        std::fs::write(ws.join("out/bin"), "mutated-by-non-memo-step")?;
        let after_mut_excl = intact_excluded_outputs(&ws, &["out".to_owned()], &snapshots, &[]);
        assert!(after_mut_excl.is_empty(), "mutated prior memo output must NOT stay excluded");
        let (_, reads_mutated) = collect_workspace_inputs(&ws, &[], &after_mut_excl, &tree, &listing, &status_out).map_err(anyhow::Error::msg)?;
        assert!(reads_mutated.contains_key("out/bin"), "mutated prior memo output enters reads to invalidate downstream strong key");
        Ok(())
    }

    /// AD-2 Round-2 Blocker #2: Runner gates audit sampling cleanly (host-only, empty pending,
    /// `wd` inside `ws`, no raw `ws` path in script/env), stages synchronously into same-volume
    /// `<work_dir>/_audit/<id>` (never `/tmp`), reproduces the exact `Replay::encode()` digest for
    /// deterministic steps (heredocs, `KILN_OUTPUT`, `GITHUB_ENV`, `KILN_RUN_ENV`, `GITHUB_PATH`,
    /// `KILN_OUTPUT_JSON`, output files -> match, zero false quarantine), detects nondeterminism,
    /// aborts promptly on leg cancel without posting a false mismatch, and removes `_audit/<id>`
    /// unconditionally via RAII drop guard.
    #[test]
    fn ad2_runner_audit_sample_parsing_and_background_reexec_reports_mismatch() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let lookup_json = json!({
                "key": "a".repeat(64),
                "audit_sample": true,
                "throwaway_clone": false,
                "warning": "nondeterminism detected on previous run",
            });
            let (warning, audit_sample, throwaway) = parse_lookup_hit_meta(&lookup_json);
            assert!(audit_sample, "audit_sample must be parsed from lookup JSON");
            assert!(!throwaway);
            assert_eq!(warning.as_deref(), Some("nondeterminism detected on previous run"));

            let dir = tempfile::tempdir()?;
            let work_dir = dir.path().join("work");
            let ws = work_dir.join("leg-1/repo");
            std::fs::create_dir_all(ws.join("sub"))?;
            std::fs::write(ws.join("seed.txt"), "live-untouched")?;
            let outside_wd = dir.path().join("outside");
            std::fs::create_dir_all(&outside_wd)?;

            // 1. Eligibility gates: container, pending hits, wd outside ws, raw live ws in script or env -> skipped!
            let clean_env = BTreeMap::new();
            assert!(audit_step_eligible(false, true, &ws, &ws, "echo ok", &clean_env).is_none(), "container steps skip audit");
            assert!(audit_step_eligible(true, false, &ws, &ws, "echo ok", &clean_env).is_none(), "non-empty pending skips audit");
            assert!(audit_step_eligible(true, true, &ws, &outside_wd, "echo ok", &clean_env).is_none(), "wd outside ws skips audit");
            assert!(
                audit_step_eligible(true, true, &ws, &ws, &format!("cat {}/seed.txt", ws.display()), &clean_env).is_none(),
                "raw live ws embedded in script skips audit"
            );
            let mut leaky_ws_env = BTreeMap::new();
            leaky_ws_env.insert("OUT_DIR".into(), format!("{}/out", ws.display()));
            assert!(audit_step_eligible(true, true, &ws, &ws, "echo ok", &leaky_ws_env).is_none(), "raw live ws in non-GITHUB_WORKSPACE env skips audit");
            assert_eq!(audit_step_eligible(true, true, &ws, &ws.join("sub"), "echo ok", &clean_env), Some(PathBuf::from("sub")));

            let unit = Unit {
                kind: key::Kind::Step,
                definition: "audit-step".into(),
                secrets: BTreeSet::new(),
                env: BTreeMap::new(),
                platform: Platform::default(),
                inputs: BTreeMap::new(),
                upstream: BTreeMap::new(),
                trust: "trusted:main".into(),
            };
            let base_env = BTreeMap::from([("KEEP".to_owned(), "same".to_owned())]);
            let mut base_path = PrependPath::default();
            base_path.add("/existing/bin");
            let mk_job = |script: &str, timeout: Duration| AuditJob {
                unit: unit.clone(),
                reads: PathSet::new(),
                step: 0,
                script: script.to_owned(),
                shell: if cfg!(windows) { Some("cmd".into()) } else { Some("sh".into()) },
                wd_rel: PathBuf::new(),
                orig_ws: ws.clone(),
                env: BTreeMap::new(),
                base_env: base_env.clone(),
                base_path: base_path.clone(),
                orig_temp: work_dir.join("leg-1/_temp"),
                masker: kiln_ci::runner::mask::Masker::default(),
                own_tokens: Vec::new(),
                outputs: vec!["out.txt".into()],
                timeout,
            };

            let cancel = crate::rt::Shutdown::new();
            let kill = crate::rt::Shutdown::new();
            let audit_stop = crate::rt::Shutdown::new();
            let audit_root = work_dir.join("_audit");
            let cow_supported = crate::runner::warm::clones(&work_dir) == kiln_ci::work::slots::Clones::Cow;

            // 2. Deterministic step: exact env/envfiles parity (`GITHUB_OUTPUT` heredoc, `KILN_OUTPUT`,
            //    `GITHUB_ENV` diff against base_env, `KILN_RUN_ENV`, `GITHUB_PATH` diff, `KILN_OUTPUT_JSON`,
            //    and `out.txt` file) produces the EXACT `Replay::encode()` digest twice (zero false quarantine!).
            let det_script = if cfg!(windows) {
                "echo k1=v1>>%GITHUB_OUTPUT%\r\necho k2=v2>>%KILN_OUTPUT%\r\necho KEEP=same>>%GITHUB_ENV%\r\necho NEW_V=42>>%GITHUB_ENV%\r\necho RUN_K=rv>>%KILN_RUN_ENV%\r\necho /added/bin>>%GITHUB_PATH%\r\necho {\"name\":\"typed\",\"value\":7}>>%KILN_OUTPUT_JSON%\r\necho deterministic>out.txt"
            } else {
                "printf 'k1<<EOF\\nline1\\nline2\\nEOF\\n' >> \"$GITHUB_OUTPUT\"\nprintf 'k2=v2\\n' >> \"$KILN_OUTPUT\"\nprintf 'KEEP=same\\nNEW_V=42\\n' >> \"$GITHUB_ENV\"\nprintf 'RUN_K=rv\\n' >> \"$KILN_RUN_ENV\"\nprintf '/existing/bin\\n/added/bin\\n' >> \"$GITHUB_PATH\"\nprintf '{\"name\":\"typed\",\"value\":7}\\n' >> \"$KILN_OUTPUT_JSON\"\nprintf 'deterministic' > out.txt\n"
            };
            let staged1 = stage_audit_clone_in(&work_dir, &ws, mk_job(det_script, Duration::from_secs(30)), cow_supported)
                .ok_or_else(|| anyhow::anyhow!("audit staging should succeed"))?;
            assert!(staged1.clone_ws.starts_with(&audit_root), "audit clone must live inside same-volume <work_dir>/_audit (never /tmp)");
            let audit_dir1 = staged1.guard.dir.clone().ok_or_else(|| anyhow::anyhow!("missing guard dir"))?;
            assert!(audit_dir1.is_dir());
            let r1 = execute_staged_audit(&staged1, &cancel, &kill, &audit_stop).await?.ok_or_else(|| anyhow::anyhow!("deterministic audit 1 must complete"))?;
            staged1.guard.cleanup().await;
            assert!(!audit_dir1.exists(), "audit directory must be unconditionally removed after completion");

            let staged2 = stage_audit_clone_in(&work_dir, &ws, mk_job(det_script, Duration::from_secs(30)), cow_supported)
                .ok_or_else(|| anyhow::anyhow!("audit staging 2 should succeed"))?;
            let r2 = execute_staged_audit(&staged2, &cancel, &kill, &audit_stop).await?.ok_or_else(|| anyhow::anyhow!("deterministic audit 2 must complete"))?;
            staged2.guard.cleanup().await;

            assert_eq!(r1.encode(), r2.encode(), "deterministic step must reproduce exact Replay::encode() digest (no false quarantine)");
            #[cfg(unix)]
            assert_eq!(r1.outputs.get("k1").map(String::as_str), Some("line1\nline2"), "heredoc GITHUB_OUTPUT must parse via envfiles::pairs");
            assert_eq!(r1.outputs.get("k2").map(String::as_str), Some("v2"));
            assert_eq!(r1.outputs.get("typed").map(String::as_str), Some("7"));
            assert_eq!(r1.json.get("typed").map(String::as_str), Some("7"));
            assert_eq!(r1.env.get("NEW_V").map(String::as_str), Some("42"));
            assert!(!r1.env.contains_key("KEEP"), "unchanged base_env var must be diffed out like memo_keep");
            assert_eq!(r1.run_env, vec![("RUN_K".to_owned(), "rv".to_owned())]);
            assert_eq!(r1.path, vec!["/added/bin".to_owned()]);
            assert!(r1.files.is_some());

            // 3. Nondeterministic step diverges from `r1.encode()` while leaving live workspace untouched.
            let div_script = if cfg!(windows) {
                "echo k2=diverged>>%GITHUB_OUTPUT%\r\necho diverged>out.txt"
            } else {
                "printf 'k2=diverged\\n' >> \"$GITHUB_OUTPUT\"\nprintf 'diverged' > out.txt\n"
            };
            let staged_div = stage_audit_clone_in(&work_dir, &ws, mk_job(div_script, Duration::from_secs(30)), cow_supported)
                .ok_or_else(|| anyhow::anyhow!("divergent audit staging should succeed"))?;
            let r_div = execute_staged_audit(&staged_div, &cancel, &kill, &audit_stop).await?.ok_or_else(|| anyhow::anyhow!("divergent audit must complete"))?;
            staged_div.guard.cleanup().await;
            assert_ne!(r_div.encode(), r1.encode(), "divergent audit must differ from recorded Replay");
            assert!(!ws.join("out.txt").exists(), "live workspace must never be mutated by throwaway audit clone");
            assert_eq!(std::fs::read_to_string(ws.join("seed.txt"))?, "live-untouched");

            // 4. Leg cancellation aborts slow audit subprocess cleanly (returns None, no false mismatch)
            //    and RAII guard unconditionally removes `_audit/<id>`.
            #[cfg(unix)]
            {
                let cancel_slow = crate::rt::Shutdown::new();
                let cancel_trigger = cancel_slow.clone();
                let staged_slow = stage_audit_clone_in(&work_dir, &ws, mk_job("sleep 30", Duration::from_secs(30)), cow_supported)
                    .ok_or_else(|| anyhow::anyhow!("slow audit staging should succeed"))?;
                let slow_dir = staged_slow.guard.dir.clone().ok_or_else(|| anyhow::anyhow!("missing slow dir"))?;
                let started = Instant::now();
                let (res, ()) = futures::future::join(
                    execute_staged_audit(&staged_slow, &cancel_slow, &kill, &audit_stop),
                    async move {
                        crate::rt::sleep_until(Instant::now() + Duration::from_millis(80)).await;
                        cancel_trigger.cancel();
                    },
                )
                .await;
                assert!(res?.is_none(), "cancelled audit must return None (never false mismatch)");
                assert!(started.elapsed() < Duration::from_secs(5), "cancelled audit must terminate promptly");
                drop(staged_slow);
                assert!(!slow_dir.exists(), "RAII Drop guard must remove _audit/<id> on cancel/drop");
            }

            // 5. Empty-output snapshot (P3 #8): empty snapshot invalidates if a non-memo step later writes files!
            let mut snaps = BTreeMap::new();
            record_output_snapshots(&mut snaps, &["dist".to_owned()], &[]);
            assert!(prior_output_intact(&ws, "dist", snaps.get("dist")), "empty dist dir matches empty snapshot");
            std::fs::create_dir_all(ws.join("dist"))?;
            std::fs::write(ws.join("dist/new.bin"), b"later-step")?;
            assert!(!prior_output_intact(&ws, "dist", snaps.get("dist")), "later non-memo file creation must invalidate empty-output snapshot");
            Ok(())
        })
    }

    /// P1 #5: Background audit isolates `KILN_WORKSPACE`/`RUNNER_WORKSPACE`/workspace-prefixed `PATH`,
    /// blanks live mutation tokens, normalizes `clone_ws -> orig_ws` & `audit_tmp -> orig_temp` in
    /// outputs/env/path, rejects files baking `clone_ws`, scrubs pre-masked and `::add-mask::`
    /// secrets before POSTing, and keeps `LegMemoGuard` alive across `Chain::clone` until final drop.
    #[test]
    fn ad2_audit_isolation_token_blanking_normalization_secret_scrub_and_chain_guard() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let work_dir = dir.path().join("work");
            let ws = work_dir.join("leg-2/repo");
            let orig_temp = work_dir.join("leg-2/_temp");
            std::fs::create_dir_all(ws.join("bin"))?;
            std::fs::create_dir_all(&orig_temp)?;
            std::fs::write(ws.join("seed.txt"), "untouched")?;

            // Eligibility allows rewritten workspace env vars + PATH, but still rejects arbitrary env vars holding raw ws.
            let mut allowed_env = BTreeMap::new();
            allowed_env.insert("GITHUB_WORKSPACE".into(), ws.to_string_lossy().into_owned());
            allowed_env.insert("KILN_WORKSPACE".into(), ws.to_string_lossy().into_owned());
            allowed_env.insert("RUNNER_WORKSPACE".into(), ws.to_string_lossy().into_owned());
            allowed_env.insert("PATH".into(), format!("{}:/usr/bin", ws.join("bin").display()));
            assert!(audit_step_eligible(true, true, &ws, &ws, "echo ok", &allowed_env).is_some());

            let unit = Unit {
                kind: key::Kind::Step,
                definition: "p1-5-audit".into(),
                secrets: BTreeSet::new(),
                env: BTreeMap::new(),
                platform: Platform::default(),
                inputs: BTreeMap::new(),
                upstream: BTreeMap::new(),
                trust: "trusted:main".into(),
            };
            let cancel = crate::rt::Shutdown::new();
            let kill = crate::rt::Shutdown::new();
            let audit_stop = crate::rt::Shutdown::new();

            #[cfg(unix)]
            {
                let mut masker = kiln_ci::runner::mask::Masker::default();
                let _ = masker.add("super-secret-value");
                let mut base_env_map = BTreeMap::new();
                base_env_map.insert("KILN_WORKSPACE".into(), ws.to_string_lossy().into_owned());
                base_env_map.insert("RUNNER_WORKSPACE".into(), ws.parent().unwrap_or(&ws).to_string_lossy().into_owned());
                base_env_map.insert("PATH".into(), format!("{}:/usr/bin:/bin", ws.join("bin").display()));
                base_env_map.insert("KILN_TOKEN".into(), "live-kiln-tok".into());
                base_env_map.insert("ACTIONS_RUNTIME_TOKEN".into(), "live-rt-tok".into());
                base_env_map.insert("ACTIONS_CACHE_URL".into(), "https://live.cache/".into());
                base_env_map.insert("ACTIONS_RESULTS_URL".into(), "https://live.results/".into());
                base_env_map.insert("ACTIONS_ID_TOKEN_REQUEST_TOKEN".into(), "live-oidc-tok".into());
                base_env_map.insert("GH_TOKEN".into(), "live-kiln-tok".into());

                let mk_p1_job = |script: &str, outputs: Vec<String>| AuditJob {
                    unit: unit.clone(),
                    reads: PathSet::new(),
                    step: 0,
                    script: script.to_owned(),
                    shell: Some("sh".into()),
                    wd_rel: PathBuf::new(),
                    orig_ws: ws.clone(),
                    env: base_env_map.clone(),
                    base_env: BTreeMap::new(),
                    base_path: PrependPath::default(),
                    orig_temp: orig_temp.clone(),
                    masker: masker.clone(),
                    own_tokens: vec!["live-kiln-tok".into(), "live-rt-tok".into(), "live-oidc-tok".into()],
                    outputs,
                    timeout: Duration::from_secs(30),
                };

                // 1. Live mutation tokens are blanked, workspace vars + PATH point to clone_ws (never live ws),
                //    and deterministic `$GITHUB_WORKSPACE`/`$KILN_WORKSPACE`/`$PWD`/`$RUNNER_TEMP` outputs
                //    normalize back to `orig_ws`/`orig_temp`!
                let iso_script = r#"
printf 'toks=%s|%s|%s|%s|%s|%s\n' "$KILN_TOKEN" "$ACTIONS_RUNTIME_TOKEN" "$ACTIONS_CACHE_URL" "$ACTIONS_RESULTS_URL" "$ACTIONS_ID_TOKEN_REQUEST_TOKEN" "$GH_TOKEN" >> "$GITHUB_OUTPUT"
printf 'kw=%s\n' "$KILN_WORKSPACE/sub" >> "$GITHUB_OUTPUT"
printf 'rw=%s\n' "$RUNNER_WORKSPACE/sub" >> "$GITHUB_OUTPUT"
printf 'gw=%s\n' "$GITHUB_WORKSPACE/dist" >> "$GITHUB_OUTPUT"
printf 'tmp=%s\n' "$RUNNER_TEMP/scratch" >> "$GITHUB_OUTPUT"
printf 'path_first=%s\n' "${PATH%%:*}" >> "$GITHUB_OUTPUT"
printf '%s/bin\n' "$PWD" >> "$GITHUB_PATH"
printf 'OUT_WS=%s/out\n' "$GITHUB_WORKSPACE" >> "$GITHUB_ENV"
"#;
                let staged_iso = stage_audit_clone_in(&work_dir, &ws, mk_p1_job(iso_script, Vec::new()), false)
                    .ok_or_else(|| anyhow::anyhow!("stage iso"))?;
                let r_iso = execute_staged_audit(&staged_iso, &cancel, &kill, &audit_stop)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("iso audit should succeed"))?;
                staged_iso.guard.cleanup().await;
                assert_eq!(r_iso.outputs.get("toks").map(String::as_str), Some("|||||"), "all live mutation tokens must be blanked");
                let expected_ws = ws.to_string_lossy().into_owned();
                let expected_ws_canon = ws.canonicalize()?.to_string_lossy().into_owned();
                let expected_tmp = orig_temp.to_string_lossy().into_owned();
                assert_eq!(r_iso.outputs.get("kw").map(String::as_str), Some(format!("{expected_ws}/sub").as_str()));
                assert_eq!(r_iso.outputs.get("rw").map(String::as_str), Some(format!("{expected_ws}/sub").as_str()));
                assert_eq!(r_iso.outputs.get("gw").map(String::as_str), Some(format!("{expected_ws}/dist").as_str()));
                assert_eq!(r_iso.outputs.get("tmp").map(String::as_str), Some(format!("{expected_tmp}/scratch").as_str()));
                assert_eq!(r_iso.outputs.get("path_first").map(String::as_str), Some(format!("{expected_ws}/bin").as_str()));
                assert_eq!(r_iso.env.get("OUT_WS").map(String::as_str), Some(format!("{expected_ws}/out").as_str()));
                assert!(
                    r_iso.path.iter().any(|p| p == &format!("{expected_ws_canon}/bin") || p == &format!("{expected_ws}/bin")),
                    "normalized $PWD/bin must match orig_ws/bin: {:?}",
                    r_iso.path
                );

                // 2. Output file containing `$PWD` (`clone_ws`) skips audit cleanly (no false quarantine).
                let bake_script = "printf 'baked=%s\\n' \"$PWD\" > out.txt\n";
                let staged_bake = stage_audit_clone_in(&work_dir, &ws, mk_p1_job(bake_script, vec!["out.txt".into()]), false)
                    .ok_or_else(|| anyhow::anyhow!("stage bake"))?;
                let r_bake = execute_staged_audit(&staged_bake, &cancel, &kill, &audit_stop).await?;
                staged_bake.guard.cleanup().await;
                assert!(r_bake.is_none(), "output file embedding clone_ws must skip audit cleanly");

                // 3. Pre-masked leg secret written to GITHUB_OUTPUT is scrubbed (returns None, never POSTed).
                let secret_script = "printf 'leak=prefix-super-secret-value-suffix\\n' >> \"$GITHUB_OUTPUT\"\n";
                let staged_sec = stage_audit_clone_in(&work_dir, &ws, mk_p1_job(secret_script, Vec::new()), false)
                    .ok_or_else(|| anyhow::anyhow!("stage sec"))?;
                let r_sec = execute_staged_audit(&staged_sec, &cancel, &kill, &audit_stop).await?;
                staged_sec.guard.cleanup().await;
                assert!(r_sec.is_none(), "pre-masked secret in Replay must skip audit POST");

                // 4. Dynamic `::add-mask::` emitted during audit skips audit POST cleanly.
                let mask_script = "printf '::add-mask::dyn-secret\\n'\nprintf 'ok=1\\n' >> \"$GITHUB_OUTPUT\"\n";
                let staged_mask = stage_audit_clone_in(&work_dir, &ws, mk_p1_job(mask_script, Vec::new()), false)
                    .ok_or_else(|| anyhow::anyhow!("stage mask"))?;
                let r_mask = execute_staged_audit(&staged_mask, &cancel, &kill, &audit_stop).await?;
                staged_mask.guard.cleanup().await;
                assert!(r_mask.is_none(), "::add-mask:: in audit stdout must skip audit POST");
            }

            // 5. `Chain` cloning (for `background:`/`parallel:` steps) keeps `LegMemoGuard` alive until final drop.
            let digest = format!("p1-5-chain-guard-{}", crate::util::new_id());
            let mut chain_main = Chain::default();
            let guard = chain_main.ensure_leg_guard(&format!("job-{}", crate::util::new_id()));
            let stop_watch = guard.audit_stop.clone();
            crate::runner::cache::pin_leg_chunks(&guard.pin_id, std::slice::from_ref(&digest));
            drop(guard);

            let chain_bg = chain_main.clone();
            assert!(crate::runner::cache::is_chunk_pinned(&digest));
            assert!(!stop_watch.is_cancelled());

            drop(chain_bg);
            assert!(crate::runner::cache::is_chunk_pinned(&digest), "dropping cloned Chain must NOT unpin leg chunks");
            assert!(!stop_watch.is_cancelled(), "dropping cloned Chain must NOT cancel background audit");

            drop(chain_main);
            assert!(!crate::runner::cache::is_chunk_pinned(&digest), "final Chain drop must release leg chunk lease");
            assert!(stop_watch.is_cancelled(), "final Chain drop must cancel background audit");
            Ok(())
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::exec::{Up, Uplink};
    use crate::proto::{AgentMsg, JobResult};
    use crate::rt::Shutdown;
    use kiln_ci::wire::{AssignmentV2, JobEventV2};
    use std::sync::Arc;

    /// What a leg sent: its logs by step and its events.
    struct Sent {
        result: JobResult,
        logs: BTreeMap<u32, String>,
        events: Vec<JobEventV2>,
    }

    impl Sent {
        fn finished(&self, idx: u32) -> Option<(Conclusion, Option<i32>, BTreeMap<String, String>)> {
            self.events.iter().find_map(|e| match e {
                JobEventV2::StepFinished { idx: i, outcome, exit_code, outputs, .. } if *i == idx => Some((*outcome, *exit_code, outputs.clone())),
                _ => None,
            })
        }

        fn log(&self, idx: u32) -> &str {
            self.logs.get(&idx).map_or("", String::as_str)
        }

        fn notices(&self, idx: u32) -> Vec<&str> {
            self.events.iter().filter_map(|e| match e {
                JobEventV2::Annotation { idx: i, level, message, .. } if *i == idx && level == "notice" => Some(message.as_str()),
                _ => None,
            }).collect()
        }
    }

    fn git(dir: &Path, args: &[&str]) -> anyhow::Result<()> {
        let o = std::process::Command::new("git").args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "init.defaultBranch=main", "-c", "commit.gpgsign=false"]).args(args).current_dir(dir).env("GIT_CONFIG_NOSYSTEM", "1").env("GIT_CONFIG_GLOBAL", "/dev/null").output()?;
        anyhow::ensure!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        Ok(())
    }

    /// The first job of `workflow` (the kiln dialect), run as `leg` of `run` against the server at
    /// `base`, in a workspace holding `files` as one commit; what it sent goes into `hub`'s logs, as
    /// a server keeps them.
    async fn run(hub: &crate::hub::Hub, base: &str, token: &str, (run, leg): (&str, &str), work: &Path, workflow: &str, files: &[(&str, &str)]) -> anyhow::Result<Sent> {
        let (w, d) = kiln_ci::wf::parse_workflow(".kiln/ci.yaml", workflow, kiln_ci::expr::Dialect::Kiln);
        anyhow::ensure!(d.iter().all(|x| !x.is_error()), "{d:?}");
        let job = w.and_then(|w| w.jobs.into_iter().next()).ok_or_else(|| anyhow::anyhow!("no job"))?;
        let ws = super::super::Layout::new(work, leg, "acme/app", None).workspace;
        std::fs::create_dir_all(&ws)?;
        for (p, text) in files {
            let full = ws.join(p);
            if let Some(dir) = full.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(full, text)?;
        }
        git(&ws, &["init", "-q"])?;
        git(&ws, &["add", "."])?;
        git(&ws, &["commit", "-qm", "files"])?;
        let a = AssignmentV2 {
            job_id: leg.into(),
            run_id: run.into(),
            repo: "acme/app".into(),
            dialect: "kiln".into(),
            steps: job.steps.clone(),
            job_env: job.env.clone(),
            contexts: kiln_ci::wire::Contexts { github: json!({ "event_name": "push", "ref": "refs/heads/main", "sha": "abc123", "repository": "acme/app", "event": {} }), ..Default::default() },
            runtime: kiln_ci::wire::Runtime { results_url: base.into(), runtime_token: token.into(), ..Default::default() },
            timeout_minutes: 5,
            trusted: true,
            ..AssignmentV2::default()
        };
        let (tx, rx) = crate::memory::queue::unbounded(&crate::memory::owners::CHANNELS);
        let l = Leg { a, work_dir: work.to_path_buf(), runner_name: "runner-a".into(), up: Uplink(tx), cancel: Shutdown::new(), kill: Shutdown::new(), http: Arc::new(crate::http::client::Client::public()?), warm: Default::default(), cache_max: None };
        let result = l.run().await;
        let (mut logs, mut events) = (BTreeMap::<u32, String>::new(), Vec::new());
        while let Ok(m) = rx.try_recv() {
            match m {
                Up::Log(c) => {
                    hub.logs.append(&c.job, c.idx, &c.data);
                    logs.entry(c.idx).or_default().push_str(&String::from_utf8_lossy(&c.data));
                }
                Up::Msg(AgentMsg::JobEvent { json, .. }) => events.push(serde_json::from_str(&json)?),
                _ => {}
            }
        }
        Ok(Sent { result, logs, events })
    }

    const WORKFLOW: &str = r#"on: push
jobs:
  build:
    runs-on: local
    steps:
      - id: build
        run: |
          mkdir -p out
          echo "built $(cat src/version) as $RANDOM$RANDOM$RANDOM" | tee out/bin
          chmod +x out/bin
          echo "made=yes" >> "$GITHUB_OUTPUT"
          echo "MODE=built" >> "$GITHUB_ENV"
        memo: { inputs: [src], outputs: [out] }
      - run: echo "tested $(cat out/bin) in $MODE with ${{ steps.build.outputs.made }}"; test -x out/bin
      - run: echo "checked as $RANDOM$RANDOM$RANDOM"; test -f ok
        memo: check
        continue-on-error: true
"#;

    /// W24-R07, the runner and the server together: a memo step's success is kept with its files;
    /// the next leg on the same inputs doesn't run it (its log is the first's, its outputs and the
    /// variable it set are replayed, it says where it came from), and the step after it, which
    /// runs, finds the files it left; a failed memo step is never kept, so it runs again.
    #[test]
    fn w24_r07_a_hit_replays_the_step_without_running_it_and_failures_are_never_reused() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            let first_token = crate::ci::services::memo::tests::leg(&hub, "acme/app", "run1", "leg1", true).await?;
            let second_token = crate::ci::services::memo::tests::leg(&hub, "acme/app", "run2", "leg2", true).await?;
            let base = crate::ci::services::memo::tests::serve(Arc::clone(&hub))?;
            let work = tempfile::tempdir()?;
            let files = [("src/version", "1\n"), ("README.md", "memo\n")];
            let first = run(&hub, &base, &first_token, ("run1", "leg1"), work.path(), WORKFLOW, &files).await?;
            anyhow::ensure!(first.result.status == crate::store::Status::Succeeded, "{:?}\n{:?}", first.result, first.logs);
            let built = first.log(0).lines().find(|l| l.starts_with("built 1 as ")).map(str::to_owned).ok_or_else(|| anyhow::anyhow!("it built: {:?}", first.logs))?;
            anyhow::ensure!(first.log(0).contains("memo: kept for reuse"), "{}", first.log(0));
            anyhow::ensure!(first.log(1).contains(&format!("tested {built} in built with yes")), "{}", first.log(1));
            anyhow::ensure!(first.log(2).contains("not kept for reuse") && first.finished(2).is_some_and(|f| f.0 == Conclusion::Failure), "{}", first.log(2));
            let checked = first.log(2).lines().find(|l| l.starts_with("checked as ")).map(str::to_owned).unwrap_or_default();

            let second = run(&hub, &base, &second_token, ("run2", "leg2"), work.path(), WORKFLOW, &files).await?;
            anyhow::ensure!(second.result.status == crate::store::Status::Succeeded, "{:?}\n{:?}", second.result, second.logs);
            // The memo step wasn't run: nothing it printed came from this leg, and it says where
            // its result came from; its log is the first leg's, its outputs the first's.
            anyhow::ensure!(!second.log(0).contains("built 1 as"), "it ran: {}", second.log(0));
            anyhow::ensure!(second.log(0).contains("Reused from run #1 (run1)"), "{}", second.log(0));
            anyhow::ensure!(second.notices(0).iter().any(|n| n.contains("run #1 (run1)")), "{:?}", second.events);
            let copied = String::from_utf8_lossy(&hub.logs.read("leg2", 0).await).into_owned();
            anyhow::ensure!(copied.contains(&built), "the source's log: {copied}");
            let (outcome, exit, outputs) = second.finished(0).ok_or_else(|| anyhow::anyhow!("no end"))?;
            anyhow::ensure!(outcome == Conclusion::Success && exit == Some(0) && outputs.get("made").map(String::as_str) == Some("yes"), "{outcome:?} {exit:?} {outputs:?}");
            // The step after it ran, on the files the first leg's build left, its variable set.
            anyhow::ensure!(second.log(1).contains("put in place first") && second.log(1).contains(&format!("tested {built} in built with yes")), "{}", second.log(1));
            // The failed memo step was never kept: it ran again.
            let again = second.log(2).lines().find(|l| l.starts_with("checked as ")).map(str::to_owned).unwrap_or_default();
            anyhow::ensure!(!again.is_empty() && again != checked && !second.log(2).contains("Reused"), "{}", second.log(2));
            Ok(())
        })
    }

    #[test]
    fn w24_r05_memo_host_login_env_merge_and_probe_command_parity() {
        let login = vec![
            ("RUSTFLAGS".to_owned(), "-C target-cpu=native".to_owned()),
            ("GOFLAGS".to_owned(), "-mod=vendor".to_owned()),
            ("CUSTOM_MEMO_VAR".to_owned(), "from-login".to_owned()),
            ("UNRELATED_LOGIN_VAR".to_owned(), "ignored-in-key".to_owned()),
            ("RUSTUP_HOME".to_owned(), "/opt/rustup".to_owned()),
            ("STEP_OVERRIDDEN".to_owned(), "from-login".to_owned()),
            ("KILN".to_owned(), "1".to_owned()),
            ("KILN_TOKEN".to_owned(), "secret".to_owned()),
            ("PATH".to_owned(), "/wrong/login/path".to_owned()),
            ("TMPDIR".to_owned(), "/wrong/tmp".to_owned()),
        ];
        let memo_env = vec!["CUSTOM_MEMO_VAR".to_owned(), "STEP_OVERRIDDEN".to_owned(), "KILN_TOKEN".to_owned(), "TMPDIR".to_owned()];
        let step_env = BTreeMap::from([("STEP_OVERRIDDEN".to_owned(), "from-step".to_owned()), ("RUSTUP_TOOLCHAIN".to_owned(), "nightly".to_owned())]);

        // Host run: missing login TOOLCHAIN_ENV + memo.env are merged; runner std::env and step_env win; skipped vars never enter.
        let mut all = BTreeMap::from([("GOFLAGS".to_owned(), "-mod=readonly".to_owned())]);
        merge_host_memo_login_env(&mut all, false, Some(&login), &memo_env, &step_env, |k| k == "GOFLAGS");
        all.extend(step_env.iter().map(|(k, v)| (k.clone(), v.clone())));
        assert_eq!(all.get("RUSTFLAGS").map(String::as_str), Some("-C target-cpu=native"));
        assert_eq!(all.get("GOFLAGS").map(String::as_str), Some("-mod=readonly"), "runner process env must override login shell");
        assert_eq!(all.get("CUSTOM_MEMO_VAR").map(String::as_str), Some("from-login"));
        assert_eq!(all.get("STEP_OVERRIDDEN").map(String::as_str), Some("from-step"), "step_env must override login shell");
        assert!(!all.contains_key("UNRELATED_LOGIN_VAR"));
        assert!(!all.contains_key("KILN"));
        assert!(!all.contains_key("KILN_TOKEN"));
        assert!(!all.contains_key("PATH"));
        assert!(!all.contains_key("TMPDIR"));

        // Container run: login vars are omitted entirely.
        let mut container_all = BTreeMap::new();
        merge_host_memo_login_env(&mut container_all, true, Some(&login), &memo_env, &step_env, |_| false);
        assert!(container_all.is_empty(), "container runs must not inherit host login env: {container_all:?}");

        // probe_command_with applies missing host login env + step_env + resolved PATH without leaking skipped vars.
        let cmd = probe_command_with("rustc", "/step/bin", Path::new("."), &step_env, Some(&login), "/login/bin", |k| k == "GOFLAGS");
        let envs: BTreeMap<std::ffi::OsString, Option<std::ffi::OsString>> = cmd.get_envs().map(|(k, v)| (k.to_os_string(), v.map(std::ffi::OsStr::to_os_string))).collect();
        assert_eq!(envs.get(std::ffi::OsStr::new("RUSTUP_HOME")), Some(&Some(std::ffi::OsString::from("/opt/rustup"))));
        assert_eq!(envs.get(std::ffi::OsStr::new("RUSTUP_TOOLCHAIN")), Some(&Some(std::ffi::OsString::from("nightly"))));
        assert_eq!(envs.get(std::ffi::OsStr::new("STEP_OVERRIDDEN")), Some(&Some(std::ffi::OsString::from("from-step"))));
        assert_eq!(envs.get(std::ffi::OsStr::new("PATH")), Some(&Some(std::ffi::OsString::from("/step/bin"))));
        assert!(!envs.contains_key(std::ffi::OsStr::new("GOFLAGS")), "existing process env must not be overwritten by login_env");
        assert!(!envs.contains_key(std::ffi::OsStr::new("KILN")));
        assert!(!envs.contains_key(std::ffi::OsStr::new("KILN_TOKEN")));
        assert!(!envs.contains_key(std::ffi::OsStr::new("TMPDIR")));
    }
}
