//! `CiProvider`: what a CI provider does across all 18 UI-driven CI operations (AD-4, CI-W1-A;
//! docs/ci.md W23): workflows (list, enable/disable), `workflow_dispatch` (GitHub REST API
//! `2026-03-10` immediate `200 OK` [`DispatchedRun`]), `repository_dispatch`, workflow runs and
//! jobs (with `job_key`, `external_id`, and steps), parsed per-step job logs with ISO timestamps
//! and live running step status, cancel and force-cancel, rerun (all, failed, single job with
//! `enable_debug_logging`), artifacts (list omitting expired, bounded chunked streaming download
//! via [`ArtifactStream`], delete), caches (list, usage, delete), pending deployment reviews,
//! normalized environments (`/board` and `/:name` with protection rules, reviewers, wait timer,
//! and latest deployment), and repository/environment secrets (pre-sealed base64 ciphertext plus
//! `key_id` only — never plaintext over the seam) and variables.
//!
//! Reads that accept [`IfNoneMatch`] answer [`Conditional::NotModified`] (HTTP 304) when unchanged
//! and cost nothing against the provider's rate limit; counted requests past the budget are refused
//! [`Refusal::RateLimited`] with `retry_after_ms`, never silently dropped. Missing provider scopes
//! are refused [`Refusal::PermissionDenied`] naming the required scope.
//!
//! [`SimCiProvider`] is the bounded, deterministic, in-memory simulator with clock control and
//! fault-injection hooks (rate limits, permission denials, ETag 304, conflicts, unavailable,
//! unsupported, and mid-stream artifact read failures). [`cases`] is the conformance suite that
//! both [`SimCiProvider`] and production provider adapters (such as GitHub Actions REST
//! `2026-03-10`) must pass.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::sync::Arc;

use base64::Engine as _;
use futures::future::BoxFuture;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::conformance::{Case, Failure, ensure, fine, refused, same};

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

// ---------------------------------------------------------------------------------- bounds

/// Maximum byte length of names, paths, branch refs, keys, and identifiers.
pub const NAME_MAX: usize = 256;
/// Maximum byte length of variable values, review comments, and dispatch payloads.
pub const VALUE_MAX: usize = 65_536;
/// Maximum byte length of a base64-encoded pre-sealed secret payload (fits a full 48 KiB
/// LibSodium `crypto_box_seal` ciphertext: `(49_152 + 48) * 4 / 3 = 65,600` bytes).
pub const SEALED_MAX: usize = 65_600;
/// Maximum items returned on a single page (matches GitHub REST API `per_page=100`).
pub const PAGE_MAX: usize = 100;
/// Maximum bytes returned by a single [`ArtifactStream::next_chunk`] call (1 MiB), preventing
/// multi-GiB artifact archives from being buffered whole in memory.
pub const CHUNK_MAX: usize = 1 << 20;
/// Maximum raw job log bytes parsed by [`parse_job_logs`] (64 MiB).
pub const LOG_MAX: usize = 64 << 20;
/// Default hourly request budget for [`SimCiProvider`] (GitHub App installation's 5,000/hour).
pub const GITHUB_HOURLY: u32 = 5000;
/// Maximum repositories held by [`SimCiProvider`].
pub const SIM_REPOS: usize = 256;
/// Maximum workflows per repository held by [`SimCiProvider`].
pub const SIM_WORKFLOWS: usize = 256;
/// Maximum workflow runs per repository held by [`SimCiProvider`].
pub const SIM_RUNS: usize = 10_000;
/// Maximum jobs per workflow run held by [`SimCiProvider`].
pub const SIM_JOBS: usize = 1000;
/// Maximum total raw job log bytes held across all repositories in [`SimCiProvider`].
pub const SIM_LOG_BYTES: usize = 64 << 20;
/// Maximum artifacts per repository held by [`SimCiProvider`].
pub const SIM_ARTIFACTS: usize = 1000;
/// Maximum total artifact payload bytes held across all repositories in [`SimCiProvider`].
pub const SIM_ARTIFACT_BYTES: usize = 64 << 20;
/// Maximum cache entries per repository held by [`SimCiProvider`].
pub const SIM_CACHES: usize = 1000;
/// Maximum environments per repository (and pending deployments per run) held by [`SimCiProvider`].
pub const SIM_ENVIRONMENTS: usize = 256;
/// Maximum secrets per scope held by [`SimCiProvider`].
pub const SIM_SECRETS: usize = 1000;
/// Maximum variables per scope held by [`SimCiProvider`].
pub const SIM_VARIABLES: usize = 1000;
/// Maximum `repository_dispatch` events recorded per repository by [`SimCiProvider`].
pub const SIM_DISPATCHES: usize = 1000;
/// Maximum queued one-shot faults held by [`SimCiProvider`].
pub const SIM_FAULTS: usize = 256;

/// Where [`SimCiProvider`]'s deterministic clock starts (Unix milliseconds).
const EPOCH_MS: u64 = 1_800_000_000_000;
/// Default rate-limit window duration in milliseconds (1 hour).
const HOUR_MS: u64 = 3_600_000;

// ---------------------------------------------------------------------------------- core types

/// Conditional read header (`If-None-Match`), carrying an opaque ETag from an earlier response.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IfNoneMatch(pub Option<String>);

impl IfNoneMatch {
    /// Unconditional read (always fetch fresh state).
    pub const NONE: Self = Self(None);

    /// Conditional read against `etag`.
    pub fn etag(etag: impl Into<String>) -> Self {
        Self(Some(etag.into()))
    }

    pub fn as_deref(&self) -> Option<&str> {
        self.0.as_deref()
    }
}

/// Answer to an ETag-conditional read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Conditional<T> {
    /// Unchanged since the caller's ETag (HTTP 304); costs nothing against the rate limit.
    NotModified,
    /// Current state and its ETag for the next conditional read.
    Fresh { etag: String, value: T },
}

impl<T> Conditional<T> {
    pub fn is_not_modified(&self) -> bool {
        matches!(self, Self::NotModified)
    }

    pub fn into_fresh(self) -> Option<(T, String)> {
        match self {
            Self::Fresh { etag, value } => Some((value, etag)),
            Self::NotModified => None,
        }
    }
}

/// Cursor pagination parameters.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageQuery {
    /// Opaque cursor returned as [`Page::next_cursor`] by the previous page.
    pub cursor: Option<String>,
    /// Maximum items to return (`1..=PAGE_MAX`; defaults to [`PAGE_MAX`] when `None`; `Some(0)` is
    /// refused [`Refusal::Invalid`]).
    pub limit: Option<u32>,
}

impl PageQuery {
    pub fn first(limit: u32) -> Self {
        Self { cursor: None, limit: Some(limit) }
    }

    pub fn after(cursor: impl Into<String>, limit: u32) -> Self {
        Self { cursor: Some(cursor.into()), limit: Some(limit) }
    }
}

/// One page of results with an optional cursor for the next page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub next_cursor: Option<String>,
    pub total_count: Option<u64>,
}

/// Lifecycle state of a workflow definition on a provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowState {
    Active,
    DisabledManually,
    DisabledInactivity,
    DisabledFork,
    Deleted,
    Unknown,
}

/// A workflow definition listed by a CI provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workflow {
    pub external_id: String,
    pub name: String,
    pub path: String,
    pub state: WorkflowState,
    pub html_url: String,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Request to manually dispatch a workflow (`workflow_dispatch`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowDispatch {
    /// Workflow external id, repository-relative path (`.github/workflows/ci.yml`), or file name.
    pub workflow: String,
    /// Git branch or tag ref (e.g. `"main"`, `"refs/heads/main"`).
    pub git_ref: String,
    /// Key-value inputs passed to the workflow.
    pub inputs: BTreeMap<String, String>,
}

/// Immediate run reference returned by `workflow_dispatch` (GitHub REST API `2026-03-10` `200 OK`
/// response shape: `{ workflow_run_id, run_url, html_url }`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchedRun {
    pub external_id: String,
    pub url: String,
    pub html_url: String,
}

/// Request to emit a custom repository event (`repository_dispatch`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepositoryDispatch {
    pub event_type: String,
    pub client_payload: Value,
}

/// Normalized execution lifecycle status for runs, jobs, and steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Queued,
    Waiting,
    Running,
    Completed,
}

impl RunStatus {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed)
    }
}

/// Normalized terminal conclusion for runs, jobs, and steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Conclusion {
    Success,
    Failure,
    Cancelled,
    Skipped,
    TimedOut,
    Neutral,
    ActionRequired,
    Stale,
}

/// Filter parameters for [`CiProvider::list_runs`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunFilter {
    /// Match workflow by external id, full path, or filename.
    pub workflow: Option<String>,
    pub branch: Option<String>,
    pub event: Option<String>,
    pub status: Option<RunStatus>,
    pub actor: Option<String>,
}

/// A workflow run reported by a CI provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub external_id: String,
    pub number: u64,
    pub attempt: u32,
    pub workflow_id: String,
    pub workflow_name: String,
    pub workflow_path: String,
    pub display_title: Option<String>,
    pub event: String,
    pub branch: String,
    pub sha: String,
    pub actor: String,
    pub status: RunStatus,
    pub conclusion: Option<Conclusion>,
    pub html_url: String,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub updated_at: i64,
    pub debug_logging: bool,
}

/// One step of a job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    pub number: u32,
    pub name: String,
    pub status: RunStatus,
    pub conclusion: Option<Conclusion>,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
}

/// A job belonging to a workflow run, carrying both `job_key` (Kiln's `jobs.key`) and provider
/// `external_id` so single-job reruns and log reads resolve unambiguously.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    pub external_id: String,
    pub job_key: String,
    pub name: String,
    pub run_id: String,
    pub run_attempt: u32,
    pub status: RunStatus,
    pub conclusion: Option<Conclusion>,
    pub runner_name: Option<String>,
    pub labels: Vec<String>,
    pub html_url: String,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub steps: Vec<Step>,
}

/// One parsed line of a step's log, preserving its ISO-8601/RFC-3339 timestamp when present.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogLine {
    /// 1-based line number within the step.
    pub line: u32,
    /// Original RFC-3339 timestamp token if present on the raw line.
    pub timestamp: Option<String>,
    /// Parsed Unix timestamp in milliseconds, if `timestamp` was valid RFC-3339.
    pub timestamp_ms: Option<i64>,
    /// Log text with the leading timestamp prefix removed.
    pub text: String,
}

/// Parsed log slice for one step of a job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepLog {
    pub step_number: u32,
    pub step_name: String,
    pub status: RunStatus,
    pub conclusion: Option<Conclusion>,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub lines: Vec<LogLine>,
}

/// Parsed per-step job logs including live status for running steps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobLogs {
    pub job_external_id: String,
    pub status: RunStatus,
    /// True while the job has not reached [`RunStatus::Completed`].
    pub in_progress: bool,
    pub steps: Vec<StepLog>,
    /// True if raw logs exceeded [`LOG_MAX`] and were safely cut at a line boundary.
    pub truncated: bool,
}

/// Outcome of [`CiProvider::cancel_run`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelOutcome {
    /// Cancellation (graceful or forced) was accepted.
    Accepted,
    /// The run was already cancelled; idempotent no-op.
    AlreadyTerminal,
}

/// Which jobs of a run to rerun.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "scope", rename_all = "snake_case")]
pub enum RerunScope {
    /// Rerun all jobs in the workflow run.
    All,
    /// Rerun only failed (non-succeeded, non-skipped) jobs.
    Failed,
    /// Rerun a single job by its provider `external_id`.
    Job { external_id: String },
}

/// Request parameters for [`CiProvider::rerun`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RerunRequest {
    pub scope: RerunScope,
    pub enable_debug_logging: bool,
}

/// Outcome of [`CiProvider::rerun`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RerunOutcome {
    pub run_id: String,
    pub attempt: u32,
    /// True when a concurrent or duplicate rerun coalesced with an already-active rerun attempt.
    pub already_in_progress: bool,
}

/// An artifact produced by a workflow run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artifact {
    pub external_id: String,
    pub name: String,
    pub size_bytes: u64,
    pub digest: Option<String>,
    pub expired: bool,
    pub created_at: i64,
    pub expires_at: Option<i64>,
    pub run_id: String,
}

/// Filter parameters for [`CiProvider::list_caches`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheFilter {
    /// Key prefix filter.
    pub key: Option<String>,
    /// Git ref filter (e.g. `"refs/heads/main"`).
    pub git_ref: Option<String>,
}

/// One Actions cache entry on a provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheEntry {
    pub external_id: String,
    pub key: String,
    pub git_ref: String,
    pub version: String,
    pub size_bytes: u64,
    pub created_at: i64,
    pub last_accessed_at: i64,
}

/// Aggregate cache storage usage for a repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheUsage {
    pub active_caches_count: u64,
    pub active_caches_size_bytes: u64,
}

/// A deployment gate waiting on review or wait timer for a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingDeployment {
    pub environment_id: String,
    pub environment_name: String,
    pub wait_timer_minutes: u32,
    pub wait_timer_started_at: Option<i64>,
    pub current_user_can_approve: bool,
    pub reviewers: Vec<String>,
}

/// Decision submitted for one or more pending deployments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeploymentDecision {
    Approved,
    Rejected,
}

/// Review submission for [`CiProvider::review_pending_deployment`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeploymentReview {
    pub environment_ids: Vec<String>,
    pub decision: DeploymentDecision,
    pub comment: String,
    /// Optional signed-in actor (e.g. user login) on whose behalf the review is submitted so
    /// adapters can select that person's OAuth/PAT credential without minting a per-caller
    /// provider instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
}

/// Confirmation of one reviewed pending deployment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewedDeployment {
    pub environment_id: String,
    pub environment_name: String,
    pub decision: DeploymentDecision,
}

/// Deployment branch/tag restriction policy for an environment.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BranchPolicy {
    #[default]
    Any,
    ProtectedBranches,
    Custom { branches: Vec<String>, tags: Vec<String> },
}

/// Normalized protection rules for an environment (used by `/board` and `/:name`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentProtection {
    pub reviewers: Vec<String>,
    pub prevent_self_review: bool,
    pub wait_timer_minutes: u32,
    pub branch_policy: BranchPolicy,
}

/// Snapshot of an environment's latest deployment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeploymentSummary {
    pub external_id: String,
    pub sha: String,
    pub git_ref: String,
    pub creator: String,
    pub state: Option<String>,
    pub url: Option<String>,
    pub created_at: i64,
}

/// Normalized environment representation for `/board` and `/:name`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Environment {
    pub external_id: String,
    pub name: String,
    pub url: Option<String>,
    pub protection: EnvironmentProtection,
    pub latest_deployment: Option<DeploymentSummary>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Scope for provider secrets and variables (repository or named environment).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "scope", rename_all = "snake_case")]
pub enum ConfigScope {
    Repository,
    Environment { name: String },
}

/// Public key returned by a provider for client-side secret sealing (e.g. LibSodium
/// `crypto_box_seal`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretsPublicKey {
    pub key_id: String,
    pub key_b64: String,
}

/// Metadata for a stored secret — never holds plaintext or ciphertext.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretMeta {
    pub name: String,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Pre-sealed secret payload to create or update over the seam. Plaintext secret values never
/// cross [`CiProvider`]; `Debug` redacts the ciphertext to its byte length.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SealedSecret {
    pub name: String,
    pub key_id: String,
    pub encrypted_value_b64: String,
}

impl fmt::Debug for SealedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SealedSecret")
            .field("name", &self.name)
            .field("key_id", &self.key_id)
            .field("encrypted_value_b64", &format_args!("{} bytes", self.encrypted_value_b64.len()))
            .finish()
    }
}

/// A non-secret configuration variable on a provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Variable {
    pub name: String,
    pub value: String,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Create or update payload for [`CiProvider::upsert_variable`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpsertVariable {
    pub name: String,
    pub value: String,
}

/// Why a CI provider request was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("rate limited; retry after {retry_after_ms} ms")]
    RateLimited { retry_after_ms: u64 },
    #[error("permission denied (requires {scope})")]
    PermissionDenied { scope: String },
    #[error("not found: {what}")]
    NotFound { what: String },
    #[error("conflict: {why}")]
    Conflict { why: String },
    #[error("{what} is invalid: {why}")]
    Invalid { what: &'static str, why: String },
    #[error("provider unavailable: {0}")]
    Unavailable(String),
    #[error("{what} is unsupported: {why}")]
    Unsupported { what: &'static str, why: String },
    #[error("{what} exceeds {limit} bytes")]
    TooLarge { what: &'static str, limit: u64 },
    #[error("simulator holds its most ({what}: {limit})")]
    Full { what: &'static str, limit: usize },
}

// ---------------------------------------------------------------------------------- traits

/// Bounded, chunked byte stream for downloading an artifact archive without buffering the full
/// archive in memory. Each [`ArtifactStream::next_chunk`] returns at most [`CHUNK_MAX`] bytes.
pub trait ArtifactStream: Send + Sync {
    /// Total artifact byte size if known up front.
    fn size_hint(&self) -> Option<u64>;
    /// MIME content type if reported by the provider (e.g. `"application/zip"`).
    fn content_type(&self) -> Option<&str>;
    /// Reads the next chunk (at most `max_bytes.min(CHUNK_MAX)` bytes), or `Ok(None)` at EOF.
    /// `max_bytes == 0` is refused [`Refusal::Invalid`].
    fn next_chunk(&mut self, max_bytes: usize) -> BoxFuture<'_, Result<Option<Vec<u8>>, Refusal>>;
}

/// What a CI provider does across all 18 UI-driven CI operations, scoped by repository
/// (`owner/name`). Credentials stay inside the implementation and never cross this trait.
pub trait CiProvider: Send + Sync + 'static {
    /// Lists a repository's workflows, paged and conditional by ETag.
    fn list_workflows<'a>(&'a self, repo: &'a str, page: PageQuery, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<Page<Workflow>>, Refusal>>;
    /// Enables (`true`) or disables (`false`) a workflow idempotently.
    fn set_workflow_enabled<'a>(&'a self, repo: &'a str, workflow: &'a str, enabled: bool) -> BoxFuture<'a, Result<(), Refusal>>;
    /// Dispatches a workflow manually, returning an immediate [`DispatchedRun`] (`2026-03-10` shape).
    fn workflow_dispatch<'a>(&'a self, repo: &'a str, dispatch: WorkflowDispatch) -> BoxFuture<'a, Result<DispatchedRun, Refusal>>;
    /// Emits a custom `repository_dispatch` event.
    fn repository_dispatch<'a>(&'a self, repo: &'a str, dispatch: RepositoryDispatch) -> BoxFuture<'a, Result<(), Refusal>>;
    /// Lists workflow runs filtered by workflow, branch, event, status, and actor, paged and conditional.
    fn list_runs<'a>(&'a self, repo: &'a str, filter: RunFilter, page: PageQuery, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<Page<Run>>, Refusal>>;
    /// Reads a single workflow run by provider external id, conditional by ETag.
    fn get_run<'a>(&'a self, repo: &'a str, run_id: &'a str, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<Run>, Refusal>>;
    /// Lists jobs of a run (optionally for a specific attempt), carrying `job_key`, `external_id`, and steps.
    fn list_jobs<'a>(&'a self, repo: &'a str, run_id: &'a str, attempt: Option<u32>, page: PageQuery, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<Page<Job>>, Refusal>>;
    /// Reads parsed per-step log slices with ISO timestamps and running step status for a job
    /// (`run_id` is optional for providers like GitHub Actions and passed by providers like
    /// Bitbucket Pipelines that scope job logs by run/pipeline id).
    fn get_job_logs<'a>(&'a self, repo: &'a str, run_id: Option<&'a str>, job_id: &'a str, step: Option<u32>) -> BoxFuture<'a, Result<JobLogs, Refusal>>;
    /// Cancels a run (`force = false` graceful cancel; `force = true` force-cancel).
    fn cancel_run<'a>(&'a self, repo: &'a str, run_id: &'a str, force: bool) -> BoxFuture<'a, Result<CancelOutcome, Refusal>>;
    /// Reruns all jobs, failed jobs, or one job by external id, optionally enabling debug logging.
    fn rerun<'a>(&'a self, repo: &'a str, run_id: &'a str, req: RerunRequest) -> BoxFuture<'a, Result<RerunOutcome, Refusal>>;
    /// Lists active (non-expired) artifacts for a run, paged and conditional by ETag.
    fn list_artifacts<'a>(&'a self, repo: &'a str, run_id: &'a str, page: PageQuery, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<Page<Artifact>>, Refusal>>;
    /// Opens a bounded chunked stream to download an artifact archive.
    fn download_artifact<'a>(&'a self, repo: &'a str, artifact_id: &'a str) -> BoxFuture<'a, Result<Box<dyn ArtifactStream>, Refusal>>;
    /// Deletes an artifact by provider external id.
    fn delete_artifact<'a>(&'a self, repo: &'a str, artifact_id: &'a str) -> BoxFuture<'a, Result<(), Refusal>>;
    /// Lists cache entries for a repository, filtered by key prefix and ref, paged and conditional.
    fn list_caches<'a>(&'a self, repo: &'a str, filter: CacheFilter, page: PageQuery, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<Page<CacheEntry>>, Refusal>>;
    /// Reads aggregate cache entry count and byte usage for a repository, conditional by ETag.
    fn cache_usage<'a>(&'a self, repo: &'a str, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<CacheUsage>, Refusal>>;
    /// Deletes a cache entry by provider external id.
    fn delete_cache<'a>(&'a self, repo: &'a str, cache_id: &'a str) -> BoxFuture<'a, Result<(), Refusal>>;
    /// Lists deployment gates currently waiting for approval on a run (optionally scoped to
    /// `actor` so `current_user_can_approve` reflects that signed-in reviewer's permissions).
    fn list_pending_deployments<'a>(&'a self, repo: &'a str, run_id: &'a str, actor: Option<&'a str>) -> BoxFuture<'a, Result<Vec<PendingDeployment>, Refusal>>;
    /// Approves or rejects pending deployment gates by environment id with a comment.
    fn review_pending_deployment<'a>(&'a self, repo: &'a str, run_id: &'a str, review: DeploymentReview) -> BoxFuture<'a, Result<Vec<ReviewedDeployment>, Refusal>>;
    /// Lists normalized environments for `/board`, paged and conditional by ETag.
    fn list_environments<'a>(&'a self, repo: &'a str, page: PageQuery, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<Page<Environment>>, Refusal>>;
    /// Reads a single normalized environment for `/:name`, conditional by ETag.
    fn get_environment<'a>(&'a self, repo: &'a str, name: &'a str, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<Environment>, Refusal>>;
    /// Reads the provider's public key used to seal secrets before calling `upsert_secret`.
    fn get_secrets_public_key<'a>(&'a self, repo: &'a str, scope: ConfigScope) -> BoxFuture<'a, Result<SecretsPublicKey, Refusal>>;
    /// Lists secret metadata (never values) for a repository or environment scope, paged and conditional.
    fn list_secrets<'a>(&'a self, repo: &'a str, scope: ConfigScope, page: PageQuery, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<Page<SecretMeta>>, Refusal>>;
    /// Creates or updates a secret using pre-sealed base64 ciphertext and `key_id`.
    fn upsert_secret<'a>(&'a self, repo: &'a str, scope: ConfigScope, secret: SealedSecret) -> BoxFuture<'a, Result<(), Refusal>>;
    /// Deletes a secret by name in a repository or environment scope.
    fn delete_secret<'a>(&'a self, repo: &'a str, scope: ConfigScope, name: &'a str) -> BoxFuture<'a, Result<(), Refusal>>;
    /// Lists configuration variables for a repository or environment scope, paged and conditional.
    fn list_variables<'a>(&'a self, repo: &'a str, scope: ConfigScope, page: PageQuery, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<Page<Variable>>, Refusal>>;
    /// Creates or updates a variable in a repository or environment scope.
    fn upsert_variable<'a>(&'a self, repo: &'a str, scope: ConfigScope, variable: UpsertVariable) -> BoxFuture<'a, Result<(), Refusal>>;
    /// Deletes a variable by name in a repository or environment scope.
    fn delete_variable<'a>(&'a self, repo: &'a str, scope: ConfigScope, name: &'a str) -> BoxFuture<'a, Result<(), Refusal>>;
}

// ---------------------------------------------------------------------------------- shared validation & log parsing

/// Checks that `repo` is a valid `owner/name` repository identifier without control chars or traversal.
pub fn check_repo(repo: &str) -> Result<(), Refusal> {
    if repo.is_empty() || repo.len() > NAME_MAX || repo.chars().any(|c| c.is_control() || c.is_whitespace()) || repo.contains('\\') {
        return Err(Refusal::Invalid { what: "repository", why: format!("must be 1 to {NAME_MAX} non-whitespace bytes") });
    }
    let Some((owner, name)) = repo.split_once('/') else {
        return Err(Refusal::Invalid { what: "repository", why: "must be `owner/name`".into() });
    };
    let valid_part = |p: &str| !p.is_empty() && p != "." && p != ".." && !p.contains('/') && p.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
    if !valid_part(owner) || !valid_part(name) {
        return Err(Refusal::Invalid { what: "repository", why: format!("{repo:?} is not a valid `owner/name`") });
    }
    Ok(())
}

