//! GitHub as a git host (docs/ci.md W14-R10, W23; docs/deploy-api.md §7): the GitHub App kiln
//! acts through.
//! - **The App.** `[ci.github]`'s id and private key, or the App GitHub's manifest flow made (its
//!   key sealed in the store). It signs itself with RS256 JWTs and acts through installation tokens
//!   limited to one repository and the permissions a call needs, kept until shortly before they
//!   expire.
//! - **The host's calls** (`super::GitHost`): reading, committing through GitHub's Git Data API
//!   (blobs, a tree, a commit, then the branch moved only as a fast-forward of the commit it was made
//!   on), pushing, pull requests, statuses, deployments, templates, push webhooks.
//! - **Check runs for KilnCI's runs** of repositories on GitHub: one per run, made when it's
//!   queued and done with its conclusion; a new attempt gets a new check run, as GitHub Actions'
//!   re-runs do.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, bail};
use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::rsa::KeyPair;
use aws_lc_rs::signature::RSA_PKCS1_SHA256;
use base64::Engine as _;
use rusqlite::{OptionalExtension as _, params};
use serde_json::{Value, json};

use super::{Author, ChangeRef, ChangeState, CommitError, CommitStatus, Committed, Push, Reader};
use crate::http::client::Method;
use crate::hub::Hub;
use crate::store::Repo;

const B64URL: base64::engine::GeneralPurpose = base64::engine::general_purpose::URL_SAFE_NO_PAD;
const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

/// Unified GitHub REST API version across all kiln GitHub clients (AD-4).
pub const API_VERSION: &str = "2026-03-10";

/// The App.
pub struct App {
    pub id: u64,
    key: KeyPair,
    /// GitHub's REST API (`https://api.github.com`, or a GitHub Enterprise Server's `/api/v3`).
    pub api: String,
    /// GitHub's web origin.
    pub web: String,
    pub webhook_secret: Option<String>,
    pub slug: Option<String>,
    pub html_url: Option<String>,
}

/// An App's private key: PKCS#1 (`BEGIN RSA PRIVATE KEY`, as GitHub hands them out) or PKCS#8.
pub fn key_from_pem(pem: &str) -> anyhow::Result<KeyPair> {
    let body: String = pem.lines().map(str::trim).filter(|l| !l.starts_with("-----") && !l.is_empty()).collect();
    let der = B64.decode(body).context("the App's private key isn't PEM")?;
    if pem.contains("BEGIN RSA PRIVATE KEY") {
        KeyPair::from_der(&der).map_err(|_| anyhow!("the App's private key (PKCS#1) doesn't read"))
    } else {
        KeyPair::from_pkcs8(&der).map_err(|_| anyhow!("the App's private key (PKCS#8) doesn't read"))
    }
}

/// The App each server read last (by its data directory: a test's servers share a process), and when.
type Apps = HashMap<std::path::PathBuf, (Instant, Option<Arc<App>>)>;

fn cache() -> &'static parking_lot::Mutex<Apps> {
    static C: OnceLock<parking_lot::Mutex<Apps>> = OnceLock::new();
    C.get_or_init(Default::default)
}

/// The App kiln acts through: `[ci.github]`'s, else the one the manifest flow made; read again at
/// most every minute.
pub async fn app(hub: &Hub) -> Option<Arc<App>> {
    let key = hub.cfg.server.data_dir.clone();
    if let Some((at, a)) = cache().lock().get(&key)
        && at.elapsed() < Duration::from_secs(60)
    {
        return a.clone();
    }
    let a = match load(hub).await {
        Ok(a) => a.map(Arc::new),
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "the GitHub App can't be read");
            None
        }
    };
    cache().lock().insert(key, (Instant::now(), a.clone()));
    a
}

/// Forgets the App read last (the manifest flow made one).
pub fn forget() {
    cache().lock().clear();
}

const KEY_AAD: &[u8] = b"github-app-key";
const SECRET_AAD: &[u8] = b"github-app-webhook-secret";
const CLIENT_AAD: &[u8] = b"github-app-client-secret";

async fn load(hub: &Hub) -> anyhow::Result<Option<App>> {
    let c = &hub.cfg.ci.github;
    let (api, web) = (c.api_url.trim_end_matches('/').to_owned(), c.web_url.trim_end_matches('/').to_owned());
    if let (Some(id), Some(file)) = (c.app_id, c.private_key_file.clone()) {
        let pem = crate::rt::blocking(move || std::fs::read_to_string(&file).with_context(|| format!("{}", file.display()))).await??;
        let secret = match c.webhook_secret_file.clone() {
            Some(f) => crate::rt::blocking(move || std::fs::read_to_string(f).ok()).await?.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()),
            None => None,
        };
        return Ok(Some(App { id, key: key_from_pem(&pem)?, api, web, webhook_secret: secret, slug: None, html_url: None }));
    }
    #[allow(clippy::type_complexity)]
    let row: Option<(i64, Option<String>, Option<String>, Vec<u8>, Vec<u8>, Option<Vec<u8>>, Option<Vec<u8>>)> = hub
        .store
        .call(|c| Ok(c.query_row("SELECT app_id, slug, html_url, key_sealed, key_nonce, secret_sealed, secret_nonce FROM github_app WHERE id = 1", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?))).optional()?))
        .await?;
    let Some((id, slug, html_url, ks, kn, ss, sn)) = row else { return Ok(None) };
    let pem = String::from_utf8(crate::ci::secrets::open_master(hub, &ks, &kn, KEY_AAD)?)?;
    let webhook_secret = match (ss, sn) {
        (Some(s), Some(n)) => Some(String::from_utf8(crate::ci::secrets::open_master(hub, &s, &n, SECRET_AAD)?)?),
        _ => None,
    };
    Ok(Some(App { id: u64::try_from(id)?, key: key_from_pem(&pem)?, api, web, webhook_secret, slug, html_url }))
}

/// Keeps an App GitHub's manifest flow made (`/app-manifests/{code}/conversions`' answer).
pub async fn keep(hub: &Hub, made: &Value) -> anyhow::Result<u64> {
    let id = made.get("id").and_then(Value::as_u64).ok_or_else(|| anyhow!("GitHub's answer has no App id"))?;
    let pem = made.get("pem").and_then(Value::as_str).ok_or_else(|| anyhow!("GitHub's answer has no private key"))?;
    key_from_pem(pem)?;
    let (ks, kn) = crate::ci::secrets::seal_master(hub, pem.as_bytes(), KEY_AAD)?;
    let secret = made.get("webhook_secret").and_then(Value::as_str).filter(|s| !s.is_empty());
    let (ss, sn) = match secret {
        Some(s) => {
            let (a, b) = crate::ci::secrets::seal_master(hub, s.as_bytes(), SECRET_AAD)?;
            (Some(a), Some(b))
        }
        None => (None, None),
    };
    let (slug, html, client) = (made.get("slug").and_then(Value::as_str).map(str::to_owned), made.get("html_url").and_then(Value::as_str).map(str::to_owned), made.get("client_id").and_then(Value::as_str).map(str::to_owned));
    // Its OAuth client's secret, for signing people in with GitHub (W23-R08).
    let (cs, cn) = match made.get("client_secret").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        Some(s) => {
            let (a, b) = crate::ci::secrets::seal_master(hub, s.as_bytes(), CLIENT_AAD)?;
            (Some(a), Some(b))
        }
        None => (None, None),
    };
    let idi = i64::try_from(id)?;
    hub.store
        .call(move |c| {
            c.execute(
                "INSERT OR REPLACE INTO github_app (id, app_id, slug, client_id, html_url, key_sealed, key_nonce, secret_sealed, secret_nonce, client_secret_sealed, client_secret_nonce, created_at) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![idi, slug, client, html, ks, kn, ss, sn, cs, cn, crate::util::now_unix()],
            )?;
            Ok(())
        })
        .await?;
    forget();
    Ok(id)
}

/// How a call is made.
pub enum Auth<'a> {
    /// As the App itself (its JWT).
    App,
    Token(&'a str),
    None,
}

/// What GitHub said when a call didn't do what was asked.
pub fn said(v: &Value) -> String {
    v.get("message").and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| crate::util::truncate(&v.to_string(), 300).to_owned())
}

