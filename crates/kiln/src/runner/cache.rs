//! `kiln/cache@v1` (docs/ci.md W08-R09): the job's caches through kiln's chunked protocol
//! (`/_kiln/cache`, `crate::ci::services::chunks`). The paths are kept in one uncompressed tar,
//! each under its index (`0/…`, `1/…`: no absolute path is ever in it), cut into the store's
//! content-defined chunks, so a cache that changed by 1 % moves about 1 % of its bytes. With
//! `local`, the runner keeps the chunks it has seen in `<work>/_cache` (least recently used go
//! first past `[agent] cache_max`, 10 GiB by default): a restore downloads only those it lacks,
//! and a save uploads only those the server's copy of the repository's caches lacks.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use kiln_ci::store::cdc::{self, Cdc};
use kiln_ci::work::cow::ChunkLeaseTable;
use parking_lot::Mutex;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::ci::services::cas;
use crate::http::client::Client;

/// The local tier's default size.
const LOCAL_MAX: u64 = 10 << 30;
/// Bounded parallel chunk uploads / downloads per batch (hyper-rt safe).
const CHUNK_CONCURRENCY: usize = 6;
/// Bounded per-peer P2P QUIC fetch timeout before falling back transparently to server `Blobs`.
const P2P_CHUNK_TIMEOUT: Duration = Duration::from_secs(3);
/// Default lease TTL for active-leg local chunk pins (1 hour; renewed or released on leg exit).
const CHUNK_LEASE_TTL_MS: i64 = 3_600_000;
/// Hard bound on tracked chunk digests in `LOCAL_OWNERS` so memory stays bounded on busy runners.
const MAX_LOCAL_OWNERS: usize = 65_536;
/// Hard bound on distinct `(repo, scope)` owners recorded per single chunk digest.
const MAX_OWNERS_PER_CHUNK: usize = 32;

static LOCAL_LEASES: LazyLock<Mutex<ChunkLeaseTable>> = LazyLock::new(|| Mutex::new(ChunkLeaseTable::new()));

/// Bounded in-memory ownership map tracking which `(repo, scope)` pairs hold each locally cached
/// chunk digest, enforcing tenant isolation on inbound P2P QUIC CAS requests (P1 #4).
struct LocalOwners {
    map: HashMap<String, HashSet<(String, String)>>,
    order: VecDeque<String>,
}

impl LocalOwners {
    fn new() -> Self {
        Self { map: HashMap::new(), order: VecDeque::new() }
    }

    fn record(&mut self, digest: &str, repo: &str, scope: &str) {
        if digest.is_empty() || repo.is_empty() || scope.is_empty() {
            return;
        }
        if !self.map.contains_key(digest) {
            while self.map.len() >= MAX_LOCAL_OWNERS {
                let Some(evicted) = self.order.pop_front() else { break };
                self.map.remove(&evicted);
            }
            self.order.push_back(digest.to_owned());
        }
        let owners = self.map.entry(digest.to_owned()).or_default();
        if owners.len() < MAX_OWNERS_PER_CHUNK {
            owners.insert((repo.to_owned(), scope.to_owned()));
        }
    }

    fn remove(&mut self, digest: &str) {
        self.map.remove(digest);
    }

    /// Returns whether this runner holds `digest` for exact `repo` AND a compatible scope:
    /// `scope == owned_scope || (!scope.starts_with("untrusted/") && !owned_scope.starts_with("untrusted/"))`.
    /// Never serves trusted chunks to untrusted requests, untrusted chunks to trusted requests,
    /// cross-PR chunks, or cross-repo chunks (P1 #4).
    fn allows(&self, digest: &str, repo: &str, scope: &str) -> bool {
        if repo.is_empty() || scope.is_empty() {
            return false;
        }
        let Some(owners) = self.map.get(digest) else {
            return false;
        };
        owners.iter().any(|(owned_repo, owned_scope)| {
            owned_repo == repo
                && (scope == owned_scope
                    || (!scope.starts_with("untrusted/") && !owned_scope.starts_with("untrusted/")))
        })
    }
}

static LOCAL_OWNERS: LazyLock<Mutex<LocalOwners>> = LazyLock::new(|| Mutex::new(LocalOwners::new()));

pub(crate) fn record_local_chunk_owner(digest: &str, repo: &str, scope: &str) {
    LOCAL_OWNERS.lock().record(digest, repo, scope);
}

pub(crate) fn local_chunk_allowed(digest: &str, repo: &str, scope: &str) -> bool {
    LOCAL_OWNERS.lock().allows(digest, repo, scope)
}

/// Decodes the JWT payload of a leg's `ACTIONS_RUNTIME_TOKEN` to extract `(claims.repo, scope)`
/// for tenant-scoped P2P CAS requests and local ownership tracking (P1 #4).
fn token_claims(token: &str) -> Option<crate::ci::token::Claims> {
    use base64::Engine as _;
    let mut parts = token.trim().split('.');
    let _head = parts.next()?;
    let body = parts.next()?;
    let _sig = parts.next()?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(body).ok()?;
    serde_json::from_slice::<crate::ci::token::Claims>(&bytes).ok()
}

/// Resolves the leg's canonical `(repo, scope)` P2P ownership identity from its JWT claims and
/// requested cache scope. Untrusted legs ALWAYS carry their `untrusted/...` scope (never
/// impersonating `repo` or a trusted ref).
fn leg_owner(token: &str, requested_scope: &str) -> Option<(String, String)> {
    let claims = token_claims(token)?;
    if claims.repo.is_empty() {
        return None;
    }
    let own = claims
        .ac
        .first()
        .map(|a| a.scope.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| claims.ac.iter().find(|a| a.permission & crate::ci::token::WRITE != 0).map(|a| a.scope.as_str()))?;
    if own.starts_with("untrusted/") {
        return Some((claims.repo, own.to_owned()));
    }
    let eff = match requested_scope {
        "repo" => "repo",
        "global" => "global",
        _ => own,
    };
    Some((claims.repo, eff.to_owned()))
}