/// Checks a secret or variable identifier (`[A-Za-z_][A-Za-z0-9_]*`, 1 to [`NAME_MAX`] bytes).
pub fn check_config_name(name: &str) -> Result<(), Refusal> {
    if name.is_empty() || name.len() > NAME_MAX {
        return Err(Refusal::Invalid { what: "config name", why: format!("must be 1 to {NAME_MAX} bytes") });
    }
    let Some(&first) = name.as_bytes().first() else {
        return Err(Refusal::Invalid { what: "config name", why: "must not be empty".into() });
    };
    if !(first.is_ascii_alphabetic() || first == b'_') || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err(Refusal::Invalid { what: "config name", why: format!("{name:?} must match [A-Za-z_][A-Za-z0-9_]*") });
    }
    Ok(())
}

/// Validates a pre-sealed secret payload before crossing the seam.
pub fn check_sealed_secret(secret: &SealedSecret) -> Result<(), Refusal> {
    check_config_name(&secret.name)?;
    if secret.key_id.trim().is_empty() || secret.key_id.len() > NAME_MAX {
        return Err(Refusal::Invalid { what: "key_id", why: format!("must be 1 to {NAME_MAX} non-blank bytes") });
    }
    if secret.encrypted_value_b64.is_empty() {
        return Err(Refusal::Invalid { what: "encrypted_value_b64", why: "must not be empty".into() });
    }
    if secret.encrypted_value_b64.len() > SEALED_MAX {
        return Err(Refusal::TooLarge { what: "sealed secret", limit: SEALED_MAX as u64 });
    }
    let decoded = B64.decode(&secret.encrypted_value_b64).map_err(|_| Refusal::Invalid { what: "encrypted_value_b64", why: "must be valid standard base64 ciphertext".into() })?;
    if decoded.is_empty() {
        return Err(Refusal::Invalid { what: "encrypted_value_b64", why: "decoded ciphertext must not be empty".into() });
    }
    Ok(())
}

/// Validates [`PageQuery`] and resolves its effective page size (`1..=PAGE_MAX`).
pub fn check_page(page: &PageQuery) -> Result<usize, Refusal> {
    match page.limit {
        Some(0) => Err(Refusal::Invalid { what: "page limit", why: "must be at least 1".into() }),
        Some(n) => Ok(usize::try_from(n).unwrap_or(PAGE_MAX).min(PAGE_MAX)),
        None => Ok(PAGE_MAX),
    }
}

/// Parses a GitHub Actions-style raw job log (`<RFC-3339> ##[group]<step>` / `<RFC-3339> <line>`)
/// into per-step [`JobLogs`] aligned with `job.steps`, preserving ISO timestamps and running step
/// status, and safely truncating inputs above [`LOG_MAX`] on a UTF-8 line boundary.
pub fn parse_job_logs(job: &Job, raw: &str) -> JobLogs {
    parse_job_logs_with_limit(job, raw, LOG_MAX)
}

fn parse_job_logs_with_limit(job: &Job, raw: &str, max_bytes: usize) -> JobLogs {
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let (body, truncated) = if raw.len() > max_bytes {
        let mut end = max_bytes;
        while end > 0 && !raw.is_char_boundary(end) {
            end = end.saturating_sub(1);
        }
        let slice = raw.get(..end).unwrap_or("");
        let cut = slice.rfind('\n').map_or(slice, |nl| slice.get(..nl).unwrap_or(slice));
        (cut, true)
    } else {
        (raw, false)
    };

    let mut steps: Vec<StepLog> = job
        .steps
        .iter()
        .map(|s| StepLog {
            step_number: s.number,
            step_name: s.name.clone(),
            status: s.status,
            conclusion: s.conclusion,
            started_at: s.started_at,
            finished_at: s.finished_at,
            lines: Vec::new(),
        })
        .collect();

    let synthetic = steps.is_empty();
    let mut synthetic_open = false;
    let mut current: Option<usize> = (!steps.is_empty()).then_some(0);
    let mut matched_step: Option<usize> = None;
    let mut nested_groups: usize = 0;

    for raw_line in body.lines() {
        let raw_line = raw_line.strip_prefix('\u{feff}').unwrap_or(raw_line);
        let raw_line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let (timestamp, timestamp_ms, text) = split_iso_timestamp(raw_line);

        if let Some(title) = text.strip_prefix("##[group]") {
            let trimmed = title.trim();
            if synthetic {
                if !synthetic_open {
                    let next_num = u32::try_from(steps.len()).unwrap_or(u32::MAX).saturating_add(1);
                    steps.push(StepLog {
                        step_number: next_num,
                        step_name: trimmed.to_owned(),
                        status: job.status,
                        conclusion: job.conclusion,
                        started_at: job.started_at,
                        finished_at: job.finished_at,
                        lines: Vec::new(),
                    });
                    current = steps.len().checked_sub(1);
                    synthetic_open = true;
                    nested_groups = 0;
                    continue;
                }
                nested_groups = nested_groups.saturating_add(1);
            } else if let Some(idx) = match_step_index(&steps, matched_step, trimmed) {
                current = Some(idx);
                matched_step = Some(idx);
                nested_groups = 0;
                continue;
            } else {
                nested_groups = nested_groups.saturating_add(1);
            }
        } else if text.trim() == "##[endgroup]" {
            if nested_groups > 0 {
                nested_groups = nested_groups.saturating_sub(1);
            } else {
                if synthetic {
                    synthetic_open = false;
                }
                continue;
            }
        }

        let idx = match current {
            Some(i) => i,
            None => {
                let next_num = u32::try_from(steps.len()).unwrap_or(u32::MAX).saturating_add(1);
                steps.push(StepLog {
                    step_number: next_num,
                    step_name: "output".to_owned(),
                    status: job.status,
                    conclusion: job.conclusion,
                    started_at: job.started_at,
                    finished_at: job.finished_at,
                    lines: Vec::new(),
                });
                let i = steps.len().saturating_sub(1);
                current = Some(i);
                i
            }
        };

        if let Some(step_log) = steps.get_mut(idx) {
            let line = u32::try_from(step_log.lines.len()).unwrap_or(u32::MAX).saturating_add(1);
            step_log.lines.push(LogLine { line, timestamp, timestamp_ms, text: text.to_owned() });
        }
    }

    JobLogs {
        job_external_id: job.external_id.clone(),
        status: job.status,
        in_progress: !job.status.is_terminal(),
        steps,
        truncated,
    }
}

fn match_step_index(steps: &[StepLog], last_matched: Option<usize>, group_title: &str) -> Option<usize> {
    let bare = group_title.strip_prefix("Run ").unwrap_or(group_title);
    let matches_name = |s: &StepLog| s.step_name.eq_ignore_ascii_case(group_title) || s.step_name.eq_ignore_ascii_case(bare);
    let start = last_matched.map_or(0, |i| i.saturating_add(1)).min(steps.len());
    if let Some(rel) = steps.get(start..).and_then(|tail| tail.iter().position(matches_name)) {
        return Some(start.saturating_add(rel));
    }
    steps.get(..start).and_then(|head| head.iter().position(matches_name))
}

fn split_iso_timestamp(line: &str) -> (Option<String>, Option<i64>, &str) {
    let Some((first, rest)) = line.split_once(' ') else {
        return (None, None, line);
    };
    if first.len() < 20 || !first.contains('T') {
        return (None, None, line);
    }
    match time::OffsetDateTime::parse(first, &time::format_description::well_known::Rfc3339) {
        Ok(dt) => {
            let ms = dt.unix_timestamp_nanos().checked_div(1_000_000).and_then(|v| i64::try_from(v).ok());
            (Some(first.to_owned()), ms, rest)
        }
        Err(_) => (None, None, line),
    }
}

// ---------------------------------------------------------------------------------- fault injection

/// Operation category targeted by a fault-injection rule on [`SimCiProvider`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FaultOp {
    Any,
    ListWorkflows,
    SetWorkflowEnabled,
    WorkflowDispatch,
    RepositoryDispatch,
    ListRuns,
    GetRun,
    ListJobs,
    GetJobLogs,
    CancelRun,
    Rerun,
    ListArtifacts,
    DownloadArtifact,
    DeleteArtifact,
    ListCaches,
    CacheUsage,
    DeleteCache,
    ListPendingDeployments,
    ReviewPendingDeployment,
    ListEnvironments,
    GetEnvironment,
    GetSecretsPublicKey,
    ListSecrets,
    UpsertSecret,
    DeleteSecret,
    ListVariables,
    UpsertVariable,
    DeleteVariable,
}

/// Fault injected into [`SimCiProvider`] for testing error, ETag, permission, and race handling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fault {
    RateLimited { retry_after_ms: u64 },
    PermissionDenied { scope: String },
    /// Forces an ETag-conditional read to return [`Conditional::NotModified`] (HTTP 304) without
    /// charging rate limit.
    NotModified,
    Conflict { why: String },
    Unavailable(String),
    Unsupported { what: &'static str, why: String },
}

impl Fault {
    fn into_refusal(self) -> Refusal {
        match self {
            Self::RateLimited { retry_after_ms } => Refusal::RateLimited { retry_after_ms },
            Self::PermissionDenied { scope } => Refusal::PermissionDenied { scope },
            Self::NotModified => Refusal::Conflict { why: "not modified fault applied to non-conditional call".into() },
            Self::Conflict { why } => Refusal::Conflict { why },
            Self::Unavailable(why) => Refusal::Unavailable(why),
            Self::Unsupported { what, why } => Refusal::Unsupported { what, why },
        }
    }
}

// ---------------------------------------------------------------------------------- simulator

struct SimRun {
    run: Run,
    jobs_by_attempt: BTreeMap<u32, Vec<Job>>,
    pending: Vec<PendingDeployment>,
    reviewed_env_ids: VecDeque<String>,
    stuck_cancelling: bool,
    last_rerun_scope: Option<RerunScope>,
}

struct SimArtifact {
    meta: Artifact,
    bytes: Arc<[u8]>,
    content_type: String,
}

struct SimSecretRecord {
    meta: SecretMeta,
    key_id: String,
    encrypted_value_b64: String,
}

#[derive(Default)]
struct SimScopeStore {
    public_key: Option<SecretsPublicKey>,
    secrets: BTreeMap<String, SimSecretRecord>,
    variables: BTreeMap<String, Variable>,
    secrets_version: u64,
    variables_version: u64,
}

struct SimRepo {
    workflows: BTreeMap<String, Workflow>,
    workflows_version: u64,
    runs: BTreeMap<String, SimRun>,
    runs_version: u64,
    jobs_version: u64,
    job_logs: BTreeMap<String, String>,
    artifacts: BTreeMap<String, SimArtifact>,
    artifacts_version: u64,
    caches: BTreeMap<String, CacheEntry>,
    caches_version: u64,
    environments: BTreeMap<String, Environment>,
    environments_version: u64,
    repo_scope: SimScopeStore,
    env_scopes: BTreeMap<String, SimScopeStore>,
    dispatches: Vec<RepositoryDispatch>,
    next_run_id: u64,
    next_run_number: u64,
}

impl SimRepo {
    fn new(repo: &str) -> Self {
        let mut repo_scope = SimScopeStore { secrets_version: 1, variables_version: 1, ..SimScopeStore::default() };
        repo_scope.public_key = Some(default_public_key(repo, &ConfigScope::Repository));
        Self {
            workflows: BTreeMap::new(),
            workflows_version: 1,
            runs: BTreeMap::new(),
            runs_version: 1,
            jobs_version: 1,
            job_logs: BTreeMap::new(),
            artifacts: BTreeMap::new(),
            artifacts_version: 1,
            caches: BTreeMap::new(),
            caches_version: 1,
            environments: BTreeMap::new(),
            environments_version: 1,
            repo_scope,
            env_scopes: BTreeMap::new(),
            dispatches: Vec::new(),
            next_run_id: 1000,
            next_run_number: 1,
        }
    }

    fn find_workflow_id(&self, selector: &str) -> Option<String> {
        if self.workflows.contains_key(selector) {
            return Some(selector.to_owned());
        }
        if let Some(w) = self.workflows.values().find(|w| w.path == selector) {
            return Some(w.external_id.clone());
        }
        if !selector.contains('/') {
            return self.workflows.values().find(|w| w.path.rsplit('/').next() == Some(selector)).map(|w| w.external_id.clone());
        }
        None
    }

    fn find_job_in_run(&self, run_id: &str, job_id: &str) -> Result<&Job, Refusal> {
        let sr = self.runs.get(run_id).ok_or_else(|| Refusal::NotFound { what: format!("run {run_id}") })?;
        if let Some(jobs) = sr.jobs_by_attempt.get(&sr.run.attempt)
            && let Some(job) = jobs.iter().find(|j| j.external_id == job_id)
        {
            return Ok(job);
        }
        for jobs in sr.jobs_by_attempt.values().rev() {
            if let Some(job) = jobs.iter().find(|j| j.external_id == job_id) {
                return Ok(job);
            }
        }
        Err(Refusal::NotFound { what: format!("job {job_id} in run {run_id}") })
    }

    fn find_job(&self, job_id: &str) -> Option<&Job> {
        for sr in self.runs.values() {
            if let Some(jobs) = sr.jobs_by_attempt.get(&sr.run.attempt)
                && let Some(job) = jobs.iter().find(|j| j.external_id == job_id)
            {
                return Some(job);
            }
            for jobs in sr.jobs_by_attempt.values().rev() {
                if let Some(job) = jobs.iter().find(|j| j.external_id == job_id) {
                    return Some(job);
                }
            }
        }
        None
    }

    fn scope_store(&self, scope: &ConfigScope) -> Result<&SimScopeStore, Refusal> {
        match scope {
            ConfigScope::Repository => Ok(&self.repo_scope),
            ConfigScope::Environment { name } => {
                check_env_name(name)?;
                if !self.environments.contains_key(name) {
                    return Err(Refusal::NotFound { what: format!("environment {name}") });
                }
                self.env_scopes.get(name).ok_or_else(|| Refusal::NotFound { what: format!("environment {name}") })
            }
        }
    }

    fn scope_store_mut(&mut self, repo: &str, scope: &ConfigScope) -> Result<&mut SimScopeStore, Refusal> {
        match scope {
            ConfigScope::Repository => Ok(&mut self.repo_scope),
            ConfigScope::Environment { name } => {
                check_env_name(name)?;
                if !self.environments.contains_key(name) {
                    return Err(Refusal::NotFound { what: format!("environment {name}") });
                }
                let entry = self.env_scopes.entry(name.clone()).or_insert_with(|| SimScopeStore {
                    public_key: Some(default_public_key(repo, scope)),
                    secrets: BTreeMap::new(),
                    variables: BTreeMap::new(),
                    secrets_version: 1,
                    variables_version: 1,
                });
                Ok(entry)
            }
        }
    }
}

fn check_env_name(name: &str) -> Result<(), Refusal> {
    if name.trim().is_empty() || name.len() > NAME_MAX || name.chars().any(char::is_control) {
        return Err(Refusal::Invalid { what: "environment name", why: format!("must be 1 to {NAME_MAX} non-blank printable bytes") });
    }
    Ok(())
}

struct SimState {
    repos: BTreeMap<String, SimRepo>,
    total_artifact_bytes: usize,
    total_log_bytes: usize,
    now_ms: u64,
    rate_limit: u32,
    window_ms: u64,
    window_start_ms: u64,
    used: u32,
    counted: u64,
    not_modified: u64,
    denied_scopes: BTreeSet<String>,
    one_shot_faults: VecDeque<(FaultOp, Fault)>,
    persistent_faults: BTreeMap<FaultOp, Fault>,
    stream_fault: Option<(usize, Fault)>,
}

impl SimState {
    fn new() -> Self {
        Self {
            repos: BTreeMap::new(),
            total_artifact_bytes: 0,
            total_log_bytes: 0,
            now_ms: EPOCH_MS,
            rate_limit: GITHUB_HOURLY,
            window_ms: HOUR_MS,
            window_start_ms: EPOCH_MS,
            used: 0,
            counted: 0,
            not_modified: 0,
            denied_scopes: BTreeSet::new(),
            one_shot_faults: VecDeque::new(),
            persistent_faults: BTreeMap::new(),
            stream_fault: None,
        }
    }

    fn now_secs(&self) -> i64 {
        self.now_ms.checked_div(1000).and_then(|s| i64::try_from(s).ok()).unwrap_or(i64::MAX)
    }

    fn take_fault(&mut self, op: FaultOp) -> Option<Fault> {
        if let Some(pos) = self.one_shot_faults.iter().position(|(o, _)| *o == op || *o == FaultOp::Any) {
            return self.one_shot_faults.remove(pos).map(|(_, f)| f);
        }
        self.persistent_faults.get(&op).or_else(|| self.persistent_faults.get(&FaultOp::Any)).cloned()
    }

    fn check_scope(&self, scope: &str) -> Result<(), Refusal> {
        if self.denied_scopes.contains(scope) {
            return Err(Refusal::PermissionDenied { scope: scope.to_owned() });
        }
        Ok(())
    }

    fn charge(&mut self) -> Result<(), Refusal> {
        let window_end = self.window_start_ms.saturating_add(self.window_ms);
        if self.now_ms >= window_end {
            self.window_start_ms = self.now_ms;
            self.used = 0;
        }
        if self.used >= self.rate_limit {
            let retry_after_ms = self.window_start_ms.saturating_add(self.window_ms).saturating_sub(self.now_ms).max(1);
            return Err(Refusal::RateLimited { retry_after_ms });
        }
        self.used = self.used.saturating_add(1);
        self.counted = self.counted.saturating_add(1);
        Ok(())
    }

    fn repo(&self, repo: &str) -> Result<&SimRepo, Refusal> {
        self.repos.get(repo).ok_or_else(|| Refusal::NotFound { what: format!("repository {repo}") })
    }

    fn repo_mut(&mut self, repo: &str) -> Result<&mut SimRepo, Refusal> {
        self.repos.get_mut(repo).ok_or_else(|| Refusal::NotFound { what: format!("repository {repo}") })
    }
}

fn default_public_key(repo: &str, scope: &ConfigScope) -> SecretsPublicKey {
    let label = match scope {
        ConfigScope::Repository => format!("sim-key:{repo}:repo"),
        ConfigScope::Environment { name } => format!("sim-key:{repo}:env:{name}"),
    };
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, label.as_bytes());
    let hex_id = hex::encode(digest.as_ref());
    SecretsPublicKey {
        key_id: format!("kid-{}", hex_id.get(..16).unwrap_or(&hex_id)),
        key_b64: B64.encode(digest.as_ref()),
    }
}

fn make_etag(kind: &str, repo: &str, version: u64, discriminator: &str) -> String {
    let digest = crate::sha256_hex(format!("{kind}\0{repo}\0{version}\0{discriminator}").as_bytes());
    format!("\"{}\"", digest.get(..16).unwrap_or(&digest))
}

fn etag_matches(if_none_match: &IfNoneMatch, current: &str) -> bool {
    if_none_match.as_deref().is_some_and(|given| !given.is_empty() && given == current)
}

fn parse_cursor(cursor: Option<&str>) -> Result<usize, Refusal> {
    match cursor {
        None => Ok(0),
        Some(raw) => raw
            .strip_prefix("c:")
            .and_then(|digits| (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then(|| digits.parse::<usize>().ok()).flatten())
            .ok_or_else(|| Refusal::Invalid { what: "cursor", why: format!("{raw:?} is not a valid pagination cursor") }),
    }
}

fn paginate<T: Clone>(all: &[T], page: &PageQuery) -> Result<Page<T>, Refusal> {
    let limit = check_page(page)?;
    let offset = parse_cursor(page.cursor.as_deref())?;
    let total = u64::try_from(all.len()).unwrap_or(u64::MAX);
    if offset >= all.len() {
        return Ok(Page { items: Vec::new(), next_cursor: None, total_count: Some(total) });
    }
    let end = offset.saturating_add(limit).min(all.len());
    let items = all.get(offset..end).unwrap_or_default().to_vec();
    let next_cursor = (end < all.len()).then(|| format!("c:{end}"));
    Ok(Page { items, next_cursor, total_count: Some(total) })
}

struct SimArtifactStream {
    bytes: Arc<[u8]>,
    pos: usize,
    content_type: String,
    fault: Option<(usize, Fault)>,
    chunks_emitted: usize,
}

impl ArtifactStream for SimArtifactStream {
    fn size_hint(&self) -> Option<u64> {
        u64::try_from(self.bytes.len()).ok()
    }

    fn content_type(&self) -> Option<&str> {
        Some(&self.content_type)
    }

    fn next_chunk(&mut self, max_bytes: usize) -> BoxFuture<'_, Result<Option<Vec<u8>>, Refusal>> {
        let out = (|| {
            if max_bytes == 0 {
                return Err(Refusal::Invalid { what: "chunk size", why: "must be at least 1 byte".into() });
            }
            if let Some((after, fault)) = &self.fault
                && self.chunks_emitted >= *after
            {
                return Err(fault.clone().into_refusal());
            }
            if self.pos >= self.bytes.len() {
                return Ok(None);
            }
            let take = max_bytes.min(CHUNK_MAX);
            let end = self.pos.saturating_add(take).min(self.bytes.len());
            let chunk = self.bytes.get(self.pos..end).unwrap_or_default().to_vec();
            self.pos = end;
            self.chunks_emitted = self.chunks_emitted.saturating_add(1);
            Ok(Some(chunk))
        })();
        Box::pin(async move { out })
    }
}

/// Bounded, deterministic, in-memory [`CiProvider`] simulator with clock and fault-injection
/// controls. Clones share the same underlying state.
#[derive(Clone)]
pub struct SimCiProvider {
    inner: Arc<Mutex<SimState>>,
}

impl Default for SimCiProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl SimCiProvider {
    pub fn new() -> Self {
        Self { inner: Arc::new(Mutex::new(SimState::new())) }
    }

    /// Advances the simulator's deterministic clock by `ms` milliseconds.
    pub fn advance_ms(&self, ms: u64) {
        let mut s = self.inner.lock();
        s.now_ms = s.now_ms.saturating_add(ms);
    }

    /// Current deterministic clock value in Unix milliseconds.
    pub fn now_ms(&self) -> u64 {
        self.inner.lock().now_ms
    }

    /// Requests charged against the rate-limit budget so far.
    pub fn counted_requests(&self) -> u64 {
        self.inner.lock().counted
    }

    /// Conditional reads answered `NotModified` (free) so far.
    pub fn not_modified_responses(&self) -> u64 {
        self.inner.lock().not_modified
    }

    /// Configures the rate-limit budget and window length.
    pub fn set_rate_limit(&self, limit: u32, window_ms: u64) {
        let mut s = self.inner.lock();
        s.rate_limit = limit;
        s.window_ms = window_ms.max(1);
        s.window_start_ms = s.now_ms;
        s.used = 0;
    }

    /// Exhausts the current rate-limit window so subsequent counted requests fail with
    /// [`Refusal::RateLimited`] until `retry_after_ms` elapses.
    pub fn exhaust_rate_limit(&self, retry_after_ms: u64) {
        let mut s = self.inner.lock();
        s.window_ms = retry_after_ms.max(1);
        s.window_start_ms = s.now_ms;
        s.used = s.rate_limit;
    }

    /// Marks `scope` as denied, causing operations requiring it to return
    /// [`Refusal::PermissionDenied`].
    pub fn deny_scope(&self, scope: impl Into<String>) {
        self.inner.lock().denied_scopes.insert(scope.into());
    }

    /// Restores a previously denied `scope`.
    pub fn allow_scope(&self, scope: &str) {
        self.inner.lock().denied_scopes.remove(scope);
    }

    /// Clears all denied scopes.
    pub fn clear_denied_scopes(&self) {
        self.inner.lock().denied_scopes.clear();
    }

    /// Queues a one-shot fault that fires on the next call matching `op`.
    pub fn inject_fault_once(&self, op: FaultOp, fault: Fault) -> Result<(), Refusal> {
        let mut s = self.inner.lock();
        if s.one_shot_faults.len() >= SIM_FAULTS {
            return Err(Refusal::Full { what: "queued faults", limit: SIM_FAULTS });
        }
        s.one_shot_faults.push_back((op, fault));
        Ok(())
    }

    /// Installs or clears (`None`) a persistent fault for `op`.
    pub fn set_persistent_fault(&self, op: FaultOp, fault: Option<Fault>) {
        let mut s = self.inner.lock();
        match fault {
            Some(f) => {
                s.persistent_faults.insert(op, f);
            }
            None => {
                s.persistent_faults.remove(&op);
            }
        }
    }

    /// Configures a mid-stream fault for subsequent [`CiProvider::download_artifact`] streams.
    pub fn set_stream_fault(&self, fault: Option<(usize, Fault)>) {
        self.inner.lock().stream_fault = fault;
    }

    /// Registers a repository in the simulator.
    pub fn add_repo(&self, repo: &str) -> Result<(), Refusal> {
        check_repo(repo)?;
        let mut s = self.inner.lock();
        if !s.repos.contains_key(repo) && s.repos.len() >= SIM_REPOS {
            return Err(Refusal::Full { what: "repositories", limit: SIM_REPOS });
        }
        s.repos.entry(repo.to_owned()).or_insert_with(|| SimRepo::new(repo));
        Ok(())
    }

