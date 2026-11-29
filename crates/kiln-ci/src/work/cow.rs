//! Transactional copy-on-write (CoW) cache state machine (AD-2, CI-W1-C), pure: replaces mutable
//! shared cache folders (`CacheVolume`, `kiln/keep@v1`) with fork-on-start, verify-on-exit-0,
//! atomic-promote-or-discard snapshots and lease-pinned hybrid chunk prefetching.
//!
//! - **Keys** ([`CowCacheKey`]): explicitly includes `(repo, lane, os, arch, toolchain_digest,
//!   cache_id)` so cross-toolchain and cross-architecture corruption is structurally impossible.
//!   All five first-class targets (`linux/amd64`, `linux/arm64`, `darwin/arm64`, `windows/amd64`,
//!   `windows/arm64`) are supported; Intel macOS (`darwin/amd64`) is explicitly rejected.
//! - **Promotion policies** ([`CowPromotionPolicy`]):
//!   - [`CowPromotionPolicy::CasLww`]: atomic whole-snapshot compare-and-swap last-writer-wins for
//!     compiler trees (`target/`, `.next/`, `build/`) so concurrent legs never interleave files.
//!   - [`CowPromotionPolicy::AppendUnion`]: deterministic commutative set union over immutable
//!     `(entry -> digest)` pairs for content-addressed package stores (`CARGO_HOME`, `uv`, `pnpm`),
//!     refusing conflicting mutations to existing keys.
//! - **Lifecycle** ([`CowTransaction`], [`CowStore`]): `Fork -> Verify -> AtomicPromote(policy)`
//!   on trusted exit 0, vs `Discard` on crash, non-zero exit, untrusted leg, or verification
//!   failure. Untrusted PR legs read trusted snapshots via throwaway clones and can never write
//!   back into trusted domains (reusing [`super::eclass::TrustDomain`] / [`super::trust::Domain`]).
//! - **Lease-pinned hybrid prefetch** ([`PrefetchPolicy`], [`ChunkLeaseTable`]): instant CoW/lazy
//!   mount + bounded sequential prefetch of hot chunks, with active-leg chunk leases pinned until
//!   transaction completion or TTL expiry so [`super::evict::evict`] never evicts chunks mid-leg.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::eclass::TrustDomain;
use super::evict::{self, Entry as EvictEntry};
use super::flight::LEASE_TTL_MS;
use super::key::{Key, VERSION};

/// The five first-class supported `(os, arch)` targets (`darwin/amd64` is explicitly unsupported).
pub const SUPPORTED_TARGETS: [(&str, &str); 5] = [("linux", "amd64"), ("linux", "arm64"), ("darwin", "arm64"), ("windows", "amd64"), ("windows", "arm64")];

/// Default threshold below which a cache is materialized eagerly (64 MiB).
///
/// Provisional default (AD-2): below 64 MiB a single bulk fetch beats per-page FUSE/lazy-mount
/// context-switch overhead; Wave 2 runners override this per profile once measured.
pub const DEFAULT_EAGER_THRESHOLD_BYTES: u64 = 64 << 20;

/// Default background sequential prefetch cap per leg (2 GiB).
///
/// Provisional default (AD-2): bounds background LAN/CAS prefetch amplification per concurrent leg
/// while covering typical incremental compiler `target/` hot sets; tunable via [`PrefetchPolicy`].
pub const DEFAULT_MAX_PREFETCH_BYTES: u64 = 2 << 30;

/// Default maximum concurrent chunk fetches during hybrid prefetch (8 streams).
///
/// Provisional default (AD-2): matches typical QUIC/HTTP2 concurrent stream pipelining without
/// saturating runner memory or host I/O; tunable via [`PrefetchPolicy`].
pub const DEFAULT_MAX_CONCURRENT_CHUNKS: usize = 8;

/// Why a CoW cache operation was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CowError {
    #[error("unsupported platform `{os}/{arch}`: supported targets are linux/amd64, linux/arm64, darwin/arm64, windows/amd64, windows/arm64 (Intel macOS darwin/amd64 is unsupported)")]
    UnsupportedPlatform { os: String, arch: String },
    #[error("CoW cache key field `{0}` must not be empty")]
    EmptyField(&'static str),
    #[error("CoW cache key field `{0}` must not have leading or trailing whitespace")]
    UntrimmedField(&'static str),
    #[error("invalid CoW transaction transition from `{from}` on `{action}`")]
    InvalidTransition { from: &'static str, action: &'static str },
    #[error("domain `{actor}` cannot read CoW cache owned by `{owner}` (W24-R21, AD-2)")]
    ReadDenied { actor: String, owner: String },
    #[error("domain `{actor}` cannot write/promote into CoW cache owned by `{target}` (W24-R21, AD-2)")]
    UntrustedWrite { actor: String, target: String },
    #[error("read-only CoW cache mount cannot promote writes back to head (AD-2)")]
    ReadOnlyMount,
    #[error("append-union conflict at `{path}`: existing digest `{existing}` differs from incoming `{incoming}`")]
    AppendConflict { path: String, existing: String, incoming: String },
    #[error("CoW snapshot verification failed: {0}")]
    VerificationFailed(String),
}

/// Normalizes `(os, arch)` and checks against [`SUPPORTED_TARGETS`], explicitly rejecting
/// `darwin/amd64` (`macos/x86_64`).
pub fn normalize_target(os: &str, arch: &str) -> Result<(String, String), CowError> {
    let os_norm = match os.trim().to_ascii_lowercase().as_str() {
        "macos" | "osx" | "darwin" => "darwin".to_owned(),
        other => other.to_owned(),
    };
    let arch_norm = match arch.trim().to_ascii_lowercase().as_str() {
        "x86_64" | "x86-64" | "x64" | "amd64" => "amd64".to_owned(),
        "aarch64" | "arm64" => "arm64".to_owned(),
        other => other.to_owned(),
    };
    if SUPPORTED_TARGETS.iter().any(|(o, a)| *o == os_norm && *a == arch_norm) {
        Ok((os_norm, arch_norm))
    } else {
        Err(CowError::UnsupportedPlatform { os: os_norm, arch: arch_norm })
    }
}

#[derive(Deserialize)]
struct RawCowCacheKey {
    repo: String,
    lane: String,
    os: String,
    arch: String,
    toolchain_digest: String,
    cache_id: String,
}

/// Canonical identity of a transactional CoW cache head (AD-2): explicitly keys toolchain digest
/// and OS/arch so cross-toolchain or cross-arch reuse/corruption is structurally impossible.
///
/// Fields are validated and normalized at construction ([`CowCacheKey::new`]) and deserialization
/// (`#[serde(try_from = "RawCowCacheKey")]`), so unnormalized targets (e.g. `macos/aarch64`) or
/// unsupported targets (`darwin/amd64`) can never be constructed or deserialized.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "RawCowCacheKey")]
pub struct CowCacheKey {
    repo: String,
    lane: String,
    os: String,
    arch: String,
    toolchain_digest: String,
    cache_id: String,
}

impl TryFrom<RawCowCacheKey> for CowCacheKey {
    type Error = CowError;
    fn try_from(r: RawCowCacheKey) -> Result<Self, Self::Error> {
        CowCacheKey::new(r.repo, r.lane, &r.os, &r.arch, r.toolchain_digest, r.cache_id)
    }
}

impl CowCacheKey {
    /// Builds and validates a [`CowCacheKey`], normalizing `(os, arch)` and rejecting unsupported
    /// targets (including Intel macOS `darwin/amd64`), empty fields, and untrimmed whitespace.
    pub fn new(
        repo: impl Into<String>,
        lane: impl Into<String>,
        os: &str,
        arch: &str,
        toolchain_digest: impl Into<String>,
        cache_id: impl Into<String>,
    ) -> Result<Self, CowError> {
        let (os, arch) = normalize_target(os, arch)?;
        let key = Self { repo: repo.into(), lane: lane.into(), os, arch, toolchain_digest: toolchain_digest.into(), cache_id: cache_id.into() };
        key.validate()?;
        Ok(key)
    }

    pub fn repo(&self) -> &str {
        &self.repo
    }

    pub fn lane(&self) -> &str {
        &self.lane
    }

    pub fn os(&self) -> &str {
        &self.os
    }

    pub fn arch(&self) -> &str {
        &self.arch
    }

    pub fn toolchain_digest(&self) -> &str {
        &self.toolchain_digest
    }

    pub fn cache_id(&self) -> &str {
        &self.cache_id
    }

    /// Validates all required fields (non-empty, trimmed) and canonical target platform support.
    pub fn validate(&self) -> Result<(), CowError> {
        for (name, val) in [("repo", &self.repo), ("lane", &self.lane), ("toolchain_digest", &self.toolchain_digest), ("cache_id", &self.cache_id)] {
            if val.trim().is_empty() {
                return Err(CowError::EmptyField(name));
            }
            if val != val.trim() {
                return Err(CowError::UntrimmedField(name));
            }
        }
        let (os, arch) = normalize_target(&self.os, &self.arch)?;
        if self.os != os || self.arch != arch {
            return Err(CowError::UnsupportedPlatform { os: self.os.clone(), arch: self.arch.clone() });
        }
        Ok(())
    }

    /// Canonical SHA-256 fingerprint over all tagged, length-prefixed fields under [`VERSION`].
    /// Normalizes `(os, arch)` and trims fields as defense-in-depth so equivalent keys always hash
    /// identically.
    pub fn digest(&self) -> Key {
        fn put(h: &mut Sha256, tag: u8, s: &str) {
            h.update([tag]);
            h.update((s.len() as u64).to_be_bytes());
            h.update(s.as_bytes());
        }
        let (os, arch) = normalize_target(&self.os, &self.arch).unwrap_or_else(|_| (self.os.trim().to_ascii_lowercase(), self.arch.trim().to_ascii_lowercase()));
        let mut h = Sha256::new();
        put(&mut h, 0, VERSION);
        put(&mut h, 0, "cow-cache");
        put(&mut h, 1, self.repo.trim());
        put(&mut h, 2, self.lane.trim());
        put(&mut h, 3, &os);
        put(&mut h, 4, &arch);
        put(&mut h, 5, self.toolchain_digest.trim());
        put(&mut h, 6, self.cache_id.trim());
        Key(h.finalize().into())
    }
}

/// How an exit-0 verified CoW snapshot is promoted to the cache head (AD-2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CowPromotionPolicy {
    /// Atomic whole-snapshot last-writer-wins head swap: default for mutable compiler trees
    /// (`target/`, `build/`) where blending files across concurrent runs would corrupt state.
    ///
    /// When a concurrent exit-0 leg commits after `base_generation` advanced, `CasLww` does not
    /// fail the promotion or merge trees: it atomically swaps the head pointer to the newer
    /// complete verified snapshot and records the replaced head in `superseded_generation` (while
    /// keeping the older snapshot's chunks pinned until its active leases finish).
    #[default]
    CasLww,
    /// Deterministic commutative append-only union merge over immutable `(path -> digest)` entries:
    /// for content-addressed package stores (`CARGO_HOME`, `uv`, `pnpm`). Conflicting digests on an
    /// existing key are refused.
    AppendUnion,
}