/// Pin `chunks` in this runner's local chunk tier for active leg `leg_id` so [`Local::trim`]
/// never evicts them mid-run (`kiln_ci::work::cow::ChunkLeaseTable`; AD-2).
pub fn pin_leg_chunks(leg_id: &str, chunks: &[String]) {
    let now_ms = crate::util::now_ms();
    let mut table = LOCAL_LEASES.lock();
    table.expire(now_ms, CHUNK_LEASE_TTL_MS);
    table.pin(leg_id, chunks.iter().cloned(), now_ms);
}

/// Release all local chunk leases held by `leg_id` once the leg exits.
pub fn release_leg_chunks(leg_id: &str) {
    LOCAL_LEASES.lock().release(leg_id);
}

/// RAII guard pinning active-leg chunk leases so future cancellation or early return ALWAYS
/// releases `LOCAL_LEASES` without leaking entries (AD-2 Blocker #4).
struct LegPinGuard(String);

impl LegPinGuard {
    fn pin(leg_id: String, chunks: &[String]) -> Self {
        pin_leg_chunks(&leg_id, chunks);
        Self(leg_id)
    }
}

impl Drop for LegPinGuard {
    fn drop(&mut self) {
        release_leg_chunks(&self.0);
    }
}

fn snapshot_pinned() -> HashSet<String> {
    let now_ms = crate::util::now_ms();
    let mut table = LOCAL_LEASES.lock();
    table.expire(now_ms, CHUNK_LEASE_TTL_MS);
    table.pinned_chunks(now_ms, CHUNK_LEASE_TTL_MS).into_iter().collect()
}

pub(crate) fn is_chunk_pinned(digest: &str) -> bool {
    let now_ms = crate::util::now_ms();
    let mut table = LOCAL_LEASES.lock();
    table.expire(now_ms, CHUNK_LEASE_TTL_MS);
    table.is_pinned(digest, now_ms, CHUNK_LEASE_TTL_MS)
}

/// Where a leg reaches kiln's cache, and as whom.
pub struct Service<'a> {
    pub http: &'a Client,
    /// The results service's origin.
    pub base: String,
    pub token: &'a str,
}

/// What `kiln/cache@v1` keeps: its paths, as given and as found on this machine.
#[derive(Debug, Clone)]
pub struct Paths {
    pub given: Vec<String>,
    pub resolved: Vec<PathBuf>,
}

impl Paths {
    /// `~` is the home directory; a relative path is the workspace's.
    pub fn new(given: &[String], workspace: &Path, home: Option<&Path>) -> Paths {
        let resolved = given
            .iter()
            .map(|p| match (p.strip_prefix("~/"), home) {
                (Some(rest), Some(h)) => h.join(rest),
                _ if p == "~" => home.map(Path::to_path_buf).unwrap_or_else(|| workspace.to_path_buf()),
                _ if Path::new(p).is_absolute() => PathBuf::from(p),
                _ => workspace.join(p),
            })
            .collect();
        Paths { given: given.to_vec(), resolved }
    }

    /// The cache's version: the paths it keeps, in kiln's format (never mistaken for
    /// `actions/cache`'s).
    pub fn version(&self) -> String {
        hex::encode(Sha256::digest(format!("kiln/cache v1\n{}", self.given.join("\n")).as_bytes()))
    }
}

/// One chunk of a cache's content.
#[derive(Debug, Clone, PartialEq)]
pub struct Chunk {
    pub digest: String,
    pub size: u64,
    pub offset: u64,
}

/// The local tier: `<work>/_cache/<2 hex>/<2 hex>/<digest>`.
pub struct Local {
    pub dir: PathBuf,
    pub max: u64,
}

impl Local {
    /// The tier under `work`, keeping at most `max` bytes (10 GiB when `None`).
    pub fn new(work: &Path, max: Option<u64>) -> Local {
        Local { dir: work.join("_cache"), max: max.unwrap_or(LOCAL_MAX) }
    }

    fn path(&self, digest: &str) -> PathBuf {
        self.dir.join(digest.get(0..2).unwrap_or("00")).join(digest.get(2..4).unwrap_or("00")).join(digest)
    }

    /// A chunk it holds, touched (it's the newest used now).
    pub(crate) fn get(&self, digest: &str) -> Option<Vec<u8>> {
        let p = self.path(digest);
        let data = std::fs::read(&p).ok()?;
        (hex::encode(Sha256::digest(&data)) == digest).then(|| {
            if let Ok(f) = std::fs::File::options().write(true).open(&p) {
                let _ = f.set_modified(std::time::SystemTime::now());
            }
            data
        })
    }

    pub(crate) fn put(&self, digest: &str, data: &[u8]) -> std::io::Result<()> {
        self.put_owned(digest, data, None)
    }

    /// Stores `data` under `digest` and records `(repo, scope)` ownership in `LOCAL_OWNERS` when
    /// provided (even when the chunk already exists on disk for another repo; P1 #4).
    pub(crate) fn put_owned(&self, digest: &str, data: &[u8], owner: Option<(&str, &str)>) -> std::io::Result<()> {
        let p = self.path(digest);
        if !p.is_file() {
            if let Some(d) = p.parent() {
                std::fs::create_dir_all(d)?;
            }
            let tmp = p.with_extension(format!("{}.tmp", crate::util::new_id()));
            std::fs::write(&tmp, data)?;
            std::fs::rename(tmp, p)?;
        }
        if let Some((repo, scope)) = owner {
            record_local_chunk_owner(digest, repo, scope);
        }
        Ok(())
    }