impl App {
    /// A JWT that is the App itself (GitHub takes ten minutes at most).
    pub fn jwt(&self) -> anyhow::Result<String> {
        let now = crate::util::now_unix();
        let head = B64URL.encode(serde_json::to_vec(&json!({ "alg": "RS256", "typ": "JWT" }))?);
        let body = B64URL.encode(serde_json::to_vec(&json!({ "iat": now - 60, "exp": now + 540, "iss": self.id }))?);
        let signing = format!("{head}.{body}");
        let mut sig = vec![0u8; self.key.public_modulus_len()];
        self.key.sign(&RSA_PKCS1_SHA256, &SystemRandom::new(), signing.as_bytes(), &mut sig).map_err(|_| anyhow!("signing the App's JWT failed"))?;
        Ok(format!("{signing}.{}", B64URL.encode(sig)))
    }

    /// The `owner/name` on GitHub of a repository whose clone URL is on this App's GitHub.
    pub fn name_of(&self, repo: &Repo) -> Option<String> {
        let (host, path) = super::split_url(&repo.clone_url)?;
        (host == super::host_of(&self.web)).then_some(path)
    }

    fn name(&self, repo: &Repo) -> anyhow::Result<String> {
        self.name_of(repo).ok_or_else(|| anyhow!("{} isn't on {}", repo.name, self.web))
    }