impl CowPromotionPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            CowPromotionPolicy::CasLww => "cas_lww",
            CowPromotionPolicy::AppendUnion => "append_union",
        }
    }
}

/// How a runner materializes chunks backing a CoW cache mount (AD-2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaterializationMode {
    /// On-demand lazy mount (best for huge toolchains/roots where legs read a small fraction).
    LazyMount,
    /// Instant CoW/lazy mount paired with bounded background sequential prefetch of hot chunks
    /// (default for dense compiler trees like `target/` and `node_modules`).
    #[default]
    HybridPrefetch,
    /// Pull every chunk before starting the leg (avoids page-fault overhead on small caches).
    Eager,
}

impl MaterializationMode {
    pub fn as_str(self) -> &'static str {
        match self {
            MaterializationMode::LazyMount => "lazy_mount",
            MaterializationMode::HybridPrefetch => "hybrid_prefetch",
            MaterializationMode::Eager => "eager",
        }
    }
}

/// One FastCDC chunk belonging to a CoW snapshot, as prefetch planning sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkInfo {
    pub digest: String,
    pub bytes: u64,
    /// Lower rank is hotter and prefetched earlier (0 = hottest).
    pub hot_rank: u32,
}

/// Lease-pinned hybrid prefetch policy for CoW cache materialization (AD-2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefetchPolicy {
    pub mode: MaterializationMode,
    /// Caches whose total bytes are at or below this threshold materialize eagerly.
    pub eager_threshold_bytes: u64,
    /// Maximum total bytes queued for background sequential prefetch per leg.
    pub max_prefetch_bytes: u64,
    /// Concurrency bound on background chunk fetches.
    pub max_concurrent_chunks: usize,
    /// Active chunk lease TTL in milliseconds (renewed while the leg runs).
    pub lease_ttl_ms: i64,
}

impl Default for PrefetchPolicy {
    fn default() -> Self {
        Self {
            mode: MaterializationMode::HybridPrefetch,
            eager_threshold_bytes: DEFAULT_EAGER_THRESHOLD_BYTES,
            max_prefetch_bytes: DEFAULT_MAX_PREFETCH_BYTES,
            max_concurrent_chunks: DEFAULT_MAX_CONCURRENT_CHUNKS,
            lease_ttl_ms: LEASE_TTL_MS,
        }
    }
}

/// Deterministic chunk materialization plan produced by [`plan_materialization`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaterializationPlan {
    pub mode: MaterializationMode,
    /// Chunk digests fetched immediately (eager) or prefetched sequentially in background (hybrid).
    pub prefetch_order: Vec<String>,
    pub prefetch_bytes: u64,
    /// Remaining chunks paged lazily on demand (still lease-pinned while the leg runs).
    pub lazy_chunks: Vec<String>,
}

/// Plans deterministic chunk materialization for a forked CoW snapshot under `policy`.
pub fn plan_materialization(policy: &PrefetchPolicy, chunks: &[ChunkInfo]) -> MaterializationPlan {
    let mut ordered: Vec<&ChunkInfo> = chunks.iter().collect();
    ordered.sort_by(|a, b| a.hot_rank.cmp(&b.hot_rank).then_with(|| a.digest.cmp(&b.digest)));
    let total_bytes: u64 = ordered.iter().fold(0u64, |acc, c| acc.saturating_add(c.bytes));

    if policy.mode == MaterializationMode::Eager || (policy.mode == MaterializationMode::HybridPrefetch && total_bytes <= policy.eager_threshold_bytes) {
        return MaterializationPlan {
            mode: MaterializationMode::Eager,
            prefetch_order: ordered.iter().map(|c| c.digest.clone()).collect(),
            prefetch_bytes: total_bytes,
            lazy_chunks: Vec::new(),
        };
    }
    if policy.mode == MaterializationMode::LazyMount {
        return MaterializationPlan {
            mode: MaterializationMode::LazyMount,
            prefetch_order: Vec::new(),
            prefetch_bytes: 0,
            lazy_chunks: ordered.iter().map(|c| c.digest.clone()).collect(),
        };
    }

    let mut prefetch_order = Vec::new();
    let mut lazy_chunks = Vec::new();
    let mut prefetch_bytes = 0u64;
    for c in ordered {
        if prefetch_bytes.saturating_add(c.bytes) <= policy.max_prefetch_bytes {
            prefetch_bytes = prefetch_bytes.saturating_add(c.bytes);
            prefetch_order.push(c.digest.clone());
        } else {
            lazy_chunks.push(c.digest.clone());
        }
    }
    MaterializationPlan { mode: MaterializationMode::HybridPrefetch, prefetch_order, prefetch_bytes, lazy_chunks }
}

