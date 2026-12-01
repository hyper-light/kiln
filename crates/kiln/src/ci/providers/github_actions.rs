//! GitHub Actions CI provider implementing [`kiln_seams::ci_provider::CiProvider`] on GitHub
//! REST API `2026-03-10` (AD-4; docs/ci.md W23-R03).
//!
//! - **Unified `2026-03-10` HTTP client:** sends `X-GitHub-Api-Version: 2026-03-10`, supports
//!   `If-None-Match` conditional `304 Not Modified` reads (free against rate limits), RFC 8288
//!   `Link` cursor pagination with same-origin validation, `X-RateLimit-Remaining` / `Retry-After`
//!   backoff, graceful `PermissionDenied` diagnostics for older App installs lacking optional
//!   permissions, and streaming `302` redirects (stripping `Authorization` + strict HTTPS host
//!   allowlist — zero multi-GiB RAM buffering).
//! - **Per-project credentials:** works with GitHub App installations AND per-project PAT / OAuth
//!   credentials (no global per-runner gate), plus user OAuth/PAT tokens for required human
//!   deployment reviewers.
//! - **All 18 UI-driven operations:** workflows (+ enable/disable), `workflow_dispatch` (`200 OK`
//!   immediate run creation + `204` fallback), `repository_dispatch`, runs/jobs/steps with live
//!   WS events, per-step parsed logs with ISO timestamps & `/times`, cancel & force-cancel, rerun
//!   (all/failed/single-job via `jobs.key` -> `external_id` + `enable_debug_logging`), streamed
//!   artifact download & delete, caches list/usage/delete, pending deployments & approvals,
//!   normalized environments (1-call list, zero N+1), and repo/env Secrets (offline LibSodium
//!   `crypto_box_seal`) & Variables CRUD.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::anyhow;
use bytes::Bytes;
use futures::future::BoxFuture;
use kiln_seams::ci_provider::{
    Artifact, ArtifactStream, BranchPolicy, CHUNK_MAX, CacheEntry, CacheFilter, CacheUsage, CancelOutcome, CiProvider, Conclusion, Conditional, ConfigScope, DeploymentDecision, DeploymentReview,
    DeploymentSummary, DispatchedRun, Environment, EnvironmentProtection, IfNoneMatch, Job, JobLogs, LOG_MAX, Page, PageQuery, PendingDeployment, Refusal, RepositoryDispatch, RerunOutcome,
    RerunRequest, RerunScope, ReviewedDeployment, Run, RunFilter, RunStatus, SealedSecret, SecretMeta, SecretsPublicKey, Step, UpsertVariable, Variable, Workflow, WorkflowDispatch, WorkflowState,
    check_config_name, check_page, check_repo, check_sealed_secret, parse_job_logs,
};
use parking_lot::Mutex;
use rusqlite::{OptionalExtension as _, params};
use serde_json::{Value, json};

use super::{ExtJob, ExtRun, ExtStep, GITHUB_ACTIONS, kiln_status, unix};
use crate::githost::github::{self, API_VERSION};
use crate::http::client::{Method, Response as HttpResponse};
use crate::hub::Hub;
use crate::store::Repo;

/// Actor token resolver for user-scoped calls such as pending deployment approvals.
pub type ActorTokens = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Which credential actually authenticated a GitHub API request (AD-4 security: prevents false
/// `"as": "person"` reporting when falling back to App or PAT credentials).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TokenSource {
    Person,
    App,
    Pat,
}

impl TokenSource {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::App => "app",
            Self::Pat => "pat",
        }
    }
}

enum AuthSource {
    Hub { hub: Arc<Hub>, repo: Repo },
    Static { token: String, source: TokenSource, actors: Option<ActorTokens> },
}

#[derive(Default, Clone)]
struct RateState {
    remaining: Option<u32>,
    reset_unix: Option<u64>,
    backoff_until_ms: u64,
    last_touched_ms: u64,
}

const MAX_RATE_BUCKETS: usize = 512;
const MAX_POLL_ETAGS: usize = 4096;
const MAX_REDIRECT_HOPS: usize = 3;

fn rate_buckets() -> &'static Mutex<HashMap<String, RateState>> {
    static C: OnceLock<Mutex<HashMap<String, RateState>>> = OnceLock::new();
    C.get_or_init(Default::default)
}