    /// One call to GitHub's API: its status and JSON (`null` when none).
    pub async fn call(&self, method: Method, path: &str, auth: Auth<'_>, body: Option<&Value>) -> anyhow::Result<(u16, Value)> {
        let client = crate::http::client::github()?;
        let url = if path.starts_with("http://") || path.starts_with("https://") { path.to_owned() } else { format!("{}{path}", self.api) };
        let mut req = client.request(method, &url).header("Accept", "application/vnd.github+json").header("X-GitHub-Api-Version", API_VERSION).header("User-Agent", "kiln").timeout(Duration::from_secs(30));
        req = match auth {
            Auth::App => req.bearer(&self.jwt()?),
            Auth::Token(t) => req.bearer(t),
            Auth::None => req,
        };
        if let Some(b) = body {
            req = req.json(b);
        }
        let resp = req.send().await.with_context(|| format!("GitHub: {url}"))?;
        let status = resp.status();
        let bytes = resp.bytes(32 << 20).await?;
        let v = if bytes.is_empty() { Value::Null } else { serde_json::from_slice(&bytes).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned())) };
        Ok((status, v))
    }

    /// A conditional GET (docs/ci.md W26-R20): its status, its ETag and its JSON; a 304 when `etag`
    /// still holds, which GitHub doesn't count against the rate limit.
    pub async fn get_if(&self, path: &str, token: &str, etag: Option<&str>) -> anyhow::Result<(u16, Option<String>, Value)> {
        let client = crate::http::client::github()?;
        let url = if path.starts_with("http://") || path.starts_with("https://") { path.to_owned() } else { format!("{}{path}", self.api) };
        let req = client.request(Method::Get, &url).header("Accept", "application/vnd.github+json").header("X-GitHub-Api-Version", API_VERSION).header("User-Agent", "kiln").bearer(token);
        super::mirror::send_if(req, etag).await.with_context(|| format!("GitHub: {url}"))
    }

    /// GitHub's GraphQL endpoint: `/graphql` beside github.com's REST API, an Enterprise Server's
    /// `/api/graphql` beside its `/api/v3`.
    pub fn graphql_url(&self) -> String {
        match self.api.trim_end_matches('/').strip_suffix("/api/v3") {
            Some(host) => format!("{host}/api/graphql"),
            None => format!("{}/graphql", self.api.trim_end_matches('/')),
        }
    }

    /// The App's installation for `owner/name`, or for an owner (`name` without a `/`).
    pub async fn installation(&self, name: &str) -> anyhow::Result<u64> {
        static C: OnceLock<parking_lot::Mutex<HashMap<String, (Instant, u64)>>> = OnceLock::new();
        let cache = C.get_or_init(Default::default);
        let key = format!("{}|{}|{name}", self.api, self.id);
        if let Some((at, id)) = cache.lock().get(&key)
            && at.elapsed() < Duration::from_secs(600)
        {
            return Ok(*id);
        }
        // An owner is an organization or a person.
        let paths = match name.split_once('/') {
            Some(_) => vec![format!("/repos/{name}/installation")],
            None => vec![format!("/orgs/{name}/installation"), format!("/users/{name}/installation")],
        };
        let mut said = 0;
        for path in paths {
            let (st, v) = self.call(Method::Get, &path, Auth::App, None).await?;
            if st == 200 {
                let id = v.get("id").and_then(Value::as_u64).ok_or_else(|| anyhow!("GitHub's installation has no id"))?;
                cache.lock().insert(key, (Instant::now(), id));
                return Ok(id);
            }
            said = st;
        }
        let install = self.html_url.as_deref().map(|u| format!(": install it at {u}/installations/new")).unwrap_or_default();
        bail!("the GitHub App isn't installed for {name} ({said}){install}");
    }

    /// A token of the installation for `name` (one repository, `owner/repo`, or every one an
    /// owner's installation covers) with `permissions` (GitHub's names, `read` or `write`), kept
    /// until five minutes before it expires.
    pub async fn token(&self, name: &str, permissions: &BTreeMap<String, String>) -> anyhow::Result<String> {
        self.token_lasting(name, permissions, 300).await
    }

    /// [`App::token`], one that lasts `secs` more at least (for a reader that keeps it: Argo CD).
    pub async fn token_lasting(&self, name: &str, permissions: &BTreeMap<String, String>, secs: i64) -> anyhow::Result<String> {
        static C: OnceLock<parking_lot::Mutex<HashMap<String, (i64, String)>>> = OnceLock::new();
        let cache = C.get_or_init(Default::default);
        let key = format!("{}|{}|{name}|{}", self.api, self.id, serde_json::to_string(permissions).unwrap_or_default());
        let now = crate::util::now_unix();
        if let Some((until, t)) = cache.lock().get(&key)
            && *until > now + secs
        {
            return Ok(t.clone());
        }
        let inst = self.installation(name).await?;
        let mut body = json!({ "permissions": permissions });
        if let (Some((_, repo)), Some(o)) = (name.split_once('/'), body.as_object_mut()) {
            o.insert("repositories".into(), json!([repo]));
        }
        let (st, v) = self.call(Method::Post, &format!("/app/installations/{inst}/access_tokens"), Auth::App, Some(&body)).await?;
        if st != 201 {
            bail!("GitHub made no token for {name} ({st}): {}", said(&v));
        }
        let token = v.get("token").and_then(Value::as_str).ok_or_else(|| anyhow!("GitHub's token answer has no token"))?.to_owned();
        let until = v.get("expires_at").and_then(Value::as_str).and_then(|s| time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok()).map_or(now + 3000, time::OffsetDateTime::unix_timestamp);
        cache.lock().insert(key, (until, token.clone()));
        Ok(token)
    }

    async fn token_for(&self, repo: &Repo, perms: &[(&str, &str)]) -> anyhow::Result<(String, String)> {
        let name = self.name(repo)?;
        let p: BTreeMap<String, String> = perms.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        let t = self.token(&name, &p).await?;
        Ok((name, t))
    }

    /// How git reads it: GitHub's URL and the installation's token as git's password.
    pub async fn reader(&self, repo: &Repo) -> anyhow::Result<Reader> {
        let (name, t) = self.token_for(repo, &[("contents", "read"), ("metadata", "read")]).await?;
        let basic = B64.encode(format!("x-access-token:{t}"));
        Ok(Reader { url: format!("{}/{name}.git", self.web), header: Some(("Authorization".into(), format!("Basic {basic}"))) })
    }

    /// The URL git pushes to, its token in it (for a push that leaves no config behind).
    pub async fn push_url(&self, repo: &Repo) -> anyhow::Result<String> {
        let (name, t) = self.token_for(repo, &[("contents", "write"), ("metadata", "read")]).await?;
        let rest = self.web.split_once("://").map_or(self.web.as_str(), |(_, r)| r);
        let scheme = self.web.split_once("://").map_or("https", |(s, _)| s);
        Ok(format!("{scheme}://x-access-token:{t}@{rest}/{name}.git"))
    }

    /// Commits through the Git Data API: blobs, a tree on `expected`'s, a commit, and the branch
    /// moved only as a fast-forward (so never past someone else's commit).
    pub async fn commit(&self, repo: &Repo, branch: &str, expected: Option<&str>, files: &[super::Change], message: &str, author: &Author) -> Result<Committed, CommitError> {
        self.commit_on(repo, branch, expected, expected, files, message, author).await
    }

    /// [`App::commit`], the commit made on `base` (none: an empty tree) and the branch at
    /// `expected` (none: made by it), as a new branch off another's head is. A workflow file is
    /// written only with the `workflows` permission, as GitHub refuses it otherwise.
    #[allow(clippy::too_many_arguments)]
    pub async fn commit_on(&self, repo: &Repo, branch: &str, base: Option<&str>, expected: Option<&str>, files: &[super::Change], message: &str, author: &Author) -> Result<Committed, CommitError> {
        let mut perms = vec![("contents", "write"), ("metadata", "read")];
        if files.iter().any(|f| f.path.starts_with(".github/workflows/")) {
            perms.push(("workflows", "write"));
        }
        let (name, t) = self.token_for(repo, &perms).await?;
        let base_tree = match base {
            Some(e) => {
                let (st, v) = self.call(Method::Get, &format!("/repos/{name}/git/commits/{e}"), Auth::Token(&t), None).await?;
                if st != 200 {
                    return Err(CommitError::Other(anyhow!("{e}: {}", said(&v))));
                }
                v.pointer("/tree/sha").and_then(Value::as_str).map(str::to_owned)
            }
            None => None,
        };
        let mut entries = Vec::new();
        for f in files {
            let sha = match &f.content {
                Some(bytes) => {
                    let (st, v) = self.call(Method::Post, &format!("/repos/{name}/git/blobs"), Auth::Token(&t), Some(&json!({ "content": B64.encode(bytes), "encoding": "base64" }))).await?;
                    if st != 201 {
                        return Err(CommitError::Other(anyhow!("{}: {}", f.path, said(&v))));
                    }
                    v.get("sha").cloned().unwrap_or(Value::Null)
                }
                None => Value::Null,
            };
            entries.push(json!({ "path": f.path, "mode": "100644", "type": "blob", "sha": sha }));
        }
        let mut tree_body = json!({ "tree": entries });
        if let (Some(b), Some(o)) = (&base_tree, tree_body.as_object_mut()) {
            o.insert("base_tree".into(), json!(b));
        }
        let (st, v) = self.call(Method::Post, &format!("/repos/{name}/git/trees"), Auth::Token(&t), Some(&tree_body)).await?;
        if st != 201 {
            return Err(CommitError::Other(anyhow!("the tree: {}", said(&v))));
        }
        let tree = v.get("sha").and_then(Value::as_str).unwrap_or_default().to_owned();
        if let (Some(e), Some(b)) = (base, &base_tree)
            && *b == tree
        {
            return Ok(Committed::Unchanged(e.to_owned()));
        }
        let parents: Vec<&str> = base.into_iter().collect();
        let who = json!({ "name": author.name, "email": author.email });
        let (st, v) = self.call(Method::Post, &format!("/repos/{name}/git/commits"), Auth::Token(&t), Some(&json!({ "message": message, "tree": tree, "parents": parents, "author": who, "committer": who }))).await?;
        if st != 201 {
            return Err(CommitError::Other(anyhow!("the commit: {}", said(&v))));
        }
        let sha = v.get("sha").and_then(Value::as_str).unwrap_or_default().to_owned();
        let (st, v) = match expected {
            Some(_) => self.call(Method::Patch, &format!("/repos/{name}/git/refs/heads/{branch}"), Auth::Token(&t), Some(&json!({ "sha": sha, "force": false }))).await?,
            None => self.call(Method::Post, &format!("/repos/{name}/git/refs"), Auth::Token(&t), Some(&json!({ "ref": format!("refs/heads/{branch}"), "sha": sha }))).await?,
        };
        match st {
            200 | 201 => Ok(Committed::New(sha)),
            // Not a fast-forward of what it was made on, or the branch is there already.
            409 | 422 => Err(CommitError::Moved),
            _ => Err(CommitError::Other(anyhow!("{branch}: {}", said(&v)))),
        }
    }

    /// A release on GitHub (docs/ci.md W29-R21): the annotated tag `tag` at `sha` (its object, then
    /// its ref), `moved`'s floating tags moved to `sha` (made where they aren't yet), and a release
    /// of the tag, immutable where the repository has GitHub's immutable releases on; its page.
    pub async fn release(&self, repo: &Repo, tag: &str, sha: &str, moved: &[String], message: &str, pre: bool) -> anyhow::Result<String> {
        let (name, t) = self.token_for(repo, &[("contents", "write"), ("metadata", "read")]).await?;
        let ask = json!({ "tag": tag, "message": message, "object": sha, "type": "commit" });
        let (st, v) = self.call(Method::Post, &format!("/repos/{name}/git/tags"), Auth::Token(&t), Some(&ask)).await?;
        anyhow::ensure!(st == 201, "the tag object ({st}): {}", said(&v));
        let object = v.get("sha").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or_else(|| anyhow!("GitHub gave the tag object no sha"))?.to_owned();
        let (st, v) = self.call(Method::Post, &format!("/repos/{name}/git/refs"), Auth::Token(&t), Some(&json!({ "ref": format!("refs/tags/{tag}"), "sha": object }))).await?;
        anyhow::ensure!(st == 201, "refs/tags/{tag} ({st}): {}", said(&v));
        for f in moved {
            let (st, _) = self.call(Method::Patch, &format!("/repos/{name}/git/refs/tags/{f}"), Auth::Token(&t), Some(&json!({ "sha": sha, "force": true }))).await?;
            if st != 200 {
                let (st, v) = self.call(Method::Post, &format!("/repos/{name}/git/refs"), Auth::Token(&t), Some(&json!({ "ref": format!("refs/tags/{f}"), "sha": sha }))).await?;
                anyhow::ensure!(st == 201, "refs/tags/{f} ({st}): {}", said(&v));
            }
        }
        let (st, v) = self.call(Method::Post, &format!("/repos/{name}/releases"), Auth::Token(&t), Some(&json!({ "tag_name": tag, "name": tag, "body": message.trim_end(), "prerelease": pre }))).await?;
        anyhow::ensure!(st == 201, "the release ({st}): {}", said(&v));
        Ok(v.get("html_url").and_then(Value::as_str).unwrap_or_default().to_owned())
    }

    /// `branch`'s `head` committed again with `message`, its tree the same, and the branch moved
    /// to it if it's still at `head` (docs/ci.md W29-R12). `workflows`: the tree has a workflow.
    pub async fn recommit(&self, repo: &Repo, branch: &str, head: &str, message: &str, author: &Author, workflows: bool) -> Result<String, CommitError> {
        let mut perms = vec![("contents", "write"), ("metadata", "read")];
        if workflows {
            perms.push(("workflows", "write"));
        }
        let (name, t) = self.token_for(repo, &perms).await?;
        let (st, v) = self.call(Method::Get, &format!("/repos/{name}/git/commits/{head}"), Auth::Token(&t), None).await?;
        if st != 200 {
            return Err(CommitError::Other(anyhow!("{head}: {}", said(&v))));
        }
        let tree = v.pointer("/tree/sha").and_then(Value::as_str).unwrap_or_default().to_owned();
        let who = json!({ "name": author.name, "email": author.email });
        let (st, v) = self.call(Method::Post, &format!("/repos/{name}/git/commits"), Auth::Token(&t), Some(&json!({ "message": message, "tree": tree, "parents": [head], "author": who, "committer": who }))).await?;
        if st != 201 {
            return Err(CommitError::Other(anyhow!("the commit: {}", said(&v))));
        }
        let sha = v.get("sha").and_then(Value::as_str).unwrap_or_default().to_owned();
        let (st, v) = self.call(Method::Patch, &format!("/repos/{name}/git/refs/heads/{branch}"), Auth::Token(&t), Some(&json!({ "sha": sha, "force": false }))).await?;
        match st {
            200 | 201 => Ok(sha),
            409 | 422 => Err(CommitError::Moved),
            _ => Err(CommitError::Other(anyhow!("{branch}: {}", said(&v)))),
        }
    }

    /// Who outside a repository may use its actions and reusable workflows, as GitHub says
    /// (docs/ci.md W29-R17): a public repository's are everyone's; a private one's, its
    /// `access_level`.
    pub async fn sharing(&self, repo: &Repo) -> anyhow::Result<kiln_ci::sharing::Access> {
        let (name, t) = self.token_for(repo, &[("administration", "read"), ("metadata", "read")]).await?;
        let (st, v) = self.call(Method::Get, &format!("/repos/{name}"), Auth::Token(&t), None).await?;
        anyhow::ensure!(st == 200, "{name} ({st}): {}", said(&v));
        if v.get("private").and_then(Value::as_bool) == Some(false) {
            return Ok(kiln_ci::sharing::Access::Everyone);
        }
        let (st, v) = self.call(Method::Get, &format!("/repos/{name}/actions/permissions/access"), Auth::Token(&t), None).await?;
        anyhow::ensure!(st == 200, "{name}'s actions access ({st}): {}", said(&v));
        Ok(v.get("access_level").and_then(Value::as_str).and_then(kiln_ci::sharing::Access::of_github).unwrap_or_default())
    }

    /// Opens a pull request, a draft with `draft` (REST's own flag, docs/ci.md W29-R11).
    pub async fn open_change(&self, repo: &Repo, head: &str, base: &str, title: &str, body: &str, draft: bool) -> anyhow::Result<ChangeRef> {
        let (name, t) = self.token_for(repo, &[("pull_requests", "write"), ("contents", "read"), ("metadata", "read")]).await?;
        let mut ask = json!({ "title": title, "head": head, "base": base, "body": body });
        if let (true, Some(o)) = (draft, ask.as_object_mut()) {
            o.insert("draft".into(), json!(true));
        }
        let (st, v) = self.call(Method::Post, &format!("/repos/{name}/pulls"), Auth::Token(&t), Some(&ask)).await?;
        if st != 201 {
            bail!("GitHub opened no pull request ({st}): {}", said(&v));
        }
        Ok(ChangeRef { number: v.get("number").and_then(Value::as_u64).unwrap_or(0), url: v.get("html_url").and_then(Value::as_str).unwrap_or_default().to_owned() })
    }

    /// Marks draft pull request `number` ready for review (W29-R12). REST can't, so it's GraphQL's
    /// `markPullRequestReadyForReview`, by the pull request's node id; one that's ready already
    /// stays so.
    pub async fn ready_change(&self, repo: &Repo, number: u64) -> anyhow::Result<()> {
        let (name, t) = self.token_for(repo, &[("pull_requests", "write"), ("contents", "read"), ("metadata", "read")]).await?;
        let (st, v) = self.call(Method::Get, &format!("/repos/{name}/pulls/{number}"), Auth::Token(&t), None).await?;
        anyhow::ensure!(st == 200, "pull request {number} ({st}): {}", said(&v));
        if v.get("draft").and_then(Value::as_bool) != Some(true) {
            return Ok(());
        }
        let node = v.get("node_id").and_then(Value::as_str).filter(|n| !n.is_empty()).ok_or_else(|| anyhow!("pull request {number} has no node id"))?;
        let ask = json!({ "query": kiln_ci::drafts::GITHUB_READY, "variables": { "id": node } });
        let (st, v) = self.call(Method::Post, &self.graphql_url(), Auth::Token(&t), Some(&ask)).await?;
        let errors = v.get("errors").and_then(Value::as_array).filter(|e| !e.is_empty());
        anyhow::ensure!(st == 200 && errors.is_none(), "GitHub didn't mark pull request {number} ready ({st}): {}", errors.map_or_else(|| said(&v), |e| Value::Array(e.clone()).to_string()));
        Ok(())
    }

    pub async fn change(&self, repo: &Repo, number: u64) -> anyhow::Result<ChangeState> {
        let (name, t) = self.token_for(repo, &[("pull_requests", "read"), ("metadata", "read")]).await?;
        let (st, v) = self.call(Method::Get, &format!("/repos/{name}/pulls/{number}"), Auth::Token(&t), None).await?;
        if st != 200 {
            bail!("pull request {number} ({st}): {}", said(&v));
        }
        Ok(pull_state(&v))
    }

    /// The pull request from the branch `head` of the repository, open or not, if there is one
    /// (the newest).
    pub async fn find_change(&self, repo: &Repo, head: &str) -> anyhow::Result<Option<(ChangeRef, ChangeState)>> {
        let (name, t) = self.token_for(repo, &[("pull_requests", "read"), ("metadata", "read")]).await?;
        let owner = name.split_once('/').map_or(name.as_str(), |(o, _)| o);
        let query = crate::ci::cli::enc(&format!("{owner}:{head}"));
        let (st, v) = self.call(Method::Get, &format!("/repos/{name}/pulls?head={query}&state=all&per_page=5"), Auth::Token(&t), None).await?;
        if st != 200 {
            bail!("the pull requests from {head} ({st}): {}", said(&v));
        }
        let newest = v.as_array().and_then(|l| l.iter().max_by_key(|p| p.get("number").and_then(Value::as_u64).unwrap_or(0)));
        Ok(newest.map(|p| (ChangeRef { number: p.get("number").and_then(Value::as_u64).unwrap_or(0), url: p.get("html_url").and_then(Value::as_str).unwrap_or_default().to_owned() }, pull_state(p))))
    }

    /// Closes pull request `number` unmerged, saying why (a comment) first.
    pub async fn close_change(&self, repo: &Repo, number: u64, why: &str) -> anyhow::Result<()> {
        let (name, t) = self.token_for(repo, &[("pull_requests", "write"), ("metadata", "read")]).await?;
        if !why.is_empty() {
            let (st, v) = self.call(Method::Post, &format!("/repos/{name}/issues/{number}/comments"), Auth::Token(&t), Some(&json!({ "body": why }))).await?;
            if st != 201 {
                tracing::debug!(pull = number, status = st, said = %said(&v), "GitHub took no comment on a pull request kiln closes");
            }
        }
        let (st, v) = self.call(Method::Patch, &format!("/repos/{name}/pulls/{number}"), Auth::Token(&t), Some(&json!({ "state": "closed" }))).await?;
        anyhow::ensure!(st == 200, "GitHub didn't close pull request {number} ({st}): {}", said(&v));
        Ok(())
    }

    /// Deletes a branch (gone already is fine).
    pub async fn delete_branch(&self, repo: &Repo, branch: &str) -> anyhow::Result<()> {
        let (name, t) = self.token_for(repo, &[("contents", "write"), ("metadata", "read")]).await?;
        let (st, v) = self.call(Method::Delete, &format!("/repos/{name}/git/refs/heads/{branch}"), Auth::Token(&t), None).await?;
        anyhow::ensure!(matches!(st, 204 | 404 | 422), "GitHub didn't delete {branch} ({st}): {}", said(&v));
        Ok(())
    }

    /// `owner/name` as GitHub shows it to the App (`None`: there's no such repository, or the App's
    /// installation for its owner doesn't reach it).
    pub async fn repository(&self, name: &str) -> anyhow::Result<Option<Value>> {
        let (owner, _) = name.split_once('/').ok_or_else(|| anyhow!("`{name}`: owner/name"))?;
        let t = self.token(owner, &[("metadata".to_owned(), "read".to_owned())].into()).await?;
        let (st, v) = self.call(Method::Get, &format!("/repos/{name}"), Auth::Token(&t), None).await?;
        match st {
            200 => Ok(Some(v)),
            404 => Ok(None),
            _ => bail!("GitHub didn't say whether {name} is there ({st}): {}", said(&v)),
        }
    }

    /// Makes `owner/name`, private and empty, in the organization `owner` (GitHub makes repositories
    /// of a person's account only for that person).
    pub async fn create_repository(&self, name: &str, description: &str) -> anyhow::Result<()> {
        let (owner, repo) = name.split_once('/').ok_or_else(|| anyhow!("`{name}`: owner/name"))?;
        let p: BTreeMap<String, String> = [("administration".to_owned(), "write".to_owned()), ("metadata".to_owned(), "read".to_owned())].into();
        let t = self.token(owner, &p).await.map_err(|e| anyhow!("{e:#} (kiln's GitHub App makes repositories with Administration: write, on the organization's installation)"))?;
        let (st, v) = self.call(Method::Post, &format!("/orgs/{owner}/repos"), Auth::Token(&t), Some(&json!({ "name": repo, "private": true, "auto_init": false, "description": description }))).await?;
        match st {
            201 => Ok(()),
            404 => bail!("{owner} isn't an organization the App can make repositories in: make {name} on GitHub (empty is fine) and give the App access to it"),
            _ => bail!("GitHub made no repository {name} ({st}): {}", said(&v)),
        }
    }

    /// Deletes `owner/name` (a repository kiln made and couldn't fill; gone already is fine).
    pub async fn delete_repository(&self, name: &str) -> anyhow::Result<()> {
        let (owner, _) = name.split_once('/').ok_or_else(|| anyhow!("`{name}`: owner/name"))?;
        let p: BTreeMap<String, String> = [("administration".to_owned(), "write".to_owned()), ("metadata".to_owned(), "read".to_owned())].into();
        let t = self.token(owner, &p).await?;
        let (st, v) = self.call(Method::Delete, &format!("/repos/{name}"), Auth::Token(&t), None).await?;
        anyhow::ensure!(matches!(st, 204 | 404), "GitHub didn't delete {name} ({st}): {}", said(&v));
        Ok(())
    }

    pub async fn status(&self, repo: &Repo, sha: &str, s: &CommitStatus) -> anyhow::Result<()> {
        let (name, t) = self.token_for(repo, &[("statuses", "write"), ("metadata", "read")]).await?;
        let (st, v) = self.call(Method::Post, &format!("/repos/{name}/statuses/{sha}"), Auth::Token(&t), Some(&json!({ "state": s.state, "context": s.context, "description": crate::util::truncate(&s.description, 140), "target_url": s.url }))).await?;
        anyhow::ensure!(st == 201, "GitHub took no status ({st}): {}", said(&v));
        Ok(())
    }

    /// A deployment of `sha` to `environment` (the latest one there is, else a new one), and its state.
    pub async fn deployment(&self, repo: &Repo, sha: &str, environment: &str, state: &str, url: Option<&str>) -> anyhow::Result<()> {
        self.deployment_status(repo, sha, environment, &Deployed { state, description: "kiln", environment_url: url, log_url: None }).await
    }

    /// [`App::deployment`], said in full: what it is (GitHub keeps 140 characters), where it runs,
    /// and where to read about it.
    pub async fn deployment_status(&self, repo: &Repo, sha: &str, environment: &str, s: &Deployed<'_>) -> anyhow::Result<()> {
        let (name, t) = self.token_for(repo, &[("deployments", "write"), ("metadata", "read")]).await?;
        let (st, list) = self.call(Method::Get, &format!("/repos/{name}/deployments?sha={sha}&environment={}", crate::ci::cli::enc(environment)), Auth::Token(&t), None).await?;
        let found = (st == 200).then(|| list.as_array().and_then(|l| l.first()).and_then(|d| d.get("id")).and_then(Value::as_u64)).flatten();
        let description = crate::util::truncate(s.description, 140);
        let id = match found {
            Some(id) => id,
            None => {
                let (st, v) = self.call(Method::Post, &format!("/repos/{name}/deployments"), Auth::Token(&t), Some(&json!({ "ref": sha, "environment": environment, "auto_merge": false, "required_contexts": [], "description": description }))).await?;
                anyhow::ensure!(st == 201, "GitHub made no deployment ({st}): {}", said(&v));
                v.get("id").and_then(Value::as_u64).ok_or_else(|| anyhow!("GitHub's deployment has no id"))?
            }
        };
        let mut body = json!({ "state": s.state, "environment": environment, "description": description });
        if let Some(o) = body.as_object_mut() {
            if let Some(u) = s.environment_url {
                o.insert("environment_url".into(), json!(u));
            }
            if let Some(u) = s.log_url {
                o.insert("log_url".into(), json!(u));
            }
        }
        let (st, v) = self.call(Method::Post, &format!("/repos/{name}/deployments/{id}/statuses"), Auth::Token(&t), Some(&body)).await?;
        anyhow::ensure!(st == 201, "GitHub took no deployment status ({st}): {}", said(&v));
        Ok(())
    }

    /// `owner/name` made from the template repository `template` (`owner/name`).
    pub async fn create_from_template(&self, template: &str, name: &str, private: bool) -> anyhow::Result<()> {
        let (owner, repo) = name.split_once('/').ok_or_else(|| anyhow!("`{name}`: owner/name"))?;
        let p: BTreeMap<String, String> = [("administration".to_owned(), "write".to_owned()), ("contents".to_owned(), "read".to_owned()), ("metadata".to_owned(), "read".to_owned())].into();
        let t = self.token(owner, &p).await?;
        let (st, v) = self.call(Method::Post, &format!("/repos/{template}/generate"), Auth::Token(&t), Some(&json!({ "owner": owner, "name": repo, "private": private }))).await?;
        anyhow::ensure!(st == 201, "GitHub made no repository ({st}): {}", said(&v));
        Ok(())
    }
}