    /// Past its size, the least recently used unpinned chunks go; chunks pinned by active legs
    /// (`LOCAL_LEASES`) are never evicted mid-run (AD-2). Re-checks `LOCAL_LEASES` right before
    /// unlinking each chunk file so concurrent `pin_leg_chunks` cannot race with `trim()` (P3 #3).
    pub fn trim(&self) {
        let pinned = snapshot_pinned();
        let mut all: Vec<(std::time::SystemTime, u64, String, PathBuf)> = Vec::new();
        for a in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            for b in std::fs::read_dir(a.path()).into_iter().flatten().flatten() {
                for c in std::fs::read_dir(b.path()).into_iter().flatten().flatten() {
                    if let Ok(m) = c.metadata() {
                        let name = c.file_name().to_string_lossy().to_string();
                        all.push((m.modified().unwrap_or(std::time::UNIX_EPOCH), m.len(), name, c.path()));
                    }
                }
            }
        }
        let mut total: u64 = all.iter().map(|(_, n, _, _)| n).sum();
        all.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));
        for (_, n, name, p) in all {
            if total <= self.max {
                break;
            }
            if pinned.contains(&name) || is_chunk_pinned(&name) {
                continue;
            }
            if std::fs::remove_file(&p).is_ok() {
                LOCAL_OWNERS.lock().remove(&name);
                total = total.saturating_sub(n);
            }
        }
    }
}

/// `10G` (or `10GB`, `10GiB`), `512M`, `1048576`.
pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let s = s.strip_suffix("iB").or_else(|| s.strip_suffix("ib")).or_else(|| s.strip_suffix(['B', 'b'])).unwrap_or(s);
    let (n, mult) = match s.char_indices().last()? {
        (i, 'G' | 'g') => (s.get(..i)?, 1u64 << 30),
        (i, 'M' | 'm') => (s.get(..i)?, 1 << 20),
        (i, 'K' | 'k') => (s.get(..i)?, 1 << 10),
        _ => (s, 1),
    };
    n.trim().parse::<u64>().ok()?.checked_mul(mult)
}

/// The paths in one tar, each under its index; those that don't exist are left out.
pub fn archive(paths: &Paths, out: &Path) -> anyhow::Result<usize> {
    let mut b = tar::Builder::new(std::fs::File::create(out)?);
    b.follow_symlinks(false);
    let mut kept = 0;
    for (i, p) in paths.resolved.iter().enumerate() {
        if p.is_dir() {
            append_sorted(&mut b, Path::new(&i.to_string()), p)?;
            kept += 1;
        } else if p.is_file() {
            b.append_path_with_name(p, i.to_string())?;
            kept += 1;
        }
    }
    b.finish()?;
    Ok(kept)
}

/// `dir` into the tar as `name`, its entries in name order: the same files make the same archive,
/// and so the same chunks, whatever order the file system lists them in. Files, directories and
/// links are kept; sockets and devices aren't.
fn append_sorted(b: &mut tar::Builder<std::fs::File>, name: &Path, dir: &Path) -> anyhow::Result<()> {
    b.append_dir(name, dir)?;
    let mut entries: Vec<std::fs::DirEntry> = std::fs::read_dir(dir)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for e in entries {
        let (from, to, kind) = (e.path(), name.join(e.file_name()), e.file_type()?);
        if kind.is_dir() {
            append_sorted(b, &to, &from)?;
        } else if kind.is_file() || kind.is_symlink() {
            b.append_path_with_name(&from, &to)?;
        }
    }
    Ok(())
}

/// A tar back where its paths were named: unpacked in `staging` first (nothing in it can land
/// outside), then each index moved into place over what's there.
pub fn unpack(archive: &Path, paths: &Paths, staging: &Path) -> anyhow::Result<()> {
    let _ = std::fs::remove_dir_all(staging);
    std::fs::create_dir_all(staging)?;
    tar::Archive::new(std::fs::File::open(archive)?).unpack(staging)?;
    for (i, to) in paths.resolved.iter().enumerate() {
        let from = staging.join(i.to_string());
        if from.symlink_metadata().is_ok() {
            place(&from, to)?;
        }
    }
    let _ = std::fs::remove_dir_all(staging);
    Ok(())
}

/// `from` at `to`: renamed when it can be, else copied; a directory merged into one that's there.
fn place(from: &Path, to: &Path) -> anyhow::Result<()> {
    let meta = from.symlink_metadata()?;
    if meta.is_dir() && to.is_dir() {
        for e in std::fs::read_dir(from)? {
            let e = e?;
            place(&e.path(), &to.join(e.file_name()))?;
        }
        return Ok(());
    }
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if to.symlink_metadata().is_ok() && !to.is_dir() {
        std::fs::remove_file(to)?;
    }
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    // Another file system: copied.
    if meta.is_dir() {
        std::fs::create_dir_all(to)?;
        for e in std::fs::read_dir(from)? {
            let e = e?;
            place(&e.path(), &to.join(e.file_name()))?;
        }
    } else if meta.file_type().is_symlink() {
        #[cfg(unix)]
        std::os::unix::fs::symlink(std::fs::read_link(from)?, to)?;
    } else {
        std::fs::copy(from, to)?;
    }
    Ok(())
}

/// A file's content-defined chunks (the store's cuts), and its SHA-256; each kept in `local`.
pub fn chunks(path: &Path, local: Option<&Local>) -> anyhow::Result<(String, u64, Vec<Chunk>)> {
    chunks_with_owner(path, local, None)
}

fn chunks_with_owner(path: &Path, local: Option<&Local>, owner: Option<(&str, &str)>) -> anyhow::Result<(String, u64, Vec<Chunk>)> {
    let mut f = std::fs::File::open(path)?;
    let mut whole = Sha256::new();
    let mut cut = Cdc::new();
    let mut pending: Vec<u8> = Vec::with_capacity(cdc::MAX * 2);
    let (mut start, mut eof, mut size, mut offset) = (0usize, false, 0u64, 0u64);
    let mut buf = vec![0u8; 4 << 20];
    let mut out = Vec::new();
    loop {
        while !eof && pending.len() - start < cdc::MAX {
            if start > 0 {
                pending.drain(..start);
                start = 0;
            }
            let n = f.read(&mut buf)?;
            if n == 0 {
                eof = true;
            } else {
                let got = buf.get(..n).unwrap_or_default();
                whole.update(got);
                pending.extend_from_slice(got);
                size += n as u64;
            }
        }
        let rest = pending.get(start..).unwrap_or_default();
        match cut.next(rest, eof) {
            Some(n) if n > 0 => {
                let data = rest.get(..n).unwrap_or_default();
                let digest = hex::encode(Sha256::digest(data));
                if let Some(l) = local {
                    l.put_owned(&digest, data, owner)?;
                }
                out.push(Chunk { digest, size: n as u64, offset });
                offset += n as u64;
                start += n;
            }
            _ => break,
        }
    }
    Ok((hex::encode(whole.finalize()), size, out))
}

