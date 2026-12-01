//! CI providers (docs/ci.md W23, AD-4): a repository's CI runs on KilnCI (this engine) or on its
//! host's own CI, which kiln drives through the host's API (GitHub Actions REST `2026-03-10`,
//! GitLab CI/CD, Bitbucket Pipelines), or on several simultaneously. A provider's runs are kept in
//! kiln's own tables, marked with the provider and their ids there (W23-R09), so the run list, the
//! run page, insights, notifications and the API show every provider's runs alike; logs and
//! artifacts are streamed/read from the provider on demand; reruns, cancels, dispatches, caches,
//! environments, approvals, secrets and variables go to it (R01).
//!
//! Per-project CI configuration (`providers`, `workflow_precedence`, `cache_config`,
//! `credential_binding`) lives in the replicated `project_ci_config` SQLite table so every node in
//! a Cluster Raft P2P federation shares the exact same per-project settings without any global
//! per-runner gate.

pub mod bitbucket_pipelines;
pub mod github_actions;
pub mod gitlab_ci;
pub mod seal;

use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use futures::future::BoxFuture;
use http::StatusCode;
use kiln_seams::ci_provider::{
    ArtifactStream, CacheEntry, CacheUsage, Conclusion, ConfigScope, JobLogs, Refusal, RunStatus, SecretMeta, Variable, Workflow,
};
use rusqlite::{OptionalExtension as _, params};
use serde::Serialize;
use serde_json::{Value, json};

use super::Fail;
use crate::authz::Caller;
use crate::hub::Hub;
use crate::store::{ProjectCiConfig, Repo};

/// KilnCI: this engine.
pub const KILN: &str = "kiln";
pub const GITHUB_ACTIONS: &str = "github-actions";
pub const GITLAB_CI: &str = "gitlab-ci";
pub const BITBUCKET_PIPELINES: &str = "bitbucket-pipelines";

fn fail(e: anyhow::Error) -> Fail {
    (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
}

/// What a provider said when it didn't do what was asked.
fn upstream(e: anyhow::Error) -> Fail {
    (StatusCode::BAD_GATEWAY, format!("{e:#}"))
}

/// Maps a typed seam [`Refusal`] into kiln's HTTP [`Fail`] status and message.
pub fn refusal_to_fail(r: Refusal) -> Fail {
    match r {
        Refusal::Invalid { what, why } => (StatusCode::BAD_REQUEST, format!("{what}: {why}")),
        Refusal::NotFound { what } => (StatusCode::NOT_FOUND, format!("{what} not found")),
        Refusal::PermissionDenied { scope } => (StatusCode::FORBIDDEN, format!("permission denied ({scope})")),
        Refusal::RateLimited { retry_after_ms } => (StatusCode::TOO_MANY_REQUESTS, format!("provider rate limited; retry after {}s", (retry_after_ms / 1000).max(1))),
        Refusal::Conflict { why } => (StatusCode::CONFLICT, why),
        Refusal::TooLarge { what, limit } => (StatusCode::PAYLOAD_TOO_LARGE, format!("{what} exceeded {limit} bytes")),
        Refusal::Unsupported { what, why } => (StatusCode::NOT_IMPLEMENTED, format!("{what} is not supported: {why}")),
        Refusal::Full { what, limit } => (StatusCode::SERVICE_UNAVAILABLE, format!("{what} is full ({limit})")),
        Refusal::Unavailable(why) => (StatusCode::BAD_GATEWAY, why),
    }
}

/// The providers a repository's CI runs on (W23-R07, AD-4): read from replicated
/// `project_ci_config`, defaulting to KilnCI when not yet configured.
pub async fn chosen(hub: &Hub, repo: &Repo) -> Vec<String> {
    hub.store
        .project_ci_config(repo.id.clone())
        .await
        .ok()
        .map(|c| c.providers)
        .filter(|l| !l.is_empty())
        .unwrap_or_else(|| vec![KILN.to_owned()])
}

/// The providers a repository may have: KilnCI always, and its host's CI where kiln reaches it
/// (strictly per-project: GitHub Actions unlocks for BOTH GitHub App installations AND per-project
/// repo PAT secrets / server token file, with zero global per-runner gate).
pub async fn available(hub: &Hub, repo: &Repo) -> Vec<&'static str> {
    available_for(hub, repo, None).await
}

/// Returns the caller's user id ONLY for real human sessions and personal access tokens
/// (`Kind::User | Kind::Pat`), NEVER for `Kind::Agent`, `Kind::Job`, `Kind::Owner`, or
/// `Kind::Peer`. Prevents agents or CI jobs from spending a human's personal host OAuth token.
pub(crate) fn human_actor(caller: Option<&Caller>) -> Option<&str> {
    caller
        .filter(|c| matches!(c.kind, crate::authz::gate::Kind::User | crate::authz::gate::Kind::Pat))
        .and_then(|c| c.user.as_deref())
}

/// Like [`available`], additionally checking whether the authenticated caller `actor` holds their
/// OWN personal GitHub OAuth token (never another user's!).
pub async fn available_for(hub: &Hub, repo: &Repo, actor: Option<&str>) -> Vec<&'static str> {
    let mut out = vec![KILN];
    if github_actions::is_available_for(hub, repo, actor).await {
        out.push(GITHUB_ACTIONS);
    }
    if crate::githost::gitlab::for_repo(hub, repo).await.is_some() {
        out.push(GITLAB_CI);
    }
    if crate::githost::bitbucket::for_repo(hub, repo).await.is_some() {
        out.push(BITBUCKET_PIPELINES);
    }
    out
}

async fn available_for_binding(hub: &Hub, repo: &Repo, actor: Option<&str>, gh_bind: Option<&Value>) -> Vec<&'static str> {
    let mut out = vec![KILN];
    if github_actions::is_available_with_binding(hub, repo, actor, gh_bind).await {
        out.push(GITHUB_ACTIONS);
    }
    if crate::githost::gitlab::for_repo(hub, repo).await.is_some() {
        out.push(GITLAB_CI);
    }
    if crate::githost::bitbucket::for_repo(hub, repo).await.is_some() {
        out.push(BITBUCKET_PIPELINES);
    }
    out
}

/// Evicts any process-wide provider caches (poll ETags and rate-limit state) scoped to `repo_id`.
pub(crate) fn evict_repo_caches(repo_id: &str) {
    github_actions::evict_repo_caches(repo_id);
}

/// Whether KilnCI runs a repository's workflows.
pub async fn kiln_runs(hub: &Hub, repo: &Repo) -> bool {
    chosen(hub, repo).await.iter().any(|p| p == KILN)
}

/// Whether GitHub Actions is enabled for this repository.
pub async fn github_actions_enabled(hub: &Hub, repo: &Repo) -> bool {
    chosen(hub, repo).await.iter().any(|p| p == GITHUB_ACTIONS)
}

/// The other providers a repository's CI runs on.
pub async fn elsewhere(hub: &Hub, repo: &Repo) -> Vec<String> {
    chosen(hub, repo).await.into_iter().filter(|p| p != KILN).collect()
}