#[derive(Clone, Copy)]
enum Endpoint<'a> {
    Path(&'a str),
    Cursor(&'a str),
}

struct ApiReply {
    status: u16,
    body: Value,
    etag: Option<String>,
    next_cursor: Option<String>,
    accepted_perms: Option<String>,
}

/// Production [`CiProvider`] adapter speaking GitHub Actions REST API `2026-03-10`.
pub struct GitHubActionsProvider {
    api: String,
    web: String,
    auth: AuthSource,
    reach: crate::http::io::Reach,
    rate_key: String,
}

impl GitHubActionsProvider {
    /// Builds a provider bound to a kiln [`Hub`] and project [`Repo`], resolving GitHub App,
    /// per-project PAT secret, `[gitops] github_token_file`, or the authenticated actor's own
    /// OAuth credential on demand, enforcing the server's SSRF [`crate::http::io::Reach`] policy.
    pub fn for_repo(hub: Arc<Hub>, repo: Repo, api: String, web: String) -> Self {
        let api = api.trim_end_matches('/').to_owned();
        let web = web.trim_end_matches('/').to_owned();
        let reach = hub.cfg.ci.reach();
        let rate_key = format!("repo:{}:{api}", repo.id);
        Self {
            api,
            web,
            auth: AuthSource::Hub { hub, repo },
            reach,
            rate_key,
        }
    }

    /// Builds a standalone provider targeting `api` with a static bearer token and strict
    /// public-only SSRF [`crate::http::io::Reach`] policy.
    pub fn with_token(api: impl Into<String>, web: impl Into<String>, token: impl Into<String>) -> Self {
        Self::with_token_reaching(api, web, token, TokenSource::Pat, crate::http::io::Reach::default(), "static".to_owned())
    }

    fn with_token_reaching(api: impl Into<String>, web: impl Into<String>, token: impl Into<String>, source: TokenSource, reach: crate::http::io::Reach, scope: String) -> Self {
        let api = api.into().trim_end_matches('/').to_owned();
        let web = web.into().trim_end_matches('/').to_owned();
        let rate_key = format!("{scope}:{api}");
        Self {
            api,
            web,
            auth: AuthSource::Static { token: token.into(), source, actors: None },
            reach,
            rate_key,
        }
    }

    /// Test-only helper allowing loopback mock servers (`127.0.0.1`, `::1`, `localhost`) through
    /// the SSRF policy.
    #[cfg(test)]
    pub fn allow_loopback_for_test(mut self) -> Self {
        self.reach.allow.extend(["127.0.0.1".to_owned(), "::1".to_owned(), "localhost".to_owned()]);
        self
    }

    /// Attaches a per-actor token lookup (e.g. user OAuth/PAT tokens for deployment approvals).
    pub fn with_actor_tokens(mut self, f: impl Fn(&str) -> Option<String> + Send + Sync + 'static) -> Self {
        if let AuthSource::Static { actors, .. } = &mut self.auth {
            *actors = Some(Arc::new(f));
        }
        self
    }

    fn now_ms() -> u64 {
        SystemTime::now().duration_since(UNIX_EPOCH).ok().and_then(|d| u64::try_from(d.as_millis()).ok()).unwrap_or(0)
    }

    fn now_unix() -> u64 {
        Self::now_ms() / 1000
    }

    /// Resolves a bearer token and its [`TokenSource`] for `repo` with optional GitHub App `perms`
    /// and optional authenticated `actor` (whose OWN personal OAuth token is used when present).
    async fn resolve_token(&self, repo: &str, perms: &[(&str, &str)], actor: Option<&str>, required_scope: &str) -> Result<(String, TokenSource), Refusal> {
        match &self.auth {
            AuthSource::Static { token, source, actors } => {
                if let (Some(a), Some(lookup)) = (actor, actors.as_ref())
                    && let Some(t) = lookup(a)
                {
                    return Ok((t, TokenSource::Person));
                }
                if token.trim().is_empty() {
                    return Err(Refusal::PermissionDenied { scope: required_scope.to_owned() });
                }
                Ok((token.clone(), *source))
            }
            AuthSource::Hub { hub, repo: r } => resolve_hub_token(hub, r, repo, &self.web, perms, actor, required_scope).await,
        }
    }

    fn check_rate_limit(&self, conditional: bool) -> Result<(), Refusal> {
        let now_ms = Self::now_ms();
        let now_s = now_ms / 1000;
        let buckets = rate_buckets().lock();
        let Some(g) = buckets.get(&self.rate_key) else { return Ok(()) };
        if g.backoff_until_ms > now_ms {
            return Err(Refusal::RateLimited { retry_after_ms: g.backoff_until_ms.saturating_sub(now_ms).max(1) });
        }
        if !conditional
            && g.remaining == Some(0)
            && let Some(reset) = g.reset_unix
            && reset > now_s
        {
            return Err(Refusal::RateLimited { retry_after_ms: reset.saturating_sub(now_s).saturating_mul(1000).max(1000) });
        }
        Ok(())
    }

    fn record_rate(&self, resp: &HttpResponse) -> (Option<u32>, Option<u64>, Option<u64>) {
        let remaining = resp.header("x-ratelimit-remaining").and_then(|v| v.trim().parse::<u32>().ok());
        let reset = resp.header("x-ratelimit-reset").and_then(|v| v.trim().parse::<u64>().ok());
        let retry_after = resp.header("retry-after").and_then(|v| v.trim().parse::<u64>().ok());
        let now_ms = Self::now_ms();
        let mut buckets = rate_buckets().lock();
        if !buckets.contains_key(&self.rate_key) && buckets.len() >= MAX_RATE_BUCKETS {
            evict_oldest_rate(&mut buckets);
        }
        let g = buckets.entry(self.rate_key.clone()).or_default();
        g.last_touched_ms = now_ms;
        if let Some(rem) = remaining {
            g.remaining = Some(rem);
        }
        if let Some(rst) = reset {
            g.reset_unix = Some(rst);
        }
        if let Some(ra) = retry_after {
            let until = now_ms.saturating_add(ra.saturating_mul(1000));
            if until > g.backoff_until_ms {
                g.backoff_until_ms = until;
            }
        }
        (remaining, reset, retry_after)
    }

    fn record_backoff(&self, retry_after_ms: u64) {
        let now_ms = Self::now_ms();
        let until = now_ms.saturating_add(retry_after_ms);
        let mut buckets = rate_buckets().lock();
        if !buckets.contains_key(&self.rate_key) && buckets.len() >= MAX_RATE_BUCKETS {
            evict_oldest_rate(&mut buckets);
        }
        let g = buckets.entry(self.rate_key.clone()).or_default();
        g.last_touched_ms = now_ms;
        if until > g.backoff_until_ms {
            g.backoff_until_ms = until;
        }
    }

    fn full_url(&self, ep: Endpoint<'_>) -> Result<String, Refusal> {
        match ep {
            Endpoint::Cursor(cursor) => {
                if !(cursor.starts_with("https://") || cursor.starts_with("http://")) || !same_api_scope(&self.api, cursor) {
                    return Err(Refusal::Invalid {
                        what: "pagination cursor",
                        why: "cursor URL must be an absolute URL matching the configured GitHub API origin and path prefix".into(),
                    });
                }
                Ok(cursor.to_owned())
            }
            Endpoint::Path(path) => {
                if !path.starts_with('/') || path.starts_with("//") {
                    return Err(Refusal::Invalid { what: "path", why: "relative API path must start with a single `/`".into() });
                }
                Ok(format!("{}{path}", self.api))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_json(
        &self,
        repo: &str,
        method: Method,
        ep: Endpoint<'_>,
        perms: &[(&str, &str)],
        actor: Option<&str>,
        body: Option<&Value>,
        if_none_match: &IfNoneMatch,
        required_scope: &str,
    ) -> Result<ApiReply, Refusal> {
        let etag_in = if_none_match.as_deref().filter(|t| !t.is_empty());
        self.check_rate_limit(etag_in.is_some())?;
        let (token, _) = self.resolve_token(repo, perms, actor, required_scope).await?;
        let url = self.full_url(ep)?;
        let client = crate::http::client::github().map_err(|e| Refusal::Unavailable(format!("{e:#}")))?;
        let mut req = client
            .request(method, &url)
            .reaching(&self.reach)
            .bearer(&token)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", API_VERSION)
            .header("User-Agent", "kiln")
            .timeout(Duration::from_secs(30));
        if let Some(tag) = etag_in {
            req = req.header("If-None-Match", tag);
        }
        if let Some(b) = body {
            req = req.json(b);
        }
        let resp = req.send().await.map_err(|e| Refusal::Unavailable(format!("GitHub {url}: {e:#}")))?;
        let status = resp.status();
        let (remaining, reset, retry_after) = self.record_rate(&resp);
        let etag = resp.header("etag").map(str::to_owned);
        let next_cursor = resp.header("link").and_then(|l| parse_link_next(l, &self.api));
        let accepted_perms = resp
            .header("x-accepted-github-permissions")
            .or_else(|| resp.header("x-accepted-oauth-scopes"))
            .map(str::to_owned);
        let bytes = resp.bytes(32 << 20).await.map_err(|e| Refusal::Unavailable(format!("GitHub {url}: {e:#}")))?;
        let parsed = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
        };
        let msg = github::said(&parsed);
        let is_rate_limited = status == 429 || (status == 403 && (remaining == Some(0) || retry_after.is_some() || msg.to_ascii_lowercase().contains("rate limit")));
        if is_rate_limited {
            let now_s = Self::now_unix();
            let retry_after_ms = retry_after
                .map(|s| s.saturating_mul(1000))
                .or_else(|| reset.map(|r| r.saturating_sub(now_s).saturating_mul(1000)))
                .unwrap_or(60_000)
                .max(1000);
            self.record_backoff(retry_after_ms);
            return Err(Refusal::RateLimited { retry_after_ms });
        }
        Ok(ApiReply { status, body: parsed, etag, next_cursor, accepted_perms })
    }

    fn map_error(&self, what: &str, reply: &ApiReply, required_scope: &str) -> Refusal {
        let said = github::said(&reply.body);
        match reply.status {
            401 | 403 => {
                let scope = reply
                    .accepted_perms
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map_or_else(|| required_scope.to_owned(), str::to_owned);
                let detail = if said.is_empty() { scope } else { format!("{scope} ({said})") };
                Refusal::PermissionDenied { scope: detail }
            }
            404 => Refusal::NotFound { what: format!("{what}: {said}") },
            409 => Refusal::Conflict { why: format!("{what}: {said}") },
            400 | 422 => Refusal::Invalid { what: "request", why: format!("{what}: {said}") },
            st => Refusal::Unavailable(format!("{what}: GitHub answered {st}: {said}")),
        }
    }

    /// Sends an authenticated GET to a GitHub download endpoint (artifact zip or job logs),
    /// follows up to 3 validated HTTPS redirects while stripping `Authorization`/`Cookie` and
    /// enforcing SSRF [`crate::http::io::Reach`], and returns the streaming HTTP response without
    /// buffering the body in RAM.
    async fn open_redirected_stream(&self, repo: &str, path: &str, required_scope: &str) -> Result<HttpResponse, Refusal> {
        self.check_rate_limit(false)?;
        let (token, _) = self.resolve_token(repo, &[("actions", "read"), ("metadata", "read")], None, required_scope).await?;
        let url = self.full_url(Endpoint::Path(path))?;
        let client = crate::http::client::github().map_err(|e| Refusal::Unavailable(format!("{e:#}")))?;
        let mut resp = client
            .request(Method::Get, &url)
            .reaching(&self.reach)
            .bearer(&token)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", API_VERSION)
            .header("User-Agent", "kiln")
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .map_err(|e| Refusal::Unavailable(format!("GitHub {url}: {e:#}")))?;
        let status = resp.status();
        let (remaining, reset, retry_after) = self.record_rate(&resp);
        if status == 429 || (status == 403 && (remaining == Some(0) || retry_after.is_some())) {
            let now_s = Self::now_unix();
            let retry_after_ms = retry_after
                .map(|s| s.saturating_mul(1000))
                .or_else(|| reset.map(|r| r.saturating_sub(now_s).saturating_mul(1000)))
                .unwrap_or(60_000)
                .max(1000);
            self.record_backoff(retry_after_ms);
            return Err(Refusal::RateLimited { retry_after_ms });
        }
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            for hop in 0..MAX_REDIRECT_HOPS {
                let location = resp
                    .header("location")
                    .map(str::to_owned)
                    .ok_or_else(|| Refusal::Unavailable("GitHub redirect response missing Location header".into()))?;
                let safe_target = validate_redirect_url(&self.api, &location)?;
                // Explicitly omit Authorization and Cookie headers on every redirected storage hop!
                resp = client
                    .request(Method::Get, &safe_target)
                    .reaching(&self.reach)
                    .header("User-Agent", "kiln")
                    .timeout(Duration::from_secs(120))
                    .send()
                    .await
                    .map_err(|e| Refusal::Unavailable(format!("redirected download: {e:#}")))?;
                let dl_status = resp.status();
                if matches!(dl_status, 301 | 302 | 303 | 307 | 308) {
                    if hop + 1 == MAX_REDIRECT_HOPS {
                        return Err(Refusal::Unavailable("redirected download exceeded maximum redirect hops".into()));
                    }
                    continue;
                }
                if dl_status == 404 || dl_status == 410 {
                    return Err(Refusal::NotFound { what: format!("download expired or missing ({dl_status})") });
                }
                if !resp.is_success() {
                    return Err(Refusal::Unavailable(format!("redirected download answered {dl_status}")));
                }
                return Ok(resp);
            }
        }
        if status == 200 {
            return Ok(resp);
        }
        let accepted_perms = resp.header("x-accepted-github-permissions").map(str::to_owned);
        let bytes = resp.bytes(64 << 10).await.unwrap_or_default();
        let body = serde_json::from_slice(&bytes).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        Err(self.map_error(path, &ApiReply { status, body, etag: None, next_cursor: None, accepted_perms }, required_scope))
    }

    async fn fetch_single_job(&self, repo: &str, job_id: &str) -> Result<Job, Refusal> {
        let jid = check_numeric_id("job_id", job_id)?;
        let reply = self
            .send_json(
                repo,
                Method::Get,
                Endpoint::Path(&format!("/repos/{repo}/actions/jobs/{jid}")),
                &[("actions", "read"), ("metadata", "read")],
                None,
                None,
                &IfNoneMatch::NONE,
                "actions:read",
            )
            .await?;
        if reply.status != 200 {
            return Err(self.map_error(&format!("job {job_id}"), &reply, "actions:read"));
        }
        Ok(parse_job(&reply.body))
    }
}

fn evict_oldest_rate(map: &mut HashMap<String, RateState>) {
    if let Some(oldest_key) = map.iter().min_by_key(|(_, v)| v.last_touched_ms).map(|(k, _)| k.clone()) {
        map.remove(&oldest_key);
    }
}

/// Bounded streaming artifact download backed directly by a [`HttpResponse`]. Never buffers the
/// whole archive in RAM.
struct HttpArtifactStream {
    resp: HttpResponse,
    size_hint: Option<u64>,
    content_type: Option<String>,
    pending: Bytes,
    done: bool,
}

impl HttpArtifactStream {
    fn new(resp: HttpResponse) -> Self {
        let size_hint = resp.header("content-length").and_then(|v| v.trim().parse::<u64>().ok());
        let content_type = resp.header("content-type").map(str::to_owned).or_else(|| Some("application/zip".to_owned()));
        Self { resp, size_hint, content_type, pending: Bytes::new(), done: false }
    }
}

impl ArtifactStream for HttpArtifactStream {
    fn size_hint(&self) -> Option<u64> {
        self.size_hint
    }

    fn content_type(&self) -> Option<&str> {
        self.content_type.as_deref()
    }

    fn next_chunk(&mut self, max_bytes: usize) -> BoxFuture<'_, Result<Option<Vec<u8>>, Refusal>> {
        Box::pin(async move {
            if max_bytes == 0 {
                return Err(Refusal::Invalid { what: "max_bytes", why: "must be at least 1".into() });
            }
            let cap = max_bytes.min(CHUNK_MAX);
            if !self.pending.is_empty() {
                let take = self.pending.len().min(cap);
                let chunk = self.pending.split_to(take);
                return Ok(Some(chunk.to_vec()));
            }
            if self.done {
                return Ok(None);
            }
            loop {
                match self.resp.chunk().await {
                    Ok(Some(b)) if b.is_empty() => continue,
                    Ok(Some(mut b)) => {
                        if b.len() > cap {
                            let head = b.split_to(cap);
                            self.pending = b;
                            return Ok(Some(head.to_vec()));
                        }
                        return Ok(Some(b.to_vec()));
                    }
                    Ok(None) => {
                        self.done = true;
                        return Ok(None);
                    }
                    Err(e) => {
                        self.done = true;
                        return Err(Refusal::Unavailable(format!("artifact stream error: {e:#}")));
                    }
                }
            }
        })
    }
}

impl CiProvider for GitHubActionsProvider {
    fn list_workflows<'a>(&'a self, repo: &'a str, page: PageQuery, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<Page<Workflow>>, Refusal>> {
        Box::pin(async move {
            check_repo(repo)?;
            let limit = check_page(&page)?;
            let default_path;
            let ep = match page.cursor.as_deref() {
                Some(c) => Endpoint::Cursor(c),
                None => {
                    default_path = format!("/repos/{repo}/actions/workflows?per_page={limit}");
                    Endpoint::Path(&default_path)
                }
            };
            let reply = self.send_json(repo, Method::Get, ep, &[("actions", "read"), ("metadata", "read")], None, None, &if_none_match, "actions:read").await?;
            if reply.status == 304 {
                return Ok(Conditional::NotModified);
            }
            if reply.status != 200 {
                return Err(self.map_error("workflows", &reply, "actions:read"));
            }
            let items = reply
                .body
                .get("workflows")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(parse_workflow)
                .collect();
            let total_count = reply.body.get("total_count").and_then(Value::as_u64);
            Ok(Conditional::Fresh { etag: reply.etag.unwrap_or_default(), value: Page { items, next_cursor: reply.next_cursor, total_count } })
        })
    }

    fn set_workflow_enabled<'a>(&'a self, repo: &'a str, workflow: &'a str, enabled: bool) -> BoxFuture<'a, Result<(), Refusal>> {
        Box::pin(async move {
            check_repo(repo)?;
            let wf = workflow_id_segment(workflow)?;
            let action = if enabled { "enable" } else { "disable" };
            let path = format!("/repos/{repo}/actions/workflows/{}/{action}", enc(wf));
            let reply = self
                .send_json(
                    repo,
                    Method::Put,
                    Endpoint::Path(&path),
                    &[("actions", "write"), ("metadata", "read")],
                    None,
                    None,
                    &IfNoneMatch::NONE,
                    "actions:write",
                )
                .await?;
            if matches!(reply.status, 200 | 204) {
                Ok(())
            } else {
                Err(self.map_error(&format!("{action} workflow {workflow}"), &reply, "actions:write"))
            }
        })
    }

    fn workflow_dispatch<'a>(&'a self, repo: &'a str, dispatch: WorkflowDispatch) -> BoxFuture<'a, Result<DispatchedRun, Refusal>> {
        Box::pin(async move {
            check_repo(repo)?;
            if dispatch.git_ref.trim().is_empty() {
                return Err(Refusal::Invalid { what: "git_ref", why: "must not be empty".into() });
            }
            let wf = workflow_id_segment(&dispatch.workflow)?;
            let body = json!({
                "ref": dispatch.git_ref,
                "inputs": dispatch.inputs,
                "return_run_details": true,
            });
            let path = format!("/repos/{repo}/actions/workflows/{}/dispatches", enc(wf));
            let reply = self
                .send_json(
                    repo,
                    Method::Post,
                    Endpoint::Path(&path),
                    &[("actions", "write"), ("metadata", "read")],
                    None,
                    Some(&body),
                    &IfNoneMatch::NONE,
                    "actions:write",
                )
                .await?;
            match reply.status {
                // GitHub REST API 2026-03-10 returns 200 OK with `{ workflow_run_id, run_url, html_url }`.
                200 | 201 => {
                    let external_id = id_string(reply.body.get("workflow_run_id").or_else(|| reply.body.get("id")));
                    let url = str_field(&reply.body, "run_url");
                    let html_url = str_field(&reply.body, "html_url");
                    Ok(DispatchedRun { external_id, url, html_url })
                }
                // Fallback for 204 No Content responses (older GHES or non-detail servers).
                204 => Ok(DispatchedRun { external_id: String::new(), url: String::new(), html_url: String::new() }),
                _ => Err(self.map_error(&format!("workflow_dispatch {}", dispatch.workflow), &reply, "actions:write")),
            }
        })
    }

    fn repository_dispatch<'a>(&'a self, repo: &'a str, dispatch: RepositoryDispatch) -> BoxFuture<'a, Result<(), Refusal>> {
        Box::pin(async move {
            check_repo(repo)?;
            if dispatch.event_type.trim().is_empty() || dispatch.event_type.len() > 100 {
                return Err(Refusal::Invalid { what: "event_type", why: "must be 1 to 100 bytes".into() });
            }
            let body = json!({
                "event_type": dispatch.event_type,
                "client_payload": dispatch.client_payload,
            });
            let path = format!("/repos/{repo}/dispatches");
            let reply = self
                .send_json(
                    repo,
                    Method::Post,
                    Endpoint::Path(&path),
                    &[("contents", "write"), ("metadata", "read")],
                    None,
                    Some(&body),
                    &IfNoneMatch::NONE,
                    "contents:write",
                )
                .await?;
            if matches!(reply.status, 200 | 204) {
                Ok(())
            } else {
                Err(self.map_error("repository_dispatch", &reply, "contents:write"))
            }
        })
    }

    fn list_runs<'a>(&'a self, repo: &'a str, filter: RunFilter, page: PageQuery, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<Page<Run>>, Refusal>> {
        Box::pin(async move {
            check_repo(repo)?;
            let limit = check_page(&page)?;
            let default_path;
            let ep = match page.cursor.as_deref() {
                Some(c) => Endpoint::Cursor(c),
                None => {
                    let base = match filter.workflow.as_deref().filter(|w| !w.is_empty()) {
                        Some(w) => format!("/repos/{repo}/actions/workflows/{}/runs", enc(workflow_id_segment(w)?)),
                        None => format!("/repos/{repo}/actions/runs"),
                    };
                    let mut qs = vec![format!("per_page={limit}")];
                    if let Some(b) = filter.branch.as_deref().filter(|s| !s.is_empty()) {
                        qs.push(format!("branch={}", enc(b)));
                    }
                    if let Some(e) = filter.event.as_deref().filter(|s| !s.is_empty()) {
                        qs.push(format!("event={}", enc(e)));
                    }
                    if let Some(a) = filter.actor.as_deref().filter(|s| !s.is_empty()) {
                        qs.push(format!("actor={}", enc(a)));
                    }
                    if let Some(st) = filter.status {
                        qs.push(format!("status={}", github_status_param(st)));
                    }
                    default_path = format!("{base}?{}", qs.join("&"));
                    Endpoint::Path(&default_path)
                }
            };
            let reply = self.send_json(repo, Method::Get, ep, &[("actions", "read"), ("metadata", "read")], None, None, &if_none_match, "actions:read").await?;
            if reply.status == 304 {
                return Ok(Conditional::NotModified);
            }
            if reply.status != 200 {
                return Err(self.map_error("workflow runs", &reply, "actions:read"));
            }
            let items = reply
                .body
                .get("workflow_runs")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(parse_run)
                .collect();
            let total_count = reply.body.get("total_count").and_then(Value::as_u64);
            Ok(Conditional::Fresh { etag: reply.etag.unwrap_or_default(), value: Page { items, next_cursor: reply.next_cursor, total_count } })
        })
    }

    fn get_run<'a>(&'a self, repo: &'a str, run_id: &'a str, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<Run>, Refusal>> {
        Box::pin(async move {
            check_repo(repo)?;
            let rid = check_numeric_id("run_id", run_id)?;
            let path = format!("/repos/{repo}/actions/runs/{rid}");
            let reply = self
                .send_json(
                    repo,
                    Method::Get,
                    Endpoint::Path(&path),
                    &[("actions", "read"), ("metadata", "read")],
                    None,
                    None,
                    &if_none_match,
                    "actions:read",
                )
                .await?;
            if reply.status == 304 {
                return Ok(Conditional::NotModified);
            }
            if reply.status != 200 {
                return Err(self.map_error(&format!("run {run_id}"), &reply, "actions:read"));
            }
            Ok(Conditional::Fresh { etag: reply.etag.unwrap_or_default(), value: parse_run(&reply.body) })
        })
    }

    fn list_jobs<'a>(&'a self, repo: &'a str, run_id: &'a str, attempt: Option<u32>, page: PageQuery, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<Page<Job>>, Refusal>> {
        Box::pin(async move {
            check_repo(repo)?;
            let rid = check_numeric_id("run_id", run_id)?;
            let limit = check_page(&page)?;
            let default_path;
            let ep = match page.cursor.as_deref() {
                Some(c) => Endpoint::Cursor(c),
                None => {
                    default_path = match attempt {
                        Some(a) => format!("/repos/{repo}/actions/runs/{rid}/attempts/{a}/jobs?per_page={limit}"),
                        None => format!("/repos/{repo}/actions/runs/{rid}/jobs?per_page={limit}"),
                    };
                    Endpoint::Path(&default_path)
                }
            };
            let reply = self.send_json(repo, Method::Get, ep, &[("actions", "read"), ("metadata", "read")], None, None, &if_none_match, "actions:read").await?;
            if reply.status == 304 {
                return Ok(Conditional::NotModified);
            }
            if reply.status != 200 {
                return Err(self.map_error(&format!("jobs of run {run_id}"), &reply, "actions:read"));
            }
            let items = reply.body.get("jobs").and_then(Value::as_array).into_iter().flatten().map(parse_job).collect();
            let total_count = reply.body.get("total_count").and_then(Value::as_u64);
            Ok(Conditional::Fresh { etag: reply.etag.unwrap_or_default(), value: Page { items, next_cursor: reply.next_cursor, total_count } })
        })
    }

    fn get_job_logs<'a>(&'a self, repo: &'a str, _run_id: Option<&'a str>, job_id: &'a str, step: Option<u32>) -> BoxFuture<'a, Result<JobLogs, Refusal>> {
        Box::pin(async move {
            check_repo(repo)?;
            let jid = check_numeric_id("job_id", job_id)?;
            let job = self.fetch_single_job(repo, jid).await?;
            let path = format!("/repos/{repo}/actions/jobs/{jid}/logs");
            let raw = match self.open_redirected_stream(repo, &path, "actions:read").await {
                Ok(mut resp) => {
                    // Read bounded up to LOG_MAX + 1 so `parse_job_logs` marks `truncated` cleanly
                    // without ever buffering unbounded responses in RAM.
                    let cap = LOG_MAX.saturating_add(1);
                    let mut buf = Vec::new();
                    while let Some(chunk) = resp.chunk().await.map_err(|e| Refusal::Unavailable(format!("log stream: {e:#}")))? {
                        let room = cap.saturating_sub(buf.len());
                        if room == 0 {
                            break;
                        }
                        let take = chunk.len().min(room);
                        buf.extend_from_slice(chunk.get(..take).unwrap_or_default());
                        if buf.len() >= cap {
                            break;
                        }
                    }
                    String::from_utf8_lossy(&buf).into_owned()
                }
                // Running/queued GitHub Actions jobs return 404 until log upload completes: return
                // live step metadata & `in_progress: true` rather than failing the log viewer!
                Err(Refusal::NotFound { .. }) if !job.status.is_terminal() => String::new(),
                Err(e) => return Err(e),
            };
            let mut parsed = parse_job_logs(&job, &raw);
            if let Some(want_step) = step {
                parsed.steps.retain(|s| s.step_number == want_step);
                if parsed.steps.is_empty() {
                    return Err(Refusal::NotFound { what: format!("step {want_step} of job {job_id}") });
                }
            }
            Ok(parsed)
        })
    }

    fn cancel_run<'a>(&'a self, repo: &'a str, run_id: &'a str, force: bool) -> BoxFuture<'a, Result<CancelOutcome, Refusal>> {
        Box::pin(async move {
            check_repo(repo)?;
            let rid = check_numeric_id("run_id", run_id)?;
            let endpoint = if force { "force-cancel" } else { "cancel" };
            let path = format!("/repos/{repo}/actions/runs/{rid}/{endpoint}");
            let reply = self
                .send_json(
                    repo,
                    Method::Post,
                    Endpoint::Path(&path),
                    &[("actions", "write"), ("metadata", "read")],
                    None,
                    Some(&json!({})),
                    &IfNoneMatch::NONE,
                    "actions:write",
                )
                .await?;
            match reply.status {
                200 | 202 => Ok(CancelOutcome::Accepted),
                409 => {
                    let msg = github::said(&reply.body).to_ascii_lowercase();
                    if msg.contains("completed") || msg.contains("cancelled") || msg.contains("canceled") || msg.contains("cannot cancel") {
                        Ok(CancelOutcome::AlreadyTerminal)
                    } else {
                        Err(Refusal::Conflict { why: format!("cancel run {run_id}: {}", github::said(&reply.body)) })
                    }
                }
                _ => Err(self.map_error(&format!("{endpoint} run {run_id}"), &reply, "actions:write")),
            }
        })
    }

    fn rerun<'a>(&'a self, repo: &'a str, run_id: &'a str, req: RerunRequest) -> BoxFuture<'a, Result<RerunOutcome, Refusal>> {
        Box::pin(async move {
            check_repo(repo)?;
            let rid = check_numeric_id("run_id", run_id)?;
            let path = match &req.scope {
                RerunScope::All => format!("/repos/{repo}/actions/runs/{rid}/rerun"),
                RerunScope::Failed => format!("/repos/{repo}/actions/runs/{rid}/rerun-failed-jobs"),
                RerunScope::Job { external_id } => {
                    let jid = check_numeric_id("job external_id", external_id)?;
                    format!("/repos/{repo}/actions/jobs/{jid}/rerun")
                }
            };
            let body = json!({ "enable_debug_logging": req.enable_debug_logging });
            let reply = self.send_json(repo, Method::Post, Endpoint::Path(&path), &[("actions", "write"), ("metadata", "read")], None, Some(&body), &IfNoneMatch::NONE, "actions:write").await?;
            match reply.status {
                200..=202 => {
                    let attempt = match self.get_run(repo, rid, IfNoneMatch::NONE).await {
                        Ok(Conditional::Fresh { value, .. }) => value.attempt,
                        _ => 2,
                    };
                    Ok(RerunOutcome { run_id: rid.to_owned(), attempt, already_in_progress: false })
                }
                403 | 409 if github::said(&reply.body).to_ascii_lowercase().contains("in progress") || github::said(&reply.body).to_ascii_lowercase().contains("already") => {
                    let attempt = match self.get_run(repo, rid, IfNoneMatch::NONE).await {
                        Ok(Conditional::Fresh { value, .. }) => value.attempt,
                        _ => 1,
                    };
                    Ok(RerunOutcome { run_id: rid.to_owned(), attempt, already_in_progress: true })
                }
                _ => Err(self.map_error(&format!("rerun {run_id}"), &reply, "actions:write")),
            }
        })
    }

    fn list_artifacts<'a>(&'a self, repo: &'a str, run_id: &'a str, page: PageQuery, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<Page<Artifact>>, Refusal>> {
        Box::pin(async move {
            check_repo(repo)?;
            let rid = check_numeric_id("run_id", run_id)?;
            let limit = check_page(&page)?;
            let default_path;
            let ep = match page.cursor.as_deref() {
                Some(c) => Endpoint::Cursor(c),
                None => {
                    default_path = format!("/repos/{repo}/actions/runs/{rid}/artifacts?per_page={limit}");
                    Endpoint::Path(&default_path)
                }
            };
            let reply = self.send_json(repo, Method::Get, ep, &[("actions", "read"), ("metadata", "read")], None, None, &if_none_match, "actions:read").await?;
            if reply.status == 304 {
                return Ok(Conditional::NotModified);
            }
            if reply.status != 200 {
                return Err(self.map_error(&format!("artifacts of run {run_id}"), &reply, "actions:read"));
            }
            // GitHub REST API 2026-03-10 omits expired artifacts; filter defensively as well.
            let items: Vec<Artifact> = reply
                .body
                .get("artifacts")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|a| parse_artifact(a, rid))
                .filter(|a| !a.expired)
                .collect();
            let total_count = reply.body.get("total_count").and_then(Value::as_u64);
            Ok(Conditional::Fresh { etag: reply.etag.unwrap_or_default(), value: Page { items, next_cursor: reply.next_cursor, total_count } })
        })
    }

    fn download_artifact<'a>(&'a self, repo: &'a str, artifact_id: &'a str) -> BoxFuture<'a, Result<Box<dyn ArtifactStream>, Refusal>> {
        Box::pin(async move {
            check_repo(repo)?;
            let aid = check_numeric_id("artifact_id", artifact_id)?;
            let resp = self.open_redirected_stream(repo, &format!("/repos/{repo}/actions/artifacts/{aid}/zip"), "actions:read").await?;
            Ok(Box::new(HttpArtifactStream::new(resp)) as Box<dyn ArtifactStream>)
        })
    }

    fn delete_artifact<'a>(&'a self, repo: &'a str, artifact_id: &'a str) -> BoxFuture<'a, Result<(), Refusal>> {
        Box::pin(async move {
            check_repo(repo)?;
            let aid = check_numeric_id("artifact_id", artifact_id)?;
            let path = format!("/repos/{repo}/actions/artifacts/{aid}");
            let reply = self
                .send_json(
                    repo,
                    Method::Delete,
                    Endpoint::Path(&path),
                    &[("actions", "write"), ("metadata", "read")],
                    None,
                    None,
                    &IfNoneMatch::NONE,
                    "actions:write",
                )
                .await?;
            if matches!(reply.status, 200 | 204) {
                Ok(())
            } else {
                Err(self.map_error(&format!("delete artifact {artifact_id}"), &reply, "actions:write"))
            }
        })
    }

    fn list_caches<'a>(&'a self, repo: &'a str, filter: CacheFilter, page: PageQuery, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<Page<CacheEntry>>, Refusal>> {
        Box::pin(async move {
            check_repo(repo)?;
            let limit = check_page(&page)?;
            let default_path;
            let ep = match page.cursor.as_deref() {
                Some(c) => Endpoint::Cursor(c),
                None => {
                    let mut qs = vec![format!("per_page={limit}")];
                    if let Some(k) = filter.key.as_deref().filter(|s| !s.is_empty()) {
                        qs.push(format!("key={}", enc(k)));
                    }
                    if let Some(r) = filter.git_ref.as_deref().filter(|s| !s.is_empty()) {
                        qs.push(format!("ref={}", enc(r)));
                    }
                    default_path = format!("/repos/{repo}/actions/caches?{}", qs.join("&"));
                    Endpoint::Path(&default_path)
                }
            };
            let reply = self.send_json(repo, Method::Get, ep, &[("actions", "read"), ("metadata", "read")], None, None, &if_none_match, "actions:read").await?;
            if reply.status == 304 {
                return Ok(Conditional::NotModified);
            }
            if reply.status != 200 {
                return Err(self.map_error("caches", &reply, "actions:read"));
            }
            let items = reply.body.get("actions_caches").and_then(Value::as_array).into_iter().flatten().map(parse_cache).collect();
            let total_count = reply.body.get("total_count").and_then(Value::as_u64);
            Ok(Conditional::Fresh { etag: reply.etag.unwrap_or_default(), value: Page { items, next_cursor: reply.next_cursor, total_count } })
        })
    }

    fn cache_usage<'a>(&'a self, repo: &'a str, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<CacheUsage>, Refusal>> {
        Box::pin(async move {
            check_repo(repo)?;
            let path = format!("/repos/{repo}/actions/cache/usage");
            let reply = self
                .send_json(
                    repo,
                    Method::Get,
                    Endpoint::Path(&path),
                    &[("actions", "read"), ("metadata", "read")],
                    None,
                    None,
                    &if_none_match,
                    "actions:read",
                )
                .await?;
            if reply.status == 304 {
                return Ok(Conditional::NotModified);
            }
            if reply.status != 200 {
                return Err(self.map_error("cache usage", &reply, "actions:read"));
            }
            Ok(Conditional::Fresh {
                etag: reply.etag.unwrap_or_default(),
                value: CacheUsage {
                    active_caches_count: reply.body.get("active_caches_count").and_then(Value::as_u64).unwrap_or(0),
                    active_caches_size_bytes: reply.body.get("active_caches_size_in_bytes").and_then(Value::as_u64).unwrap_or(0),
                },
            })
        })
    }

    fn delete_cache<'a>(&'a self, repo: &'a str, cache_id: &'a str) -> BoxFuture<'a, Result<(), Refusal>> {
        Box::pin(async move {
            check_repo(repo)?;
            let cid = check_numeric_id("cache_id", cache_id)?;
            let path = format!("/repos/{repo}/actions/caches/{cid}");
            let reply = self
                .send_json(
                    repo,
                    Method::Delete,
                    Endpoint::Path(&path),
                    &[("actions", "write"), ("metadata", "read")],
                    None,
                    None,
                    &IfNoneMatch::NONE,
                    "actions:write",
                )
                .await?;
            if matches!(reply.status, 200 | 204) {
                Ok(())
            } else {
                Err(self.map_error(&format!("delete cache {cache_id}"), &reply, "actions:write"))
            }
        })
    }

    fn list_pending_deployments<'a>(&'a self, repo: &'a str, run_id: &'a str, actor: Option<&'a str>) -> BoxFuture<'a, Result<Vec<PendingDeployment>, Refusal>> {
        Box::pin(async move {
            check_repo(repo)?;
            let rid = check_numeric_id("run_id", run_id)?;
            let path = format!("/repos/{repo}/actions/runs/{rid}/pending_deployments");
            let reply = self
                .send_json(
                    repo,
                    Method::Get,
                    Endpoint::Path(&path),
                    &[("actions", "read"), ("deployments", "read"), ("metadata", "read")],
                    actor,
                    None,
                    &IfNoneMatch::NONE,
                    "actions:read",
                )
                .await?;
            if reply.status != 200 {
                return Err(self.map_error(&format!("pending deployments for run {run_id}"), &reply, "actions:read"));
            }
            let out = reply.body.as_array().into_iter().flatten().map(parse_pending_deployment).collect();
            Ok(out)
        })
    }

    fn review_pending_deployment<'a>(&'a self, repo: &'a str, run_id: &'a str, review: DeploymentReview) -> BoxFuture<'a, Result<Vec<ReviewedDeployment>, Refusal>> {
        Box::pin(async move {
            check_repo(repo)?;
            let rid = check_numeric_id("run_id", run_id)?;
            if review.environment_ids.is_empty() {
                return Err(Refusal::Invalid { what: "environment_ids", why: "must name at least one environment id".into() });
            }
            let mut env_ids: Vec<Value> = Vec::with_capacity(review.environment_ids.len());
            for id in &review.environment_ids {
                let checked = check_numeric_id("environment_id", id)?;
                let num = checked.parse::<u64>().map_err(|_| Refusal::Invalid { what: "environment_id", why: "must be a positive integer".into() })?;
                env_ids.push(Value::from(num));
            }
            let state = match review.decision {
                DeploymentDecision::Approved => "approved",
                DeploymentDecision::Rejected => "rejected",
            };
            let body = json!({
                "environment_ids": env_ids,
                "state": state,
                "comment": review.comment,
            });
            let path = format!("/repos/{repo}/actions/runs/{rid}/pending_deployments");
            let reply = self
                .send_json(
                    repo,
                    Method::Post,
                    Endpoint::Path(&path),
                    &[("actions", "write"), ("deployments", "write"), ("metadata", "read")],
                    review.actor.as_deref(),
                    Some(&body),
                    &IfNoneMatch::NONE,
                    "deployments:write (or signed-in GitHub reviewer token)",
                )
                .await?;
            if reply.status != 200 {
                return Err(self.map_error(&format!("review pending deployment for run {run_id}"), &reply, "deployments:write (required human reviewer OAuth/PAT token)"));
            }
            let reviewed: Vec<ReviewedDeployment> = match reply.body.as_array() {
                Some(arr) if !arr.is_empty() => arr
                    .iter()
                    .map(|d| ReviewedDeployment {
                        environment_id: id_string(d.get("id").or_else(|| d.pointer("/environment/id"))),
                        environment_name: d.get("environment").and_then(Value::as_str).or_else(|| d.pointer("/environment/name").and_then(Value::as_str)).unwrap_or_default().to_owned(),
                        decision: review.decision,
                    })
                    .collect(),
                _ => review
                    .environment_ids
                    .iter()
                    .map(|id| ReviewedDeployment { environment_id: id.clone(), environment_name: String::new(), decision: review.decision })
                    .collect(),
            };
            Ok(reviewed)
        })
    }

    fn list_environments<'a>(&'a self, repo: &'a str, page: PageQuery, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<Page<Environment>>, Refusal>> {
        Box::pin(async move {
            check_repo(repo)?;
            let limit = check_page(&page)?;
            let default_path;
            let ep = match page.cursor.as_deref() {
                Some(c) => Endpoint::Cursor(c),
                None => {
                    default_path = format!("/repos/{repo}/environments?per_page={limit}");
                    Endpoint::Path(&default_path)
                }
            };
            // Single API call (eliminating the legacy 41-call N+1 deployment status loop!).
            let reply = self
                .send_json(repo, Method::Get, ep, &[("deployments", "read"), ("actions", "read"), ("metadata", "read")], None, None, &if_none_match, "environments:read")
                .await?;
            if reply.status == 304 {
                return Ok(Conditional::NotModified);
            }
            if reply.status != 200 {
                return Err(self.map_error("environments", &reply, "environments:read"));
            }
            let items = reply.body.get("environments").and_then(Value::as_array).into_iter().flatten().map(|e| parse_environment(e, None)).collect();
            let total_count = reply.body.get("total_count").and_then(Value::as_u64);
            Ok(Conditional::Fresh { etag: reply.etag.unwrap_or_default(), value: Page { items, next_cursor: reply.next_cursor, total_count } })
        })
    }

    fn get_environment<'a>(&'a self, repo: &'a str, name: &'a str, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<Environment>, Refusal>> {
        Box::pin(async move {
            check_repo(repo)?;
            let checked = check_segment("environment name", name)?;
            let path = format!("/repos/{repo}/environments/{}", enc(checked));
            let reply = self
                .send_json(
                    repo,
                    Method::Get,
                    Endpoint::Path(&path),
                    &[("deployments", "read"), ("actions", "read"), ("metadata", "read")],
                    None,
                    None,
                    &if_none_match,
                    "environments:read",
                )
                .await?;
            if reply.status == 304 {
                return Ok(Conditional::NotModified);
            }
            if reply.status != 200 {
                return Err(self.map_error(&format!("environment {name}"), &reply, "environments:read"));
            }
            // Fetch latest deployment for this single environment (bounded: 1-2 calls max).
            let latest = self.fetch_latest_deployment(repo, checked).await;
            Ok(Conditional::Fresh { etag: reply.etag.unwrap_or_default(), value: parse_environment(&reply.body, latest) })
        })
    }

    fn get_secrets_public_key<'a>(&'a self, repo: &'a str, scope: ConfigScope) -> BoxFuture<'a, Result<SecretsPublicKey, Refusal>> {
        Box::pin(async move {
            check_repo(repo)?;
            let path = format!("{}/public-key", secrets_prefix(repo, &scope)?);
            let perms: &[(&str, &str)] = match &scope {
                ConfigScope::Repository => &[("secrets", "write"), ("metadata", "read")],
                ConfigScope::Environment { .. } => &[("environments", "write"), ("secrets", "write"), ("metadata", "read")],
            };
            let reply = self.send_json(repo, Method::Get, Endpoint::Path(&path), perms, None, None, &IfNoneMatch::NONE, "secrets:write").await?;
            if reply.status != 200 {
                return Err(self.map_error("secrets public key", &reply, "secrets:write"));
            }
            let key_id = str_field(&reply.body, "key_id");
            let key_b64 = str_field(&reply.body, "key");
            if key_id.is_empty() || key_b64.is_empty() {
                return Err(Refusal::Unavailable("GitHub returned an incomplete secrets public key".into()));
            }
            Ok(SecretsPublicKey { key_id, key_b64 })
        })
    }

    fn list_secrets<'a>(&'a self, repo: &'a str, scope: ConfigScope, page: PageQuery, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<Page<SecretMeta>>, Refusal>> {
        Box::pin(async move {
            check_repo(repo)?;
            let limit = check_page(&page)?;
            let default_path;
            let ep = match page.cursor.as_deref() {
                Some(c) => Endpoint::Cursor(c),
                None => {
                    default_path = format!("{}?per_page={limit}", secrets_prefix(repo, &scope)?);
                    Endpoint::Path(&default_path)
                }
            };
            let perms: &[(&str, &str)] = match &scope {
                ConfigScope::Repository => &[("secrets", "read"), ("metadata", "read")],
                ConfigScope::Environment { .. } => &[("environments", "read"), ("secrets", "read"), ("metadata", "read")],
            };
            let reply = self.send_json(repo, Method::Get, ep, perms, None, None, &if_none_match, "secrets:read").await?;
            if reply.status == 304 {
                return Ok(Conditional::NotModified);
            }
            if reply.status != 200 {
                return Err(self.map_error("secrets", &reply, "secrets:read"));
            }
            let items = reply
                .body
                .get("secrets")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|s| SecretMeta {
                    name: str_field(s, "name"),
                    created_at: unix(s.get("created_at")).unwrap_or(0),
                    updated_at: unix(s.get("updated_at")).unwrap_or(0),
                })
                .collect();
            let total_count = reply.body.get("total_count").and_then(Value::as_u64);
            Ok(Conditional::Fresh { etag: reply.etag.unwrap_or_default(), value: Page { items, next_cursor: reply.next_cursor, total_count } })
        })
    }

    fn upsert_secret<'a>(&'a self, repo: &'a str, scope: ConfigScope, secret: SealedSecret) -> BoxFuture<'a, Result<(), Refusal>> {
        Box::pin(async move {
            check_repo(repo)?;
            check_sealed_secret(&secret)?;
            let name = check_segment("secret name", &secret.name)?.to_ascii_uppercase();
            let path = format!("{}/{}", secrets_prefix(repo, &scope)?, enc(&name));
            let perms: &[(&str, &str)] = match &scope {
                ConfigScope::Repository => &[("secrets", "write"), ("metadata", "read")],
                ConfigScope::Environment { .. } => &[("environments", "write"), ("secrets", "write"), ("metadata", "read")],
            };
            let body = json!({ "encrypted_value": secret.encrypted_value_b64, "key_id": secret.key_id });
            let reply = self.send_json(repo, Method::Put, Endpoint::Path(&path), perms, None, Some(&body), &IfNoneMatch::NONE, "secrets:write").await?;
            if matches!(reply.status, 200 | 201 | 204) {
                Ok(())
            } else {
                Err(self.map_error(&format!("upsert secret {name}"), &reply, "secrets:write"))
            }
        })
    }

    fn delete_secret<'a>(&'a self, repo: &'a str, scope: ConfigScope, name: &'a str) -> BoxFuture<'a, Result<(), Refusal>> {
        Box::pin(async move {
            check_repo(repo)?;
            check_config_name(name)?;
            let upper = check_segment("secret name", name)?.to_ascii_uppercase();
            let path = format!("{}/{}", secrets_prefix(repo, &scope)?, enc(&upper));
            let perms: &[(&str, &str)] = match &scope {
                ConfigScope::Repository => &[("secrets", "write"), ("metadata", "read")],
                ConfigScope::Environment { .. } => &[("environments", "write"), ("secrets", "write"), ("metadata", "read")],
            };
            let reply = self.send_json(repo, Method::Delete, Endpoint::Path(&path), perms, None, None, &IfNoneMatch::NONE, "secrets:write").await?;
            if matches!(reply.status, 200 | 204) {
                Ok(())
            } else {
                Err(self.map_error(&format!("delete secret {upper}"), &reply, "secrets:write"))
            }
        })
    }

    fn list_variables<'a>(&'a self, repo: &'a str, scope: ConfigScope, page: PageQuery, if_none_match: IfNoneMatch) -> BoxFuture<'a, Result<Conditional<Page<Variable>>, Refusal>> {
        Box::pin(async move {
            check_repo(repo)?;
            let limit = check_page(&page)?;
            let default_path;
            let ep = match page.cursor.as_deref() {
                Some(c) => Endpoint::Cursor(c),
                None => {
                    default_path = format!("{}?per_page={limit}", variables_prefix(repo, &scope)?);
                    Endpoint::Path(&default_path)
                }
            };
            let perms: &[(&str, &str)] = match &scope {
                ConfigScope::Repository => &[("actions_variables", "read"), ("metadata", "read")],
                ConfigScope::Environment { .. } => &[("environments", "read"), ("actions_variables", "read"), ("metadata", "read")],
            };
            let reply = self.send_json(repo, Method::Get, ep, perms, None, None, &if_none_match, "actions_variables:read").await?;
            if reply.status == 304 {
                return Ok(Conditional::NotModified);
            }
            if reply.status != 200 {
                return Err(self.map_error("variables", &reply, "actions_variables:read"));
            }
            let items = reply
                .body
                .get("variables")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|v| Variable {
                    name: str_field(v, "name"),
                    value: str_field(v, "value"),
                    created_at: unix(v.get("created_at")).unwrap_or(0),
                    updated_at: unix(v.get("updated_at")).unwrap_or(0),
                })
                .collect();
            let total_count = reply.body.get("total_count").and_then(Value::as_u64);
            Ok(Conditional::Fresh { etag: reply.etag.unwrap_or_default(), value: Page { items, next_cursor: reply.next_cursor, total_count } })
        })
    }

    fn upsert_variable<'a>(&'a self, repo: &'a str, scope: ConfigScope, variable: UpsertVariable) -> BoxFuture<'a, Result<(), Refusal>> {
        Box::pin(async move {
            check_repo(repo)?;
            check_config_name(&variable.name)?;
            let upper = check_segment("variable name", &variable.name)?.to_ascii_uppercase();
            let prefix = variables_prefix(repo, &scope)?;
            let perms: &[(&str, &str)] = match &scope {
                ConfigScope::Repository => &[("actions_variables", "write"), ("metadata", "read")],
                ConfigScope::Environment { .. } => &[("environments", "write"), ("actions_variables", "write"), ("metadata", "read")],
            };
            let body = json!({ "name": upper, "value": variable.value });
            let reply = self.send_json(repo, Method::Post, Endpoint::Path(&prefix), perms, None, Some(&body), &IfNoneMatch::NONE, "actions_variables:write").await?;
            if matches!(reply.status, 200 | 201 | 204) {
                return Ok(());
            }
            // GitHub returns 409 when the variable already exists: update in place with PATCH.
            if reply.status == 409 {
                let patch_path = format!("{prefix}/{}", enc(&upper));
                let patch = self
                    .send_json(repo, Method::Patch, Endpoint::Path(&patch_path), perms, None, Some(&body), &IfNoneMatch::NONE, "actions_variables:write")
                    .await?;
                if matches!(patch.status, 200 | 204) {
                    return Ok(());
                }
                return Err(self.map_error(&format!("update variable {upper}"), &patch, "actions_variables:write"));
            }
            Err(self.map_error(&format!("create variable {upper}"), &reply, "actions_variables:write"))
        })
    }

    fn delete_variable<'a>(&'a self, repo: &'a str, scope: ConfigScope, name: &'a str) -> BoxFuture<'a, Result<(), Refusal>> {
        Box::pin(async move {
            check_repo(repo)?;
            check_config_name(name)?;
            let upper = check_segment("variable name", name)?.to_ascii_uppercase();
            let path = format!("{}/{}", variables_prefix(repo, &scope)?, enc(&upper));
            let perms: &[(&str, &str)] = match &scope {
                ConfigScope::Repository => &[("actions_variables", "write"), ("metadata", "read")],
                ConfigScope::Environment { .. } => &[("environments", "write"), ("actions_variables", "write"), ("metadata", "read")],
            };
            let reply = self.send_json(repo, Method::Delete, Endpoint::Path(&path), perms, None, None, &IfNoneMatch::NONE, "actions_variables:write").await?;
            if matches!(reply.status, 200 | 204) {
                Ok(())
            } else {
                Err(self.map_error(&format!("delete variable {upper}"), &reply, "actions_variables:write"))
            }
        })
    }
}