impl Service<'_> {
    async fn post_with_format(&self, what: &str, body: &Value, manifest_v2: bool) -> anyhow::Result<(u16, Value)> {
        let url = format!("{}/_kiln/cache/{what}", self.base.trim_end_matches('/'));
        let mut req = self.http.post(&url).bearer(self.token).header("content-type", "application/json");
        if manifest_v2 {
            req = req.header(cas::CACHE_FORMAT_HEADER, cas::MANIFEST_FORMAT_V2);
        }
        let resp = req.body(serde_json::to_vec(body)?).timeout(Duration::from_secs(300)).send().await?;
        let status = resp.status();
        let v: Value = if status == 204 { Value::Null } else { resp.json(64 << 20).await.unwrap_or_default() };
        Ok((status, v))
    }

    async fn post(&self, what: &str, body: &Value) -> anyhow::Result<(u16, Value)> {
        self.post_with_format(what, body, true).await
    }
}

/// Serves a locally cached chunk to a peer ONLY if `LOCAL_OWNERS` authorizes `(repo, scope)` for
/// `digest`, enforcing strict repo & trust-scope isolation (P1 #4).
pub(crate) fn serve_p2p_chunk(local: &Local, digest: &str, repo: &str, scope: &str) -> Option<Vec<u8>> {
    if !local_chunk_allowed(digest, repo, scope) {
        return None;
    }
    local.get(digest)
}

/// Register `local` with the runner's P2P `reach::node` so peers speaking `P2P_CAS_CHUNKS` can
/// pull verified, tenant-authorized FastCDC chunks directly over sub-framed QUIC.
fn register_p2p_provider(local: &Local) {
    if let Some(node) = crate::reach::node::global() {
        let dir = local.dir.clone();
        let max = local.max;
        node.register_cas_chunk_provider(Arc::new(move |digest: &str, repo: &str, scope: &str| {
            let tier = Local { dir: dir.clone(), max };
            serve_p2p_chunk(&tier, digest, repo, scope)
        }));
    }
}

/// Fetch one verified chunk: try tenant-scoped P2P QUIC (`P2P_CAS_CHUNKS`) first when `owner` and
/// a reach node are available, falling back transparently to the server HTTP endpoint on miss,
/// timeout, or digest mismatch (P1 #4).
async fn fetch_chunk_p2p_or_http(svc: &Service<'_>, entry_id: i64, digest: &str, owner: Option<(&str, &str)>) -> anyhow::Result<Vec<u8>> {
    if let Some((repo, scope)) = owner
        && let Some(node) = crate::reach::node::global()
        && let Some(bytes) = node.fetch_cas_chunk(digest, repo, scope, P2P_CHUNK_TIMEOUT).await
        && hex::encode(Sha256::digest(&bytes)) == digest
    {
        return Ok(bytes);
    }
    let url = format!("{}/_kiln/cache/entries/{entry_id}/chunks/{digest}", svc.base.trim_end_matches('/'));
    let resp = svc.http.get(&url).bearer(svc.token).timeout(Duration::from_secs(600)).send().await?;
    anyhow::ensure!(resp.is_success(), "chunk {digest}: HTTP {}", resp.status());
    let d = resp.bytes(cdc::MAX + 1).await?.to_vec();
    anyhow::ensure!(hex::encode(Sha256::digest(&d)) == digest, "chunk {digest} arrived corrupted");
    Ok(d)
}

/// What a restore found.
pub struct Found {
    pub key: String,
    pub downloaded: u64,
    pub local_bytes: u64,
    /// Its content's SHA-256 (or server-derived `manifest-v2` digest), hex; none when only looked up.
    pub digest: Option<String>,
    /// kiln's hand-on of it to this runner process (docs/ci.md W27-R08), when it came whole by
    /// the digest kiln handed it on by.
    pub hand_on: Option<Value>,
}

/// The first entry `keys` name (the first key, then each restore key, as GitHub looks), its
/// chunks from the local tier, P2P QUIC peers (`P2P_CAS_CHUNKS`), or the server in parallel
/// bounded batches, into `archive`, checked against its negotiated digest (`manifest-v2` or v1).
/// `None` on a miss.
pub async fn restore(svc: &Service<'_>, keys: &[String], version: &str, scope: &str, local: Option<&Local>, archive: &Path, look_only: bool) -> anyhow::Result<Option<Found>> {
    if let Some(l) = local {
        register_p2p_provider(l);
    }
    let (status, v) = svc
        .post("lookup", &json!({ "keys": keys, "version": version, "scope": scope, "format": cas::MANIFEST_FORMAT_V2 }))
        .await?;
    if status == 204 {
        return Ok(None);
    }
    anyhow::ensure!((200..300).contains(&status), "{}", v.get("message").and_then(Value::as_str).unwrap_or("the cache lookup failed"));
    let id = v.get("id").and_then(Value::as_i64).unwrap_or_default();
    let key = v.get("key").and_then(Value::as_str).unwrap_or_default().to_owned();
    if look_only {
        return Ok(Some(Found { key, downloaded: 0, local_bytes: 0, digest: None, hand_on: None }));
    }
    let is_manifest_v2 = v.get("format").and_then(Value::as_str) == Some(cas::MANIFEST_FORMAT_V2);
    let want = v.pointer("/object/digest").and_then(Value::as_str).unwrap_or_default().to_owned();
    let list: Vec<(String, u64)> = v.pointer("/object/chunks").cloned().map(serde_json::from_value).transpose()?.unwrap_or_default();
    if is_manifest_v2 {
        let got_manifest = cas::manifest_digest(&list);
        anyhow::ensure!(got_manifest == want, "the cache manifest hashes to sha256:{got_manifest}, not sha256:{want}");
    }

    // Pin this restore's chunks under a RAII Drop guard so concurrent `Local::trim` never evicts
    // them mid-restore and future cancellation always releases the lease cleanly (AD-2 Blocker #4).
    let pin_id = format!("restore-{}", crate::util::new_id());
    let all_digests: Vec<String> = list.iter().map(|(d, _)| d.clone()).collect();
    let _pin_guard = LegPinGuard::pin(pin_id, &all_digests);

    let owner = leg_owner(svc.token, scope);
    let (got, downloaded, local_bytes) = restore_chunks(svc, id, &list, &want, is_manifest_v2, local, archive, owner.as_ref()).await?;

    let hand_on = v.get("hand_on").filter(|h| !h.is_null()).cloned();
    Ok(Some(Found { key, downloaded, local_bytes, digest: Some(got), hand_on }))
}

