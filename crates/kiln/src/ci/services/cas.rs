//! The content-addressed store (docs/ci.md W08-R01), behind kiln's `Blobs` (docs/blobs.md,
//! CP-T10.1): an object is named by its content's SHA-256 and kept at `cas/<digest>` in the store
//! `[blobs]` names, so the same content saved twice (one cache under two keys, an artifact uploaded
//! again) is kept once. In the local store it's cut into content-defined chunks
//! (`crate::blobs::chunks`): two versions of a large object share every chunk the change didn't
//! touch.
//!
//! `cas_index` records the objects kept, whichever store holds them, so a lookup asks the store
//! nothing and [`collect`] finds what nothing refers to without listing the store. Content arrives in
//! a file, assembled from an upload's parts in [`staging`], and goes up from there; reads stream any
//! byte range, a piece at a time.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use bytes::Bytes;
use kiln_seams::blobs::{Blobs, Cond, LIST_MAX, Put, Refusal};
use parking_lot::Mutex;
use rusqlite::{OptionalExtension as _, params};
use sha2::Digest as _;

use crate::hub::Hub;

/// An object put or found is never collected sooner than this: an upload may be about to refer to it.
pub(crate) const GRACE: Duration = Duration::from_secs(3600);
/// Objects one collection lets go, at most.
const COLLECT_MAX: usize = 100_000;
/// Locks objects are taken and let go under, by digest.
const STRIPES: usize = 64;

/// Format tag negotiated for Merkle FastCDC manifests (`AD-2`, multi-backend `Blobs`).
pub const MANIFEST_FORMAT_V2: &str = "manifest-v2";
/// HTTP header carrying the negotiated cache format (`X-Kiln-Cache-Format: manifest-v2`).
pub const CACHE_FORMAT_HEADER: &str = "x-kiln-cache-format";
/// Domain separator for server-derived Merkle manifest digests (`cas-manifest/<digest>`).
const MANIFEST_DOMAIN_V2: &[u8] = b"kiln/cas-manifest/v2\n";

/// A stored object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Object {
    /// SHA-256 of the content (or server-derived Merkle manifest digest for `manifest-v2`), hex.
    pub digest: String,
    pub size: u64,
}

/// A chunked manifest stored at `cas-manifest/<manifest_digest>` (isolated from raw `cas/<sha256>`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ManifestV2 {
    pub format: String,
    pub size: u64,
    pub chunks: crate::blobs::chunks::Chunks,
}

/// `<data>/cas`: where uploads are assembled, and the local store keeps its chunks.
pub fn root(hub: &Hub) -> PathBuf {
    hub.cfg.data("cas")
}

/// Where uploads are assembled before they go into the store.
pub fn staging(hub: &Hub) -> PathBuf {
    root(hub).join("staging")
}

/// The key a raw content-addressed object is kept at.
pub fn key(digest: &str) -> String {
    format!("cas/{digest}")
}

/// The key a Merkle FastCDC manifest is kept at (isolated from raw-stream `cas/<sha256>`).
pub fn manifest_key(digest: &str) -> String {
    format!("cas-manifest/{digest}")
}

/// The key an individual FastCDC chunk is kept at across multi-backend `Blobs` (Local, S3, Mantle).
pub fn chunk_key(digest: &str) -> String {
    format!("cas-chunks/{digest}")
}

/// Server-derived Merkle/manifest digest over repo-verified `(chunk_digest, chunk_size)` pairs.
/// Domain-separated from raw whole-archive SHA-256 and stored exclusively under `cas-manifest/`.
pub fn manifest_digest(chunks: &[(String, u64)]) -> String {
    let mut h = sha2::Sha256::new();
    h.update(MANIFEST_DOMAIN_V2);
    for (d, n) in chunks {
        h.update(d.to_ascii_lowercase().as_bytes());
        h.update(b":");
        h.update(n.to_string().as_bytes());
        h.update(b"\n");
    }
    hex::encode(h.finalize())
}

/// What taking an object in and letting one go are serialized by, a digest at a time: a collection
/// never lets go of an object a put has just found, nor one whose upload is under way. Each stripe a gate,
/// one at a time in the order they came, with no lock (`crate::turn`; goal 5, plan 01a1a59c2aae, its top
/// goal: runners' cache and artifact uploads took async-lock's mutexes, whose waits are event-listener's).
struct Guard {
    stripes: Vec<crate::turn::Gate>,
    /// Objects or chunks being uploaded now, by digest (as many as uploads under way).
    uploading: Mutex<HashSet<String>>,
    /// Chunks pinned by active legs until leg exit so GC never evicts an active leg's chunks mid-run.
    pinned_by_leg: Mutex<HashMap<String, HashSet<String>>>,
}

static GUARD: LazyLock<Guard> = LazyLock::new(|| Guard {
    stripes: (0..STRIPES).map(|_| crate::turn::Gate::one()).collect(),
    uploading: Mutex::default(),
    pinned_by_leg: Mutex::default(),
});

/// Pin `digests` on behalf of active leg `leg_id` so server GC never collects them mid-run.
pub fn pin_leg_chunks(leg_id: &str, digests: impl IntoIterator<Item = String>) {
    let mut map = GUARD.pinned_by_leg.lock();
    map.entry(leg_id.to_owned()).or_default().extend(digests);
}

/// Release all chunk pins held by `leg_id` once the leg exits.
pub fn release_leg_chunks(leg_id: &str) {
    GUARD.pinned_by_leg.lock().remove(leg_id);
}

fn snapshot_pinned_chunks() -> HashSet<String> {
    let map = GUARD.pinned_by_leg.lock();
    map.values().flat_map(|s| s.iter().cloned()).collect()
}

fn stripe(digest: &str) -> &'static crate::turn::Gate {
    let n = digest.bytes().fold(0usize, |h, b| h.wrapping_mul(31).wrapping_add(usize::from(b))) % STRIPES;
    // `n` is below STRIPES, the length.
    GUARD.stripes.get(n).unwrap_or_else(|| first_stripe())
}

fn first_stripe() -> &'static crate::turn::Gate {
    static ONE: crate::turn::Gate = crate::turn::Gate::one();
    GUARD.stripes.first().unwrap_or(&ONE)
}