impl GitHubActionsProvider {
    async fn fetch_latest_deployment(&self, repo: &str, env_name: &str) -> Option<DeploymentSummary> {
        let list_path = format!("/repos/{repo}/deployments?environment={}&per_page=1", enc(env_name));
        let deps = self
            .send_json(
                repo,
                Method::Get,
                Endpoint::Path(&list_path),
                &[("deployments", "read"), ("metadata", "read")],
                None,
                None,
                &IfNoneMatch::NONE,
                "deployments:read",
            )
            .await
            .ok()?;
        if deps.status != 200 {
            return None;
        }
        let d = deps.body.as_array()?.first()?;
        let dep_id = id_string(d.get("id"));
        let (state, url) = if let Ok(checked_id) = check_numeric_id("deployment_id", &dep_id) {
            let status_path = format!("/repos/{repo}/deployments/{checked_id}/statuses?per_page=1");
            match self
                .send_json(
                    repo,
                    Method::Get,
                    Endpoint::Path(&status_path),
                    &[("deployments", "read"), ("metadata", "read")],
                    None,
                    None,
                    &IfNoneMatch::NONE,
                    "deployments:read",
                )
                .await
            {
                Ok(s) if s.status == 200 => (
                    s.body.pointer("/0/state").and_then(Value::as_str).map(str::to_owned),
                    s.body.pointer("/0/environment_url").and_then(Value::as_str).filter(|u| !u.is_empty()).map(str::to_owned),
                ),
                _ => (None, None),
            }
        } else {
            (None, None)
        };
        Some(DeploymentSummary {
            external_id: dep_id,
            sha: str_field(d, "sha"),
            git_ref: str_field(d, "ref"),
            creator: d.pointer("/creator/login").and_then(Value::as_str).unwrap_or_default().to_owned(),
            state,
            url,
            created_at: unix(d.get("created_at")).unwrap_or(0),
        })
    }
}

// ------------------------------------------------------------------ per-project credentials & hub helpers

/// Resolves `(api_url, web_url, owner/name)` if `repo` lives on the server-configured GitHub
/// (or GHES) host. Intentionally ignores any repo-scoped URL overrides in `credential_binding`
/// to prevent SSRF / bearer-token exfiltration (AD-4 security).
pub async fn repo_target(hub: &Hub, repo: &Repo) -> Option<(String, String, String)> {
    let web = hub.cfg.ci.github.web_url.trim_end_matches('/').to_owned();
    let api = hub.cfg.ci.github.api_url.trim_end_matches('/').to_owned();
    let (host, path) = crate::githost::split_url(&repo.clone_url)?;
    let target_host = crate::githost::host_of(&web);
    if target_host.is_empty() || host != target_host {
        return None;
    }
    if check_repo(&path).is_err() {
        return None;
    }
    Some((api, web, path))
}

/// Strictly per-project check: whether GitHub Actions can be enabled for `repo` (either via a
/// GitHub App installation, a repo-scoped PAT secret, or server `[gitops] github_token_file`).
pub async fn is_available(hub: &Hub, repo: &Repo) -> bool {
    is_available_for(hub, repo, None).await
}

/// Per-project availability check, additionally allowing the authenticated caller `actor` to
/// unlock GitHub Actions with THEIR OWN personal GitHub OAuth token (never another user's!).
pub async fn is_available_for(hub: &Hub, repo: &Repo, actor: Option<&str>) -> bool {
    let cfg = hub.store.project_ci_config(repo.id.clone()).await.ok();
    let gh_bind = cfg.as_ref().and_then(|c| c.credential_binding.get("github"));
    is_available_with_binding(hub, repo, actor, gh_bind).await
}

/// Like [`is_available_for`], evaluating against an explicit candidate `credential_binding.github`
/// object (used by `PUT /api/ci/repos/:repo/providers` to atomically bind a custom PAT secret and
/// enable `github-actions` in a single request).
pub(crate) async fn is_available_with_binding(hub: &Hub, repo: &Repo, actor: Option<&str>, gh_bind: Option<&Value>) -> bool {
    let Some((_, web, _slug)) = repo_target(hub, repo).await else {
        return false;
    };
    let kind = gh_bind.and_then(|g| g.get("kind")).and_then(Value::as_str).unwrap_or("auto");
    match kind {
        "pat" => pat_token_for(hub, repo, gh_bind).await.is_some(),
        "oauth" => match actor {
            Some(a) => personal_oauth_token(hub, a, &web).await.is_some(),
            None => false,
        },
        "app" => github::app(hub).await.is_some_and(|app| app.name_of(repo).is_some()),
        _ => {
            if let Some(app) = github::app(hub).await
                && app.name_of(repo).is_some()
            {
                return true;
            }
            if pat_token_for(hub, repo, gh_bind).await.is_some() {
                return true;
            }
            if let Some(a) = actor
                && personal_oauth_token(hub, a, &web).await.is_some()
            {
                return true;
            }
            false
        }
    }
}