    /// Inserts or replaces a workflow in `repo`.
    pub fn put_workflow(&self, repo: &str, workflow: Workflow) -> Result<(), Refusal> {
        check_repo(repo)?;
        let mut s = self.inner.lock();
        let r = s.repo_mut(repo)?;
        if !r.workflows.contains_key(&workflow.external_id) && r.workflows.len() >= SIM_WORKFLOWS {
            return Err(Refusal::Full { what: "workflows", limit: SIM_WORKFLOWS });
        }
        r.workflows.insert(workflow.external_id.clone(), workflow);
        r.workflows_version = r.workflows_version.saturating_add(1);
        Ok(())
    }

    /// Inserts or replaces a run and its current attempt's jobs in `repo`.
    pub fn put_run(&self, repo: &str, mut run: Run, jobs: Vec<Job>) -> Result<(), Refusal> {
        check_repo(repo)?;
        if jobs.len() > SIM_JOBS {
            return Err(Refusal::Full { what: "jobs", limit: SIM_JOBS });
        }
        let mut s = self.inner.lock();
        let r = s.repo_mut(repo)?;
        if !r.runs.contains_key(&run.external_id) && r.runs.len() >= SIM_RUNS {
            return Err(Refusal::Full { what: "runs", limit: SIM_RUNS });
        }
        if let Ok(parsed_id) = run.external_id.parse::<u64>()
            && parsed_id >= r.next_run_id
        {
            r.next_run_id = parsed_id;
        }
        if run.number >= r.next_run_number {
            r.next_run_number = run.number.saturating_add(1);
        }
        run.attempt = run.attempt.max(1);
        let attempt = run.attempt;
        let mut jobs_by_attempt = BTreeMap::new();
        jobs_by_attempt.insert(attempt, jobs);
        r.runs.insert(
            run.external_id.clone(),
            SimRun { run, jobs_by_attempt, pending: Vec::new(), reviewed_env_ids: VecDeque::new(), stuck_cancelling: false, last_rerun_scope: None },
        );
        r.runs_version = r.runs_version.saturating_add(1);
        r.jobs_version = r.jobs_version.saturating_add(1);
        Ok(())
    }

    /// Updates a run's lifecycle status and conclusion.
    pub fn set_run_status(&self, repo: &str, run_id: &str, status: RunStatus, conclusion: Option<Conclusion>) -> Result<(), Refusal> {
        let mut s = self.inner.lock();
        let now = s.now_secs();
        let r = s.repo_mut(repo)?;
        let sr = r.runs.get_mut(run_id).ok_or_else(|| Refusal::NotFound { what: format!("run {run_id}") })?;
        sr.run.status = status;
        sr.run.conclusion = conclusion;
        sr.run.updated_at = now;
        if status == RunStatus::Running && sr.run.started_at.is_none() {
            sr.run.started_at = Some(now);
        }
        if status.is_terminal() {
            sr.run.finished_at = Some(now);
            sr.stuck_cancelling = false;
        }
        r.runs_version = r.runs_version.saturating_add(1);
        Ok(())
    }

    /// Marks whether a run is stuck in cancelling state (requiring `force = true` to cancel).
    pub fn set_run_cancelling(&self, repo: &str, run_id: &str, stuck: bool) -> Result<(), Refusal> {
        let mut s = self.inner.lock();
        let r = s.repo_mut(repo)?;
        let sr = r.runs.get_mut(run_id).ok_or_else(|| Refusal::NotFound { what: format!("run {run_id}") })?;
        sr.stuck_cancelling = stuck;
        Ok(())
    }

    /// Updates a job's status, conclusion, and steps on its run's current attempt.
    pub fn set_job_status(&self, repo: &str, run_id: &str, job_id: &str, status: RunStatus, conclusion: Option<Conclusion>, steps: Vec<Step>) -> Result<(), Refusal> {
        let mut s = self.inner.lock();
        let now = s.now_secs();
        let r = s.repo_mut(repo)?;
        let sr = r.runs.get_mut(run_id).ok_or_else(|| Refusal::NotFound { what: format!("run {run_id}") })?;
        let jobs = sr.jobs_by_attempt.get_mut(&sr.run.attempt).ok_or_else(|| Refusal::NotFound { what: format!("job {job_id}") })?;
        let job = jobs.iter_mut().find(|j| j.external_id == job_id).ok_or_else(|| Refusal::NotFound { what: format!("job {job_id}") })?;
        job.status = status;
        job.conclusion = conclusion;
        job.steps = steps;
        if status == RunStatus::Running && job.started_at.is_none() {
            job.started_at = Some(now);
        }
        if status.is_terminal() {
            job.finished_at = Some(now);
        }
        r.jobs_version = r.jobs_version.saturating_add(1);
        Ok(())
    }

    /// Sets the raw log text stored for `job_id`.
    pub fn set_job_raw_log(&self, repo: &str, job_id: &str, raw_log: String) -> Result<(), Refusal> {
        if raw_log.len() > LOG_MAX {
            return Err(Refusal::TooLarge { what: "job log", limit: LOG_MAX as u64 });
        }
        let mut s = self.inner.lock();
        let existing_bytes = s.repos.get(repo).and_then(|r| r.job_logs.get(job_id)).map_or(0, String::len);
        let next_total = s.total_log_bytes.saturating_sub(existing_bytes).saturating_add(raw_log.len());
        if next_total > SIM_LOG_BYTES {
            return Err(Refusal::Full { what: "job log bytes", limit: SIM_LOG_BYTES });
        }
        let r = s.repo_mut(repo)?;
        if r.find_job(job_id).is_none() {
            return Err(Refusal::NotFound { what: format!("job {job_id}") });
        }
        if !r.job_logs.contains_key(job_id) && r.job_logs.len() >= SIM_RUNS {
            return Err(Refusal::Full { what: "job logs", limit: SIM_RUNS });
        }
        r.job_logs.insert(job_id.to_owned(), raw_log);
        s.total_log_bytes = next_total;
        Ok(())
    }

    /// Inserts or replaces an artifact and its raw archive bytes in `repo`.
    pub fn put_artifact(&self, repo: &str, mut artifact: Artifact, bytes: Vec<u8>) -> Result<(), Refusal> {
        check_repo(repo)?;
        let mut s = self.inner.lock();
        let existing_bytes = s.repos.get(repo).and_then(|r| r.artifacts.get(&artifact.external_id)).map_or(0, |a| a.bytes.len());
        let next_total = s.total_artifact_bytes.saturating_sub(existing_bytes).saturating_add(bytes.len());
        if next_total > SIM_ARTIFACT_BYTES {
            return Err(Refusal::Full { what: "artifact bytes", limit: SIM_ARTIFACT_BYTES });
        }
        let r = s.repo_mut(repo)?;
        if !r.artifacts.contains_key(&artifact.external_id) && r.artifacts.len() >= SIM_ARTIFACTS {
            return Err(Refusal::Full { what: "artifacts", limit: SIM_ARTIFACTS });
        }
        artifact.size_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        r.artifacts.insert(artifact.external_id.clone(), SimArtifact { meta: artifact, bytes: Arc::from(bytes), content_type: "application/zip".to_owned() });
        r.artifacts_version = r.artifacts_version.saturating_add(1);
        s.total_artifact_bytes = next_total;
        Ok(())
    }

    /// Inserts or replaces a cache entry in `repo`.
    pub fn put_cache(&self, repo: &str, entry: CacheEntry) -> Result<(), Refusal> {
        check_repo(repo)?;
        let mut s = self.inner.lock();
        let r = s.repo_mut(repo)?;
        if !r.caches.contains_key(&entry.external_id) && r.caches.len() >= SIM_CACHES {
            return Err(Refusal::Full { what: "caches", limit: SIM_CACHES });
        }
        r.caches.insert(entry.external_id.clone(), entry);
        r.caches_version = r.caches_version.saturating_add(1);
        Ok(())
    }

    /// Inserts or replaces a normalized environment in `repo`.
    pub fn put_environment(&self, repo: &str, env: Environment) -> Result<(), Refusal> {
        check_repo(repo)?;
        check_env_name(&env.name)?;
        let mut s = self.inner.lock();
        let r = s.repo_mut(repo)?;
        if !r.environments.contains_key(&env.name) && r.environments.len() >= SIM_ENVIRONMENTS {
            return Err(Refusal::Full { what: "environments", limit: SIM_ENVIRONMENTS });
        }
        let name = env.name.clone();
        r.environments.insert(name.clone(), env);
        r.env_scopes.entry(name.clone()).or_insert_with(|| SimScopeStore {
            public_key: Some(default_public_key(repo, &ConfigScope::Environment { name })),
            secrets: BTreeMap::new(),
            variables: BTreeMap::new(),
            secrets_version: 1,
            variables_version: 1,
        });
        r.environments_version = r.environments_version.saturating_add(1);
        Ok(())
    }

    /// Adds a pending deployment gate to `run_id`.
    pub fn put_pending_deployment(&self, repo: &str, run_id: &str, pending: PendingDeployment) -> Result<(), Refusal> {
        let mut s = self.inner.lock();
        let r = s.repo_mut(repo)?;
        let sr = r.runs.get_mut(run_id).ok_or_else(|| Refusal::NotFound { what: format!("run {run_id}") })?;
        let exists = sr.pending.iter().any(|p| p.environment_id == pending.environment_id);
        if !exists && sr.pending.len() >= SIM_ENVIRONMENTS {
            return Err(Refusal::Full { what: "pending deployments", limit: SIM_ENVIRONMENTS });
        }
        sr.reviewed_env_ids.retain(|id| id != &pending.environment_id);
        sr.pending.retain(|p| p.environment_id != pending.environment_id);
        sr.pending.push(pending);
        Ok(())
    }

    /// Returns recorded `repository_dispatch` events for `repo`.
    pub fn dispatches(&self, repo: &str) -> Result<Vec<RepositoryDispatch>, Refusal> {
        let s = self.inner.lock();
        Ok(s.repo(repo)?.dispatches.clone())
    }

    /// Rotates the active secret-sealing public key for `(repo, scope)`.
    pub fn rotate_public_key(&self, repo: &str, scope: ConfigScope, key_id: String, key_b64: String) -> Result<(), Refusal> {
        let mut s = self.inner.lock();
        let r = s.repo_mut(repo)?;
        let store = r.scope_store_mut(repo, &scope)?;
        store.public_key = Some(SecretsPublicKey { key_id, key_b64 });
        Ok(())
    }

    /// Inspects the stored `(key_id, encrypted_value_b64)` for a secret in test assertions.
    pub fn stored_sealed_secret(&self, repo: &str, scope: &ConfigScope, name: &str) -> Option<(String, String)> {
        let s = self.inner.lock();
        let r = s.repos.get(repo)?;
        let store = r.scope_store(scope).ok()?;
        let rec = store.secrets.get(&name.to_ascii_uppercase())?;
        Some((rec.key_id.clone(), rec.encrypted_value_b64.clone()))
    }
}

fn ready<'a, T: Send + 'a>(v: T) -> BoxFuture<'a, T> {
    Box::pin(async move { v })
}