/// An upload under way, so a collection leaves its object alone; gone with it.
struct Uploading(String);

impl Uploading {
    fn start(digest: &str) -> Self {
        GUARD.uploading.lock().insert(digest.to_owned());
        Self(digest.to_owned())
    }
}

impl Drop for Uploading {
    fn drop(&mut self) {
        GUARD.uploading.lock().remove(&self.0);
    }
}

fn refused(e: Refusal) -> anyhow::Error {
    anyhow::anyhow!("kiln's store of bytes: {e}")
}

/// The SHA-256 and size of a file.
fn hash_file(path: &Path) -> std::io::Result<(String, u64)> {
    let size = std::fs::metadata(path)?.len();
    Ok((crate::sync::blobs::hash_file(path)?, size))
}

/// Records that `digest` is kept, as of now; whether it was recorded before.
async fn record(hub: &Hub, digest: &str, size: u64) -> anyhow::Result<bool> {
    record_on(&hub.store, digest, size, crate::util::now_unix()).await
}

async fn record_on(store: &crate::store::Store, digest: &str, size: u64, now: i64) -> anyhow::Result<bool> {
    let d = digest.to_owned();
    store
        .call(move |c| {
            let tx = crate::store::tx(c)?;
            let was: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM cas_index WHERE digest = ?1)", [&d], |r| r.get(0))?;
            tx.execute(
                "INSERT INTO cas_index (digest, size, created_at, last_used_at) VALUES (?1, ?2, ?3, ?3)
                 ON CONFLICT (digest) DO UPDATE SET last_used_at = excluded.last_used_at",
                params![d, i64::try_from(size).unwrap_or(i64::MAX), now],
            )?;
            tx.commit()?;
            Ok(was)
        })
        .await
}

/// Puts a file's content into the store and records it; the file is left as it is. Content kept
/// already is found and touched, not sent again.
pub async fn put_file(hub: &Hub, path: &Path) -> anyhow::Result<Object> {
    let p = path.to_path_buf();
    let (digest, size) = crate::rt::blocking(move || hash_file(&p)).await??;
    let object = Object { digest: digest.clone(), size };
    let blobs = Arc::clone(&hub.blobs.blobs);
    let uploading = {
        let _held = stripe(&digest).turn().await;
        if record(hub, &digest, size).await? {
            match blobs.head(&key(&digest)).await {
                Ok(m) if m.size == size => return Ok(object),
                Ok(_) | Err(Refusal::NotFound(_)) => {}
                Err(e) => return Err(refused(e)),
            }
        }
        Uploading::start(&digest)
    };
    let kept = crate::blobs::io::put_file(blobs.as_ref(), &key(&digest), path, Some(&digest)).await;
    {
        let _held = stripe(&digest).turn().await;
        kept.map_err(refused)?;
        record(hub, &digest, size).await?;
        drop(uploading);
    }
    tracing::debug!(target: "kiln.blobs", event = "put", object = %digest, size, "kept");
    Ok(object)
}

/// An object, and a touch of its last use.
pub async fn object(hub: &Hub, digest: &str) -> anyhow::Result<Option<Object>> {
    object_on(&hub.store, digest, crate::util::now_unix()).await
}

/// An object from `store`, touching `last_used_at` to `now`.
pub(crate) async fn object_on(store: &crate::store::Store, digest: &str, now: i64) -> anyhow::Result<Option<Object>> {
    let d = digest.to_owned();
    store
        .call(move |c| {
            let Some(size) = c.query_row("SELECT size FROM cas_index WHERE digest = ?1", [&d], |r| r.get::<_, i64>(0)).optional()? else { return Ok(None) };
            c.execute("UPDATE cas_index SET last_used_at = ?2 WHERE digest = ?1", params![d, now])?;
            Ok(Some(Object { digest: d, size: u64::try_from(size).unwrap_or(0) }))
        })
        .await
}

enum StreamOut {
    Queue(crate::memory::queue::Sender<Bytes>),
    Channel(async_channel::Sender<Bytes>),
}

impl StreamOut {
    async fn send(&self, b: Bytes) -> bool {
        match self {
            Self::Queue(tx) => tx.send(b).await.is_ok(),
            Self::Channel(tx) => tx.send(b).await.is_ok(),
        }
    }
}

async fn stream_object_into(blobs: Arc<dyn Blobs>, digest: String, size: u64, start: u64, end: u64, out: StreamOut) {
    match blobs.get(&manifest_key(&digest), None).await {
        Ok((_, raw)) => {
            let manifest: ManifestV2 = match serde_json::from_slice(&raw) {
                Ok(m) => m,
                Err(e) => {
                    tracing::warn!(target: "kiln.blobs", object = %digest, error = %e, "corrupt cas-manifest JSON");
                    return;
                }
            };
            if manifest.format != MANIFEST_FORMAT_V2 || manifest.size != size || manifest_digest(&manifest.chunks) != digest {
                tracing::warn!(target: "kiln.blobs", object = %digest, "cas-manifest integrity check failed");
                return;
            }
            let mut at = 0u64;
            for (chunk_digest, chunk_size) in &manifest.chunks {
                let lo = at;
                let hi = at.saturating_add(*chunk_size);
                at = hi;
                if hi <= start {
                    continue;
                }
                if lo >= end {
                    break;
                }
                let data = match blobs.get(&chunk_key(chunk_digest), None).await {
                    Ok((_, bytes)) => bytes,
                    Err(e) => {
                        tracing::warn!(target: "kiln.blobs", object = %digest, chunk = %chunk_digest, error = %e, "manifest chunk missing or unreadable");
                        return;
                    }
                };
                if u64::try_from(data.len()).ok() != Some(*chunk_size) || crate::util::sha256_hex(&data) != *chunk_digest {
                    tracing::warn!(target: "kiln.blobs", object = %digest, chunk = %chunk_digest, "manifest chunk digest or size mismatch");
                    return;
                }
                let Ok(from) = usize::try_from(start.saturating_sub(lo)) else { return };
                let Ok(to) = usize::try_from(end.min(hi).saturating_sub(lo)) else { return };
                let Some(slice) = data.get(from..to) else { return };
                if !slice.is_empty() && !out.send(Bytes::copy_from_slice(slice)).await {
                    return;
                }
            }
        }
        Err(Refusal::NotFound(_)) => {
            let rx = crate::blobs::io::read_stream(blobs, key(&digest), Some(digest), start, end.saturating_sub(1));
            while let Ok(piece) = rx.recv().await {
                if !out.send(piece).await {
                    break;
                }
            }
        }
        Err(e) => {
            tracing::warn!(target: "kiln.blobs", object = %digest, error = %e, "cas read lookup failed");
        }
    }
}

