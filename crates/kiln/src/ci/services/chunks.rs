//! kiln's own cache protocol (docs/ci.md W08-R09; AD-2), for `kiln/cache@v1`: entries are the
//! store's objects (`cas`), moved chunk by chunk across any `Blobs` backend (`Local`, S3, Mantle),
//! so a runner that keeps the chunks it has seen (its local tier) downloads only those it lacks
//! and uploads only new ones. Chunks are content-defined (`kiln_ci::store::cdc`, the same cuts on
//! both sides): a `target/` that changed by 1 % moves about 1 % of its bytes. Entries follow
//! GitHub's rules (`kiln_ci::store::cache`: keys, versions, the leg's scopes and cache mode), plus
//! two of kiln's: the repository's own (`repo`), which every ref reads and the repository's trusted
//! runs write, and the owner's (`global`), which every repository of the owner (`acme/…`) reads and
//! only a default branch's runs write.
//!
//! Tenant isolation & manifest-v2 (AD-2):
//! - `PUT /_kiln/cache/chunks/<sha256>` verifies the chunk SHA-256, stores it at
//!   `cas-chunks/<sha256>` in `Blobs`, and atomically records `(claims.repo, digest)` in
//!   `ci_cache_chunks` and `(digest, size)` in `cas_chunks`.
//! - `POST /_kiln/cache/entries` verifies per-repo ownership AND exact `chunk_size` via SQLite join
//!   over `(ci_cache_chunks, cas_chunks)` (never adopting cross-repo chunks via global `Blobs::head`
//!   alone), derives the `manifest-v2` digest server-side as a domain-separated Merkle hash stored
//!   under `cas-manifest/<manifest_digest>` (isolated from raw `cas/<sha256>`), and rejects forged
//!   client digests before committing or signing.
//! - Rolling upgrades negotiate `X-Kiln-Cache-Format: manifest-v2` (or JSON `"format": "manifest-v2"`).
//!   Legacy runners lacking the capability never receive a `manifest-v2` digest (filtered to `204`
//!   miss or an older compatible v1 entry on `LocalBlobs`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use http::{HeaderMap, Method, StatusCode};
use kiln_ci::store::cache::{self, Entry};
use kiln_seams::blobs::Blobs;
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest as _, Sha256};

use super::cas;
use crate::ci::token::Claims;
use crate::ci::{Fail, token};
use crate::http::server::{self as srv, Request, Response};
use crate::hub::Hub;

/// The repository-wide scope (`scope: repo`).
const REPO_SCOPE: &str = "repo";
/// The owner-wide scope (`scope: global`).
const GLOBAL_SCOPE: &str = "global";

fn msg(status: StatusCode, message: &str) -> Response {
    srv::json(status, &json!({ "message": message }))
}

fn internal(e: anyhow::Error) -> Fail {
    (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
}

/// Whether the caller negotiated `manifest-v2` via HTTP header or JSON `format` field.
fn wants_manifest_v2(headers: &HeaderMap, json_format: Option<&str>) -> bool {
    let header_v2 = headers
        .get(cas::CACHE_FORMAT_HEADER)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case(cas::MANIFEST_FORMAT_V2));
    let json_v2 = json_format.is_some_and(|v| v.trim().eq_ignore_ascii_case(cas::MANIFEST_FORMAT_V2));
    header_v2 || json_v2
}

/// `/_kiln/cache/<rest>`, for a leg's token. Works over every `Blobs` backend (`Local`, S3, Mantle).
pub async fn route(hub: &Arc<Hub>, rest: &[&str], req: Request) -> Result<Response, Fail> {
    let Some(claims) = token::of_request(hub, req.headers()) else {
        return Ok(msg(StatusCode::UNAUTHORIZED, "a leg's ACTIONS_RUNTIME_TOKEN is needed"));
    };
    let method = req.method().clone();
    match (method, rest) {
        (Method::POST, ["lookup"]) => lookup(hub, &claims, req).await,
        (Method::POST, ["missing"]) => missing(hub, &claims, req).await,
        (Method::PUT, ["chunks", digest]) => put_chunk(hub, &claims, digest, req).await,
        (Method::GET, ["entries", id, "chunks", digest]) => get_chunk(hub, &claims, id, digest).await,
        (Method::POST, ["entries"]) => commit(hub, &claims, req).await,
        _ => Ok(msg(StatusCode::NOT_FOUND, "not found")),
    }
}

/// The scopes a leg reads, in order: its own (GitHub's), then the repository's and the owner's
/// when asked.
fn read_scopes(claims: &Claims, scope: &str) -> Vec<String> {
    let mut s = claims.read_scopes();
    if !s.is_empty() && matches!(scope, REPO_SCOPE | GLOBAL_SCOPE) {
        s.push(REPO_SCOPE.to_owned());
        if scope == GLOBAL_SCOPE {
            s.push(GLOBAL_SCOPE.to_owned());
        }
    }
    s
}

/// The owner of `owner/name`.
fn owner_of(repo: &str) -> &str {
    repo.split_once('/').map_or(repo, |(o, _)| o)
}

/// A repository, by id.
async fn repo_of_on(store: &crate::store::Store, id: &str) -> anyhow::Result<Option<crate::store::Repo>> {
    Ok(store.repos().await?.into_iter().find(|r| r.id == id))
}

/// The scope a leg saves to (its ref's, GitHub's; the repository's, from trusted runs alone; or
/// the owner's, from its default branch alone), or why it may not save there (P0 #2).
async fn write_scope(hub: &Hub, claims: &Claims, scope: &str) -> Result<Result<String, String>, Fail> {
    let Some(own) = claims.write_scope() else { return Ok(Err(format!("cache write denied: this job's cache-mode is `{}`", claims.cm))) };
    Ok(Ok(match scope {
        REPO_SCOPE => {
            if own.starts_with("untrusted/") {
                return Ok(Err("cache write denied: untrusted runs may not write to the `repo` scope".into()));
            }
            REPO_SCOPE.to_owned()
        }
        GLOBAL_SCOPE => {
            let Some(repo) = repo_of_on(&hub.store, &claims.repo).await.map_err(internal)? else { return Ok(Err("no such repository".into())) };
            let default = crate::ci::events::facts(hub, &repo).await.default_branch;
            if own != format!("refs/heads/{default}") {
                return Ok(Err(format!("cache write denied: only {default}'s runs save to the `global` scope, which every repository of {} reads", owner_of(&repo.name))));
            }
            GLOBAL_SCOPE.to_owned()
        }
        _ => own,
    }))
}

/// Pure backend bundle so core tenant-isolation, manifest-v2, and rolling-upgrade paths run
/// identically on production `Hub` and zero-socket `Store::in_memory()` + `SimBlobs` tests.
struct Backend<'a> {
    store: &'a crate::store::Store,
    blobs: &'a dyn Blobs,
    local: Option<&'a Arc<crate::blobs::local::LocalBlobs>>,
    max_entry_gb: u64,
}

impl<'a> Backend<'a> {
    fn of(hub: &'a Hub) -> Self {
        Self { store: &hub.store, blobs: hub.blobs.blobs.as_ref(), local: cas::chunked(hub), max_entry_gb: hub.cfg.ci.cache.max_entry_gb }
    }
}