/// Pure active-leg chunk lease table preventing mid-leg chunk eviction (AD-2).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChunkLeaseTable {
    /// `tx_id -> (last_renewed_ms, pinned_chunk_digests)`.
    active: BTreeMap<String, (i64, BTreeSet<String>)>,
}

impl ChunkLeaseTable {
    pub fn new() -> Self {
        Self::default()
    }

    /// Pins `chunks` for active transaction `tx_id` at timestamp `now_ms`.
    pub fn pin(&mut self, tx_id: &str, chunks: impl IntoIterator<Item = String>, now_ms: i64) {
        let entry = self.active.entry(tx_id.to_owned()).or_insert_with(|| (now_ms, BTreeSet::new()));
        entry.0 = now_ms;
        entry.1.extend(chunks);
    }

    /// Renews an active transaction's chunk lease at `now_ms`; returns `false` if no lease exists.
    pub fn renew(&mut self, tx_id: &str, now_ms: i64) -> bool {
        match self.active.get_mut(tx_id) {
            Some((renewed, _)) => {
                *renewed = now_ms;
                true
            }
            None => false,
        }
    }

    /// Releases all chunk pins held by `tx_id` when the transaction promotes or discards.
    pub fn release(&mut self, tx_id: &str) -> BTreeSet<String> {
        self.active.remove(tx_id).map(|(_, chunks)| chunks).unwrap_or_default()
    }

    /// Expires leases whose holders have not renewed within `ttl_ms`, returning expired tx ids.
    pub fn expire(&mut self, now_ms: i64, ttl_ms: i64) -> Vec<String> {
        let lapsed: Vec<String> = self.active.iter().filter(|(_, (renewed, _))| now_ms.saturating_sub(*renewed) > ttl_ms).map(|(id, _)| id.clone()).collect();
        for id in &lapsed {
            self.active.remove(id);
        }
        lapsed
    }

    /// Whether `chunk` is currently pinned by at least one live (non-expired) transaction.
    pub fn is_pinned(&self, chunk: &str, now_ms: i64, ttl_ms: i64) -> bool {
        self.active.values().any(|(renewed, chunks)| now_ms.saturating_sub(*renewed) <= ttl_ms && chunks.contains(chunk))
    }

    /// The full set of chunks pinned by live transactions at `now_ms`.
    pub fn pinned_chunks(&self, now_ms: i64, ttl_ms: i64) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for (renewed, chunks) in self.active.values() {
            if now_ms.saturating_sub(*renewed) <= ttl_ms {
                out.extend(chunks.iter().cloned());
            }
        }
        out
    }

    /// Runs value-density quota eviction ([`super::evict::evict`]) while guaranteeing that no
    /// chunk pinned by a live leg is ever evicted mid-run. Each domain's pinned bytes count
    /// against its quota budget, so unpinned entries are evicted first to stay within quota.
    pub fn evict_unpinned(&self, entries: &[EvictEntry], quotas: &BTreeMap<String, u64>, default_quota: u64, now_ms: i64, ttl_ms: i64) -> BTreeSet<String> {
        let pinned = self.pinned_chunks(now_ms, ttl_ms);
        let mut pinned_bytes_by_domain: BTreeMap<String, u64> = BTreeMap::new();
        let mut unpinned: Vec<EvictEntry> = Vec::with_capacity(entries.len());
        for e in entries {
            if pinned.contains(&e.id) {
                let b = pinned_bytes_by_domain.entry(e.domain.clone()).or_insert(0);
                *b = b.saturating_add(e.bytes);
            } else {
                unpinned.push(e.clone());
            }
        }
        let mut adjusted_quotas = quotas.clone();
        let all_domains: BTreeSet<&str> = entries.iter().map(|e| e.domain.as_str()).collect();
        for d in all_domains {
            let base = quotas.get(d).copied().unwrap_or(default_quota);
            let held_pinned = pinned_bytes_by_domain.get(d).copied().unwrap_or(0);
            adjusted_quotas.insert(d.to_owned(), base.saturating_sub(held_pinned));
        }
        evict::evict(&unpinned, &adjusted_quotas, default_quota)
    }
}

/// How a leg process terminated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LegExit {
    /// Exited cleanly with status code (`0` for success; non-zero discards the dirty CoW clone).
    Exited(i32),
    /// Killed mid-run (SIGKILL, runner disconnect, OOM, microVM panic): always discards.
    Crashed(String),
}

/// Integrity verification result produced before promoting a CoW clone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum VerifyOutcome {
    /// Integrity passed: `snapshot_digest` names the verified snapshot tree and `added_entries`
    /// carries immutable `(path -> digest)` items for [`CowPromotionPolicy::AppendUnion`].
    Ok {
        snapshot_digest: String,
        #[serde(default)]
        added_entries: BTreeMap<String, String>,
    },
    /// Integrity check failed (corrupt archive, invalid checksum, truncated file).
    Failed(String),
}

/// Why a CoW transaction discarded its dirty clone without touching the cache head.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum DiscardReason {
    Crash(String),
    NonZeroExit(i32),
    UntrustedLeg { actor: String, target: String },
    ReadOnlyMount,
    VerificationFailed(String),
    AppendConflict { path: String, existing: String, incoming: String },
}

/// State of a [`CowTransaction`] (`Fork -> Verify -> AtomicPromote` vs `Discard`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum TxState {
    Forked,
    Verified {
        snapshot_digest: String,
        added_entries: BTreeMap<String, String>,
    },
    Promoted {
        generation: u64,
        snapshot_digest: String,
        policy: CowPromotionPolicy,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        superseded_generation: Option<u64>,
    },
    Discarded(DiscardReason),
}

impl TxState {
    fn name(&self) -> &'static str {
        match self {
            TxState::Forked => "forked",
            TxState::Verified { .. } => "verified",
            TxState::Promoted { .. } => "promoted",
            TxState::Discarded(_) => "discarded",
        }
    }
}

/// One promoted immutable CoW snapshot head in [`CowStore`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CowSnapshot {
    pub generation: u64,
    pub digest: String,
    /// Immutable `(entry -> digest)` map kept for [`CowPromotionPolicy::AppendUnion`] stores.
    #[serde(default)]
    pub entries: BTreeMap<String, String>,
    /// FastCDC chunk digests backing this snapshot.
    #[serde(default)]
    pub chunks: BTreeSet<String>,
}

/// Canonical SHA-256 digest over a sorted `(path -> digest)` entry map: commutative & associative
/// for [`CowPromotionPolicy::AppendUnion`] merges.
pub fn entries_digest(entries: &BTreeMap<String, String>) -> String {
    let mut h = Sha256::new();
    h.update(VERSION.as_bytes());
    h.update(b"|cow-union|");
    h.update((entries.len() as u64).to_be_bytes());
    for (k, v) in entries {
        h.update((k.len() as u64).to_be_bytes());
        h.update(k.as_bytes());
        h.update((v.len() as u64).to_be_bytes());
        h.update(v.as_bytes());
    }
    let bytes: [u8; 32] = h.finalize().into();
    format!("sha256:{}", Key(bytes).hex())
}