/// A deployment's state, as [`App::deployment_status`] reports it.
pub struct Deployed<'a> {
    /// `queued`, `in_progress`, `success`, `failure`, `error` or `inactive`.
    pub state: &'a str,
    pub description: &'a str,
    pub environment_url: Option<&'a str>,
    pub log_url: Option<&'a str>,
}

/// Where a pull request (GitHub's JSON for one) is.
fn pull_state(v: &Value) -> ChangeState {
    if v.get("merged").and_then(Value::as_bool) == Some(true) || v.get("merged_at").is_some_and(|m| !m.is_null()) {
        ChangeState::Merged { commit: v.get("merge_commit_sha").and_then(Value::as_str).map(str::to_owned), by: v.pointer("/merged_by/login").and_then(Value::as_str).map(str::to_owned) }
    } else if v.get("state").and_then(Value::as_str) == Some("closed") {
        ChangeState::Closed
    } else {
        ChangeState::Open
    }
}

/// A push webhook's ref update.
pub fn push_event(headers: &http::HeaderMap, body: &[u8]) -> Option<Push> {
    if headers.get("x-github-event").and_then(|v| v.to_str().ok()) != Some("push") {
        return None;
    }
    let v = super::json_body(body)?;
    let s = |p: &str| v.pointer(p).and_then(Value::as_str).map(str::to_owned);
    Some(Push { repo: s("/repository/full_name")?, refname: s("/ref")?, before: s("/before")?, after: s("/after")? })
}