/// Streams bytes `[start, end)` of an object (raw `cas/<digest>` or chunked `cas-manifest/<digest>`).
/// A piece that can't be read or fails verification ends the stream early (the reader sees fewer
/// bytes than promised), with a warning. Lock-free (`crate::memory::queue`).
pub fn read(hub: &Hub, obj: &Object, start: u64, end: u64) -> crate::memory::queue::Receiver<Bytes> {
    read_on(Arc::clone(&hub.blobs.blobs), obj, start, end)
}

/// Manifest-aware [`read`] directly against a [`Blobs`] backend.
pub fn read_on(blobs: Arc<dyn Blobs>, obj: &Object, start: u64, end: u64) -> crate::memory::queue::Receiver<Bytes> {
    let end = end.min(obj.size);
    if start >= end {
        return crate::memory::queue::places(&crate::memory::owners::CHANNELS, 1).1;
    }
    let (tx, rx) = crate::memory::queue::places(&crate::memory::owners::CHANNELS, 4);
    crate::rt::spawn(stream_object_into(blobs, obj.digest.clone(), obj.size, start, end, StreamOut::Queue(tx)));
    rx
}

/// [`read`] on an async-channel, for CD's providers (`crate::cd::artifacts::Files::open`), whose uploads take
/// one ([`crate::blobs::io::read_channel`]). Manifest-aware across all [`Blobs`] backends.
pub fn read_channel(hub: &Hub, obj: &Object, start: u64, end: u64) -> async_channel::Receiver<Bytes> {
    read_channel_on(Arc::clone(&hub.blobs.blobs), obj, start, end)
}

/// Manifest-aware [`read_channel`] directly against a [`Blobs`] backend.
pub fn read_channel_on(blobs: Arc<dyn Blobs>, obj: &Object, start: u64, end: u64) -> async_channel::Receiver<Bytes> {
    let end = end.min(obj.size);
    if start >= end {
        let (_, rx) = async_channel::bounded(1);
        return rx;
    }
    let (tx, rx) = async_channel::bounded::<Bytes>(4);
    crate::rt::spawn(stream_object_into(blobs, obj.digest.clone(), obj.size, start, end, StreamOut::Channel(tx)));
    rx
}

// ---------------------------------------------------------------------------------------- chunks

/// The local store, when it's the one: used for legacy v1 whole-archive chunked commits and local
/// chunk verification. Multi-backend `manifest-v2` chunked caches work across Local, S3 and Mantle.
pub fn chunked(hub: &Hub) -> Option<&Arc<crate::blobs::local::LocalBlobs>> {
    hub.blobs.local.as_ref()
}