/// Writes one verified chunk's bytes at every byte offset where it occurs in `archive` (keeping
/// peak RAM bounded to `<= CHUNK_CONCURRENCY * 8 MiB` even when `local` is `None`).
fn write_chunk_at_offsets(file: &mut std::fs::File, offsets: &[u64], data: &[u8]) -> std::io::Result<()> {
    for &off in offsets {
        file.seek(SeekFrom::Start(off))?;
        file.write_all(data)?;
    }
    Ok(())
}

/// Computes deduplicated chunk offset map `(digest, expected_size, offsets)` and total archive size.
fn plan_chunk_offsets(list: &[(String, u64)]) -> anyhow::Result<(u64, Vec<(String, u64, Vec<u64>)>)> {
    let mut order: Vec<(String, u64, Vec<u64>)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut offset = 0u64;
    for (digest, size) in list {
        if let Some(&idx) = index.get(digest) {
            if let Some((_, want_sz, offsets)) = order.get_mut(idx) {
                anyhow::ensure!(*want_sz == *size, "inconsistent chunk size for {digest}: {want_sz} vs {size}");
                offsets.push(offset);
            }
        } else {
            let idx = order.len();
            index.insert(digest.clone(), idx);
            order.push((digest.clone(), *size, vec![offset]));
        }
        offset = offset.checked_add(*size).ok_or_else(|| anyhow::anyhow!("cache archive size overflow"))?;
    }
    Ok((offset, order))
}

#[allow(clippy::too_many_arguments)]
async fn restore_chunks(
    svc: &Service<'_>,
    id: i64,
    list: &[(String, u64)],
    want: &str,
    is_manifest_v2: bool,
    local: Option<&Local>,
    archive: &Path,
    owner: Option<&(String, String)>,
) -> anyhow::Result<(String, u64, u64)> {
    let (total_size, planned) = plan_chunk_offsets(list)?;

    // Pre-create `archive` and populate any locally cached chunks directly at their byte offsets
    // inside `rt::blocking` (zero synchronous disk I/O on the async shard).
    let archive_path = archive.to_path_buf();
    let local_cfg = local.map(|l| Local { dir: l.dir.clone(), max: l.max });
    let owner_local = owner.cloned();
    let (missing, local_bytes) = crate::rt::blocking(move || -> anyhow::Result<(Vec<(String, u64, Vec<u64>)>, u64)> {
        let mut f = std::fs::OpenOptions::new().create(true).truncate(true).write(true).open(&archive_path)?;
        f.set_len(total_size)?;
        let mut missing = Vec::new();
        let mut local_bytes = 0u64;
        for (digest, expected_size, offsets) in planned {
            if let Some(data) = local_cfg.as_ref().and_then(|l| l.get(&digest))
                && u64::try_from(data.len()).ok() == Some(expected_size)
            {
                write_chunk_at_offsets(&mut f, &offsets, &data)?;
                if let Some((repo, scope)) = &owner_local {
                    record_local_chunk_owner(&digest, repo, scope);
                }
                local_bytes = local_bytes.saturating_add(expected_size.saturating_mul(u64::try_from(offsets.len()).unwrap_or(1)));
            } else {
                missing.push((digest, expected_size, offsets));
            }
        }
        f.flush()?;
        Ok((missing, local_bytes))
    })
    .await??;

    // Fetch missing chunks in bounded parallel batches (`<= CHUNK_CONCURRENCY * 8 MiB` peak RAM)
    // and stream each batch directly to its target offsets in `archive` inside `rt::blocking`.
    let owner_ref = owner.map(|(r, s)| (r.as_str(), s.as_str()));
    let mut downloaded = 0u64;
    for batch in missing.chunks(CHUNK_CONCURRENCY) {
        let futs: Vec<_> = batch
            .iter()
            .map(|(d, sz, offs)| async move { (d.clone(), *sz, offs.clone(), fetch_chunk_p2p_or_http(svc, id, d, owner_ref).await) })
            .collect();
        let mut ready: Vec<(String, Vec<u64>, Vec<u8>)> = Vec::with_capacity(batch.len());
        for (digest, expected_size, offsets, res) in futures::future::join_all(futs).await {
            let data = res?;
            anyhow::ensure!(u64::try_from(data.len()).ok() == Some(expected_size), "chunk {digest} is {} bytes, not {expected_size}", data.len());
            downloaded = downloaded.saturating_add(expected_size);
            ready.push((digest, offsets, data));
        }
        let archive_path = archive.to_path_buf();
        let local_cfg = local.map(|l| Local { dir: l.dir.clone(), max: l.max });
        let owner_batch = owner.cloned();
        crate::rt::blocking(move || -> anyhow::Result<()> {
            let mut f = std::fs::OpenOptions::new().write(true).open(&archive_path)?;
            for (digest, offsets, data) in ready {
                write_chunk_at_offsets(&mut f, &offsets, &data)?;
                if let Some(l) = &local_cfg {
                    l.put_owned(&digest, &data, owner_batch.as_ref().map(|(r, s)| (r.as_str(), s.as_str())))?;
                }
            }
            f.flush()?;
            Ok(())
        })
        .await??;
    }

    let verified_digest = if is_manifest_v2 {
        want.to_owned()
    } else {
        let archive_path = archive.to_path_buf();
        let got = crate::rt::blocking(move || crate::sync::blobs::hash_file(&archive_path)).await??;
        anyhow::ensure!(got == want, "the cache's content hashes to sha256:{got}, not sha256:{want}");
        got
    };
    Ok((verified_digest, downloaded, local_bytes))
}