impl CiProvider for SimCiProvider {
    fn list_workflows<'a>(&'a self, repo: &'a str, page: PageQuery, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<Page<Workflow>>, Refusal>> {
        let out = (|| {
            check_repo(repo)?;
            let mut s = self.inner.lock();
            if let Some(fault) = s.take_fault(FaultOp::ListWorkflows) {
                if fault == Fault::NotModified {
                    s.not_modified = s.not_modified.saturating_add(1);
                    return Ok(Conditional::NotModified);
                }
                return Err(fault.into_refusal());
            }
            s.check_scope("actions:read")?;
            let _ = check_page(&page)?;
            let _ = parse_cursor(page.cursor.as_deref())?;
            let version = s.repo(repo)?.workflows_version;
            let disc = format!("{:?}:{:?}", page.cursor, page.limit);
            let etag = make_etag("workflows", repo, version, &disc);
            if etag_matches(&if_none_match, &etag) {
                s.not_modified = s.not_modified.saturating_add(1);
                return Ok(Conditional::NotModified);
            }
            s.charge()?;
            let all: Vec<Workflow> = s.repo(repo)?.workflows.values().cloned().collect();
            let paged = paginate(&all, &page)?;
            Ok(Conditional::Fresh { etag, value: paged })
        })();
        ready(out)
    }

    fn set_workflow_enabled<'a>(&'a self, repo: &'a str, workflow: &'a str, enabled: bool) -> BoxFuture<'a, Result<(), Refusal>> {
        let out = (|| {
            check_repo(repo)?;
            if workflow.trim().is_empty() || workflow.len() > NAME_MAX {
                return Err(Refusal::Invalid { what: "workflow", why: format!("must be 1 to {NAME_MAX} non-blank bytes") });
            }
            let mut s = self.inner.lock();
            if let Some(fault) = s.take_fault(FaultOp::SetWorkflowEnabled) {
                return Err(fault.into_refusal());
            }
            s.check_scope("actions:write")?;
            s.charge()?;
            let now = s.now_secs();
            let r = s.repo_mut(repo)?;
            let id = r.find_workflow_id(workflow).ok_or_else(|| Refusal::NotFound { what: format!("workflow {workflow}") })?;
            let wf = r.workflows.get_mut(&id).ok_or_else(|| Refusal::NotFound { what: format!("workflow {workflow}") })?;
            if wf.state == WorkflowState::Deleted {
                return Err(Refusal::Conflict { why: format!("workflow {} is deleted", wf.path) });
            }
            let target = if enabled { WorkflowState::Active } else { WorkflowState::DisabledManually };
            if wf.state != target {
                wf.state = target;
                wf.updated_at = now;
                r.workflows_version = r.workflows_version.saturating_add(1);
            }
            Ok(())
        })();
        ready(out)
    }

    fn workflow_dispatch<'a>(&'a self, repo: &'a str, dispatch: WorkflowDispatch) -> BoxFuture<'a, Result<DispatchedRun, Refusal>> {
        let out = (|| {
            check_repo(repo)?;
            if dispatch.workflow.trim().is_empty() || dispatch.workflow.len() > NAME_MAX {
                return Err(Refusal::Invalid { what: "workflow", why: format!("must be 1 to {NAME_MAX} non-blank bytes") });
            }
            if dispatch.git_ref.trim().is_empty() || dispatch.git_ref.len() > NAME_MAX {
                return Err(Refusal::Invalid { what: "git_ref", why: format!("must be 1 to {NAME_MAX} non-blank bytes") });
            }
            for (k, v) in &dispatch.inputs {
                if k.trim().is_empty() || k.len() > NAME_MAX {
                    return Err(Refusal::Invalid { what: "dispatch input key", why: format!("must be 1 to {NAME_MAX} non-blank bytes") });
                }
                if v.len() > VALUE_MAX {
                    return Err(Refusal::TooLarge { what: "dispatch input value", limit: VALUE_MAX as u64 });
                }
            }
            let mut s = self.inner.lock();
            if let Some(fault) = s.take_fault(FaultOp::WorkflowDispatch) {
                return Err(fault.into_refusal());
            }
            s.check_scope("actions:write")?;
            s.charge()?;
            let now = s.now_secs();
            let r = s.repo_mut(repo)?;
            let wf_id = r.find_workflow_id(&dispatch.workflow).ok_or_else(|| Refusal::NotFound { what: format!("workflow {}", dispatch.workflow) })?;
            let wf = r.workflows.get(&wf_id).cloned().ok_or_else(|| Refusal::NotFound { what: format!("workflow {}", dispatch.workflow) })?;
            if wf.state != WorkflowState::Active {
                return Err(Refusal::Conflict { why: format!("workflow {} is disabled ({:?})", wf.path, wf.state) });
            }
            if r.runs.len() >= SIM_RUNS {
                return Err(Refusal::Full { what: "runs", limit: SIM_RUNS });
            }
            let mut candidate = r.next_run_id;
            let mut allocated = None;
            for _ in 0..=SIM_RUNS {
                candidate = candidate.wrapping_add(1);
                if candidate == 0 {
                    candidate = 1;
                }
                let key = candidate.to_string();
                if !r.runs.contains_key(&key) {
                    r.next_run_id = candidate;
                    allocated = Some(key);
                    break;
                }
            }
            let external_id = allocated.ok_or(Refusal::Full { what: "runs", limit: SIM_RUNS })?;
            let number = r.next_run_number;
            r.next_run_number = r.next_run_number.saturating_add(1);
            let branch = dispatch.git_ref.strip_prefix("refs/heads/").unwrap_or(&dispatch.git_ref).to_owned();
            let sha_full = crate::sha256_hex(format!("{repo}\0{}\0{branch}\0{external_id}", wf.path).as_bytes());
            let sha = sha_full.get(..40).unwrap_or(&sha_full).to_owned();
            let url = format!("https://api.github.com/repos/{repo}/actions/runs/{external_id}");
            let html_url = format!("https://github.com/{repo}/actions/runs/{external_id}");
            let run = Run {
                external_id: external_id.clone(),
                number,
                attempt: 1,
                workflow_id: wf.external_id,
                workflow_name: wf.name.clone(),
                workflow_path: wf.path,
                display_title: Some(format!("{} (manual)", wf.name)),
                event: "workflow_dispatch".to_owned(),
                branch,
                sha,
                actor: "kiln".to_owned(),
                status: RunStatus::Queued,
                conclusion: None,
                html_url: html_url.clone(),
                created_at: now,
                started_at: None,
                finished_at: None,
                updated_at: now,
                debug_logging: false,
            };
            let mut jobs_by_attempt = BTreeMap::new();
            jobs_by_attempt.insert(1, Vec::new());
            r.runs.insert(
                external_id.clone(),
                SimRun { run, jobs_by_attempt, pending: Vec::new(), reviewed_env_ids: VecDeque::new(), stuck_cancelling: false, last_rerun_scope: None },
            );
            r.runs_version = r.runs_version.saturating_add(1);
            Ok(DispatchedRun { external_id, url, html_url })
        })();
        ready(out)
    }

    fn repository_dispatch<'a>(&'a self, repo: &'a str, dispatch: RepositoryDispatch) -> BoxFuture<'a, Result<(), Refusal>> {
        let out = (|| {
            check_repo(repo)?;
            if dispatch.event_type.trim().is_empty() || dispatch.event_type.len() > NAME_MAX {
                return Err(Refusal::Invalid { what: "event_type", why: format!("must be 1 to {NAME_MAX} non-blank bytes") });
            }
            if !matches!(dispatch.client_payload, Value::Null | Value::Object(_)) {
                return Err(Refusal::Invalid { what: "client_payload", why: "must be a JSON object or null".into() });
            }
            let encoded = serde_json::to_vec(&dispatch.client_payload).map_err(|e| Refusal::Invalid { what: "client_payload", why: e.to_string() })?;
            if encoded.len() > VALUE_MAX {
                return Err(Refusal::TooLarge { what: "client_payload", limit: VALUE_MAX as u64 });
            }
            let mut s = self.inner.lock();
            if let Some(fault) = s.take_fault(FaultOp::RepositoryDispatch) {
                return Err(fault.into_refusal());
            }
            s.check_scope("actions:write")?;
            s.charge()?;
            let r = s.repo_mut(repo)?;
            if r.dispatches.len() >= SIM_DISPATCHES {
                return Err(Refusal::Full { what: "repository dispatches", limit: SIM_DISPATCHES });
            }
            r.dispatches.push(dispatch);
            Ok(())
        })();
        ready(out)
    }

    fn list_runs<'a>(&'a self, repo: &'a str, filter: RunFilter, page: PageQuery, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<Page<Run>>, Refusal>> {
        let out = (|| {
            check_repo(repo)?;
            let mut s = self.inner.lock();
            if let Some(fault) = s.take_fault(FaultOp::ListRuns) {
                if fault == Fault::NotModified {
                    s.not_modified = s.not_modified.saturating_add(1);
                    return Ok(Conditional::NotModified);
                }
                return Err(fault.into_refusal());
            }
            s.check_scope("actions:read")?;
            let _ = check_page(&page)?;
            let _ = parse_cursor(page.cursor.as_deref())?;
            let version = s.repo(repo)?.runs_version;
            let disc = format!("{:?}:{:?}:{:?}:{:?}:{:?}:{:?}:{:?}", filter.workflow, filter.branch, filter.event, filter.status, filter.actor, page.cursor, page.limit);
            let etag = make_etag("runs", repo, version, &disc);
            if etag_matches(&if_none_match, &etag) {
                s.not_modified = s.not_modified.saturating_add(1);
                return Ok(Conditional::NotModified);
            }
            s.charge()?;
            let r = s.repo(repo)?;
            let mut matched: Vec<Run> = r
                .runs
                .values()
                .map(|sr| &sr.run)
                .filter(|run| {
                    filter.workflow.as_deref().is_none_or(|wf| {
                        run.workflow_id == wf || run.workflow_path == wf || (!wf.contains('/') && run.workflow_path.rsplit('/').next() == Some(wf))
                    }) && filter.branch.as_deref().is_none_or(|b| run.branch == b)
                        && filter.event.as_deref().is_none_or(|e| run.event == e)
                        && filter.status.is_none_or(|st| run.status == st)
                        && filter.actor.as_deref().is_none_or(|a| run.actor == a)
                })
                .cloned()
                .collect();
            matched.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| b.number.cmp(&a.number)).then_with(|| b.external_id.cmp(&a.external_id)));
            let paged = paginate(&matched, &page)?;
            Ok(Conditional::Fresh { etag, value: paged })
        })();
        ready(out)
    }

    fn get_run<'a>(&'a self, repo: &'a str, run_id: &'a str, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<Run>, Refusal>> {
        let out = (|| {
            check_repo(repo)?;
            let mut s = self.inner.lock();
            if let Some(fault) = s.take_fault(FaultOp::GetRun) {
                if fault == Fault::NotModified {
                    s.not_modified = s.not_modified.saturating_add(1);
                    return Ok(Conditional::NotModified);
                }
                return Err(fault.into_refusal());
            }
            s.check_scope("actions:read")?;
            let (version, run) = {
                let r = s.repo(repo)?;
                let sr = r.runs.get(run_id).ok_or_else(|| Refusal::NotFound { what: format!("run {run_id}") })?;
                (r.runs_version, sr.run.clone())
            };
            let etag = make_etag("run", repo, version, &format!("{run_id}:{}:{:?}:{:?}", run.attempt, run.status, run.conclusion));
            if etag_matches(&if_none_match, &etag) {
                s.not_modified = s.not_modified.saturating_add(1);
                return Ok(Conditional::NotModified);
            }
            s.charge()?;
            Ok(Conditional::Fresh { etag, value: run })
        })();
        ready(out)
    }

    fn list_jobs<'a>(&'a self, repo: &'a str, run_id: &'a str, attempt: Option<u32>, page: PageQuery, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<Page<Job>>, Refusal>> {
        let out = (|| {
            check_repo(repo)?;
            let mut s = self.inner.lock();
            if let Some(fault) = s.take_fault(FaultOp::ListJobs) {
                if fault == Fault::NotModified {
                    s.not_modified = s.not_modified.saturating_add(1);
                    return Ok(Conditional::NotModified);
                }
                return Err(fault.into_refusal());
            }
            s.check_scope("actions:read")?;
            let _ = check_page(&page)?;
            let _ = parse_cursor(page.cursor.as_deref())?;
            let (version, jobs) = {
                let r = s.repo(repo)?;
                let sr = r.runs.get(run_id).ok_or_else(|| Refusal::NotFound { what: format!("run {run_id}") })?;
                let target = attempt.unwrap_or(sr.run.attempt);
                let jobs = sr.jobs_by_attempt.get(&target).ok_or_else(|| Refusal::NotFound { what: format!("run {run_id} attempt {target}") })?.clone();
                (r.jobs_version, jobs)
            };
            let disc = format!("{run_id}:{attempt:?}:{:?}:{:?}", page.cursor, page.limit);
            let etag = make_etag("jobs", repo, version, &disc);
            if etag_matches(&if_none_match, &etag) {
                s.not_modified = s.not_modified.saturating_add(1);
                return Ok(Conditional::NotModified);
            }
            s.charge()?;
            let paged = paginate(&jobs, &page)?;
            Ok(Conditional::Fresh { etag, value: paged })
        })();
        ready(out)
    }

    fn get_job_logs<'a>(&'a self, repo: &'a str, run_id: Option<&'a str>, job_id: &'a str, step: Option<u32>) -> BoxFuture<'a, Result<JobLogs, Refusal>> {
        let out = (|| {
            check_repo(repo)?;
            let mut s = self.inner.lock();
            if let Some(fault) = s.take_fault(FaultOp::GetJobLogs) {
                return Err(fault.into_refusal());
            }
            s.check_scope("actions:read")?;
            s.charge()?;
            let r = s.repo(repo)?;
            let job = match run_id {
                Some(rid) => r.find_job_in_run(rid, job_id)?.clone(),
                None => r.find_job(job_id).ok_or_else(|| Refusal::NotFound { what: format!("job {job_id}") })?.clone(),
            };
            let raw = r.job_logs.get(job_id).map_or("", String::as_str);
            let mut parsed = parse_job_logs(&job, raw);
            if let Some(step_num) = step {
                parsed.steps.retain(|st| st.step_number == step_num);
                if parsed.steps.is_empty() {
                    return Err(Refusal::NotFound { what: format!("job {job_id} step {step_num}") });
                }
            }
            Ok(parsed)
        })();
        ready(out)
    }

    fn cancel_run<'a>(&'a self, repo: &'a str, run_id: &'a str, force: bool) -> BoxFuture<'a, Result<CancelOutcome, Refusal>> {
        let out = (|| {
            check_repo(repo)?;
            let mut s = self.inner.lock();
            if let Some(fault) = s.take_fault(FaultOp::CancelRun) {
                return Err(fault.into_refusal());
            }
            s.check_scope("actions:write")?;
            s.charge()?;
            let now = s.now_secs();
            let r = s.repo_mut(repo)?;
            let sr = r.runs.get_mut(run_id).ok_or_else(|| Refusal::NotFound { what: format!("run {run_id}") })?;
            if sr.run.status.is_terminal() {
                if sr.run.conclusion == Some(Conclusion::Cancelled) {
                    return Ok(CancelOutcome::AlreadyTerminal);
                }
                return Err(Refusal::Conflict { why: format!("run {run_id} already completed with {:?}", sr.run.conclusion) });
            }
            if sr.stuck_cancelling && !force {
                return Err(Refusal::Conflict { why: format!("run {run_id} is stuck cancelling; retry with force=true") });
            }
            sr.run.status = RunStatus::Completed;
            sr.run.conclusion = Some(Conclusion::Cancelled);
            sr.run.finished_at = Some(now);
            sr.run.updated_at = now;
            sr.stuck_cancelling = false;
            sr.pending.clear();
            if let Some(jobs) = sr.jobs_by_attempt.get_mut(&sr.run.attempt) {
                for job in jobs.iter_mut() {
                    if !job.status.is_terminal() {
                        job.status = RunStatus::Completed;
                        job.conclusion = Some(Conclusion::Cancelled);
                        job.finished_at = Some(now);
                    }
                    for st in &mut job.steps {
                        if !st.status.is_terminal() {
                            st.status = RunStatus::Completed;
                            st.conclusion = Some(Conclusion::Cancelled);
                            st.finished_at = Some(now);
                        }
                    }
                }
            }
            r.runs_version = r.runs_version.saturating_add(1);
            r.jobs_version = r.jobs_version.saturating_add(1);
            Ok(CancelOutcome::Accepted)
        })();
        ready(out)
    }

    fn rerun<'a>(&'a self, repo: &'a str, run_id: &'a str, req: RerunRequest) -> BoxFuture<'a, Result<RerunOutcome, Refusal>> {
        let out = (|| {
            check_repo(repo)?;
            if let RerunScope::Job { external_id } = &req.scope
                && (external_id.trim().is_empty() || external_id.len() > NAME_MAX)
            {
                return Err(Refusal::Invalid { what: "job external_id", why: format!("must be 1 to {NAME_MAX} non-blank bytes") });
            }
            let mut s = self.inner.lock();
            if let Some(fault) = s.take_fault(FaultOp::Rerun) {
                return Err(fault.into_refusal());
            }
            s.check_scope("actions:write")?;
            s.charge()?;
            let now = s.now_secs();
            let (next_attempt, removed_log_bytes) = {
                let r = s.repo_mut(repo)?;
                let sr = r.runs.get_mut(run_id).ok_or_else(|| Refusal::NotFound { what: format!("run {run_id}") })?;
                if !sr.run.status.is_terminal() {
                    if sr.run.attempt > 1 && sr.last_rerun_scope.as_ref() == Some(&req.scope) {
                        return Ok(RerunOutcome { run_id: run_id.to_owned(), attempt: sr.run.attempt, already_in_progress: true });
                    }
                    return Err(Refusal::Conflict { why: format!("run {run_id} is currently {:?}", sr.run.status) });
                }
                let prev_attempt = sr.run.attempt;
                let next_attempt = prev_attempt.checked_add(1).ok_or_else(|| Refusal::Full { what: "run attempts", limit: usize::try_from(u32::MAX).unwrap_or(usize::MAX) })?;
                let prev_jobs = sr.jobs_by_attempt.get(&prev_attempt).cloned().unwrap_or_default();
                let mut next_jobs = prev_jobs;
                let mut reset_ids = Vec::new();
                match &req.scope {
                    RerunScope::All => {
                        for job in &mut next_jobs {
                            reset_job(job, next_attempt);
                            reset_ids.push(job.external_id.clone());
                        }
                    }
                    RerunScope::Failed => {
                        let mut any = false;
                        for job in &mut next_jobs {
                            job.run_attempt = next_attempt;
                            if !matches!(job.conclusion, Some(Conclusion::Success | Conclusion::Skipped)) {
                                reset_job(job, next_attempt);
                                reset_ids.push(job.external_id.clone());
                                any = true;
                            }
                        }
                        if !any {
                            return Err(Refusal::Conflict { why: format!("run {run_id} has no failed jobs to rerun") });
                        }
                    }
                    RerunScope::Job { external_id } => {
                        let mut found = false;
                        for job in &mut next_jobs {
                            job.run_attempt = next_attempt;
                            if job.external_id == *external_id {
                                reset_job(job, next_attempt);
                                reset_ids.push(job.external_id.clone());
                                found = true;
                            }
                        }
                        if !found {
                            return Err(Refusal::NotFound { what: format!("job {external_id} in run {run_id}") });
                        }
                    }
                }
                sr.run.attempt = next_attempt;
                sr.run.status = RunStatus::Queued;
                sr.run.conclusion = None;
                sr.run.started_at = None;
                sr.run.finished_at = None;
                sr.run.updated_at = now;
                sr.run.debug_logging = req.enable_debug_logging;
                sr.last_rerun_scope = Some(req.scope);
                sr.reviewed_env_ids.clear();
                // Keep historical attempts strictly bounded (both entry count for 0-job runs and total jobs).
                while sr.jobs_by_attempt.len() >= SIM_JOBS
                    || sr.jobs_by_attempt.values().fold(0usize, |acc, v| acc.saturating_add(v.len())).saturating_add(next_jobs.len()) > SIM_JOBS
                {
                    if sr.jobs_by_attempt.pop_first().is_none() {
                        break;
                    }
                }
                sr.jobs_by_attempt.insert(next_attempt, next_jobs);
                let mut reclaimed = 0usize;
                for jid in reset_ids {
                    if let Some(old) = r.job_logs.remove(&jid) {
                        reclaimed = reclaimed.saturating_add(old.len());
                    }
                }
                r.runs_version = r.runs_version.saturating_add(1);
                r.jobs_version = r.jobs_version.saturating_add(1);
                (next_attempt, reclaimed)
            };
            s.total_log_bytes = s.total_log_bytes.saturating_sub(removed_log_bytes);
            Ok(RerunOutcome { run_id: run_id.to_owned(), attempt: next_attempt, already_in_progress: false })
        })();
        ready(out)
    }

    fn list_artifacts<'a>(&'a self, repo: &'a str, run_id: &'a str, page: PageQuery, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<Page<Artifact>>, Refusal>> {
        let out = (|| {
            check_repo(repo)?;
            let mut s = self.inner.lock();
            if let Some(fault) = s.take_fault(FaultOp::ListArtifacts) {
                if fault == Fault::NotModified {
                    s.not_modified = s.not_modified.saturating_add(1);
                    return Ok(Conditional::NotModified);
                }
                return Err(fault.into_refusal());
            }
            s.check_scope("actions:read")?;
            let _ = check_page(&page)?;
            let _ = parse_cursor(page.cursor.as_deref())?;
            let version = {
                let r = s.repo(repo)?;
                if !r.runs.contains_key(run_id) {
                    return Err(Refusal::NotFound { what: format!("run {run_id}") });
                }
                r.artifacts_version
            };
            let disc = format!("{run_id}:{:?}:{:?}", page.cursor, page.limit);
            let etag = make_etag("artifacts", repo, version, &disc);
            if etag_matches(&if_none_match, &etag) {
                s.not_modified = s.not_modified.saturating_add(1);
                return Ok(Conditional::NotModified);
            }
            s.charge()?;
            // GitHub REST API 2026-03-10 omits expired artifacts from listings.
            let items: Vec<Artifact> = s.repo(repo)?.artifacts.values().filter(|a| a.meta.run_id == run_id && !a.meta.expired).map(|a| a.meta.clone()).collect();
            let paged = paginate(&items, &page)?;
            Ok(Conditional::Fresh { etag, value: paged })
        })();
        ready(out)
    }

    fn download_artifact<'a>(&'a self, repo: &'a str, artifact_id: &'a str) -> BoxFuture<'a, Result<Box<dyn ArtifactStream>, Refusal>> {
        let out: Result<Box<dyn ArtifactStream>, Refusal> = (|| {
            check_repo(repo)?;
            let mut s = self.inner.lock();
            if let Some(fault) = s.take_fault(FaultOp::DownloadArtifact) {
                return Err(fault.into_refusal());
            }
            s.check_scope("actions:read")?;
            s.charge()?;
            let fault = s.stream_fault.clone();
            let r = s.repo(repo)?;
            let art = r.artifacts.get(artifact_id).filter(|a| !a.meta.expired).ok_or_else(|| Refusal::NotFound { what: format!("artifact {artifact_id}") })?;
            let stream: Box<dyn ArtifactStream> = Box::new(SimArtifactStream { bytes: Arc::clone(&art.bytes), pos: 0, content_type: art.content_type.clone(), fault, chunks_emitted: 0 });
            Ok(stream)
        })();
        ready(out)
    }

    fn delete_artifact<'a>(&'a self, repo: &'a str, artifact_id: &'a str) -> BoxFuture<'a, Result<(), Refusal>> {
        let out = (|| {
            check_repo(repo)?;
            let mut s = self.inner.lock();
            if let Some(fault) = s.take_fault(FaultOp::DeleteArtifact) {
                return Err(fault.into_refusal());
            }
            s.check_scope("actions:write")?;
            s.charge()?;
            let removed_bytes = {
                let r = s.repo_mut(repo)?;
                let removed = r.artifacts.remove(artifact_id).ok_or_else(|| Refusal::NotFound { what: format!("artifact {artifact_id}") })?;
                r.artifacts_version = r.artifacts_version.saturating_add(1);
                removed.bytes.len()
            };
            s.total_artifact_bytes = s.total_artifact_bytes.saturating_sub(removed_bytes);
            Ok(())
        })();
        ready(out)
    }

    fn list_caches<'a>(&'a self, repo: &'a str, filter: CacheFilter, page: PageQuery, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<Page<CacheEntry>>, Refusal>> {
        let out = (|| {
            check_repo(repo)?;
            let mut s = self.inner.lock();
            if let Some(fault) = s.take_fault(FaultOp::ListCaches) {
                if fault == Fault::NotModified {
                    s.not_modified = s.not_modified.saturating_add(1);
                    return Ok(Conditional::NotModified);
                }
                return Err(fault.into_refusal());
            }
            s.check_scope("actions:read")?;
            let _ = check_page(&page)?;
            let _ = parse_cursor(page.cursor.as_deref())?;
            let version = s.repo(repo)?.caches_version;
            let disc = format!("{:?}:{:?}:{:?}:{:?}", filter.key, filter.git_ref, page.cursor, page.limit);
            let etag = make_etag("caches", repo, version, &disc);
            if etag_matches(&if_none_match, &etag) {
                s.not_modified = s.not_modified.saturating_add(1);
                return Ok(Conditional::NotModified);
            }
            s.charge()?;
            let items: Vec<CacheEntry> = s
                .repo(repo)?
                .caches
                .values()
                .filter(|c| filter.key.as_deref().is_none_or(|k| c.key.starts_with(k)) && filter.git_ref.as_deref().is_none_or(|g| c.git_ref == g))
                .cloned()
                .collect();
            let paged = paginate(&items, &page)?;
            Ok(Conditional::Fresh { etag, value: paged })
        })();
        ready(out)
    }

    fn cache_usage<'a>(&'a self, repo: &'a str, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<CacheUsage>, Refusal>> {
        let out = (|| {
            check_repo(repo)?;
            let mut s = self.inner.lock();
            if let Some(fault) = s.take_fault(FaultOp::CacheUsage) {
                if fault == Fault::NotModified {
                    s.not_modified = s.not_modified.saturating_add(1);
                    return Ok(Conditional::NotModified);
                }
                return Err(fault.into_refusal());
            }
            s.check_scope("actions:read")?;
            let version = s.repo(repo)?.caches_version;
            let etag = make_etag("cache_usage", repo, version, "");
            if etag_matches(&if_none_match, &etag) {
                s.not_modified = s.not_modified.saturating_add(1);
                return Ok(Conditional::NotModified);
            }
            s.charge()?;
            let r = s.repo(repo)?;
            let active_caches_count = u64::try_from(r.caches.len()).unwrap_or(u64::MAX);
            let active_caches_size_bytes = r.caches.values().fold(0u64, |acc, c| acc.saturating_add(c.size_bytes));
            Ok(Conditional::Fresh { etag, value: CacheUsage { active_caches_count, active_caches_size_bytes } })
        })();
        ready(out)
    }

    fn delete_cache<'a>(&'a self, repo: &'a str, cache_id: &'a str) -> BoxFuture<'a, Result<(), Refusal>> {
        let out = (|| {
            check_repo(repo)?;
            let mut s = self.inner.lock();
            if let Some(fault) = s.take_fault(FaultOp::DeleteCache) {
                return Err(fault.into_refusal());
            }
            s.check_scope("actions:write")?;
            s.charge()?;
            let r = s.repo_mut(repo)?;
            r.caches.remove(cache_id).ok_or_else(|| Refusal::NotFound { what: format!("cache {cache_id}") })?;
            r.caches_version = r.caches_version.saturating_add(1);
            Ok(())
        })();
        ready(out)
    }

    fn list_pending_deployments<'a>(&'a self, repo: &'a str, run_id: &'a str, actor: Option<&'a str>) -> BoxFuture<'a, Result<Vec<PendingDeployment>, Refusal>> {
        let out = (|| {
            check_repo(repo)?;
            if let Some(a) = actor
                && (a.trim().is_empty() || a.len() > NAME_MAX)
            {
                return Err(Refusal::Invalid { what: "actor", why: format!("must be 1 to {NAME_MAX} non-blank bytes") });
            }
            let mut s = self.inner.lock();
            if let Some(fault) = s.take_fault(FaultOp::ListPendingDeployments) {
                return Err(fault.into_refusal());
            }
            s.check_scope("actions:read")?;
            s.charge()?;
            let r = s.repo(repo)?;
            let sr = r.runs.get(run_id).ok_or_else(|| Refusal::NotFound { what: format!("run {run_id}") })?;
            let out = sr
                .pending
                .iter()
                .map(|p| {
                    let mut gate = p.clone();
                    if let Some(who) = actor {
                        gate.current_user_can_approve = gate_can_approve(&gate, Some(who));
                    }
                    gate
                })
                .collect();
            Ok(out)
        })();
        ready(out)
    }

    fn review_pending_deployment<'a>(&'a self, repo: &'a str, run_id: &'a str, review: DeploymentReview) -> BoxFuture<'a, Result<Vec<ReviewedDeployment>, Refusal>> {
        let out = (|| {
            check_repo(repo)?;
            if review.environment_ids.is_empty() {
                return Err(Refusal::Invalid { what: "environment_ids", why: "must name at least one environment id".into() });
            }
            let mut seen_ids = BTreeSet::new();
            for env_id in &review.environment_ids {
                if env_id.trim().is_empty() || !seen_ids.insert(env_id.as_str()) {
                    return Err(Refusal::Invalid { what: "environment_ids", why: format!("invalid or duplicate environment id {env_id:?}") });
                }
            }
            if review.comment.len() > VALUE_MAX {
                return Err(Refusal::TooLarge { what: "review comment", limit: VALUE_MAX as u64 });
            }
            if let Some(a) = review.actor.as_deref()
                && (a.trim().is_empty() || a.len() > NAME_MAX)
            {
                return Err(Refusal::Invalid { what: "actor", why: format!("must be 1 to {NAME_MAX} non-blank bytes") });
            }
            let mut s = self.inner.lock();
            if let Some(fault) = s.take_fault(FaultOp::ReviewPendingDeployment) {
                return Err(fault.into_refusal());
            }
            s.check_scope("deployments:write")?;
            s.charge()?;
            let now = s.now_secs();
            let r = s.repo_mut(repo)?;
            let sr = r.runs.get_mut(run_id).ok_or_else(|| Refusal::NotFound { what: format!("run {run_id}") })?;
            if sr.run.status.is_terminal() {
                return Err(Refusal::Conflict { why: format!("run {run_id} is already completed ({:?})", sr.run.conclusion) });
            }
            let mut targets = Vec::new();
            for env_id in &review.environment_ids {
                if sr.reviewed_env_ids.iter().any(|id| id == env_id) {
                    return Err(Refusal::Conflict { why: format!("environment {env_id} was already reviewed for run {run_id}") });
                }
                let gate = sr.pending.iter().find(|p| p.environment_id == *env_id).ok_or_else(|| Refusal::NotFound { what: format!("pending deployment for environment {env_id}") })?;
                if !gate_can_approve(gate, review.actor.as_deref()) {
                    return Err(Refusal::PermissionDenied { scope: "deployments:write".into() });
                }
                targets.push((gate.environment_id.clone(), gate.environment_name.clone()));
            }
            let mut reviewed = Vec::new();
            for (env_id, env_name) in targets {
                sr.pending.retain(|p| p.environment_id != env_id);
                if !sr.reviewed_env_ids.iter().any(|id| id == &env_id) {
                    while sr.reviewed_env_ids.len() >= SIM_ENVIRONMENTS {
                        sr.reviewed_env_ids.pop_front();
                    }
                    sr.reviewed_env_ids.push_back(env_id.clone());
                }
                reviewed.push(ReviewedDeployment { environment_id: env_id, environment_name: env_name, decision: review.decision });
            }
            if review.decision == DeploymentDecision::Rejected {
                sr.pending.clear();
                sr.run.status = RunStatus::Completed;
                sr.run.conclusion = Some(Conclusion::Failure);
                sr.run.finished_at = Some(now);
            } else if sr.pending.is_empty() && sr.run.status == RunStatus::Waiting {
                sr.run.status = RunStatus::Running;
                if sr.run.started_at.is_none() {
                    sr.run.started_at = Some(now);
                }
            }
            sr.run.updated_at = now;
            r.runs_version = r.runs_version.saturating_add(1);
            Ok(reviewed)
        })();
        ready(out)
    }

    fn list_environments<'a>(&'a self, repo: &'a str, page: PageQuery, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<Page<Environment>>, Refusal>> {
        let out = (|| {
            check_repo(repo)?;
            let mut s = self.inner.lock();
            if let Some(fault) = s.take_fault(FaultOp::ListEnvironments) {
                if fault == Fault::NotModified {
                    s.not_modified = s.not_modified.saturating_add(1);
                    return Ok(Conditional::NotModified);
                }
                return Err(fault.into_refusal());
            }
            s.check_scope("environments:read")?;
            let _ = check_page(&page)?;
            let _ = parse_cursor(page.cursor.as_deref())?;
            let version = s.repo(repo)?.environments_version;
            let disc = format!("{:?}:{:?}", page.cursor, page.limit);
            let etag = make_etag("environments", repo, version, &disc);
            if etag_matches(&if_none_match, &etag) {
                s.not_modified = s.not_modified.saturating_add(1);
                return Ok(Conditional::NotModified);
            }
            s.charge()?;
            let all: Vec<Environment> = s.repo(repo)?.environments.values().cloned().collect();
            let paged = paginate(&all, &page)?;
            Ok(Conditional::Fresh { etag, value: paged })
        })();
        ready(out)
    }

    fn get_environment<'a>(&'a self, repo: &'a str, name: &'a str, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<Environment>, Refusal>> {
        let out = (|| {
            check_repo(repo)?;
            check_env_name(name)?;
            let mut s = self.inner.lock();
            if let Some(fault) = s.take_fault(FaultOp::GetEnvironment) {
                if fault == Fault::NotModified {
                    s.not_modified = s.not_modified.saturating_add(1);
                    return Ok(Conditional::NotModified);
                }
                return Err(fault.into_refusal());
            }
            s.check_scope("environments:read")?;
            let (version, env) = {
                let r = s.repo(repo)?;
                let env = r.environments.get(name).ok_or_else(|| Refusal::NotFound { what: format!("environment {name}") })?.clone();
                (r.environments_version, env)
            };
            let etag = make_etag("environment", repo, version, name);
            if etag_matches(&if_none_match, &etag) {
                s.not_modified = s.not_modified.saturating_add(1);
                return Ok(Conditional::NotModified);
            }
            s.charge()?;
            Ok(Conditional::Fresh { etag, value: env })
        })();
        ready(out)
    }

    fn get_secrets_public_key<'a>(&'a self, repo: &'a str, scope: ConfigScope) -> BoxFuture<'a, Result<SecretsPublicKey, Refusal>> {
        let out = (|| {
            check_repo(repo)?;
            let mut s = self.inner.lock();
            if let Some(fault) = s.take_fault(FaultOp::GetSecretsPublicKey) {
                return Err(fault.into_refusal());
            }
            s.check_scope("secrets:read")?;
            s.charge()?;
            let r = s.repo(repo)?;
            let store = r.scope_store(&scope)?;
            store.public_key.clone().ok_or_else(|| Refusal::Unavailable("no secrets public key configured".into()))
        })();
        ready(out)
    }

    fn list_secrets<'a>(&'a self, repo: &'a str, scope: ConfigScope, page: PageQuery, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<Page<SecretMeta>>, Refusal>> {
        let out = (|| {
            check_repo(repo)?;
            let mut s = self.inner.lock();
            if let Some(fault) = s.take_fault(FaultOp::ListSecrets) {
                if fault == Fault::NotModified {
                    s.not_modified = s.not_modified.saturating_add(1);
                    return Ok(Conditional::NotModified);
                }
                return Err(fault.into_refusal());
            }
            s.check_scope("secrets:read")?;
            let _ = check_page(&page)?;
            let _ = parse_cursor(page.cursor.as_deref())?;
            let version = s.repo(repo)?.scope_store(&scope)?.secrets_version;
            let disc = format!("{scope:?}:{:?}:{:?}", page.cursor, page.limit);
            let etag = make_etag("secrets", repo, version, &disc);
            if etag_matches(&if_none_match, &etag) {
                s.not_modified = s.not_modified.saturating_add(1);
                return Ok(Conditional::NotModified);
            }
            s.charge()?;
            let all: Vec<SecretMeta> = s.repo(repo)?.scope_store(&scope)?.secrets.values().map(|rec| rec.meta.clone()).collect();
            let paged = paginate(&all, &page)?;
            Ok(Conditional::Fresh { etag, value: paged })
        })();
        ready(out)
    }

    fn upsert_secret<'a>(&'a self, repo: &'a str, scope: ConfigScope, secret: SealedSecret) -> BoxFuture<'a, Result<(), Refusal>> {
        let out = (|| {
            check_repo(repo)?;
            check_sealed_secret(&secret)?;
            let mut s = self.inner.lock();
            if let Some(fault) = s.take_fault(FaultOp::UpsertSecret) {
                return Err(fault.into_refusal());
            }
            s.check_scope("secrets:write")?;
            s.charge()?;
            let now = s.now_secs();
            let r = s.repo_mut(repo)?;
            let store = r.scope_store_mut(repo, &scope)?;
            let expected_key = store.public_key.as_ref().map(|k| k.key_id.as_str()).unwrap_or_default();
            if secret.key_id != expected_key {
                return Err(Refusal::Conflict { why: format!("stale key_id {:?}; current key_id is {expected_key:?}", secret.key_id) });
            }
            let key = secret.name.to_ascii_uppercase();
            if !store.secrets.contains_key(&key) && store.secrets.len() >= SIM_SECRETS {
                return Err(Refusal::Full { what: "secrets", limit: SIM_SECRETS });
            }
            let created_at = store.secrets.get(&key).map_or(now, |existing| existing.meta.created_at);
            store.secrets.insert(
                key.clone(),
                SimSecretRecord {
                    meta: SecretMeta { name: key, created_at, updated_at: now },
                    key_id: secret.key_id,
                    encrypted_value_b64: secret.encrypted_value_b64,
                },
            );
            store.secrets_version = store.secrets_version.saturating_add(1);
            Ok(())
        })();
        ready(out)
    }

    fn delete_secret<'a>(&'a self, repo: &'a str, scope: ConfigScope, name: &'a str) -> BoxFuture<'a, Result<(), Refusal>> {
        let out = (|| {
            check_repo(repo)?;
            check_config_name(name)?;
            let mut s = self.inner.lock();
            if let Some(fault) = s.take_fault(FaultOp::DeleteSecret) {
                return Err(fault.into_refusal());
            }
            s.check_scope("secrets:write")?;
            s.charge()?;
            let r = s.repo_mut(repo)?;
            let store = r.scope_store_mut(repo, &scope)?;
            let key = name.to_ascii_uppercase();
            store.secrets.remove(&key).ok_or_else(|| Refusal::NotFound { what: format!("secret {key}") })?;
            store.secrets_version = store.secrets_version.saturating_add(1);
            Ok(())
        })();
        ready(out)
    }

    fn list_variables<'a>(&'a self, repo: &'a str, scope: ConfigScope, page: PageQuery, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<Page<Variable>>, Refusal>> {
        let out = (|| {
            check_repo(repo)?;
            let mut s = self.inner.lock();
            if let Some(fault) = s.take_fault(FaultOp::ListVariables) {
                if fault == Fault::NotModified {
                    s.not_modified = s.not_modified.saturating_add(1);
                    return Ok(Conditional::NotModified);
                }
                return Err(fault.into_refusal());
            }
            s.check_scope("actions_variables:read")?;
            let _ = check_page(&page)?;
            let _ = parse_cursor(page.cursor.as_deref())?;
            let version = s.repo(repo)?.scope_store(&scope)?.variables_version;
            let disc = format!("{scope:?}:{:?}:{:?}", page.cursor, page.limit);
            let etag = make_etag("variables", repo, version, &disc);
            if etag_matches(&if_none_match, &etag) {
                s.not_modified = s.not_modified.saturating_add(1);
                return Ok(Conditional::NotModified);
            }
            s.charge()?;
            let all: Vec<Variable> = s.repo(repo)?.scope_store(&scope)?.variables.values().cloned().collect();
            let paged = paginate(&all, &page)?;
            Ok(Conditional::Fresh { etag, value: paged })
        })();
        ready(out)
    }

    fn upsert_variable<'a>(&'a self, repo: &'a str, scope: ConfigScope, variable: UpsertVariable) -> BoxFuture<'a, Result<(), Refusal>> {
        let out = (|| {
            check_repo(repo)?;
            check_config_name(&variable.name)?;
            if variable.value.len() > VALUE_MAX {
                return Err(Refusal::TooLarge { what: "variable value", limit: VALUE_MAX as u64 });
            }
            let mut s = self.inner.lock();
            if let Some(fault) = s.take_fault(FaultOp::UpsertVariable) {
                return Err(fault.into_refusal());
            }
            s.check_scope("actions_variables:write")?;
            s.charge()?;
            let now = s.now_secs();
            let r = s.repo_mut(repo)?;
            let store = r.scope_store_mut(repo, &scope)?;
            let key = variable.name.to_ascii_uppercase();
            if !store.variables.contains_key(&key) && store.variables.len() >= SIM_VARIABLES {
                return Err(Refusal::Full { what: "variables", limit: SIM_VARIABLES });
            }
            let created_at = store.variables.get(&key).map_or(now, |existing| existing.created_at);
            store.variables.insert(key.clone(), Variable { name: key, value: variable.value, created_at, updated_at: now });
            store.variables_version = store.variables_version.saturating_add(1);
            Ok(())
        })();
        ready(out)
    }

    fn delete_variable<'a>(&'a self, repo: &'a str, scope: ConfigScope, name: &'a str) -> BoxFuture<'a, Result<(), Refusal>> {
        let out = (|| {
            check_repo(repo)?;
            check_config_name(name)?;
            let mut s = self.inner.lock();
            if let Some(fault) = s.take_fault(FaultOp::DeleteVariable) {
                return Err(fault.into_refusal());
            }
            s.check_scope("actions_variables:write")?;
            s.charge()?;
            let r = s.repo_mut(repo)?;
            let store = r.scope_store_mut(repo, &scope)?;
            let key = name.to_ascii_uppercase();
            store.variables.remove(&key).ok_or_else(|| Refusal::NotFound { what: format!("variable {key}") })?;
            store.variables_version = store.variables_version.saturating_add(1);
            Ok(())
        })();
        ready(out)
    }
}