/// A run as a provider reports it, in kiln's words (W23-R09) and its own.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ExtRun {
    pub external_id: String,
    /// The provider's number for it.
    pub number: i64,
    /// The workflow's (pipeline's) name and file.
    pub name: String,
    pub path: String,
    pub title: Option<String>,
    pub event: String,
    pub branch: String,
    pub sha: String,
    pub actor: String,
    /// kiln's: `queued`, `running`, `succeeded`, `failed`, `cancelled`, `skipped`, `timed_out`.
    pub status: String,
    /// The provider's own (`success`, `failure`, …).
    pub conclusion: Option<String>,
    pub attempt: i64,
    pub url: String,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ExtStep {
    pub number: i64,
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ExtJob {
    pub external_id: String,
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub runner: Option<String>,
    pub labels: Vec<String>,
    pub url: String,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub steps: Vec<ExtStep>,
}

/// Broadcasts live WS `run` and `job` updates for `run_id` and every job recorded under it.
pub(crate) async fn emit_run_and_jobs(hub: &Hub, run_id: &str) {
    hub.emit_run(run_id).await;
    let rid = run_id.to_owned();
    let legs: Vec<String> = hub
        .store
        .read(move |c| {
            let mut q = c.prepare("SELECT id FROM jobs WHERE run_id = ?1")?;
            let rows = q.query_map([&rid], |r| r.get(0))?;
            Ok(rows.collect::<Result<Vec<String>, _>>()?)
        })
        .await
        .unwrap_or_default();
    for leg in legs {
        hub.emit_job(&leg).await;
    }
}

/// Keeps a provider's run, and its jobs and steps when given, in kiln's tables: its kiln id. A run
/// already kept is brought up to date in place; a new one gets kiln's next number. Emits live WS
/// `run` and `job` events so the UI updates without reloading.
pub async fn record(hub: &Hub, repo: &Repo, provider: &str, run: &ExtRun, jobs: Option<&[ExtJob]>) -> anyhow::Result<String> {
    let (repo_id, provider, run, jobs) = (repo.id.clone(), provider.to_owned(), run.clone(), jobs.map(<[ExtJob]>::to_vec));
    let id = hub
        .store
        .call(move |c| {
            let tx = crate::store::tx(c)?;
            let known: Option<String> = tx.query_row("SELECT id FROM runs WHERE repo_id = ?1 AND provider = ?2 AND external_id = ?3", params![repo_id, provider, run.external_id], |r| r.get(0)).optional()?;
            let id = match known {
                Some(id) => {
                    tx.execute(
                        "UPDATE runs SET status = ?2, conclusion = ?3, attempt = ?4, started_at = ?5, finished_at = ?6, run_name = COALESCE(?7, run_name), external_url = ?8 WHERE id = ?1",
                        params![id, run.status, run.conclusion, run.attempt, run.started_at, run.finished_at, run.title, run.url],
                    )?;
                    id
                }
                None => {
                    let id = crate::util::new_id();
                    let number: i64 = tx.query_row("SELECT COALESCE(MAX(number), 0) + 1 FROM runs WHERE repo_id = ?1", [&repo_id], |r| r.get(0))?;
                    tx.execute(
                        "INSERT INTO runs (id, repo_id, number, pipeline, event, branch, sha, message, author, status, created_at, started_at, finished_at, workflow_id, actor, trigger, trust, priority,
                                           attempt, conclusion, run_name, provider, external_id, external_url, external_number)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, '', ?8, ?9, ?10, ?11, ?12, ?13, ?8, '{}', 'trusted', 50, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
                        params![
                            id, repo_id, number, run.name, run.event, run.branch, run.sha, run.actor, run.status, run.created_at, run.started_at, run.finished_at, run.path, run.attempt, run.conclusion, run.title, provider,
                            run.external_id, run.url, run.number
                        ],
                    )?;
                    id
                }
            };
            let listed = jobs.as_ref().map(|l| l.iter().map(|j| j.external_id.clone()).collect::<Vec<_>>());
            if let Some(listed) = listed {
                // The provider lists the attempt's jobs as they are now: a retried job (GitLab's) is a
                // new one, and the one it replaced goes.
                let mut q = tx.prepare("SELECT id, external_id FROM jobs WHERE run_id = ?1 AND run_attempt = ?2")?;
                let kept: Vec<(String, Option<String>)> = q.query_map(params![id, run.attempt], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
                drop(q);
                for (leg, ext) in kept {
                    if !ext.is_some_and(|e| listed.contains(&e)) {
                        tx.execute("DELETE FROM steps WHERE job_id = ?1", [&leg])?;
                        tx.execute("DELETE FROM jobs WHERE id = ?1", [&leg])?;
                    }
                }
            }
            for j in jobs.unwrap_or_default() {
                let leg: Option<String> = tx.query_row("SELECT id FROM jobs WHERE run_id = ?1 AND external_id = ?2", params![id, j.external_id], |r| r.get(0)).optional()?;
                let labels = serde_json::to_string(&j.labels).unwrap_or_else(|_| "[]".into());
                let clear_wait = !matches!(j.status.as_str(), "queued" | "pending");
                let leg = match leg {
                    Some(l) => {
                        if clear_wait {
                            tx.execute(
                                "UPDATE jobs SET status = ?2, conclusion = ?3, agent = ?4, labels = ?5, started_at = ?6, finished_at = ?7, external_url = ?8, attempt = ?9, wait_reason = NULL WHERE id = ?1",
                                params![l, j.status, j.conclusion, j.runner, labels, j.started_at, j.finished_at, j.url, run.attempt],
                            )?;
                        } else {
                            tx.execute(
                                "UPDATE jobs SET status = ?2, conclusion = ?3, agent = ?4, labels = ?5, started_at = ?6, finished_at = ?7, external_url = ?8, attempt = ?9 WHERE id = ?1",
                                params![l, j.status, j.conclusion, j.runner, labels, j.started_at, j.finished_at, j.url, run.attempt],
                            )?;
                        }
                        l
                    }
                    None => {
                        let l = crate::util::new_id();
                        tx.execute(
                            "INSERT INTO jobs (id, run_id, key, display, status, labels, needs, spec, agent, executor, attempt, queued_at, started_at, finished_at, job_id, conclusion, external_id, external_url, run_attempt)
                             VALUES (?1, ?2, ?3, ?3, ?4, ?5, '[]', '{}', ?6, ?7, ?8, ?9, ?10, ?11, ?3, ?12, ?13, ?14, ?8)",
                            params![l, id, j.name, j.status, labels, j.runner, provider, run.attempt, run.created_at, j.started_at, j.finished_at, j.conclusion, j.external_id, j.url],
                        )?;
                        l
                    }
                };
                tx.execute("DELETE FROM steps WHERE job_id = ?1", [&leg])?;
                let mut next_idx: i64 = 0;
                for (pos, st) in j.steps.iter().enumerate() {
                    let pos_i = i64::try_from(pos).unwrap_or(next_idx);
                    let raw_idx = if st.number > 0 { st.number - 1 } else { pos_i };
                    let idx = raw_idx.max(next_idx);
                    next_idx = idx.saturating_add(1);
                    tx.execute(
                        "INSERT OR REPLACE INTO steps (job_id, idx, name, status, started_at, finished_at, kind, outcome, conclusion, attempt) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'external', ?7, ?7, ?8)",
                        params![leg, idx, st.name, st.status, st.started_at, st.finished_at, st.conclusion, run.attempt],
                    )?;
                }
            }
            tx.commit()?;
            Ok(id)
        })
        .await?;
    emit_run_and_jobs(hub, &id).await;
    Ok(id)
}

/// A run's provider and its id there, if it isn't KilnCI's.
pub async fn of_run(hub: &Hub, run: &str) -> anyhow::Result<Option<(Repo, String, String)>> {
    let key = run.to_owned();
    let row: Option<(String, String, Option<String>)> = hub.store.call(move |c| Ok(c.query_row("SELECT repo_id, provider, external_id FROM runs WHERE id = ?1", [&key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?)).await?;
    let Some((repo_id, provider, Some(ext))) = row.filter(|(_, p, _)| p != KILN) else { return Ok(None) };
    let repo = hub.store.repos().await?.into_iter().find(|r| r.id == repo_id).ok_or_else(|| anyhow::anyhow!("the run's repository is gone"))?;
    Ok(Some((repo, provider, ext)))
}

/// A leg's provider and the ids it has there, if it isn't KilnCI's: (repository, provider, run, job).
pub async fn of_leg(hub: &Hub, leg: &str) -> anyhow::Result<Option<(Repo, String, String, String)>> {
    let key = leg.to_owned();
    let row: Option<(String, String, Option<String>, Option<String>)> = hub
        .store
        .call(move |c| Ok(c.query_row("SELECT r.repo_id, r.provider, r.external_id, j.external_id FROM jobs j JOIN runs r ON r.id = j.run_id WHERE j.id = ?1", [&key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).optional()?))
        .await?;
    let Some((repo_id, provider, Some(run), Some(job))) = row.filter(|(_, p, _, _)| p != KILN) else { return Ok(None) };
    let repo = hub.store.repos().await?.into_iter().find(|r| r.id == repo_id).ok_or_else(|| anyhow::anyhow!("the run's repository is gone"))?;
    Ok(Some((repo, provider, run, job)))
}

/// Outcome of dual-provider dispatch resolution (AD-4): explicit `provider` targets only that
/// enabled provider; omitted `provider` fans out to ALL active enabled providers so GitHub Actions
/// is never silently skipped when `"kiln"` is also selected.
#[derive(Debug, Clone, Default)]
pub struct DispatchResult {
    /// Whether the caller should also run KilnCI locally.
    pub run_kiln: bool,
    /// `(provider_name, Option<kiln_run_id>)` for each external provider that was dispatched.
    pub external_runs: Vec<(String, Option<String>)>,
}

/// Resolves which providers should receive a dispatch for `repo_name`, given the repository's
/// `selected` providers and an optional explicit `target_provider` selector.
pub(crate) fn select_dispatch_targets(repo_name: &str, selected: &[String], target_provider: Option<&str>) -> Result<Vec<String>, Fail> {
    if let Some(p) = target_provider.map(str::trim).filter(|s| !s.is_empty()) {
        if !selected.iter().any(|c| c == p) {
            return Err((StatusCode::UNPROCESSABLE_ENTITY, format!("provider `{p}` is not enabled for {repo_name} (enabled: {})", selected.join(", "))));
        }
        return Ok(vec![p.to_owned()]);
    }
    Ok(selected.to_vec())
}

/// Dispatches `workflow` at `git_ref` with `inputs` across the selected provider(s) (AD-4 explicit
/// dual-provider semantics).
pub async fn dispatch_all(
    hub: &Arc<Hub>,
    repo: &Repo,
    workflow: &str,
    git_ref: &str,
    inputs: &Value,
    target_provider: Option<&str>,
) -> Result<DispatchResult, Fail> {
    let selected = chosen(hub, repo).await;
    let targets = select_dispatch_targets(&repo.name, &selected, target_provider)?;
    let mut out = DispatchResult::default();
    for p in targets {
        match p.as_str() {
            KILN => out.run_kiln = true,
            GITHUB_ACTIONS => {
                let rid = github_actions::dispatch(hub, repo, workflow, git_ref, inputs).await.map_err(refusal_to_fail)?;
                out.external_runs.push((p, rid));
            }
            GITLAB_CI => {
                let _ = gitlab_ci::dispatch(hub, repo, git_ref, inputs).await.map_err(upstream)?;
                out.external_runs.push((p, None));
            }
            BITBUCKET_PIPELINES => {
                let _ = bitbucket_pipelines::dispatch(hub, repo, workflow, git_ref, inputs).await.map_err(upstream)?;
                out.external_runs.push((p, None));
            }
            other => return Err((StatusCode::NOT_IMPLEMENTED, format!("{other} doesn't start runs from kiln"))),
        }
    }
    Ok(out)
}

/// Dispatches a `repository_dispatch` event across the selected provider(s) (AD-4).
pub async fn repository_dispatch_all(
    hub: &Arc<Hub>,
    repo: &Repo,
    event_type: &str,
    client_payload: &Value,
    target_provider: Option<&str>,
) -> Result<DispatchResult, Fail> {
    let selected = chosen(hub, repo).await;
    let targets = select_dispatch_targets(&repo.name, &selected, target_provider)?;
    let explicit = target_provider.is_some_and(|s| !s.trim().is_empty());
    let mut out = DispatchResult::default();
    for p in targets {
        match p.as_str() {
            KILN => out.run_kiln = true,
            GITHUB_ACTIONS => {
                github_actions::repository_dispatch(hub, repo, event_type, client_payload).await.map_err(refusal_to_fail)?;
                out.external_runs.push((p, None));
            }
            other if explicit => return Err((StatusCode::NOT_IMPLEMENTED, format!("{other} does not support repository_dispatch"))),
            _ => {}
        }
    }
    Ok(out)
}

/// Lists workflows from the repository's external provider(s) when enabled.
pub async fn list_workflows(hub: &Arc<Hub>, repo: &Repo) -> Result<Vec<Workflow>, Fail> {
    if !github_actions_enabled(hub, repo).await {
        return Ok(Vec::new());
    }
    github_actions::list_workflows(hub, repo).await.map_err(refusal_to_fail)
}

/// Enables (`true`) or disables (`false`) a workflow on GitHub Actions.
pub async fn set_workflow_enabled(hub: &Arc<Hub>, repo: &Repo, workflow: &str, enabled: bool) -> Result<(), Fail> {
    if !github_actions_enabled(hub, repo).await {
        return Err((StatusCode::UNPROCESSABLE_ENTITY, format!("github-actions is not enabled for {}", repo.name)));
    }
    github_actions::set_workflow_enabled(hub, repo, workflow, enabled).await.map_err(refusal_to_fail)
}

/// Reruns a provider's run: `all`, `failed`, or one `job` (kiln UUID, `jobs.key`, `jobs.job_id`,
/// or provider `external_id`); GitLab's `play`; forwards `debug` (`enable_debug_logging`).
pub async fn rerun(hub: &Arc<Hub>, repo: &Repo, provider: &str, run: &str, mode: &str, job: Option<&str>, debug: bool) -> Result<Value, Fail> {
    match provider {
        GITHUB_ACTIONS => Box::pin(github_actions::rerun(hub, repo, run, mode, job, debug)).await.map_err(refusal_to_fail),
        GITLAB_CI => Box::pin(gitlab_ci::rerun(hub, repo, run, mode, job)).await.map_err(upstream),
        BITBUCKET_PIPELINES => Box::pin(bitbucket_pipelines::rerun(hub, repo, run, mode)).await.map_err(upstream),
        other => Err((StatusCode::NOT_IMPLEMENTED, format!("{other} doesn't rerun from kiln"))),
    }
}

/// Cancels (or force-cancels when `force == true`) a provider's run.
pub async fn cancel(hub: &Hub, repo: &Repo, provider: &str, run: &str, force: bool) -> Result<Value, Fail> {
    match provider {
        GITHUB_ACTIONS => github_actions::cancel(hub, repo, run, force).await.map_err(refusal_to_fail),
        GITLAB_CI => gitlab_ci::cancel(hub, repo, run).await.map_err(upstream),
        BITBUCKET_PIPELINES => bitbucket_pipelines::cancel(hub, repo, run).await.map_err(upstream),
        other => Err((StatusCode::NOT_IMPLEMENTED, format!("{other} doesn't cancel from kiln"))),
    }
}

/// Parsed per-step log slice ready for `/api/jobs/:id/logs`, `/api/jobs/:id/logs/times`,
/// `/api/jobs/:id/logs/ws`, and `/api/ci/legs/:id/logs`.
#[derive(Debug, Clone, Default)]
pub struct StepLogSlice {
    pub bytes: Vec<u8>,
    pub times: Vec<(usize, i64)>,
    pub in_progress: bool,
    pub step_statuses: Vec<(usize, String)>,
}

fn seam_step_status(status: RunStatus, conclusion: Option<Conclusion>) -> &'static str {
    match status {
        RunStatus::Queued | RunStatus::Waiting => "queued",
        RunStatus::Running => "running",
        RunStatus::Completed => match conclusion {
            Some(Conclusion::Success | Conclusion::Neutral) => "succeeded",
            Some(Conclusion::Cancelled | Conclusion::Stale) => "cancelled",
            Some(Conclusion::Skipped) => "skipped",
            Some(Conclusion::TimedOut) => "timed_out",
            _ => "failed",
        },
    }
}

/// Slices a parsed [`JobLogs`] for 0-based `step_idx` (or concatenates all steps when `None`),
/// computing byte offsets for RFC-3339 line timestamps and per-step kiln statuses.
pub fn slice_step_logs(logs: &JobLogs, step_idx: Option<usize>) -> StepLogSlice {
    let step_statuses: Vec<(usize, String)> = logs
        .steps
        .iter()
        .enumerate()
        .map(|(pos, st)| {
            let zero_idx = if st.step_number > 0 { usize::try_from(st.step_number - 1).unwrap_or(pos) } else { pos };
            (zero_idx, seam_step_status(st.status, st.conclusion).to_owned())
        })
        .collect();

    let mut bytes = Vec::new();
    let mut times = Vec::new();
    let mut append_step = |st: &kiln_seams::ci_provider::StepLog| {
        for line in &st.lines {
            let offset = bytes.len();
            if let Some(ts) = line.timestamp_ms {
                times.push((offset, ts));
            }
            bytes.extend_from_slice(line.text.as_bytes());
            bytes.push(b'\n');
        }
    };

    match step_idx {
        Some(idx) => {
            let want_num = u32::try_from(idx.saturating_add(1)).ok();
            let chosen = want_num.and_then(|n| logs.steps.iter().find(|s| s.step_number == n)).or_else(|| logs.steps.get(idx));
            if let Some(st) = chosen {
                append_step(st);
            }
        }
        None => {
            for st in &logs.steps {
                append_step(st);
            }
        }
    }

    StepLogSlice { bytes, times, in_progress: logs.in_progress, step_statuses }
}

/// Fetches parsed per-step logs for an external provider's leg.
pub async fn job_logs(hub: &Arc<Hub>, repo: &Repo, provider: &str, run: &str, job: &str) -> Result<JobLogs, Fail> {
    match provider {
        GITHUB_ACTIONS => github_actions::job_logs(hub, repo, job, None).await.map_err(refusal_to_fail),
        GITLAB_CI => {
            let text = gitlab_ci::logs(hub, repo, job).await.map_err(upstream)?;
            Ok(plain_job_logs(job, &text))
        }
        BITBUCKET_PIPELINES => {
            let text = bitbucket_pipelines::logs(hub, repo, run, job).await.map_err(upstream)?;
            Ok(plain_job_logs(job, &text))
        }
        other => Err((StatusCode::NOT_IMPLEMENTED, format!("{other}'s logs aren't read here"))),
    }
}

/// Fetches and slices an external provider leg's logs for 0-based `step_idx` (or all steps when
/// `None`), including byte-offset timestamps and per-step statuses.
pub async fn step_log_slice(hub: &Arc<Hub>, repo: &Repo, provider: &str, run: &str, job: &str, step_idx: Option<usize>) -> Result<StepLogSlice, Fail> {
    let parsed = job_logs(hub, repo, provider, run, job).await?;
    Ok(slice_step_logs(&parsed, step_idx))
}

fn plain_job_logs(job_id: &str, raw: &str) -> JobLogs {
    let dummy = kiln_seams::ci_provider::Job {
        external_id: job_id.to_owned(),
        job_key: job_id.to_owned(),
        name: job_id.to_owned(),
        run_id: String::new(),
        run_attempt: 1,
        status: RunStatus::Completed,
        conclusion: Some(Conclusion::Success),
        runner_name: None,
        labels: Vec::new(),
        html_url: String::new(),
        started_at: None,
        finished_at: None,
        steps: Vec::new(),
    };
    kiln_seams::ci_provider::parse_job_logs(&dummy, raw)
}

/// A run's artifacts on its provider: `[{ id, name, size, created_at, expires_at, expired }]`.
pub async fn artifacts(hub: &Arc<Hub>, repo: &Repo, provider: &str, run: &str) -> Result<Vec<Value>, Fail> {
    match provider {
        GITHUB_ACTIONS => github_actions::artifacts(hub, repo, run).await.map_err(refusal_to_fail),
        GITLAB_CI => gitlab_ci::artifacts(hub, repo, run).await.map_err(upstream),
        // Bitbucket's API doesn't serve a pipeline's artifacts.
        _ => Ok(Vec::new()),
    }
}

struct BytesArtifactStream {
    data: Bytes,
    offset: usize,
    len: u64,
}

impl ArtifactStream for BytesArtifactStream {
    fn size_hint(&self) -> Option<u64> {
        Some(self.len)
    }

    fn content_type(&self) -> Option<&str> {
        Some("application/zip")
    }

    fn next_chunk(&mut self, max_bytes: usize) -> BoxFuture<'_, Result<Option<Vec<u8>>, Refusal>> {
        if max_bytes == 0 {
            return Box::pin(async { Err(Refusal::Invalid { what: "max_bytes", why: "must be > 0".into() }) });
        }
        let cap = max_bytes.min(kiln_seams::ci_provider::CHUNK_MAX);
        let out = if self.offset >= self.data.len() {
            None
        } else {
            let end = self.offset.saturating_add(cap).min(self.data.len());
            let slice = self.data.get(self.offset..end).unwrap_or_default().to_vec();
            self.offset = end;
            (!slice.is_empty()).then_some(slice)
        };
        Box::pin(async move { Ok(out) })
    }
}

/// Opens a streamed artifact archive download (never buffering multi-GiB artifacts in RAM for
/// GitHub Actions).
pub async fn download_artifact(hub: &Arc<Hub>, repo: &Repo, provider: &str, run: &str, artifact: &str) -> Result<Box<dyn ArtifactStream>, Fail> {
    let _ = run;
    match provider {
        GITHUB_ACTIONS => github_actions::download_artifact(hub, repo, artifact).await.map_err(refusal_to_fail),
        GITLAB_CI => {
            let bytes = gitlab_ci::artifact(hub, repo, artifact).await.map_err(upstream)?;
            let len = u64::try_from(bytes.len()).unwrap_or(0);
            Ok(Box::new(BytesArtifactStream { data: bytes, offset: 0, len }))
        }
        other => Err((StatusCode::NOT_IMPLEMENTED, format!("{other}'s API doesn't serve artifacts"))),
    }
}

/// Deletes an artifact from an external provider.
pub async fn delete_artifact(hub: &Arc<Hub>, repo: &Repo, provider: &str, run: &str, artifact: &str) -> Result<(), Fail> {
    let _ = run;
    match provider {
        GITHUB_ACTIONS => github_actions::delete_artifact(hub, repo, artifact).await.map_err(refusal_to_fail),
        other => Err((StatusCode::NOT_IMPLEMENTED, format!("{other}'s API doesn't delete artifacts"))),
    }
}

/// Lists GitHub Actions caches and total usage for `repo`.
pub async fn list_caches(hub: &Arc<Hub>, repo: &Repo) -> Result<(Vec<CacheEntry>, Option<CacheUsage>), Fail> {
    github_actions::list_caches(hub, repo).await.map_err(refusal_to_fail)
}

/// Deletes one GitHub Actions cache by numeric id.
pub async fn delete_cache(hub: &Arc<Hub>, repo: &Repo, cache_id: &str) -> Result<(), Fail> {
    github_actions::delete_cache(hub, repo, cache_id).await.map_err(refusal_to_fail)
}

/// What a run waits for on its provider: deployments to review.
pub async fn pending(hub: &Arc<Hub>, repo: &Repo, provider: &str, run: &str, caller: Option<&Caller>) -> Result<Vec<Value>, Fail> {
    let actor = human_actor(caller);
    match provider {
        GITHUB_ACTIONS => github_actions::pending(hub, repo, run, actor).await.map_err(refusal_to_fail),
        GITLAB_CI => gitlab_ci::pending(hub, repo, run).await.map_err(upstream),
        _ => Ok(Vec::new()),
    }
}

/// Approves or rejects what a run waits for on its provider, as the person when they signed in with
/// that host (W23-R08), else with kiln's credentials there.
#[allow(clippy::too_many_arguments)]
pub async fn approve(hub: &Arc<Hub>, repo: &Repo, provider: &str, run: &str, environments: &[String], approved: bool, comment: &str, caller: Option<&Caller>) -> Result<Value, Fail> {
    let user = human_actor(caller);
    match provider {
        GITHUB_ACTIONS => github_actions::approve(hub, repo, run, environments, approved, comment, user).await.map_err(refusal_to_fail),
        GITLAB_CI => {
            let web = crate::githost::gitlab::for_repo(hub, repo).await.map(|(g, _)| g.web.clone()).unwrap_or_default();
            let token = match user {
                Some(u) => crate::authz::sso::person_token(hub, "gitlab", u, &web).await,
                None => None,
            };
            gitlab_ci::approve(hub, repo, run, environments, approved, comment, token.as_deref()).await.map_err(upstream)
        }
        other => Err((StatusCode::NOT_IMPLEMENTED, format!("{other} has no deployment approvals kiln can give"))),
    }
}

/// The repository's environments on its other providers, normalized into kiln's `CiEnvironment`
/// JSON shape (single list call for GitHub Actions — zero 41-call N+1!).
pub async fn environments(hub: &Arc<Hub>, repo: &Repo) -> Vec<Value> {
    let mut out = Vec::new();
    for p in elsewhere(hub, repo).await {
        match p.as_str() {
            GITHUB_ACTIONS => match github_actions::list_environments_normalized(hub, repo).await {
                Ok(list) => {
                    for env in &list {
                        out.push(github_actions::environment_to_ui_json(&repo.name, env));
                    }
                }
                Err(e) => {
                    tracing::debug!(repo = %repo.name, error = %e, "github-actions environments list failed");
                }
            },
            GITLAB_CI => match gitlab_ci::environments(hub, repo).await {
                Ok(l) => out.extend(l),
                Err(e) => tracing::debug!(repo = %repo.name, error = %format!("{e:#}"), "gitlab-ci environments list failed"),
            },
            BITBUCKET_PIPELINES => match bitbucket_pipelines::environments(hub, repo).await {
                Ok(l) => out.extend(l),
                Err(e) => tracing::debug!(repo = %repo.name, error = %format!("{e:#}"), "bitbucket-pipelines environments list failed"),
            },
            _ => {}
        }
    }
    out
}

/// One normalized provider environment for `GET /api/ci/environments/:name?repo=`.
pub async fn environment_one(hub: &Arc<Hub>, repo: &Repo, name: &str) -> Result<Option<Value>, Fail> {
    if !github_actions_enabled(hub, repo).await {
        return Ok(None);
    }
    match github_actions::get_environment_normalized(hub, repo, name).await {
        Ok(env) => Ok(Some(github_actions::environment_to_ui_json(&repo.name, &env))),
        Err(Refusal::NotFound { .. }) => Ok(None),
        Err(e) => Err(refusal_to_fail(e)),
    }
}

/// Lists GitHub Actions secrets metadata for `repo` and `scope`.
pub async fn list_secrets(hub: &Arc<Hub>, repo: &Repo, scope: ConfigScope) -> Result<Vec<SecretMeta>, Fail> {
    github_actions::list_secrets(hub, repo, scope).await.map_err(refusal_to_fail)
}

/// Seals `plaintext` offline with LibSodium `crypto_box_seal` and upserts it to GitHub Actions.
pub async fn set_secret(hub: &Arc<Hub>, repo: &Repo, scope: ConfigScope, name: &str, plaintext: &str) -> Result<(), Fail> {
    github_actions::set_secret(hub, repo, scope, name, plaintext).await.map_err(refusal_to_fail)
}

/// Deletes a GitHub Actions secret.
pub async fn delete_secret(hub: &Arc<Hub>, repo: &Repo, scope: ConfigScope, name: &str) -> Result<(), Fail> {
    github_actions::delete_secret(hub, repo, scope, name).await.map_err(refusal_to_fail)
}

/// Lists GitHub Actions variables for `repo` and `scope`.
pub async fn list_variables(hub: &Arc<Hub>, repo: &Repo, scope: ConfigScope) -> Result<Vec<Variable>, Fail> {
    github_actions::list_variables(hub, repo, scope).await.map_err(refusal_to_fail)
}

/// Creates or updates a GitHub Actions variable.
pub async fn set_variable(hub: &Arc<Hub>, repo: &Repo, scope: ConfigScope, name: &str, value: &str) -> Result<(), Fail> {
    github_actions::set_variable(hub, repo, scope, name, value).await.map_err(refusal_to_fail)
}

/// Deletes a GitHub Actions variable.
pub async fn delete_variable(hub: &Arc<Hub>, repo: &Repo, scope: ConfigScope, name: &str) -> Result<(), Fail> {
    github_actions::delete_variable(hub, repo, scope, name).await.map_err(refusal_to_fail)
}

/// `GET /api/ci/repos/:repo/providers/workflows`: each chosen provider's CI files, checked: GitHub's
/// YAML by kiln's own checks (W02), GitLab's by its CI lint; Bitbucket's API has no check.
pub async fn workflows(hub: &Hub, repo_key: &str) -> Result<Value, Fail> {
    let repo = repo_by(hub, repo_key).await?;
    let mut out = Vec::new();
    for p in chosen(hub, &repo).await {
        out.push(match p.as_str() {
            GITLAB_CI => gitlab_ci::lint(hub, &repo, None).await.unwrap_or_else(|e| json!({ "provider": p, "path": ".gitlab-ci.yml", "error": format!("{e:#}") })),
            BITBUCKET_PIPELINES => json!({ "provider": p, "path": "bitbucket-pipelines.yml", "checked": false, "note": "Bitbucket's API has no check of bitbucket-pipelines.yml" }),
            // KilnCI and GitHub Actions read the same files, checked as W02 checks them.
            _ => json!({ "provider": p, "path": ".github/workflows", "checked_at": format!("/api/ci/repos/{}/workflows", crate::ci::cli::enc(&repo.name)) }),
        });
    }
    Ok(json!({ "repo": repo.name, "workflows": out }))
}

/// `GET /api/ci/repos/:repo/commits/:sha/checks`: every provider's runs of a commit, together.
pub async fn checks(hub: &Hub, repo_key: &str, sha: &str) -> Result<Value, Fail> {
    let repo = repo_by(hub, repo_key).await?;
    let (id, want) = (repo.id.clone(), sha.to_ascii_lowercase());
    let runs: Vec<Value> = hub
        .store
        .call(move |c| {
            let mut q = c.prepare("SELECT id, provider, COALESCE(run_name, pipeline), status, conclusion, external_url, number, created_at, finished_at FROM runs WHERE repo_id = ?1 AND (sha = ?2 OR sha LIKE ?2 || '%') ORDER BY created_at")?;
            let rows = q.query_map(params![id, want], |r| {
                Ok(json!({ "run": r.get::<_, String>(0)?, "provider": r.get::<_, String>(1)?, "name": r.get::<_, Option<String>>(2)?, "status": r.get::<_, String>(3)?, "conclusion": r.get::<_, Option<String>>(4)?,
                           "url": r.get::<_, Option<String>>(5)?, "number": r.get::<_, i64>(6)?, "created_at": r.get::<_, i64>(7)?, "finished_at": r.get::<_, Option<i64>>(8)? }))
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .map_err(fail)?;
    let state = if runs.iter().any(|r| matches!(r.get("status").and_then(Value::as_str), Some("failed" | "timed_out"))) {
        "failure"
    } else if runs.iter().any(|r| matches!(r.get("status").and_then(Value::as_str), Some("queued" | "running"))) {
        "pending"
    } else if runs.is_empty() {
        "none"
    } else {
        "success"
    };
    Ok(json!({ "repo": repo.name, "sha": sha, "state": state, "checks": runs }))
}

/// `POST /api/ci/repos/:repo/providers/sync`: the repository's runs on its other providers, looked
/// at now.
pub async fn sync_now(hub: &Arc<Hub>, repo_key: &str) -> Result<Value, Fail> {
    let repo = repo_by(hub, repo_key).await?;
    let mut done = Vec::new();
    for p in elsewhere(hub, &repo).await {
        sync_one(hub, &repo, &p).await.map_err(upstream)?;
        done.push(p);
    }
    Ok(json!({ "repo": repo.name, "synced": done }))
}

async fn sync_one(hub: &Arc<Hub>, repo: &Repo, provider: &str) -> anyhow::Result<()> {
    match provider {
        GITHUB_ACTIONS => github_actions::sync(hub, repo).await,
        GITLAB_CI => gitlab_ci::sync(hub, repo).await,
        BITBUCKET_PIPELINES => bitbucket_pipelines::sync(hub, repo).await,
        _ => Ok(()),
    }
}

/// Validates `credential_binding` so P2P-replicated `project_ci_config` holds ONLY safe,
/// non-secret, repo-scoped references (no raw tokens/passwords, no repo-controlled `api_url` /
/// `web_url` SSRF overrides, and no cross-user OAuth `user` impersonation fields).
pub(crate) fn validate_credential_binding(v: &Value) -> Result<(), Fail> {
    const FORBIDDEN_SECRETS: &[&str] = &["token", "pat", "password", "secret_value", "private_key", "access_token", "api_key", "client_secret", "bearer"];
    const FORBIDDEN_URLS: &[&str] = &["api_url", "web_url", "base_url", "endpoint", "url", "host"];
    const FORBIDDEN_USERS: &[&str] = &["user", "user_id", "actor", "oauth_user"];

    fn walk(v: &Value) -> Result<(), Fail> {
        match v {
            Value::Object(map) => {
                for (k, child) in map {
                    let low = k.to_ascii_lowercase();
                    if FORBIDDEN_SECRETS.contains(&low.as_str()) {
                        return Err((
                            StatusCode::BAD_REQUEST,
                            format!("`credential_binding` must reference a secret by name (`secret`), never store raw `{k}`"),
                        ));
                    }
                    if FORBIDDEN_URLS.contains(&low.as_str()) {
                        return Err((
                            StatusCode::BAD_REQUEST,
                            format!("`credential_binding` must not override server host/URL (`{k}` is forbidden)"),
                        ));
                    }
                    if FORBIDDEN_USERS.contains(&low.as_str()) {
                        return Err((
                            StatusCode::BAD_REQUEST,
                            format!("`credential_binding` must not bind another user's OAuth identity (`{k}` is forbidden)"),
                        ));
                    }
                    walk(child)?;
                }
                Ok(())
            }
            Value::Array(items) => {
                for item in items {
                    walk(item)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    let Some(root) = v.as_object() else {
        return Err((StatusCode::BAD_REQUEST, "`credential_binding` must be a JSON object".into()));
    };
    walk(v)?;
    for k in root.keys() {
        if k != "github" {
            return Err((StatusCode::BAD_REQUEST, format!("`credential_binding.{k}` is not an allowed provider binding (expected `github`)")));
        }
    }
    if let Some(gh) = root.get("github") {
        let Some(gh_obj) = gh.as_object() else {
            return Err((StatusCode::BAD_REQUEST, "`credential_binding.github` must be a JSON object".into()));
        };
        for (k, val) in gh_obj {
            match k.as_str() {
                "kind" => {
                    let Some(s) = val.as_str() else {
                        return Err((StatusCode::BAD_REQUEST, "`credential_binding.github.kind` must be a string".into()));
                    };
                    if !matches!(s, "auto" | "app" | "pat" | "oauth") {
                        return Err((StatusCode::BAD_REQUEST, "`credential_binding.github.kind`: expected `auto`, `app`, `pat`, or `oauth`".into()));
                    }
                }
                "secret" => {
                    let Some(s) = val.as_str() else {
                        return Err((StatusCode::BAD_REQUEST, "`credential_binding.github.secret` must be a string".into()));
                    };
                    if let Err(why) = kiln_ci::secrets::check_name(s) {
                        return Err((StatusCode::BAD_REQUEST, format!("`credential_binding.github.secret`: {why}")));
                    }
                }
                other => {
                    return Err((StatusCode::BAD_REQUEST, format!("`credential_binding.github.{other}` is not an allowed binding field")));
                }
            }
        }
    }
    Ok(())
}

/// `GET /api/ci/repos/:repo/providers`: what the repository's CI runs on, what it may, and its
/// P2P-federated CI configuration (`workflow_precedence`, `cache_config`, `credential_binding`).
pub async fn show(hub: &Hub, repo_key: &str) -> Result<Value, Fail> {
    show_for(hub, repo_key, None).await
}

pub async fn show_for(hub: &Hub, repo_key: &str, actor: Option<&str>) -> Result<Value, Fail> {
    let repo = repo_by(hub, repo_key).await?;
    let cfg = hub.store.project_ci_config(repo.id.clone()).await.map_err(fail)?;
    Ok(json!({
        "repo": repo.name,
        "providers": cfg.providers,
        "available": available_for(hub, &repo, actor).await,
        "workflow_precedence": cfg.workflow_precedence,
        "cache_config": cfg.cache_config,
        "credential_binding": cfg.credential_binding,
        "updated_at": cfg.updated_at,
        "updated_by": cfg.updated_by,
    }))
}

/// `PUT /api/ci/repos/:repo/providers` `{ providers: [...], workflow_precedence?, cache_config?, credential_binding? }`.
pub async fn set(hub: &Hub, repo_key: &str, body: &Value, by: &str) -> Result<Value, Fail> {
    set_for(hub, repo_key, body, by, None).await
}

pub async fn set_for(hub: &Hub, repo_key: &str, body: &Value, by: &str, actor: Option<&str>) -> Result<Value, Fail> {
    let repo = repo_by(hub, repo_key).await?;
    let mut cfg: ProjectCiConfig = hub.store.project_ci_config(repo.id.clone()).await.map_err(fail)?;
    let mut asked: Vec<String> = Vec::new();
    for p in body.get("providers").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
        if !asked.iter().any(|x| x == p) {
            asked.push(p.to_owned());
        }
    }
    if asked.is_empty() {
        return Err((StatusCode::BAD_REQUEST, format!("`providers`: at least one ({KILN}, {GITHUB_ACTIONS}, {GITLAB_CI}, {BITBUCKET_PIPELINES})")));
    }
    if let Some(prec_val) = body.get("workflow_precedence")
        && !prec_val.is_null()
    {
        let Some(prec) = prec_val.as_str() else {
            return Err((StatusCode::BAD_REQUEST, "`workflow_precedence` must be a string (`kiln_first`, `github_first`, or `both`)".into()));
        };
        if !matches!(prec, "kiln_first" | "github_first" | "both") {
            return Err((StatusCode::BAD_REQUEST, "`workflow_precedence`: expected `kiln_first`, `github_first`, or `both`".into()));
        }
        cfg.workflow_precedence = prec.to_owned();
    }
    if let Some(cache) = body.get("cache_config") {
        if !cache.is_object() {
            return Err((StatusCode::BAD_REQUEST, "`cache_config` must be a JSON object".into()));
        }
        cfg.cache_config = cache.clone();
    }
    if let Some(cred) = body.get("credential_binding") {
        validate_credential_binding(cred)?;
        cfg.credential_binding = cred.clone();
    }
    // Check availability AFTER validating candidate `credential_binding` so a single `PUT` can
    // atomically bind a custom secret name and enable `github-actions` in one request.
    let may = available_for_binding(hub, &repo, actor, cfg.credential_binding.get("github")).await;
    if let Some(p) = asked.iter().find(|p| !may.contains(&p.as_str())) {
        return Err((StatusCode::UNPROCESSABLE_ENTITY, format!("{p} isn't one {} may have here: {}", repo.name, may.join(", "))));
    }
    cfg.repo_id = repo.id.clone();
    cfg.providers = asked.clone();
    cfg.updated_at = crate::util::now_unix();
    cfg.updated_by = by.to_owned();
    hub.store.set_project_ci_config(cfg.clone()).await.map_err(fail)?;
    evict_repo_caches(&repo.id);
    hub.store.audit(by.to_owned(), "ci.providers.set".into(), format!("{}: {}", repo.name, asked.join(", "))).await;
    Ok(json!({
        "repo": repo.name,
        "providers": cfg.providers,
        "available": available_for(hub, &repo, actor).await,
        "workflow_precedence": cfg.workflow_precedence,
        "cache_config": cfg.cache_config,
        "credential_binding": cfg.credential_binding,
        "updated_at": cfg.updated_at,
        "updated_by": cfg.updated_by,
    }))
}

async fn repo_by(hub: &Hub, key: &str) -> Result<Repo, Fail> {
    hub.store.repos().await.map_err(fail)?.into_iter().find(|r| r.name == key || r.id == key).ok_or((StatusCode::NOT_FOUND, "no such repository".into()))
}

/// Keeps every external provider's runs in kiln's tables, for as long as the server runs: what
/// changed since the last look, every 20 seconds (webhooks bring a run sooner).
#[allow(clippy::disallowed_methods)] // (c) providers' runs polled every 20 s; their webhooks would tell
pub async fn sync_loop(hub: Arc<Hub>) -> anyhow::Result<()> {
    loop {
        if !hub.shutdown.sleep(std::time::Duration::from_secs(20)).await {
            return Ok(());
        }
        let Ok(repos) = hub.store.repos().await else { continue };
        for repo in repos {
            for p in elsewhere(&hub, &repo).await {
                if let Err(e) = sync_one(&hub, &repo, &p).await {
                    tracing::debug!(repo = %repo.name, provider = %p, error = %format!("{e:#}"), "a provider's runs didn't sync");
                }
            }
        }
    }
}

/// kiln's state for a provider's status and conclusion (GitHub's words, which GitLab's and
/// Bitbucket's are mapped to first).
pub fn kiln_status(status: &str, conclusion: Option<&str>) -> &'static str {
    match status {
        "queued" | "requested" | "pending" | "waiting" | "created" | "preparing" | "scheduled" | "manual" => "queued",
        "in_progress" | "running" => "running",
        _ => match conclusion.unwrap_or_default() {
            "success" | "neutral" => "succeeded",
            "cancelled" | "canceled" | "stale" => "cancelled",
            "skipped" => "skipped",
            "timed_out" => "timed_out",
            _ => "failed",
        },
    }
}

/// An RFC 3339 time as Unix seconds.
pub fn unix(v: Option<&Value>) -> Option<i64> {
    let s = v?.as_str()?;
    time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok().map(time::OffsetDateTime::unix_timestamp)
}

/// The settings kiln keeps per repository and provider (unused fields are free for providers).
pub type Settings = BTreeMap<String, Value>;

#[cfg(test)]
mod tests {
    use super::*;
    use kiln_seams::ci_provider::{Job, Step, parse_job_logs};

    #[test]
    fn w23_r09_states() {
        assert_eq!(kiln_status("queued", None), "queued");
        assert_eq!(kiln_status("in_progress", None), "running");
        assert_eq!(kiln_status("completed", Some("success")), "succeeded");
        assert_eq!(kiln_status("completed", Some("failure")), "failed");
        assert_eq!(kiln_status("completed", Some("cancelled")), "cancelled");
        assert_eq!(kiln_status("completed", Some("timed_out")), "timed_out");
        assert_eq!(unix(Some(&json!("2026-10-18T12:00:00Z"))), Some(1_792_324_800));
    }

    #[test]
    fn ad4_refusal_to_fail_status_mapping() {
        assert_eq!(refusal_to_fail(Refusal::PermissionDenied { scope: "secrets:write".into() }).0, StatusCode::FORBIDDEN);
        assert_eq!(refusal_to_fail(Refusal::NotFound { what: "run".into() }).0, StatusCode::NOT_FOUND);
        assert_eq!(refusal_to_fail(Refusal::Conflict { why: "done".into() }).0, StatusCode::CONFLICT);
        assert_eq!(refusal_to_fail(Refusal::RateLimited { retry_after_ms: 5_000 }).0, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(refusal_to_fail(Refusal::Invalid { what: "x", why: "bad".into() }).0, StatusCode::BAD_REQUEST);
        assert_eq!(refusal_to_fail(Refusal::TooLarge { what: "artifact", limit: 10 }).0, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(refusal_to_fail(Refusal::Unsupported { what: "foo", why: "no".into() }).0, StatusCode::NOT_IMPLEMENTED);
        assert_eq!(refusal_to_fail(Refusal::Unavailable("down".into())).0, StatusCode::BAD_GATEWAY);
    }

    #[test]
    fn ad4_credential_binding_rejects_url_overrides_and_user_impersonation() {
        // Safe repo-scoped secret reference + kind passes.
        assert!(validate_credential_binding(&json!({})).is_ok());
        assert!(validate_credential_binding(&json!({ "github": { "kind": "pat", "secret": "GH_PAT" } })).is_ok());
        // Raw secret keys are rejected with 400.
        assert_eq!(validate_credential_binding(&json!({ "github": { "token": "ghp_secret" } })).map_err(|(s, _)| s), Err(StatusCode::BAD_REQUEST));
        assert_eq!(validate_credential_binding(&json!({ "nested": [{ "pat": "ghp_secret" }] })).map_err(|(s, _)| s), Err(StatusCode::BAD_REQUEST));
        // SSRF URL overrides are rejected with 400.
        assert_eq!(
            validate_credential_binding(&json!({ "github": { "api_url": "http://169.254.169.254/latest" } })).map_err(|(s, _)| s),
            Err(StatusCode::BAD_REQUEST)
        );
        assert_eq!(
            validate_credential_binding(&json!({ "github": { "web_url": "https://evil.example" } })).map_err(|(s, _)| s),
            Err(StatusCode::BAD_REQUEST)
        );
        // Cross-user OAuth impersonation field is rejected with 400.
        assert_eq!(
            validate_credential_binding(&json!({ "github": { "user": "admin" } })).map_err(|(s, _)| s),
            Err(StatusCode::BAD_REQUEST)
        );
        // Unknown top-level provider binding key is rejected with 400 (P2 #6 allowlist).
        assert_eq!(validate_credential_binding(&json!({ "gitlab": {} })).map_err(|(s, _)| s), Err(StatusCode::BAD_REQUEST));
        assert_eq!(validate_credential_binding(&json!({ "extra": "x" })).map_err(|(s, _)| s), Err(StatusCode::BAD_REQUEST));
        // Unknown github binding key or invalid secret name is rejected with 400.
        assert_eq!(
            validate_credential_binding(&json!({ "github": { "secret": "GITHUB_FORBIDDEN" } })).map_err(|(s, _)| s),
            Err(StatusCode::BAD_REQUEST)
        );
    }

    /// AD-4 regression (Blocker #3 + #1a): `GET -> PUT /api/ci/repos/:repo/providers` always
    /// round-trips cleanly with canonical `workflow_precedence` (`"both"`), AND rejects `api_url`
    /// override with 400 Bad Request through `providers::set`.
    #[test]
    fn ad4_providers_show_to_set_round_trip_preserves_canonical_precedence() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            let repo = hub
                .store
                .upsert_repo(Repo {
                    id: "r-rtrip".into(),
                    name: "acme/rtrip".into(),
                    clone_url: "https://github.com/acme/rtrip.git".into(),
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
            let shown = show(&hub, &repo.name).await.map_err(|(s, m)| anyhow::anyhow!("{s}: {m}"))?;
            assert_eq!(shown.get("workflow_precedence"), Some(&json!("both")));
            // Round-trip GET payload directly back into PUT `set`.
            let saved = set(&hub, &repo.name, &shown, "admin").await.map_err(|(s, m)| anyhow::anyhow!("{s}: {m}"))?;
            assert_eq!(saved.get("workflow_precedence"), Some(&json!("both")));

            // Verify `providers::set` rejects `api_url` and `user` with 400 Bad Request.
            let bad_url = set(&hub, &repo.name, &json!({ "providers": ["kiln"], "credential_binding": { "github": { "api_url": "http://127.0.0.1:8080" } } }), "admin").await;
            assert!(matches!(bad_url, Err((StatusCode::BAD_REQUEST, _))), "api_url override must return 400: {bad_url:?}");
            let bad_user = set(&hub, &repo.name, &json!({ "providers": ["kiln"], "credential_binding": { "github": { "user": "admin" } } }), "admin").await;
            assert!(matches!(bad_user, Err((StatusCode::BAD_REQUEST, _))), "user override must return 400: {bad_user:?}");
            Ok(())
        })
    }

    #[test]
    fn ad4_dual_provider_dispatch_selector_validation() {
        let both = vec![KILN.to_owned(), GITHUB_ACTIONS.to_owned()];
        // Omitted provider fans out to BOTH kiln and github-actions (never silently skips GHA!).
        let fanout = select_dispatch_targets("acme/app", &both, None);
        assert_eq!(fanout, Ok(both.clone()));
        // Explicit provider selects only that provider.
        assert_eq!(select_dispatch_targets("acme/app", &both, Some(GITHUB_ACTIONS)), Ok(vec![GITHUB_ACTIONS.to_owned()]));
        assert_eq!(select_dispatch_targets("acme/app", &both, Some(KILN)), Ok(vec![KILN.to_owned()]));
        // Disallowed provider is refused with 422.
        let bad = select_dispatch_targets("acme/app", &both, Some(GITLAB_CI));
        assert!(matches!(bad, Err((StatusCode::UNPROCESSABLE_ENTITY, _))));
    }

    #[test]
    fn ad4_slice_step_logs_extracts_per_step_bytes_and_timestamps() {
        let job = Job {
            external_id: "9001".into(),
            job_key: "test".into(),
            name: "test".into(),
            run_id: "100".into(),
            run_attempt: 1,
            status: RunStatus::Running,
            conclusion: None,
            runner_name: Some("ubuntu-latest".into()),
            labels: vec!["ubuntu-latest".into()],
            html_url: String::new(),
            started_at: Some(1_700_000_000),
            finished_at: None,
            steps: vec![
                Step { number: 1, name: "Checkout".into(), status: RunStatus::Completed, conclusion: Some(Conclusion::Success), started_at: None, finished_at: None },
                Step { number: 2, name: "Run tests".into(), status: RunStatus::Running, conclusion: None, started_at: None, finished_at: None },
            ],
        };
        let raw = "\
2026-03-10T12:00:00.000Z ##[group]Checkout
2026-03-10T12:00:01.000Z Cloning repository
2026-03-10T12:00:02.000Z ##[endgroup]
2026-03-10T12:00:03.500Z ##[group]Run tests
2026-03-10T12:00:04.250Z running 12 tests
2026-03-10T12:00:05.750Z test ok
2026-03-10T12:00:06.000Z ##[endgroup]
";
        let parsed = parse_job_logs(&job, raw);
        let step0 = slice_step_logs(&parsed, Some(0));
        assert_eq!(String::from_utf8_lossy(&step0.bytes), "Cloning repository\n");
        assert_eq!(step0.times.len(), 1);
        assert_eq!(step0.times.first().map(|(off, _)| *off), Some(0));
        assert!(step0.in_progress);
        assert_eq!(step0.step_statuses, vec![(0, "succeeded".to_owned()), (1, "running".to_owned())]);

        let step1 = slice_step_logs(&parsed, Some(1));
        assert_eq!(String::from_utf8_lossy(&step1.bytes), "running 12 tests\ntest ok\n");
        assert_eq!(step1.times.len(), 2);
        assert_eq!(step1.times.first().map(|(off, _)| *off), Some(0));
        assert_eq!(step1.times.get(1).map(|(off, _)| *off), Some("running 12 tests\n".len()));
    }

    /// RT-Fix-2 (P2 #6): non-string `workflow_precedence` returns 400, atomic single-PUT binds a
    /// custom PAT secret and enables `github-actions` while returning `"available"`, and missing
    /// explicit custom secret fails closed even when `GH_PAT` exists.
    #[test]
    fn rt2_p2_providers_set_validation_and_atomic_custom_pat_binding() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            crate::githost::github::forget();
            let repo = hub
                .store
                .upsert_repo(Repo {
                    id: "r-p26".into(),
                    name: "acme/p26".into(),
                    clone_url: "https://github.com/acme/p26.git".into(),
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

            // Non-string `workflow_precedence` MUST return 400 (never silently ignored).
            for bad_prec in [json!(123), json!(true), json!(["both"]), json!({})] {
                let res = set(&hub, &repo.name, &json!({ "providers": ["kiln"], "workflow_precedence": bad_prec }), "admin").await;
                assert!(matches!(res, Err((StatusCode::BAD_REQUEST, _))), "non-string precedence {bad_prec} must return 400: {res:?}");
            }

            // Plant default `GH_PAT`, then attempt atomic binding to absent `CUSTOM_GH_PAT`:
            // MUST fail closed (422) instead of falling through to `GH_PAT`.
            let repo_scope = crate::ci::secrets::Scope { kind: kiln_ci::secrets::ScopeKind::Repository, id: repo.id.clone() };
            crate::ci::secrets::set(&hub, &repo_scope, "GH_PAT", "ghp_default", "admin").await.map_err(|e| anyhow::anyhow!(e))?;
            let missing_custom = set(
                &hub,
                &repo.name,
                &json!({
                    "providers": ["kiln", "github-actions"],
                    "credential_binding": { "github": { "kind": "pat", "secret": "CUSTOM_GH_PAT" } }
                }),
                "admin",
            )
            .await;
            assert!(
                matches!(missing_custom, Err((StatusCode::UNPROCESSABLE_ENTITY, _))),
                "explicit missing custom secret must fail closed even when GH_PAT exists: {missing_custom:?}"
            );

            // Store `CUSTOM_GH_PAT` (remove `GH_PAT` so ONLY the custom secret unlocks GHA), then
            // atomically bind + enable `github-actions` in a single PUT!
            crate::ci::secrets::delete(&hub, &repo_scope, "GH_PAT").await?;
            crate::ci::secrets::set(&hub, &repo_scope, "CUSTOM_GH_PAT", "ghp_custom_val", "admin").await.map_err(|e| anyhow::anyhow!(e))?;
            let saved = set(
                &hub,
                &repo.name,
                &json!({
                    "providers": ["kiln", "github-actions"],
                    "credential_binding": { "github": { "kind": "pat", "secret": "CUSTOM_GH_PAT" } }
                }),
                "admin",
            )
            .await
            .map_err(|(s, m)| anyhow::anyhow!("{s}: {m}"))?;
            assert_eq!(saved.get("providers"), Some(&json!(["kiln", "github-actions"])));
            let avail = saved.get("available").and_then(Value::as_array).ok_or_else(|| anyhow::anyhow!("missing available: {saved}"))?;
            assert!(avail.contains(&json!("github-actions")), "available must include github-actions: {saved}");
            Ok(())
        })
    }

    /// RT-Fix-2 (P3): `providers::record` clears stale `wait_reason` when a job transitions out
    /// of `queued`/`pending` and assigns monotonic step indices when `number == 0`.
    #[test]
    fn rt2_p3_record_clears_stale_wait_reason_and_handles_zero_step_numbers() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            let repo = hub
                .store
                .upsert_repo(Repo {
                    id: "r-rec".into(),
                    name: "acme/rec".into(),
                    clone_url: "https://github.com/acme/rec.git".into(),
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
            let run = ExtRun {
                external_id: "501".into(),
                number: 1,
                name: "CI".into(),
                path: ".github/workflows/ci.yml".into(),
                event: "push".into(),
                branch: "main".into(),
                sha: "a".repeat(40),
                actor: "ada".into(),
                status: "queued".into(),
                attempt: 1,
                url: "https://github.com/acme/rec/actions/runs/501".into(),
                created_at: 100,
                ..ExtRun::default()
            };
            let queued_job = vec![ExtJob {
                external_id: "601".into(),
                name: "deploy".into(),
                status: "queued".into(),
                ..ExtJob::default()
            }];
            let run_id = record(&hub, &repo, GITHUB_ACTIONS, &run, Some(&queued_job)).await?;
            let rid = run_id.clone();
            hub.store
                .call(move |c| {
                    c.execute("UPDATE jobs SET wait_reason = '{\"reason\":\"approval\"}' WHERE run_id = ?1", [&rid])?;
                    Ok(())
                })
                .await?;

            // Transition job to running with 3 zero-numbered steps: wait_reason must clear and steps must not collide.
            let running_run = ExtRun { status: "running".into(), ..run };
            let running_job = vec![ExtJob {
                external_id: "601".into(),
                name: "deploy".into(),
                status: "running".into(),
                steps: vec![
                    ExtStep { number: 0, name: "init".into(), status: "succeeded".into(), ..ExtStep::default() },
                    ExtStep { number: 0, name: "build".into(), status: "running".into(), ..ExtStep::default() },
                    ExtStep { number: 0, name: "finish".into(), status: "queued".into(), ..ExtStep::default() },
                ],
                ..ExtJob::default()
            }];
            let _ = record(&hub, &repo, GITHUB_ACTIONS, &running_run, Some(&running_job)).await?;
            let rid2 = run_id.clone();
            let (wait_reason, step_idxs): (Option<String>, Vec<i64>) = hub
                .store
                .read(move |c| {
                    let (jid, wr): (String, Option<String>) = c.query_row("SELECT id, wait_reason FROM jobs WHERE run_id = ?1", [&rid2], |r| Ok((r.get(0)?, r.get(1)?)))?;
                    let mut st = c.prepare("SELECT idx FROM steps WHERE job_id = ?1 ORDER BY idx")?;
                    let idxs: Vec<i64> = st.query_map([&jid], |r| r.get(0))?.collect::<Result<_, _>>()?;
                    Ok((wr, idxs))
                })
                .await?;
            assert_eq!(wait_reason, None, "stale wait_reason must be cleared once job leaves queued/pending");
            assert_eq!(step_idxs, vec![0, 1, 2], "zero-numbered steps must receive monotonic indices");
            Ok(())
        })
    }
}