/// kiln's job permissions as a GitHub App's (W14-R12): the same names, `_` for `-`; `id-token` is
/// kiln's own.
pub fn permissions_of(p: &BTreeMap<String, kiln_ci::plan::perms::Level>) -> BTreeMap<String, String> {
    use kiln_ci::plan::perms::Level;
    let mut out: BTreeMap<String, String> = p
        .iter()
        .filter(|(k, _)| k.as_str() != "id-token")
        .filter_map(|(k, l)| {
            let level = match l {
                Level::Read => "read",
                Level::Write => "write",
                Level::None => return None,
            };
            Some((k.replace('-', "_"), level.to_owned()))
        })
        .collect();
    out.entry("metadata".into()).or_insert_with(|| "read".into());
    out
}

// ------------------------------------------------------------------ check runs

/// The check-run state a run is in: (GitHub's `status`, its `conclusion` when completed).
fn check_state(status: &str, conclusion: Option<&str>) -> (&'static str, Option<String>) {
    match status {
        "pending" | "queued" => ("queued", None),
        "running" => ("in_progress", None),
        _ => {
            let c = match conclusion.unwrap_or(status) {
                "success" | "succeeded" => "success",
                "failure" | "failed" | "startup_failure" => "failure",
                "cancelled" => "cancelled",
                "skipped" => "skipped",
                "timed_out" => "timed_out",
                "action_required" => "action_required",
                _ => "neutral",
            };
            ("completed", Some(c.to_owned()))
        }
    }
}