/// Default repo-scoped PAT secret names checked when `credential_binding.github.secret` is not set.
/// (Note: `kiln_ci::secrets::check_name` forbids `GITHUB_*` prefixes, matching GitHub Actions.)
const DEFAULT_PAT_SECRETS: &[&str] = &["GH_PAT", "GH_TOKEN", "ACTIONS_PAT", "KILN_GH_TOKEN"];

/// Returns true when `name` is one of kiln's own GitHub Actions PAT credential secrets
/// (`credential_binding.github.secret` or `DEFAULT_PAT_SECRETS`), which must never be mirrored
/// back into GitHub Actions secrets during dual-write.
pub(crate) fn is_credential_secret(gh_bind: Option<&Value>, name: &str) -> bool {
    if DEFAULT_PAT_SECRETS.iter().any(|s| s.eq_ignore_ascii_case(name)) {
        return true;
    }
    gh_bind
        .and_then(|g| g.get("secret"))
        .and_then(Value::as_str)
        .is_some_and(|bound| bound.eq_ignore_ascii_case(name))
}

async fn resolve_hub_token(
    hub: &Hub,
    repo: &Repo,
    slug: &str,
    web: &str,
    perms: &[(&str, &str)],
    actor: Option<&str>,
    required_scope: &str,
) -> Result<(String, TokenSource), Refusal> {
    // 1. Authenticated caller's OWN personal GitHub OAuth token when acting on their behalf
    //    (e.g. deployment reviews). NEVER borrows any other user's OAuth token.
    if let Some(a) = actor
        && let Some(t) = personal_oauth_token(hub, a, web).await
    {
        return Ok((t, TokenSource::Person));
    }

    let cfg = hub.store.project_ci_config(repo.id.clone()).await.ok();
    let gh_bind = cfg.as_ref().and_then(|c| c.credential_binding.get("github"));
    let kind = gh_bind.and_then(|g| g.get("kind")).and_then(Value::as_str).unwrap_or("auto");

    // 2. Explicit repo-scoped PAT binding.
    if kind == "pat" {
        if let Some(t) = pat_token_for(hub, repo, gh_bind).await {
            return Ok((t, TokenSource::Pat));
        }
        return Err(Refusal::PermissionDenied { scope: format!("GitHub PAT credential not found ({required_scope})") });
    }

    // 3. Explicit personal OAuth binding requires the authenticated caller's own token (step 1).
    if kind == "oauth" {
        return Err(Refusal::PermissionDenied { scope: format!("signed-in caller's GitHub OAuth token required ({required_scope})") });
    }

    // 4. GitHub App installation token (when installed for this repo).
    let mut app_err: Option<String> = None;
    if let Some(app) = github::app(hub).await
        && app.name_of(repo).is_some()
    {
        let p: BTreeMap<String, String> = perms.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        match app.token(slug, &p).await {
            Ok(t) => return Ok((t, TokenSource::App)),
            Err(e) => {
                let msg = format!("{e:#}");
                if kind == "app" {
                    return Err(if msg.contains("422") || msg.contains("403") || msg.to_ascii_lowercase().contains("permission") {
                        Refusal::PermissionDenied { scope: format!("{required_scope} ({msg})") }
                    } else {
                        Refusal::Unavailable(msg)
                    });
                }
                app_err = Some(msg);
            }
        }
    }
    if kind == "app" {
        return Err(Refusal::PermissionDenied {
            scope: format!("GitHub App installation required for {} ({required_scope})", repo.name),
        });
    }

    // 5. Fallback to per-project repository PAT secret or server `[gitops] github_token_file`.
    if let Some(t) = pat_token_for(hub, repo, gh_bind).await {
        return Ok((t, TokenSource::Pat));
    }

    if let Some(err) = app_err {
        return Err(if err.contains("422") || err.contains("403") || err.to_ascii_lowercase().contains("permission") {
            Refusal::PermissionDenied { scope: format!("{required_scope} ({err})") }
        } else {
            Refusal::Unavailable(err)
        });
    }
    Err(Refusal::PermissionDenied { scope: format!("GitHub App or repository PAT credential required ({required_scope})") })
}

async fn pat_token_for(hub: &Hub, repo: &Repo, gh_bind: Option<&Value>) -> Option<String> {
    // Strictly repository-scoped secrets for this exact `repo.id`: NEVER read `ScopeKind::Server`
    // secrets from a repo-controlled `credential_binding.github.secret`!
    let repo_scope = crate::ci::secrets::Scope { kind: kiln_ci::secrets::ScopeKind::Repository, id: repo.id.clone() };
    if let Some(secret_name) = gh_bind.and_then(|g| g.get("secret")).and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
        // Explicit `credential_binding.github.secret` fails closed: if the named repo secret is
        // absent or empty, NEVER fall through to `DEFAULT_PAT_SECRETS` or server `github_token_file`!
        return crate::ci::secrets::reveal(hub, &repo_scope, secret_name)
            .await
            .ok()
            .flatten()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
    }
    for name in DEFAULT_PAT_SECRETS {
        if let Some(t) = crate::ci::secrets::reveal(hub, &repo_scope, name).await.ok().flatten().filter(|s| !s.trim().is_empty()) {
            return Some(t.trim().to_owned());
        }
    }
    if let Some(file) = hub.cfg.gitops.github_token_file.as_ref()
        && let Some(t) = crate::githost::read_secret(file).await.ok().flatten()
    {
        return Some(t);
    }
    None
}

async fn personal_oauth_token(hub: &Hub, actor: &str, web: &str) -> Option<String> {
    // Strictly delegate to `authz::sso::person_token` so `[sso.github]` enabled state and exact
    // host matching (`host_of(&c.authorize) == host_of(web)`) are ALWAYS enforced.
    crate::authz::sso::person_token(hub, "github", actor, web).await
}

/// Builds a [`GitHubActionsProvider`] and its `owner/name` slug for `repo`.
pub async fn provider_for(hub: &Arc<Hub>, repo: &Repo) -> Result<(GitHubActionsProvider, String), Refusal> {
    let (api, web, slug) = repo_target(hub, repo).await.ok_or_else(|| Refusal::NotFound { what: format!("{} is not on GitHub", repo.name) })?;
    Ok((GitHubActionsProvider::for_repo(Arc::clone(hub), repo.clone(), api, web), slug))
}

/// Bounded process-wide ETag cache `(etag, last_touched_ms)` for background `sync()` polling so
/// unchanged repositories receive free `304 Not Modified` responses without unbounded growth.
fn poll_etags() -> &'static Mutex<HashMap<String, (String, u64)>> {
    static C: OnceLock<Mutex<HashMap<String, (String, u64)>>> = OnceLock::new();
    C.get_or_init(Default::default)
}

fn evict_oldest_etag(map: &mut HashMap<String, (String, u64)>) {
    if let Some(oldest_key) = map.iter().min_by_key(|(_, (_, ts))| *ts).map(|(k, _)| k.clone()) {
        map.remove(&oldest_key);
    }
}

/// Removes cached poll ETags and rate-limit buckets associated with `repo_id` (called on repo
/// deletion or credential binding updates).
pub(crate) fn evict_repo_caches(repo_id: &str) {
    let etag_prefix = format!("{repo_id}:");
    poll_etags().lock().retain(|k, _| !k.starts_with(&etag_prefix));
    let rate_prefix = format!("repo:{repo_id}:");
    rate_buckets().lock().retain(|k, _| !k.starts_with(&rate_prefix));
}

// ------------------------------------------------------------------ kiln integration helpers

/// A workflow run of GitHub's API, in kiln's words.
pub fn ext_run(v: &Value) -> ExtRun {
    let r = parse_run(v);
    run_to_ext(&r)
}

/// A run's jobs, in kiln's words.
pub fn ext_jobs(v: &Value) -> Vec<ExtJob> {
    v.get("jobs").and_then(Value::as_array).into_iter().flatten().map(|j| job_to_ext(&parse_job(j))).collect()
}

fn run_to_ext(r: &Run) -> ExtRun {
    let conclusion = r.conclusion.map(conclusion_str).map(str::to_owned);
    ExtRun {
        external_id: r.external_id.clone(),
        number: i64::try_from(r.number).unwrap_or(0),
        name: r.workflow_name.clone(),
        path: r.workflow_path.clone(),
        title: r.display_title.clone(),
        event: r.event.clone(),
        branch: r.branch.clone(),
        sha: r.sha.clone(),
        actor: r.actor.clone(),
        status: run_status_to_kiln(r.status, r.conclusion).to_owned(),
        conclusion,
        attempt: i64::from(r.attempt),
        url: r.html_url.clone(),
        created_at: r.created_at,
        started_at: r.started_at,
        finished_at: r.finished_at,
    }
}

fn job_to_ext(j: &Job) -> ExtJob {
    ExtJob {
        external_id: j.external_id.clone(),
        name: j.name.clone(),
        status: run_status_to_kiln(j.status, j.conclusion).to_owned(),
        conclusion: j.conclusion.map(conclusion_str).map(str::to_owned),
        runner: j.runner_name.clone(),
        labels: j.labels.clone(),
        url: j.html_url.clone(),
        started_at: j.started_at,
        finished_at: j.finished_at,
        steps: j
            .steps
            .iter()
            .map(|st| ExtStep {
                number: i64::from(st.number),
                name: st.name.clone(),
                status: run_status_to_kiln(st.status, st.conclusion).to_owned(),
                conclusion: st.conclusion.map(conclusion_str).map(str::to_owned),
                started_at: st.started_at,
                finished_at: st.finished_at,
            })
            .collect(),
    }
}

/// Syncs one workflow run and all pages of its jobs (plus pending deployment wait reasons when
/// waiting) into kiln's SQLite tables, emitting live WS `run` + `job` events.
pub async fn sync_run(hub: &Arc<Hub>, repo: &Repo, run: &Value) -> anyhow::Result<String> {
    let (prov, slug) = provider_for(hub, repo).await?;
    let parsed = parse_run(run);
    sync_parsed_run(hub, repo, &prov, &slug, &parsed).await
}

async fn sync_parsed_run(hub: &Hub, repo: &Repo, prov: &GitHubActionsProvider, slug: &str, run: &Run) -> anyhow::Result<String> {
    let mut all_jobs = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..20 {
        let page = PageQuery { cursor: cursor.take(), limit: Some(100) };
        match prov.list_jobs(slug, &run.external_id, Some(run.attempt), page, IfNoneMatch::NONE).await {
            Ok(Conditional::Fresh { value, .. }) => {
                all_jobs.extend(value.items.iter().map(job_to_ext));
                cursor = value.next_cursor;
                if cursor.is_none() {
                    break;
                }
            }
            _ => break,
        }
    }
    let ext = run_to_ext(run);
    let jobs_opt = (!all_jobs.is_empty()).then_some(all_jobs.as_slice());
    let run_id = super::record(hub, repo, GITHUB_ACTIONS, &ext, jobs_opt).await?;
    // Populate approval wait_reason on waiting/queued legs when pending deployments exist so UI's
    // `reviewOf(leg.wait_reason)` renders the approval control automatically; clear stale
    // wait_reason whenever pending deployments are empty or the run is no longer waiting/queued.
    if matches!(run.status, RunStatus::Waiting | RunStatus::Queued) {
        if let Ok(pending) = prov.list_pending_deployments(slug, &run.external_id, None).await {
            if let Some(first) = pending.first() {
                let wait = json!({
                    "reason": "approval",
                    "environment": first.environment_name,
                    "environment_id": first.environment_id,
                    "reviewers": if first.reviewers.is_empty() { vec!["required-reviewer".to_owned()] } else { first.reviewers.clone() },
                });
                let wait_str = wait.to_string();
                let rid = run_id.clone();
                let changed: usize = hub
                    .store
                    .call(move |c| {
                        Ok(c.execute(
                            "UPDATE jobs SET wait_reason = ?2 WHERE run_id = ?1 AND status IN ('queued', 'pending') AND COALESCE(wait_reason, '') != ?2",
                            params![rid, wait_str],
                        )?)
                    })
                    .await
                    .unwrap_or(0);
                if changed > 0 {
                    super::emit_run_and_jobs(hub, &run_id).await;
                }
            } else {
                let rid = run_id.clone();
                let cleared: usize = hub
                    .store
                    .call(move |c| {
                        Ok(c.execute(
                            "UPDATE jobs SET wait_reason = NULL WHERE run_id = ?1 AND wait_reason IS NOT NULL",
                            params![rid],
                        )?)
                    })
                    .await
                    .unwrap_or(0);
                if cleared > 0 {
                    super::emit_run_and_jobs(hub, &run_id).await;
                }
            }
        }
    } else {
        let rid = run_id.clone();
        let cleared: usize = hub
            .store
            .call(move |c| {
                Ok(c.execute(
                    "UPDATE jobs SET wait_reason = NULL WHERE run_id = ?1 AND wait_reason IS NOT NULL",
                    params![rid],
                )?)
            })
            .await
            .unwrap_or(0);
        if cleared > 0 {
            super::emit_run_and_jobs(hub, &run_id).await;
        }
    }
    Ok(run_id)
}

/// Polls the repository's recent workflow runs using `If-None-Match` ETag (`304 Not Modified` costs
/// nothing against GitHub's rate limit) and syncs any run that hasn't settled yet.
pub async fn sync(hub: &Arc<Hub>, repo: &Repo) -> anyhow::Result<()> {
    let (prov, slug) = provider_for(hub, repo).await?;
    let auth_scope = hub
        .store
        .project_ci_config(repo.id.clone())
        .await
        .ok()
        .and_then(|c| c.credential_binding.get("github").cloned())
        .map(|g| {
            let kind = g.get("kind").and_then(Value::as_str).unwrap_or("auto");
            let sec = g.get("secret").and_then(Value::as_str).unwrap_or_default();
            format!("{kind}:{sec}")
        })
        .unwrap_or_else(|| "auto:".to_owned());
    let key = format!("{}:{}:{}:{auth_scope}", repo.id, prov.api, slug);
    let now_ms = GitHubActionsProvider::now_ms();
    let etag = {
        let mut guard = poll_etags().lock();
        guard.get_mut(&key).map(|(tag, ts)| {
            *ts = now_ms;
            tag.clone()
        })
    };
    let cond = prov.list_runs(&slug, RunFilter::default(), PageQuery::first(30), IfNoneMatch(etag)).await?;
    let Conditional::Fresh { etag: new_etag, value: page } = cond else {
        return Ok(());
    };
    if !new_etag.is_empty() {
        let mut guard = poll_etags().lock();
        if !guard.contains_key(&key) && guard.len() >= MAX_POLL_ETAGS {
            evict_oldest_etag(&mut guard);
        }
        guard.insert(key, (new_etag, GitHubActionsProvider::now_ms()));
    }
    for r in page.items {
        let (repo_id, ext, attempt) = (repo.id.clone(), r.external_id.clone(), i64::from(r.attempt));
        let done: Option<(String, i64)> = hub
            .store
            .call(move |c| {
                Ok(c.query_row("SELECT status, attempt FROM runs WHERE repo_id = ?1 AND provider = ?2 AND external_id = ?3", params![repo_id, GITHUB_ACTIONS, ext], |x| Ok((x.get(0)?, x.get(1)?)))
                    .optional()?)
            })
            .await?;
        let status_k = run_status_to_kiln(r.status, r.conclusion);
        let settled = done.is_some_and(|(s, a)| a == attempt && matches!(s.as_str(), "succeeded" | "failed" | "cancelled" | "skipped" | "timed_out") && status_k == s);
        if !settled {
            sync_parsed_run(hub, repo, &prov, &slug, &r).await?;
        }
    }
    Ok(())
}

/// Handles GitHub's `workflow_run`, `workflow_job`, and `deployment_review` webhooks, syncing the
/// run and its jobs into kiln and broadcasting live WS events.
pub async fn on_event(hub: &Arc<Hub>, event: &str, v: &Value) -> anyhow::Result<()> {
    let full = v.pointer("/repository/full_name").and_then(Value::as_str).unwrap_or_default();
    if full.is_empty() {
        return Ok(());
    }
    let repos = hub.store.repos().await?;
    let mut matched_repo = None;
    for r in repos {
        if let Some((_, _, slug)) = repo_target(hub, &r).await
            && slug.eq_ignore_ascii_case(full)
        {
            matched_repo = Some(r);
            break;
        }
    }
    let Some(repo) = matched_repo else { return Ok(()) };
    if !super::chosen(hub, &repo).await.iter().any(|p| p == GITHUB_ACTIONS) {
        return Ok(());
    }
    let (prov, slug) = provider_for(hub, &repo).await?;
    let parsed_run = match event {
        "workflow_run" | "deployment_review" => v.get("workflow_run").map(parse_run),
        _ => {
            let id = v.pointer("/workflow_job/run_id").and_then(Value::as_u64).ok_or_else(|| anyhow!("a job event without its run"))?;
            match prov.get_run(&slug, &id.to_string(), IfNoneMatch::NONE).await? {
                Conditional::Fresh { value, .. } => Some(value),
                Conditional::NotModified => None,
            }
        }
    };
    if let Some(run) = parsed_run {
        let _ = sync_parsed_run(hub, &repo, &prov, &slug, &run).await?;
    }
    Ok(())
}