/// One transactional CoW cache session (`Fork -> Verify -> AtomicPromote(policy)` vs `Discard`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CowTransaction {
    pub id: String,
    pub key: CowCacheKey,
    pub policy: CowPromotionPolicy,
    /// Domain owning the snapshot head this clone forked from.
    pub owner_domain: TrustDomain,
    /// Domain of the leg executing inside this clone.
    pub actor_domain: TrustDomain,
    /// Head generation observed at fork time (`0` when forked cold).
    pub base_generation: u64,
    /// Head snapshot digest observed at fork time (`None` when forked cold).
    pub base_digest: Option<String>,
    /// True when the mount itself was requested read-only (`MountKind::CowCache { readonly: true }`).
    #[serde(default)]
    pub readonly: bool,
    /// True when the leg reads via a throwaway clone (untrusted cross-domain read or read-only
    /// mount — writeback forbidden).
    pub throwaway: bool,
    pub state: TxState,
    pub leased_chunks: BTreeSet<String>,
    pub prefetch: MaterializationPlan,
}

impl CowTransaction {
    pub fn state(&self) -> &TxState {
        &self.state
    }

    pub fn is_throwaway(&self) -> bool {
        self.throwaway
    }

    /// Whether this transaction is authorized to promote back to `owner_domain`.
    pub fn may_promote(&self) -> bool {
        !self.throwaway && !self.readonly && self.actor_domain.may_write(&self.owner_domain)
    }

    /// Transitions `Forked -> Verified` on exit-0 trusted verified legs, or `Forked -> Discarded`
    /// on crash, non-zero exit, untrusted leg, read-only mount, or verification failure. Returns
    /// `Ok(true)` when ready for atomic promotion, `Ok(false)` when discarded.
    ///
    /// Callers using [`CowStore`] should prefer [`CowStore::verify`] or [`CowStore::complete`] (or
    /// follow a `false` return with [`CowStore::abort`]) so pinned chunk leases are released.
    pub fn verify(&mut self, exit: LegExit, verification: VerifyOutcome) -> Result<bool, CowError> {
        if !matches!(self.state, TxState::Forked) {
            return Err(CowError::InvalidTransition { from: self.state.name(), action: "verify" });
        }
        match exit {
            LegExit::Crashed(msg) => {
                self.state = TxState::Discarded(DiscardReason::Crash(msg));
                return Ok(false);
            }
            LegExit::Exited(code) if code != 0 => {
                self.state = TxState::Discarded(DiscardReason::NonZeroExit(code));
                return Ok(false);
            }
            LegExit::Exited(_) => {}
        }
        if !self.may_promote() {
            let reason = if !self.actor_domain.may_write(&self.owner_domain) {
                DiscardReason::UntrustedLeg { actor: self.actor_domain.label(), target: self.owner_domain.label() }
            } else {
                DiscardReason::ReadOnlyMount
            };
            self.state = TxState::Discarded(reason);
            return Ok(false);
        }
        match verification {
            VerifyOutcome::Failed(why) => {
                self.state = TxState::Discarded(DiscardReason::VerificationFailed(why));
                Ok(false)
            }
            VerifyOutcome::Ok { snapshot_digest, added_entries } => {
                if snapshot_digest.trim().is_empty() {
                    self.state = TxState::Discarded(DiscardReason::VerificationFailed("empty snapshot digest".into()));
                    return Ok(false);
                }
                self.state = TxState::Verified { snapshot_digest, added_entries };
                Ok(true)
            }
        }
    }

    /// Transitions `Forked` or `Verified` to `Discarded`.
    pub fn discard(&mut self, reason: DiscardReason) -> Result<(), CowError> {
        match self.state {
            TxState::Forked | TxState::Verified { .. } => {
                self.state = TxState::Discarded(reason);
                Ok(())
            }
            _ => Err(CowError::InvalidTransition { from: self.state.name(), action: "discard" }),
        }
    }
}

/// Pure deterministic coordinator of CoW cache heads and active chunk leases (AD-2).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CowStore {
    heads: BTreeMap<(Key, TrustDomain), CowSnapshot>,
    leases: ChunkLeaseTable,
    policy: PrefetchPolicy,
    seq: u64,
}

impl CowStore {
    pub fn new(policy: PrefetchPolicy) -> Self {
        Self { heads: BTreeMap::new(), leases: ChunkLeaseTable::new(), policy, seq: 0 }
    }

    pub fn prefetch_policy(&self) -> &PrefetchPolicy {
        &self.policy
    }

    pub fn leases(&self) -> &ChunkLeaseTable {
        &self.leases
    }

    pub fn leases_mut(&mut self) -> &mut ChunkLeaseTable {
        &mut self.leases
    }

    /// Current promoted head snapshot for `(key, domain)`, if any.
    pub fn head(&self, key: &CowCacheKey, domain: &TrustDomain) -> Option<&CowSnapshot> {
        self.heads.get(&(key.digest(), domain.clone()))
    }

    /// Forks a new [`CowTransaction`] from the current promoted head of `(key, owner_domain)` (or
    /// cold if none exists yet), enforcing trust read rules and `readonly` mount semantics,
    /// planning hybrid prefetch, and pinning all snapshot + prefetch chunk leases against mid-leg
    /// eviction.
    #[allow(clippy::too_many_arguments)]
    pub fn fork(
        &mut self,
        key: CowCacheKey,
        owner_domain: TrustDomain,
        actor_domain: TrustDomain,
        policy: CowPromotionPolicy,
        readonly: bool,
        chunks: &[ChunkInfo],
        now_ms: i64,
    ) -> Result<CowTransaction, CowError> {
        key.validate()?;
        if !actor_domain.may_read(&owner_domain) {
            return Err(CowError::ReadDenied { actor: actor_domain.label(), owner: owner_domain.label() });
        }
        let throwaway = readonly || actor_domain.requires_throwaway_clone(&owner_domain) || !actor_domain.may_write(&owner_domain);
        let key_digest = key.digest();
        let (base_generation, base_digest, base_chunks) = match self.heads.get(&(key_digest, owner_domain.clone())) {
            Some(head) => (head.generation, Some(head.digest.clone()), head.chunks.clone()),
            None => (0, None, BTreeSet::new()),
        };
        let prefetch = plan_materialization(&self.policy, chunks);
        let mut leased_chunks = base_chunks;
        leased_chunks.extend(prefetch.prefetch_order.iter().cloned());
        leased_chunks.extend(prefetch.lazy_chunks.iter().cloned());

        self.seq = self.seq.wrapping_add(1);
        if self.seq == 0 {
            self.seq = 1;
        }
        let id = format!("cow-tx-{}", self.seq);
        self.leases.pin(&id, leased_chunks.iter().cloned(), now_ms);

        Ok(CowTransaction { id, key, policy, owner_domain, actor_domain, base_generation, base_digest, readonly, throwaway, state: TxState::Forked, leased_chunks, prefetch })
    }

    /// Verifies `tx` and immediately releases its pinned chunk leases if verification discards it.
    pub fn verify(&mut self, tx: &mut CowTransaction, exit: LegExit, verification: VerifyOutcome) -> Result<bool, CowError> {
        let ready = tx.verify(exit, verification)?;
        if !ready {
            self.leases.release(&tx.id);
        }
        Ok(ready)
    }