fn gate_can_approve(gate: &PendingDeployment, actor: Option<&str>) -> bool {
    match actor {
        None => gate.current_user_can_approve,
        Some(who) => {
            if gate.reviewers.is_empty() {
                gate.current_user_can_approve
            } else {
                gate.reviewers.iter().any(|r| r.eq_ignore_ascii_case(who))
            }
        }
    }
}

fn reset_job(job: &mut Job, next_attempt: u32) {
    job.run_attempt = next_attempt;
    job.status = RunStatus::Queued;
    job.conclusion = None;
    job.started_at = None;
    job.finished_at = None;
    for st in &mut job.steps {
        st.status = RunStatus::Queued;
        st.conclusion = None;
        st.started_at = None;
        st.finished_at = None;
    }
}

// ---------------------------------------------------------------------------------- conformance suite

/// What a [`CiProvider`] conformance suite runs against: a fresh provider per case, with
/// repository `repo()`, and its simulator/controller `sim()` used to seed state, advance time,
/// inspect counters, and inject faults.
pub trait CiProviderFixture: Send + Sync {
    fn provider(&self) -> &dyn CiProvider;
    fn repo(&self) -> &str;
    fn sim(&self) -> &SimCiProvider;
}

/// Default fixture running [`cases`] directly against [`SimCiProvider`].
pub struct SimCiProviderFixture {
    sim: SimCiProvider,
}

impl SimCiProviderFixture {
    pub const REPO: &str = "acme/app";

    pub fn new() -> Self {
        let sim = SimCiProvider::new();
        let _ = sim.add_repo(Self::REPO);
        Self { sim }
    }
}

impl Default for SimCiProviderFixture {
    fn default() -> Self {
        Self::new()
    }
}

impl CiProviderFixture for SimCiProviderFixture {
    fn provider(&self) -> &dyn CiProvider {
        &self.sim
    }

    fn repo(&self) -> &str {
        Self::REPO
    }

    fn sim(&self) -> &SimCiProvider {
        &self.sim
    }
}

fn seed_workflow<F: CiProviderFixture>(f: &F, id: &str, name: &str, path: &str, state: WorkflowState) -> Result<(), Failure> {
    let now = f.sim().now_ms().checked_div(1000).and_then(|v| i64::try_from(v).ok()).unwrap_or(0);
    fine(
        "put_workflow",
        f.sim().put_workflow(
            f.repo(),
            Workflow {
                external_id: id.to_owned(),
                name: name.to_owned(),
                path: path.to_owned(),
                state,
                html_url: format!("https://github.com/{}/actions/workflows/{id}", f.repo()),
                created_at: now,
                updated_at: now,
            },
        ),
    )
}

#[allow(clippy::too_many_arguments)]
fn seed_run<F: CiProviderFixture>(f: &F, id: &str, number: u64, wf_id: &str, wf_path: &str, branch: &str, event: &str, status: RunStatus, conclusion: Option<Conclusion>, jobs: Vec<Job>) -> Result<(), Failure> {
    let now = f.sim().now_ms().checked_div(1000).and_then(|v| i64::try_from(v).ok()).unwrap_or(0);
    fine(
        "put_run",
        f.sim().put_run(
            f.repo(),
            Run {
                external_id: id.to_owned(),
                number,
                attempt: 1,
                workflow_id: wf_id.to_owned(),
                workflow_name: "CI".to_owned(),
                workflow_path: wf_path.to_owned(),
                display_title: Some(format!("run #{number}")),
                event: event.to_owned(),
                branch: branch.to_owned(),
                sha: "a".repeat(40),
                actor: "ada".to_owned(),
                status,
                conclusion,
                html_url: format!("https://github.com/{}/actions/runs/{id}", f.repo()),
                created_at: now,
                started_at: (status != RunStatus::Queued).then_some(now),
                finished_at: status.is_terminal().then_some(now),
                updated_at: now,
                debug_logging: false,
            },
            jobs,
        ),
    )
}

fn sample_job(run_id: &str, ext_id: &str, key: &str, status: RunStatus, conclusion: Option<Conclusion>, steps: Vec<Step>) -> Job {
    Job {
        external_id: ext_id.to_owned(),
        job_key: key.to_owned(),
        name: key.to_owned(),
        run_id: run_id.to_owned(),
        run_attempt: 1,
        status,
        conclusion,
        runner_name: Some("runner-1".to_owned()),
        labels: vec!["ubuntu-latest".to_owned()],
        html_url: format!("https://github.com/acme/app/actions/runs/{run_id}/job/{ext_id}"),
        started_at: Some(1_800_000_001),
        finished_at: status.is_terminal().then_some(1_800_000_010),
        steps,
    }
}

fn sample_env(id: &str, name: &str, reviewers: Vec<&str>, wait_timer_minutes: u32, latest_sha: Option<&str>) -> Environment {
    Environment {
        external_id: id.to_owned(),
        name: name.to_owned(),
        url: Some(format!("https://{name}.example.test")),
        protection: EnvironmentProtection {
            reviewers: reviewers.into_iter().map(str::to_owned).collect(),
            prevent_self_review: true,
            wait_timer_minutes,
            branch_policy: BranchPolicy::Custom { branches: vec!["main".to_owned()], tags: vec!["v*".to_owned()] },
        },
        latest_deployment: latest_sha.map(|sha| DeploymentSummary {
            external_id: format!("dep-{id}"),
            sha: sha.to_owned(),
            git_ref: "main".to_owned(),
            creator: "ada".to_owned(),
            state: Some("success".to_owned()),
            url: Some(format!("https://{name}.example.test/deploy")),
            created_at: 1_800_000_000,
        }),
        created_at: 1_800_000_000,
        updated_at: 1_800_000_000,
    }
}

fn c1<F: CiProviderFixture>(f: &F) -> BoxFuture<'_, Result<(), Failure>> {
    Box::pin(async move {
        seed_workflow(f, "wf-1", "CI", ".github/workflows/ci.yml", WorkflowState::Active)?;
        seed_workflow(f, "wf-2", "Release", ".github/workflows/release.yml", WorkflowState::Active)?;
        seed_workflow(f, "wf-3", "Nightly", ".github/workflows/nightly.yml", WorkflowState::DisabledManually)?;
        match refused("limit 0", f.provider().list_workflows(f.repo(), PageQuery::first(0), IfNoneMatch::NONE).await)? {
            Refusal::Invalid { .. } => {}
            other => return Err(format!("limit 0: got {other:?}, want Invalid")),
        }
        let (p1, etag) = fine("page 1", f.provider().list_workflows(f.repo(), PageQuery::first(2), IfNoneMatch::NONE).await)?
            .into_fresh()
            .ok_or("first workflow listing answered NotModified")?;
        same("page 1 len", p1.items.len(), 2)?;
        same("total_count", p1.total_count, Some(3))?;
        let cursor = p1.next_cursor.ok_or("expected next_cursor after first page")?;
        let counted_before = f.sim().counted_requests();
        let cached = fine("conditional reread", f.provider().list_workflows(f.repo(), PageQuery::first(2), IfNoneMatch::etag(&etag)).await)?;
        ensure(cached.is_not_modified(), || format!("expected NotModified, got {cached:?}"))?;
        same("NotModified costs no request", f.sim().counted_requests(), counted_before)?;
        let (p2, _) = fine("page 2", f.provider().list_workflows(f.repo(), PageQuery::after(cursor, 2), IfNoneMatch::NONE).await)?
            .into_fresh()
            .ok_or("second page answered NotModified")?;
        same("page 2 len", p2.items.len(), 1)?;
        same("exhausted cursor", p2.next_cursor, None)?;
        let seen: Vec<&str> = p1.items.iter().chain(&p2.items).map(|w| w.external_id.as_str()).collect();
        let unique: BTreeSet<&str> = seen.iter().copied().collect();
        same("no duplicate workflows across pages", unique.len(), seen.len())?;
        same("full seeded workflow union", unique, BTreeSet::from(["wf-1", "wf-2", "wf-3"]))
    })
}

fn c2<F: CiProviderFixture>(f: &F) -> BoxFuture<'_, Result<(), Failure>> {
    Box::pin(async move {
        seed_workflow(f, "wf-1", "CI", ".github/workflows/ci.yml", WorkflowState::Active)?;
        let (_, etag) = fine("initial list", f.provider().list_workflows(f.repo(), PageQuery::default(), IfNoneMatch::NONE).await)?
            .into_fresh()
            .ok_or("expected fresh workflows")?;
        fine("disable", f.provider().set_workflow_enabled(f.repo(), ".github/workflows/ci.yml", false).await)?;
        fine("disable again", f.provider().set_workflow_enabled(f.repo(), "wf-1", false).await)?;
        let (after_disable, etag2) = fine("list after disable", f.provider().list_workflows(f.repo(), PageQuery::default(), IfNoneMatch::etag(&etag)).await)?
            .into_fresh()
            .ok_or("ETag should invalidate after workflow disable")?;
        ensure(etag2 != etag, || "ETag did not change after disable".into())?;
        same("disabled state", after_disable.items.first().map(|w| w.state), Some(WorkflowState::DisabledManually))?;
        fine("enable", f.provider().set_workflow_enabled(f.repo(), "ci.yml", true).await)?;
        let (after_enable, _) = fine("list after enable", f.provider().list_workflows(f.repo(), PageQuery::default(), IfNoneMatch::etag(&etag2)).await)?
            .into_fresh()
            .ok_or("ETag should invalidate after workflow enable")?;
        same("active state", after_enable.items.first().map(|w| w.state), Some(WorkflowState::Active))?;
        match refused("missing workflow", f.provider().set_workflow_enabled(f.repo(), "nope.yml", false).await)? {
            Refusal::NotFound { .. } => Ok(()),
            other => Err(format!("missing workflow: got {other:?}, want NotFound")),
        }
    })
}

fn c3<F: CiProviderFixture>(f: &F) -> BoxFuture<'_, Result<(), Failure>> {
    Box::pin(async move {
        seed_workflow(f, "wf-1", "CI", ".github/workflows/ci.yml", WorkflowState::Active)?;
        seed_workflow(f, "wf-2", "Off", ".github/workflows/off.yml", WorkflowState::DisabledManually)?;
        let mut inputs = BTreeMap::new();
        inputs.insert("env".to_owned(), "staging".to_owned());
        let dispatched = fine(
            "workflow_dispatch",
            f.provider()
                .workflow_dispatch(f.repo(), WorkflowDispatch { workflow: ".github/workflows/ci.yml".to_owned(), git_ref: "refs/heads/main".to_owned(), inputs })
                .await,
        )?;
        ensure(!dispatched.external_id.is_empty(), || "empty DispatchedRun.external_id".into())?;
        ensure(dispatched.url.contains(&dispatched.external_id), || format!("DispatchedRun.url missing external_id: {}", dispatched.url))?;
        ensure(dispatched.html_url.contains(&dispatched.external_id), || format!("DispatchedRun.html_url missing external_id: {}", dispatched.html_url))?;
        let (run, _) = fine("get dispatched run", f.provider().get_run(f.repo(), &dispatched.external_id, IfNoneMatch::NONE).await)?
            .into_fresh()
            .ok_or("expected fresh dispatched run")?;
        same("dispatched run status", run.status, RunStatus::Queued)?;
        same("dispatched run event", run.event.as_str(), "workflow_dispatch")?;
        same("dispatched run branch", run.branch.as_str(), "main")?;
        match refused(
            "dispatch disabled workflow",
            f.provider()
                .workflow_dispatch(f.repo(), WorkflowDispatch { workflow: "off.yml".to_owned(), git_ref: "main".to_owned(), inputs: BTreeMap::new() })
                .await,
        )? {
            Refusal::Conflict { .. } => Ok(()),
            other => Err(format!("disabled workflow dispatch: got {other:?}, want Conflict")),
        }
    })
}

fn c4<F: CiProviderFixture>(f: &F) -> BoxFuture<'_, Result<(), Failure>> {
    Box::pin(async move {
        let payload = serde_json::json!({ "sha": "abc123", "dry_run": true });
        fine(
            "repository_dispatch",
            f.provider()
                .repository_dispatch(f.repo(), RepositoryDispatch { event_type: "deploy-requested".to_owned(), client_payload: payload.clone() })
                .await,
        )?;
        let recorded = fine("dispatches", f.sim().dispatches(f.repo()))?;
        same("recorded count", recorded.len(), 1)?;
        same("recorded event", recorded.first().map(|d| (d.event_type.as_str(), &d.client_payload)), Some(("deploy-requested", &payload)))?;
        match refused(
            "blank event_type",
            f.provider().repository_dispatch(f.repo(), RepositoryDispatch { event_type: "  ".to_owned(), client_payload: Value::Null }).await,
        )? {
            Refusal::Invalid { .. } => {}
            other => return Err(format!("blank event_type: got {other:?}, want Invalid")),
        }
        let huge = serde_json::json!({ "blob": "x".repeat(VALUE_MAX.saturating_add(16)) });
        match refused(
            "oversized payload",
            f.provider().repository_dispatch(f.repo(), RepositoryDispatch { event_type: "big".to_owned(), client_payload: huge }).await,
        )? {
            Refusal::TooLarge { .. } => Ok(()),
            other => Err(format!("oversized payload: got {other:?}, want TooLarge")),
        }
    })
}

fn c5<F: CiProviderFixture>(f: &F) -> BoxFuture<'_, Result<(), Failure>> {
    Box::pin(async move {
        seed_run(f, "r1", 1, "wf-1", ".github/workflows/ci.yml", "main", "push", RunStatus::Completed, Some(Conclusion::Success), vec![])?;
        f.sim().advance_ms(1000);
        seed_run(f, "r2", 2, "wf-1", ".github/workflows/ci.yml", "main", "push", RunStatus::Running, None, vec![])?;
        f.sim().advance_ms(1000);
        seed_run(f, "r3", 3, "wf-2", ".github/workflows/release.yml", "release", "workflow_dispatch", RunStatus::Queued, None, vec![])?;
        let filter = RunFilter { workflow: Some("ci.yml".to_owned()), branch: Some("main".to_owned()), event: Some("push".to_owned()), status: None, actor: None };
        let (p1, etag) = fine("runs page 1", f.provider().list_runs(f.repo(), filter.clone(), PageQuery::first(1), IfNoneMatch::NONE).await)?
            .into_fresh()
            .ok_or("expected fresh runs")?;
        same("page 1 ids", p1.items.iter().map(|r| r.external_id.as_str()).collect::<Vec<_>>(), vec!["r2"])?;
        let cursor = p1.next_cursor.ok_or("expected next_cursor")?;
        let before = f.sim().counted_requests();
        ensure(
            fine("conditional runs", f.provider().list_runs(f.repo(), filter.clone(), PageQuery::first(1), IfNoneMatch::etag(&etag)).await)?.is_not_modified(),
            || "expected NotModified for unchanged runs".into(),
        )?;
        same("304 costs zero", f.sim().counted_requests(), before)?;
        let (p2, _) = fine("runs page 2", f.provider().list_runs(f.repo(), filter, PageQuery::after(cursor, 1), IfNoneMatch::NONE).await)?
            .into_fresh()
            .ok_or("expected page 2")?;
        same("page 2 ids", p2.items.iter().map(|r| r.external_id.as_str()).collect::<Vec<_>>(), vec!["r1"])?;
        same("cursor exhausted", p2.next_cursor, None)?;
        let by_status = RunFilter { status: Some(RunStatus::Queued), ..RunFilter::default() };
        let (queued, _) = fine("runs by status", f.provider().list_runs(f.repo(), by_status, PageQuery::default(), IfNoneMatch::NONE).await)?
            .into_fresh()
            .ok_or("expected queued runs")?;
        same("queued ids", queued.items.iter().map(|r| r.external_id.as_str()).collect::<Vec<_>>(), vec!["r3"])
    })
}

fn c6<F: CiProviderFixture>(f: &F) -> BoxFuture<'_, Result<(), Failure>> {
    Box::pin(async move {
        seed_run(f, "r1", 1, "wf-1", ".github/workflows/ci.yml", "main", "push", RunStatus::Running, None, vec![])?;
        let (run, etag) = fine("get_run", f.provider().get_run(f.repo(), "r1", IfNoneMatch::NONE).await)?.into_fresh().ok_or("expected fresh run")?;
        same("run id", run.external_id.as_str(), "r1")?;
        same("run status", run.status, RunStatus::Running)?;
        ensure(fine("get_run 304", f.provider().get_run(f.repo(), "r1", IfNoneMatch::etag(&etag)).await)?.is_not_modified(), || "expected NotModified".into())?;
        fine("complete run", f.sim().set_run_status(f.repo(), "r1", RunStatus::Completed, Some(Conclusion::Success)))?;
        let (updated, etag2) = fine("get_run changed", f.provider().get_run(f.repo(), "r1", IfNoneMatch::etag(&etag)).await)?
            .into_fresh()
            .ok_or("expected fresh run after status transition")?;
        ensure(etag2 != etag, || "ETag unchanged after status update".into())?;
        same("updated conclusion", updated.conclusion, Some(Conclusion::Success))?;
        match refused("missing run", f.provider().get_run(f.repo(), "no-such-run", IfNoneMatch::NONE).await)? {
            Refusal::NotFound { .. } => Ok(()),
            other => Err(format!("missing run: got {other:?}, want NotFound")),
        }
    })
}

fn c7<F: CiProviderFixture>(f: &F) -> BoxFuture<'_, Result<(), Failure>> {
    Box::pin(async move {
        let steps_build = vec![
            Step { number: 1, name: "Checkout".to_owned(), status: RunStatus::Completed, conclusion: Some(Conclusion::Success), started_at: Some(10), finished_at: Some(12) },
            Step { number: 2, name: "Build".to_owned(), status: RunStatus::Completed, conclusion: Some(Conclusion::Success), started_at: Some(12), finished_at: Some(25) },
        ];
        let steps_test = vec![Step { number: 1, name: "Test".to_owned(), status: RunStatus::Running, conclusion: None, started_at: Some(26), finished_at: None }];
        let j1 = sample_job("r1", "9001", "build", RunStatus::Completed, Some(Conclusion::Success), steps_build);
        let j2 = sample_job("r1", "9002", "test (linux)", RunStatus::Running, None, steps_test);
        seed_run(f, "r1", 1, "wf-1", ".github/workflows/ci.yml", "main", "push", RunStatus::Running, None, vec![j1, j2])?;
        let (p1, etag) = fine("jobs page 1", f.provider().list_jobs(f.repo(), "r1", None, PageQuery::first(1), IfNoneMatch::NONE).await)?
            .into_fresh()
            .ok_or("expected fresh jobs")?;
        let first = p1.items.first().ok_or("expected job 1")?;
        same("job 1 key and id", (first.job_key.as_str(), first.external_id.as_str()), ("build", "9001"))?;
        same("job 1 steps len", first.steps.len(), 2)?;
        same("job 1 step 2 timestamps", first.steps.get(1).map(|s| (s.started_at, s.finished_at)), Some((Some(12), Some(25))))?;
        ensure(
            fine("jobs 304", f.provider().list_jobs(f.repo(), "r1", None, PageQuery::first(1), IfNoneMatch::etag(&etag)).await)?.is_not_modified(),
            || "expected NotModified for unchanged jobs".into(),
        )?;
        let cursor = p1.next_cursor.ok_or("expected cursor for page 2")?;
        let (p2, _) = fine("jobs page 2", f.provider().list_jobs(f.repo(), "r1", Some(1), PageQuery::after(cursor, 1), IfNoneMatch::NONE).await)?
            .into_fresh()
            .ok_or("expected jobs page 2")?;
        let second = p2.items.first().ok_or("expected job 2")?;
        same("job 2 key and id", (second.job_key.as_str(), second.external_id.as_str()), ("test (linux)", "9002"))?;
        same("job 2 running step", second.steps.first().map(|s| s.status), Some(RunStatus::Running))?;
        same("jobs exhausted", p2.next_cursor, None)
    })
}

fn c8<F: CiProviderFixture>(f: &F) -> BoxFuture<'_, Result<(), Failure>> {
    Box::pin(async move {
        let steps = vec![
            Step { number: 1, name: "Checkout".to_owned(), status: RunStatus::Completed, conclusion: Some(Conclusion::Success), started_at: Some(10), finished_at: Some(12) },
            Step { number: 2, name: "Test".to_owned(), status: RunStatus::Running, conclusion: None, started_at: Some(13), finished_at: None },
        ];
        let job = sample_job("r1", "9001", "test", RunStatus::Running, None, steps);
        seed_run(f, "r1", 1, "wf-1", ".github/workflows/ci.yml", "main", "push", RunStatus::Running, None, vec![job])?;
        let raw = "\u{feff}2026-11-29T12:00:01.000Z ##[group]Checkout\n\
                   2026-11-29T12:00:01.250Z checked out main\n\
                   2026-11-29T12:00:01.500Z ##[endgroup]\n\
                   2026-11-29T12:00:02.000Z ##[group]Run Test\n\
                   2026-11-29T12:00:02.500Z running 12 tests...\n";
        fine("set_job_raw_log", f.sim().set_job_raw_log(f.repo(), "9001", raw.to_owned()))?;
        let all = fine("get_job_logs all", f.provider().get_job_logs(f.repo(), Some("r1"), "9001", None).await)?;
        same("in_progress", all.in_progress, true)?;
        same("step slices count", all.steps.len(), 2)?;
        let s1 = all.steps.first().ok_or("missing step 1")?;
        let s2 = all.steps.get(1).ok_or("missing step 2")?;
        same("step 1 line", s1.lines.first().map(|l| (l.line, l.timestamp.as_deref(), l.text.as_str())), Some((1, Some("2026-11-29T12:00:01.250Z"), "checked out main")))?;
        ensure(s1.lines.first().and_then(|l| l.timestamp_ms).is_some(), || "missing parsed timestamp_ms".into())?;
        same("step 2 live status", s2.status, RunStatus::Running)?;
        same("step 2 line", s2.lines.first().map(|l| l.text.as_str()), Some("running 12 tests..."))?;
        let only2 = fine("get_job_logs step 2", f.provider().get_job_logs(f.repo(), None, "9001", Some(2)).await)?;
        same("filtered steps len", only2.steps.len(), 1)?;
        same("filtered step number", only2.steps.first().map(|s| s.step_number), Some(2))?;
        match refused("wrong run_id", f.provider().get_job_logs(f.repo(), Some("r-other"), "9001", None).await)? {
            Refusal::NotFound { .. } => {}
            other => return Err(format!("wrong run_id: got {other:?}, want NotFound")),
        }
        match refused("missing step", f.provider().get_job_logs(f.repo(), Some("r1"), "9001", Some(99)).await)? {
            Refusal::NotFound { .. } => Ok(()),
            other => Err(format!("missing step: got {other:?}, want NotFound")),
        }
    })
}