pub(crate) fn is_digest(d: &str) -> bool {
    d.len() == 64 && d.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Loads and verifies a `manifest-v2` manifest stored at `cas-manifest/<digest>`.
pub async fn manifest_on(blobs: &dyn Blobs, digest: &str) -> anyhow::Result<Option<ManifestV2>> {
    if !is_digest(digest) {
        return Ok(None);
    }
    match blobs.get(&manifest_key(digest), None).await {
        Ok((_, bytes)) => {
            let m: ManifestV2 = serde_json::from_slice(&bytes)?;
            let sum = m.chunks.iter().try_fold(0u64, |acc, (_, n)| acc.checked_add(*n));
            anyhow::ensure!(
                m.format == MANIFEST_FORMAT_V2 && sum == Some(m.size) && manifest_digest(&m.chunks) == digest,
                "cas-manifest/{digest} failed integrity verification"
            );
            Ok(Some(m))
        }
        Err(Refusal::NotFound(_)) => Ok(None),
        Err(e) => Err(refused(e)),
    }
}

/// Loads and verifies a `manifest-v2` manifest from `hub.blobs`.
pub async fn manifest(hub: &Hub, digest: &str) -> anyhow::Result<Option<ManifestV2>> {
    manifest_on(hub.blobs.blobs.as_ref(), digest).await
}

/// Whether `digest` is stored as a `manifest-v2` chunked manifest (`cas-manifest/<digest>`).
pub async fn is_manifest_on(blobs: &dyn Blobs, digest: &str) -> anyhow::Result<bool> {
    if !is_digest(digest) {
        return Ok(false);
    }
    match blobs.head(&manifest_key(digest)).await {
        Ok(_) => Ok(true),
        Err(Refusal::NotFound(_)) => Ok(false),
        Err(e) => Err(refused(e)),
    }
}

/// Whether `digest` is stored as a `manifest-v2` chunked manifest on `hub`.
pub async fn is_manifest(hub: &Hub, digest: &str) -> anyhow::Result<bool> {
    is_manifest_on(hub.blobs.blobs.as_ref(), digest).await
}

/// An object's chunks (each one's digest and size, in order): checks `cas-manifest/<digest>` across
/// all backends first, then falls back to `cas_objects` for legacy v1 local objects.
pub async fn chunks_of(hub: &Hub, digest: &str) -> anyhow::Result<Option<crate::blobs::chunks::Chunks>> {
    chunks_of_on(&hub.store, hub.blobs.blobs.as_ref(), digest).await
}

/// Multi-backend [`chunks_of`] over `store` and `blobs`.
pub(crate) async fn chunks_of_on(store: &crate::store::Store, blobs: &dyn Blobs, digest: &str) -> anyhow::Result<Option<crate::blobs::chunks::Chunks>> {
    if let Some(m) = manifest_on(blobs, digest).await? {
        return Ok(Some(m.chunks));
    }
    let d = digest.to_owned();
    store
        .call(move |c| {
            let row: Option<String> = c.query_row("SELECT chunks FROM cas_objects WHERE digest = ?1", [&d], |r| r.get(0)).optional()?;
            Ok(match row {
                Some(list) => Some(serde_json::from_str(&list)?),
                None => None,
            })
        })
        .await
}

/// Where the local store keeps chunk `digest`, when it does.
pub fn chunk_file(hub: &Hub, digest: &str) -> Option<PathBuf> {
    chunk_file_on(chunked(hub).map(Arc::as_ref), digest)
}

pub(crate) fn chunk_file_on(local: Option<&crate::blobs::local::LocalBlobs>, digest: &str) -> Option<PathBuf> {
    let local = local?;
    is_digest(digest).then(|| crate::blobs::chunks::path(local.root(), digest)).filter(|p| p.is_file())
}

/// Keeps a chunk in the local store, its digest checked first: the bytes newly written.
pub fn put_chunk(hub: &Hub, digest: &str, data: &[u8]) -> anyhow::Result<u64> {
    let local = chunked(hub).ok_or_else(|| anyhow::anyhow!("kiln's store of bytes keeps no chunks here ([blobs] store isn't local)"))?;
    anyhow::ensure!(is_digest(digest) && hex::encode(sha2::Sha256::digest(data)) == digest, "the chunk doesn't hash to {digest}");
    Ok(crate::blobs::chunks::keep(local.root(), digest, data)?)
}

/// Keeps a verified FastCDC chunk at `cas-chunks/<digest>` across ANY `Blobs` backend (Local, S3,
/// Mantle, `SimBlobs`), and also mirrors into `local`'s chunk directory when running on `LocalBlobs`
/// so legacy v1 rolling-upgrade commits remain compatible. Returns newly written bytes.
pub async fn put_chunk_on(blobs: &dyn Blobs, local: Option<&Arc<crate::blobs::local::LocalBlobs>>, digest: &str, data: Vec<u8>) -> anyhow::Result<u64> {
    anyhow::ensure!(is_digest(digest), "chunk digest must be 64 lowercase hex digits");
    anyhow::ensure!(!data.is_empty() && data.len() <= kiln_ci::store::cdc::MAX, "chunk size {} out of bounds (1..={})", data.len(), kiln_ci::store::cdc::MAX);
    let got = crate::util::sha256_hex(&data);
    anyhow::ensure!(got == digest, "the chunk hashes to {got}, not {digest}");
    let len = u64::try_from(data.len()).unwrap_or(u64::MAX);
    let _uploading = Uploading::start(digest);
    let existed = match blobs.head(&chunk_key(digest)).await {
        Ok(m) if m.size == len => true,
        Ok(_) | Err(Refusal::NotFound(_)) => false,
        Err(e) => return Err(refused(e)),
    };
    if !existed {
        blobs
            .put(&chunk_key(digest), data.clone(), Put { cond: Cond::Always, sha256: Some(digest.to_owned()) })
            .await
            .map_err(refused)?;
    }
    if let Some(local) = local {
        let root = local.root().to_path_buf();
        let d = digest.to_owned();
        let bytes = data;
        crate::rt::blocking(move || crate::blobs::chunks::keep(&root, &d, &bytes)).await??;
    }
    Ok(if existed { 0 } else { len })
}

/// Multi-backend chunk put on `hub`.
pub async fn put_chunk_blob(hub: &Hub, digest: &str, data: Vec<u8>) -> anyhow::Result<u64> {
    put_chunk_on(hub.blobs.blobs.as_ref(), chunked(hub), digest, data).await
}

/// Whether chunk `digest` exists in `blobs` (or in `local` legacy chunk storage).
pub async fn has_chunk_on(blobs: &dyn Blobs, local: Option<&Arc<crate::blobs::local::LocalBlobs>>, digest: &str) -> anyhow::Result<bool> {
    if !is_digest(digest) {
        return Ok(false);
    }
    match blobs.head(&chunk_key(digest)).await {
        Ok(_) => Ok(true),
        Err(Refusal::NotFound(_)) => Ok(chunk_file_on(local.map(Arc::as_ref), digest).is_some()),
        Err(e) => Err(refused(e)),
    }
}

/// Multi-backend chunk existence check on `hub`.
pub async fn has_chunk_blob(hub: &Hub, digest: &str) -> anyhow::Result<bool> {
    has_chunk_on(hub.blobs.blobs.as_ref(), chunked(hub), digest).await
}

/// Reads and SHA-256-verifies chunk `digest` across any `Blobs` backend (with legacy local fallback).
pub async fn get_chunk_on(blobs: &dyn Blobs, local: Option<&Arc<crate::blobs::local::LocalBlobs>>, digest: &str) -> anyhow::Result<Option<Vec<u8>>> {
    if !is_digest(digest) {
        return Ok(None);
    }
    match blobs.get(&chunk_key(digest), None).await {
        Ok((_, data)) => {
            anyhow::ensure!(crate::util::sha256_hex(&data) == digest, "chunk {digest} failed SHA-256 verification on read");
            return Ok(Some(data));
        }
        Err(Refusal::NotFound(_)) => {}
        Err(e) => return Err(refused(e)),
    }
    if let Some(path) = chunk_file_on(local.map(Arc::as_ref), digest) {
        let data = crate::rt::blocking(move || std::fs::read(path)).await??;
        anyhow::ensure!(crate::util::sha256_hex(&data) == digest, "local chunk {digest} failed SHA-256 verification on read");
        return Ok(Some(data));
    }
    Ok(None)
}

/// Multi-backend chunk read on `hub`.
pub async fn get_chunk_blob(hub: &Hub, digest: &str) -> anyhow::Result<Option<Vec<u8>>> {
    get_chunk_on(hub.blobs.blobs.as_ref(), chunked(hub), digest).await
}

/// Stores a server-derived `manifest-v2` manifest under `cas-manifest/<manifest_digest>` (isolated
/// from raw-stream `cas/<sha256>`) and records it in `cas_index`.
pub async fn put_manifest_on(store: &crate::store::Store, blobs: &dyn Blobs, chunks: crate::blobs::chunks::Chunks, now_s: i64) -> anyhow::Result<Object> {
    let size = chunks.iter().try_fold(0u64, |acc, (_, n)| acc.checked_add(*n)).ok_or_else(|| anyhow::anyhow!("manifest size overflow"))?;
    let digest = manifest_digest(&chunks);
    let manifest = ManifestV2 { format: MANIFEST_FORMAT_V2.to_owned(), size, chunks };
    let payload = serde_json::to_vec(&manifest)?;
    let _held = stripe(&digest).turn().await;
    let _uploading = Uploading::start(&digest);
    blobs.put(&manifest_key(&digest), payload, Put::default()).await.map_err(refused)?;
    record_on(store, &digest, size, now_s).await?;
    tracing::debug!(target: "kiln.blobs", event = "put", manifest = %digest, size, "kept manifest-v2");
    Ok(Object { digest, size })
}

/// Multi-backend manifest put on `hub`.
pub async fn put_manifest(hub: &Hub, chunks: crate::blobs::chunks::Chunks) -> anyhow::Result<Object> {
    put_manifest_on(&hub.store, hub.blobs.blobs.as_ref(), chunks, crate::util::now_unix()).await
}

/// An object made of chunks the local store keeps already (each there, the whole hashing to
/// `digest`: the caller checked), kept at its key and recorded.
pub async fn put_chunked(hub: &Hub, digest: &str, chunks: crate::blobs::chunks::Chunks) -> anyhow::Result<Object> {
    let local = Arc::clone(chunked(hub).ok_or_else(|| anyhow::anyhow!("kiln's store of bytes keeps no chunks here ([blobs] store isn't local)"))?);
    let size = chunks.iter().map(|(_, n)| *n).sum::<u64>();
    let _held = stripe(digest).turn().await;
    local.put_chunks(&key(digest), digest, chunks).await.map_err(refused)?;
    record(hub, digest, size).await?;
    tracing::debug!(target: "kiln.blobs", event = "put", object = %digest, size, "kept from chunks");
    Ok(Object { digest: digest.to_owned(), size })
}

/// What a verification found (`kiln store verify`, W08-R01).
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Verified {
    pub chunks: usize,
    pub bytes: u64,
    /// Chunks whose contents aren't their digest: each moved to `<store>/corrupt/`, so the next
    /// write of it stores it again and a read of it fails rather than returning wrong bytes.
    pub corrupt: Vec<String>,
}

/// Re-hashes every chunk the local store keeps on this machine's disk against its name (W08-R01).
/// An S3 store's objects are checked by the store itself (each put's SHA-256).
pub async fn verify(hub: &Hub) -> anyhow::Result<Verified> {
    let Some(local) = chunked(hub) else { anyhow::bail!("kiln's store of bytes is S3 ([blobs] store), which checks each object's SHA-256 as it's put: no chunks to re-hash here") };
    let root = local.root().to_path_buf();
    crate::rt::blocking(move || verify_blocking(&root)).await?
}

fn verify_blocking(root: &Path) -> anyhow::Result<Verified> {
    use std::io::Read as _;
    let mut out = Verified::default();
    let mut buf = vec![0u8; 1 << 20];
    let Ok(level1) = std::fs::read_dir(root.join("chunks")) else { return Ok(out) };
    for a in level1.flatten() {
        let Ok(level2) = std::fs::read_dir(a.path()) else { continue };
        for b in level2.flatten() {
            let Ok(files) = std::fs::read_dir(b.path()) else { continue };
            for f in files.flatten() {
                let digest = f.file_name().to_string_lossy().to_string();
                if !is_digest(&digest) {
                    continue;
                }
                let Ok(mut file) = std::fs::File::open(f.path()) else { continue };
                let mut h = sha2::Sha256::new();
                let mut size = 0u64;
                loop {
                    let n = file.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    size += n as u64;
                    h.update(buf.get(..n).unwrap_or_default());
                }
                out.chunks += 1;
                out.bytes += size;
                if hex::encode(h.finalize()) != digest {
                    let aside = root.join("corrupt");
                    std::fs::create_dir_all(&aside)?;
                    std::fs::rename(f.path(), aside.join(&digest))?;
                    out.corrupt.push(digest);
                }
            }
        }
    }
    Ok(out)
}

/// What a collection let go.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Collected {
    pub objects: usize,
    pub bytes: u64,
}