/// What a save sent.
pub struct Saved {
    pub chunks: usize,
    pub uploaded: u64,
    pub size: u64,
    /// Its content's SHA-256 (or server-derived `manifest-v2` digest), hex.
    pub digest: String,
}

/// `archive` as the entry `key`: its chunks cut, those the repository's caches lack uploaded
/// concurrently in bounded batches (from the local tier or the archive itself), then committed as
/// `manifest-v2` (with automatic v1 rolling-upgrade fallback if talking to an older server).
/// `None` when another save of the key got there first.
pub async fn save(svc: &Service<'_>, key: &str, version: &str, scope: &str, local: Option<&Local>, archive: &Path) -> anyhow::Result<Option<Saved>> {
    if let Some(l) = local {
        register_p2p_provider(l);
    }
    let a = archive.to_path_buf();
    let keep = local.map(|l| Local { dir: l.dir.clone(), max: l.max });
    let owner = leg_owner(svc.token, scope);
    let (whole_digest, size, list) = crate::rt::blocking(move || {
        chunks_with_owner(&a, keep.as_ref(), owner.as_ref().map(|(r, s)| (r.as_str(), s.as_str())))
    })
    .await??;
    let digests: Vec<&String> = list.iter().map(|c| &c.digest).collect();
    let (status, v) = svc.post("missing", &json!({ "chunks": digests, "scope": scope })).await?;
    anyhow::ensure!((200..300).contains(&status), "{}", v.get("message").and_then(Value::as_str).unwrap_or("the cache refused the save"));
    let missing: HashSet<String> = v.get("missing").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();

    // Deduplicate missing chunks and upload concurrently in bounded batches.
    let mut to_upload: Vec<&Chunk> = Vec::new();
    let mut sent: HashSet<&str> = HashSet::new();
    for c in list.iter().filter(|c| missing.contains(&c.digest)) {
        if sent.insert(&c.digest) {
            to_upload.push(c);
        }
    }
    let mut uploaded = 0u64;
    for batch in to_upload.chunks(CHUNK_CONCURRENCY) {
        let batch_meta: Vec<(String, u64, u64)> = batch.iter().map(|c| (c.digest.clone(), c.offset, c.size)).collect();
        let archive_path = archive.to_path_buf();
        let local_cfg = local.map(|l| Local { dir: l.dir.clone(), max: l.max });
        let prepared: Vec<(String, u64, Vec<u8>)> = crate::rt::blocking(move || -> anyhow::Result<Vec<(String, u64, Vec<u8>)>> {
            let mut f = std::fs::File::open(&archive_path)?;
            let mut out = Vec::with_capacity(batch_meta.len());
            for (digest, offset, size) in batch_meta {
                let data = match local_cfg.as_ref().and_then(|l| l.get(&digest)) {
                    Some(d) => d,
                    None => {
                        let mut d = vec![0u8; usize::try_from(size).unwrap_or(0)];
                        f.seek(SeekFrom::Start(offset))?;
                        f.read_exact(&mut d)?;
                        d
                    }
                };
                out.push((digest, size, data));
            }
            Ok(out)
        })
        .await??;
        let futs: Vec<_> = prepared
            .into_iter()
            .map(|(digest, sz, data)| async move {
                let url = format!("{}/_kiln/cache/chunks/{digest}", svc.base.trim_end_matches('/'));
                let resp = svc.http.put(&url).bearer(svc.token).body(data).timeout(Duration::from_secs(600)).send().await?;
                anyhow::ensure!(resp.is_success(), "chunk {digest}: HTTP {}", resp.status());
                Ok::<u64, anyhow::Error>(sz)
            })
            .collect();
        for res in futures::future::join_all(futs).await {
            uploaded = uploaded.saturating_add(res?);
        }
    }

    let pairs: Vec<(String, u64)> = list.iter().map(|c| (c.digest.clone(), c.size)).collect();
    let m_digest = cas::manifest_digest(&pairs);
    let (status, v) = svc
        .post_with_format(
            "entries",
            &json!({ "key": key, "version": version, "scope": scope, "format": cas::MANIFEST_FORMAT_V2, "object": { "digest": m_digest, "size": size, "chunks": pairs } }),
            true,
        )
        .await?;
    if status == 409 {
        return Ok(None);
    }
    if (200..300).contains(&status) {
        let server_digest = v.get("digest").and_then(Value::as_str).map(str::to_owned).unwrap_or(m_digest);
        return Ok(Some(Saved { chunks: list.len(), uploaded, size, digest: server_digest }));
    }
    // Rolling-upgrade fallback: an older server that doesn't understand `manifest-v2` rejects the
    // manifest digest with 400 expecting whole-archive SHA-256; retry once in v1 format.
    if status == 400 && v.get("message").and_then(Value::as_str).is_some_and(|m| m.contains("the chunks make sha256:")) {
        let (st1, v1) = svc
            .post_with_format(
                "entries",
                &json!({ "key": key, "version": version, "scope": scope, "object": { "digest": whole_digest, "size": size, "chunks": pairs } }),
                false,
            )
            .await?;
        if st1 == 409 {
            return Ok(None);
        }
        anyhow::ensure!((200..300).contains(&st1), "{}", v1.get("message").and_then(Value::as_str).unwrap_or("the cache refused the save"));
        return Ok(Some(Saved { chunks: list.len(), uploaded, size, digest: whole_digest }));
    }
    anyhow::bail!("{}", v.get("message").and_then(Value::as_str).unwrap_or("the cache refused the save"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn w08_r09_archive_round_trip() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let ws = dir.path().join("ws");
        let home = dir.path().join("home");
        std::fs::create_dir_all(ws.join("target/debug"))?;
        std::fs::create_dir_all(home.join(".cargo/registry"))?;
        std::fs::write(ws.join("target/debug/app"), "binary")?;
        std::fs::write(home.join(".cargo/registry/index"), "crates")?;
        std::fs::write(ws.join("lock.txt"), "one file")?;
        let paths = Paths::new(&["target".into(), "~/.cargo/registry".into(), "lock.txt".into(), "missing".into()], &ws, Some(&home));
        for name in ["zeta", "alpha", "mid"] {
            std::fs::write(ws.join("target").join(name), name)?;
        }
        let tar = dir.path().join("c.tar");
        assert_eq!(archive(&paths, &tar)?, 3, "what doesn't exist is left out");
        // Each directory's entries in name order, whatever order the file system keeps.
        let names: Vec<String> = tar::Archive::new(std::fs::File::open(&tar)?).entries()?.filter_map(|e| e.ok()?.path().ok().map(|p| p.to_string_lossy().trim_end_matches('/').to_owned())).filter(|n| n.starts_with("0/")).collect();
        assert_eq!(names, ["0/alpha", "0/debug", "0/debug/app", "0/mid", "0/zeta"], "{names:?}");
        // Gone, then back where each was.
        std::fs::remove_dir_all(ws.join("target"))?;
        std::fs::remove_dir_all(home.join(".cargo"))?;
        std::fs::remove_file(ws.join("lock.txt"))?;
        unpack(&tar, &paths, &dir.path().join("staging"))?;
        assert_eq!(std::fs::read_to_string(ws.join("target/debug/app"))?, "binary");
        assert_eq!(std::fs::read_to_string(home.join(".cargo/registry/index"))?, "crates");
        assert_eq!(std::fs::read_to_string(ws.join("lock.txt"))?, "one file");
        // The version names the paths, and isn't actions/cache's.
        assert_ne!(paths.version(), Paths::new(&["target".into()], &ws, None).version());
        Ok(())
    }

    #[test]
    fn w08_r09_chunks_and_the_local_tier() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let f = dir.path().join("blob");
        // 6 MiB of noise: several chunks, the same cuts as the store's.
        let data: Vec<u8> = (0..6u32 << 20).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
        std::fs::write(&f, &data)?;
        let local = Local { dir: dir.path().join("_cache"), max: 1 << 30 };
        let (digest, size, list) = chunks(&f, Some(&local))?;
        assert_eq!((digest, size), (hex::encode(Sha256::digest(&data)), data.len() as u64));
        let cuts: Vec<u64> = cdc::cuts(&data).into_iter().map(|n| n as u64).collect();
        assert_eq!(list.iter().map(|c| c.size).collect::<Vec<_>>(), cuts);
        assert!(list.windows(2).all(|w| w.get(1).map(|b| b.offset) == w.first().map(|a| a.offset + a.size)));
        assert!(list.iter().all(|c| local.get(&c.digest).is_some()), "kept in the local tier");
        // Past its size, the oldest go.
        let small = Local { dir: local.dir.clone(), max: 1 };
        small.trim();
        assert!(list.iter().all(|c| local.get(&c.digest).is_none()));
        assert_eq!((parse_size("10G"), parse_size("512M"), parse_size("42")), (Some(10 << 30), Some(512 << 20), Some(42)));
        assert_eq!((parse_size("20GB"), parse_size("20GiB"), parse_size("1 k"), parse_size("lots")), (Some(20 << 30), Some(20 << 30), Some(1 << 10), None));
        Ok(())
    }

    /// AD-2: Active-leg chunk lease pinning prevents `Local::trim` from evicting a running leg's
    /// chunks mid-run; releasing the lease on leg exit allows GC to reclaim them cleanly.
    #[test]
    fn ad2_active_leg_chunk_leases_prevent_mid_run_local_eviction() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let local = Local { dir: dir.path().join("_cache"), max: 1 };
        let pinned_data = b"active-leg-chunk-bytes-pinned".to_vec();
        let unpinned_data = b"idle-chunk-bytes-evictable".to_vec();
        let d_pinned = hex::encode(Sha256::digest(&pinned_data));
        let d_unpinned = hex::encode(Sha256::digest(&unpinned_data));
        local.put(&d_pinned, &pinned_data)?;
        local.put(&d_unpinned, &unpinned_data)?;

        let leg_id = format!("test-pin-leg-{}", crate::util::new_id());
        pin_leg_chunks(&leg_id, std::slice::from_ref(&d_pinned));
        local.trim();
        assert_eq!(local.get(&d_pinned), Some(pinned_data), "pinned chunk must survive Local::trim mid-run");
        assert_eq!(local.get(&d_unpinned), None, "unpinned chunk over quota is evicted");

        release_leg_chunks(&leg_id);
        local.trim();
        assert_eq!(local.get(&d_pinned), None, "chunk is reclaimed once leg releases its lease");
        Ok(())
    }

    /// AD-2 Blocker #4: Offset-based chunk assembly writes repeated chunks directly at their
    /// target file offsets (bounding RAM to `<= CHUNK_CONCURRENCY * 8 MiB` without buffering the
    /// whole archive) and `LegPinGuard` releases leases automatically on Drop/cancellation.
    #[test]
    fn ad2_offset_assembly_and_raii_leg_pin_drop_guard() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let a = b"chunk-A-repeated-bytes".to_vec();
        let b = b"chunk-B-middle-payload-0123456789".to_vec();
        let da = hex::encode(Sha256::digest(&a));
        let db = hex::encode(Sha256::digest(&b));
        let list = vec![(da.clone(), a.len() as u64), (db.clone(), b.len() as u64), (da.clone(), a.len() as u64)];
        let (total, plan) = plan_chunk_offsets(&list)?;
        assert_eq!(total, (a.len() * 2 + b.len()) as u64);
        assert_eq!(plan.len(), 2, "duplicate chunk deduplicated to two offsets");
        let out_path = dir.path().join("assembled.bin");
        let mut f = std::fs::OpenOptions::new().create(true).truncate(true).write(true).open(&out_path)?;
        f.set_len(total)?;
        // Write out of order (chunk B then chunk A at offsets 0 and a+b) as concurrent batches arrive.
        for (dig, _, offs) in &plan {
            let bytes = if dig == &da { &a } else { &b };
            write_chunk_at_offsets(&mut f, offs, bytes)?;
        }
        f.flush()?;
        let got = std::fs::read(&out_path)?;
        let expected: Vec<u8> = [a.as_slice(), b.as_slice(), a.as_slice()].concat();
        assert_eq!(got, expected);

        // RAII LegPinGuard releases LOCAL_LEASES even on early scope exit / future drop.
        let local = Local { dir: dir.path().join("_cache"), max: 1 };
        local.put(&da, &a)?;
        {
            let _guard = LegPinGuard::pin(format!("raii-{}", crate::util::new_id()), std::slice::from_ref(&da));
            local.trim();
            assert_eq!(local.get(&da), Some(a.clone()), "pinned while guard is alive");
        }
        local.trim();
        assert_eq!(local.get(&da), None, "released automatically when LegPinGuard drops");
        Ok(())
    }

    /// P1 #4: P2P CAS chunk provider enforces strict per-repo and trust-scope ownership via
    /// `LOCAL_OWNERS`: cross-repo, untrusted-vs-trusted, trusted-vs-untrusted, cross-PR, and
    /// unowned requests return `None` (`NotFound`), while same-repo matching requests succeed.
    #[test]
    fn ad2_p2p_cas_provider_enforces_repo_and_trust_scope_isolation() -> anyhow::Result<()> {
        use base64::Engine as _;
        let dir = tempfile::tempdir()?;
        let local = Local { dir: dir.path().join("_cache"), max: 1 << 30 };

        let trusted_bytes = b"repo-a-trusted-main-secret-chunk".to_vec();
        let pr42_bytes = b"repo-a-pr42-untrusted-chunk".to_vec();
        let unowned_bytes = b"legacy-unowned-chunk-bytes".to_vec();
        let d_trusted = hex::encode(Sha256::digest(&trusted_bytes));
        let d_pr42 = hex::encode(Sha256::digest(&pr42_bytes));
        let d_unowned = hex::encode(Sha256::digest(&unowned_bytes));

        local.put_owned(&d_trusted, &trusted_bytes, Some(("repo-a", "refs/heads/main")))?;
        local.put_owned(&d_pr42, &pr42_bytes, Some(("repo-a", "untrusted/refs/pull/42/merge")))?;
        local.put(&d_unowned, &unowned_bytes)?;

        // Cross-repo request -> None!
        assert_eq!(serve_p2p_chunk(&local, &d_trusted, "repo-b", "refs/heads/main"), None);
        // Untrusted PR requesting trusted chunk -> None!
        assert_eq!(serve_p2p_chunk(&local, &d_trusted, "repo-a", "untrusted/refs/pull/42/merge"), None);
        // Cross-PR request -> None!
        assert_eq!(serve_p2p_chunk(&local, &d_pr42, "repo-a", "untrusted/refs/pull/99/merge"), None);
        // Trusted leg requesting untrusted PR chunk -> None!
        assert_eq!(serve_p2p_chunk(&local, &d_pr42, "repo-a", "refs/heads/main"), None);
        // Unowned chunk -> None for every caller!
        assert_eq!(serve_p2p_chunk(&local, &d_unowned, "repo-a", "refs/heads/main"), None);

        // Same-repo trusted requests (same ref, another trusted ref, or repo scope) -> Some!
        assert_eq!(serve_p2p_chunk(&local, &d_trusted, "repo-a", "refs/heads/main"), Some(trusted_bytes.clone()));
        assert_eq!(serve_p2p_chunk(&local, &d_trusted, "repo-a", "refs/heads/feature"), Some(trusted_bytes.clone()));
        assert_eq!(serve_p2p_chunk(&local, &d_trusted, "repo-a", "repo"), Some(trusted_bytes));
        // Same-repo matching untrusted PR -> Some!
        assert_eq!(serve_p2p_chunk(&local, &d_pr42, "repo-a", "untrusted/refs/pull/42/merge"), Some(pr42_bytes));

        // JWT `leg_owner` keeps untrusted PR strictly scoped to `untrusted/...` even if `scope == "repo"`.
        let mk_jwt = |repo: &str, scope: &str| -> anyhow::Result<String> {
            let claims = crate::ci::token::Claims {
                iss: "kiln".into(),
                aud: "kiln".into(),
                sub: "leg-1".into(),
                run: "run-1".into(),
                repo: repo.into(),
                scp: "Actions.Results:run-1:leg-1".into(),
                ac: vec![crate::ci::token::Access { scope: scope.into(), permission: crate::ci::token::READ | crate::ci::token::WRITE }],
                cm: "write".into(),
                iat: 1,
                nbf: 1,
                exp: i64::MAX,
                att: None,
                ep: None,
                gn: None,
            };
            let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
            Ok(format!("{}.{}.sig", b64.encode(b"{}"), b64.encode(serde_json::to_vec(&claims)?)))
        };
        let pr_tok = mk_jwt("repo-a", "untrusted/refs/pull/42/merge")?;
        assert_eq!(leg_owner(&pr_tok, "repo"), Some(("repo-a".into(), "untrusted/refs/pull/42/merge".into())));
        let main_tok = mk_jwt("repo-a", "refs/heads/main")?;
        assert_eq!(leg_owner(&main_tok, "repo"), Some(("repo-a".into(), "repo".into())));
        assert_eq!(leg_owner(&main_tok, "ref"), Some(("repo-a".into(), "refs/heads/main".into())));
        assert_eq!(leg_owner("not-a-jwt", "repo"), None);
        Ok(())
    }
}