fn c9<F: CiProviderFixture>(f: &F) -> BoxFuture<'_, Result<(), Failure>> {
    Box::pin(async move {
        let j1 = sample_job("r1", "9001", "build", RunStatus::Running, None, vec![]);
        seed_run(f, "r1", 1, "wf-1", ".github/workflows/ci.yml", "main", "push", RunStatus::Running, None, vec![j1])?;
        let (a, b) = futures::future::join(f.provider().cancel_run(f.repo(), "r1", false), f.provider().cancel_run(f.repo(), "r1", false)).await;
        let outcomes = [fine("cancel 1", a)?, fine("cancel 2", b)?];
        ensure(outcomes.contains(&CancelOutcome::Accepted) && outcomes.contains(&CancelOutcome::AlreadyTerminal), || format!("expected Accepted + AlreadyTerminal, got {outcomes:?}"))?;
        let (run, _) = fine("get cancelled run", f.provider().get_run(f.repo(), "r1", IfNoneMatch::NONE).await)?.into_fresh().ok_or("expected fresh run")?;
        same("cancelled state", (run.status, run.conclusion), (RunStatus::Completed, Some(Conclusion::Cancelled)))?;

        // Stuck cancelling run requires force=true.
        seed_run(f, "r2", 2, "wf-1", ".github/workflows/ci.yml", "main", "push", RunStatus::Running, None, vec![])?;
        fine("mark stuck", f.sim().set_run_cancelling(f.repo(), "r2", true))?;
        match refused("graceful cancel of stuck run", f.provider().cancel_run(f.repo(), "r2", false).await)? {
            Refusal::Conflict { .. } => {}
            other => return Err(format!("stuck graceful cancel: got {other:?}, want Conflict")),
        }
        same("force cancel stuck run", fine("force cancel", f.provider().cancel_run(f.repo(), "r2", true).await)?, CancelOutcome::Accepted)?;
        let (r2, _) = fine("get force-cancelled run", f.provider().get_run(f.repo(), "r2", IfNoneMatch::NONE).await)?.into_fresh().ok_or("expected r2")?;
        same("r2 cancelled", (r2.status, r2.conclusion), (RunStatus::Completed, Some(Conclusion::Cancelled)))?;

        // Already-succeeded run refuses Conflict.
        seed_run(f, "r3", 3, "wf-1", ".github/workflows/ci.yml", "main", "push", RunStatus::Completed, Some(Conclusion::Success), vec![])?;
        match refused("cancel succeeded run", f.provider().cancel_run(f.repo(), "r3", false).await)? {
            Refusal::Conflict { .. } => Ok(()),
            other => Err(format!("cancel succeeded: got {other:?}, want Conflict")),
        }
    })
}

fn c10<F: CiProviderFixture>(f: &F) -> BoxFuture<'_, Result<(), Failure>> {
    Box::pin(async move {
        // Active first attempt refuses rerun Conflict.
        seed_run(f, "r-active", 1, "wf-1", ".github/workflows/ci.yml", "main", "push", RunStatus::Running, None, vec![])?;
        match refused("rerun active attempt 1", f.provider().rerun(f.repo(), "r-active", RerunRequest { scope: RerunScope::All, enable_debug_logging: false }).await)? {
            Refusal::Conflict { .. } => {}
            other => return Err(format!("rerun active attempt 1: got {other:?}, want Conflict")),
        }

        // Failed run: rerun Failed with debug logging keeps passed job and requeues failed job;
        // concurrent duplicate rerun coalesces idempotently.
        let j_ok = sample_job("r1", "j-ok", "lint", RunStatus::Completed, Some(Conclusion::Success), vec![]);
        let j_fail = sample_job("r1", "j-fail", "test", RunStatus::Completed, Some(Conclusion::Failure), vec![]);
        seed_run(f, "r1", 2, "wf-1", ".github/workflows/ci.yml", "main", "push", RunStatus::Completed, Some(Conclusion::Failure), vec![j_ok, j_fail])?;
        let req = RerunRequest { scope: RerunScope::Failed, enable_debug_logging: true };
        let (o1, o2) = futures::future::join(f.provider().rerun(f.repo(), "r1", req.clone()), f.provider().rerun(f.repo(), "r1", req)).await;
        let (o1, o2) = (fine("rerun 1", o1)?, fine("rerun 2", o2)?);
        same("both on attempt 2", (o1.attempt, o2.attempt), (2, 2))?;
        ensure(o1.already_in_progress ^ o2.already_in_progress, || format!("expected one fresh + one coalesced rerun: {o1:?}, {o2:?}"))?;
        let (r1, _) = fine("get rerun", f.provider().get_run(f.repo(), "r1", IfNoneMatch::NONE).await)?.into_fresh().ok_or("expected r1")?;
        same("debug_logging", r1.debug_logging, true)?;
        let (jobs2, _) = fine("jobs attempt 2", f.provider().list_jobs(f.repo(), "r1", Some(2), PageQuery::default(), IfNoneMatch::NONE).await)?
            .into_fresh()
            .ok_or("expected jobs attempt 2")?;
        same("passed job kept", jobs2.items.iter().find(|j| j.external_id == "j-ok").map(|j| j.status), Some(RunStatus::Completed))?;
        same("failed job requeued", jobs2.items.iter().find(|j| j.external_id == "j-fail").map(|j| j.status), Some(RunStatus::Queued))?;

        // Finish attempt 2, then rerun single job by external_id.
        fine("finish r1", f.sim().set_run_status(f.repo(), "r1", RunStatus::Completed, Some(Conclusion::Failure)))?;
        fine("finish j-fail", f.sim().set_job_status(f.repo(), "r1", "j-fail", RunStatus::Completed, Some(Conclusion::Success), vec![]))?;
        let single = fine("rerun single job", f.provider().rerun(f.repo(), "r1", RerunRequest { scope: RerunScope::Job { external_id: "j-ok".to_owned() }, enable_debug_logging: false }).await)?;
        same("single job attempt", single.attempt, 3)?;
        let (jobs3, _) = fine("jobs attempt 3", f.provider().list_jobs(f.repo(), "r1", Some(3), PageQuery::default(), IfNoneMatch::NONE).await)?
            .into_fresh()
            .ok_or("expected jobs attempt 3")?;
        same("targeted job requeued", jobs3.items.iter().find(|j| j.external_id == "j-ok").map(|j| j.status), Some(RunStatus::Queued))?;
        same("other job untouched", jobs3.items.iter().find(|j| j.external_id == "j-fail").map(|j| j.status), Some(RunStatus::Completed))?;

        // Finish attempt 3, then rerun All.
        fine("finish r1 again", f.sim().set_run_status(f.repo(), "r1", RunStatus::Completed, Some(Conclusion::Success)))?;
        let all = fine("rerun all", f.provider().rerun(f.repo(), "r1", RerunRequest { scope: RerunScope::All, enable_debug_logging: true }).await)?;
        same("all attempt", all.attempt, 4)?;
        let (jobs4, _) = fine("jobs attempt 4", f.provider().list_jobs(f.repo(), "r1", Some(4), PageQuery::default(), IfNoneMatch::NONE).await)?
            .into_fresh()
            .ok_or("expected jobs attempt 4")?;
        ensure(jobs4.items.iter().all(|j| j.status == RunStatus::Queued), || format!("expected all jobs queued: {:?}", jobs4.items))
    })
}

fn c11<F: CiProviderFixture>(f: &F) -> BoxFuture<'_, Result<(), Failure>> {
    Box::pin(async move {
        seed_run(f, "r1", 1, "wf-1", ".github/workflows/ci.yml", "main", "push", RunStatus::Completed, Some(Conclusion::Success), vec![])?;
        let total = CHUNK_MAX.saturating_add(123);
        let payload: Vec<u8> = (0..total).map(|i| u8::try_from(i.checked_rem(251).unwrap_or(0)).unwrap_or(0)).collect();
        fine(
            "put active artifact",
            f.sim().put_artifact(
                f.repo(),
                Artifact {
                    external_id: "art-1".to_owned(),
                    name: "dist.zip".to_owned(),
                    size_bytes: 0,
                    digest: Some(format!("sha256:{}", crate::sha256_hex(&payload))),
                    expired: false,
                    created_at: 1_800_000_000,
                    expires_at: Some(1_807_776_000),
                    run_id: "r1".to_owned(),
                },
                payload.clone(),
            ),
        )?;
        fine(
            "put expired artifact",
            f.sim().put_artifact(
                f.repo(),
                Artifact {
                    external_id: "art-old".to_owned(),
                    name: "old.zip".to_owned(),
                    size_bytes: 0,
                    digest: None,
                    expired: true,
                    created_at: 1_700_000_000,
                    expires_at: Some(1_701_000_000),
                    run_id: "r1".to_owned(),
                },
                vec![1, 2, 3],
            ),
        )?;

        let (listed, etag) = fine("list_artifacts", f.provider().list_artifacts(f.repo(), "r1", PageQuery::default(), IfNoneMatch::NONE).await)?
            .into_fresh()
            .ok_or("expected fresh artifacts")?;
        same("expired artifact omitted", listed.items.iter().map(|a| a.external_id.as_str()).collect::<Vec<_>>(), vec!["art-1"])?;
        ensure(
            fine("list_artifacts 304", f.provider().list_artifacts(f.repo(), "r1", PageQuery::default(), IfNoneMatch::etag(&etag)).await)?.is_not_modified(),
            || "expected NotModified for unchanged artifacts".into(),
        )?;
        match refused("download expired artifact", f.provider().download_artifact(f.repo(), "art-old").await.map(|_| ()))? {
            Refusal::NotFound { .. } => {}
            other => return Err(format!("download expired: got {other:?}, want NotFound")),
        }

        let mut stream = fine("download_artifact", f.provider().download_artifact(f.repo(), "art-1").await)?;
        same("size_hint", stream.size_hint(), Some(u64::try_from(payload.len()).unwrap_or(0)))?;
        same("content_type", stream.content_type(), Some("application/zip"))?;
        match refused("zero chunk size", stream.next_chunk(0).await)? {
            Refusal::Invalid { .. } => {}
            other => return Err(format!("zero chunk: got {other:?}, want Invalid")),
        }
        let mut got = Vec::with_capacity(payload.len());
        let mut chunks = 0usize;
        while let Some(chunk) = fine("next_chunk", stream.next_chunk(CHUNK_MAX.saturating_mul(2)).await)? {
            ensure(!chunk.is_empty() && chunk.len() <= CHUNK_MAX, || format!("chunk size {} must be in 1..={CHUNK_MAX}", chunk.len()))?;
            got.extend_from_slice(&chunk);
            chunks = chunks.saturating_add(1);
        }
        ensure(chunks >= 2, || format!("expected clamped multi-chunk stream for payload > CHUNK_MAX, got {chunks} chunks"))?;
        same("reassembled bytes", got, payload)?;
        same("idempotent EOF", fine("eof again", stream.next_chunk(1024).await)?, None)?;

        fine("delete_artifact", f.provider().delete_artifact(f.repo(), "art-1").await)?;
        let (after, _) = fine("list after delete", f.provider().list_artifacts(f.repo(), "r1", PageQuery::default(), IfNoneMatch::etag(&etag)).await)?
            .into_fresh()
            .ok_or("ETag should invalidate after delete")?;
        same("artifacts empty after delete", after.items.len(), 0)?;
        match refused("download deleted", f.provider().download_artifact(f.repo(), "art-1").await.map(|_| ()))? {
            Refusal::NotFound { .. } => Ok(()),
            other => Err(format!("download deleted: got {other:?}, want NotFound")),
        }
    })
}

fn c12<F: CiProviderFixture>(f: &F) -> BoxFuture<'_, Result<(), Failure>> {
    Box::pin(async move {
        fine(
            "put cache 1",
            f.sim().put_cache(
                f.repo(),
                CacheEntry { external_id: "c1".to_owned(), key: "cargo-linux-1".to_owned(), git_ref: "refs/heads/main".to_owned(), version: "v1".to_owned(), size_bytes: 4096, created_at: 10, last_accessed_at: 20 },
            ),
        )?;
        fine(
            "put cache 2",
            f.sim().put_cache(
                f.repo(),
                CacheEntry { external_id: "c2".to_owned(), key: "cargo-linux-2".to_owned(), git_ref: "refs/heads/feat".to_owned(), version: "v2".to_owned(), size_bytes: 8192, created_at: 11, last_accessed_at: 21 },
            ),
        )?;
        fine(
            "put cache 3",
            f.sim().put_cache(
                f.repo(),
                CacheEntry { external_id: "c3".to_owned(), key: "pnpm-1".to_owned(), git_ref: "refs/heads/main".to_owned(), version: "v1".to_owned(), size_bytes: 2048, created_at: 12, last_accessed_at: 22 },
            ),
        )?;

        let (usage, u_etag) = fine("cache_usage", f.provider().cache_usage(f.repo(), IfNoneMatch::NONE).await)?.into_fresh().ok_or("expected fresh cache_usage")?;
        same("initial usage", usage, CacheUsage { active_caches_count: 3, active_caches_size_bytes: 14_336 })?;
        ensure(fine("cache_usage 304", f.provider().cache_usage(f.repo(), IfNoneMatch::etag(&u_etag)).await)?.is_not_modified(), || "expected NotModified cache_usage".into())?;

        let filter = CacheFilter { key: Some("cargo-".to_owned()), git_ref: Some("refs/heads/main".to_owned()) };
        let (filtered, c_etag) = fine("list_caches filtered", f.provider().list_caches(f.repo(), filter.clone(), PageQuery::default(), IfNoneMatch::NONE).await)?
            .into_fresh()
            .ok_or("expected fresh caches")?;
        same("filtered cache ids", filtered.items.iter().map(|c| c.external_id.as_str()).collect::<Vec<_>>(), vec!["c1"])?;
        ensure(
            fine("list_caches 304", f.provider().list_caches(f.repo(), filter, PageQuery::default(), IfNoneMatch::etag(&c_etag)).await)?.is_not_modified(),
            || "expected NotModified list_caches".into(),
        )?;

        fine("delete_cache", f.provider().delete_cache(f.repo(), "c2").await)?;
        let (usage2, _) = fine("cache_usage after delete", f.provider().cache_usage(f.repo(), IfNoneMatch::etag(&u_etag)).await)?
            .into_fresh()
            .ok_or("ETag should invalidate after delete_cache")?;
        same("updated usage", usage2, CacheUsage { active_caches_count: 2, active_caches_size_bytes: 6144 })?;
        match refused("delete missing cache", f.provider().delete_cache(f.repo(), "c2").await)? {
            Refusal::NotFound { .. } => Ok(()),
            other => Err(format!("delete missing cache: got {other:?}, want NotFound")),
        }
    })
}

fn c13<F: CiProviderFixture>(f: &F) -> BoxFuture<'_, Result<(), Failure>> {
    Box::pin(async move {
        seed_run(f, "r1", 1, "wf-1", ".github/workflows/deploy.yml", "main", "push", RunStatus::Waiting, None, vec![])?;
        fine(
            "put pending staging",
            f.sim().put_pending_deployment(
                f.repo(),
                "r1",
                PendingDeployment {
                    environment_id: "env-1".to_owned(),
                    environment_name: "staging".to_owned(),
                    wait_timer_minutes: 0,
                    wait_timer_started_at: None,
                    current_user_can_approve: true,
                    reviewers: vec!["ada".to_owned()],
                },
            ),
        )?;
        fine(
            "put pending prod",
            f.sim().put_pending_deployment(
                f.repo(),
                "r1",
                PendingDeployment {
                    environment_id: "env-2".to_owned(),
                    environment_name: "production".to_owned(),
                    wait_timer_minutes: 15,
                    wait_timer_started_at: Some(1_800_000_000),
                    current_user_can_approve: false,
                    reviewers: vec!["ops".to_owned()],
                },
            ),
        )?;

        let pending = fine("list_pending_deployments", f.provider().list_pending_deployments(f.repo(), "r1", None).await)?;
        same("pending len", pending.len(), 2)?;
        let as_ops = fine("list_pending_deployments as ops", f.provider().list_pending_deployments(f.repo(), "r1", Some("ops")).await)?;
        same("ops can approve prod", as_ops.iter().find(|p| p.environment_id == "env-2").map(|p| p.current_user_can_approve), Some(true))?;

        match refused(
            "empty environment_ids",
            f.provider()
                .review_pending_deployment(f.repo(), "r1", DeploymentReview { environment_ids: vec![], decision: DeploymentDecision::Approved, comment: "ok".to_owned(), actor: None })
                .await,
        )? {
            Refusal::Invalid { .. } => {}
            other => return Err(format!("empty environment_ids: got {other:?}, want Invalid")),
        }

        match refused(
            "review without permission",
            f.provider()
                .review_pending_deployment(f.repo(), "r1", DeploymentReview { environment_ids: vec!["env-2".to_owned()], decision: DeploymentDecision::Approved, comment: "ship".to_owned(), actor: None })
                .await,
        )? {
            Refusal::PermissionDenied { .. } => {}
            other => return Err(format!("non-approver review: got {other:?}, want PermissionDenied")),
        }

        let reviewed = fine(
            "approve staging",
            f.provider()
                .review_pending_deployment(f.repo(), "r1", DeploymentReview { environment_ids: vec!["env-1".to_owned()], decision: DeploymentDecision::Approved, comment: "LGTM".to_owned(), actor: Some("ada".to_owned()) })
                .await,
        )?;
        same("reviewed staging", reviewed, vec![ReviewedDeployment { environment_id: "env-1".to_owned(), environment_name: "staging".to_owned(), decision: DeploymentDecision::Approved }])?;
        let remaining = fine("pending after approve", f.provider().list_pending_deployments(f.repo(), "r1", None).await)?;
        same("remaining pending", remaining.iter().map(|p| p.environment_id.as_str()).collect::<Vec<_>>(), vec!["env-2"])?;
        match refused(
            "double review staging",
            f.provider()
                .review_pending_deployment(f.repo(), "r1", DeploymentReview { environment_ids: vec!["env-1".to_owned()], decision: DeploymentDecision::Rejected, comment: "late".to_owned(), actor: None })
                .await,
        )? {
            Refusal::Conflict { .. } => {}
            other => return Err(format!("double review: got {other:?}, want Conflict")),
        }

        // Rejecting a pending deployment transitions the waiting run to Completed(Failure) and clears remaining pending gates.
        seed_run(f, "r2", 2, "wf-1", ".github/workflows/deploy.yml", "main", "push", RunStatus::Waiting, None, vec![])?;
        fine(
            "put pending r2",
            f.sim().put_pending_deployment(
                f.repo(),
                "r2",
                PendingDeployment {
                    environment_id: "env-3".to_owned(),
                    environment_name: "canary".to_owned(),
                    wait_timer_minutes: 0,
                    wait_timer_started_at: None,
                    current_user_can_approve: true,
                    reviewers: vec!["ada".to_owned()],
                },
            ),
        )?;
        fine(
            "put pending r2 sibling",
            f.sim().put_pending_deployment(
                f.repo(),
                "r2",
                PendingDeployment {
                    environment_id: "env-4".to_owned(),
                    environment_name: "prod".to_owned(),
                    wait_timer_minutes: 0,
                    wait_timer_started_at: None,
                    current_user_can_approve: true,
                    reviewers: vec!["ada".to_owned()],
                },
            ),
        )?;
        let rejected = fine(
            "reject canary",
            f.provider()
                .review_pending_deployment(f.repo(), "r2", DeploymentReview { environment_ids: vec!["env-3".to_owned()], decision: DeploymentDecision::Rejected, comment: "hold release".to_owned(), actor: Some("ada".to_owned()) })
                .await,
        )?;
        same("rejected canary", rejected, vec![ReviewedDeployment { environment_id: "env-3".to_owned(), environment_name: "canary".to_owned(), decision: DeploymentDecision::Rejected }])?;
        let (r2, _) = fine("get rejected run", f.provider().get_run(f.repo(), "r2", IfNoneMatch::NONE).await)?.into_fresh().ok_or("expected r2")?;
        same("rejected run completed failed", (r2.status, r2.conclusion), (RunStatus::Completed, Some(Conclusion::Failure)))?;
        same("pending cleared on rejection", fine("pending after reject", f.provider().list_pending_deployments(f.repo(), "r2", None).await)?.len(), 0)?;
        match refused(
            "review terminal run",
            f.provider()
                .review_pending_deployment(f.repo(), "r2", DeploymentReview { environment_ids: vec!["env-4".to_owned()], decision: DeploymentDecision::Approved, comment: "too late".to_owned(), actor: None })
                .await,
        )? {
            Refusal::Conflict { .. } => Ok(()),
            other => Err(format!("review terminal run: got {other:?}, want Conflict")),
        }
    })
}

fn c14<F: CiProviderFixture>(f: &F) -> BoxFuture<'_, Result<(), Failure>> {
    Box::pin(async move {
        fine("put staging", f.sim().put_environment(f.repo(), sample_env("1", "staging", vec!["ada"], 5, Some("deadbeef"))))?;
        fine("put prod", f.sim().put_environment(f.repo(), sample_env("2", "production", vec!["ada", "ops"], 30, None)))?;
        let (p1, etag) = fine("list_environments p1", f.provider().list_environments(f.repo(), PageQuery::first(1), IfNoneMatch::NONE).await)?
            .into_fresh()
            .ok_or("expected fresh environments")?;
        same("page 1 count", p1.items.len(), 1)?;
        let cursor = p1.next_cursor.ok_or("expected env next_cursor")?;
        ensure(
            fine("list_environments 304", f.provider().list_environments(f.repo(), PageQuery::first(1), IfNoneMatch::etag(&etag)).await)?.is_not_modified(),
            || "expected NotModified environments".into(),
        )?;
        let (p2, _) = fine("list_environments p2", f.provider().list_environments(f.repo(), PageQuery::after(cursor, 1), IfNoneMatch::NONE).await)?
            .into_fresh()
            .ok_or("expected env page 2")?;
        same("page 2 count", p2.items.len(), 1)?;
        same("env cursor exhausted", p2.next_cursor, None)?;
        let seen_envs: Vec<&str> = p1.items.iter().chain(&p2.items).map(|e| e.name.as_str()).collect();
        let unique_envs: BTreeSet<&str> = seen_envs.iter().copied().collect();
        same("no duplicate envs across pages", unique_envs.len(), seen_envs.len())?;
        same("full seeded env union", unique_envs, BTreeSet::from(["production", "staging"]))?;

        let (staging, s_etag) = fine("get_environment", f.provider().get_environment(f.repo(), "staging", IfNoneMatch::NONE).await)?
            .into_fresh()
            .ok_or("expected staging env")?;
        same("reviewers", staging.protection.reviewers, vec!["ada".to_owned()])?;
        same("wait timer", staging.protection.wait_timer_minutes, 5)?;
        same("latest deployment sha", staging.latest_deployment.as_ref().map(|d| d.sha.as_str()), Some("deadbeef"))?;
        ensure(fine("get_environment 304", f.provider().get_environment(f.repo(), "staging", IfNoneMatch::etag(&s_etag)).await)?.is_not_modified(), || "expected NotModified get_environment".into())?;
        match refused("missing env", f.provider().get_environment(f.repo(), "missing", IfNoneMatch::NONE).await)? {
            Refusal::NotFound { .. } => Ok(()),
            other => Err(format!("missing env: got {other:?}, want NotFound")),
        }
    })
}