/// Resolves a job selector (kiln UUID `jobs.id`, workflow key `jobs.key`, `jobs.job_id`, or
/// provider `jobs.external_id`) within a run to its GitHub Actions numeric `external_id`.
pub(crate) async fn resolve_job_external_id(hub: &Hub, run_ext: &str, selector: &str) -> anyhow::Result<String> {
    let (run_ext_q, sel) = (run_ext.to_owned(), selector.to_owned());
    let ext: Option<String> = hub
        .store
        .read(move |c| {
            // Prefer matching within the target run first (supports UUID, jobs.key, jobs.job_id,
            // and raw external_id), falling back to a direct jobs.id lookup.
            let found: Option<String> = c
                .query_row(
                    "SELECT j.external_id FROM jobs j JOIN runs r ON r.id = j.run_id
                     WHERE (r.external_id = ?1 OR r.id = ?1)
                       AND (j.id = ?2 OR j.key = ?2 OR j.job_id = ?2 OR j.external_id = ?2)
                       AND j.external_id IS NOT NULL
                     ORDER BY j.run_attempt DESC, j.rowid DESC LIMIT 1",
                    params![run_ext_q, sel],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            if found.is_some() {
                return Ok(found);
            }
            Ok(c.query_row("SELECT external_id FROM jobs WHERE id = ?1 AND external_id IS NOT NULL", [&sel], |r| r.get(0)).optional()?.flatten())
        })
        .await?;
    ext.ok_or_else(|| anyhow!("no job `{selector}` with a GitHub Actions id found for run {run_ext}"))
}

/// Reruns `all`, `failed`, or one `job` (resolved by UUID, `jobs.key`, `jobs.job_id`, or
/// `external_id`), forwarding `enable_debug_logging`.
pub async fn rerun(hub: &Arc<Hub>, repo: &Repo, run: &str, mode: &str, job: Option<&str>, debug: bool) -> Result<Value, Refusal> {
    let (prov, slug) = provider_for(hub, repo).await?;
    let scope = match (mode, job) {
        ("job", Some(sel)) => {
            let ext_id = resolve_job_external_id(hub, run, sel).await.map_err(|e| Refusal::NotFound { what: format!("{e:#}") })?;
            RerunScope::Job { external_id: ext_id }
        }
        ("job", None) => return Err(Refusal::Invalid { what: "job", why: "mode `job` requires a job key or id".into() }),
        ("failed", _) => RerunScope::Failed,
        _ => RerunScope::All,
    };
    let outcome = prov.rerun(&slug, run, RerunRequest { scope, enable_debug_logging: debug }).await?;
    // Refresh run state in kiln so UI reflects queued/running attempt immediately.
    if let Ok(Conditional::Fresh { value: updated, .. }) = prov.get_run(&slug, run, IfNoneMatch::NONE).await {
        let _ = sync_parsed_run(hub, repo, &prov, &slug, &updated).await;
    }
    Ok(json!({
        "provider": GITHUB_ACTIONS,
        "rerun": mode,
        "run": run,
        "attempt": outcome.attempt,
        "already_in_progress": outcome.already_in_progress,
        "debug": debug,
    }))
}

pub async fn cancel(hub: &Hub, repo: &Repo, run: &str, force: bool) -> Result<Value, Refusal> {
    let (api, web, slug) = repo_target(hub, repo).await.ok_or_else(|| Refusal::NotFound { what: format!("{} is not on GitHub", repo.name) })?;
    let (token, source) = resolve_hub_token(hub, repo, &slug, &web, &[("actions", "write"), ("metadata", "read")], None, "actions:write").await?;
    let prov = GitHubActionsProvider::with_token_reaching(api, web, token, source, hub.cfg.ci.reach(), format!("repo:{}", repo.id));
    let outcome = prov.cancel_run(&slug, run, force).await?;
    if let Ok(Conditional::Fresh { value: updated, .. }) = prov.get_run(&slug, run, IfNoneMatch::NONE).await {
        let _ = sync_parsed_run(hub, repo, &prov, &slug, &updated).await;
    }
    Ok(json!({
        "provider": GITHUB_ACTIONS,
        "cancelled": true,
        "force": force,
        "already_terminal": outcome == CancelOutcome::AlreadyTerminal,
    }))
}

/// Dispatches `workflow` at `git_ref` with `inputs`, immediately creating/recording the kiln run
/// when GitHub REST `2026-03-10` responds `200 OK` with `{ workflow_run_id, run_url, html_url }`.
pub async fn dispatch(hub: &Arc<Hub>, repo: &Repo, workflow: &str, git_ref: &str, inputs: &Value) -> Result<Option<String>, Refusal> {
    let (prov, slug) = provider_for(hub, repo).await?;
    let mut map = BTreeMap::new();
    if let Some(obj) = inputs.as_object() {
        for (k, v) in obj {
            let val = match v {
                Value::String(s) => s.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            };
            map.insert(k.clone(), val);
        }
    }
    let dispatched = prov
        .workflow_dispatch(
            &slug,
            WorkflowDispatch { workflow: workflow.to_owned(), git_ref: git_ref.to_owned(), inputs: map },
        )
        .await?;
    if !dispatched.external_id.is_empty() {
        // Immediate run creation from GitHub 2026-03-10 `200 OK` `{ workflow_run_id, run_url, html_url }`!
        if let Ok(Conditional::Fresh { value: full_run, .. }) = prov.get_run(&slug, &dispatched.external_id, IfNoneMatch::NONE).await
            && let Ok(kiln_id) = sync_parsed_run(hub, repo, &prov, &slug, &full_run).await
        {
            return Ok(Some(kiln_id));
        }
        let stub = ExtRun {
            external_id: dispatched.external_id.clone(),
            number: 0,
            name: workflow.rsplit('/').next().unwrap_or(workflow).to_owned(),
            path: workflow.to_owned(),
            title: None,
            event: "workflow_dispatch".to_owned(),
            branch: git_ref.strip_prefix("refs/heads/").unwrap_or(git_ref).to_owned(),
            sha: String::new(),
            actor: "kiln".to_owned(),
            status: "queued".to_owned(),
            conclusion: None,
            attempt: 1,
            url: if dispatched.html_url.is_empty() { dispatched.url } else { dispatched.html_url },
            created_at: crate::util::now_unix(),
            started_at: None,
            finished_at: None,
        };
        if let Ok(kiln_id) = super::record(hub, repo, GITHUB_ACTIONS, &stub, None).await {
            return Ok(Some(kiln_id));
        }
    }
    Ok(None)
}

pub async fn repository_dispatch(hub: &Arc<Hub>, repo: &Repo, event_type: &str, client_payload: &Value) -> Result<(), Refusal> {
    let (prov, slug) = provider_for(hub, repo).await?;
    prov.repository_dispatch(&slug, RepositoryDispatch { event_type: event_type.to_owned(), client_payload: client_payload.clone() }).await
}

pub async fn list_workflows(hub: &Arc<Hub>, repo: &Repo) -> Result<Vec<Workflow>, Refusal> {
    let (prov, slug) = provider_for(hub, repo).await?;
    let mut out = Vec::new();
    let mut cursor = None;
    for _ in 0..10 {
        match prov.list_workflows(&slug, PageQuery { cursor: cursor.take(), limit: Some(100) }, IfNoneMatch::NONE).await? {
            Conditional::Fresh { value, .. } => {
                out.extend(value.items);
                cursor = value.next_cursor;
                if cursor.is_none() {
                    break;
                }
            }
            Conditional::NotModified => break,
        }
    }
    Ok(out)
}

pub async fn set_workflow_enabled(hub: &Arc<Hub>, repo: &Repo, workflow: &str, enabled: bool) -> Result<(), Refusal> {
    let (prov, slug) = provider_for(hub, repo).await?;
    prov.set_workflow_enabled(&slug, workflow, enabled).await
}

pub async fn job_logs(hub: &Arc<Hub>, repo: &Repo, job: &str, step: Option<u32>) -> Result<JobLogs, Refusal> {
    let (prov, slug) = provider_for(hub, repo).await?;
    prov.get_job_logs(&slug, None, job, step).await
}

pub async fn artifacts(hub: &Arc<Hub>, repo: &Repo, run: &str) -> Result<Vec<Value>, Refusal> {
    let (prov, slug) = provider_for(hub, repo).await?;
    let mut out = Vec::new();
    let mut cursor = None;
    for _ in 0..10 {
        match prov.list_artifacts(&slug, run, PageQuery { cursor: cursor.take(), limit: Some(100) }, IfNoneMatch::NONE).await? {
            Conditional::Fresh { value, .. } => {
                for a in value.items {
                    // Emit numeric `id` matching UI `CiArtifact.id: number`!
                    let id_val = a.external_id.parse::<u64>().map_or_else(|_| Value::String(a.external_id.clone()), Value::from);
                    out.push(json!({
                        "id": id_val,
                        "name": a.name,
                        "size": a.size_bytes,
                        "digest": a.digest,
                        "created_at": a.created_at,
                        "expires_at": a.expires_at,
                        "leg": Value::Null,
                        "expired": a.expired,
                    }));
                }
                cursor = value.next_cursor;
                if cursor.is_none() {
                    break;
                }
            }
            Conditional::NotModified => break,
        }
    }
    Ok(out)
}

pub async fn download_artifact(hub: &Arc<Hub>, repo: &Repo, id: &str) -> Result<Box<dyn ArtifactStream>, Refusal> {
    let (prov, slug) = provider_for(hub, repo).await?;
    prov.download_artifact(&slug, id).await
}

pub async fn delete_artifact(hub: &Arc<Hub>, repo: &Repo, id: &str) -> Result<(), Refusal> {
    let (prov, slug) = provider_for(hub, repo).await?;
    prov.delete_artifact(&slug, id).await
}

pub async fn list_caches(hub: &Arc<Hub>, repo: &Repo) -> Result<(Vec<CacheEntry>, Option<CacheUsage>), Refusal> {
    let (prov, slug) = provider_for(hub, repo).await?;
    let mut caches = Vec::new();
    let mut cursor = None;
    for _ in 0..10 {
        match prov.list_caches(&slug, CacheFilter::default(), PageQuery { cursor: cursor.take(), limit: Some(100) }, IfNoneMatch::NONE).await? {
            Conditional::Fresh { value, .. } => {
                caches.extend(value.items);
                cursor = value.next_cursor;
                if cursor.is_none() {
                    break;
                }
            }
            Conditional::NotModified => break,
        }
    }
    let usage = prov.cache_usage(&slug, IfNoneMatch::NONE).await.ok().and_then(Conditional::into_fresh).map(|(u, _)| u);
    Ok((caches, usage))
}

pub async fn delete_cache(hub: &Arc<Hub>, repo: &Repo, cache_id: &str) -> Result<(), Refusal> {
    let (prov, slug) = provider_for(hub, repo).await?;
    prov.delete_cache(&slug, cache_id).await
}

pub async fn pending(hub: &Arc<Hub>, repo: &Repo, run: &str, actor: Option<&str>) -> Result<Vec<Value>, Refusal> {
    let (prov, slug) = provider_for(hub, repo).await?;
    let list = prov.list_pending_deployments(&slug, run, actor).await?;
    Ok(list
        .into_iter()
        .map(|p| {
            let env_id_val = p.environment_id.parse::<u64>().map_or_else(|_| Value::String(p.environment_id.clone()), Value::from);
            json!({
                "environment": p.environment_name,
                "environment_id": env_id_val,
                "wait_timer": p.wait_timer_minutes,
                "wait_timer_started_at": p.wait_timer_started_at,
                "can_approve": p.current_user_can_approve,
                "reviewers": p.reviewers,
            })
        })
        .collect())
}

pub async fn approve(hub: &Arc<Hub>, repo: &Repo, run: &str, environments: &[String], approved: bool, comment: &str, actor: Option<&str>) -> Result<Value, Refusal> {
    let (api, web, slug) = repo_target(hub, repo).await.ok_or_else(|| Refusal::NotFound { what: format!("{} is not on GitHub", repo.name) })?;
    let (token, source) = resolve_hub_token(
        hub,
        repo,
        &slug,
        &web,
        &[("actions", "write"), ("deployments", "write"), ("metadata", "read")],
        actor,
        "deployments:write (or signed-in GitHub reviewer token)",
    )
    .await?;
    let prov = GitHubActionsProvider::with_token_reaching(api, web, token, source, hub.cfg.ci.reach(), format!("repo:{}", repo.id));
    let waiting = prov.list_pending_deployments(&slug, run, actor).await?;
    let ids: Vec<String> = waiting
        .iter()
        .filter(|p| environments.is_empty() || environments.iter().any(|n| n.eq_ignore_ascii_case(&p.environment_name) || n == &p.environment_id))
        .map(|p| p.environment_id.clone())
        .collect();
    if ids.is_empty() {
        return Err(Refusal::Conflict {
            why: format!("the run waits for no review{}", if environments.is_empty() { String::new() } else { format!(" of {}", environments.join(", ")) }),
        });
    }
    let decision = if approved { DeploymentDecision::Approved } else { DeploymentDecision::Rejected };
    let reviewed = prov
        .review_pending_deployment(&slug, run, DeploymentReview { environment_ids: ids.clone(), decision, comment: comment.to_owned(), actor: actor.map(str::to_owned) })
        .await?;
    let mut kiln_run_id = None;
    if let Ok(Conditional::Fresh { value: updated, .. }) = prov.get_run(&slug, run, IfNoneMatch::NONE).await {
        kiln_run_id = sync_parsed_run(hub, repo, &prov, &slug, &updated).await.ok();
    }
    Ok(json!({
        "run": kiln_run_id.as_deref().unwrap_or(run),
        "provider": GITHUB_ACTIONS,
        "environments": reviewed.iter().map(|r| &r.environment_id).collect::<Vec<_>>(),
        "state": if approved { "approved" } else { "rejected" },
        "as": source.as_str(),
    }))
}

/// Normalized environments for `/board` and `?repo=` (single call, zero N+1!).
pub async fn list_environments_normalized(hub: &Arc<Hub>, repo: &Repo) -> Result<Vec<Environment>, Refusal> {
    let (prov, slug) = provider_for(hub, repo).await?;
    let mut out = Vec::new();
    let mut cursor = None;
    for _ in 0..10 {
        match prov.list_environments(&slug, PageQuery { cursor: cursor.take(), limit: Some(100) }, IfNoneMatch::NONE).await? {
            Conditional::Fresh { value, .. } => {
                out.extend(value.items);
                cursor = value.next_cursor;
                if cursor.is_none() {
                    break;
                }
            }
            Conditional::NotModified => break,
        }
    }
    Ok(out)
}

/// One normalized environment for `GET /api/ci/environments/:name?repo=`.
pub async fn get_environment_normalized(hub: &Arc<Hub>, repo: &Repo, name: &str) -> Result<Environment, Refusal> {
    let (prov, slug) = provider_for(hub, repo).await?;
    match prov.get_environment(&slug, name, IfNoneMatch::NONE).await? {
        Conditional::Fresh { value, .. } => Ok(value),
        Conditional::NotModified => Err(Refusal::NotFound { what: format!("environment {name}") }),
    }
}

/// Converts a normalized seam [`Environment`] into the exact `CiEnvironment` JSON shape consumed
/// by kiln's UI (`/api/ci/environments?repo=`, `/board`, and `/:name`).
pub fn environment_to_ui_json(repo_name: &str, env: &Environment) -> Value {
    let (branches, tags) = match &env.protection.branch_policy {
        BranchPolicy::Any => (Value::Null, Value::Null),
        BranchPolicy::ProtectedBranches => (json!(["*protected*"]), Value::Null),
        BranchPolicy::Custom { branches, tags } => (
            if branches.is_empty() { Value::Null } else { json!(branches) },
            if tags.is_empty() { Value::Null } else { json!(tags) },
        ),
    };
    let latest_deployment = env.latest_deployment.as_ref().map(|d| {
        let id = d.external_id.parse::<i64>().unwrap_or(0);
        json!({
            "id": id,
            "sha": d.sha,
            "ref": d.git_ref,
            "creator": d.creator,
            "run": Value::Null,
            "created_at": d.created_at,
            "state": d.state,
            "url": d.url,
        })
    });
    json!({
        "name": env.name,
        "repo": repo_name,
        "provider": GITHUB_ACTIONS,
        "source": GITHUB_ACTIONS,
        "kind": Value::Null,
        "targets": {},
        "protection": {
            "reviewers": env.protection.reviewers,
            "prevent-self-review": env.protection.prevent_self_review,
            "wait-timer": env.protection.wait_timer_minutes,
            "branches": branches,
            "tags": tags,
        },
        "url": env.url,
        "agents_can_approve": false,
        "concurrency": Value::Null,
        "preview": Value::Null,
        "latest_deployment": latest_deployment,
        "waiting": [],
    })
}

pub async fn list_secrets(hub: &Arc<Hub>, repo: &Repo, scope: ConfigScope) -> Result<Vec<SecretMeta>, Refusal> {
    let (prov, slug) = provider_for(hub, repo).await?;
    let mut out = Vec::new();
    let mut cursor = None;
    for _ in 0..10 {
        match prov.list_secrets(&slug, scope.clone(), PageQuery { cursor: cursor.take(), limit: Some(100) }, IfNoneMatch::NONE).await? {
            Conditional::Fresh { value, .. } => {
                out.extend(value.items);
                cursor = value.next_cursor;
                if cursor.is_none() {
                    break;
                }
            }
            Conditional::NotModified => break,
        }
    }
    Ok(out)
}

/// Fetches the scope's public key, seals `plaintext` locally with offline LibSodium
/// `crypto_box_seal`, and upserts the pre-sealed secret through [`CiProvider::upsert_secret`].
pub async fn set_secret(hub: &Arc<Hub>, repo: &Repo, scope: ConfigScope, name: &str, plaintext: &str) -> Result<(), Refusal> {
    check_config_name(name)?;
    let (prov, slug) = provider_for(hub, repo).await?;
    let pk = prov.get_secrets_public_key(&slug, scope.clone()).await?;
    let encrypted_value_b64 = super::seal::seal_base64(&pk.key_b64, plaintext.as_bytes()).map_err(|e| Refusal::Unavailable(format!("sealing secret: {e:#}")))?;
    prov.upsert_secret(&slug, scope, SealedSecret { name: name.to_ascii_uppercase(), key_id: pk.key_id, encrypted_value_b64 }).await
}

pub async fn delete_secret(hub: &Arc<Hub>, repo: &Repo, scope: ConfigScope, name: &str) -> Result<(), Refusal> {
    let (prov, slug) = provider_for(hub, repo).await?;
    prov.delete_secret(&slug, scope, name).await
}

pub async fn list_variables(hub: &Arc<Hub>, repo: &Repo, scope: ConfigScope) -> Result<Vec<Variable>, Refusal> {
    let (prov, slug) = provider_for(hub, repo).await?;
    let mut out = Vec::new();
    let mut cursor = None;
    for _ in 0..10 {
        match prov.list_variables(&slug, scope.clone(), PageQuery { cursor: cursor.take(), limit: Some(100) }, IfNoneMatch::NONE).await? {
            Conditional::Fresh { value, .. } => {
                out.extend(value.items);
                cursor = value.next_cursor;
                if cursor.is_none() {
                    break;
                }
            }
            Conditional::NotModified => break,
        }
    }
    Ok(out)
}

pub async fn set_variable(hub: &Arc<Hub>, repo: &Repo, scope: ConfigScope, name: &str, value: &str) -> Result<(), Refusal> {
    let (prov, slug) = provider_for(hub, repo).await?;
    prov.upsert_variable(&slug, scope, UpsertVariable { name: name.to_ascii_uppercase(), value: value.to_owned() }).await
}

pub async fn delete_variable(hub: &Arc<Hub>, repo: &Repo, scope: ConfigScope, name: &str) -> Result<(), Refusal> {
    let (prov, slug) = provider_for(hub, repo).await?;
    prov.delete_variable(&slug, scope, name).await
}

// ------------------------------------------------------------------ pure parsers & security helpers

fn enc(s: &str) -> String {
    crate::ci::cli::enc(s)
}

fn str_field(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or_default().to_owned()
}

fn id_string(v: Option<&Value>) -> String {
    match v {
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

fn check_segment<'a>(what: &'static str, raw: &'a str) -> Result<&'a str, Refusal> {
    let s = raw.trim();
    if s.is_empty() || s == "." || s == ".." {
        return Err(Refusal::Invalid { what, why: "must be a non-empty path segment (not `.` or `..`)".into() });
    }
    if s.bytes().any(|b| b < 0x20 || b == 0x7f || matches!(b, b'/' | b'\\' | b'?' | b'#' | b'@')) {
        return Err(Refusal::Invalid { what, why: "contains forbidden path or control characters".into() });
    }
    Ok(s)
}

fn check_numeric_id<'a>(what: &'static str, raw: &'a str) -> Result<&'a str, Refusal> {
    let s = raw.trim();
    if s.is_empty() || s.len() > 24 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Refusal::Invalid { what, why: "must be a positive numeric GitHub ID".into() });
    }
    Ok(s)
}

fn workflow_id_segment(workflow: &str) -> Result<&str, Refusal> {
    let w = workflow.trim();
    if w.is_empty() {
        return Err(Refusal::Invalid { what: "workflow", why: "must not be empty".into() });
    }
    let mut last = "";
    for part in w.split('/') {
        last = check_segment("workflow", part)?;
    }
    check_segment("workflow", last)
}

fn secrets_prefix(repo: &str, scope: &ConfigScope) -> Result<String, Refusal> {
    match scope {
        ConfigScope::Repository => Ok(format!("/repos/{repo}/actions/secrets")),
        ConfigScope::Environment { name } => {
            let checked = check_segment("environment", name)?;
            Ok(format!("/repos/{repo}/environments/{}/secrets", enc(checked)))
        }
    }
}

fn variables_prefix(repo: &str, scope: &ConfigScope) -> Result<String, Refusal> {
    match scope {
        ConfigScope::Repository => Ok(format!("/repos/{repo}/actions/variables")),
        ConfigScope::Environment { name } => {
            let checked = check_segment("environment", name)?;
            Ok(format!("/repos/{repo}/environments/{}/variables", enc(checked)))
        }
    }
}

/// Extracts `rel="next"` URL from an RFC 8288 `Link` header if and only if it stays on the same
/// origin and API path prefix as `api` (prevents SSRF via crafted Link headers and handles commas
/// inside `<...>` URIs or quoted parameters cleanly).
pub(crate) fn parse_link_next(header: &str, api: &str) -> Option<String> {
    let mut rest = header;
    while !rest.is_empty() {
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ',');
        let Some(after_open) = rest.strip_prefix('<') else {
            match rest.find(',') {
                Some(idx) => {
                    rest = rest.get(idx + 1..).unwrap_or_default();
                    continue;
                }
                None => break,
            }
        };
        let Some(close_idx) = after_open.find('>') else {
            break;
        };
        let url = after_open.get(..close_idx)?.trim();
        let tail = after_open.get(close_idx + 1..).unwrap_or_default();
        let mut in_quotes = false;
        let mut escaped = false;
        let mut end_idx = tail.len();
        for (i, ch) in tail.char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            if in_quotes {
                if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    in_quotes = false;
                }
            } else if ch == '"' {
                in_quotes = true;
            } else if ch == ',' {
                end_idx = i;
                break;
            }
        }
        let params_str = tail.get(..end_idx).unwrap_or_default();
        rest = tail.get(end_idx.saturating_add(1)..).unwrap_or_default();
        let is_next = params_str.split(';').skip(1).any(|p| {
            let Some((k, v)) = p.split_once('=') else { return false };
            if !k.trim().eq_ignore_ascii_case("rel") {
                return false;
            }
            let v = v.trim().trim_matches('"');
            v.split_ascii_whitespace().any(|tok| tok.eq_ignore_ascii_case("next"))
        });
        if is_next && same_api_scope(api, url) {
            return Some(url.to_owned());
        }
    }
    None
}

fn uri_origin(url: &str) -> Option<(String, String, u16)> {
    let uri: http::Uri = url.parse().ok()?;
    let scheme = uri.scheme_str()?.to_ascii_lowercase();
    let host = uri.host()?.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "https" => 443,
        "http" => 80,
        _ => return None,
    };
    let port = uri.port_u16().unwrap_or(default_port);
    Some((scheme, host, port))
}