    /// Atomically promotes a `Verified` transaction to the cache head according to `tx.policy` and
    /// releases its chunk leases. Re-validates `tx.key` and `snapshot_digest` as defense-in-depth,
    /// and refuses unverified, discarded, already-promoted, read-only, or untrusted transactions
    /// without mutating the head.
    pub fn promote(&mut self, tx: &mut CowTransaction, new_chunks: BTreeSet<String>) -> Result<&CowSnapshot, CowError> {
        if let Err(e) = tx.key.validate() {
            self.leases.release(&tx.id);
            return Err(e);
        }
        let (snapshot_digest, added_entries) = match &tx.state {
            TxState::Verified { snapshot_digest, added_entries } => (snapshot_digest.clone(), added_entries.clone()),
            other => return Err(CowError::InvalidTransition { from: other.name(), action: "promote" }),
        };
        if snapshot_digest.trim().is_empty() {
            self.leases.release(&tx.id);
            tx.state = TxState::Discarded(DiscardReason::VerificationFailed("empty snapshot digest".into()));
            return Err(CowError::VerificationFailed("empty snapshot digest".into()));
        }
        if !tx.may_promote() {
            self.leases.release(&tx.id);
            if !tx.actor_domain.may_write(&tx.owner_domain) {
                tx.state = TxState::Discarded(DiscardReason::UntrustedLeg { actor: tx.actor_domain.label(), target: tx.owner_domain.label() });
                return Err(CowError::UntrustedWrite { actor: tx.actor_domain.label(), target: tx.owner_domain.label() });
            }
            tx.state = TxState::Discarded(DiscardReason::ReadOnlyMount);
            return Err(CowError::ReadOnlyMount);
        }

        let map_key = (tx.key.digest(), tx.owner_domain.clone());
        let existing = self.heads.get(&map_key).cloned();
        let next_gen = match &existing {
            None => 1,
            Some(h) => h.generation.checked_add(1).ok_or(CowError::InvalidTransition { from: "verified", action: "generation_overflow" })?,
        };
        let superseded_generation = existing.as_ref().filter(|h| h.generation != tx.base_generation).map(|h| h.generation);

        let next_snapshot = match tx.policy {
            CowPromotionPolicy::CasLww => CowSnapshot { generation: next_gen, digest: snapshot_digest, entries: added_entries, chunks: new_chunks },
            CowPromotionPolicy::AppendUnion => {
                let mut merged = existing.as_ref().map(|h| h.entries.clone()).unwrap_or_default();
                for (path, incoming) in added_entries {
                    if let Some(prev) = merged.get(&path)
                        && prev != &incoming
                    {
                        self.leases.release(&tx.id);
                        tx.state = TxState::Discarded(DiscardReason::AppendConflict { path: path.clone(), existing: prev.clone(), incoming: incoming.clone() });
                        return Err(CowError::AppendConflict { path, existing: prev.clone(), incoming });
                    }
                    merged.insert(path, incoming);
                }
                let mut chunks = existing.map(|h| h.chunks).unwrap_or_default();
                chunks.extend(new_chunks);
                let digest = if merged.is_empty() { snapshot_digest } else { entries_digest(&merged) };
                CowSnapshot { generation: next_gen, digest, entries: merged, chunks }
            }
        };

        self.leases.release(&tx.id);
        tx.state = TxState::Promoted { generation: next_snapshot.generation, snapshot_digest: next_snapshot.digest.clone(), policy: tx.policy, superseded_generation };
        self.heads.insert(map_key.clone(), next_snapshot);
        self.heads.get(&map_key).ok_or(CowError::InvalidTransition { from: "promoted", action: "read_head" })
    }

    /// Aborts a transaction (or finishes cleanup for one already discarded via
    /// [`CowTransaction::verify`]), always releasing its pinned chunk leases. Refuses only an
    /// already `Promoted` transaction.
    pub fn abort(&mut self, tx: &mut CowTransaction, reason: DiscardReason) -> Result<(), CowError> {
        if matches!(tx.state, TxState::Promoted { .. }) {
            return Err(CowError::InvalidTransition { from: tx.state.name(), action: "abort" });
        }
        self.leases.release(&tx.id);
        if !matches!(tx.state, TxState::Discarded(_)) {
            tx.discard(reason)?;
        }
        Ok(())
    }