fn c15<F: CiProviderFixture>(f: &F) -> BoxFuture<'_, Result<(), Failure>> {
    Box::pin(async move {
        fine("put prod env", f.sim().put_environment(f.repo(), sample_env("1", "production", vec![], 0, None)))?;
        let repo_key = fine("repo pubkey", f.provider().get_secrets_public_key(f.repo(), ConfigScope::Repository).await)?;
        let env_scope = ConfigScope::Environment { name: "production".to_owned() };
        let env_key = fine("env pubkey", f.provider().get_secrets_public_key(f.repo(), env_scope.clone()).await)?;
        ensure(!repo_key.key_id.is_empty() && B64.decode(&repo_key.key_b64).is_ok(), || "invalid repo public key".into())?;

        let sealed_b64 = B64.encode(b"sealed-ciphertext-bytes-not-plaintext");
        let payload = SealedSecret { name: "api_token".to_owned(), key_id: repo_key.key_id.clone(), encrypted_value_b64: sealed_b64.clone() };
        let dbg = format!("{payload:?}");
        ensure(!dbg.contains(&sealed_b64), || "SealedSecret Debug leaked ciphertext".into())?;

        // Invalid base64 rejected.
        match refused(
            "non-base64 secret",
            f.provider()
                .upsert_secret(f.repo(), ConfigScope::Repository, SealedSecret { name: "BAD".to_owned(), key_id: repo_key.key_id.clone(), encrypted_value_b64: "not valid base64!!!".to_owned() })
                .await,
        )? {
            Refusal::Invalid { .. } => {}
            other => return Err(format!("non-base64 secret: got {other:?}, want Invalid")),
        }
        // Stale key_id rejected.
        match refused(
            "stale key_id",
            f.provider()
                .upsert_secret(f.repo(), ConfigScope::Repository, SealedSecret { name: "STALE".to_owned(), key_id: "old-kid".to_owned(), encrypted_value_b64: sealed_b64.clone() })
                .await,
        )? {
            Refusal::Conflict { .. } => {}
            other => return Err(format!("stale key_id: got {other:?}, want Conflict")),
        }

        fine("upsert repo secret", f.provider().upsert_secret(f.repo(), ConfigScope::Repository, payload).await)?;
        fine(
            "upsert env secret",
            f.provider()
                .upsert_secret(f.repo(), env_scope.clone(), SealedSecret { name: "DEPLOY_KEY".to_owned(), key_id: env_key.key_id, encrypted_value_b64: sealed_b64 })
                .await,
        )?;

        let (repo_list, r_etag) = fine("list repo secrets", f.provider().list_secrets(f.repo(), ConfigScope::Repository, PageQuery::default(), IfNoneMatch::NONE).await)?
            .into_fresh()
            .ok_or("expected repo secrets")?;
        same("repo secret names", repo_list.items.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), vec!["API_TOKEN"])?;
        ensure(
            fine("list repo secrets 304", f.provider().list_secrets(f.repo(), ConfigScope::Repository, PageQuery::default(), IfNoneMatch::etag(&r_etag)).await)?.is_not_modified(),
            || "expected NotModified repo secrets".into(),
        )?;
        let (env_list, _) = fine("list env secrets", f.provider().list_secrets(f.repo(), env_scope.clone(), PageQuery::default(), IfNoneMatch::NONE).await)?
            .into_fresh()
            .ok_or("expected env secrets")?;
        same("env secret names", env_list.items.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), vec!["DEPLOY_KEY"])?;

        fine("delete repo secret", f.provider().delete_secret(f.repo(), ConfigScope::Repository, "API_TOKEN").await)?;
        match refused("delete missing secret", f.provider().delete_secret(f.repo(), ConfigScope::Repository, "API_TOKEN").await)? {
            Refusal::NotFound { .. } => {}
            other => return Err(format!("delete missing secret: got {other:?}, want NotFound")),
        }
        match refused("unknown env secret scope", f.provider().get_secrets_public_key(f.repo(), ConfigScope::Environment { name: "ghost".to_owned() }).await)? {
            Refusal::NotFound { .. } => Ok(()),
            other => Err(format!("unknown env scope: got {other:?}, want NotFound")),
        }
    })
}

fn c16<F: CiProviderFixture>(f: &F) -> BoxFuture<'_, Result<(), Failure>> {
    Box::pin(async move {
        fine("put staging env", f.sim().put_environment(f.repo(), sample_env("1", "staging", vec![], 0, None)))?;
        let env_scope = ConfigScope::Environment { name: "staging".to_owned() };
        fine("upsert repo var 1", f.provider().upsert_variable(f.repo(), ConfigScope::Repository, UpsertVariable { name: "RUST_LOG".to_owned(), value: "info".to_owned() }).await)?;
        fine("upsert repo var 2", f.provider().upsert_variable(f.repo(), ConfigScope::Repository, UpsertVariable { name: "TARGET".to_owned(), value: "linux".to_owned() }).await)?;
        f.sim().advance_ms(5000);
        fine("update repo var 1", f.provider().upsert_variable(f.repo(), ConfigScope::Repository, UpsertVariable { name: "rust_log".to_owned(), value: "debug".to_owned() }).await)?;
        fine("upsert env var", f.provider().upsert_variable(f.repo(), env_scope.clone(), UpsertVariable { name: "RUST_LOG".to_owned(), value: "trace".to_owned() }).await)?;

        let (p1, etag) = fine("list repo vars p1", f.provider().list_variables(f.repo(), ConfigScope::Repository, PageQuery::first(1), IfNoneMatch::NONE).await)?
            .into_fresh()
            .ok_or("expected vars p1")?;
        let v1 = p1.items.first().ok_or("missing var 1")?;
        same("updated value", (v1.name.as_str(), v1.value.as_str()), ("RUST_LOG", "debug"))?;
        ensure(v1.updated_at > v1.created_at, || "updated_at should advance past created_at".into())?;
        ensure(
            fine("list vars 304", f.provider().list_variables(f.repo(), ConfigScope::Repository, PageQuery::first(1), IfNoneMatch::etag(&etag)).await)?.is_not_modified(),
            || "expected NotModified vars".into(),
        )?;
        let cursor = p1.next_cursor.ok_or("expected vars cursor")?;
        let (p2, _) = fine("list repo vars p2", f.provider().list_variables(f.repo(), ConfigScope::Repository, PageQuery::after(cursor, 1), IfNoneMatch::NONE).await)?
            .into_fresh()
            .ok_or("expected vars p2")?;
        same("page 2 var", p2.items.first().map(|v| v.name.as_str()), Some("TARGET"))?;
        same("vars exhausted", p2.next_cursor, None)?;

        let (env_vars, _) = fine("list env vars", f.provider().list_variables(f.repo(), env_scope.clone(), PageQuery::default(), IfNoneMatch::NONE).await)?
            .into_fresh()
            .ok_or("expected env vars")?;
        same("env var isolated", env_vars.items.iter().map(|v| (v.name.as_str(), v.value.as_str())).collect::<Vec<_>>(), vec![("RUST_LOG", "trace")])?;

        fine("delete repo var", f.provider().delete_variable(f.repo(), ConfigScope::Repository, "TARGET").await)?;
        match refused("oversized var", f.provider().upsert_variable(f.repo(), ConfigScope::Repository, UpsertVariable { name: "BIG".to_owned(), value: "x".repeat(VALUE_MAX.saturating_add(1)) }).await)? {
            Refusal::TooLarge { .. } => Ok(()),
            other => Err(format!("oversized var: got {other:?}, want TooLarge")),
        }
    })
}

fn c17<F: CiProviderFixture>(f: &F) -> BoxFuture<'_, Result<(), Failure>> {
    Box::pin(async move {
        seed_workflow(f, "wf-1", "CI", ".github/workflows/ci.yml", WorkflowState::Active)?;
        f.sim().set_rate_limit(2, 60_000);
        let (_, etag) = fine("req 1", f.provider().list_workflows(f.repo(), PageQuery::default(), IfNoneMatch::NONE).await)?
            .into_fresh()
            .ok_or("expected fresh workflows")?;
        // Second counted request exhausts the 2-request window.
        let _ = fine("req 2", f.provider().cache_usage(f.repo(), IfNoneMatch::NONE).await)?;
        // Matching ETag 304 still succeeds without charging!
        ensure(
            fine("304 while exhausted", f.provider().list_workflows(f.repo(), PageQuery::default(), IfNoneMatch::etag(&etag)).await)?.is_not_modified(),
            || "expected NotModified even when rate limit is exhausted".into(),
        )?;
        // Counted write is refused RateLimited and writes nothing.
        let retry_ms = match refused("write past limit", f.provider().set_workflow_enabled(f.repo(), "wf-1", false).await)? {
            Refusal::RateLimited { retry_after_ms } => retry_after_ms,
            other => return Err(format!("past limit: got {other:?}, want RateLimited")),
        };
        ensure(retry_ms > 0, || format!("retry_after_ms should be > 0, got {retry_ms}"))?;
        f.sim().advance_ms(retry_ms);
        let (list, _) = fine("read after reset", f.provider().list_workflows(f.repo(), PageQuery::default(), IfNoneMatch::NONE).await)?
            .into_fresh()
            .ok_or("expected fresh list after reset")?;
        same("refused write changed nothing", list.items.first().map(|w| w.state), Some(WorkflowState::Active))
    })
}

fn c18<F: CiProviderFixture>(f: &F) -> BoxFuture<'_, Result<(), Failure>> {
    Box::pin(async move {
        seed_workflow(f, "wf-1", "CI", ".github/workflows/ci.yml", WorkflowState::Active)?;
        seed_run(f, "r1", 1, "wf-1", ".github/workflows/ci.yml", "main", "push", RunStatus::Completed, Some(Conclusion::Success), vec![])?;
        fine(
            "put art",
            f.sim().put_artifact(
                f.repo(),
                Artifact { external_id: "art-1".to_owned(), name: "bin.zip".to_owned(), size_bytes: 0, digest: None, expired: false, created_at: 10, expires_at: None, run_id: "r1".to_owned() },
                vec![7u8; 2048],
            ),
        )?;

        // Scope denial surfaces PermissionDenied naming the missing scope.
        f.sim().deny_scope("secrets:write");
        let key = fine("pubkey", f.provider().get_secrets_public_key(f.repo(), ConfigScope::Repository).await)?;
        match refused(
            "denied secrets:write",
            f.provider()
                .upsert_secret(f.repo(), ConfigScope::Repository, SealedSecret { name: "TOKEN".to_owned(), key_id: key.key_id, encrypted_value_b64: B64.encode(b"cipher") })
                .await,
        )? {
            Refusal::PermissionDenied { scope } => same("denied scope name", scope.as_str(), "secrets:write")?,
            other => return Err(format!("denied scope: got {other:?}, want PermissionDenied")),
        }
        f.sim().allow_scope("secrets:write");

        // One-shot fault injection: RateLimited, NotModified, Conflict, Unavailable, Unsupported.
        fine("inject rate limit", f.sim().inject_fault_once(FaultOp::ListRuns, Fault::RateLimited { retry_after_ms: 4200 }))?;
        match refused("injected rate limit", f.provider().list_runs(f.repo(), RunFilter::default(), PageQuery::default(), IfNoneMatch::NONE).await)? {
            Refusal::RateLimited { retry_after_ms } => same("injected retry_after_ms", retry_after_ms, 4200)?,
            other => return Err(format!("injected rate limit: got {other:?}")),
        }
        fine("inject 304", f.sim().inject_fault_once(FaultOp::ListRuns, Fault::NotModified))?;
        ensure(
            fine("injected 304 read", f.provider().list_runs(f.repo(), RunFilter::default(), PageQuery::default(), IfNoneMatch::NONE).await)?.is_not_modified(),
            || "expected injected NotModified".into(),
        )?;
        fine("inject conflict", f.sim().inject_fault_once(FaultOp::Rerun, Fault::Conflict { why: "concurrent rerun".into() }))?;
        match refused("injected conflict", f.provider().rerun(f.repo(), "r1", RerunRequest { scope: RerunScope::All, enable_debug_logging: false }).await)? {
            Refusal::Conflict { .. } => {}
            other => return Err(format!("injected conflict: got {other:?}")),
        }
        fine("inject unavailable", f.sim().inject_fault_once(FaultOp::CacheUsage, Fault::Unavailable("upstream 503".into())))?;
        match refused("injected unavailable", f.provider().cache_usage(f.repo(), IfNoneMatch::NONE).await)? {
            Refusal::Unavailable(_) => {}
            other => return Err(format!("injected unavailable: got {other:?}")),
        }
        fine("inject unsupported", f.sim().inject_fault_once(FaultOp::DeleteCache, Fault::Unsupported { what: "cache deletion", why: "provider has no cache API".into() }))?;
        match refused("injected unsupported", f.provider().delete_cache(f.repo(), "c1").await)? {
            Refusal::Unsupported { .. } => {}
            other => return Err(format!("injected unsupported: got {other:?}")),
        }

        // Mid-stream artifact read fault fires cleanly after the first chunk.
        f.sim().set_stream_fault(Some((1, Fault::Unavailable("connection reset mid-stream".into()))));
        let mut stream = fine("download with mid-stream fault", f.provider().download_artifact(f.repo(), "art-1").await)?;
        let first = fine("chunk 1 before fault", stream.next_chunk(512).await)?;
        same("chunk 1 len", first.map(|b| b.len()), Some(512))?;
        match refused("chunk 2 fault", stream.next_chunk(512).await)? {
            Refusal::Unavailable(_) => {}
            other => return Err(format!("mid-stream fault: got {other:?}, want Unavailable")),
        }
        f.sim().set_stream_fault(None);
        // State remained intact after all faults.
        let (run, _) = fine("run intact", f.provider().get_run(f.repo(), "r1", IfNoneMatch::NONE).await)?.into_fresh().ok_or("expected intact r1")?;
        same("run still attempt 1", run.attempt, 1)
    })
}