fn same_origin(base: &str, candidate: &str) -> bool {
    uri_origin(base).zip(uri_origin(candidate)).is_some_and(|(a, b)| a == b)
}

/// Checks that `candidate` stays on the same origin as `api`, carries no embedded userinfo,
/// contains no `..` path traversal segments, and stays under `api`'s path prefix (e.g. `/api/v3`
/// on GitHub Enterprise Server).
fn same_api_scope(api: &str, candidate: &str) -> bool {
    if !same_origin(api, candidate) {
        return false;
    }
    let (Ok(api_uri), Ok(cand_uri)) = (api.parse::<http::Uri>(), candidate.parse::<http::Uri>()) else {
        return false;
    };
    if cand_uri.authority().is_some_and(|a| a.as_str().contains('@')) {
        return false;
    }
    let cand_path = cand_uri.path();
    if cand_path.split('/').any(|s| {
        let low = s.to_ascii_lowercase();
        matches!(low.as_str(), ".." | "%2e%2e" | ".%2e" | "%2e.")
    }) {
        return false;
    }
    let prefix = api_uri.path().trim_end_matches('/');
    if prefix.is_empty() {
        cand_path.starts_with('/')
    } else {
        cand_path == prefix || cand_path.strip_prefix(prefix).is_some_and(|rest| rest.starts_with('/'))
    }
}

/// Validates a `302` redirect `Location` URL for artifact/log downloads:
/// - Rejects embedded userinfo (`user:pass@host`) and non-HTTPS schemes in production.
/// - Requires `https://` AND host matching either the HTTPS API's own host or GitHub's official
///   storage domains (`github.com`, `*.github.com`, `githubusercontent.com`,
///   `*.githubusercontent.com`, `*.blob.core.windows.net`).
/// - Under `#[cfg(test)]` ONLY, permits `http://` loopback redirects (`127.0.0.1`, `::1`,
///   `localhost`) matching an `http://` loopback test mock API origin.
pub(crate) fn validate_redirect_url(api: &str, location: &str) -> Result<String, Refusal> {
    let trimmed = location.trim();
    let uri: http::Uri = trimmed.parse().map_err(|_| Refusal::Invalid { what: "redirect location", why: format!("malformed URI {trimmed:?}") })?;
    if uri.authority().is_some_and(|a| a.as_str().contains('@')) {
        return Err(Refusal::Invalid { what: "redirect location", why: "credentials in redirect URL are forbidden".into() });
    }
    let Some(scheme) = uri.scheme_str() else {
        return Err(Refusal::Invalid { what: "redirect location", why: "missing URL scheme".into() });
    };
    let Some(host) = uri.host().map(str::to_ascii_lowercase) else {
        return Err(Refusal::Invalid { what: "redirect location", why: "missing host".into() });
    };
    let (api_scheme, api_host, _) = uri_origin(api).ok_or_else(|| Refusal::Invalid { what: "api url", why: format!("invalid API origin {api:?}") })?;

    #[cfg(test)]
    if api_scheme == "http" && matches!(api_host.as_str(), "127.0.0.1" | "::1" | "localhost") {
        if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") || host != api_host {
            return Err(Refusal::Invalid { what: "redirect location", why: format!("redirect host {host:?} does not match loopback API host {api_host:?}") });
        }
        return Ok(trimmed.to_owned());
    }

    if !scheme.eq_ignore_ascii_case("https") {
        return Err(Refusal::Invalid { what: "redirect location", why: format!("refusing non-HTTPS redirect scheme {scheme:?}") });
    }
    let allowed = (api_scheme == "https" && host == api_host)
        || host == "github.com"
        || host.ends_with(".github.com")
        || host == "githubusercontent.com"
        || host.ends_with(".githubusercontent.com")
        || host.ends_with(".blob.core.windows.net");
    if !allowed {
        return Err(Refusal::Invalid { what: "redirect location", why: format!("host {host:?} is not on the GitHub download allowlist") });
    }
    Ok(trimmed.to_owned())
}

fn parse_status(s: &str) -> RunStatus {
    match s {
        "in_progress" | "running" => RunStatus::Running,
        "waiting" => RunStatus::Waiting,
        "completed" => RunStatus::Completed,
        _ => RunStatus::Queued,
    }
}

fn parse_conclusion(s: Option<&str>) -> Option<Conclusion> {
    match s? {
        "success" => Some(Conclusion::Success),
        "failure" | "startup_failure" => Some(Conclusion::Failure),
        "cancelled" | "canceled" => Some(Conclusion::Cancelled),
        "skipped" => Some(Conclusion::Skipped),
        "timed_out" => Some(Conclusion::TimedOut),
        "neutral" => Some(Conclusion::Neutral),
        "action_required" => Some(Conclusion::ActionRequired),
        "stale" => Some(Conclusion::Stale),
        _ => None,
    }
}

fn conclusion_str(c: Conclusion) -> &'static str {
    match c {
        Conclusion::Success => "success",
        Conclusion::Failure => "failure",
        Conclusion::Cancelled => "cancelled",
        Conclusion::Skipped => "skipped",
        Conclusion::TimedOut => "timed_out",
        Conclusion::Neutral => "neutral",
        Conclusion::ActionRequired => "action_required",
        Conclusion::Stale => "stale",
    }
}

fn github_status_param(s: RunStatus) -> &'static str {
    match s {
        RunStatus::Queued => "queued",
        RunStatus::Waiting => "waiting",
        RunStatus::Running => "in_progress",
        RunStatus::Completed => "completed",
    }
}

fn run_status_to_kiln(s: RunStatus, c: Option<Conclusion>) -> &'static str {
    match s {
        RunStatus::Queued | RunStatus::Waiting => "queued",
        RunStatus::Running => "running",
        RunStatus::Completed => kiln_status("completed", c.map(conclusion_str)),
    }
}

fn parse_workflow(v: &Value) -> Workflow {
    let state = match v.get("state").and_then(Value::as_str).unwrap_or_default() {
        "active" => WorkflowState::Active,
        "disabled_manually" => WorkflowState::DisabledManually,
        "disabled_inactivity" => WorkflowState::DisabledInactivity,
        "disabled_fork" => WorkflowState::DisabledFork,
        "deleted" => WorkflowState::Deleted,
        _ => WorkflowState::Unknown,
    };
    Workflow {
        external_id: id_string(v.get("id")),
        name: str_field(v, "name"),
        path: str_field(v, "path"),
        state,
        html_url: str_field(v, "html_url"),
        created_at: unix(v.get("created_at")).unwrap_or(0),
        updated_at: unix(v.get("updated_at")).unwrap_or(0),
    }
}

fn parse_run(v: &Value) -> Run {
    let status = parse_status(v.get("status").and_then(Value::as_str).unwrap_or_default());
    let conclusion = parse_conclusion(v.get("conclusion").and_then(Value::as_str));
    let updated_at = unix(v.get("updated_at")).unwrap_or(0);
    let finished_at = status.is_terminal().then_some(updated_at).filter(|t| *t > 0);
    Run {
        external_id: id_string(v.get("id")),
        number: v.get("run_number").and_then(Value::as_u64).unwrap_or(0),
        attempt: v.get("run_attempt").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()).unwrap_or(1),
        workflow_id: id_string(v.get("workflow_id")),
        workflow_name: str_field(v, "name"),
        workflow_path: str_field(v, "path"),
        display_title: v.get("display_title").and_then(Value::as_str).map(str::to_owned),
        event: str_field(v, "event"),
        branch: str_field(v, "head_branch"),
        sha: str_field(v, "head_sha"),
        actor: v.pointer("/triggering_actor/login").or_else(|| v.pointer("/actor/login")).and_then(Value::as_str).unwrap_or_default().to_owned(),
        status,
        conclusion,
        html_url: str_field(v, "html_url"),
        created_at: unix(v.get("created_at")).unwrap_or(0),
        started_at: unix(v.get("run_started_at")),
        finished_at,
        updated_at,
        debug_logging: false,
    }
}

fn parse_job(j: &Value) -> Job {
    let status = parse_status(j.get("status").and_then(Value::as_str).unwrap_or_default());
    let conclusion = parse_conclusion(j.get("conclusion").and_then(Value::as_str));
    let name = str_field(j, "name");
    let steps = j
        .get("steps")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|st| Step {
            number: st.get("number").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()).unwrap_or(0),
            name: str_field(st, "name"),
            status: parse_status(st.get("status").and_then(Value::as_str).unwrap_or_default()),
            conclusion: parse_conclusion(st.get("conclusion").and_then(Value::as_str)),
            started_at: unix(st.get("started_at")),
            finished_at: unix(st.get("completed_at")),
        })
        .collect();
    Job {
        external_id: id_string(j.get("id")),
        job_key: name.clone(),
        name,
        run_id: id_string(j.get("run_id")),
        run_attempt: j.get("run_attempt").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()).unwrap_or(1),
        status,
        conclusion,
        runner_name: j.get("runner_name").and_then(Value::as_str).filter(|r| !r.is_empty()).map(str::to_owned),
        labels: j.get("labels").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect(),
        html_url: str_field(j, "html_url"),
        started_at: unix(j.get("started_at")),
        finished_at: unix(j.get("completed_at")),
        steps,
    }
}

fn parse_artifact(a: &Value, run_id: &str) -> Artifact {
    Artifact {
        external_id: id_string(a.get("id")),
        name: str_field(a, "name"),
        size_bytes: a.get("size_in_bytes").and_then(Value::as_u64).unwrap_or(0),
        digest: a.get("digest").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned),
        expired: a.get("expired").and_then(Value::as_bool).unwrap_or(false),
        created_at: unix(a.get("created_at")).unwrap_or(0),
        expires_at: unix(a.get("expires_at")),
        run_id: run_id.to_owned(),
    }
}

fn parse_cache(c: &Value) -> CacheEntry {
    CacheEntry {
        external_id: id_string(c.get("id")),
        key: str_field(c, "key"),
        git_ref: str_field(c, "ref"),
        version: str_field(c, "version"),
        size_bytes: c.get("size_in_bytes").and_then(Value::as_u64).unwrap_or(0),
        created_at: unix(c.get("created_at")).unwrap_or(0),
        last_accessed_at: unix(c.get("last_accessed_at")).unwrap_or(0),
    }
}