/// Brings GitHub's check run for KilnCI run `run_id` to where the run is.
pub async fn report(hub: &Hub, run_id: &str) -> anyhow::Result<()> {
    let Some(app) = app(hub).await else { return Ok(()) };
    let id = run_id.to_owned();
    #[allow(clippy::type_complexity)]
    let row: Option<(String, String, String, String, String, Option<String>, Option<String>, i64)> = hub
        .store
        .call(move |c| {
            // A draft's run, by its author's hand, reports nothing to its change (docs/ci.md W29-R14).
            // AD-4: only KilnCI runs (`provider = 'kiln'`) post Check Runs — never duplicate Check Runs
            // for GitHub Actions' own runs.
            Ok(c.query_row(
                "SELECT repo_id, sha, pipeline, COALESCE(run_name, pipeline), status, conclusion, workflow_id, attempt FROM runs WHERE id = ?1 AND draft IS NULL AND provider = 'kiln'",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)),
            )
            .optional()?)
        })
        .await?;
    // KilnCI's runs (v1's report statuses with their token, as they did).
    let Some((repo_id, sha, path, title, status, conclusion, Some(_workflow), attempt)) = row else { return Ok(()) };
    let repos = hub.store.repos().await?;
    let Some(repo) = repos.into_iter().find(|r| r.id == repo_id) else { return Ok(()) };
    let Some(name) = app.name_of(&repo) else { return Ok(()) };
    let (want, conclusion) = check_state(&status, conclusion.as_deref());
    let id = run_id.to_owned();
    let known: Option<(i64, String, i64)> = hub.store.call(move |c| Ok(c.query_row("SELECT check_id, state, attempt FROM github_checks WHERE run_id = ?1", [&id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?)).await?;
    if let Some((_, state, at)) = &known
        && state == want
        && *at == attempt
    {
        return Ok(());
    }
    let t = app.token(&name, &[("checks".to_owned(), "write".to_owned()), ("metadata".to_owned(), "read".to_owned())].into()).await?;
    let details = format!("{}/runs/{run_id}", hub.cfg.server.public_url.trim_end_matches('/'));
    let label = if title.is_empty() { path.clone() } else { title.clone() };
    let mut body = json!({ "name": label, "head_sha": sha, "status": want, "details_url": details, "external_id": run_id });
    if let (Some(c), Some(o)) = (&conclusion, body.as_object_mut()) {
        o.insert("conclusion".into(), json!(c));
        o.insert("completed_at".into(), json!(rfc3339(crate::util::now_unix())));
        o.insert("output".into(), json!({ "title": format!("{label}: {c}"), "summary": format!("[The run on kiln]({details}), attempt {attempt}.") }));
    }
    // A new attempt of a finished run gets a check run of its own, as GitHub Actions' re-runs do.
    let fresh = match &known {
        None => true,
        Some((_, state, at)) => *at != attempt || (state == "completed" && want != "completed"),
    };
    let check = match (&known, fresh) {
        (Some((cid, _, _)), false) => {
            let (st, v) = app.call(Method::Patch, &format!("/repos/{name}/check-runs/{cid}"), Auth::Token(&t), Some(&body)).await?;
            anyhow::ensure!(st == 200, "GitHub took no check run update ({st}): {}", said(&v));
            *cid
        }
        _ => {
            let (st, v) = app.call(Method::Post, &format!("/repos/{name}/check-runs"), Auth::Token(&t), Some(&body)).await?;
            anyhow::ensure!(st == 201, "GitHub made no check run ({st}): {}", said(&v));
            v.get("id").and_then(Value::as_i64).ok_or_else(|| anyhow!("GitHub's check run has no id"))?
        }
    };
    let (id, repo_name, state) = (run_id.to_owned(), name, want.to_owned());
    hub.store
        .call(move |c| {
            c.execute("INSERT OR REPLACE INTO github_checks (run_id, repo, check_id, state, attempt, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)", params![id, repo_name, check, state, attempt, crate::util::now_unix()])?;
            Ok(())
        })
        .await?;
    Ok(())
}

fn rfc3339(unix: i64) -> String {
    time::OffsetDateTime::from_unix_timestamp(unix).ok().and_then(|t| t.format(&time::format_description::well_known::Rfc3339).ok()).unwrap_or_default()
}

/// Keeps GitHub's check runs with KilnCI's runs, for as long as the server runs: each run's change
/// as it's broadcast, and every minute the ones GitHub may have missed.
#[allow(clippy::disallowed_methods)] // (c) GitHub checks reconciled every minute; its check_run webhooks would tell
pub async fn checks_loop(hub: Arc<Hub>) -> anyhow::Result<()> {
    use futures::FutureExt as _;
    let mut rx = hub.subscribe_events()?;
    loop {
        futures::select_biased! {
            () = hub.shutdown.cancelled().fuse() => return Ok(()),
            m = rx.recv().fuse() => match m {
                Ok(text) => {
                    if let Some(id) = run_of_event(&text)
                        && app(&hub).await.is_some()
                        && let Err(e) = report(&hub, &id).await
                    {
                        tracing::warn!(run = %id, error = %format!("{e:#}"), "GitHub's check run didn't follow the run");
                    }
                }
                Err(async_broadcast::RecvError::Overflowed(_)) => reconcile(&hub).await,
                Err(async_broadcast::RecvError::Closed) => return Ok(()),
            },
            () = crate::rt::sleep(Duration::from_secs(60)).fuse() => reconcile(&hub).await,
        }
    }
}

fn run_of_event(text: &str) -> Option<String> {
    // A run's events alone are parsed: the rest, every agent session's change of its info among them,
    // are passed over by their front (goal 4, plan 01a1a59c2a9c step 5).
    if !crate::wire::events::is_one_of(text, &["run"]) {
        return None;
    }
    let v: Value = serde_json::from_str(text).ok()?;
    (v.get("type").and_then(Value::as_str) == Some("run")).then(|| v.pointer("/run/id").and_then(Value::as_str).map(str::to_owned)).flatten()
}

/// The checks GitHub may not have been told of their runs' last change: not completed, or of an
/// attempt that isn't their run's. Of those two attempts one isn't the first, so the checks looked at
/// are those `github_checks_due` and `runs_attempts` hold rather than every check there is (the DB
/// query audit, 2026-11-06: 0.4 -> 0.08 ms at production's size, 78 -> 27 ms at 100 times it). Each
/// is told on its own, so in no order: 200 a minute, those told no longer due.
const DUE_CHECKS: &str = "SELECT g.run_id FROM github_checks g JOIN runs r ON r.id = g.run_id WHERE r.provider = 'kiln' AND (g.state != 'completed' OR g.attempt != r.attempt)
       AND g.rowid IN (SELECT rowid FROM github_checks WHERE state != 'completed' OR attempt != 1 UNION ALL SELECT c.rowid FROM runs x JOIN github_checks c ON c.run_id = x.id WHERE x.attempt != 1)
     LIMIT 200";

/// The runs GitHub was told about that changed since.
async fn reconcile(hub: &Hub) {
    if app(hub).await.is_none() {
        return;
    }
    // Every minute, beside the writer.
    let ids: Vec<String> = hub
        .store
        .read(|c| {
            let mut st = c.prepare_cached(DUE_CHECKS)?;
            let rows = st.query_map([], |r| r.get::<_, String>(0))?;
            Ok(rows.filter_map(Result::ok).collect())
        })
        .await
        .unwrap_or_default();
    for id in ids {
        if let Err(e) = report(hub, &id).await {
            tracing::debug!(run = %id, error = %format!("{e:#}"), "a check run's catch-up");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::signature::KeyPair as _;
    use std::collections::BTreeSet;

    /// W14-R10's catch-up every minute (the DB query audit, 2026-11-06): it takes the checks not
    /// completed and those of another attempt than their run's (behind it, or ahead of it), through each
    /// mix of state and attempts, the first and the next, and no check whose run is gone; it looks only
    /// at the checks under way and those of runs past their first attempt.
    #[test]
    fn w14_r10_the_catch_up_reads_only_what_may_be_due() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let store = crate::store::Store::in_memory()?;
            let (taken, plan) = store
                .call(|c| {
                    c.execute("INSERT INTO repos (id, name, clone_url, created_at) VALUES ('r', 'acme/app', 'u', 0)", [])?;
                    let mut n = 0;
                    for state in ["queued", "in_progress", "completed"] {
                        for (run, check) in [(1, 1), (2, 2), (2, 1), (1, 2), (3, 2)] {
                            n += 1;
                            let id = format!("run{n}");
                            c.execute("INSERT INTO runs (id, repo_id, number, pipeline, event, branch, sha, status, created_at, workflow_id, attempt) VALUES (?1, 'r', ?2, 'ci', 'push', 'main', 's', 'succeeded', 0, 'w', ?3)", params![id, n, run])?;
                            c.execute("INSERT INTO github_checks (run_id, repo, check_id, state, attempt, updated_at) VALUES (?1, 'acme/app', ?2, ?3, ?4, 0)", params![id, n, state, check])?;
                        }
                    }
                    // A check whose run is gone, as a join leaves it.
                    c.execute("INSERT INTO github_checks (run_id, repo, check_id, state, attempt, updated_at) VALUES ('gone', 'acme/app', 99, 'queued', 3, 0)", [])?;
                    let taken: BTreeSet<String> = c.prepare(DUE_CHECKS)?.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
                    let plan: Vec<String> = c.prepare(&format!("EXPLAIN QUERY PLAN {DUE_CHECKS}"))?.query_map([], |r| r.get(3))?.collect::<Result<_, _>>()?;
                    Ok((taken, plan.join(" | ")))
                })
                .await?;
            // The 10 under way (runs 1-10), and the completed whose attempt isn't their run's (runs 13-15).
            let due: BTreeSet<String> = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 13, 14, 15].iter().map(|n| format!("run{n}")).collect();
            assert_eq!(taken, due);
            assert!(plan.contains("github_checks_due") && plan.contains("runs_attempts") && !plan.split(" | ").any(|step| step == "SCAN g"), "{plan}");
            Ok(())
        })
    }

    /// Goal 4, plan 01a1a59c2a9c step 5: a run's event says its run; any other, an agent session's info
    /// change among them, is passed over by its front.
    #[test]
    fn g4_s5_only_a_runs_event_is_read_for_its_run() -> anyhow::Result<()> {
        anyhow::ensure!(run_of_event(r#"{"type":"run","run":{"id":"r1","status":"running"}}"#).as_deref() == Some("r1"));
        anyhow::ensure!(run_of_event(crate::wire::events::harness_frame(&serde_json::to_vec(&crate::harness::session::Info { id: "s".into(), kind: "claude".into(), ..Default::default() })?).as_ref()).is_none() && run_of_event(r#"{"type":"run.failed","run":{"id":"r1"}}"#).is_none());
        anyhow::ensure!(run_of_event(r#"{ "type": "run", "run": {"id": "r2"} }"#).as_deref() == Some("r2"), "a frame whose kind isn't at its front, read whole");
        Ok(())
    }

    #[test]
    fn w14_r10_jwt_and_permissions() -> anyhow::Result<()> {
        let kp = KeyPair::generate(aws_lc_rs::rsa::KeySize::Rsa2048).map_err(|_| anyhow!("keygen"))?;
        let der = aws_lc_rs::encoding::AsDer::<aws_lc_rs::encoding::Pkcs8V1Der>::as_der(&kp).map_err(|_| anyhow!("der"))?;
        let pem = format!("-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n", B64.encode(der.as_ref()));
        let app = App { id: 42, key: key_from_pem(&pem)?, api: "https://api.github.com".into(), web: "https://github.com".into(), webhook_secret: None, slug: None, html_url: None };
        let jwt = app.jwt()?;
        let mut parts = jwt.split('.');
        let (h, b, s) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
        let claims: Value = serde_json::from_slice(&B64URL.decode(b)?)?;
        assert_eq!(claims.get("iss"), Some(&json!(42)));
        let pubkey = aws_lc_rs::signature::UnparsedPublicKey::new(&aws_lc_rs::signature::RSA_PKCS1_2048_8192_SHA256, kp.public_key().as_ref().to_vec());
        pubkey.verify(format!("{h}.{b}").as_bytes(), &B64URL.decode(s)?).map_err(|_| anyhow!("the JWT's signature doesn't verify"))?;
        let repo = |url: &str| Repo { id: "r".into(), name: "acme/app".into(), clone_url: url.into(), branches: vec![], poll_seconds: 60, enabled: true, created_at: 0, last_polled_at: None, last_error: None, mode: "upstream".into(), default_branch: None, mirror: None };
        assert_eq!(app.name_of(&repo("https://github.com/acme/app.git")).as_deref(), Some("acme/app"));
        assert_eq!(app.name_of(&repo("https://gitlab.com/acme/app.git")), None);
        use kiln_ci::plan::perms::Level;
        let p = permissions_of(&[("contents".to_owned(), Level::Write), ("pull-requests".to_owned(), Level::Read), ("id-token".to_owned(), Level::Write), ("issues".to_owned(), Level::None)].into());
        assert_eq!(p, [("contents".to_owned(), "write".to_owned()), ("metadata".to_owned(), "read".to_owned()), ("pull_requests".to_owned(), "read".to_owned())].into());
        assert_eq!(check_state("failed", Some("failure")), ("completed", Some("failure".into())));
        assert_eq!(check_state("running", None), ("in_progress", None));
        Ok(())
    }

    /// W29-R17 on GitHub: a public repository's actions are everyone's; a private one's are as its
    /// `access_level` says.
    #[test]
    fn w29_r17_github_access() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let kp = KeyPair::generate(aws_lc_rs::rsa::KeySize::Rsa2048).map_err(|_| anyhow!("keygen"))?;
            let der = aws_lc_rs::encoding::AsDer::<aws_lc_rs::encoding::Pkcs8V1Der>::as_der(&kp).map_err(|_| anyhow!("der"))?;
            let pem = format!("-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n", B64.encode(der.as_ref()));
            let answer: crate::githost::fake_host::Answer = Box::new(|method, path, _query, _body| match (method, path) {
                ("GET", "/repos/acme/kit/installation" | "/repos/acme/open/installation") => (200, json!({ "id": 8 })),
                ("POST", "/app/installations/8/access_tokens") => (201, json!({ "token": "ghs_sharing", "expires_at": "2099-01-01T00:00:00Z" })),
                ("GET", "/repos/acme/kit") => (200, json!({ "full_name": "acme/kit", "private": true })),
                ("GET", "/repos/acme/kit/actions/permissions/access") => (200, json!({ "access_level": "organization" })),
                ("GET", "/repos/acme/open") => (200, json!({ "full_name": "acme/open", "private": false })),
                _ => (404, json!({ "message": "Not Found" })),
            });
            let (base, fake) = crate::githost::fake_host::start(answer).await?;
            let app = App { id: 43, key: key_from_pem(&pem)?, api: base, web: "https://github.com".into(), webhook_secret: None, slug: None, html_url: None };
            let repo = |name: &str| Repo { id: "r".into(), name: name.into(), clone_url: format!("https://github.com/{name}.git"), branches: vec![], poll_seconds: 60, enabled: true, created_at: 0, last_polled_at: None, last_error: None, mode: "upstream".into(), default_branch: None, mirror: None };
            assert_eq!(app.sharing(&repo("acme/kit")).await?, kiln_ci::sharing::Access::Owner, "organization: the owner's repositories");
            assert_eq!(app.sharing(&repo("acme/open")).await?, kiln_ci::sharing::Access::Everyone, "public: everyone's");
            assert!(fake.sent("GET", "/repos/acme/open/actions/permissions/access").is_empty(), "a public repository's level isn't asked");
            Ok(())
        })
    }

    /// W29-R11, R12 on GitHub: a pull request opened as a draft (REST's flag; none for the rest),
    /// then marked ready through GraphQL by its node id, and one ready already left so.
    #[test]
    fn w29_r11_r12_github_drafts() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let kp = KeyPair::generate(aws_lc_rs::rsa::KeySize::Rsa2048).map_err(|_| anyhow!("keygen"))?;
            let der = aws_lc_rs::encoding::AsDer::<aws_lc_rs::encoding::Pkcs8V1Der>::as_der(&kp).map_err(|_| anyhow!("der"))?;
            let pem = format!("-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n", B64.encode(der.as_ref()));
            let answer: crate::githost::fake_host::Answer = Box::new(|method, path, _query, _body| match (method, path) {
                ("GET", "/repos/acme/drafts/installation") => (200, json!({ "id": 7 })),
                ("POST", "/app/installations/7/access_tokens") => (201, json!({ "token": "ghs_drafts", "expires_at": "2099-01-01T00:00:00Z" })),
                ("POST", "/repos/acme/drafts/pulls") => (201, json!({ "number": 12, "html_url": "https://github.com/acme/drafts/pull/12" })),
                ("GET", "/repos/acme/drafts/pulls/12") => (200, json!({ "number": 12, "draft": true, "node_id": "PR_kwDOdraft12" })),
                ("GET", "/repos/acme/drafts/pulls/13") => (200, json!({ "number": 13, "draft": false, "node_id": "PR_kwDOready13" })),
                ("POST", "/graphql") => (200, json!({ "data": { "markPullRequestReadyForReview": { "pullRequest": { "isDraft": false } } } })),
                _ => (404, json!({ "message": "Not Found" })),
            });
            let (base, fake) = crate::githost::fake_host::start(answer).await?;
            let app = App { id: 42, key: key_from_pem(&pem)?, api: base, web: "https://github.com".into(), webhook_secret: None, slug: None, html_url: None };
            let repo = Repo { id: "r".into(), name: "acme/drafts".into(), clone_url: "https://github.com/acme/drafts.git".into(), branches: vec![], poll_seconds: 60, enabled: true, created_at: 0, last_polled_at: None, last_error: None, mode: "upstream".into(), default_branch: None, mirror: None };
            let opened = app.open_change(&repo, "kiln/draft/ci-01a19f2c", "main", "Edit ci", "Saved in kiln", true).await?;
            assert_eq!((opened.number, opened.url.as_str()), (12, "https://github.com/acme/drafts/pull/12"));
            app.open_change(&repo, "kiln/edit-ci-01a19f2c", "main", "Edit ci", "Saved in kiln", false).await?;
            let sent = fake.sent("POST", "/repos/acme/drafts/pulls");
            assert_eq!(sent.first().and_then(|b| b.get("draft")), Some(&json!(true)), "{sent:?}");
            assert_eq!(sent.get(1).map(|b| b.get("draft").is_none()), Some(true), "nothing new for a change that isn't a draft: {sent:?}");
            app.ready_change(&repo, 12).await?;
            let asked = fake.sent("POST", "/graphql");
            assert_eq!(asked.first().and_then(|b| b.pointer("/variables/id")), Some(&json!("PR_kwDOdraft12")), "{asked:?}");
            assert_eq!(asked.first().and_then(|b| b.get("query")).and_then(Value::as_str), Some(kiln_ci::drafts::GITHUB_READY));
            app.ready_change(&repo, 13).await?;
            assert_eq!(fake.sent("POST", "/graphql").len(), 1, "one ready already is left as it is");
            Ok(())
        })
    }

    /// W29-R21 on GitHub: Release makes the tag object at the commit, then its ref, moves the
    /// floating tags (making one that isn't there yet), then the release.
    #[test]
    fn w29_r21_release_by_tag_on_github() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let kp = KeyPair::generate(aws_lc_rs::rsa::KeySize::Rsa2048).map_err(|_| anyhow!("keygen"))?;
            let der = aws_lc_rs::encoding::AsDer::<aws_lc_rs::encoding::Pkcs8V1Der>::as_der(&kp).map_err(|_| anyhow!("der"))?;
            let pem = format!("-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n", B64.encode(der.as_ref()));
            let answer: crate::githost::fake_host::Answer = Box::new(|method, path, _query, _body| match (method, path) {
                ("GET", "/repos/acme/kit/installation") => (200, json!({ "id": 7 })),
                ("POST", "/app/installations/7/access_tokens") => (201, json!({ "token": "ghs_release", "expires_at": "2099-01-01T00:00:00Z" })),
                ("POST", "/repos/acme/kit/git/tags") => (201, json!({ "sha": "7a6" })),
                ("POST", "/repos/acme/kit/git/refs") => (201, json!({})),
                ("PATCH", "/repos/acme/kit/git/refs/tags/v1") => (200, json!({})),
                ("PATCH", "/repos/acme/kit/git/refs/tags/v1.1") => (422, json!({ "message": "Reference does not exist" })),
                ("POST", "/repos/acme/kit/releases") => (201, json!({ "html_url": "https://github.com/acme/kit/releases/tag/v1.1.0" })),
                _ => (404, json!({ "message": "Not Found" })),
            });
            let (base, fake) = crate::githost::fake_host::start(answer).await?;
            let app = App { id: 42, key: key_from_pem(&pem)?, api: base, web: "https://github.com".into(), webhook_secret: None, slug: None, html_url: None };
            let repo = Repo { id: "r".into(), name: "acme/kit".into(), clone_url: "https://github.com/acme/kit.git".into(), branches: vec![], poll_seconds: 60, enabled: true, created_at: 0, last_polled_at: None, last_error: None, mode: "upstream".into(), default_branch: None, mirror: None };
            let sha = "c".repeat(40);
            let url = app.release(&repo, "v1.1.0", &sha, &["v1".to_owned(), "v1.1".to_owned()], "v1.1.0\n", false).await?;
            assert_eq!(url, "https://github.com/acme/kit/releases/tag/v1.1.0");
            let object = fake.sent("POST", "/repos/acme/kit/git/tags");
            assert_eq!(object.first().map(|b| (b.get("tag"), b.get("object"), b.get("type"))), Some((Some(&json!("v1.1.0")), Some(&json!(sha)), Some(&json!("commit")))), "{object:?}");
            let made = fake.sent("POST", "/repos/acme/kit/git/refs");
            let made: Vec<(Option<&Value>, Option<&Value>)> = made.iter().map(|b| (b.get("ref"), b.get("sha"))).collect();
            assert_eq!(made, [(Some(&json!("refs/tags/v1.1.0")), Some(&json!("7a6"))), (Some(&json!("refs/tags/v1.1")), Some(&json!(sha)))], "the tag's ref, then the floating one not there yet");
            assert_eq!(fake.sent("PATCH", "/repos/acme/kit/git/refs/tags/v1").first().and_then(|b| b.get("sha")), Some(&json!(sha)));
            let release = fake.sent("POST", "/repos/acme/kit/releases");
            assert_eq!(release.first().map(|b| (b.get("tag_name"), b.get("prerelease"))), Some((Some(&json!("v1.1.0")), Some(&json!(false)))), "{release:?}");
            Ok(())
        })
    }

    /// AD-4: `report()` filters `AND provider = 'kiln'` so GitHub Actions' own runs never generate
    /// duplicate Check Runs back on GitHub.
    #[test]
    fn ad4_report_skips_github_actions_runs_zero_duplicate_check_runs() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            let repo = hub
                .store
                .upsert_repo(Repo {
                    id: "r-gha-chk".into(),
                    name: "acme/app".into(),
                    clone_url: "https://github.com/acme/app.git".into(),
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
            let rid = repo.id.clone();
            hub.store
                .call(move |c| {
                    c.execute(
                        "INSERT INTO runs (id, repo_id, number, pipeline, event, branch, sha, status, created_at, workflow_id, provider, external_id)
                         VALUES ('gha-run-1', ?1, 1, 'CI', 'push', 'main', 'deadbeef', 'completed', 100, '.github/workflows/ci.yml', 'github-actions', '9999')",
                        [&rid],
                    )?;
                    Ok(())
                })
                .await?;
            // Install a dummy App pointing at an unreachable endpoint: if `report` attempted any
            // GitHub API call for a `github-actions` run, it would fail!
            let kp = KeyPair::generate(aws_lc_rs::rsa::KeySize::Rsa2048).map_err(|_| anyhow!("keygen"))?;
            let der = aws_lc_rs::encoding::AsDer::<aws_lc_rs::encoding::Pkcs8V1Der>::as_der(&kp).map_err(|_| anyhow!("der"))?;
            let pem = format!("-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n", B64.encode(der.as_ref()));
            keep(&hub, &json!({ "id": 77, "pem": pem, "slug": "kiln-test" })).await?;
            report(&hub, "gha-run-1").await?;
            let checks: i64 = hub.store.read(|c| Ok(c.query_row("SELECT COUNT(*) FROM github_checks", [], |r| r.get(0))?)).await?;
            assert_eq!(checks, 0, "GHA runs must produce 0 duplicate Check Runs");
            forget();
            Ok(())
        })
    }
}