/// The `CiProvider` contract, clause by clause (docs/seams.md, "CiProvider").
pub fn cases<F: CiProviderFixture>() -> Vec<Case<F>> {
    vec![
        Case { id: "CIPROVIDER-1", says: "list_workflows lists a repository's workflows with ETag conditional reads (NotModified costs no request) and cursor pagination to exhaustion; a limit of 0 is refused Invalid", check: c1::<F> },
        Case { id: "CIPROVIDER-2", says: "set_workflow_enabled disables and re-enables a workflow idempotently, updates its state and invalidates the workflows ETag; an unknown workflow is refused NotFound", check: c2::<F> },
        Case { id: "CIPROVIDER-3", says: "workflow_dispatch returns an immediate DispatchedRun with external_id, url and html_url whose queued run is readable at once; dispatching a disabled workflow is refused Conflict", check: c3::<F> },
        Case { id: "CIPROVIDER-4", says: "repository_dispatch records a custom event type and JSON payload for the repository, and refuses blank event types or oversized payloads Invalid or TooLarge", check: c4::<F> },
        Case { id: "CIPROVIDER-5", says: "list_runs filters by workflow, branch, event and status, paginates with cursors to exhaustion, and answers NotModified for a matching ETag without counting against the rate limit", check: c5::<F> },
        Case { id: "CIPROVIDER-6", says: "get_run reads a run by external id with conditional ETag support, and refuses an unknown run NotFound", check: c6::<F> },
        Case { id: "CIPROVIDER-7", says: "list_jobs returns a run's jobs with job_key, external_id and steps with status, conclusion and timestamps, paged and conditional by ETag", check: c7::<F> },
        Case { id: "CIPROVIDER-8", says: "get_job_logs parses per-step log slices with ISO timestamps, preserves running step status for in-progress jobs, and filters to a single step when asked", check: c8::<F> },
        Case { id: "CIPROVIDER-9", says: "cancel_run cancels active runs idempotently across concurrent cancels, force-cancels runs stuck cancelling, and refuses Conflict on already-succeeded runs", check: c9::<F> },
        Case { id: "CIPROVIDER-10", says: "rerun supports All, Failed and single Job scopes with enable_debug_logging, coalesces concurrent reruns idempotently, and refuses Conflict on an active first attempt", check: c10::<F> },
        Case { id: "CIPROVIDER-11", says: "list_artifacts, download_artifact and delete_artifact omit expired artifacts, stream artifact bytes in bounded chunks up to CHUNK_MAX without buffering the whole archive, and remove deleted artifacts", check: c11::<F> },
        Case { id: "CIPROVIDER-12", says: "list_caches, cache_usage and delete_cache filter caches by key prefix and ref, track active count and byte usage with conditional ETags, and update usage when a cache is deleted", check: c12::<F> },
        Case { id: "CIPROVIDER-13", says: "list_pending_deployments and review_pending_deployment expose pending gates, approve or reject named environment ids with a comment, and refuse PermissionDenied when the caller cannot approve", check: c13::<F> },
        Case { id: "CIPROVIDER-14", says: "list_environments and get_environment return normalized environments with protection rules, reviewers, wait timer and latest deployment, paged and conditional by ETag", check: c14::<F> },
        Case { id: "CIPROVIDER-15", says: "get_secrets_public_key, list_secrets, upsert_secret and delete_secret operate on repository and environment scopes using pre-sealed base64 payloads and key_id only, never exposing values", check: c15::<F> },
        Case { id: "CIPROVIDER-16", says: "list_variables, upsert_variable and delete_variable create, update, list with ETag and pagination, and delete variables across repository and environment scopes without cross-scope leakage", check: c16::<F> },
        Case { id: "CIPROVIDER-17", says: "every counted request consumes rate-limit budget while NotModified does not; past the limit requests are refused RateLimited with retry_after_ms until the window resets", check: c17::<F> },
        Case { id: "CIPROVIDER-18", says: "missing scopes are refused PermissionDenied naming the scope, and injected transient, conflict, unsupported and mid-stream faults surface typed without corrupting state", check: c18::<F> },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conformance::run;

    fn assert_send_sync_static<T: Send + Sync + 'static>() {}

    /// CI-W1-A: the full `CiProvider` conformance suite passes against `SimCiProvider`.
    #[test]
    fn ci_w1_a_sim_ci_provider_passes_conformance_suite() -> Result<(), String> {
        assert_send_sync_static::<SimCiProvider>();
        futures::executor::block_on(run("CiProvider", &cases::<SimCiProviderFixture>(), || async { SimCiProviderFixture::new() }))
            .into_result()
            .map(|_| ())
    }

    /// CI-W1-A: simulator capacities are strictly bounded and refuse `Full` without panicking.
    #[test]
    fn ci_w1_a_sim_ci_provider_enforces_bounded_capacities() -> Result<(), String> {
        let sim = SimCiProvider::new();
        for i in 0..SIM_REPOS {
            sim.add_repo(&format!("org/repo-{i}")).map_err(|e| e.to_string())?;
        }
        assert!(matches!(sim.add_repo("org/overflow"), Err(Refusal::Full { what: "repositories", limit: SIM_REPOS })));

        for i in 0..SIM_FAULTS {
            sim.inject_fault_once(FaultOp::Any, Fault::Unavailable(format!("f-{i}"))).map_err(|e| e.to_string())?;
        }
        assert!(matches!(sim.inject_fault_once(FaultOp::Any, Fault::Unavailable("extra".into())), Err(Refusal::Full { what: "queued faults", limit: SIM_FAULTS })));

        let sim2 = SimCiProvider::new();
        sim2.add_repo("acme/app").map_err(|e| e.to_string())?;
        for i in 0..SIM_WORKFLOWS {
            sim2.put_workflow(
                "acme/app",
                Workflow { external_id: format!("wf-{i}"), name: format!("W{i}"), path: format!(".github/workflows/w{i}.yml"), state: WorkflowState::Active, html_url: String::new(), created_at: 0, updated_at: 0 },
            )
            .map_err(|e| e.to_string())?;
        }
        assert!(matches!(
            sim2.put_workflow(
                "acme/app",
                Workflow { external_id: "wf-extra".into(), name: "Extra".into(), path: ".github/workflows/extra.yml".into(), state: WorkflowState::Active, html_url: String::new(), created_at: 0, updated_at: 0 },
            ),
            Err(Refusal::Full { what: "workflows", limit: SIM_WORKFLOWS })
        ));
        Ok(())
    }

    /// CI-W1-A: `ArtifactStream` clamps oversized chunk requests to `CHUNK_MAX` and never buffers
    /// more than one chunk per read.
    #[test]
    fn ci_w1_a_artifact_stream_clamps_to_chunk_max() -> Result<(), String> {
        let sim = SimCiProvider::new();
        sim.add_repo("acme/app").map_err(|e| e.to_string())?;
        let total = CHUNK_MAX + 123;
        let payload = vec![0xABu8; total];
        sim.put_artifact(
            "acme/app",
            Artifact { external_id: "big".into(), name: "big.zip".into(), size_bytes: 0, digest: None, expired: false, created_at: 0, expires_at: None, run_id: "r1".into() },
            payload,
        )
        .map_err(|e| e.to_string())?;
        let mut stream = futures::executor::block_on(sim.download_artifact("acme/app", "big")).map_err(|e| e.to_string())?;
        let c1 = futures::executor::block_on(stream.next_chunk(CHUNK_MAX * 4)).map_err(|e| e.to_string())?.ok_or("missing chunk 1")?;
        assert_eq!(c1.len(), CHUNK_MAX);
        let c2 = futures::executor::block_on(stream.next_chunk(CHUNK_MAX * 4)).map_err(|e| e.to_string())?.ok_or("missing chunk 2")?;
        assert_eq!(c2.len(), 123);
        assert_eq!(futures::executor::block_on(stream.next_chunk(CHUNK_MAX)).map_err(|e| e.to_string())?, None);
        Ok(())
    }

    /// CI-W1-A: `parse_job_logs` preserves nested groups, lines without timestamps, running steps
    /// with no output yet, and never panics on UTF-8 boundaries.
    #[test]
    fn ci_w1_a_parse_job_logs_handles_running_steps_and_nested_groups() {
        let job = sample_job(
            "r1",
            "j1",
            "build",
            RunStatus::Running,
            None,
            vec![
                Step { number: 1, name: "Compile".into(), status: RunStatus::Completed, conclusion: Some(Conclusion::Success), started_at: Some(1), finished_at: Some(2) },
                Step { number: 2, name: "Verify".into(), status: RunStatus::Running, conclusion: None, started_at: Some(3), finished_at: None },
            ],
        );
        let raw = "2026-11-29T12:00:01Z ##[group]Compile\n\
                   2026-11-29T12:00:01Z ##[group]details\n\
                   plain line without timestamp\n\
                   2026-11-29T12:00:02Z ##[endgroup]\n\
                   2026-11-29T12:00:02Z ##[endgroup]\n";
        let logs = parse_job_logs(&job, raw);
        assert!(logs.in_progress);
        assert!(!logs.truncated);
        assert_eq!(logs.steps.len(), 2);
        let first = logs.steps.first();
        assert_eq!(first.map(|s| s.lines.len()), Some(3));
        assert_eq!(first.and_then(|s| s.lines.get(1)).map(|l| (l.timestamp.is_none(), l.text.as_str())), Some((true, "plain line without timestamp")));
        let second = logs.steps.get(1);
        assert_eq!(second.map(|s| (s.status, s.lines.len())), Some((RunStatus::Running, 0)));
    }

    /// CI-W1-A: invalid repository names, invalid cursors, and persistent faults are refused typed.
    #[test]
    fn ci_w1_a_validation_and_persistent_faults() {
        assert!(matches!(check_repo(""), Err(Refusal::Invalid { .. })));
        assert!(matches!(check_repo("noslash"), Err(Refusal::Invalid { .. })));
        assert!(matches!(check_repo("../evil"), Err(Refusal::Invalid { .. })));
        assert!(check_repo("acme/kiln-ci").is_ok());
        assert!(matches!(check_config_name("1BAD"), Err(Refusal::Invalid { .. })));
        assert!(check_config_name("_VALID_9").is_ok());

        let sim = SimCiProvider::new();
        let _ = sim.add_repo("acme/app");
        assert!(matches!(
            futures::executor::block_on(sim.list_workflows("acme/app", PageQuery { cursor: Some("bogus".into()), limit: None }, IfNoneMatch::NONE)),
            Err(Refusal::Invalid { what: "cursor", .. })
        ));
        sim.set_persistent_fault(FaultOp::Any, Some(Fault::Unavailable("maintenance".into())));
        assert!(matches!(
            futures::executor::block_on(sim.cache_usage("acme/app", IfNoneMatch::NONE)),
            Err(Refusal::Unavailable(_))
        ));
        sim.set_persistent_fault(FaultOp::Any, None);
        assert!(futures::executor::block_on(sim.cache_usage("acme/app", IfNoneMatch::NONE)).is_ok());
    }

    /// CI-W1-A: UTF-8 multi-byte boundary truncation, artifact byte quota reclamation on delete,
    /// `workflow_dispatch` non-collision with seeded numeric IDs, duplicate review ID refusal,
    /// deleted workflow conflict, and `exhaust_rate_limit` recovery.
    #[test]
    fn ci_w1_a_edge_cases_truncation_quota_collisions_and_rate_exhaustion() -> Result<(), String> {
        // Multi-byte UTF-8 truncation at mid-codepoint boundary (inside 🚀) both with and without '\n'.
        let job = sample_job("r1", "j1", "build", RunStatus::Completed, Some(Conclusion::Success), vec![]);
        let raw = "2026-11-29T12:00:01Z line one\n2026-11-29T12:00:02Z café 🚀 line two\n";
        assert!(!raw.is_char_boundary(59), "byte 59 must fall mid-codepoint inside 🚀");
        let cut = parse_job_logs_with_limit(&job, raw, 59);
        assert!(cut.truncated);
        assert_eq!(cut.steps.first().map(|s| s.lines.len()), Some(1));

        let single = "2026-11-29T12:00:02Z café 🚀 line two";
        assert!(!single.is_char_boundary(29), "byte 29 must fall mid-codepoint inside 🚀");
        let cut_single = parse_job_logs_with_limit(&job, single, 29);
        assert!(cut_single.truncated);
        assert_eq!(cut_single.steps.first().and_then(|s| s.lines.first()).map(|l| l.text.as_str()), Some("café "));

        // Artifact byte quota enforced & reclaimed upon delete_artifact.
        let sim = SimCiProvider::new();
        sim.add_repo("acme/app").map_err(|e| e.to_string())?;
        let big = vec![1u8; SIM_ARTIFACT_BYTES];
        sim.put_artifact(
            "acme/app",
            Artifact { external_id: "full-1".into(), name: "full.zip".into(), size_bytes: 0, digest: None, expired: false, created_at: 0, expires_at: None, run_id: "r1".into() },
            big,
        )
        .map_err(|e| e.to_string())?;
        assert!(matches!(
            sim.put_artifact(
                "acme/app",
                Artifact { external_id: "full-2".into(), name: "one.zip".into(), size_bytes: 0, digest: None, expired: false, created_at: 0, expires_at: None, run_id: "r1".into() },
                vec![2u8],
            ),
            Err(Refusal::Full { what: "artifact bytes", limit: SIM_ARTIFACT_BYTES })
        ));
        futures::executor::block_on(sim.delete_artifact("acme/app", "full-1")).map_err(|e| e.to_string())?;
        sim.put_artifact(
            "acme/app",
            Artifact { external_id: "full-2".into(), name: "one.zip".into(), size_bytes: 0, digest: None, expired: false, created_at: 0, expires_at: None, run_id: "r1".into() },
            vec![2u8],
        )
        .map_err(|e| e.to_string())?;

        // Seeded run with external_id "1001" must not collide with subsequent workflow_dispatch.
        sim.put_workflow(
            "acme/app",
            Workflow { external_id: "wf-1".into(), name: "CI".into(), path: ".github/workflows/ci.yml".into(), state: WorkflowState::Active, html_url: String::new(), created_at: 0, updated_at: 0 },
        )
        .map_err(|e| e.to_string())?;
        sim.put_workflow(
            "acme/app",
            Workflow { external_id: "wf-del".into(), name: "Gone".into(), path: ".github/workflows/gone.yml".into(), state: WorkflowState::Deleted, html_url: String::new(), created_at: 0, updated_at: 0 },
        )
        .map_err(|e| e.to_string())?;
        assert!(matches!(futures::executor::block_on(sim.set_workflow_enabled("acme/app", "wf-del", true)), Err(Refusal::Conflict { .. })));

        let seeded = Run {
            external_id: "1001".into(),
            number: 1,
            attempt: 1,
            workflow_id: "wf-1".into(),
            workflow_name: "CI".into(),
            workflow_path: ".github/workflows/ci.yml".into(),
            display_title: None,
            event: "push".into(),
            branch: "main".into(),
            sha: "b".repeat(40),
            actor: "ada".into(),
            status: RunStatus::Waiting,
            conclusion: None,
            html_url: String::new(),
            created_at: 0,
            started_at: None,
            finished_at: None,
            updated_at: 0,
            debug_logging: false,
        };
        sim.put_run("acme/app", seeded, vec![]).map_err(|e| e.to_string())?;
        let disp = futures::executor::block_on(sim.workflow_dispatch("acme/app", WorkflowDispatch { workflow: "wf-1".into(), git_ref: "main".into(), inputs: BTreeMap::new() })).map_err(|e| e.to_string())?;
        assert_ne!(disp.external_id, "1001");

        // Duplicate environment_ids rejected as Invalid.
        assert!(matches!(
            futures::executor::block_on(sim.review_pending_deployment(
                "acme/app",
                "1001",
                DeploymentReview { environment_ids: vec!["env-1".into(), "env-1".into()], decision: DeploymentDecision::Approved, comment: String::new(), actor: None },
            )),
            Err(Refusal::Invalid { what: "environment_ids", .. })
        ));

        // Invalid RerunScope::Job external_id rejected before charging rate limit.
        let before = sim.counted_requests();
        assert!(matches!(
            futures::executor::block_on(sim.rerun("acme/app", "1001", RerunRequest { scope: RerunScope::Job { external_id: " ".into() }, enable_debug_logging: false })),
            Err(Refusal::Invalid { what: "job external_id", .. })
        ));
        assert_eq!(sim.counted_requests(), before);

        // Invalid environment name refused by put_environment.
        assert!(matches!(sim.put_environment("acme/app", sample_env("bad", " ", vec![], 0, None)), Err(Refusal::Invalid { what: "environment name", .. })));

        // exhaust_rate_limit surfaces exact retry_after_ms and recovers after advance_ms.
        sim.exhaust_rate_limit(7500);
        assert!(matches!(
            futures::executor::block_on(sim.cache_usage("acme/app", IfNoneMatch::NONE)),
            Err(Refusal::RateLimited { retry_after_ms: 7500 })
        ));
        sim.advance_ms(7500);
        assert!(futures::executor::block_on(sim.cache_usage("acme/app", IfNoneMatch::NONE)).is_ok());
        Ok(())
    }

    /// CI-W1-A: simulator bounds for 0-job rerun history, `u32::MAX` attempt overflow,
    /// `reviewed_env_ids` FIFO cap + rerun reset, `put_pending_deployment` replace-at-capacity,
    /// `SIM_LOG_BYTES` quota reclamation, and `SEALED_MAX` 48 KiB LibSodium secret payloads.
    #[test]
    fn ci_w1_a_bounds_zero_job_reruns_reviewed_envs_pending_replace_logs_and_sealed_max() -> Result<(), String> {
        let sim = SimCiProvider::new();
        sim.add_repo("acme/app").map_err(|e| e.to_string())?;
        sim.set_rate_limit(u32::MAX, HOUR_MS);
        sim.put_workflow(
            "acme/app",
            Workflow { external_id: "wf-1".into(), name: "CI".into(), path: ".github/workflows/ci.yml".into(), state: WorkflowState::Active, html_url: String::new(), created_at: 0, updated_at: 0 },
        )
        .map_err(|e| e.to_string())?;

        // 1. 0-job workflow_dispatch rerun past SIM_JOBS evicts oldest attempts cleanly.
        let disp = futures::executor::block_on(sim.workflow_dispatch("acme/app", WorkflowDispatch { workflow: "wf-1".into(), git_ref: "main".into(), inputs: BTreeMap::new() })).map_err(|e| e.to_string())?;
        for _ in 0..(SIM_JOBS + 5) {
            sim.set_run_status("acme/app", &disp.external_id, RunStatus::Completed, Some(Conclusion::Success)).map_err(|e| e.to_string())?;
            futures::executor::block_on(sim.rerun("acme/app", &disp.external_id, RerunRequest { scope: RerunScope::All, enable_debug_logging: false })).map_err(|e| e.to_string())?;
        }
        assert!(matches!(
            futures::executor::block_on(sim.list_jobs("acme/app", &disp.external_id, Some(1), PageQuery::default(), IfNoneMatch::NONE)),
            Err(Refusal::NotFound { .. })
        ));
        let latest_attempt = u32::try_from(SIM_JOBS + 6).unwrap_or(u32::MAX);
        assert!(futures::executor::block_on(sim.list_jobs("acme/app", &disp.external_id, Some(latest_attempt), PageQuery::default(), IfNoneMatch::NONE)).is_ok());

        // Attempt overflow at u32::MAX is refused instead of silently overwriting.
        let maxed = Run {
            external_id: "max-attempt".into(),
            number: 99,
            attempt: u32::MAX,
            workflow_id: "wf-1".into(),
            workflow_name: "CI".into(),
            workflow_path: ".github/workflows/ci.yml".into(),
            display_title: None,
            event: "push".into(),
            branch: "main".into(),
            sha: "c".repeat(40),
            actor: "ada".into(),
            status: RunStatus::Completed,
            conclusion: Some(Conclusion::Failure),
            html_url: String::new(),
            created_at: 0,
            started_at: None,
            finished_at: Some(1),
            updated_at: 1,
            debug_logging: false,
        };
        sim.put_run("acme/app", maxed, vec![]).map_err(|e| e.to_string())?;
        assert!(matches!(
            futures::executor::block_on(sim.rerun("acme/app", "max-attempt", RerunRequest { scope: RerunScope::All, enable_debug_logging: false })),
            Err(Refusal::Full { what: "run attempts", .. })
        ));

        // 2. put_pending_deployment at capacity refuses new env but allows in-place replace;
        //    reviewed_env_ids stays bounded at SIM_ENVIRONMENTS and clears on rerun.
        let pend_run = Run {
            external_id: "pend-cap".into(),
            number: 100,
            attempt: 1,
            workflow_id: "wf-1".into(),
            workflow_name: "CI".into(),
            workflow_path: ".github/workflows/ci.yml".into(),
            display_title: None,
            event: "push".into(),
            branch: "main".into(),
            sha: "d".repeat(40),
            actor: "ada".into(),
            status: RunStatus::Waiting,
            conclusion: None,
            html_url: String::new(),
            created_at: 0,
            started_at: None,
            finished_at: None,
            updated_at: 0,
            debug_logging: false,
        };
        sim.put_run("acme/app", pend_run, vec![]).map_err(|e| e.to_string())?;
        for i in 0..SIM_ENVIRONMENTS {
            sim.put_pending_deployment(
                "acme/app",
                "pend-cap",
                PendingDeployment { environment_id: format!("e-{i}"), environment_name: format!("env-{i}"), wait_timer_minutes: 0, wait_timer_started_at: None, current_user_can_approve: true, reviewers: vec![] },
            )
            .map_err(|e| e.to_string())?;
        }
        assert!(matches!(
            sim.put_pending_deployment(
                "acme/app",
                "pend-cap",
                PendingDeployment { environment_id: "e-overflow".into(), environment_name: "overflow".into(), wait_timer_minutes: 0, wait_timer_started_at: None, current_user_can_approve: true, reviewers: vec![] },
            ),
            Err(Refusal::Full { what: "pending deployments", limit: SIM_ENVIRONMENTS })
        ));
        // Replacing existing e-0 while at capacity succeeds cleanly.
        sim.put_pending_deployment(
            "acme/app",
            "pend-cap",
            PendingDeployment { environment_id: "e-0".into(), environment_name: "env-0-updated".into(), wait_timer_minutes: 5, wait_timer_started_at: None, current_user_can_approve: true, reviewers: vec![] },
        )
        .map_err(|e| e.to_string())?;
        // Approve all SIM_ENVIRONMENTS gates plus 5 more to exercise FIFO eviction of reviewed_env_ids.
        for i in 0..SIM_ENVIRONMENTS {
            sim.set_run_status("acme/app", "pend-cap", RunStatus::Waiting, None).map_err(|e| e.to_string())?;
            futures::executor::block_on(sim.review_pending_deployment(
                "acme/app",
                "pend-cap",
                DeploymentReview { environment_ids: vec![format!("e-{i}")], decision: DeploymentDecision::Approved, comment: String::new(), actor: None },
            ))
            .map_err(|e| e.to_string())?;
        }
        for i in SIM_ENVIRONMENTS..(SIM_ENVIRONMENTS + 5) {
            sim.set_run_status("acme/app", "pend-cap", RunStatus::Waiting, None).map_err(|e| e.to_string())?;
            sim.put_pending_deployment(
                "acme/app",
                "pend-cap",
                PendingDeployment { environment_id: format!("e-{i}"), environment_name: format!("env-{i}"), wait_timer_minutes: 0, wait_timer_started_at: None, current_user_can_approve: true, reviewers: vec![] },
            )
            .map_err(|e| e.to_string())?;
            futures::executor::block_on(sim.review_pending_deployment(
                "acme/app",
                "pend-cap",
                DeploymentReview { environment_ids: vec![format!("e-{i}")], decision: DeploymentDecision::Approved, comment: String::new(), actor: None },
            ))
            .map_err(|e| e.to_string())?;
        }
        // e-0 was evicted from reviewed_env_ids so reviewing it again is NotFound (not stale Conflict),
        // while the most recent e-(SIM_ENVIRONMENTS+4) is still tracked as Conflict until rerun clears it.
        sim.set_run_status("acme/app", "pend-cap", RunStatus::Waiting, None).map_err(|e| e.to_string())?;
        assert!(matches!(
            futures::executor::block_on(sim.review_pending_deployment(
                "acme/app",
                "pend-cap",
                DeploymentReview { environment_ids: vec!["e-0".into()], decision: DeploymentDecision::Approved, comment: String::new(), actor: None },
            )),
            Err(Refusal::NotFound { .. })
        ));
        let newest_env = format!("e-{}", SIM_ENVIRONMENTS + 4);
        assert!(matches!(
            futures::executor::block_on(sim.review_pending_deployment(
                "acme/app",
                "pend-cap",
                DeploymentReview { environment_ids: vec![newest_env.clone()], decision: DeploymentDecision::Approved, comment: String::new(), actor: None },
            )),
            Err(Refusal::Conflict { .. })
        ));
        sim.set_run_status("acme/app", "pend-cap", RunStatus::Completed, Some(Conclusion::Success)).map_err(|e| e.to_string())?;
        futures::executor::block_on(sim.rerun("acme/app", "pend-cap", RerunRequest { scope: RerunScope::All, enable_debug_logging: false })).map_err(|e| e.to_string())?;
        assert!(matches!(
            futures::executor::block_on(sim.review_pending_deployment(
                "acme/app",
                "pend-cap",
                DeploymentReview { environment_ids: vec![newest_env], decision: DeploymentDecision::Approved, comment: String::new(), actor: None },
            )),
            Err(Refusal::NotFound { .. })
        ));

        // 3. SEALED_MAX accommodates a full 48 KiB LibSodium sealed secret (49,200 raw -> 65,600 b64) and rejects 65,601.
        let key = futures::executor::block_on(sim.get_secrets_public_key("acme/app", ConfigScope::Repository)).map_err(|e| e.to_string())?;
        let full_sealed_b64 = B64.encode(vec![0x5Au8; 49_200]);
        assert_eq!(full_sealed_b64.len(), SEALED_MAX);
        futures::executor::block_on(sim.upsert_secret("acme/app", ConfigScope::Repository, SealedSecret { name: "MAX_SECRET".into(), key_id: key.key_id.clone(), encrypted_value_b64: full_sealed_b64 }))
            .map_err(|e| e.to_string())?;
        let over_b64 = B64.encode(vec![0x5Au8; 49_203]);
        assert!(over_b64.len() > SEALED_MAX);
        assert!(matches!(
            futures::executor::block_on(sim.upsert_secret("acme/app", ConfigScope::Repository, SealedSecret { name: "OVER_SECRET".into(), key_id: key.key_id, encrypted_value_b64: over_b64 })),
            Err(Refusal::TooLarge { what: "sealed secret", limit }) if limit == SEALED_MAX as u64
        ));

        // 4. SIM_LOG_BYTES total byte cap enforced and reclaimed when rerun resets the job.
        let j1 = sample_job("log-run", "log-j1", "a", RunStatus::Completed, Some(Conclusion::Failure), vec![]);
        let j2 = sample_job("log-run", "log-j2", "b", RunStatus::Completed, Some(Conclusion::Success), vec![]);
        let log_run = Run {
            external_id: "log-run".into(),
            number: 101,
            attempt: 1,
            workflow_id: "wf-1".into(),
            workflow_name: "CI".into(),
            workflow_path: ".github/workflows/ci.yml".into(),
            display_title: None,
            event: "push".into(),
            branch: "main".into(),
            sha: "e".repeat(40),
            actor: "ada".into(),
            status: RunStatus::Completed,
            conclusion: Some(Conclusion::Failure),
            html_url: String::new(),
            created_at: 0,
            started_at: None,
            finished_at: Some(1),
            updated_at: 1,
            debug_logging: false,
        };
        sim.put_run("acme/app", log_run, vec![j1, j2]).map_err(|e| e.to_string())?;
        sim.set_job_raw_log("acme/app", "log-j1", "a".repeat(SIM_LOG_BYTES)).map_err(|e| e.to_string())?;
        assert!(matches!(sim.set_job_raw_log("acme/app", "log-j2", "x".into()), Err(Refusal::Full { what: "job log bytes", limit: SIM_LOG_BYTES })));
        futures::executor::block_on(sim.rerun("acme/app", "log-run", RerunRequest { scope: RerunScope::Failed, enable_debug_logging: false })).map_err(|e| e.to_string())?;
        sim.set_job_raw_log("acme/app", "log-j2", "reclaimed".into()).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// CI-W1-A regressions: `u64::MAX` run ID wrap without infinite loop, `put_run` `attempt: 0`
    /// normalization, `parse_job_logs` multi-group empty steps + duplicate step names + mid-file BOM,
    /// and exact workflow path targeting without cross-directory basename misrouting.
    #[test]
    fn ci_w1_a_regressions_u64_max_attempt_zero_log_slicing_and_workflow_paths() -> Result<(), String> {
        let sim = SimCiProvider::new();
        sim.add_repo("acme/app").map_err(|e| e.to_string())?;
        sim.put_workflow(
            "acme/app",
            Workflow { external_id: "wf-gha".into(), name: "GHA CI".into(), path: ".github/workflows/ci.yml".into(), state: WorkflowState::Active, html_url: String::new(), created_at: 0, updated_at: 0 },
        )
        .map_err(|e| e.to_string())?;
        sim.put_workflow(
            "acme/app",
            Workflow { external_id: "wf-kiln".into(), name: "Kiln CI".into(), path: ".kiln/ci.yml".into(), state: WorkflowState::Active, html_url: String::new(), created_at: 0, updated_at: 0 },
        )
        .map_err(|e| e.to_string())?;

        // 1. u64::MAX seeded run ID wraps cleanly on workflow_dispatch without spinning.
        let max_run = Run {
            external_id: u64::MAX.to_string(),
            number: 1,
            attempt: 1,
            workflow_id: "wf-gha".into(),
            workflow_name: "GHA CI".into(),
            workflow_path: ".github/workflows/ci.yml".into(),
            display_title: None,
            event: "push".into(),
            branch: "main".into(),
            sha: "1".repeat(40),
            actor: "ada".into(),
            status: RunStatus::Completed,
            conclusion: Some(Conclusion::Success),
            html_url: String::new(),
            created_at: 0,
            started_at: None,
            finished_at: Some(1),
            updated_at: 1,
            debug_logging: false,
        };
        sim.put_run("acme/app", max_run, vec![]).map_err(|e| e.to_string())?;
        let dispatched = futures::executor::block_on(sim.workflow_dispatch("acme/app", WorkflowDispatch { workflow: ".github/workflows/ci.yml".into(), git_ref: "main".into(), inputs: BTreeMap::new() }))
            .map_err(|e| e.to_string())?;
        assert_eq!(dispatched.external_id, "1");

        // 2. put_run with attempt == 0 normalizes run.attempt to 1 for list_jobs/set_job_status/cancel/rerun.
        let zero_job = sample_job("att-zero", "jz-1", "build", RunStatus::Running, None, vec![]);
        let zero_run = Run {
            external_id: "att-zero".into(),
            number: 2,
            attempt: 0,
            workflow_id: "wf-kiln".into(),
            workflow_name: "Kiln CI".into(),
            workflow_path: ".kiln/ci.yml".into(),
            display_title: None,
            event: "push".into(),
            branch: "main".into(),
            sha: "2".repeat(40),
            actor: "ada".into(),
            status: RunStatus::Running,
            conclusion: None,
            html_url: String::new(),
            created_at: 0,
            started_at: None,
            finished_at: None,
            updated_at: 0,
            debug_logging: false,
        };
        sim.put_run("acme/app", zero_run, vec![zero_job]).map_err(|e| e.to_string())?;
        let (got_run, _) = futures::executor::block_on(sim.get_run("acme/app", "att-zero", IfNoneMatch::NONE)).map_err(|e| e.to_string())?.into_fresh().ok_or("expected run")?;
        assert_eq!(got_run.attempt, 1);
        let (got_jobs, _) = futures::executor::block_on(sim.list_jobs("acme/app", "att-zero", None, PageQuery::default(), IfNoneMatch::NONE)).map_err(|e| e.to_string())?.into_fresh().ok_or("expected jobs")?;
        assert_eq!(got_jobs.items.len(), 1);
        sim.set_job_status("acme/app", "att-zero", "jz-1", RunStatus::Running, None, vec![]).map_err(|e| e.to_string())?;
        assert_eq!(futures::executor::block_on(sim.cancel_run("acme/app", "att-zero", false)).map_err(|e| e.to_string())?, CancelOutcome::Accepted);
        let reran = futures::executor::block_on(sim.rerun("acme/app", "att-zero", RerunRequest { scope: RerunScope::All, enable_debug_logging: false })).map_err(|e| e.to_string())?;
        assert_eq!(reran.attempt, 2);

        // 3. Exact workflow path targeting vs wrong directory path & list_runs filtering.
        futures::executor::block_on(sim.set_workflow_enabled("acme/app", ".kiln/ci.yml", false)).map_err(|e| e.to_string())?;
        let (wfs, _) = futures::executor::block_on(sim.list_workflows("acme/app", PageQuery::default(), IfNoneMatch::NONE)).map_err(|e| e.to_string())?.into_fresh().ok_or("expected wfs")?;
        assert_eq!(wfs.items.iter().find(|w| w.external_id == "wf-kiln").map(|w| w.state), Some(WorkflowState::DisabledManually));
        assert_eq!(wfs.items.iter().find(|w| w.external_id == "wf-gha").map(|w| w.state), Some(WorkflowState::Active));
        assert!(matches!(futures::executor::block_on(sim.set_workflow_enabled("acme/app", "wrong/dir/ci.yml", false)), Err(Refusal::NotFound { .. })));

        let (kiln_runs, _) = futures::executor::block_on(sim.list_runs("acme/app", RunFilter { workflow: Some(".kiln/ci.yml".into()), ..RunFilter::default() }, PageQuery::default(), IfNoneMatch::NONE))
            .map_err(|e| e.to_string())?
            .into_fresh()
            .ok_or("expected kiln runs")?;
        assert_eq!(kiln_runs.items.iter().map(|r| r.external_id.as_str()).collect::<Vec<_>>(), vec!["att-zero"]);
        let (wrong_runs, _) = futures::executor::block_on(sim.list_runs("acme/app", RunFilter { workflow: Some("wrong/dir/ci.yml".into()), ..RunFilter::default() }, PageQuery::default(), IfNoneMatch::NONE))
            .map_err(|e| e.to_string())?
            .into_fresh()
            .ok_or("expected wrong runs")?;
        assert!(wrong_runs.items.is_empty());

        // 4. parse_job_logs: multi-group empty-step slicing, nested group inside synthetic step, and mid-file BOM.
        let empty_job = sample_job("r-log", "j-empty", "empty", RunStatus::Completed, Some(Conclusion::Success), vec![]);
        let multi_raw = "2026-11-29T12:00:01Z ##[group]Setup\n\
                         2026-11-29T12:00:01Z ##[group]env\n\
                         2026-11-29T12:00:01Z KEY=val\n\
                         2026-11-29T12:00:01Z ##[endgroup]\n\
                         2026-11-29T12:00:02Z ##[endgroup]\n\
                         \u{feff}2026-11-29T12:00:03Z ##[group]Build\n\
                         \u{feff}2026-11-29T12:00:03.500Z compiled ok\n\
                         2026-11-29T12:00:04Z ##[endgroup]\n\
                         2026-11-29T12:00:05Z ##[group]Cleanup\n\
                         2026-11-29T12:00:05Z done\n\
                         2026-11-29T12:00:06Z ##[endgroup]\n";
        let synth = parse_job_logs(&empty_job, multi_raw);
        assert_eq!(synth.steps.iter().map(|s| (s.step_number, s.step_name.as_str())).collect::<Vec<_>>(), vec![(1, "Setup"), (2, "Build"), (3, "Cleanup")]);
        assert_eq!(synth.steps.first().map(|s| s.lines.len()), Some(3));
        assert_eq!(
            synth.steps.get(1).and_then(|s| s.lines.first()).map(|l| (l.timestamp.as_deref(), l.text.as_str())),
            Some((Some("2026-11-29T12:00:03.500Z"), "compiled ok"))
        );
        assert_eq!(synth.steps.get(2).and_then(|s| s.lines.first()).map(|l| l.text.as_str()), Some("done"));

        // 5. parse_job_logs: duplicate step names map sequentially to their respective step slots.
        let dup_job = sample_job(
            "r-dup",
            "j-dup",
            "dup",
            RunStatus::Completed,
            Some(Conclusion::Success),
            vec![
                Step { number: 1, name: "Test".into(), status: RunStatus::Completed, conclusion: Some(Conclusion::Success), started_at: Some(1), finished_at: Some(2) },
                Step { number: 2, name: "Build".into(), status: RunStatus::Completed, conclusion: Some(Conclusion::Success), started_at: Some(2), finished_at: Some(3) },
                Step { number: 3, name: "Test".into(), status: RunStatus::Completed, conclusion: Some(Conclusion::Success), started_at: Some(3), finished_at: Some(4) },
            ],
        );
        let dup_raw = "2026-11-29T12:00:01Z ##[group]Test\n\
                       2026-11-29T12:00:01Z unit tests\n\
                       2026-11-29T12:00:02Z ##[endgroup]\n\
                       2026-11-29T12:00:02Z ##[group]Build\n\
                       2026-11-29T12:00:02Z built\n\
                       2026-11-29T12:00:03Z ##[endgroup]\n\
                       2026-11-29T12:00:03Z ##[group]Test\n\
                       2026-11-29T12:00:03Z integration tests\n\
                       2026-11-29T12:00:04Z ##[endgroup]\n";
        let dup_logs = parse_job_logs(&dup_job, dup_raw);
        assert_eq!(dup_logs.steps.first().and_then(|s| s.lines.first()).map(|l| l.text.as_str()), Some("unit tests"));
        assert_eq!(dup_logs.steps.get(1).and_then(|s| s.lines.first()).map(|l| l.text.as_str()), Some("built"));
        assert_eq!(dup_logs.steps.get(2).and_then(|s| s.lines.first()).map(|l| l.text.as_str()), Some("integration tests"));
        Ok(())
    }
}