/// What refers to an object: a cache entry, an artifact, a release asset, a test report, a registry
/// blob or a proxied one, or the work ledger (a step's kept files, `work.object` keyed
/// `<scope><digest>`: W24-R07).
const UNREFERENCED: &str = "digest NOT IN (SELECT object FROM ci_caches WHERE object IS NOT NULL)
   AND digest NOT IN (SELECT object FROM ci_artifacts WHERE object IS NOT NULL)
   AND digest NOT IN (SELECT object FROM ci_release_assets)
   AND digest NOT IN (SELECT object FROM test_reports)
   AND 'sha256:' || digest NOT IN (SELECT digest FROM registry_blobs)
   AND digest NOT IN (SELECT digest FROM proxy_cache)
   AND digest NOT IN (SELECT substr(key, -64) FROM work_records WHERE family = 'work.object')";

/// Lets go of objects nothing refers to, unused for an hour (an upload in progress may be about to
/// refer to one): each one's record, then its bytes (`cas/<digest>` and `cas-manifest/<digest>`),
/// followed by sweeping unreferenced `cas-manifest/` and orphaned `cas-chunks/` past [`GRACE`] and
/// pruning their `ci_cache_chunks`/`cas_chunks` rows.
pub async fn collect(hub: &Hub) -> anyhow::Result<Collected> {
    collect_on(&hub.store, hub.blobs.blobs.as_ref(), crate::util::now_unix(), crate::util::now_ms(), GRACE).await
}

/// Lists all objects under `prefix` via paginated `Blobs::list`.
async fn list_all(blobs: &dyn Blobs, prefix: &str) -> anyhow::Result<Vec<kiln_seams::blobs::Listed>> {
    let mut out = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page = blobs.list(prefix, after.as_deref(), LIST_MAX).await.map_err(refused)?;
        let last = page.objects.last().map(|o| o.key.clone());
        let truncated = page.truncated;
        out.extend(page.objects);
        if !truncated || last.is_none() {
            break;
        }
        after = last;
    }
    Ok(out)
}