fn parse_pending_deployment(p: &Value) -> PendingDeployment {
    let reviewers = p
        .get("reviewers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|r| {
            r.pointer("/reviewer/login")
                .or_else(|| r.pointer("/reviewer/slug"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    PendingDeployment {
        environment_id: id_string(p.pointer("/environment/id")),
        environment_name: p.pointer("/environment/name").and_then(Value::as_str).unwrap_or_default().to_owned(),
        wait_timer_minutes: p.get("wait_timer").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()).unwrap_or(0),
        wait_timer_started_at: unix(p.get("wait_timer_started_at")),
        current_user_can_approve: p.get("current_user_can_approve").and_then(Value::as_bool).unwrap_or(false),
        reviewers,
    }
}

fn parse_environment(e: &Value, latest_deployment: Option<DeploymentSummary>) -> Environment {
    let mut protection = EnvironmentProtection::default();
    for rule in e.get("protection_rules").and_then(Value::as_array).into_iter().flatten() {
        match rule.get("type").and_then(Value::as_str).unwrap_or_default() {
            "required_reviewers" => {
                if let Some(prevent) = rule.get("prevent_self_review").and_then(Value::as_bool) {
                    protection.prevent_self_review = prevent;
                }
                for rev in rule.get("reviewers").and_then(Value::as_array).into_iter().flatten() {
                    let kind = rev.get("type").and_then(Value::as_str).unwrap_or_default();
                    if let Some(name) = rev.pointer("/reviewer/login").and_then(Value::as_str) {
                        protection.reviewers.push(name.to_owned());
                    } else if let Some(slug) = rev.pointer("/reviewer/slug").and_then(Value::as_str) {
                        let label = if kind.eq_ignore_ascii_case("team") { format!("team:{slug}") } else { slug.to_owned() };
                        protection.reviewers.push(label);
                    }
                }
            }
            "wait_timer" => {
                if let Some(m) = rule.get("wait_timer").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()) {
                    protection.wait_timer_minutes = m;
                }
            }
            _ => {}
        }
    }
    if let Some(bp) = e.get("deployment_branch_policy").filter(|v| v.is_object()) {
        if bp.get("protected_branches").and_then(Value::as_bool) == Some(true) {
            protection.branch_policy = BranchPolicy::ProtectedBranches;
        } else if bp.get("custom_branch_policies").and_then(Value::as_bool) == Some(true) {
            protection.branch_policy = BranchPolicy::Custom { branches: Vec::new(), tags: Vec::new() };
        }
    }
    Environment {
        external_id: id_string(e.get("id")),
        name: str_field(e, "name"),
        url: e.get("html_url").and_then(Value::as_str).filter(|u| !u.is_empty()).map(str::to_owned),
        protection,
        latest_deployment,
        created_at: unix(e.get("created_at")).unwrap_or(0),
        updated_at: unix(e.get("updated_at")).unwrap_or(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn w23_r03_shapes() {
        let run = json!({ "id": 30433642, "name": "ci", "path": ".github/workflows/ci.yml", "display_title": "fix: x", "event": "push", "head_branch": "main", "head_sha": "abc",
                          "status": "completed", "conclusion": "failure", "run_number": 7, "run_attempt": 2, "html_url": "https://github.com/acme/app/actions/runs/30433642",
                          "created_at": "2026-10-18T12:00:00Z", "run_started_at": "2026-10-18T12:00:05Z", "updated_at": "2026-10-18T12:03:00Z", "actor": { "login": "ada" } });
        let r = ext_run(&run);
        assert_eq!((r.external_id.as_str(), r.status.as_str(), r.attempt, r.number, r.actor.as_str()), ("30433642", "failed", 2, 7, "ada"));
        assert_eq!(r.finished_at.zip(r.started_at).map(|(f, s)| f - s), Some(175));
        let jobs = json!({ "jobs": [{ "id": 399444496, "name": "build", "status": "completed", "conclusion": "success", "runner_name": "r1", "labels": ["ubuntu-latest"],
                                      "started_at": "2026-10-18T12:00:06Z", "completed_at": "2026-10-18T12:01:00Z", "html_url": "u",
                                      "steps": [{ "name": "Set up job", "status": "completed", "conclusion": "success", "number": 1 }, { "name": "test", "status": "in_progress", "conclusion": null, "number": 2 }] }] });
        let j = ext_jobs(&jobs);
        assert_eq!(j.len(), 1);
        let first = j.first().cloned().unwrap_or_default();
        assert_eq!((first.status.as_str(), first.runner.as_deref(), first.steps.len()), ("succeeded", Some("r1"), 2));
        assert_eq!(first.steps.get(1).map(|s| s.status.as_str()), Some("running"));
    }

    /// AD-4: Link header pagination parser, HTTPS redirect host allowlist, and environment
    /// normalization shape (zero N+1).
    #[test]
    fn ad4_link_pagination_redirect_allowlist_and_env_normalization() {
        let api = "https://api.github.com";
        let link = r#"<https://api.github.com/repos/acme/app/actions/runs?page=2>; rel="next", <https://api.github.com/repos/acme/app/actions/runs?page=5>; rel="last""#;
        assert_eq!(parse_link_next(link, api).as_deref(), Some("https://api.github.com/repos/acme/app/actions/runs?page=2"));
        // RFC 8288: commas inside `<...>` URIs and quoted parameter values do not split link entries.
        let comma_link = r#"<https://api.github.com/repos/acme/app/actions/runs?filter=a,b&page=2>; title="next, page"; rel="next""#;
        assert_eq!(
            parse_link_next(comma_link, api).as_deref(),
            Some("https://api.github.com/repos/acme/app/actions/runs?filter=a,b&page=2")
        );
        // GHES `/api/v3` path prefix enforcement in Link headers:
        let ghes_api = "https://ghe.internal/api/v3";
        assert_eq!(
            parse_link_next(r#"<https://ghe.internal/api/v3/repos/acme/app/actions/runs?page=2>; rel="next""#, ghes_api).as_deref(),
            Some("https://ghe.internal/api/v3/repos/acme/app/actions/runs?page=2")
        );
        assert_eq!(parse_link_next(r#"<https://ghe.internal/admin/secret?page=2>; rel="next""#, ghes_api), None);
        assert_eq!(parse_link_next(r#"<https://ghe.internal/api/v3evil/repos?page=2>; rel="next""#, ghes_api), None);
        // Cross-origin Link cursor is rejected (SSRF protection).
        let evil = r#"<https://evil.example/repos/acme/app/actions/runs?page=2>; rel="next""#;
        assert_eq!(parse_link_next(evil, api), None);

        // Redirect allowlist: official GitHub/Azure blob HTTPS hosts pass; HTTP downgrade,
        // arbitrary hosts, metadata IPs, and embedded credentials are rejected.
        assert!(validate_redirect_url(api, "https://pipelines.actions.githubusercontent.com/dl/123.zip").is_ok());
        assert!(validate_redirect_url(api, "https://productionresultssa0.blob.core.windows.net/logs/1").is_ok());
        assert!(validate_redirect_url(api, "http://pipelines.actions.githubusercontent.com/dl/123.zip").is_err());
        assert!(validate_redirect_url(api, "https://169.254.169.254/latest/meta-data/").is_err());
        assert!(validate_redirect_url(api, "https://attacker.example/steal").is_err());
        assert!(validate_redirect_url(api, "https://user:pass@github.com/file").is_err());
        // Local mock API allows redirects only to its own host.
        assert!(validate_redirect_url("http://127.0.0.1:4242", "http://127.0.0.1:4242/blob/1").is_ok());
        assert!(validate_redirect_url("http://127.0.0.1:4242", "http://169.254.169.254/x").is_err());

        // Environment normalization matches UI `CiEnvironment` shape.
        let raw_env = json!({
            "id": 99,
            "name": "production",
            "html_url": "https://github.com/acme/app/deployments/activity_log?environment=production",
            "created_at": "2026-10-18T12:00:00Z",
            "updated_at": "2026-10-18T12:05:00Z",
            "protection_rules": [
                { "type": "wait_timer", "wait_timer": 10 },
                { "type": "required_reviewers", "prevent_self_review": true, "reviewers": [
                    { "type": "User", "reviewer": { "login": "ada" } },
                    { "type": "Team", "reviewer": { "slug": "platform" } }
                ] }
            ],
            "deployment_branch_policy": { "protected_branches": true, "custom_branch_policies": false }
        });
        let env = parse_environment(&raw_env, None);
        assert_eq!(env.name, "production");
        assert_eq!(env.protection.wait_timer_minutes, 10);
        assert!(env.protection.prevent_self_review);
        assert_eq!(env.protection.reviewers, vec!["ada".to_owned(), "team:platform".to_owned()]);
        assert_eq!(env.protection.branch_policy, BranchPolicy::ProtectedBranches);
        let ui_v = environment_to_ui_json("acme/app", &env);
        assert_eq!(ui_v.get("name"), Some(&json!("production")));
        assert_eq!(ui_v.get("repo"), Some(&json!("acme/app")));
        assert_eq!(ui_v.get("source"), Some(&json!("github-actions")));
        assert_eq!(ui_v.pointer("/protection/wait-timer"), Some(&json!(10)));
        assert_eq!(ui_v.pointer("/protection/prevent-self-review"), Some(&json!(true)));
    }

    /// AD-4: `resolve_job_external_id` maps `jobs.key` (which UI sends for `mode: "job"`),
    /// `jobs.id` UUID, and `jobs.external_id` cleanly to GitHub's numeric job id.
    #[test]
    fn ad4_resolve_job_external_id_maps_key_and_uuid() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            let repo = hub
                .store
                .upsert_repo(Repo {
                    id: "r-jobmap".into(),
                    name: "acme/jobmap".into(),
                    clone_url: "https://github.com/acme/jobmap.git".into(),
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
                external_id: "70001".into(),
                number: 1,
                name: "CI".into(),
                path: ".github/workflows/ci.yml".into(),
                event: "push".into(),
                branch: "main".into(),
                sha: "a".repeat(40),
                actor: "ada".into(),
                status: "failed".into(),
                conclusion: Some("failure".into()),
                attempt: 1,
                url: "https://github.com/acme/jobmap/actions/runs/70001".into(),
                created_at: 100,
                ..ExtRun::default()
            };
            let jobs = vec![ExtJob {
                external_id: "888001".into(),
                name: "build-linux".into(),
                status: "failed".into(),
                conclusion: Some("failure".into()),
                ..ExtJob::default()
            }];
            let run_id = super::super::record(&hub, &repo, GITHUB_ACTIONS, &run, Some(&jobs)).await?;
            let leg_id: String = hub.store.read(move |c| Ok(c.query_row("SELECT id FROM jobs WHERE run_id = ?1", [&run_id], |r| r.get(0))?)).await?;
            // Resolve by `jobs.key` (what UI sends!).
            assert_eq!(resolve_job_external_id(&hub, "70001", "build-linux").await?, "888001");
            // Resolve by kiln UUID `jobs.id`.
            assert_eq!(resolve_job_external_id(&hub, "70001", &leg_id).await?, "888001");
            // Resolve by provider `external_id` directly.
            assert_eq!(resolve_job_external_id(&hub, "70001", "888001").await?, "888001");
            Ok(())
        })
    }

    /// AD-4: Per-project PAT secret unlocks `"github-actions"` in `is_available` without any
    /// global GitHub App configured!
    #[test]
    fn ad4_pat_secret_unlocks_github_actions_per_project_without_global_app() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            github::forget();
            let repo = hub
                .store
                .upsert_repo(Repo {
                    id: "r-pat".into(),
                    name: "acme/pat-repo".into(),
                    clone_url: "https://github.com/acme/pat-repo.git".into(),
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
            let other = hub
                .store
                .upsert_repo(Repo {
                    id: "r-other".into(),
                    name: "acme/other-repo".into(),
                    clone_url: "https://github.com/acme/other-repo.git".into(),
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
            // Without credentials, neither repo has GHA available.
            assert!(!is_available(&hub, &repo).await);
            assert!(!is_available(&hub, &other).await);

            // Store a repo-scoped PAT secret for `r-pat` ONLY.
            let scope = crate::ci::secrets::Scope { kind: kiln_ci::secrets::ScopeKind::Repository, id: repo.id.clone() };
            crate::ci::secrets::set(&hub, &scope, "GH_PAT", "ghp_test_token_value", "admin").await.map_err(|e| anyhow!(e))?;
            assert!(is_available(&hub, &repo).await, "PAT secret must unlock github-actions for this project");
            assert!(!is_available(&hub, &other).await, "per-project isolation: unrelated repo stays unaffected");
            Ok(())
        })
    }

    /// AD-4 & RT-Fix-2 security regressions (Blockers #1, #2, P1 #2, P2 #6):
    /// 1) Untrusted `api_url`/`web_url` in `credential_binding.github` are ignored by `repo_target`.
    /// 2) Repo `credential_binding.github.secret` CANNOT read `ScopeKind::Server` secrets, AND
    ///    explicit `credential_binding.github.secret` fails closed when absent (no silent fallthrough
    ///    to `DEFAULT_PAT_SECRETS` or `github_token_file`).
    /// 3) `personal_oauth_token` strictly enforces `[sso.github]` enabled state AND host matching
    ///    (disabled SSO and cross-host `ghe.internal` vs `github.com` return `None`).
    /// 4) Repo `credential_binding.github.user` CANNOT spend another user's OAuth token, and
    ///    `resolve_hub_token` reports `TokenSource::Person` ONLY when the authenticated caller's
    ///    own GitHub OAuth token was used.
    #[test]
    fn ad4_security_repo_target_and_secret_and_oauth_isolation() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let secret_path = dir.path().join("gh-sso-secret");
            std::fs::write(&secret_path, "sso_client_secret_value\n")?;
            let token_file = dir.path().join("server-gh-token");
            std::fs::write(&token_file, "ghp_server_file_token\n")?;

            // (0) Disabled SSO MUST return `None` from `personal_oauth_token` (no bypass!).
            let hub_no_sso = crate::hub::tests::scratch_hub().await?;
            github::forget();
            let repo_no_sso = hub_no_sso
                .store
                .upsert_repo(Repo {
                    id: "r-nosso".into(),
                    name: "acme/nosso".into(),
                    clone_url: "https://github.com/acme/nosso.git".into(),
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
            let (s0, n0) = crate::ci::secrets::seal_master(&hub_no_sso, b"gho_alice_disabled_sso", b"sso-host-token")?;
            hub_no_sso
                .store
                .call(move |c| {
                    c.execute("INSERT INTO users (id, name, created_at, created_by) VALUES ('u-alice', 'alice', 1, 'admin')", [])?;
                    c.execute(
                        "INSERT INTO user_identities (provider, subject, user_id, login, created_at, last_at, token_sealed, token_nonce)
                         VALUES ('github', '1001', 'u-alice', 'alice', 100, 100, ?1, ?2)",
                        params![s0, n0],
                    )?;
                    Ok(())
                })
                .await?;
            assert_eq!(personal_oauth_token(&hub_no_sso, "u-alice", "https://github.com").await, None, "disabled [sso.github] must return None");
            assert!(!is_available_for(&hub_no_sso, &repo_no_sso, Some("u-alice")).await, "disabled [sso.github] must not unlock GHA");

            // Configure `[sso.github]` for `https://github.com`.
            let secret_path_main = secret_path.clone();
            let token_file_main = token_file.clone();
            let hub = crate::hub::tests::scratch_hub_with(move |cfg| {
                cfg.sso.github = Some(crate::config::sso::Provider {
                    client_id: Some("gh-client-id".into()),
                    client_secret_file: Some(secret_path_main),
                    web_url: Some("https://github.com".into()),
                    ..Default::default()
                });
                cfg.gitops.github_token_file = Some(token_file_main);
            })
            .await?;
            github::forget();
            let repo = hub
                .store
                .upsert_repo(Repo {
                    id: "r-sec".into(),
                    name: "acme/sec".into(),
                    clone_url: "https://github.com/acme/sec.git".into(),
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

            // Plant a server-scoped secret and another user ("alice")'s GitHub OAuth token.
            let srv_scope = crate::ci::secrets::Scope { kind: kiln_ci::secrets::ScopeKind::Server, id: String::new() };
            crate::ci::secrets::set(&hub, &srv_scope, "SERVER_ONLY_PAT", "ghp_server_secret_do_not_leak", "admin")
                .await
                .map_err(|e| anyhow!(e))?;
            let (sealed_alice, nonce_alice) = crate::ci::secrets::seal_master(&hub, b"gho_alice_personal_oauth", b"sso-host-token")?;
            hub.store
                .call(move |c| {
                    c.execute("INSERT INTO users (id, name, created_at, created_by) VALUES ('u-alice', 'alice', 1, 'admin'), ('u-bob', 'bob', 1, 'admin')", [])?;
                    c.execute(
                        "INSERT INTO user_identities (provider, subject, user_id, login, created_at, last_at, token_sealed, token_nonce)
                         VALUES ('github', '1001', 'u-alice', 'alice', 100, 100, ?1, ?2)",
                        params![sealed_alice, nonce_alice],
                    )?;
                    Ok(())
                })
                .await?;

            // Cross-host check: `[sso.github]` is on `github.com`, so targeting `ghe.internal` MUST return None!
            assert_eq!(personal_oauth_token(&hub, "u-alice", "https://ghe.internal").await, None, "cross-host OAuth token must never leak to ghe.internal");

            // Poison project_ci_config directly in SQLite (simulating a compromised peer or legacy row)
            // with untrusted api_url/web_url, server-scoped secret name, and another user's name.
            let mut cfg = hub.store.project_ci_config(repo.id.clone()).await?;
            cfg.credential_binding = json!({
                "github": {
                    "kind": "auto",
                    "api_url": "http://169.254.169.254/latest",
                    "web_url": "https://evil.example",
                    "secret": "SERVER_ONLY_PAT",
                    "user": "alice"
                }
            });
            hub.store.set_project_ci_config(cfg).await?;

            // (a) repo_target MUST derive origin strictly from server config, ignoring evil overrides.
            let (api, web, slug) = repo_target(&hub, &repo).await.ok_or_else(|| anyhow!("expected trusted target"))?;
            assert_eq!(api, hub.cfg.ci.github.api_url.trim_end_matches('/'));
            assert_eq!(web, hub.cfg.ci.github.web_url.trim_end_matches('/'));
            assert_eq!(slug, "acme/sec");

            // (b) & (c) Explicit `secret: "SERVER_ONLY_PAT"` MUST fail closed (neither server secret,
            // nor `github_token_file`, nor alice's OAuth token unlocks repo when actor is None or "u-bob").
            assert!(!is_available(&hub, &repo).await, "server secret, github_token_file, and other-user OAuth token must NOT unlock repo");
            assert!(!is_available_for(&hub, &repo, Some("u-bob")).await, "bob has no OAuth token and cannot borrow alice's");
            assert!(is_available_for(&hub, &repo, Some("u-alice")).await, "alice may unlock using her OWN OAuth token on matching SSO host");

            let none_res = resolve_hub_token(&hub, &repo, &slug, &web, &[], None, "actions:read").await;
            assert!(matches!(none_res, Err(Refusal::PermissionDenied { .. })), "must not steal server secret, file token, or alice's token: {none_res:?}");

            let bob_res = resolve_hub_token(&hub, &repo, &slug, &web, &[], Some("u-bob"), "deployments:write").await;
            assert!(matches!(bob_res, Err(Refusal::PermissionDenied { .. })), "bob must not inherit alice's token: {bob_res:?}");

            // Alice acting as herself on the matching SSO host gets her own token with TokenSource::Person.
            let (tok_a, src_a) = resolve_hub_token(&hub, &repo, &slug, &web, &[], Some("u-alice"), "deployments:write").await?;
            assert_eq!(tok_a, "gho_alice_personal_oauth");
            assert_eq!(src_a, TokenSource::Person);

            // (d) P2 #6 fail-closed: adding `GH_PAT` while `credential_binding.github.secret` explicitly
            // names absent `SERVER_ONLY_PAT` MUST STILL fail closed!
            let repo_scope = crate::ci::secrets::Scope { kind: kiln_ci::secrets::ScopeKind::Repository, id: repo.id.clone() };
            crate::ci::secrets::set(&hub, &repo_scope, "GH_PAT", "ghp_repo_scoped_pat", "admin").await.map_err(|e| anyhow!(e))?;
            let fail_closed = resolve_hub_token(&hub, &repo, &slug, &web, &[], Some("u-bob"), "deployments:write").await;
            assert!(matches!(fail_closed, Err(Refusal::PermissionDenied { .. })), "explicit absent secret must fail closed even when GH_PAT exists: {fail_closed:?}");

            // (e) Round-2 P2 fail-closed: explicit `kind: "app"` without a GitHub App installation
            // MUST fail closed and NEVER fall through to `GH_PAT` or `github_token_file`!
            let mut app_only = hub.store.project_ci_config(repo.id.clone()).await?;
            app_only.credential_binding = json!({ "github": { "kind": "app" } });
            hub.store.set_project_ci_config(app_only).await?;
            let app_fail = resolve_hub_token(&hub, &repo, &slug, &web, &[], Some("u-bob"), "actions:write").await;
            assert!(
                matches!(app_fail, Err(Refusal::PermissionDenied { .. })),
                "explicit kind=app without App installation must fail closed even when GH_PAT and github_token_file exist: {app_fail:?}"
            );

            // Clearing the explicit secret binding allows bob's fallback to resolve `GH_PAT` as TokenSource::Pat (NEVER TokenSource::Person!).
            let mut cleared = hub.store.project_ci_config(repo.id.clone()).await?;
            cleared.credential_binding = json!({});
            hub.store.set_project_ci_config(cleared).await?;
            let (tok_b, src_b) = resolve_hub_token(&hub, &repo, &slug, &web, &[], Some("u-bob"), "deployments:write").await?;
            assert_eq!(tok_b, "ghp_repo_scoped_pat");
            assert_eq!(src_b, TokenSource::Pat);
            assert_eq!(src_b.as_str(), "pat");
            Ok(())
        })
    }

    /// AD-4 security regression (Blocker #4): path traversal (`.`, `..`, separators), non-numeric
    /// GitHub IDs, and relative / host-injected `PageQuery.cursor` URLs are rejected before any
    /// HTTP request is sent.
    #[test]
    fn ad4_security_path_traversal_and_cursor_host_injection_rejected() {
        let prov = GitHubActionsProvider::with_token("https://api.github.com", "https://github.com", "ghp_tok");
        // Cursor host-injection / relative cursor / cross-origin cursor rejections:
        for bad_cursor in [
            "@attacker.example/x",
            ".attacker.example/x",
            "/repos/acme/app/actions/runs?page=2",
            "//attacker.example/repos/acme/app/actions/runs",
            "https://attacker.example/repos/acme/app/actions/runs?page=2",
            "https://user:pass@api.github.com/repos/acme/app/actions/runs?page=2",
            "http://api.github.com/repos/acme/app/actions/runs?page=2",
        ] {
            assert!(prov.full_url(Endpoint::Cursor(bad_cursor)).is_err(), "cursor {bad_cursor:?} must be rejected");
        }
        assert!(prov.full_url(Endpoint::Cursor("https://api.github.com/repos/acme/app/actions/runs?page=2")).is_ok());

        // GHES `/api/v3` path prefix enforcement in Endpoint::Cursor:
        let ghes = GitHubActionsProvider::with_token("https://ghe.internal/api/v3", "https://ghe.internal", "ghp_tok");
        assert!(ghes.full_url(Endpoint::Cursor("https://ghe.internal/api/v3/repos/acme/app/actions/runs?page=2")).is_ok());
        for bad_ghes in [
            "https://ghe.internal/admin/secret",
            "https://ghe.internal/api/v3evil/repos/acme/app",
            "https://ghe.internal/api/v3/../admin/secret",
            "https://ghe.internal/api/v3/%2e%2e/admin/secret",
            "https://ghe.internal/api/v3/%2E%2E/admin/secret",
            "https://ghe.internal/api/v3/.%2e/admin/secret",
            "https://ghe.internal/api/v3/%2e./admin/secret",
        ] {
            assert!(ghes.full_url(Endpoint::Cursor(bad_ghes)).is_err(), "GHES cursor {bad_ghes:?} must be rejected");
        }

        // Relative paths must begin with a single `/`.
        for bad_path in ["", "@attacker.example/x", "//evil.example/x", "repos/acme/app"] {
            assert!(prov.full_url(Endpoint::Path(bad_path)).is_err(), "path {bad_path:?} must be rejected");
        }

        // Segment traversal / injection rejections:
        for bad_seg in ["", " ", ".", "..", "a/b", "a\\b", "a?b=1", "a#frag", "a@b", "bad\nline"] {
            assert!(check_segment("segment", bad_seg).is_err(), "segment {bad_seg:?} must be rejected");
            assert!(secrets_prefix("acme/app", &ConfigScope::Environment { name: bad_seg.into() }).is_err());
            assert!(variables_prefix("acme/app", &ConfigScope::Environment { name: bad_seg.into() }).is_err());
        }
        for bad_wf in ["", ".", "..", ".github/workflows/..", ".github/workflows/.", ".github//ci.yml", "ci.yml?x=1"] {
            assert!(workflow_id_segment(bad_wf).is_err(), "workflow {bad_wf:?} must be rejected");
        }
        assert_eq!(workflow_id_segment(".github/workflows/ci.yml").ok(), Some("ci.yml"));

        // Numeric ID rejections:
        for bad_id in ["", "..", ".", "123/evil", "abc", "-1", "123?x=1"] {
            assert!(check_numeric_id("run_id", bad_id).is_err(), "numeric id {bad_id:?} must be rejected");
        }
        assert_eq!(check_numeric_id("run_id", "55501").ok(), Some("55501"));

        // Non-loopback HTTP redirect target is rejected even in test builds!
        assert!(validate_redirect_url("http://internal.corp:8080", "http://internal.corp:8080/blob").is_err());
    }

    /// AD-4 reliability regression (Blockers #6 & #7): persistent rate-limit buckets carry over
    /// across fresh `GitHubActionsProvider` instances for the same repo, and `evict_repo_caches`
    /// clears both rate state and poll ETags cleanly.
    #[test]
    fn ad4_rate_state_persists_across_instances_and_evicts() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            let repo = hub
                .store
                .upsert_repo(Repo {
                    id: "r-rate-persist".into(),
                    name: "acme/rate".into(),
                    clone_url: "https://github.com/acme/rate.git".into(),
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
            evict_repo_caches(&repo.id);
            let p1 = GitHubActionsProvider::for_repo(Arc::clone(&hub), repo.clone(), "https://api.github.com".into(), "https://github.com".into());
            p1.record_backoff(30_000);
            // Fresh provider instance (like next sync tick or next HTTP request) sees the backoff!
            let p2 = GitHubActionsProvider::for_repo(Arc::clone(&hub), repo.clone(), "https://api.github.com".into(), "https://github.com".into());
            assert!(matches!(p2.check_rate_limit(false), Err(Refusal::RateLimited { .. })), "backoff must persist across instances");

            poll_etags().lock().insert(format!("{}:https://api.github.com:acme/rate:auto:", repo.id), ("\"e1\"".into(), 1));
            evict_repo_caches(&repo.id);
            assert!(p2.check_rate_limit(false).is_ok(), "evict_repo_caches must clear rate state");
            assert!(
                !poll_etags().lock().keys().any(|k| k.starts_with("r-rate-persist:")),
                "evict_repo_caches must clear repo poll ETags"
            );
            Ok(())
        })
    }

    /// AD-4 Mock GitHub REST `2026-03-10` integration test (loopback HTTP mock server):
    /// covers ALL 18 UI-driven operations on `GitHubActionsProvider`, `X-GitHub-Api-Version: 2026-03-10`,
    /// ETag `304 Not Modified`, `Link` pagination, `200 OK` `workflow_dispatch`, streaming `302`
    /// redirect with `Authorization` header stripping, `enable_debug_logging` rerun, caches,
    /// pending deployment review with actor OAuth token, normalized environments, and Secrets
    /// (`crypto_box_seal` verified with `crypto_box_seal_open`!) & Variables CRUD.
    #[test]
    fn ad4_mock_github_rest_2026_03_10_all_18_operations() -> anyhow::Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use base64::Engine as _;
        use crate::http::server::{self as srv, Request, Response};

        struct MockState {
            api_base: String,
            versions_seen: Mutex<Vec<String>>,
            redirect_had_auth: Mutex<Vec<bool>>,
            sealed_secret_received: Mutex<Option<(String, String)>>,
            rerun_debug_seen: Mutex<Option<bool>>,
            review_auth_seen: Mutex<Option<String>>,
            wf_disabled: Mutex<bool>,
            var_created: Mutex<Option<String>>,
            deleted_artifact: Mutex<Option<String>>,
            deleted_cache: Mutex<Option<String>>,
            force_cancelled: Mutex<bool>,
            repo_dispatched: Mutex<Option<String>>,
            runs_hits: AtomicUsize,
            pub_key_b64: String,
        }

        struct MockHandler(Arc<MockState>);

        impl srv::Handler for MockHandler {
            async fn handle(self: Arc<Self>, req: Request) -> Response {
                let method = req.method().as_str().to_owned();
                let path = req.uri().path().to_owned();
                let query = req.uri().query().unwrap_or_default().to_owned();
                let auth = req.headers().get("authorization").and_then(|v| v.to_str().ok()).map(str::to_owned);
                let ver = req.headers().get("x-github-api-version").and_then(|v| v.to_str().ok()).map(str::to_owned);
                let inm = req.headers().get("if-none-match").and_then(|v| v.to_str().ok()).map(str::to_owned);
                let raw = srv::body_bytes(req.into_body(), 1 << 20).await.unwrap_or_default();
                let body: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);

                // Redirected storage endpoints MUST NOT receive Authorization!
                if path.starts_with("/storage/") {
                    self.0.redirect_had_auth.lock().push(auth.is_some());
                    if path == "/storage/artifact.zip" {
                        let payload = vec![b'Z'; 4096];
                        return srv::response(http::StatusCode::OK, "application/zip", srv::full(payload));
                    }
                    if path == "/storage/job.log" {
                        let log = "2026-10-18T12:00:01.0000000Z ##[group]Run cargo test\n2026-10-18T12:00:02.5000000Z running 3 tests\n2026-10-18T12:00:03.0000000Z ok\n2026-10-18T12:00:03.1000000Z ##[endgroup]\n";
                        return srv::response(http::StatusCode::OK, "text/plain; charset=utf-8", srv::full(log));
                    }
                }

                if let Some(v) = ver {
                    self.0.versions_seen.lock().push(v);
                }

                match (method.as_str(), path.as_str()) {
                    ("GET", "/repos/acme/app/actions/workflows") => {
                        let resp = srv::json(
                            http::StatusCode::OK,
                            &json!({ "total_count": 1, "workflows": [{ "id": 11, "name": "CI", "path": ".github/workflows/ci.yml", "state": "active", "html_url": "https://github.com/acme/app/blob/main/.github/workflows/ci.yml", "created_at": "2026-10-01T00:00:00Z", "updated_at": "2026-10-02T00:00:00Z" }] }),
                        );
                        srv::with_header(resp, http::header::ETAG, "\"wf-v1\"")
                    }
                    ("PUT", "/repos/acme/app/actions/workflows/ci.yml/disable") => {
                        *self.0.wf_disabled.lock() = true;
                        srv::status(http::StatusCode::NO_CONTENT)
                    }
                    ("PUT", "/repos/acme/app/actions/workflows/ci.yml/enable") => {
                        *self.0.wf_disabled.lock() = false;
                        srv::status(http::StatusCode::NO_CONTENT)
                    }
                    ("POST", "/repos/acme/app/actions/workflows/ci.yml/dispatches") => {
                        srv::json(
                            http::StatusCode::OK,
                            &json!({ "workflow_run_id": 55501, "run_url": format!("{}/repos/acme/app/actions/runs/55501", self.0.api_base), "html_url": "https://github.com/acme/app/actions/runs/55501" }),
                        )
                    }
                    ("POST", "/repos/acme/app/dispatches") => {
                        *self.0.repo_dispatched.lock() = body.get("event_type").and_then(Value::as_str).map(str::to_owned);
                        srv::status(http::StatusCode::NO_CONTENT)
                    }
                    ("GET", "/repos/acme/app/actions/runs") => {
                        if inm.as_deref() == Some("\"runs-v1\"") {
                            return srv::status(http::StatusCode::NOT_MODIFIED);
                        }
                        self.0.runs_hits.fetch_add(1, Ordering::Relaxed);
                        if query.contains("page=2") {
                            let resp = srv::json(
                                http::StatusCode::OK,
                                &json!({ "total_count": 2, "workflow_runs": [{ "id": 55502, "name": "CI", "path": ".github/workflows/ci.yml", "event": "push", "head_branch": "main", "head_sha": "bbb", "status": "completed", "conclusion": "success", "run_number": 2, "run_attempt": 1, "html_url": "https://github.com/acme/app/actions/runs/55502", "created_at": "2026-10-18T12:00:00Z", "updated_at": "2026-10-18T12:01:00Z", "actor": { "login": "ada" } }] }),
                            );
                            return srv::with_header(resp, http::header::ETAG, "\"runs-v1\"");
                        }
                        let resp = srv::json(
                            http::StatusCode::OK,
                            &json!({ "total_count": 2, "workflow_runs": [{ "id": 55501, "name": "CI", "path": ".github/workflows/ci.yml", "event": "workflow_dispatch", "head_branch": "main", "head_sha": "aaa", "status": "completed", "conclusion": "failure", "run_number": 1, "run_attempt": 1, "html_url": "https://github.com/acme/app/actions/runs/55501", "created_at": "2026-10-18T12:00:00Z", "updated_at": "2026-10-18T12:01:00Z", "actor": { "login": "ada" } }] }),
                        );
                        let resp = srv::with_header(resp, http::header::ETAG, "\"runs-v1\"");
                        srv::with_header(resp, http::header::LINK, &format!("<{}/repos/acme/app/actions/runs?page=2>; rel=\"next\"", self.0.api_base))
                    }
                    ("GET", "/repos/acme/app/actions/runs/55501") => {
                        srv::json(
                            http::StatusCode::OK,
                            &json!({ "id": 55501, "name": "CI", "path": ".github/workflows/ci.yml", "event": "workflow_dispatch", "head_branch": "main", "head_sha": "aaa", "status": "completed", "conclusion": "failure", "run_number": 1, "run_attempt": 2, "html_url": "https://github.com/acme/app/actions/runs/55501", "created_at": "2026-10-18T12:00:00Z", "updated_at": "2026-10-18T12:01:00Z", "actor": { "login": "ada" } }),
                        )
                    }
                    ("GET", "/repos/acme/app/actions/runs/55501/jobs") => {
                        srv::json(
                            http::StatusCode::OK,
                            &json!({ "total_count": 1, "jobs": [{ "id": 77701, "run_id": 55501, "run_attempt": 1, "name": "test", "status": "completed", "conclusion": "failure", "html_url": "u", "steps": [{ "number": 1, "name": "cargo test", "status": "completed", "conclusion": "failure" }] }] }),
                        )
                    }
                    ("GET", "/repos/acme/app/actions/jobs/77701") => {
                        srv::json(
                            http::StatusCode::OK,
                            &json!({ "id": 77701, "run_id": 55501, "run_attempt": 1, "name": "test", "status": "completed", "conclusion": "failure", "html_url": "u", "steps": [{ "number": 1, "name": "cargo test", "status": "completed", "conclusion": "failure" }] }),
                        )
                    }
                    ("GET", "/repos/acme/app/actions/jobs/77701/logs") => {
                        srv::with_header(srv::status(http::StatusCode::FOUND), http::header::LOCATION, &format!("{}/storage/job.log", self.0.api_base))
                    }
                    ("POST", "/repos/acme/app/actions/runs/55501/force-cancel") => {
                        *self.0.force_cancelled.lock() = true;
                        srv::status(http::StatusCode::ACCEPTED)
                    }
                    ("POST", "/repos/acme/app/actions/jobs/77701/rerun") => {
                        *self.0.rerun_debug_seen.lock() = body.get("enable_debug_logging").and_then(Value::as_bool);
                        srv::status(http::StatusCode::CREATED)
                    }
                    ("GET", "/repos/acme/app/actions/runs/55501/artifacts") => {
                        srv::json(
                            http::StatusCode::OK,
                            &json!({ "total_count": 2, "artifacts": [
                                { "id": 9001, "name": "dist", "size_in_bytes": 4096, "digest": "sha256:abc", "expired": false, "created_at": "2026-10-18T12:00:00Z" },
                                { "id": 9002, "name": "old", "size_in_bytes": 100, "expired": true, "created_at": "2026-09-01T00:00:00Z" }
                            ] }),
                        )
                    }
                    ("GET", "/repos/acme/app/actions/artifacts/9001/zip") => {
                        srv::with_header(srv::status(http::StatusCode::FOUND), http::header::LOCATION, &format!("{}/storage/artifact.zip", self.0.api_base))
                    }
                    ("DELETE", "/repos/acme/app/actions/artifacts/9001") => {
                        *self.0.deleted_artifact.lock() = Some("9001".into());
                        srv::status(http::StatusCode::NO_CONTENT)
                    }
                    ("GET", "/repos/acme/app/actions/caches") => {
                        srv::json(http::StatusCode::OK, &json!({ "total_count": 1, "actions_caches": [{ "id": 301, "key": "cargo-1", "ref": "refs/heads/main", "version": "v1", "size_in_bytes": 2048, "created_at": "2026-10-18T12:00:00Z", "last_accessed_at": "2026-10-18T12:05:00Z" }] }))
                    }
                    ("GET", "/repos/acme/app/actions/cache/usage") => {
                        srv::json(http::StatusCode::OK, &json!({ "active_caches_count": 1, "active_caches_size_in_bytes": 2048 }))
                    }
                    ("DELETE", "/repos/acme/app/actions/caches/301") => {
                        *self.0.deleted_cache.lock() = Some("301".into());
                        srv::status(http::StatusCode::NO_CONTENT)
                    }
                    ("GET", "/repos/acme/app/actions/runs/55501/pending_deployments") => {
                        srv::json(http::StatusCode::OK, &json!([{ "environment": { "id": 44, "name": "prod" }, "wait_timer": 5, "current_user_can_approve": true, "reviewers": [{ "type": "User", "reviewer": { "login": "ada" } }] }]))
                    }
                    ("POST", "/repos/acme/app/actions/runs/55501/pending_deployments") => {
                        *self.0.review_auth_seen.lock() = auth;
                        srv::json(http::StatusCode::OK, &json!([{ "id": 44, "environment": "prod" }]))
                    }
                    ("GET", "/repos/acme/app/environments") => {
                        srv::json(http::StatusCode::OK, &json!({ "total_count": 1, "environments": [{ "id": 44, "name": "prod", "html_url": "https://github.com/acme/app/deployments", "protection_rules": [{ "type": "wait_timer", "wait_timer": 5 }], "created_at": "2026-10-01T00:00:00Z", "updated_at": "2026-10-01T00:00:00Z" }] }))
                    }
                    ("GET", "/repos/acme/app/environments/prod") => {
                        srv::json(http::StatusCode::OK, &json!({ "id": 44, "name": "prod", "html_url": "https://github.com/acme/app/deployments", "protection_rules": [{ "type": "wait_timer", "wait_timer": 5 }], "created_at": "2026-10-01T00:00:00Z", "updated_at": "2026-10-01T00:00:00Z" }))
                    }
                    ("GET", "/repos/acme/app/deployments") => srv::json(http::StatusCode::OK, &json!([])),
                    ("GET", "/repos/acme/app/actions/secrets/public-key") => {
                        srv::json(http::StatusCode::OK, &json!({ "key_id": "key-2026", "key": self.0.pub_key_b64 }))
                    }
                    ("PUT", "/repos/acme/app/actions/secrets/API_KEY") => {
                        *self.0.sealed_secret_received.lock() = Some((
                            body.get("key_id").and_then(Value::as_str).unwrap_or_default().to_owned(),
                            body.get("encrypted_value").and_then(Value::as_str).unwrap_or_default().to_owned(),
                        ));
                        srv::status(http::StatusCode::CREATED)
                    }
                    ("GET", "/repos/acme/app/actions/secrets") => {
                        srv::json(http::StatusCode::OK, &json!({ "total_count": 1, "secrets": [{ "name": "API_KEY", "created_at": "2026-10-18T12:00:00Z", "updated_at": "2026-10-18T12:00:00Z" }] }))
                    }
                    ("DELETE", "/repos/acme/app/actions/secrets/API_KEY") => srv::status(http::StatusCode::NO_CONTENT),
                    ("POST", "/repos/acme/app/actions/variables") => {
                        *self.0.var_created.lock() = body.get("value").and_then(Value::as_str).map(str::to_owned);
                        srv::status(http::StatusCode::CREATED)
                    }
                    ("GET", "/repos/acme/app/actions/variables") => {
                        srv::json(http::StatusCode::OK, &json!({ "total_count": 1, "variables": [{ "name": "DEPLOY_ENV", "value": "prod", "created_at": "2026-10-18T12:00:00Z", "updated_at": "2026-10-18T12:00:00Z" }] }))
                    }
                    ("DELETE", "/repos/acme/app/actions/variables/DEPLOY_ENV") => srv::status(http::StatusCode::NO_CONTENT),
                    _ => srv::json(http::StatusCode::NOT_FOUND, &json!({ "message": format!("unmocked {method} {path}") })),
                }
            }
        }

        crate::rt::block_on(async {
            let bob_sk: [u8; 32] = hex::decode("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb")?
                .try_into()
                .map_err(|_| anyhow!("sk len"))?;
            let bob_pk: [u8; 32] = hex::decode("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f")?
                .try_into()
                .map_err(|_| anyhow!("pk len"))?;
            let pub_key_b64 = base64::engine::general_purpose::STANDARD.encode(bob_pk);

            let tcp = hyper_rt::tcp::TcpListener::bind(std::net::SocketAddr::from(([127, 0, 0, 1], 0)), 64).map_err(|e| anyhow!("{e}"))?;
            let addr = tcp.local_addr().map_err(|e| anyhow!("{e}"))?;
            let api_base = format!("http://{addr}");
            let state = Arc::new(MockState {
                api_base: api_base.clone(),
                versions_seen: Mutex::default(),
                redirect_had_auth: Mutex::default(),
                sealed_secret_received: Mutex::default(),
                rerun_debug_seen: Mutex::default(),
                review_auth_seen: Mutex::default(),
                wf_disabled: Mutex::new(false),
                var_created: Mutex::default(),
                deleted_artifact: Mutex::default(),
                deleted_cache: Mutex::default(),
                force_cancelled: Mutex::new(false),
                repo_dispatched: Mutex::default(),
                runs_hits: AtomicUsize::new(0),
                pub_key_b64,
            });
            let handler = Arc::new(MockHandler(Arc::clone(&state)));
            crate::rt::spawn(async move {
                while let Ok(s) = tcp.accept().await {
                    let (h, r) = (Arc::clone(&handler), s.peer_addr().ok());
                    crate::rt::spawn(srv::serve_connection(crate::http::io::RtIo::new(s), h, r));
                }
            });

            let prov = GitHubActionsProvider::with_token(&api_base, "https://github.com", "ghp_service_tok")
                .allow_loopback_for_test()
                .with_actor_tokens(|a| (a == "ada").then(|| "gho_ada_human_token".to_owned()));

            // 1-2. Workflows list + disable/enable
            let wfs = prov.list_workflows("acme/app", PageQuery::first(10), IfNoneMatch::NONE).await?.into_fresh().ok_or_else(|| anyhow!("fresh"))?.0;
            assert_eq!(wfs.items.len(), 1);
            prov.set_workflow_enabled("acme/app", ".github/workflows/ci.yml", false).await?;
            assert!(*state.wf_disabled.lock());
            prov.set_workflow_enabled("acme/app", ".github/workflows/ci.yml", true).await?;
            assert!(!*state.wf_disabled.lock());

            // 3. workflow_dispatch 200 OK immediate run creation
            let disp = prov.workflow_dispatch("acme/app", WorkflowDispatch { workflow: ".github/workflows/ci.yml".into(), git_ref: "main".into(), inputs: BTreeMap::new() }).await?;
            assert_eq!(disp.external_id, "55501");

            // 4. repository_dispatch
            prov.repository_dispatch("acme/app", RepositoryDispatch { event_type: "release-ready".into(), client_payload: json!({ "v": 1 }) }).await?;
            assert_eq!(state.repo_dispatched.lock().as_deref(), Some("release-ready"));

            // 5. Runs list with Link pagination + ETag 304
            let (p1, etag) = prov.list_runs("acme/app", RunFilter::default(), PageQuery::first(1), IfNoneMatch::NONE).await?.into_fresh().ok_or_else(|| anyhow!("p1"))?;
            assert_eq!(p1.items.len(), 1);
            assert!(p1.next_cursor.is_some());
            let (p2, _) = prov.list_runs("acme/app", RunFilter::default(), PageQuery { cursor: p1.next_cursor, limit: Some(1) }, IfNoneMatch::NONE).await?.into_fresh().ok_or_else(|| anyhow!("p2"))?;
            assert_eq!(p2.items.first().map(|r| r.external_id.as_str()), Some("55502"));
            let nm = prov.list_runs("acme/app", RunFilter::default(), PageQuery::first(1), IfNoneMatch::etag(etag)).await?;
            assert!(nm.is_not_modified());

            // 6-7. Jobs + parsed per-step logs with ISO timestamps & 302 auth strip
            let jobs = prov.list_jobs("acme/app", "55501", None, PageQuery::first(10), IfNoneMatch::NONE).await?.into_fresh().ok_or_else(|| anyhow!("jobs"))?.0;
            assert_eq!(jobs.items.first().map(|j| j.external_id.as_str()), Some("77701"));
            let logs = prov.get_job_logs("acme/app", None, "77701", Some(1)).await?;
            assert_eq!(logs.steps.len(), 1);
            assert_eq!(logs.steps.first().map(|s| s.lines.len()), Some(2));
            assert!(logs.steps.first().and_then(|s| s.lines.first()).and_then(|l| l.timestamp_ms).is_some());

            // 8-9. Force-cancel & single-job rerun with enable_debug_logging
            assert_eq!(prov.cancel_run("acme/app", "55501", true).await?, CancelOutcome::Accepted);
            assert!(*state.force_cancelled.lock());
            let rr = prov.rerun("acme/app", "55501", RerunRequest { scope: RerunScope::Job { external_id: "77701".into() }, enable_debug_logging: true }).await?;
            assert_eq!(rr.attempt, 2);
            assert_eq!(*state.rerun_debug_seen.lock(), Some(true));

            // 10-12. Artifacts list (expired omitted), chunked streaming download (302 auth stripped), delete
            let arts = prov.list_artifacts("acme/app", "55501", PageQuery::first(10), IfNoneMatch::NONE).await?.into_fresh().ok_or_else(|| anyhow!("arts"))?.0;
            assert_eq!(arts.items.len(), 1, "expired artifact must be omitted");
            let mut stream = prov.download_artifact("acme/app", "9001").await?;
            let mut total = 0usize;
            while let Some(chunk) = stream.next_chunk(1024).await? {
                assert!(chunk.len() <= 1024);
                total = total.saturating_add(chunk.len());
            }
            assert_eq!(total, 4096);
            prov.delete_artifact("acme/app", "9001").await?;
            assert_eq!(state.deleted_artifact.lock().as_deref(), Some("9001"));

            // 13. Caches list, usage, delete
            let caches = prov.list_caches("acme/app", CacheFilter::default(), PageQuery::first(10), IfNoneMatch::NONE).await?.into_fresh().ok_or_else(|| anyhow!("caches"))?.0;
            assert_eq!(caches.items.len(), 1);
            let usage = prov.cache_usage("acme/app", IfNoneMatch::NONE).await?.into_fresh().ok_or_else(|| anyhow!("usage"))?.0;
            assert_eq!((usage.active_caches_count, usage.active_caches_size_bytes), (1, 2048));
            prov.delete_cache("acme/app", "301").await?;
            assert_eq!(state.deleted_cache.lock().as_deref(), Some("301"));

            // 14. Pending deployments + approval using signed-in user's OAuth token
            let pend = prov.list_pending_deployments("acme/app", "55501", Some("ada")).await?;
            assert_eq!(pend.len(), 1);
            let rev = prov.review_pending_deployment("acme/app", "55501", DeploymentReview { environment_ids: vec!["44".into()], decision: DeploymentDecision::Approved, comment: "ship it".into(), actor: Some("ada".into()) }).await?;
            assert_eq!(rev.len(), 1);
            assert_eq!(state.review_auth_seen.lock().as_deref(), Some("Bearer gho_ada_human_token"));

            // 15. Environments list & get
            let envs = prov.list_environments("acme/app", PageQuery::first(10), IfNoneMatch::NONE).await?.into_fresh().ok_or_else(|| anyhow!("envs"))?.0;
            assert_eq!(envs.items.first().map(|e| e.name.as_str()), Some("prod"));
            let env1 = prov.get_environment("acme/app", "prod", IfNoneMatch::NONE).await?.into_fresh().ok_or_else(|| anyhow!("env1"))?.0;
            assert_eq!(env1.protection.wait_timer_minutes, 5);

            // 16-17. Secrets (LibSodium crypto_box_seal verified with seal_open!) & Variables CRUD
            let pk = prov.get_secrets_public_key("acme/app", ConfigScope::Repository).await?;
            let sealed_b64 = super::super::seal::seal_base64(&pk.key_b64, b"super-secret-2026")?;
            prov.upsert_secret("acme/app", ConfigScope::Repository, SealedSecret { name: "API_KEY".into(), key_id: pk.key_id, encrypted_value_b64: sealed_b64 }).await?;
            let (kid, enc_b64) = state.sealed_secret_received.lock().clone().ok_or_else(|| anyhow!("secret not sent"))?;
            assert_eq!(kid, "key-2026");
            let raw_sealed = base64::engine::general_purpose::STANDARD.decode(&enc_b64)?;
            assert_eq!(super::super::seal::crypto_box_seal_open(&bob_sk, &bob_pk, &raw_sealed)?, b"super-secret-2026");
            let secs = prov.list_secrets("acme/app", ConfigScope::Repository, PageQuery::first(10), IfNoneMatch::NONE).await?.into_fresh().ok_or_else(|| anyhow!("secs"))?.0;
            assert_eq!(secs.items.first().map(|s| s.name.as_str()), Some("API_KEY"));
            prov.delete_secret("acme/app", ConfigScope::Repository, "API_KEY").await?;

            prov.upsert_variable("acme/app", ConfigScope::Repository, UpsertVariable { name: "DEPLOY_ENV".into(), value: "prod".into() }).await?;
            assert_eq!(state.var_created.lock().as_deref(), Some("prod"));
            let vars = prov.list_variables("acme/app", ConfigScope::Repository, PageQuery::first(10), IfNoneMatch::NONE).await?.into_fresh().ok_or_else(|| anyhow!("vars"))?.0;
            assert_eq!(vars.items.first().map(|v| v.value.as_str()), Some("prod"));
            prov.delete_variable("acme/app", ConfigScope::Repository, "DEPLOY_ENV").await?;

            // Global security assertions across all calls:
            let versions = state.versions_seen.lock().clone();
            assert!(!versions.is_empty() && versions.iter().all(|v| v == API_VERSION), "every GitHub API call must send 2026-03-10: {versions:?}");
            let auths = state.redirect_had_auth.lock().clone();
            assert_eq!(auths, vec![false, false], "302 redirected downloads must strip Authorization header");
            Ok(())
        })
    }
}