    /// Runs `verify` and then either `promote` (on trusted exit 0 + verified) or releases leases
    /// cleanly on discard.
    pub fn complete(&mut self, tx: &mut CowTransaction, exit: LegExit, verification: VerifyOutcome, new_chunks: BTreeSet<String>) -> Result<TxState, CowError> {
        if self.verify(tx, exit, verification)? {
            let _ = self.promote(tx, new_chunks)?;
        }
        Ok(tx.state.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(os: &str, arch: &str, toolchain: &str, cache_id: &str) -> Result<CowCacheKey, CowError> {
        CowCacheKey::new("acme/app", "ci.yaml#rust", os, arch, toolchain, cache_id)
    }

    /// AD-2 / CI-W1-C: all 5 targets normalize and key cleanly; `darwin/amd64` (Intel macOS) is
    /// explicitly rejected; toolchain/os/arch/cache_id changes always produce distinct digests.
    #[test]
    fn ad2_cow_cache_key_targets_and_darwin_amd64_rejection() -> Result<(), CowError> {
        for (os, arch) in SUPPORTED_TARGETS {
            let k = key(os, arch, "sha256:rustc-1.91", "target")?;
            assert_eq!((k.os(), k.arch()), (os, arch));
        }
        // Aliases normalize to canonical targets.
        let mac = key("macos", "aarch64", "sha256:rustc-1.91", "target")?;
        assert_eq!((mac.os(), mac.arch()), ("darwin", "arm64"));
        let lin = key("Linux", "x86_64", "sha256:rustc-1.91", "target")?;
        assert_eq!((lin.os(), lin.arch()), ("linux", "amd64"));

        // Intel macOS (`darwin/amd64` / `macos/x86_64`) is explicitly unsupported.
        for (os, arch) in [("darwin", "amd64"), ("macos", "x86_64"), ("darwin", "x64"), ("plan9", "amd64")] {
            assert!(matches!(key(os, arch, "sha256:rustc-1.91", "target"), Err(CowError::UnsupportedPlatform { .. })), "{os}/{arch}");
        }
        // Empty and untrimmed fields are refused.
        assert!(matches!(CowCacheKey::new("", "lane", "linux", "amd64", "tc", "id"), Err(CowError::EmptyField("repo"))));
        assert!(matches!(CowCacheKey::new("repo", "lane", "linux", "amd64", "", "id"), Err(CowError::EmptyField("toolchain_digest"))));
        assert!(matches!(CowCacheKey::new(" acme/app", "lane", "linux", "amd64", "tc", "id"), Err(CowError::UntrimmedField("repo"))));
        assert!(matches!(CowCacheKey::new("acme/app", "lane ", "linux", "amd64", "tc", "id"), Err(CowError::UntrimmedField("lane"))));
        assert!(matches!(CowCacheKey::new("acme/app", "lane", "linux", "amd64", "tc", " target"), Err(CowError::UntrimmedField("cache_id"))));

        // Deserializing alias `"macos"/"aarch64"` normalizes to `"darwin"/"arm64"` and matches
        // the canonical key's digest byte-for-byte.
        let deser_alias: CowCacheKey = serde_json::from_str(
            r#"{"repo":"acme/app","lane":"ci.yaml#rust","os":"macos","arch":"aarch64","toolchain_digest":"sha256:rustc-1.91","cache_id":"target"}"#,
        )
        .map_err(|_| CowError::EmptyField("serde"))?;
        let canonical_mac = key("darwin", "arm64", "sha256:rustc-1.91", "target")?;
        assert_eq!(deser_alias, canonical_mac);
        assert_eq!(deser_alias.digest(), canonical_mac.digest());

        // Deserializing unsupported `darwin/amd64` or untrimmed fields is rejected at serde boundary.
        let bad_darwin: Result<CowCacheKey, _> = serde_json::from_str(
            r#"{"repo":"acme/app","lane":"ci.yaml#rust","os":"darwin","arch":"amd64","toolchain_digest":"sha256:rustc-1.91","cache_id":"target"}"#,
        );
        assert!(bad_darwin.is_err(), "darwin/amd64 must fail deserialization");
        let bad_macos_x64: Result<CowCacheKey, _> = serde_json::from_str(
            r#"{"repo":"acme/app","lane":"ci.yaml#rust","os":"macos","arch":"x86_64","toolchain_digest":"sha256:rustc-1.91","cache_id":"target"}"#,
        );
        assert!(bad_macos_x64.is_err(), "macos/x86_64 must fail deserialization");
        let bad_tx: Result<CowTransaction, _> = serde_json::from_str(
            r#"{"id":"tx-1","key":{"repo":"acme/app","lane":"ci","os":"darwin","arch":"amd64","toolchain_digest":"tc","cache_id":"target"},"policy":"cas_lww","owner_domain":{"trusted":"main"},"actor_domain":{"trusted":"main"},"base_generation":0,"base_digest":null,"readonly":false,"throwaway":false,"state":{"state":"verified","snapshot_digest":"sha256:bad","added_entries":{}},"leased_chunks":[],"prefetch":{"mode":"eager","prefetch_order":[],"lazy_chunks":[],"prefetch_bytes":0,"total_bytes":0,"max_concurrent_chunks":1}}"#,
        );
        assert!(bad_tx.is_err(), "CowTransaction with darwin/amd64 key must fail deserialization");

        // Defense-in-depth: even an in-memory tampered tx with `darwin/amd64` or an empty
        // `snapshot_digest` is refused by `CowStore::promote` without touching store heads.
        let mut store = CowStore::new(PrefetchPolicy::default());
        let main = TrustDomain::Trusted("main".into());
        let mut tampered_platform = store.fork(canonical_mac.clone(), main.clone(), main.clone(), CowPromotionPolicy::CasLww, false, &[], 100)?;
        assert!(store.verify(&mut tampered_platform, LegExit::Exited(0), VerifyOutcome::Ok { snapshot_digest: "sha256:ok".into(), added_entries: BTreeMap::new() })?);
        tampered_platform.key.arch = "amd64".into();
        assert!(matches!(store.promote(&mut tampered_platform, BTreeSet::new()), Err(CowError::UnsupportedPlatform { .. })));
        assert!(store.head(&canonical_mac, &main).is_none());

        let mut tampered_empty_digest = store.fork(canonical_mac.clone(), main.clone(), main.clone(), CowPromotionPolicy::CasLww, false, &[], 200)?;
        tampered_empty_digest.state = TxState::Verified { snapshot_digest: "   ".into(), added_entries: BTreeMap::new() };
        assert!(matches!(store.promote(&mut tampered_empty_digest, BTreeSet::new()), Err(CowError::VerificationFailed(_))));
        assert!(matches!(tampered_empty_digest.state, TxState::Discarded(DiscardReason::VerificationFailed(_))));
        assert!(store.head(&canonical_mac, &main).is_none());

        // Cross-toolchain / cross-arch / cross-cache-id keys never collide.
        let a = key("linux", "amd64", "sha256:rustc-1.91", "target")?;
        let b = key("linux", "amd64", "sha256:rustc-1.92", "target")?;
        let c = key("linux", "arm64", "sha256:rustc-1.91", "target")?;
        let d = key("linux", "amd64", "sha256:rustc-1.91", "cargo-home")?;
        assert_ne!(a.digest(), b.digest(), "toolchain bump separates CoW keys");
        assert_ne!(a.digest(), c.digest(), "arch change separates CoW keys");
        assert_ne!(a.digest(), d.digest(), "cache_id change separates CoW keys");
        Ok(())
    }

    /// AD-2 / CI-W1-C: crash, non-zero exit, and verification failure discard dirty clones and
    /// leave the previously promoted snapshot byte-identical.
    #[test]
    fn ad2_cow_crash_nonzero_and_verify_failure_discard_cleanly() -> Result<(), CowError> {
        let mut store = CowStore::new(PrefetchPolicy::default());
        let main = TrustDomain::Trusted("main".into());
        let k = key("linux", "amd64", "sha256:rustc-1.91", "target")?;

        // Initial exit-0 trusted run promotes generation 1.
        let mut tx0 = store.fork(k.clone(), main.clone(), main.clone(), CowPromotionPolicy::CasLww, false, &[], 1_000)?;
        let st0 = store.complete(&mut tx0, LegExit::Exited(0), VerifyOutcome::Ok { snapshot_digest: "sha256:good-v1".into(), added_entries: BTreeMap::new() }, BTreeSet::from(["c1".into()]))?;
        assert!(matches!(st0, TxState::Promoted { generation: 1, .. }));
        let before = store.head(&k, &main).cloned();

        // Mid-run SIGKILL crash -> Discarded, head untouched, leases released.
        let mut tx_crash = store.fork(k.clone(), main.clone(), main.clone(), CowPromotionPolicy::CasLww, false, &[], 2_000)?;
        assert!(store.leases().is_pinned("c1", 2_000, LEASE_TTL_MS));
        let st_crash = store.complete(&mut tx_crash, LegExit::Crashed("SIGKILL".into()), VerifyOutcome::Ok { snapshot_digest: "sha256:corrupt".into(), added_entries: BTreeMap::new() }, BTreeSet::new())?;
        assert_eq!(st_crash, TxState::Discarded(DiscardReason::Crash("SIGKILL".into())));
        assert_eq!(store.head(&k, &main), before.as_ref());
        assert!(!store.leases().is_pinned("c1", 2_000, LEASE_TTL_MS), "crash releases leases");

        // Non-zero exit -> Discarded, head untouched.
        let mut tx_fail = store.fork(k.clone(), main.clone(), main.clone(), CowPromotionPolicy::CasLww, false, &[], 3_000)?;
        let st_fail = store.complete(&mut tx_fail, LegExit::Exited(101), VerifyOutcome::Ok { snapshot_digest: "sha256:broken".into(), added_entries: BTreeMap::new() }, BTreeSet::new())?;
        assert_eq!(st_fail, TxState::Discarded(DiscardReason::NonZeroExit(101)));
        assert_eq!(store.head(&k, &main), before.as_ref());

        // Exit 0 with verification failure -> Discarded, head untouched.
        let mut tx_bad = store.fork(k.clone(), main.clone(), main.clone(), CowPromotionPolicy::CasLww, false, &[], 4_000)?;
        let st_bad = store.complete(&mut tx_bad, LegExit::Exited(0), VerifyOutcome::Failed("truncated rlib".into()), BTreeSet::new())?;
        assert_eq!(st_bad, TxState::Discarded(DiscardReason::VerificationFailed("truncated rlib".into())));
        assert_eq!(store.head(&k, &main), before.as_ref());

        // Calling `tx.verify(...)` directly transitions to Discarded; calling `store.abort`
        // afterwards MUST still succeed and release pinned chunk leases (no lease leak!).
        let mut tx_direct = store.fork(k.clone(), main.clone(), main.clone(), CowPromotionPolicy::CasLww, false, &[], 4_500)?;
        assert!(store.leases().is_pinned("c1", 4_500, LEASE_TTL_MS));
        let ready = tx_direct.verify(LegExit::Exited(1), VerifyOutcome::Ok { snapshot_digest: "sha256:nope".into(), added_entries: BTreeMap::new() })?;
        assert!(!ready);
        assert_eq!(tx_direct.state, TxState::Discarded(DiscardReason::NonZeroExit(1)));
        assert!(store.leases().is_pinned("c1", 4_500, LEASE_TTL_MS), "direct tx.verify doesn't own the store");
        store.abort(&mut tx_direct, DiscardReason::NonZeroExit(1))?;
        assert!(!store.leases().is_pinned("c1", 4_500, LEASE_TTL_MS), "abort releases leases even for an already-discarded tx");
        assert_eq!(tx_direct.state, TxState::Discarded(DiscardReason::NonZeroExit(1)));

        // Illegal state transition: promoting a Forked or Discarded tx is refused; aborting a Promoted tx is refused.
        let mut tx_raw = store.fork(k.clone(), main.clone(), main.clone(), CowPromotionPolicy::CasLww, false, &[], 5_000)?;
        assert!(matches!(store.promote(&mut tx_raw, BTreeSet::new()), Err(CowError::InvalidTransition { from: "forked", action: "promote" })));
        assert!(matches!(store.promote(&mut tx_bad, BTreeSet::new()), Err(CowError::InvalidTransition { from: "discarded", action: "promote" })));
        assert!(matches!(store.abort(&mut tx0, DiscardReason::NonZeroExit(1)), Err(CowError::InvalidTransition { from: "promoted", action: "abort" })));
        store.abort(&mut tx_raw, DiscardReason::NonZeroExit(2))?;
        Ok(())
    }

    /// AD-2 / CI-W1-C: `readonly: true` CoW mounts always fork as throwaway clones and discard
    /// cleanly with [`DiscardReason::ReadOnlyMount`] (never mutating the head and always releasing
    /// leases), even for a trusted same-branch actor.
    #[test]
    fn ad2_cow_readonly_mount_is_throwaway_and_never_promotes() -> Result<(), CowError> {
        let mut store = CowStore::new(PrefetchPolicy::default());
        let main = TrustDomain::Trusted("main".into());
        let k = key("linux", "amd64", "sha256:rustc-1.91", "target")?;

        let mut seed = store.fork(k.clone(), main.clone(), main.clone(), CowPromotionPolicy::CasLww, false, &[], 1_000)?;
        store.complete(&mut seed, LegExit::Exited(0), VerifyOutcome::Ok { snapshot_digest: "sha256:head-v1".into(), added_entries: BTreeMap::new() }, BTreeSet::from(["c_head".into()]))?;
        let before = store.head(&k, &main).cloned();

        let mut ro = store.fork(k.clone(), main.clone(), main.clone(), CowPromotionPolicy::CasLww, true, &[], 2_000)?;
        assert!(ro.readonly && ro.is_throwaway() && !ro.may_promote());
        assert_eq!(ro.base_digest.as_deref(), Some("sha256:head-v1"));
        assert!(store.leases().is_pinned("c_head", 2_000, LEASE_TTL_MS));

        let st = store.complete(&mut ro, LegExit::Exited(0), VerifyOutcome::Ok { snapshot_digest: "sha256:ro-mutation".into(), added_entries: BTreeMap::new() }, BTreeSet::from(["c_new".into()]))?;
        assert_eq!(st, TxState::Discarded(DiscardReason::ReadOnlyMount));
        assert_eq!(store.head(&k, &main), before.as_ref());
        assert!(!store.leases().is_pinned("c_head", 2_000, LEASE_TTL_MS));

        // Defense-in-depth: even a tampered `Verified` read-only tx is rejected by `promote`.
        let mut ro_tampered = store.fork(k.clone(), main.clone(), main.clone(), CowPromotionPolicy::CasLww, true, &[], 3_000)?;
        ro_tampered.state = TxState::Verified { snapshot_digest: "sha256:sneaky".into(), added_entries: BTreeMap::new() };
        assert!(matches!(store.promote(&mut ro_tampered, BTreeSet::new()), Err(CowError::ReadOnlyMount)));
        assert_eq!(store.head(&k, &main), before.as_ref());
        assert!(!store.leases().is_pinned("c_head", 3_000, LEASE_TTL_MS));
        Ok(())
    }

    /// AD-2 / CI-W1-C: concurrent exit-0 legs under `CasLww` atomically swap whole snapshots
    /// without blending, while `AppendUnion` commutatively merges disjoint entries and rejects
    /// conflicting digests on existing keys.
    #[test]
    fn ad2_cow_concurrent_cas_lww_and_append_union_promote() -> Result<(), CowError> {
        let mut store = CowStore::new(PrefetchPolicy::default());
        let main = TrustDomain::Trusted("main".into());

        // 1. Concurrent CAS-LWW on compiler `target/`.
        let target_key = key("linux", "amd64", "sha256:rustc-1.91", "target")?;
        let mut a = store.fork(target_key.clone(), main.clone(), main.clone(), CowPromotionPolicy::CasLww, false, &[], 100)?;
        let mut b = store.fork(target_key.clone(), main.clone(), main.clone(), CowPromotionPolicy::CasLww, false, &[], 105)?;
        assert_eq!((a.base_generation, b.base_generation), (0, 0));

        let st_a = store.complete(&mut a, LegExit::Exited(0), VerifyOutcome::Ok { snapshot_digest: "sha256:tree-a".into(), added_entries: BTreeMap::new() }, BTreeSet::from(["ca".into()]))?;
        assert_eq!(st_a, TxState::Promoted { generation: 1, snapshot_digest: "sha256:tree-a".into(), policy: CowPromotionPolicy::CasLww, superseded_generation: None });

        let st_b = store.complete(&mut b, LegExit::Exited(0), VerifyOutcome::Ok { snapshot_digest: "sha256:tree-b".into(), added_entries: BTreeMap::new() }, BTreeSet::from(["cb".into()]))?;
        assert_eq!(st_b, TxState::Promoted { generation: 2, snapshot_digest: "sha256:tree-b".into(), policy: CowPromotionPolicy::CasLww, superseded_generation: Some(1) });
        assert_eq!(store.head(&target_key, &main).map(|h| h.digest.as_str()), Some("sha256:tree-b"));

        // 2. Concurrent AppendUnion on `CARGO_HOME`: preserves BOTH legs' new crates commutatively.
        let pkg_key = key("linux", "amd64", "sha256:rustc-1.91", "cargo-home")?;
        let mut u1 = store.fork(pkg_key.clone(), main.clone(), main.clone(), CowPromotionPolicy::AppendUnion, false, &[], 200)?;
        let mut u2 = store.fork(pkg_key.clone(), main.clone(), main.clone(), CowPromotionPolicy::AppendUnion, false, &[], 205)?;
        let entries_1 = BTreeMap::from([("serde-1.0.crate".into(), "sha256:s1".into())]);
        let entries_2 = BTreeMap::from([("sha2-0.11.crate".into(), "sha256:h1".into())]);
        store.complete(&mut u1, LegExit::Exited(0), VerifyOutcome::Ok { snapshot_digest: "sha256:u1".into(), added_entries: entries_1.clone() }, BTreeSet::from(["c_serde".into()]))?;
        store.complete(&mut u2, LegExit::Exited(0), VerifyOutcome::Ok { snapshot_digest: "sha256:u2".into(), added_entries: entries_2.clone() }, BTreeSet::from(["c_sha2".into()]))?;
        let head_ab = store.head(&pkg_key, &main).cloned().ok_or(CowError::EmptyField("head"))?;
        assert_eq!(head_ab.entries.len(), 2);
        assert_eq!(head_ab.chunks, BTreeSet::from(["c_serde".into(), "c_sha2".into()]));

        // Reverse commit order produces the exact same canonical union digest (commutative!).
        let mut store_ba = CowStore::new(PrefetchPolicy::default());
        let mut r2 = store_ba.fork(pkg_key.clone(), main.clone(), main.clone(), CowPromotionPolicy::AppendUnion, false, &[], 200)?;
        let mut r1 = store_ba.fork(pkg_key.clone(), main.clone(), main.clone(), CowPromotionPolicy::AppendUnion, false, &[], 205)?;
        store_ba.complete(&mut r2, LegExit::Exited(0), VerifyOutcome::Ok { snapshot_digest: "sha256:u2".into(), added_entries: entries_2 }, BTreeSet::from(["c_sha2".into()]))?;
        store_ba.complete(&mut r1, LegExit::Exited(0), VerifyOutcome::Ok { snapshot_digest: "sha256:u1".into(), added_entries: entries_1 }, BTreeSet::from(["c_serde".into()]))?;
        assert_eq!(store_ba.head(&pkg_key, &main).map(|h| h.digest.as_str()), Some(head_ab.digest.as_str()));

        // Conflicting digest for an existing append-only entry is refused and head stays intact.
        let mut bad = store.fork(pkg_key.clone(), main.clone(), main.clone(), CowPromotionPolicy::AppendUnion, false, &[], 300)?;
        let err = store.complete(&mut bad, LegExit::Exited(0), VerifyOutcome::Ok { snapshot_digest: "sha256:poison".into(), added_entries: BTreeMap::from([("serde-1.0.crate".into(), "sha256:evil".into())]) }, BTreeSet::new());
        assert!(matches!(err, Err(CowError::AppendConflict { ref path, .. }) if path == "serde-1.0.crate"));
        assert_eq!(store.head(&pkg_key, &main), Some(&head_ab));
        Ok(())
    }

    /// AD-2 / CI-W1-C: untrusted PR leg forks a throwaway clone from `trusted:main`, can read its
    /// snapshot, and is ALWAYS rejected/discarded on exit 0 (never writes back into trusted).
    /// Untrusted legs can NEVER fork from `Protected` release/deploy caches.
    #[test]
    fn ad2_cow_untrusted_pr_reads_throwaway_and_never_writes_back() -> Result<(), CowError> {
        let mut store = CowStore::new(PrefetchPolicy::default());
        let main = TrustDomain::Trusted("main".into());
        let pr43 = TrustDomain::Untrusted("43".into());
        let k = key("darwin", "arm64", "sha256:rustc-1.91", "target")?;

        let mut t = store.fork(k.clone(), main.clone(), main.clone(), CowPromotionPolicy::CasLww, false, &[], 1_000)?;
        store.complete(&mut t, LegExit::Exited(0), VerifyOutcome::Ok { snapshot_digest: "sha256:trusted-head".into(), added_entries: BTreeMap::new() }, BTreeSet::from(["c_main".into()]))?;
        let trusted_head = store.head(&k, &main).cloned();

        // Untrusted PR forks from `trusted:main` -> throwaway clone.
        let mut u = store.fork(k.clone(), main.clone(), pr43.clone(), CowPromotionPolicy::CasLww, false, &[], 2_000)?;
        assert!(u.is_throwaway() && !u.may_promote());
        assert_eq!(u.base_digest.as_deref(), Some("sha256:trusted-head"));
        assert!(store.leases().is_pinned("c_main", 2_000, LEASE_TTL_MS), "base chunks stay pinned while PR leg runs");

        // Even on exit 0 + verified payload, untrusted PR writeback is discarded; trusted head untouched.
        let st = store.complete(&mut u, LegExit::Exited(0), VerifyOutcome::Ok { snapshot_digest: "sha256:pr43-poison".into(), added_entries: BTreeMap::new() }, BTreeSet::from(["c_evil".into()]))?;
        assert!(matches!(st, TxState::Discarded(DiscardReason::UntrustedLeg { .. })));
        assert_eq!(store.head(&k, &main), trusted_head.as_ref());
        assert!(!store.leases().is_pinned("c_main", 2_000, LEASE_TTL_MS));

        // Reverse direction: trusted leg cannot read untrusted PR's CoW cache at all.
        assert!(matches!(store.fork(k.clone(), pr43.clone(), main, CowPromotionPolicy::CasLww, false, &[], 3_000), Err(CowError::ReadDenied { .. })));
        // Protected release/deploy caches are strictly off-limits to untrusted PR legs.
        assert!(matches!(store.fork(k, TrustDomain::Protected, pr43, CowPromotionPolicy::CasLww, false, &[], 3_500), Err(CowError::ReadDenied { .. })));
        Ok(())
    }

    /// AD-2 / CI-W1-C: lease-pinned hybrid prefetch plans hot sequential chunks within budget and
    /// prevents `work::evict::evict` from evicting active-leg chunks mid-run until lease release
    /// or TTL expiry.
    #[test]
    fn ad2_cow_lease_pinned_hybrid_prefetch_prevents_mid_leg_eviction() -> Result<(), CowError> {
        let policy = PrefetchPolicy { mode: MaterializationMode::HybridPrefetch, eager_threshold_bytes: 50, max_prefetch_bytes: 120, max_concurrent_chunks: 4, lease_ttl_ms: 10_000 };
        let chunks = vec![
            ChunkInfo { digest: "chunk_cold".into(), bytes: 80, hot_rank: 2 },
            ChunkInfo { digest: "chunk_hot1".into(), bytes: 60, hot_rank: 0 },
            ChunkInfo { digest: "chunk_hot2".into(), bytes: 50, hot_rank: 1 },
        ];
        let plan = plan_materialization(&policy, &chunks);
        assert_eq!(plan.mode, MaterializationMode::HybridPrefetch);
        assert_eq!(plan.prefetch_order, vec!["chunk_hot1", "chunk_hot2"]);
        assert_eq!(plan.prefetch_bytes, 110);
        assert_eq!(plan.lazy_chunks, vec!["chunk_cold"]);

        // Small cache below eager threshold switches to Eager automatically.
        let small = plan_materialization(&policy, &[ChunkInfo { digest: "tiny".into(), bytes: 32, hot_rank: 0 }]);
        assert_eq!(small.mode, MaterializationMode::Eager);
        assert_eq!(small.prefetch_order, vec!["tiny"]);

        // Fork pins all chunks (both prefetched and lazy) so eviction under tight quota skips them.
        let mut store = CowStore::new(policy);
        let main = TrustDomain::Trusted("main".into());
        let k = key("windows", "arm64", "sha256:msvc-19", "target")?;
        let mut tx = store.fork(k, main.clone(), main, CowPromotionPolicy::CasLww, false, &chunks, 1_000)?;

        let evict_entries = vec![
            EvictEntry { id: "chunk_hot1".into(), domain: "trusted".into(), bytes: 60, ms: 10, hits: 0, at: 1 },
            EvictEntry { id: "chunk_cold".into(), domain: "trusted".into(), bytes: 80, ms: 10, hits: 0, at: 1 },
            EvictEntry { id: "high_value_unpinned".into(), domain: "trusted".into(), bytes: 40, ms: 500, hits: 5, at: 2 },
        ];
        let quotas = BTreeMap::from([("trusted".to_owned(), 150u64)]);
        // Even though `high_value_unpinned` has far higher value density, the active leg's pinned
        // chunks (60 + 80 = 140 bytes) are immune to mid-leg eviction, so only the unpinned entry goes.
        let evicted = store.leases().evict_unpinned(&evict_entries, &quotas, 0, 5_000, 10_000);
        assert_eq!(evicted, BTreeSet::from(["high_value_unpinned".to_owned()]), "pinned chunks never evict mid-leg");

        // Renewing keeps leases alive; after abort/release, low-density `chunk_cold` is evicted
        // while `high_value_unpinned` is kept.
        assert!(store.leases_mut().renew(&tx.id, 9_000));
        assert!(store.leases().is_pinned("chunk_hot1", 15_000, 10_000));
        store.abort(&mut tx, DiscardReason::NonZeroExit(1))?;
        let evicted_after = store.leases().evict_unpinned(&evict_entries, &quotas, 0, 15_000, 10_000);
        assert_eq!(evicted_after, BTreeSet::from(["chunk_cold".to_owned()]));

        // A crashed runner whose lease expires past TTL also becomes evictable cleanly.
        let _dead_tx = store.fork(key("windows", "arm64", "sha256:msvc-19", "target")?, TrustDomain::Trusted("main".into()), TrustDomain::Trusted("main".into()), CowPromotionPolicy::CasLww, false, &chunks, 20_000)?;
        assert!(store.leases().is_pinned("chunk_cold", 25_000, 10_000));
        assert!(!store.leases().is_pinned("chunk_cold", 35_000, 10_000));
        assert_eq!(store.leases_mut().expire(35_000, 10_000).len(), 1);
        Ok(())
    }
}