/// The repository's entries; with `global`, the `global` entries of its owner's other
/// repositories too.
async fn entries_on(store: &crate::store::Store, repo: &str, global: bool) -> anyhow::Result<Vec<(Entry, Option<String>)>> {
    let owner = match global {
        true => repo_of_on(store, repo).await?.map(|r| owner_of(&r.name).to_owned()),
        false => None,
    };
    let repo = repo.to_owned();
    store
        .call(move |c| {
            let mut q = c.prepare(
                "SELECT c.id, c.scope, c.key, c.version, COALESCE(c.size, 0), c.created_at, COALESCE(c.last_used_at, c.created_at), c.object FROM ci_caches c JOIN repos p ON p.id = c.repo_id
                 WHERE c.repo_id = ?1 OR (?2 IS NOT NULL AND c.scope = 'global' AND substr(p.name, 1, length(?2) + 1) = ?2 || '/')",
            )?;
            let rows = q.query_map(params![repo, owner], |r| {
                let object: Option<String> = r.get(7)?;
                Ok((
                    Entry {
                        id: r.get(0)?,
                        scope: r.get(1)?,
                        key: r.get(2)?,
                        version: r.get(3)?,
                        size: u64::try_from(r.get::<_, i64>(4)?).unwrap_or(0),
                        created_at: r.get(5)?,
                        last_used_at: r.get(6)?,
                        ready: object.is_some(),
                    },
                    object,
                ))
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
}

#[derive(Deserialize)]
struct Lookup {
    keys: Vec<String>,
    version: String,
    #[serde(default)]
    scope: String,
    #[serde(default)]
    format: Option<String>,
}

/// Outcome of a verified cache lookup, ready for optional custody signing (`found_hand_on`).
struct LookupHit {
    id: i64,
    key: String,
    scope: String,
    format: &'static str,
    obj: cas::Object,
    chunks: crate::blobs::chunks::Chunks,
}

async fn lookup_core(be: &Backend<'_>, claims: &Claims, headers: &HeaderMap, l: &Lookup) -> Result<Result<Option<LookupHit>, (StatusCode, String)>, Fail> {
    if let Err(e) = cache::check_keys(&l.keys) {
        return Ok(Err((StatusCode::BAD_REQUEST, e)));
    }
    let scopes = read_scopes(claims, &l.scope);
    if scopes.is_empty() {
        return Ok(Err((StatusCode::FORBIDDEN, format!("cache read denied: this job's cache-mode is `{}`", claims.cm))));
    }
    let wants_v2 = wants_manifest_v2(headers, l.format.as_deref());
    let all = entries_on(be.store, &claims.repo, scopes.iter().any(|s| s == GLOBAL_SCOPE)).await.map_err(internal)?;

    // Rolling-upgrade compatibility (AD-2): callers lacking `manifest-v2` capability MUST NOT
    // receive a `manifest-v2` digest (which would fail whole-archive SHA-256 verification). Filter
    // manifest-v2 entries out before `cache::lookup` selects a winner, falling back to an older
    // compatible v1 entry or returning a graceful `204` miss.
    // Pre-filter by `l.keys` (case-insensitive prefix, matching `cache::lookup`) before issuing
    // `Blobs::head` probes so unrelated entries incur zero RTTs.
    let keys_lower: Vec<String> = l.keys.iter().map(|k| k.to_ascii_lowercase()).collect();
    let mut eligible: Vec<Entry> = Vec::with_capacity(all.len());
    for (entry, obj) in &all {
        if !wants_v2 {
            let Some(digest) = obj.as_deref() else { continue };
            let key_low = entry.key.to_ascii_lowercase();
            let matches_key = keys_lower.iter().any(|k| key_low.starts_with(k.as_str()));
            if matches_key
                && entry.version == l.version
                && scopes.iter().any(|s| s == &entry.scope)
                && cas::is_manifest_on(be.blobs, digest).await.map_err(internal)?
            {
                continue;
            }
        }
        eligible.push(entry.clone());
    }
    let Some(hit) = cache::lookup(&eligible, &l.keys, &l.version, &scopes).cloned() else {
        return Ok(Ok(None));
    };
    let Some(digest) = all.iter().find(|(e, _)| e.id == hit.id).and_then(|(_, o)| o.clone()) else {
        return Ok(Ok(None));
    };
    let now = crate::util::now_unix();
    let Some(obj) = cas::object_on(be.store, &digest, now).await.map_err(internal)? else {
        return Ok(Ok(None));
    };
    let (format, chunks) = match cas::manifest_on(be.blobs, &digest).await.map_err(internal)? {
        Some(m) => {
            if !wants_v2 {
                return Ok(Ok(None));
            }
            (cas::MANIFEST_FORMAT_V2, m.chunks)
        }
        None => {
            let Some(c) = cas::chunks_of_on(be.store, be.blobs, &digest).await.map_err(internal)? else {
                return Ok(Ok(None));
            };
            ("v1", c)
        }
    };
    let now_ms = crate::util::now_ms();
    cas::touch_chunks(chunks.iter().map(|(d, _)| d.as_str()), now_ms);
    // Pin constituent chunks for this active leg until leg expiry (capped at 6h) so server GC
    // never evicts chunks mid-restore (AD-2 Blocker #3).
    let pin_until = claims.exp.min(now.saturating_add(6 * 3600));
    cas::pin_leg_chunks_until(&claims.sub, chunks.iter().map(|(d, _)| d.clone()), pin_until);
    let id = hit.id;
    be.store.call(move |c| Ok(c.execute("UPDATE ci_caches SET last_used_at = ?2 WHERE id = ?1", params![id, now])?)).await.map_err(internal)?;
    Ok(Ok(Some(LookupHit { id: hit.id, key: hit.key, scope: hit.scope, format, obj, chunks })))
}

async fn lookup(hub: &Arc<Hub>, claims: &Claims, req: Request) -> Result<Response, Fail> {
    let headers = req.headers().clone();
    let l: Lookup = srv::body_json(req.into_body(), 1 << 20).await.map_err(|e| (StatusCode::BAD_REQUEST, format!("{e:#}")))?;
    match lookup_core(&Backend::of(hub), claims, &headers, &l).await? {
        Err((status, message)) => Ok(msg(status, &message)),
        Ok(None) => {
            crate::ci::insights::cache_event(hub, claims, l.keys.first().map_or("", String::as_str), "miss", None);
            Ok(srv::status(StatusCode::NO_CONTENT))
        }
        Ok(Some(hit)) => {
            crate::ci::insights::cache_event(hub, claims, &hit.key, "hit", Some(hit.obj.size));
            // kiln's hand-on of the cache, by its verified server-side digest, to the runner
            // process running the leg (docs/ci.md W27-R08), which signs its receipt once whole.
            let hand_on = crate::ci::signed::found_hand_on(hub, &claims.sub, &hit.key, &hit.obj.digest).await.unwrap_or_else(|e| {
                tracing::warn!(target: "kiln.custody", leg = %claims.sub, error = %format!("{e:#}"), "a cache found for a leg went without kiln's hand-on");
                None
            });
            Ok(srv::json(
                StatusCode::OK,
                &json!({
                    "id": hit.id,
                    "key": hit.key,
                    "scope": hit.scope,
                    "format": hit.format,
                    "object": { "digest": hit.obj.digest, "size": hit.obj.size, "chunks": hit.chunks },
                    "hand_on": hand_on,
                }),
            ))
        }
    }
}

#[derive(Deserialize)]
struct Missing {
    chunks: Vec<String>,
    #[serde(default)]
    scope: String,
    #[serde(default)]
    format: Option<String>,
}

async fn missing_core(be: &Backend<'_>, claims: &Claims, chunks: Vec<String>, manifest_v2: bool) -> Result<Vec<String>, Fail> {
    let (repo, asked) = (claims.repo.clone(), chunks.clone());
    // Tenant isolation: only consider chunks owned by `claims.repo` (joined with `cas_chunks` so
    // size metadata is also present), never probing global `Blobs` for unowned chunks.
    let held: HashSet<String> = be
        .store
        .call(move |c| {
            let mut q = c.prepare("SELECT 1 FROM ci_cache_chunks cc JOIN cas_chunks ch ON ch.digest = cc.digest WHERE cc.repo_id = ?1 AND cc.digest = ?2")?;
            let mut held = HashSet::new();
            for d in &asked {
                if q.exists(params![repo, d])? {
                    held.insert(d.clone());
                }
            }
            Ok(held)
        })
        .await
        .map_err(internal)?;
    let mut need = Vec::new();
    let now_ms = crate::util::now_ms();
    for d in chunks {
        let present = if !held.contains(&d) {
            false
        } else if manifest_v2 || be.local.is_none() {
            // Verify `cas-chunks/<d>` directly on `be.blobs` under `stripe(d)` with NO legacy disk
            // fallback so a deleted `cas-chunks/` key never masks behind a lingering disk file (P1 #3).
            cas::has_chunk_blob_synced_on(be.blobs, &d).await.map_err(internal)?
        } else {
            cas::has_chunk_synced_on(be.blobs, be.local, &d).await.map_err(internal)?
        };
        if present {
            cas::touch_chunk(&d, now_ms);
        } else {
            need.push(d);
        }
    }
    Ok(need)
}

/// Which of `chunks` to send: all but those the repository's own entries hold and the store
/// still has. A chunk only another repository stored is asked for too (it's kept once anyway),
/// so dedup never says what others hold.
async fn missing(hub: &Arc<Hub>, claims: &Claims, req: Request) -> Result<Response, Fail> {
    let headers = req.headers().clone();
    let m: Missing = srv::body_json(req.into_body(), 16 << 20).await.map_err(|e| (StatusCode::BAD_REQUEST, format!("{e:#}")))?;
    // Refused before any chunk is sent.
    if let Err(why) = write_scope(hub, claims, &m.scope).await? {
        return Ok(msg(StatusCode::FORBIDDEN, &why));
    }
    let manifest_v2 = wants_manifest_v2(&headers, m.format.as_deref());
    let need = missing_core(&Backend::of(hub), claims, m.chunks, manifest_v2).await?;
    Ok(srv::json(StatusCode::OK, &json!({ "missing": need })))
}

/// Verifies chunk digest & stores it across multi-backend `Blobs`, then atomically records
/// `(claims.repo, digest)` in `ci_cache_chunks` AND `(digest, chunk_size)` in `cas_chunks`.
/// Computes `new_bytes` strictly from per-repo ownership (never leaking global dedup across repos).
async fn put_chunk_core(be: &Backend<'_>, claims: &Claims, digest: &str, data: Vec<u8>) -> Result<Result<u64, (StatusCode, String)>, Fail> {
    if claims.write_scope().is_none() {
        return Ok(Err((StatusCode::FORBIDDEN, format!("cache write denied: this job's cache-mode is `{}`", claims.cm))));
    }
    let len = u64::try_from(data.len()).unwrap_or(u64::MAX);
    let chunk_size = i64::try_from(data.len()).unwrap_or(i64::MAX);
    // Hold `Uploading` across BOTH `put_chunk_checked_on` AND the SQLite ownership/size INSERT so
    // `cas::collect_on` cannot delete the freshly stored chunk or prune its SQLite rows mid-request
    // (AD-2 Round-2 Blocker #4).
    let _uploading = cas::is_digest(digest).then(|| cas::Uploading::start(digest));
    if let Err(e) = cas::put_chunk_checked_on(be.blobs, be.local, digest, data, Some(crate::util::now_ms())).await {
        return match e {
            cas::PutChunkError::BadRequest(msg) => Ok(Err((StatusCode::BAD_REQUEST, msg))),
            cas::PutChunkError::Unavailable(msg) => Ok(Err((StatusCode::SERVICE_UNAVAILABLE, msg))),
            cas::PutChunkError::Internal(err) => Err(internal(err)),
        };
    }
    let (repo, d) = (claims.repo.clone(), digest.to_owned());
    let repo_new: bool = be
        .store
        .call(move |c| {
            let tx = crate::store::tx(c)?;
            let inserted = tx.execute("INSERT OR IGNORE INTO ci_cache_chunks (repo_id, digest) VALUES (?1, ?2)", params![repo, d])?;
            tx.execute(
                "INSERT INTO cas_chunks (digest, size) VALUES (?1, ?2) ON CONFLICT (digest) DO UPDATE SET size = excluded.size",
                params![d, chunk_size],
            )?;
            tx.commit()?;
            Ok(inserted > 0)
        })
        .await
        .map_err(internal)?;
    Ok(Ok(if repo_new { len } else { 0 }))
}

async fn put_chunk(hub: &Arc<Hub>, claims: &Claims, digest: &str, req: Request) -> Result<Response, Fail> {
    if claims.write_scope().is_none() {
        return Ok(msg(StatusCode::FORBIDDEN, &format!("cache write denied: this job's cache-mode is `{}`", claims.cm)));
    }
    let data = srv::body_bytes(req.into_body(), kiln_ci::store::cdc::MAX).await.map_err(|e| (StatusCode::PAYLOAD_TOO_LARGE, format!("{e:#}")))?;
    match put_chunk_core(&Backend::of(hub), claims, digest, data.to_vec()).await? {
        Ok(n) => Ok(srv::json(StatusCode::OK, &json!({ "new_bytes": n }))),
        Err((status, message)) => Ok(msg(status, &message)),
    }
}

async fn get_chunk_core(be: &Backend<'_>, claims: &Claims, id: &str, digest: &str) -> Result<Result<Vec<u8>, (StatusCode, String)>, Fail> {
    let Ok(id) = id.parse::<i64>() else { return Ok(Err((StatusCode::NOT_FOUND, "no such entry".into()))) };
    let row: Option<(String, String, Option<String>)> = be
        .store
        .call(move |c| Ok(c.query_row("SELECT c.repo_id, c.scope, c.object FROM ci_caches c WHERE c.id = ?1", params![id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?))
        .await
        .map_err(internal)?;
    let Some((repo, scope, Some(object))) = row else { return Ok(Err((StatusCode::NOT_FOUND, "no such entry".into()))) };
    // The repository's own entries of the scopes the leg reads; another repository's only when
    // it's of the same owner and the entry is the owner's (`global`).
    let readable = if repo == claims.repo {
        read_scopes(claims, GLOBAL_SCOPE).contains(&scope)
    } else {
        let (mine, theirs) = (repo_of_on(be.store, &claims.repo).await.map_err(internal)?, repo_of_on(be.store, &repo).await.map_err(internal)?);
        scope == GLOBAL_SCOPE && !claims.read_scopes().is_empty() && matches!((mine, theirs), (Some(a), Some(b)) if owner_of(&a.name) == owner_of(&b.name))
    };
    if !readable {
        return Ok(Err((StatusCode::NOT_FOUND, "no such entry".into())));
    }
    let Some(chunks) = cas::chunks_of_on(be.store, be.blobs, &object).await.map_err(internal)? else {
        return Ok(Err((StatusCode::NOT_FOUND, "no such entry".into())));
    };
    if !chunks.iter().any(|(d, _)| d == digest) {
        return Ok(Err((StatusCode::NOT_FOUND, "the entry has no such chunk".into())));
    }
    let Some(data) = cas::get_chunk_on(be.blobs, be.local, digest).await.map_err(internal)? else {
        return Ok(Err((StatusCode::NOT_FOUND, "the chunk is gone".into())));
    };
    cas::touch_chunk(digest, crate::util::now_ms());
    Ok(Ok(data))
}

async fn get_chunk(hub: &Arc<Hub>, claims: &Claims, id: &str, digest: &str) -> Result<Response, Fail> {
    match get_chunk_core(&Backend::of(hub), claims, id, digest).await? {
        Ok(data) => Ok(srv::response(StatusCode::OK, "application/octet-stream", srv::full(bytes::Bytes::from(data)))),
        Err((status, message)) => Ok(msg(status, &message)),
    }
}

#[derive(Deserialize)]
struct Commit {
    key: String,
    version: String,
    #[serde(default)]
    scope: String,
    #[serde(default)]
    format: Option<String>,
    object: ObjectIn,
}

#[derive(Deserialize)]
struct ObjectIn {
    #[serde(default)]
    digest: String,
    size: u64,
    chunks: Vec<(String, u64)>,
}

struct Committed {
    id: i64,
    digest: String,
    format: &'static str,
}

/// Core commit with strict per-repo chunk ownership + exact chunk size verification via
/// `(ci_cache_chunks, cas_chunks)` SQLite join, server-side Merkle manifest digest derivation,
/// and forged digest rejection before commit/signing.
async fn commit_core(be: &Backend<'_>, claims: &Claims, headers: &HeaderMap, scope: String, c: &Commit) -> Result<Result<Committed, (StatusCode, String)>, Fail> {
    if scope == REPO_SCOPE && claims.write_scope().is_none_or(|w| w.starts_with("untrusted/")) {
        return Ok(Err((StatusCode::FORBIDDEN, "cache write denied: untrusted runs may not write to the `repo` scope".into())));
    }
    let manifest_v2 = wants_manifest_v2(headers, c.format.as_deref());
    if !manifest_v2 && be.local.is_none() {
        return Ok(Err((
            StatusCode::BAD_REQUEST,
            "chunked caches on non-local blob stores require `X-Kiln-Cache-Format: manifest-v2`".into(),
        )));
    }
    if let Err(e) = cache::check_keys(std::slice::from_ref(&c.key)) {
        return Ok(Err((StatusCode::BAD_REQUEST, e)));
    }
    let max = be.max_entry_gb.saturating_mul(1 << 30);
    if c.object.size > max {
        return Ok(Err((StatusCode::BAD_REQUEST, format!("Cache size of ~{} MB is over the {} GB limit, not saving cache.", c.object.size >> 20, be.max_entry_gb))));
    }
    let all = entries_on(be.store, &claims.repo, false).await.map_err(internal)?;
    let plain: Vec<Entry> = all.into_iter().map(|(e, _)| e).collect();
    if !cache::may_reserve(&plain, &scope, &c.key, &c.version) {
        return Ok(Err((StatusCode::CONFLICT, format!("Cache already exists. Scope: {scope}, Key: {}, Version: {}", c.key, c.version))));
    }
    let sizes = c.object.chunks.iter().try_fold(0u64, |acc, (_, n)| acc.checked_add(*n));
    if c.object.chunks.is_empty() || sizes != Some(c.object.size) || c.object.chunks.iter().any(|(d, n)| !cas::is_digest(d) || *n == 0 || *n > kiln_ci::store::cdc::MAX as u64) {
        return Ok(Err((StatusCode::BAD_REQUEST, "the chunks' digests or sizes don't add up to the object's".into())));
    }

    // Tenant isolation & zero CAS poisoning (AD-2; P1 #3): pin constituent chunks in
    // `GUARD.uploading` (and touch recency) BEFORE the SQLite `(ci_cache_chunks, cas_chunks)`
    // ownership query so concurrent `cas::collect_on` cannot evict chunks between SQLite check and
    // blob existence verification!
    let unique_digests: Vec<String> = {
        let mut seen = HashSet::new();
        c.object.chunks.iter().filter(|(d, _)| seen.insert(d.clone())).map(|(d, _)| d.clone()).collect()
    };
    let mut pin_digests = unique_digests.clone();
    if manifest_v2 {
        pin_digests.push(cas::manifest_digest(&c.object.chunks));
    }
    let _uploading_pin = cas::pin_uploading_chunks(&pin_digests, crate::util::now_ms());

    let repo_id = claims.repo.clone();
    let check_digests = unique_digests.clone();
    let owned_sizes: HashMap<String, u64> = be
        .store
        .call(move |db| {
            let mut q = db.prepare("SELECT ch.size FROM ci_cache_chunks cc JOIN cas_chunks ch ON ch.digest = cc.digest WHERE cc.repo_id = ?1 AND cc.digest = ?2")?;
            let mut out = HashMap::with_capacity(check_digests.len());
            for d in check_digests {
                if let Some(sz) = q.query_row(params![repo_id, d], |r| r.get::<_, i64>(0)).optional()?
                    && let Ok(sz) = u64::try_from(sz)
                {
                    out.insert(d, sz);
                }
            }
            Ok(out)
        })
        .await
        .map_err(internal)?;
    for (d, n) in &c.object.chunks {
        match owned_sizes.get(d) {
            None => return Ok(Err((StatusCode::BAD_REQUEST, format!("chunk {d} isn't owned by this repository: upload it first")))),
            Some(recorded) if *recorded != *n => return Ok(Err((StatusCode::BAD_REQUEST, format!("chunk {d} is {recorded} bytes, not {n}")))),
            Some(_) => {}
        }
    }

    // Confirm every repo-owned chunk still exists in `Blobs` (not evicted), serialized under
    // `stripe(d)` so any in-flight `cas::collect_on` deletion finishes before `head` runs.
    // For `manifest-v2`, check `cas-chunks/<d>` directly on `be.blobs` with NO legacy disk fallback
    // so a deleted `cas-chunks/` key on `LocalBlobs` never commits a corrupt manifest (P1 #3).
    for d in &unique_digests {
        let exists = if manifest_v2 {
            cas::has_chunk_blob_synced_on(be.blobs, d).await.map_err(internal)?
        } else {
            cas::has_chunk_synced_on(be.blobs, be.local, d).await.map_err(internal)?
        };
        if !exists {
            return Ok(Err((StatusCode::BAD_REQUEST, format!("chunk {d} isn't stored: upload it first"))));
        }
    }

    let (digest, format) = if manifest_v2 {
        // Server-derived Merkle manifest digest over the repo-verified `(chunk_digest, chunk_size)` pairs.
        let derived = cas::manifest_digest(&c.object.chunks);
        if !c.object.digest.is_empty() && c.object.digest != derived {
            return Ok(Err((
                StatusCode::BAD_REQUEST,
                format!("the manifest digest is sha256:{derived}, not the client's sha256:{}", c.object.digest),
            )));
        }
        let obj = cas::put_manifest_on(be.store, be.blobs, c.object.chunks.clone(), crate::util::now_unix()).await.map_err(internal)?;
        (obj.digest, cas::MANIFEST_FORMAT_V2)
    } else {
        // Legacy v1 whole-archive SHA-256 commit on `LocalBlobs` during rolling upgrades.
        let Some(local) = be.local.cloned() else {
            return Ok(Err((StatusCode::BAD_REQUEST, "non-local stores require manifest-v2".into())));
        };
        let list = c.object.chunks.clone();
        let checked = crate::rt::blocking(move || -> Result<String, String> {
            let mut whole = Sha256::new();
            for (d, n) in &list {
                let Some(p) = cas::chunk_file_on(Some(&local), d) else { return Err(format!("chunk {d} isn't stored: upload it first")) };
                let data = std::fs::read(&p).map_err(|e| format!("chunk {d}: {e}"))?;
                if data.len() as u64 != *n {
                    return Err(format!("chunk {d} is {} bytes, not {n}", data.len()));
                }
                whole.update(&data);
            }
            Ok(hex::encode(whole.finalize()))
        })
        .await
        .map_err(internal)?;
        let whole_digest = match checked {
            Ok(d) => d,
            Err(why) => return Ok(Err((StatusCode::BAD_REQUEST, why))),
        };
        if whole_digest != c.object.digest {
            return Ok(Err((StatusCode::BAD_REQUEST, format!("the chunks make sha256:{whole_digest}, not the object's sha256:{}", c.object.digest))));
        }
        let Some(local) = be.local else {
            return Ok(Err((StatusCode::BAD_REQUEST, "non-local stores require manifest-v2".into())));
        };
        local.put_chunks(&cas::key(&whole_digest), &whole_digest, c.object.chunks.clone()).await.map_err(|e| internal(anyhow::anyhow!("{e}")))?;
        let d_rec = whole_digest.clone();
        let sz_rec = i64::try_from(c.object.size).unwrap_or(i64::MAX);
        let now_rec = crate::util::now_unix();
        be.store
            .call(move |db| {
                db.execute(
                    "INSERT INTO cas_index (digest, size, created_at, last_used_at) VALUES (?1, ?2, ?3, ?3) ON CONFLICT (digest) DO UPDATE SET last_used_at = excluded.last_used_at",
                    params![d_rec, sz_rec, now_rec],
                )?;
                Ok(())
            })
            .await
            .map_err(internal)?;
        (whole_digest, "v1")
    };

    let (repo, leg, key, version, size, dig_db) = (
        claims.repo.clone(),
        claims.sub.clone(),
        c.key.clone(),
        c.version.clone(),
        i64::try_from(c.object.size).unwrap_or(i64::MAX),
        digest.clone(),
    );
    let made = be
        .store
        .call(move |db| {
            let tx = crate::store::tx(db)?;
            let now = crate::util::now_unix();
            let n = tx.execute(
                "INSERT OR IGNORE INTO ci_caches (repo_id, scope, key, version, object, size, created_at, last_used_at, created_by_leg) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8)",
                params![repo, scope, key, version, dig_db, size, now, leg],
            )?;
            let id = tx.last_insert_rowid();
            tx.commit()?;
            Ok((n > 0).then_some(id))
        })
        .await
        .map_err(internal)?;
    let Some(id) = made else {
        return Ok(Err((StatusCode::CONFLICT, format!("Cache already exists. Key: {}, Version: {}", c.key, c.version))));
    };
    // Mark committed manifest + constituent chunks in the concurrent-GC write barrier BEFORE
    // `_uploading_pin` drops, closing any TOCTOU window with an active `cas::collect_on` pass.
    cas::note_committed_manifest(&digest, &unique_digests);
    Ok(Ok(Committed { id, digest, format }))
}

/// An entry of stored chunks: each owned by this repo with verified size, committed server-side.
async fn commit(hub: &Arc<Hub>, claims: &Claims, req: Request) -> Result<Response, Fail> {
    let headers = req.headers().clone();
    let c: Commit = srv::body_json(req.into_body(), 16 << 20).await.map_err(|e| (StatusCode::BAD_REQUEST, format!("{e:#}")))?;
    let scope = match write_scope(hub, claims, &c.scope).await? {
        Ok(s) => s,
        Err(why) => return Ok(msg(StatusCode::FORBIDDEN, &why)),
    };
    match commit_core(&Backend::of(hub), claims, &headers, scope, &c).await? {
        Err((status, message)) => Ok(msg(status, &message)),
        Ok(done) => {
            crate::ci::insights::cache_event(hub, claims, &c.key, "save", Some(c.object.size));
            let (h, repo) = (Arc::clone(hub), claims.repo.clone());
            crate::rt::spawn(async move {
                if let Err(e) = super::cache_v1::evict(&h, Some(&repo)).await {
                    tracing::warn!(error = %format!("{e:#}"), "cache eviction failed");
                }
            });
            Ok(srv::json(StatusCode::CREATED, &json!({ "id": done.id, "digest": done.digest, "format": done.format })))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Repo;

    async fn setup_store_with_repos() -> anyhow::Result<(crate::store::Store, Arc<dyn Blobs>, Claims, Claims)> {
        let clock = Arc::new(kiln_seams::clock::SimClock::at_unix_ms(10_000));
        let blobs: Arc<dyn Blobs> = Arc::new(kiln_seams::blobs::SimBlobs::new(clock, kiln_seams::blobs::SimLimits::default()));
        let store = crate::store::Store::in_memory()?;
        for (id, name) in [("repo-a", "acme/alpha"), ("repo-b", "evil/beta")] {
            store
                .upsert_repo(Repo {
                    id: id.into(),
                    name: name.into(),
                    clone_url: format!("https://example.com/{name}.git"),
                    branches: Vec::new(),
                    poll_seconds: 60,
                    enabled: true,
                    created_at: 1,
                    last_polled_at: None,
                    last_error: None,
                    mode: "native".into(),
                    default_branch: Some("main".into()),
                    mirror: None,
                })
                .await?;
        }
        let mk = |repo: &str, leg: &str| Claims {
            iss: "kiln".into(),
            aud: "kiln".into(),
            sub: leg.into(),
            run: format!("run-{leg}"),
            repo: repo.into(),
            scp: format!("Actions.Results:run-{leg}:{leg}"),
            ac: vec![token::Access { scope: "refs/heads/main".into(), permission: token::READ | token::WRITE }],
            cm: "write".into(),
            iat: 1,
            nbf: 1,
            exp: i64::MAX,
            att: None,
            ep: None,
            gn: None,
        };
        Ok((store, blobs, mk("repo-a", "leg-a"), mk("repo-b", "leg-b")))
    }

    fn v2_headers() -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(http::HeaderName::from_static(cas::CACHE_FORMAT_HEADER), http::HeaderValue::from_static(cas::MANIFEST_FORMAT_V2));
        h
    }

    /// AD-2: Tenant isolation & zero CAS poisoning — Repo B cannot probe, adopt, or exfiltrate
    /// Repo A's chunk digest even though both share the same underlying `Blobs` store, and cannot
    /// falsify chunk sizes on commit.
    #[test]
    fn ad2_cross_repo_chunk_adoption_and_exfiltration_rejected() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let (store, blobs, repo_a, repo_b) = setup_store_with_repos().await?;
            let be = Backend { store: &store, blobs: blobs.as_ref(), local: None, max_entry_gb: 10 };

            let secret = b"repo-a-proprietary-build-artifact-chunk".to_vec();
            let d = crate::util::sha256_hex(&secret);
            let put = put_chunk_core(&be, &repo_a, &d, secret.clone()).await.map_err(|(_, m)| anyhow::anyhow!(m))?;
            assert_eq!(put, Ok(secret.len() as u64));

            // Repo B's `missing` MUST NOT learn that `d` already exists in global `Blobs`.
            let b_missing = missing_core(&be, &repo_b, vec![d.clone()], true).await.map_err(|(_, m)| anyhow::anyhow!(m))?;
            assert_eq!(b_missing, vec![d.clone()], "dedup must not oracle cross-repo chunks");

            // Repo B attempts to commit Repo A's chunk without uploading it -> MUST be rejected.
            let forged_commit = Commit {
                key: "exfil-key".into(),
                version: "v1".into(),
                scope: REPO_SCOPE.into(),
                format: Some(cas::MANIFEST_FORMAT_V2.into()),
                object: ObjectIn {
                    digest: cas::manifest_digest(&[(d.clone(), secret.len() as u64)]),
                    size: secret.len() as u64,
                    chunks: vec![(d.clone(), secret.len() as u64)],
                },
            };
            let res = commit_core(&be, &repo_b, &v2_headers(), REPO_SCOPE.into(), &forged_commit).await.map_err(|(_, m)| anyhow::anyhow!(m))?;
            let Err((status, msg)) = res else { anyhow::bail!("cross-repo chunk adoption must be rejected") };
            assert_eq!(status, StatusCode::BAD_REQUEST, "{msg}");

            // Even Repo A cannot lie about chunk size on commit.
            let bad_size = Commit {
                key: "size-lie".into(),
                version: "v1".into(),
                scope: REPO_SCOPE.into(),
                format: Some(cas::MANIFEST_FORMAT_V2.into()),
                object: ObjectIn {
                    digest: String::new(),
                    size: secret.len() as u64 + 1,
                    chunks: vec![(d.clone(), secret.len() as u64 + 1)],
                },
            };
            let res = commit_core(&be, &repo_a, &v2_headers(), REPO_SCOPE.into(), &bad_size).await.map_err(|(_, m)| anyhow::anyhow!(m))?;
            let Err((status, _)) = res else { anyhow::bail!("chunk size mismatch must be rejected") };
            assert_eq!(status, StatusCode::BAD_REQUEST);

            // Repo B uploading the SAME bytes MUST get `new_bytes == secret.len()` (never 0),
            // eliminating the cross-tenant global dedup oracle on `PUT /_kiln/cache/chunks/<sha256>`.
            let b_put = put_chunk_core(&be, &repo_b, &d, secret.clone()).await.map_err(|(_, m)| anyhow::anyhow!(m))?;
            assert_eq!(b_put, Ok(secret.len() as u64), "first upload by repo B must not leak global existence via new_bytes=0");
            let b_put_again = put_chunk_core(&be, &repo_b, &d, secret.clone()).await.map_err(|(_, m)| anyhow::anyhow!(m))?;
            assert_eq!(b_put_again, Ok(0), "second upload by same repo B deduplicates within repo");
            Ok(())
        })
    }

    /// AD-2: Forged client digest is rejected BEFORE storing a manifest, inserting into `ci_caches`,
    /// or signing a custody hand-on.
    #[test]
    fn ad2_forged_client_digest_rejected_before_commit_and_signing() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let (store, blobs, repo_a, _) = setup_store_with_repos().await?;
            let be = Backend { store: &store, blobs: blobs.as_ref(), local: None, max_entry_gb: 10 };

            let chunk = b"legitimate-chunk-payload".to_vec();
            let d = crate::util::sha256_hex(&chunk);
            put_chunk_core(&be, &repo_a, &d, chunk.clone()).await.map_err(|(_, m)| anyhow::anyhow!(m))?.map_err(|(_, m)| anyhow::anyhow!(m))?;

            let forged_digest = "f".repeat(64);
            let bad = Commit {
                key: "k-forged".into(),
                version: "v1".into(),
                scope: REPO_SCOPE.into(),
                format: Some(cas::MANIFEST_FORMAT_V2.into()),
                object: ObjectIn { digest: forged_digest.clone(), size: chunk.len() as u64, chunks: vec![(d.clone(), chunk.len() as u64)] },
            };
            let res = commit_core(&be, &repo_a, &v2_headers(), REPO_SCOPE.into(), &bad).await.map_err(|(_, m)| anyhow::anyhow!(m))?;
            let Err((status, _)) = res else { anyhow::bail!("forged client digest must be rejected") };
            assert_eq!(status, StatusCode::BAD_REQUEST);

            // Verify zero rows in `ci_caches` and zero manifest stored in `Blobs`.
            let rows: i64 = store.call(|c| Ok(c.query_row("SELECT COUNT(*) FROM ci_caches", [], |r| r.get(0))?)).await?;
            assert_eq!(rows, 0, "forged digest must not create a cache entry");
            assert!(matches!(blobs.head(&cas::manifest_key(&forged_digest)).await, Err(kiln_seams::blobs::Refusal::NotFound(_))));
            assert!(matches!(blobs.head(&cas::manifest_key(&cas::manifest_digest(&[(d, chunk.len() as u64)]))).await, Err(kiln_seams::blobs::Refusal::NotFound(_))));
            Ok(())
        })
    }

    /// AD-2: Rolling-upgrade compatibility — legacy runners lacking `X-Kiln-Cache-Format: manifest-v2`
    /// receive a graceful `204` miss rather than a manifest digest that fails whole-archive SHA-256,
    /// while upgraded runners hit and download chunks cleanly over non-local `SimBlobs` (no 501!).
    #[test]
    fn ad2_rolling_upgrade_filters_manifest_v2_for_legacy_runners_and_serves_v2() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let (store, blobs, repo_a, _) = setup_store_with_repos().await?;
            let be = Backend { store: &store, blobs: blobs.as_ref(), local: None, max_entry_gb: 10 };

            let c1 = b"first-fastcdc-chunk".to_vec();
            let c2 = b"second-fastcdc-chunk-longer".to_vec();
            let d1 = crate::util::sha256_hex(&c1);
            let d2 = crate::util::sha256_hex(&c2);
            put_chunk_core(&be, &repo_a, &d1, c1.clone()).await.map_err(|(_, m)| anyhow::anyhow!(m))?.map_err(|(_, m)| anyhow::anyhow!(m))?;
            put_chunk_core(&be, &repo_a, &d2, c2.clone()).await.map_err(|(_, m)| anyhow::anyhow!(m))?.map_err(|(_, m)| anyhow::anyhow!(m))?;

            let pairs = vec![(d1.clone(), c1.len() as u64), (d2.clone(), c2.len() as u64)];
            let expected_digest = cas::manifest_digest(&pairs);
            let commit = Commit {
                key: "cargo-target-main".into(),
                version: "ver1".into(),
                scope: REPO_SCOPE.into(),
                format: None, // negotiated via header
                object: ObjectIn { digest: expected_digest.clone(), size: (c1.len() + c2.len()) as u64, chunks: pairs.clone() },
            };
            let done = commit_core(&be, &repo_a, &v2_headers(), REPO_SCOPE.into(), &commit)
                .await
                .map_err(|(_, m)| anyhow::anyhow!(m))?
                .map_err(|(s, m)| anyhow::anyhow!("{s}: {m}"))?;
            assert_eq!(done.digest, expected_digest);
            assert_eq!(done.format, cas::MANIFEST_FORMAT_V2);

            // Legacy runner (NO `X-Kiln-Cache-Format: manifest-v2` header or JSON field): graceful miss (`None` -> HTTP 204).
            let legacy_lookup = Lookup { keys: vec!["cargo-target-main".into()], version: "ver1".into(), scope: REPO_SCOPE.into(), format: None };
            let legacy_hit = lookup_core(&be, &repo_a, &HeaderMap::new(), &legacy_lookup)
                .await
                .map_err(|(_, m)| anyhow::anyhow!(m))?
                .map_err(|(s, m)| anyhow::anyhow!("{s}: {m}"))?;
            assert!(legacy_hit.is_none(), "legacy runner lacking manifest-v2 must get a graceful 204 miss");

            // Upgraded runner (WITH `X-Kiln-Cache-Format: manifest-v2`): hits & downloads both chunks over SimBlobs.
            let v2_hit = lookup_core(&be, &repo_a, &v2_headers(), &legacy_lookup)
                .await
                .map_err(|(_, m)| anyhow::anyhow!(m))?
                .map_err(|(s, m)| anyhow::anyhow!("{s}: {m}"))?
                .ok_or_else(|| anyhow::anyhow!("v2 runner should hit manifest-v2 entry"))?;
            assert_eq!(v2_hit.format, cas::MANIFEST_FORMAT_V2);
            assert_eq!(v2_hit.obj.digest, expected_digest);
            assert_eq!(v2_hit.chunks, pairs);

            let got1 = get_chunk_core(&be, &repo_a, &v2_hit.id.to_string(), &d1)
                .await
                .map_err(|(_, m)| anyhow::anyhow!(m))?
                .map_err(|(s, m)| anyhow::anyhow!("{s}: {m}"))?;
            let got2 = get_chunk_core(&be, &repo_a, &v2_hit.id.to_string(), &d2)
                .await
                .map_err(|(_, m)| anyhow::anyhow!(m))?
                .map_err(|(s, m)| anyhow::anyhow!("{s}: {m}"))?;
            assert_eq!(got1, c1);
            assert_eq!(got2, c2);
            Ok(())
        })
    }

    /// AD-2 Round-2 Blocker #4: Concurrent `cas::collect_on` vs `put_chunk_core` and `commit_core`
    /// (`has_chunk_synced_on`) serialize per-digest under `stripe(digest)` across BOTH blob deletion
    /// and SQLite pruning so a concurrent re-upload never has its SQLite ownership/size rows wiped
    /// out and a commit racing with eviction never commits a dangling manifest.
    #[test]
    fn ad2_concurrent_put_chunk_commit_and_collect_preserve_consistency() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let (store, blobs, repo_a, _) = setup_store_with_repos().await?;
            let be = Backend { store: &store, blobs: blobs.as_ref(), local: None, max_entry_gb: 10 };

            // 1. Seed a stale orphan chunk (SimClock modified_ms = 10_000, far older than current
            //    GRACE), then race real-time `collect_on` against a concurrent `put_chunk_core`
            //    re-upload across multiple rounds.
            for i in 0u8..8 {
                let data = format!("concurrent-gc-chunk-{i}").into_bytes();
                let digest = crate::util::sha256_hex(&data);
                cas::put_chunk_on(blobs.as_ref(), None, &digest, data.clone()).await?;
                let (repo, d_seed, sz_seed) = (repo_a.repo.clone(), digest.clone(), i64::try_from(data.len()).unwrap_or(i64::MAX));
                store
                    .call(move |c| {
                        c.execute("INSERT OR IGNORE INTO ci_cache_chunks (repo_id, digest) VALUES (?1, ?2)", params![repo, d_seed])?;
                        c.execute("INSERT OR REPLACE INTO cas_chunks (digest, size) VALUES (?1, ?2)", params![d_seed, sz_seed])?;
                        Ok(())
                    })
                    .await?;

                let now_s = crate::util::now_unix();
                let now_ms = crate::util::now_ms();
                let (collect_res, put_res) = futures::future::join(
                    cas::collect_on(&store, blobs.as_ref(), now_s, now_ms, cas::GRACE),
                    put_chunk_core(&be, &repo_a, &digest, data.clone()),
                )
                .await;
                collect_res?;
                put_res
                    .map_err(|(_, m)| anyhow::anyhow!(m))?
                    .map_err(|(s, m)| anyhow::anyhow!("{s}: {m}"))?;

                // Regardless of ordering (collect-before-put or put-before-collect), `put_chunk_core`
                // succeeded at `now_ms`, so BOTH the blob AND its SQLite ownership/size rows MUST
                // survive and `commit_core` (using `has_chunk_synced_on`) MUST succeed cleanly!
                assert!(cas::has_chunk_synced_on(blobs.as_ref(), None, &digest).await?, "blob must exist after concurrent put_chunk");
                let pairs = vec![(digest.clone(), data.len() as u64)];
                let commit = Commit {
                    key: format!("race-key-{i}"),
                    version: "v1".into(),
                    scope: REPO_SCOPE.into(),
                    format: Some(cas::MANIFEST_FORMAT_V2.into()),
                    object: ObjectIn { digest: cas::manifest_digest(&pairs), size: data.len() as u64, chunks: pairs },
                };
                let done = commit_core(&be, &repo_a, &v2_headers(), REPO_SCOPE.into(), &commit)
                    .await
                    .map_err(|(_, m)| anyhow::anyhow!(m))?
                    .map_err(|(s, m)| anyhow::anyhow!("{s}: {m}"))?;
                assert_eq!(done.format, cas::MANIFEST_FORMAT_V2);
            }

            // 2. Race `collect_on` past grace against `commit_core` directly: either `commit_core`
            //    pins and commits (chunk remains stored), OR `collect_on` evicts and `commit_core`
            //    rejects with 400 — NEVER a committed manifest pointing to a deleted chunk!
            for i in 0u8..8 {
                let data = format!("race-commit-gc-{i}").into_bytes();
                let digest = crate::util::sha256_hex(&data);
                put_chunk_core(&be, &repo_a, &digest, data.clone())
                    .await
                    .map_err(|(_, m)| anyhow::anyhow!(m))?
                    .map_err(|(s, m)| anyhow::anyhow!("{s}: {m}"))?;
                let pairs = vec![(digest.clone(), data.len() as u64)];
                let commit = Commit {
                    key: format!("commit-race-key-{i}"),
                    version: "v1".into(),
                    scope: REPO_SCOPE.into(),
                    format: Some(cas::MANIFEST_FORMAT_V2.into()),
                    object: ObjectIn { digest: cas::manifest_digest(&pairs), size: data.len() as u64, chunks: pairs },
                };
                let far_future_s = crate::util::now_unix() + 40_000;
                let far_future_ms = crate::util::now_ms() + 40_000_000;
                let (collect_res, commit_res) = futures::future::join(
                    cas::collect_on(&store, blobs.as_ref(), far_future_s, far_future_ms, cas::GRACE),
                    commit_core(&be, &repo_a, &v2_headers(), REPO_SCOPE.into(), &commit),
                )
                .await;
                collect_res?;
                match commit_res.map_err(|(_, m)| anyhow::anyhow!(m))? {
                    Ok(_) => assert!(cas::has_chunk_synced_on(blobs.as_ref(), None, &digest).await?, "committed manifest must never point to a deleted chunk"),
                    Err((status, _)) => assert_eq!(status, StatusCode::BAD_REQUEST, "evicted chunk must fail commit cleanly with 400"),
                }
            }
            Ok(())
        })
    }

    /// P0 #2: An untrusted fork PR (`untrusted/refs/pull/42/merge`) MUST receive 403 FORBIDDEN on
    /// `scope: "repo"` for BOTH `/missing` (`write_scope`) and `/entries` (`write_scope` +
    /// `commit_core`), while still permitted to write to its own `ref` scope and while trusted runs
    /// continue to write `scope: "repo"`.
    #[test]
    fn ad2_untrusted_pr_cannot_write_repo_scope_on_missing_or_entries() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            hub.store
                .upsert_repo(Repo {
                    id: "repo-a".into(),
                    name: "acme/alpha".into(),
                    clone_url: "https://example.com/acme/alpha.git".into(),
                    branches: Vec::new(),
                    poll_seconds: 60,
                    enabled: true,
                    created_at: 1,
                    last_polled_at: None,
                    last_error: None,
                    mode: "native".into(),
                    default_branch: Some("main".into()),
                    mirror: None,
                })
                .await?;
            let untrusted_pr = Claims {
                iss: "kiln".into(),
                aud: "kiln".into(),
                sub: "leg-pr-42".into(),
                run: "run-pr-42".into(),
                repo: "repo-a".into(),
                scp: "Actions.Results:run-pr-42:leg-pr-42".into(),
                ac: vec![
                    token::Access { scope: "untrusted/refs/pull/42/merge".into(), permission: token::READ | token::WRITE },
                    token::Access { scope: "refs/heads/main".into(), permission: token::READ },
                ],
                cm: "write".into(),
                iat: 1,
                nbf: 1,
                exp: i64::MAX,
                att: None,
                ep: None,
                gn: None,
            };
            let trusted_main = Claims {
                sub: "leg-main".into(),
                run: "run-main".into(),
                ac: vec![token::Access { scope: "refs/heads/main".into(), permission: token::READ | token::WRITE }],
                ..untrusted_pr.clone()
            };

            // `/missing` and `/entries` both gate via `write_scope(hub, claims, scope)` -> 403 FORBIDDEN!
            let denied = write_scope(&hub, &untrusted_pr, REPO_SCOPE).await.map_err(|(_, m)| anyhow::anyhow!(m))?;
            assert_eq!(
                denied,
                Err("cache write denied: untrusted runs may not write to the `repo` scope".into()),
                "untrusted PR must be refused write_scope on `repo`"
            );
            // Both handler entry points turn `write_scope == Err` into StatusCode::FORBIDDEN.
            let missing_status = match write_scope(&hub, &untrusted_pr, REPO_SCOPE).await.map_err(|(_, m)| anyhow::anyhow!(m))? {
                Ok(_) => StatusCode::OK,
                Err(_) => StatusCode::FORBIDDEN,
            };
            assert_eq!(missing_status, StatusCode::FORBIDDEN, "/missing must return 403 for untrusted PR on repo scope");

            // Defense-in-depth inside `commit_core` ALSO returns 403 FORBIDDEN even if invoked directly!
            let be = Backend::of(&hub);
            let chunk = b"untrusted-pr-poison-attempt".to_vec();
            let d = crate::util::sha256_hex(&chunk);
            put_chunk_core(&be, &untrusted_pr, &d, chunk.clone())
                .await
                .map_err(|(_, m)| anyhow::anyhow!(m))?
                .map_err(|(s, m)| anyhow::anyhow!("{s}: {m}"))?;
            let pairs = vec![(d.clone(), chunk.len() as u64)];
            let poison = Commit {
                key: "cargo-target-repo".into(),
                version: "v1".into(),
                scope: REPO_SCOPE.into(),
                format: Some(cas::MANIFEST_FORMAT_V2.into()),
                object: ObjectIn { digest: cas::manifest_digest(&pairs), size: chunk.len() as u64, chunks: pairs },
            };
            let res = commit_core(&be, &untrusted_pr, &v2_headers(), REPO_SCOPE.into(), &poison)
                .await
                .map_err(|(_, m)| anyhow::anyhow!(m))?;
            let Err((status, message)) = res else { anyhow::bail!("untrusted PR must not commit to repo scope") };
            assert_eq!(status, StatusCode::FORBIDDEN, "/entries must return 403: {message}");

            // Own ref scope (`untrusted/refs/pull/42/merge`) remains writable for PR, and `repo` remains writable for trusted main.
            assert_eq!(
                write_scope(&hub, &untrusted_pr, "ref").await.map_err(|(_, m)| anyhow::anyhow!(m))?,
                Ok("untrusted/refs/pull/42/merge".into())
            );
            assert_eq!(
                write_scope(&hub, &trusted_main, REPO_SCOPE).await.map_err(|(_, m)| anyhow::anyhow!(m))?,
                Ok(REPO_SCOPE.into())
            );
            Ok(())
        })
    }

    /// P1 #3: On `LocalBlobs`, a deleted `cas-chunks/<d>` key with a lingering legacy disk file
    /// MUST NOT mask as present in `missing_core` or commit a corrupt `manifest-v2` in `commit_core`,
    /// AND racing `commit_core` (pinning before SQLite check) against `cas::collect_on` on
    /// `LocalBlobs` NEVER commits a manifest pointing to a missing chunk.
    #[test]
    fn ad2_local_blobs_deleted_cas_chunk_key_cannot_commit_or_mask_behind_disk_file() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let clock = Arc::new(kiln_seams::clock::SimClock::at_unix_ms(10_000));
            let clock_dyn: Arc<dyn kiln_seams::Clock> = Arc::clone(&clock) as Arc<dyn kiln_seams::Clock>;
            let store = crate::store::Store::in_memory()?;
            store
                .upsert_repo(Repo {
                    id: "repo-a".into(),
                    name: "acme/alpha".into(),
                    clone_url: "https://example.com/acme/alpha.git".into(),
                    branches: Vec::new(),
                    poll_seconds: 60,
                    enabled: true,
                    created_at: 1,
                    last_polled_at: None,
                    last_error: None,
                    mode: "native".into(),
                    default_branch: Some("main".into()),
                    mirror: None,
                })
                .await?;
            let local = Arc::new(crate::blobs::local::LocalBlobs::new(
                store.clone(),
                dir.path().to_path_buf(),
                clock_dyn,
                crate::blobs::local::Limits::default(),
                crate::blobs::local::Presign { base: "http://local.test".into(), key: [9u8; 32] },
            ));
            let repo_a = Claims {
                iss: "kiln".into(),
                aud: "kiln".into(),
                sub: "leg-a".into(),
                run: "run-a".into(),
                repo: "repo-a".into(),
                scp: "Actions.Results:run-a:leg-a".into(),
                ac: vec![token::Access { scope: "refs/heads/main".into(), permission: token::READ | token::WRITE }],
                cm: "write".into(),
                iat: 1,
                nbf: 1,
                exp: i64::MAX,
                att: None,
                ep: None,
                gn: None,
            };
            let be = Backend { store: &store, blobs: local.as_ref(), local: Some(&local), max_entry_gb: 10 };

            // 1. Upload chunk (writes both `cas-chunks/<d>` in LocalBlobs and raw disk chunk file),
            //    then delete ONLY `cas-chunks/<d>` from LocalBlobs (leaving the disk file behind).
            let payload = b"local-blobs-chunk-with-lingering-disk-file".to_vec();
            let d = crate::util::sha256_hex(&payload);
            put_chunk_core(&be, &repo_a, &d, payload.clone())
                .await
                .map_err(|(_, m)| anyhow::anyhow!(m))?
                .map_err(|(s, m)| anyhow::anyhow!("{s}: {m}"))?;
            local.delete(&cas::chunk_key(&d)).await?;
            assert!(cas::chunk_file_on(Some(local.as_ref()), &d).is_some(), "lingering disk chunk file exists");

            // `missing_core` with manifest-v2 MUST report `d` missing (no disk-file masking!).
            let need = missing_core(&be, &repo_a, vec![d.clone()], true).await.map_err(|(_, m)| anyhow::anyhow!(m))?;
            assert_eq!(need, vec![d.clone()], "deleted cas-chunks/<d> must be reported missing");

            // `commit_core` with manifest-v2 MUST reject with 400 (no corrupt manifest committed!).
            let pairs = vec![(d.clone(), payload.len() as u64)];
            let bad_commit = Commit {
                key: "must-not-corrupt".into(),
                version: "v1".into(),
                scope: REPO_SCOPE.into(),
                format: Some(cas::MANIFEST_FORMAT_V2.into()),
                object: ObjectIn { digest: cas::manifest_digest(&pairs), size: payload.len() as u64, chunks: pairs },
            };
            let res = commit_core(&be, &repo_a, &v2_headers(), REPO_SCOPE.into(), &bad_commit)
                .await
                .map_err(|(_, m)| anyhow::anyhow!(m))?;
            let Err((status, _)) = res else { anyhow::bail!("manifest-v2 commit must reject deleted cas-chunks/<d>") };
            assert_eq!(status, StatusCode::BAD_REQUEST);

            // 2. Race `commit_core` against `cas::collect_on` on `LocalBlobs` past GRACE:
            //    either commit wins (and chunk streams back cleanly) OR collect wins (commit 400s).
            for i in 0u8..8 {
                let bytes = format!("local-race-chunk-{i}").into_bytes();
                let dig = crate::util::sha256_hex(&bytes);
                put_chunk_core(&be, &repo_a, &dig, bytes.clone())
                    .await
                    .map_err(|(_, m)| anyhow::anyhow!(m))?
                    .map_err(|(s, m)| anyhow::anyhow!("{s}: {m}"))?;
                let pairs = vec![(dig.clone(), bytes.len() as u64)];
                let commit = Commit {
                    key: format!("local-race-{i}"),
                    version: "v1".into(),
                    scope: REPO_SCOPE.into(),
                    format: Some(cas::MANIFEST_FORMAT_V2.into()),
                    object: ObjectIn { digest: cas::manifest_digest(&pairs), size: bytes.len() as u64, chunks: pairs },
                };
                let far_s = crate::util::now_unix() + 40_000;
                let far_ms = crate::util::now_ms() + 40_000_000;
                let (collect_res, commit_res) = futures::future::join(
                    cas::collect_on(&store, local.as_ref(), far_s, far_ms, cas::GRACE),
                    commit_core(&be, &repo_a, &v2_headers(), REPO_SCOPE.into(), &commit),
                )
                .await;
                collect_res?;
                match commit_res.map_err(|(_, m)| anyhow::anyhow!(m))? {
                    Ok(done) => {
                        assert!(cas::has_chunk_blob_synced_on(local.as_ref(), &dig).await?, "committed manifest-v2 chunk must exist in LocalBlobs");
                        let rx = cas::read_on(Arc::clone(&local) as Arc<dyn Blobs>, &cas::Object { digest: done.digest, size: bytes.len() as u64 }, 0, bytes.len() as u64);
                        let mut streamed = Vec::new();
                        while let Ok(b) = rx.recv().await {
                            streamed.extend_from_slice(&b);
                        }
                        assert_eq!(streamed, bytes, "committed manifest-v2 must stream full bytes intact");
                    }
                    Err((status, _)) => assert_eq!(status, StatusCode::BAD_REQUEST),
                }
            }
            Ok(())
        })
    }
}