/// Deterministic, multi-backend GC over `store` and `blobs` at `(now_s, now_ms)` with `grace`.
pub async fn collect_on(store: &crate::store::Store, blobs: &dyn Blobs, now_s: i64, now_ms: i64, grace: Duration) -> anyhow::Result<Collected> {
    let cutoff = now_s.saturating_sub(i64::try_from(grace.as_secs()).unwrap_or(3600));
    let cutoff_ms = now_ms.saturating_sub(i64::try_from(grace.as_millis()).unwrap_or(3_600_000));
    let candidates: Vec<String> = store
        .call(move |c| {
            let mut q = c.prepare(&format!("SELECT digest FROM cas_index WHERE last_used_at < ?1 AND {UNREFERENCED} LIMIT +?2"))?;
            let rows = q.query_map(params![cutoff, i64::try_from(COLLECT_MAX).unwrap_or(i64::MAX)], |r| r.get::<_, String>(0))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
        .await?;
    let mut out = Collected::default();
    for digest in candidates {
        let _held = stripe(&digest).turn().await;
        let uploading = GUARD.uploading.lock().contains(&digest);
        if uploading {
            continue;
        }
        let d = digest.clone();
        let gone: Option<i64> = store
            .call(move |c| {
                let tx = crate::store::tx(c)?;
                let size = tx.query_row(&format!("SELECT size FROM cas_index WHERE digest = ?1 AND last_used_at < ?2 AND {UNREFERENCED}"), params![d, cutoff], |r| r.get::<_, i64>(0)).optional()?;
                if size.is_some() {
                    tx.execute("DELETE FROM cas_index WHERE digest = ?1", [&d])?;
                }
                tx.commit()?;
                Ok(size)
            })
            .await?;
        let Some(size) = gone else { continue };
        let raw_del = blobs.delete(&key(&digest)).await;
        let man_del = blobs.delete(&manifest_key(&digest)).await;
        if let Err(e) = raw_del.and(man_del) {
            tracing::warn!(target: "kiln.blobs", event = "collect", object = %digest, error = %e, "an object nothing refers to couldn't be deleted");
            continue;
        }
        out.objects = out.objects.saturating_add(1);
        out.bytes = out.bytes.saturating_add(u64::try_from(size).unwrap_or(0));
    }

    // Sweep orphaned `cas-manifest/` objects not tracked in `cas_index` and collect all live chunk
    // digests referenced by remaining live manifests or legacy `cas_objects`.
    let (indexed, legacy_chunks): (HashSet<String>, HashSet<String>) = store
        .call(|c| {
            let mut indexed = HashSet::new();
            let mut q = c.prepare("SELECT digest FROM cas_index")?;
            for r in q.query_map([], |r| r.get::<_, String>(0))? {
                indexed.insert(r?);
            }
            let mut legacy = HashSet::new();
            let mut q = c.prepare("SELECT chunks FROM cas_objects")?;
            for r in q.query_map([], |r| r.get::<_, String>(0))? {
                if let Ok(list) = serde_json::from_str::<crate::blobs::chunks::Chunks>(&r?) {
                    legacy.extend(list.into_iter().map(|(d, _)| d));
                }
            }
            Ok((indexed, legacy))
        })
        .await?;

    let mut live_chunks = legacy_chunks;
    live_chunks.extend(snapshot_pinned_chunks());

    let manifests = list_all(blobs, "cas-manifest/").await?;
    for listed in manifests {
        let Some(digest) = listed.key.strip_prefix("cas-manifest/") else { continue };
        let uploading = GUARD.uploading.lock().contains(digest);
        let live = indexed.contains(digest) || uploading || listed.modified_ms >= cutoff_ms;
        if !live {
            let _held = stripe(digest).turn().await;
            if GUARD.uploading.lock().contains(digest) {
                continue;
            }
            match blobs.delete(&listed.key).await {
                Ok(()) => {
                    out.objects = out.objects.saturating_add(1);
                    out.bytes = out.bytes.saturating_add(listed.size);
                }
                Err(e) => {
                    tracing::warn!(target: "kiln.blobs", event = "collect", manifest = %digest, error = %e, "orphaned cas-manifest couldn't be deleted");
                }
            }
            continue;
        }
        if let Ok(Some(m)) = manifest_on(blobs, digest).await {
            live_chunks.extend(m.chunks.into_iter().map(|(d, _)| d));
        }
    }

    // Sweep orphaned `cas-chunks/` blobs (e.g., from aborted uploads or deleted manifests) past GRACE,
    // then prune their ownership/size rows from `ci_cache_chunks` and `cas_chunks`.
    let chunk_blobs = list_all(blobs, "cas-chunks/").await?;
    let mut swept_chunks: Vec<String> = Vec::new();
    for listed in chunk_blobs {
        let Some(digest) = listed.key.strip_prefix("cas-chunks/") else { continue };
        if live_chunks.contains(digest) || listed.modified_ms >= cutoff_ms {
            continue;
        }
        let uploading = GUARD.uploading.lock().contains(digest);
        if uploading {
            continue;
        }
        match blobs.delete(&listed.key).await {
            Ok(()) => {
                out.objects = out.objects.saturating_add(1);
                out.bytes = out.bytes.saturating_add(listed.size);
                swept_chunks.push(digest.to_owned());
            }
            Err(e) => {
                tracing::warn!(target: "kiln.blobs", event = "collect", chunk = %digest, error = %e, "orphaned cas-chunk couldn't be deleted");
            }
        }
    }
    if !swept_chunks.is_empty() {
        store
            .call(move |c| {
                let tx = crate::store::tx(c)?;
                for d in &swept_chunks {
                    tx.execute("DELETE FROM ci_cache_chunks WHERE digest = ?1", [d])?;
                    tx.execute("DELETE FROM cas_chunks WHERE digest = ?1", [d])?;
                }
                tx.commit()?;
                Ok(())
            })
            .await?;
    }

    if out.objects > 0 {
        crate::metrics::blobs().collected.add(&["cas"], u64::try_from(out.objects).unwrap_or(u64::MAX));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// CP-T10.1: content goes into the store once, at `cas/<digest>`, reads back in any range, and
    /// goes only once nothing refers to it and it's been unused an hour.
    #[test]
    fn content_is_kept_once_read_in_ranges_and_collected_when_nothing_refers_to_it() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            let dir = tempfile::tempdir()?;
            let data = kiln_seams::blobs::noise(20 << 20, 11);
            let path = dir.path().join("f");
            std::fs::write(&path, &data)?;
            let a = put_file(&hub, &path).await?;
            let again = put_file(&hub, &path).await?;
            assert_eq!((a.digest.clone(), a.size), (crate::util::sha256_hex(&data), data.len() as u64));
            assert_eq!(again, a, "the same content is the same object");
            assert_eq!(hub.blobs.blobs.head(&key(&a.digest)).await?.etag, a.digest);
            let obj = object(&hub, &a.digest).await?.ok_or_else(|| anyhow::anyhow!("not found"))?;
            let rx = read(&hub, &obj, 1_000_000, 9_000_000);
            let mut got = Vec::new();
            while let Ok(b) = rx.recv().await {
                got.extend_from_slice(&b);
            }
            assert!(got.as_slice() == data.get(1_000_000..9_000_000).unwrap_or_default(), "{} bytes", got.len());
            assert_eq!(collect(&hub).await?.objects, 0, "used this hour, it stays");
            let d = a.digest.clone();
            hub.store.call(move |c| Ok(c.execute("UPDATE cas_index SET last_used_at = 0 WHERE digest = ?1", [&d])?)).await?;
            assert_eq!(collect(&hub).await?, Collected { objects: 1, bytes: data.len() as u64 });
            assert!(matches!(hub.blobs.blobs.head(&key(&a.digest)).await, Err(Refusal::NotFound(_))));
            assert_eq!(object(&hub, &a.digest).await?, None);
            Ok(())
        })
    }

    /// CP-T10.1: what the content-addressed store held before (its objects in `cas_objects`, its
    /// chunks on disk) is the local store's at `cas/<digest>`, read as it was.
    #[test]
    fn objects_from_before_are_read_where_they_lie() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            let data = kiln_seams::blobs::noise(3 << 20, 12);
            let digest = crate::util::sha256_hex(&data);
            // As the store kept it before: chunks on disk, an object row, nothing else.
            let (chunks, _) = crate::blobs::chunks::keep_all(&root(&hub), &data)?;
            let (d, list) = (digest.clone(), serde_json::to_string(&chunks)?);
            hub.store
                .call(move |c| {
                    c.execute("INSERT INTO cas_objects (digest, size, chunks, created_at, last_used_at) VALUES (?1, ?2, ?3, 1, 1)", params![d, 3 << 20, list])?;
                    // What the migration does for what was there when it ran.
                    c.execute_batch(
                        "INSERT OR IGNORE INTO blob_keys (key, digest, size, modified_ms, file) SELECT 'cas/' || digest, digest, size, created_at * 1000, NULL FROM cas_objects;
                         INSERT OR IGNORE INTO cas_index (digest, size, created_at, last_used_at) SELECT digest, size, created_at, last_used_at FROM cas_objects;",
                    )?;
                    Ok(())
                })
                .await?;
            let obj = object(&hub, &digest).await?.ok_or_else(|| anyhow::anyhow!("not found"))?;
            let rx = read(&hub, &obj, 0, obj.size);
            let mut got = Vec::new();
            while let Ok(b) = rx.recv().await {
                got.extend_from_slice(&b);
            }
            assert!(got == data, "{} bytes", got.len());
            Ok(())
        })
    }

    /// AD-2: manifest-v2 objects stream cleanly (full and cross-chunk byte ranges) over `SimBlobs`
    /// without touching `LocalBlobs`, and stop cleanly if any chunk is missing or tampered.
    #[test]
    fn ad2_manifest_v2_streams_full_and_ranges_over_sim_blobs() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let clock = Arc::new(kiln_seams::clock::SimClock::at_unix_ms(10_000));
            let clock_dyn: Arc<dyn kiln_seams::Clock> = Arc::clone(&clock) as Arc<dyn kiln_seams::Clock>;
            let blobs: Arc<dyn Blobs> = Arc::new(kiln_seams::blobs::SimBlobs::new(clock_dyn, kiln_seams::blobs::SimLimits::default()));
            let store = crate::store::Store::in_memory()?;

            let c1 = b"chunk-one-alpha-beta-gamma-0123456789".to_vec();
            let c2 = b"chunk-two-delta-epsilon-zeta-9876543210".to_vec();
            let c3 = b"chunk-three-omega".to_vec();
            let full: Vec<u8> = [c1.as_slice(), c2.as_slice(), c3.as_slice()].concat();

            let mut list = Vec::new();
            for c in [&c1, &c2, &c3] {
                let d = crate::util::sha256_hex(c);
                let n = put_chunk_on(blobs.as_ref(), None, &d, c.clone()).await?;
                assert_eq!(n, c.len() as u64);
                list.push((d, c.len() as u64));
            }
            let obj = put_manifest_on(&store, blobs.as_ref(), list.clone(), 10).await?;
            assert_eq!(obj.size, full.len() as u64);
            assert_eq!(obj.digest, manifest_digest(&list));
            assert!(is_manifest_on(blobs.as_ref(), &obj.digest).await?);
            assert!(matches!(blobs.head(&key(&obj.digest)).await, Err(Refusal::NotFound(_))), "manifest-v2 isolated from raw cas/<sha256>");

            // Full stream
            let rx = read_on(Arc::clone(&blobs), &obj, 0, obj.size);
            let mut got = Vec::new();
            while let Ok(b) = rx.recv().await {
                got.extend_from_slice(&b);
            }
            assert_eq!(got, full);

            // Range spanning all 3 chunks
            let start = (c1.len() - 5) as u64;
            let end = (c1.len() + c2.len() + 6) as u64;
            let rx = read_on(Arc::clone(&blobs), &obj, start, end);
            let mut ranged = Vec::new();
            while let Ok(b) = rx.recv().await {
                ranged.extend_from_slice(&b);
            }
            assert_eq!(Some(ranged.as_slice()), full.get(start as usize..end as usize));

            // Async-channel stream
            let ch = read_channel_on(Arc::clone(&blobs), &obj, start, end);
            let mut ch_got = Vec::new();
            while let Ok(b) = ch.recv().await {
                ch_got.extend_from_slice(&b);
            }
            assert_eq!(ch_got, ranged);

            Ok(())
        })
    }

    /// AD-2: `cas::collect_on` GCs unreferenced `cas-manifest/` entries, sweeps orphaned
    /// `cas-chunks/` from aborted uploads respecting `GRACE`, preserves active-leg pinned chunks,
    /// and prunes `ci_cache_chunks` & `cas_chunks`.
    #[test]
    fn ad2_collect_gcs_unreferenced_manifests_and_aborted_chunks_on_sim_blobs() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let clock = Arc::new(kiln_seams::clock::SimClock::at_unix_ms(10_000));
            let clock_dyn: Arc<dyn kiln_seams::Clock> = Arc::clone(&clock) as Arc<dyn kiln_seams::Clock>;
            let blobs: Arc<dyn Blobs> = Arc::new(kiln_seams::blobs::SimBlobs::new(clock_dyn, kiln_seams::blobs::SimLimits::default()));
            let store = crate::store::Store::in_memory()?;

            let live_chunk = b"live-chunk-bytes".to_vec();
            let dead_chunk = b"dead-manifest-chunk".to_vec();
            let orphan_chunk = b"aborted-upload-orphan".to_vec();
            let pinned_chunk = b"active-leg-pinned-chunk".to_vec();

            let d_live = crate::util::sha256_hex(&live_chunk);
            let d_dead = crate::util::sha256_hex(&dead_chunk);
            let d_orphan = crate::util::sha256_hex(&orphan_chunk);
            let d_pinned = crate::util::sha256_hex(&pinned_chunk);

            for (d, bytes) in [(&d_live, &live_chunk), (&d_dead, &dead_chunk), (&d_orphan, &orphan_chunk), (&d_pinned, &pinned_chunk)] {
                put_chunk_on(blobs.as_ref(), None, d, bytes.clone()).await?;
                let d_owned = d.clone();
                let sz = bytes.len() as i64;
                store
                    .call(move |c| {
                        c.execute("INSERT OR IGNORE INTO ci_cache_chunks (repo_id, digest) VALUES ('r1', ?1)", [&d_owned])?;
                        c.execute("INSERT OR REPLACE INTO cas_chunks (digest, size) VALUES (?1, ?2)", params![d_owned, sz])?;
                        Ok(())
                    })
                    .await?;
            }

            // Live manifest referenced by ci_caches; dead manifest unreferenced.
            let m_live = put_manifest_on(&store, blobs.as_ref(), vec![(d_live.clone(), live_chunk.len() as u64)], 10).await?;
            let m_dead = put_manifest_on(&store, blobs.as_ref(), vec![(d_dead.clone(), dead_chunk.len() as u64)], 10).await?;
            let live_dig = m_live.digest.clone();
            store
                .call(move |c| {
                    c.execute(
                        "INSERT INTO ci_caches (repo_id, scope, key, version, object, size, created_at, last_used_at) VALUES ('r1', 'repo', 'k1', 'v1', ?1, 16, 10, 10)",
                        [&live_dig],
                    )?;
                    Ok(())
                })
                .await?;

            // Pin `d_pinned` for an active leg so GC leaves it alone even past GRACE.
            pin_leg_chunks("test-leg-gc-pin", [d_pinned.clone()]);

            // Within GRACE (10_000 ms + 100 s): nothing swept yet.
            let early = collect_on(&store, blobs.as_ref(), 110, 110_000, GRACE).await?;
            assert_eq!(early.objects, 0, "within GRACE nothing is collected");

            // Past GRACE (10_000 ms + 7200 s): dead manifest, dead chunk, and orphan chunk swept;
            // live manifest, live chunk, and pinned chunk survive.
            let swept = collect_on(&store, blobs.as_ref(), 7210, 7_210_000, GRACE).await?;
            assert!(swept.objects >= 3, "expected dead manifest + dead chunk + orphan chunk swept: {swept:?}");
            assert!(blobs.head(&manifest_key(&m_live.digest)).await.is_ok(), "live manifest preserved");
            assert!(blobs.head(&chunk_key(&d_live)).await.is_ok(), "live chunk preserved");
            assert!(blobs.head(&chunk_key(&d_pinned)).await.is_ok(), "active-leg pinned chunk preserved");
            assert!(matches!(blobs.head(&manifest_key(&m_dead.digest)).await, Err(Refusal::NotFound(_))), "unreferenced manifest deleted");
            assert!(matches!(blobs.head(&chunk_key(&d_dead)).await, Err(Refusal::NotFound(_))), "dead manifest's chunk deleted");
            assert!(matches!(blobs.head(&chunk_key(&d_orphan)).await, Err(Refusal::NotFound(_))), "aborted upload orphan deleted");

            // Verify ci_cache_chunks and cas_chunks pruned for swept chunks, intact for live chunk.
            let (dl, dd, do_) = (d_live.clone(), d_dead.clone(), d_orphan.clone());
            let (has_live, has_dead, has_orphan): (bool, bool, bool) = store
                .call(move |c| {
                    let q = |d: &str| -> rusqlite::Result<bool> {
                        c.query_row("SELECT EXISTS(SELECT 1 FROM ci_cache_chunks WHERE digest = ?1) AND EXISTS(SELECT 1 FROM cas_chunks WHERE digest = ?1)", [d], |r| r.get(0))
                    };
                    Ok((q(&dl)?, q(&dd)?, q(&do_)?))
                })
                .await?;
            assert!(has_live, "live chunk metadata preserved");
            assert!(!has_dead, "dead chunk metadata pruned");
            assert!(!has_orphan, "orphan chunk metadata pruned");

            // Release leg pin -> next GC sweeps the previously pinned orphan chunk.
            release_leg_chunks("test-leg-gc-pin");
            let swept2 = collect_on(&store, blobs.as_ref(), 7210, 7_210_000, GRACE).await?;
            assert!(swept2.objects >= 1, "unpinned orphan chunk now collected");
            assert!(matches!(blobs.head(&chunk_key(&d_pinned)).await, Err(Refusal::NotFound(_))));
            Ok(())
        })
    }
}
