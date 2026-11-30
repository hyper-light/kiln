//! 5-target SHA-256-pinned native toolchain resolver and CAS activator (AD-3, CI-W2-C).
//!
//! Resolves, verifies, stages, and activates SHA-256-pinned native toolchains through
//! [`kiln_seams::Blobs`] CAS across all five first-class targets:
//! - `linux/amd64`
//! - `linux/arm64`
//! - `darwin/arm64`
//! - `windows/amd64`
//! - `windows/arm64`
//!
//! Intel macOS (`darwin/amd64` / `x86_64-apple-darwin` / `macos/x86_64`) is **explicitly
//! unsupported** and rejected with [`ToolchainError::IntelMacOsUnsupported`].
//!
//! Security & soundness invariants:
//! - Zero distro-specific host package managers (`apt-get`, `pacman`, `dnf`, `brew`, etc.).
//! - Fail-closed SHA-256 verification before staging into `Blobs` AND again after reading from
//!   `Blobs` before extracting/activating; a tampered archive never reaches disk.
//! - Path-traversal-safe archive extraction into a sibling staging directory, atomically renamed
//!   into place only after a `.ready` marker records the verified SHA-256 digest.
//! - Deterministic [`compute_toolchain_digest`] for CoW cache keys (`CowCacheKey::toolchain_digest`).

use std::collections::BTreeMap;
use std::io::{Cursor, Read as _, Write as _};
use std::path::{Path, PathBuf};

use kiln_ci::polyglot::{FORBIDDEN_DISTRO_PKG_MANAGERS, TargetPlatform, UnsupportedTarget};
use kiln_seams::Blobs;
use kiln_seams::blobs::{Cond, Put, Refusal as BlobRefusal, check_sha256};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use thiserror::Error;

/// Version tag mixed into deterministic toolchain cache digests.
pub const DIGEST_VERSION: &str = "kiln/toolchain/v1";

/// Marker file written last inside an activated toolchain directory holding the verified SHA-256.
const READY_MARKER: &str = ".kiln-toolchain.sha256";

/// Maximum extracted single-file size safety guard (2 GiB).
const MAX_EXTRACT_FILE_BYTES: u64 = 2 << 30;

/// Maximum cumulative extracted size across all entries in one archive (4 GiB).
const MAX_EXTRACT_TOTAL_BYTES: u64 = 4 << 30;

/// Maximum number of entries allowed in one toolchain archive.
const MAX_EXTRACT_ENTRIES: usize = 50_000;

#[derive(Debug, Clone, Copy)]
struct ExtractLimits {
    max_file_bytes: u64,
    max_total_bytes: u64,
    max_entries: usize,
}

impl Default for ExtractLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: MAX_EXTRACT_FILE_BYTES,
            max_total_bytes: MAX_EXTRACT_TOTAL_BYTES,
            max_entries: MAX_EXTRACT_ENTRIES,
        }
    }
}

/// Typed errors returned by the 5-target toolchain resolver and CAS activator.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ToolchainError {
    #[error("Intel macOS (`{raw}`) is explicitly unsupported (AD-3); supported targets: linux/amd64, linux/arm64, darwin/arm64, windows/amd64, windows/arm64")]
    IntelMacOsUnsupported { raw: String },
    #[error("unsupported toolchain target `{raw}`; supported targets: linux/amd64, linux/arm64, darwin/arm64, windows/amd64, windows/arm64")]
    UnsupportedTarget { raw: String },
    #[error("invalid toolchain pin: {0}")]
    InvalidPin(String),
    #[error("invalid SHA-256 pin for {tool}@{version}: `{sha256}` (expected 64 hex digits)")]
    InvalidDigest { tool: String, version: String, sha256: String },
    #[error("SHA-256 digest mismatch for {tool}@{version} ({target}): expected {expected}, got {actual} (refused fail-closed)")]
    DigestMismatch {
        tool: String,
        version: String,
        target: TargetPlatform,
        expected: String,
        actual: String,
    },
    #[error("no pinned artifact in manifest for {tool}@{version} on target {target}")]
    TargetNotInManifest {
        tool: String,
        version: String,
        target: TargetPlatform,
    },
    #[error("distro package-manager command forbidden in native toolchain manifest (AD-3): `{0}`")]
    ForbiddenPackageManager(String),
    #[error("invalid or unsafe toolchain archive: {0}")]
    InvalidArchive(String),
    #[error("CAS blob store refused toolchain operation: {0}")]
    BlobStore(#[from] BlobRefusal),
    #[error("toolchain I/O error: {0}")]
    Io(String),
}

/// Parses an OCI platform (`linux/amd64`, `darwin/arm64`, `windows/arm64`) or Rust/LLVM triple,
/// explicitly rejecting Intel macOS (`darwin/amd64`, `x86_64-apple-darwin`, `macos/x86_64`).
pub fn parse_target(raw: &str) -> Result<TargetPlatform, ToolchainError> {
    TargetPlatform::parse(raw).map_err(map_unsupported)
}

/// Validates an `(os, arch)` pair against the 5 supported targets, explicitly rejecting Intel macOS.
pub fn validate_target_os_arch(os: &str, arch: &str) -> Result<TargetPlatform, ToolchainError> {
    TargetPlatform::from_os_arch(os, arch).map_err(map_unsupported)
}

/// Resolves the current host's [`TargetPlatform`], rejecting Intel macOS (`darwin/amd64`).
pub fn host_target() -> Result<TargetPlatform, ToolchainError> {
    validate_target_os_arch(std::env::consts::OS, std::env::consts::ARCH)
}

fn map_unsupported(e: UnsupportedTarget) -> ToolchainError {
    match e {
        UnsupportedTarget::IntelMacOs { raw } => ToolchainError::IntelMacOsUnsupported { raw },
        UnsupportedTarget::Unknown { raw } => ToolchainError::UnsupportedTarget { raw },
    }
}

/// Packaging format of a SHA-256-pinned toolchain artifact stored in `Blobs` CAS.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ArchiveFormat {
    /// Gzip-compressed POSIX tar archive (`.tar.gz` / `.tgz`).
    TarGz,
    /// Deflate-compressed ZIP archive (`.zip`).
    Zip,
    /// Single standalone executable placed directly into the toolchain's `bin/` directory.
    RawBinary { executable: String },
}

/// One target-specific, SHA-256-pinned toolchain artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolchainArtifact {
    pub target: TargetPlatform,
    /// Optional upstream download URL (informational/provenance; activation reads from `Blobs` CAS).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
    /// Mandatory 64-hex SHA-256 digest pinning the exact archive bytes.
    pub sha256: String,
    /// Optional expected byte length.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    pub format: ArchiveFormat,
    /// Relative subdirectory inside the extracted tree added to `PATH` (e.g. `"bin"`, `""`).
    #[serde(default)]
    pub bin_subdir: String,
    /// Optional environment variables applied when activating this toolchain (`GOROOT`, etc.).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

/// Multi-target SHA-256-pinned toolchain manifest covering up to all 5 first-class targets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolchainManifest {
    pub tool: String,
    pub version: String,
    pub artifacts: BTreeMap<TargetPlatform, ToolchainArtifact>,
}

impl ToolchainManifest {
    /// Creates an empty manifest for `tool` at `version`.
    pub fn new(tool: impl Into<String>, version: impl Into<String>) -> Self {
        Self { tool: tool.into(), version: version.into(), artifacts: BTreeMap::new() }
    }

    /// Inserts a pinned target artifact into the manifest.
    pub fn with_artifact(mut self, artifact: ToolchainArtifact) -> Self {
        self.artifacts.insert(artifact.target, artifact);
        self
    }

    /// Validates manifest fields, rejecting bad names, bad SHA-256 pins, target mismatches,
    /// path-traversal `bin_subdir`, and any distro-specific package-manager commands (AD-3).
    pub fn validate(&self) -> Result<(), ToolchainError> {
        validate_ident("tool", &self.tool)?;
        validate_ident("version", &self.version)?;
        for (&target, art) in &self.artifacts {
            if art.target != target {
                return Err(ToolchainError::InvalidPin(format!(
                    "manifest key {target} disagrees with artifact target {}",
                    art.target
                )));
            }
            validate_sha256_pin(&self.tool, &self.version, &art.sha256)?;
            validate_rel_subpath(&art.bin_subdir)?;
            if let ArchiveFormat::RawBinary { executable } = &art.format {
                validate_executable_name(executable)?;
            }
            validate_artifact_url(&art.url)?;
            for (k, v) in &art.env {
                check_no_distro_pkg_managers(k)?;
                check_no_distro_pkg_managers(v)?;
            }
        }
        Ok(())
    }

    /// Resolves the validated artifact for `target`.
    pub fn resolve(&self, target: TargetPlatform) -> Result<&ToolchainArtifact, ToolchainError> {
        self.validate()?;
        self.artifacts.get(&target).ok_or_else(|| ToolchainError::TargetNotInManifest {
            tool: self.tool.clone(),
            version: self.version.clone(),
            target,
        })
    }

    /// Canonical `Blobs` CAS object key for `target`'s pinned archive.
    pub fn cas_key(&self, target: TargetPlatform) -> Result<String, ToolchainError> {
        let art = self.resolve(target)?;
        let sha = art.sha256.trim().to_ascii_lowercase();
        Ok(format!("toolchains/{}/{}/{}-{}/{sha}", self.tool, self.version, target.os(), target.arch()))
    }

    /// Canonical `Blobs` CAS object key for this manifest JSON document.
    pub fn manifest_cas_key(&self) -> Result<String, ToolchainError> {
        self.validate()?;
        Ok(format!("toolchains/{}/{}/manifest.json", self.tool, self.version))
    }
}

/// An activated, SHA-256-verified native toolchain ready to prepend to a CI leg's `PATH`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivatedToolchain {
    pub tool: String,
    pub version: String,
    pub target: TargetPlatform,
    pub sha256: String,
    pub cas_key: String,
    pub install_dir: PathBuf,
    pub bin_dir: PathBuf,
    pub env: BTreeMap<String, String>,
    pub reused_local: bool,
    pub toolchain_digest: String,
}

/// Computes lowercase hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    let out: [u8; 32] = h.finalize().into();
    hex::encode(out)
}

/// Verifies `bytes` against `expected_hex` (fail-closed). Returns the normalized lowercase
/// 64-hex digest on success or [`ToolchainError::DigestMismatch`] on any mismatch.
pub fn verify_sha256(
    bytes: &[u8],
    expected_hex: &str,
    tool: &str,
    version: &str,
    target: TargetPlatform,
) -> Result<String, ToolchainError> {
    let expected = validate_sha256_pin(tool, version, expected_hex)?;
    let actual = sha256_hex(bytes);
    if actual == expected {
        Ok(actual)
    } else {
        Err(ToolchainError::DigestMismatch {
            tool: tool.to_owned(),
            version: version.to_owned(),
            target,
            expected,
            actual,
        })
    }
}

/// Computes a deterministic SHA-256 `toolchain_digest` for cache keys (`CowCacheKey`) over
/// `target` and a set of `(tool, version, sha256)` pins (order-independent).
pub fn compute_toolchain_digest(target: TargetPlatform, pins: &[(&str, &str, &str)]) -> String {
    let mut normalized: Vec<(String, String, String)> = pins
        .iter()
        .map(|(t, v, s)| (t.trim().to_ascii_lowercase(), v.trim().to_owned(), s.trim().to_ascii_lowercase()))
        .collect();
    normalized.sort();
    normalized.dedup();

    let mut h = Sha256::new();
    put_field(&mut h, 0, DIGEST_VERSION);
    put_field(&mut h, 1, target.oci_slug());
    h.update((normalized.len() as u64).to_be_bytes());
    for (tool, version, sha) in &normalized {
        put_field(&mut h, 2, tool);
        put_field(&mut h, 3, version);
        put_field(&mut h, 4, sha);
    }
    let bytes: [u8; 32] = h.finalize().into();
    hex::encode(bytes)
}

fn put_field(h: &mut Sha256, tag: u8, s: &str) {
    h.update([tag]);
    h.update((s.len() as u64).to_be_bytes());
    h.update(s.as_bytes());
}

/// Verifies `bytes` against `manifest`'s SHA-256 pin for `target`, then stores both the archive
/// and the manifest into `blobs` CAS. Fails closed on any digest or size mismatch before writing.
pub async fn stage_artifact(
    blobs: &dyn Blobs,
    manifest: &ToolchainManifest,
    target: TargetPlatform,
    bytes: Vec<u8>,
) -> Result<String, ToolchainError> {
    let art = manifest.resolve(target)?;
    if let Some(want_size) = art.size {
        let actual_size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if actual_size != want_size {
            return Err(ToolchainError::InvalidArchive(format!(
                "size mismatch for {}@{} ({target}): expected {want_size} bytes, got {actual_size}",
                manifest.tool, manifest.version
            )));
        }
    }
    let sha = verify_sha256(&bytes, &art.sha256, &manifest.tool, &manifest.version, target)?;
    let cas_key = manifest.cas_key(target)?;
    blobs.put(&cas_key, bytes, Put { cond: Cond::Always, sha256: Some(sha) }).await?;

    let manifest_key = manifest.manifest_cas_key()?;
    let manifest_bytes = serde_json::to_vec(manifest).map_err(|e| ToolchainError::InvalidPin(e.to_string()))?;
    let manifest_sha = sha256_hex(&manifest_bytes);
    blobs.put(&manifest_key, manifest_bytes, Put { cond: Cond::Always, sha256: Some(manifest_sha) }).await?;
    Ok(cas_key)
}

/// Fetches a staged [`ToolchainManifest`] back from `blobs` CAS.
pub async fn load_manifest(blobs: &dyn Blobs, tool: &str, version: &str) -> Result<ToolchainManifest, ToolchainError> {
    validate_ident("tool", tool)?;
    validate_ident("version", version)?;
    let key = format!("toolchains/{tool}/{version}/manifest.json");
    let (_, bytes) = blobs.get(&key, None).await?;
    let manifest: ToolchainManifest = serde_json::from_slice(&bytes).map_err(|e| ToolchainError::InvalidPin(format!("manifest JSON: {e}")))?;
    manifest.validate()?;
    Ok(manifest)
}

/// Resolves, SHA-256-verifies, extracts, and activates a pinned toolchain from `blobs` CAS into
/// `install_root` for `target`.
///
/// Fails closed if the CAS object is missing, if its SHA-256 does not match the manifest pin, or
/// if the archive contains unsafe path traversal entries.
pub async fn activate(
    blobs: &dyn Blobs,
    manifest: &ToolchainManifest,
    target: TargetPlatform,
    install_root: &Path,
) -> Result<ActivatedToolchain, ToolchainError> {
    let art = manifest.resolve(target)?;
    let expected_sha = validate_sha256_pin(&manifest.tool, &manifest.version, &art.sha256)?;
    let cas_key = manifest.cas_key(target)?;
    let short_sha = expected_sha.get(..16).unwrap_or(&expected_sha);
    let install_dir = install_root
        .join(&manifest.tool)
        .join(&manifest.version)
        .join(format!("{}-{}", target.os(), target.arch()))
        .join(short_sha);
    let eff_bin_subdir = effective_bin_subdir(&art.format, &art.bin_subdir);
    let bin_dir = resolve_bin_dir(&install_dir, &eff_bin_subdir);
    let toolchain_digest = compute_toolchain_digest(target, &[(&manifest.tool, &manifest.version, &expected_sha)]);

    // Reuse an already-verified local activation if its marker matches the exact pinned SHA-256
    // and its bin directory exists (checked off the async shard).
    let marker = install_dir.join(READY_MARKER);
    let expected_for_check = expected_sha.clone();
    let bin_dir_for_check = bin_dir.clone();
    let reused = crate::rt::blocking(move || {
        bin_dir_for_check.is_dir()
            && std::fs::read_to_string(&marker).is_ok_and(|s| s.trim().eq_ignore_ascii_case(&expected_for_check))
    })
    .await
    .map_err(|e| ToolchainError::Io(e.to_string()))?;
    if reused {
        return Ok(ActivatedToolchain {
            tool: manifest.tool.clone(),
            version: manifest.version.clone(),
            target,
            sha256: expected_sha,
            cas_key,
            install_dir,
            bin_dir,
            env: art.env.clone(),
            reused_local: true,
            toolchain_digest,
        });
    }

    let (_, bytes) = blobs.get(&cas_key, None).await?;
    if let Some(want_size) = art.size {
        let actual_size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if actual_size != want_size {
            return Err(ToolchainError::InvalidArchive(format!(
                "CAS artifact size mismatch for {}@{} ({target}): expected {want_size} bytes, got {actual_size}",
                manifest.tool, manifest.version
            )));
        }
    }
    // Fail-closed re-verification of CAS bytes BEFORE writing anything to disk.
    let verified_sha = verify_sha256(&bytes, &expected_sha, &manifest.tool, &manifest.version, target)?;

    let format = art.format.clone();
    let target_dir = install_dir.clone();
    let sha_for_marker = verified_sha.clone();
    let bin_subdir_for_extract = eff_bin_subdir;
    crate::rt::blocking(move || extract_atomically(&bytes, &format, &bin_subdir_for_extract, &target_dir, &sha_for_marker))
        .await
        .map_err(|e| ToolchainError::Io(e.to_string()))??;

    Ok(ActivatedToolchain {
        tool: manifest.tool.clone(),
        version: manifest.version.clone(),
        target,
        sha256: verified_sha,
        cas_key,
        install_dir,
        bin_dir,
        env: art.env.clone(),
        reused_local: false,
        toolchain_digest,
    })
}

/// Activates multiple manifests for `target` and computes their combined deterministic
/// `toolchain_digest` for cache keys.
pub async fn activate_all(
    blobs: &dyn Blobs,
    manifests: &[ToolchainManifest],
    target: TargetPlatform,
    install_root: &Path,
) -> Result<(Vec<ActivatedToolchain>, String), ToolchainError> {
    let mut activated = Vec::with_capacity(manifests.len());
    for m in manifests {
        activated.push(activate(blobs, m, target, install_root).await?);
    }
    let pins: Vec<(&str, &str, &str)> = activated
        .iter()
        .map(|a| (a.tool.as_str(), a.version.as_str(), a.sha256.as_str()))
        .collect();
    let combined = compute_toolchain_digest(target, &pins);
    Ok((activated, combined))
}

fn effective_bin_subdir(format: &ArchiveFormat, bin_subdir: &str) -> String {
    let trimmed = bin_subdir.trim();
    match format {
        ArchiveFormat::RawBinary { .. } if trimmed.is_empty() => "bin".to_owned(),
        _ => trimmed.to_owned(),
    }
}

fn resolve_bin_dir(install_dir: &Path, bin_subdir: &str) -> PathBuf {
    let trimmed = bin_subdir.trim();
    if trimmed.is_empty() || trimmed == "." {
        install_dir.to_path_buf()
    } else {
        install_dir.join(trimmed)
    }
}

fn extract_atomically(
    bytes: &[u8],
    format: &ArchiveFormat,
    bin_subdir: &str,
    target_dir: &Path,
    verified_sha: &str,
) -> Result<(), ToolchainError> {
    extract_atomically_with_limits(bytes, format, bin_subdir, target_dir, verified_sha, ExtractLimits::default())
}

fn extract_atomically_with_limits(
    bytes: &[u8],
    format: &ArchiveFormat,
    bin_subdir: &str,
    target_dir: &Path,
    verified_sha: &str,
    limits: ExtractLimits,
) -> Result<(), ToolchainError> {
    let parent = target_dir
        .parent()
        .ok_or_else(|| ToolchainError::Io("toolchain install dir has no parent".to_owned()))?;
    std::fs::create_dir_all(parent).map_err(|e| ToolchainError::Io(format!("creating {}: {e}", parent.display())))?;

    let name = target_dir.file_name().and_then(|n| n.to_str()).unwrap_or("tc");
    let staging = parent.join(format!(".{name}.{}", crate::util::new_id()));
    std::fs::create_dir(&staging).map_err(|e| ToolchainError::Io(format!("creating staging {}: {e}", staging.display())))?;

    let res = (|| -> Result<(), ToolchainError> {
        match format {
            ArchiveFormat::TarGz => extract_tar_gz_with_limits(bytes, &staging, limits)?,
            ArchiveFormat::Zip => extract_zip_with_limits(bytes, &staging, limits)?,
            ArchiveFormat::RawBinary { executable } => extract_raw_binary(bytes, executable, bin_subdir, &staging)?,
        }
        let mut marker = std::fs::File::create(staging.join(READY_MARKER))
            .map_err(|e| ToolchainError::Io(format!("writing marker: {e}")))?;
        marker
            .write_all(verified_sha.as_bytes())
            .map_err(|e| ToolchainError::Io(format!("writing marker: {e}")))?;
        marker.sync_all().map_err(|e| ToolchainError::Io(format!("syncing marker: {e}")))?;
        Ok(())
    })();

    if let Err(e) = res {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(e);
    }

    match std::fs::rename(&staging, target_dir) {
        Ok(()) => Ok(()),
        Err(rename_err) => {
            // Another concurrent activator may have placed the identical verified SHA already.
            if std::fs::read_to_string(target_dir.join(READY_MARKER))
                .is_ok_and(|s| s.trim().eq_ignore_ascii_case(verified_sha))
            {
                let _ = std::fs::remove_dir_all(&staging);
                return Ok(());
            }
            // Never destroy an existing `target_dir` (it may belong to a live or concurrent
            // activation); discard our private staging directory and fail clearly.
            let _ = std::fs::remove_dir_all(&staging);
            Err(ToolchainError::Io(format!(
                "moving staging into {}: {rename_err} (existing target left untouched)",
                target_dir.display()
            )))
        }
    }
}

fn extract_tar_gz_with_limits(bytes: &[u8], dest: &Path, limits: ExtractLimits) -> Result<(), ToolchainError> {
    let gz = flate2::read::GzDecoder::new(Cursor::new(bytes));
    let mut archive = tar::Archive::new(gz);
    let entries = archive.entries().map_err(|e| ToolchainError::InvalidArchive(format!("tar.gz header: {e}")))?;
    let mut entry_count = 0usize;
    let mut total_bytes = 0u64;
    for entry in entries {
        let mut entry = entry.map_err(|e| ToolchainError::InvalidArchive(format!("tar.gz entry: {e}")))?;
        entry_count = entry_count.saturating_add(1);
        if entry_count > limits.max_entries {
            return Err(ToolchainError::InvalidArchive(format!(
                "tar.gz archive exceeds max entry count ({})",
                limits.max_entries
            )));
        }
        let rel = entry.path().map_err(|e| ToolchainError::InvalidArchive(format!("tar.gz path: {e}")))?.into_owned();
        let rel_str = rel
            .to_str()
            .ok_or_else(|| ToolchainError::InvalidArchive(format!("non-UTF-8 tar entry path: `{}`", rel.display())))?;
        let entry_type = entry.header().entry_type();
        let Some(safe_rel) = sanitize_archive_path_str(rel_str, entry_type.is_dir())? else {
            continue;
        };
        let out_path = dest.join(&safe_rel);
        if entry_type.is_dir() {
            std::fs::create_dir_all(&out_path).map_err(|e| ToolchainError::Io(format!("mkdir {}: {e}", out_path.display())))?;
            continue;
        }
        if entry_type.is_symlink() || entry_type.is_hard_link() {
            return Err(ToolchainError::InvalidArchive(format!(
                "symlinks and hard links are refused in pinned toolchain archives: `{rel_str}`"
            )));
        }
        if !entry_type.is_file() {
            return Err(ToolchainError::InvalidArchive(format!(
                "unsupported special tar entry `{rel_str}` (type {entry_type:?}) refused fail-closed"
            )));
        }
        let remaining = limits.max_total_bytes.saturating_sub(total_bytes);
        let cap = remaining.min(limits.max_file_bytes);
        let size = entry.header().size().map_err(|e| ToolchainError::InvalidArchive(format!("tar.gz size: {e}")))?;
        if size > cap {
            return Err(ToolchainError::InvalidArchive(format!(
                "entry `{rel_str}` ({size} bytes) exceeds archive extraction limit"
            )));
        }
        if let Some(p) = out_path.parent() {
            std::fs::create_dir_all(p).map_err(|e| ToolchainError::Io(format!("mkdir {}: {e}", p.display())))?;
        }
        let mut out = std::fs::File::create(&out_path).map_err(|e| ToolchainError::Io(format!("create {}: {e}", out_path.display())))?;
        let mut limited = (&mut entry).take(cap.saturating_add(1));
        let written = std::io::copy(&mut limited, &mut out).map_err(|e| ToolchainError::Io(format!("extract {}: {e}", out_path.display())))?;
        if written > cap {
            return Err(ToolchainError::InvalidArchive(format!(
                "entry `{rel_str}` exceeded archive extraction limit"
            )));
        }
        total_bytes = total_bytes.saturating_add(written);
        #[cfg(unix)]
        if let Ok(mode) = entry.header().mode() {
            use std::os::unix::fs::PermissionsExt as _;
            let safe_mode = (mode & 0o755) | 0o600;
            let _ = std::fs::set_permissions(&out_path, std::fs::Permissions::from_mode(safe_mode));
        }
    }
    Ok(())
}

fn extract_zip_with_limits(bytes: &[u8], dest: &Path, limits: ExtractLimits) -> Result<(), ToolchainError> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
        .map_err(|e| ToolchainError::InvalidArchive(format!("zip header: {e}")))?;
    if archive.len() > limits.max_entries {
        return Err(ToolchainError::InvalidArchive(format!(
            "zip archive exceeds max entry count ({})",
            limits.max_entries
        )));
    }
    let mut total_bytes = 0u64;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| ToolchainError::InvalidArchive(format!("zip entry {i}: {e}")))?;
        let raw_name = entry
            .name()
            .map_err(|e| ToolchainError::InvalidArchive(format!("zip entry name {i}: {e}")))?
            .into_owned();
        if entry.is_symlink() {
            return Err(ToolchainError::InvalidArchive(format!("symlinks are refused in pinned toolchain archives: `{raw_name}`")));
        }
        let is_dir = entry.is_dir();
        let Some(safe_rel) = sanitize_archive_path_str(&raw_name, is_dir)? else {
            continue;
        };
        let out_path = dest.join(&safe_rel);
        if is_dir {
            std::fs::create_dir_all(&out_path).map_err(|e| ToolchainError::Io(format!("mkdir {}: {e}", out_path.display())))?;
            continue;
        }
        let remaining = limits.max_total_bytes.saturating_sub(total_bytes);
        let cap = remaining.min(limits.max_file_bytes);
        if entry.size() > cap {
            return Err(ToolchainError::InvalidArchive(format!("entry `{raw_name}` exceeds archive extraction limit")));
        }
        if let Some(p) = out_path.parent() {
            std::fs::create_dir_all(p).map_err(|e| ToolchainError::Io(format!("mkdir {}: {e}", p.display())))?;
        }
        let mut out = std::fs::File::create(&out_path).map_err(|e| ToolchainError::Io(format!("create {}: {e}", out_path.display())))?;
        let mut limited = (&mut entry).take(cap.saturating_add(1));
        let written = std::io::copy(&mut limited, &mut out).map_err(|e| ToolchainError::Io(format!("extract {}: {e}", out_path.display())))?;
        if written > cap {
            return Err(ToolchainError::InvalidArchive(format!("entry `{raw_name}` exceeded archive extraction limit")));
        }
        total_bytes = total_bytes.saturating_add(written);
        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            use std::os::unix::fs::PermissionsExt as _;
            let safe_mode = (mode & 0o755) | 0o600;
            let _ = std::fs::set_permissions(&out_path, std::fs::Permissions::from_mode(safe_mode));
        }
    }
    Ok(())
}

fn extract_raw_binary(bytes: &[u8], executable: &str, bin_subdir: &str, dest: &Path) -> Result<(), ToolchainError> {
    validate_executable_name(executable)?;
    validate_rel_subpath(bin_subdir)?;
    let bin = resolve_bin_dir(dest, if bin_subdir.trim().is_empty() { "bin" } else { bin_subdir.trim() });
    std::fs::create_dir_all(&bin).map_err(|e| ToolchainError::Io(format!("mkdir {}: {e}", bin.display())))?;
    let out_path = bin.join(executable);
    let mut file = std::fs::File::create(&out_path).map_err(|e| ToolchainError::Io(format!("create {}: {e}", out_path.display())))?;
    file.write_all(bytes).map_err(|e| ToolchainError::Io(format!("write {}: {e}", out_path.display())))?;
    file.sync_all().map_err(|e| ToolchainError::Io(format!("sync {}: {e}", out_path.display())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&out_path, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| ToolchainError::Io(format!("chmod {}: {e}", out_path.display())))?;
    }
    Ok(())
}

/// Validates and normalizes an archive entry path uniformly across Linux, macOS, and Windows:
/// treats both `/` and `\` as path separators so Windows-built ZIPs extract safely everywhere,
/// and rejects NUL bytes, absolute roots, drive letters/ADS (`:`), and `..` traversal segments.
/// Returns `Ok(None)` ONLY for valid root directory entries (`"."` / `"./"`) when
/// `allow_empty_dir` is `true` (e.g. from `tar -czf tool.tar.gz -C stage .`); non-directory
/// entries normalizing to empty are rejected fail-closed.
fn sanitize_archive_path_str(raw: &str, allow_empty_dir: bool) -> Result<Option<PathBuf>, ToolchainError> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(ToolchainError::InvalidArchive("empty or NUL-containing archive entry path".to_owned()));
    }
    if raw.starts_with('/') || raw.starts_with('\\') {
        return Err(ToolchainError::InvalidArchive(format!("path traversal refused: `{raw}`")));
    }
    let trimmed = raw.trim_end_matches(['/', '\\']);
    let mut clean = PathBuf::new();
    for seg in trimmed.split(['/', '\\']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(ToolchainError::InvalidArchive(format!("path traversal refused: `{raw}`")));
        }
        if seg.contains(':') {
            return Err(ToolchainError::InvalidArchive(format!("unsafe path segment `{seg}` in `{raw}`")));
        }
        clean.push(seg);
    }
    if clean.as_os_str().is_empty() {
        if allow_empty_dir {
            return Ok(None);
        }
        return Err(ToolchainError::InvalidArchive(format!("empty archive entry path: `{raw}`")));
    }
    Ok(Some(clean))
}

fn validate_ident(label: &str, value: &str) -> Result<(), ToolchainError> {
    let v = value.trim();
    if v.is_empty() || v != value {
        return Err(ToolchainError::InvalidPin(format!("{label} must be non-empty and trimmed")));
    }
    if !v.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+')) || v == "." || v == ".." {
        return Err(ToolchainError::InvalidPin(format!("invalid {label} `{value}`")));
    }
    Ok(())
}

fn validate_sha256_pin(tool: &str, version: &str, sha256: &str) -> Result<String, ToolchainError> {
    let trimmed = sha256.trim();
    check_sha256(trimmed).map_err(|_| ToolchainError::InvalidDigest {
        tool: tool.to_owned(),
        version: version.to_owned(),
        sha256: sha256.to_owned(),
    })?;
    Ok(trimmed.to_ascii_lowercase())
}

fn validate_rel_subpath(subpath: &str) -> Result<(), ToolchainError> {
    let trimmed = subpath.trim();
    if trimmed.is_empty() || trimmed == "." {
        return Ok(());
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') || trimmed.contains(':') {
        return Err(ToolchainError::InvalidPin(format!("bin_subdir `{subpath}` must be relative")));
    }
    for seg in trimmed.split(['/', '\\']) {
        if seg == ".." {
            return Err(ToolchainError::InvalidPin(format!("bin_subdir `{subpath}` must not contain `..`")));
        }
    }
    Ok(())
}

fn validate_executable_name(name: &str) -> Result<(), ToolchainError> {
    let t = name.trim();
    if t.is_empty() || t != name || t.contains(['/', '\\', ':']) || t == "." || t == ".." {
        return Err(ToolchainError::InvalidPin(format!("invalid raw executable name `{name}`")));
    }
    Ok(())
}

fn validate_artifact_url(url: &str) -> Result<(), ToolchainError> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed != url || trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(ToolchainError::InvalidPin(format!("invalid artifact URL `{url}`")));
    }
    if !trimmed.starts_with("https://") {
        return Err(ToolchainError::InvalidPin(format!("artifact URL `{url}` must use https://")));
    }
    Ok(())
}

fn check_no_distro_pkg_managers(text: &str) -> Result<(), ToolchainError> {
    for clause in text.split([';', '|', '&', '\n', '\r', '(', ')', '`']) {
        for raw_tok in clause.split_whitespace() {
            let tok = raw_tok.trim_matches(['"', '\'']);
            if tok.is_empty() {
                continue;
            }
            // Skip inline env var assignments like `DEBIAN_FRONTEND=noninteractive`.
            if tok.contains('=') && !tok.starts_with('/') && !tok.starts_with('.') {
                continue;
            }
            let base = tok.rsplit(['/', '\\']).next().unwrap_or(tok).to_ascii_lowercase();
            let base = base.strip_suffix(".exe").unwrap_or(&base);
            if matches!(base, "sudo" | "env" | "command" | "exec" | "nohup") {
                continue;
            }
            if FORBIDDEN_DISTRO_PKG_MANAGERS.iter().any(|f| base == f.trim()) {
                return Err(ToolchainError::ForbiddenPackageManager(text.to_owned()));
            }
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use kiln_seams::blobs::SimBlobs;

    use super::*;

    fn make_tar_gz(entries: &[(&str, &[u8])]) -> anyhow::Result<Vec<u8>> {
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        {
            let mut builder = tar::Builder::new(&mut gz);
            for (path, data) in entries {
                let mut header = tar::Header::new_gnu();
                header.set_size(u64::try_from(data.len()).unwrap_or(0));
                header.set_mode(0o755);
                header.set_cksum();
                builder.append_data(&mut header, path, *data)?;
            }
            builder.finish()?;
        }
        Ok(gz.finish()?)
    }

    fn make_zip(entries: &[(&str, &[u8])]) -> anyhow::Result<Vec<u8>> {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut cursor);
            let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
            for (path, data) in entries {
                writer.start_file(*path, opts)?;
                writer.write_all(data)?;
            }
            writer.finish()?;
        }
        Ok(cursor.into_inner())
    }

    /// AD-3: all 5 first-class targets parse cleanly; every Intel macOS spelling (`darwin/amd64`,
    /// `macos/x86_64`, `x86_64-apple-darwin`) is explicitly rejected with a typed diagnostic.
    #[test]
    fn ad3_toolchain_5_target_matrix_and_intel_macos_rejection() -> anyhow::Result<()> {
        let supported = [
            ("linux/amd64", TargetPlatform::LinuxAmd64),
            ("linux/arm64", TargetPlatform::LinuxArm64),
            ("darwin/arm64", TargetPlatform::DarwinArm64),
            ("windows/amd64", TargetPlatform::WindowsAmd64),
            ("windows/arm64", TargetPlatform::WindowsArm64),
            ("x86_64-unknown-linux-gnu", TargetPlatform::LinuxAmd64),
            ("aarch64-apple-darwin", TargetPlatform::DarwinArm64),
            ("aarch64-pc-windows-msvc", TargetPlatform::WindowsArm64),
        ];
        for (raw, want) in supported {
            assert_eq!(parse_target(raw)?, want, "{raw}");
        }
        for intel in ["darwin/amd64", "macos/x86_64", "osx/amd64", "x86_64-apple-darwin"] {
            let err = parse_target(intel);
            assert!(
                matches!(&err, Err(ToolchainError::IntelMacOsUnsupported { raw }) if raw == intel),
                "expected IntelMacOsUnsupported for {intel}, got {err:?}"
            );
        }
        assert!(matches!(validate_target_os_arch("darwin", "x86_64"), Err(ToolchainError::IntelMacOsUnsupported { .. })));
        Ok(())
    }

    /// AD-3: resolves, stages, verifies SHA-256, and activates native toolchains from `Blobs` CAS
    /// across all 5 targets, with deterministic `toolchain_digest` and fail-closed mismatch rejection.
    #[test]
    fn ad3_toolchain_cas_stage_verify_activate_and_fail_closed_mismatch() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let blobs = SimBlobs::default();
            let tmp = tempfile::tempdir()?;

            let linux_amd64_tgz = make_tar_gz(&[("bin/uv", b"#!/bin/sh\necho uv 0.5.1\n")])?;
            let linux_arm64_tgz = make_tar_gz(&[("bin/uv", b"#!/bin/sh\necho uv-arm64 0.5.1\n")])?;
            let darwin_arm64_tgz = make_tar_gz(&[("bin/uv", b"#!/bin/sh\necho uv-darwin-arm64 0.5.1\n")])?;
            let win_amd64_zip = make_zip(&[("bin/uv.exe", b"MZ-uv-amd64")])?;
            let win_arm64_zip = make_zip(&[("bin/uv.exe", b"MZ-uv-arm64")])?;

            let payloads = [
                (TargetPlatform::LinuxAmd64, ArchiveFormat::TarGz, linux_amd64_tgz),
                (TargetPlatform::LinuxArm64, ArchiveFormat::TarGz, linux_arm64_tgz),
                (TargetPlatform::DarwinArm64, ArchiveFormat::TarGz, darwin_arm64_tgz),
                (TargetPlatform::WindowsAmd64, ArchiveFormat::Zip, win_amd64_zip),
                (TargetPlatform::WindowsArm64, ArchiveFormat::Zip, win_arm64_zip),
            ];

            let mut manifest = ToolchainManifest::new("uv", "0.5.1");
            for (target, fmt, data) in &payloads {
                manifest = manifest.with_artifact(ToolchainArtifact {
                    target: *target,
                    url: format!("https://releases.example.invalid/uv-0.5.1-{}.archive", target.rust_triple()),
                    sha256: sha256_hex(data),
                    size: Some(u64::try_from(data.len()).unwrap_or(0)),
                    format: fmt.clone(),
                    bin_subdir: "bin".to_owned(),
                    env: BTreeMap::from([("UV_CACHE_DIR".to_owned(), "$KILN_COW_CACHE/uv".to_owned())]),
                });
            }

            // Stage and activate all 5 supported targets into Blobs CAS.
            let mut digests = std::collections::BTreeSet::new();
            for (target, _, data) in &payloads {
                let key = stage_artifact(&blobs, &manifest, *target, data.clone()).await?;
                assert!(key.starts_with("toolchains/uv/0.5.1/"));
                let first = activate(&blobs, &manifest, *target, tmp.path()).await?;
                assert!(!first.reused_local);
                assert_eq!(first.sha256, sha256_hex(data));
                let expected_bin = if target.is_windows() { "uv.exe" } else { "uv" };
                assert!(first.bin_dir.join(expected_bin).is_file(), "extracted binary missing for {target}");
                digests.insert(first.toolchain_digest.clone());

                // Second activation reuses the verified local install.
                let second = activate(&blobs, &manifest, *target, tmp.path()).await?;
                assert!(second.reused_local);
                assert_eq!(second.toolchain_digest, first.toolchain_digest);
            }
            assert_eq!(digests.len(), 5, "every target must produce a distinct toolchain_digest");

            // Loaded manifest from CAS round-trips identically.
            let loaded = load_manifest(&blobs, "uv", "0.5.1").await?;
            assert_eq!(loaded, manifest);

            // RawBinary with empty `bin_subdir` must write into `bin/` and return that exact `bin_dir`.
            let raw_bytes = b"#!/bin/sh\necho raw\n".to_vec();
            let raw_manifest = ToolchainManifest::new("zig", "0.14.0").with_artifact(ToolchainArtifact {
                target: TargetPlatform::LinuxAmd64,
                url: String::new(),
                sha256: sha256_hex(&raw_bytes),
                size: Some(u64::try_from(raw_bytes.len()).unwrap_or(0)),
                format: ArchiveFormat::RawBinary { executable: "zig".to_owned() },
                bin_subdir: String::new(),
                env: BTreeMap::new(),
            });
            stage_artifact(&blobs, &raw_manifest, TargetPlatform::LinuxAmd64, raw_bytes).await?;
            let raw_act = activate(&blobs, &raw_manifest, TargetPlatform::LinuxAmd64, tmp.path()).await?;
            assert!(raw_act.bin_dir.join("zig").is_file(), "RawBinary executable must exist in returned bin_dir: {}", raw_act.bin_dir.display());

            // Fail-closed SHA-256 mismatch on stage_artifact: corrupted bytes are refused before storage.
            let mut bad_bytes = payloads.first().map(|(_, _, d)| d.clone()).unwrap_or_default();
            bad_bytes.push(0xff);
            let mut bad_manifest = manifest.clone();
            if let Some(art) = bad_manifest.artifacts.get_mut(&TargetPlatform::LinuxAmd64) {
                art.size = None;
            }
            let stage_err = stage_artifact(&blobs, &bad_manifest, TargetPlatform::LinuxAmd64, bad_bytes.clone()).await;
            assert!(matches!(stage_err, Err(ToolchainError::DigestMismatch { .. })), "got {stage_err:?}");

            // Fail-closed SHA-256 mismatch on activate: if CAS blob is tampered with, activation
            // refuses BEFORE extracting anything onto disk.
            let cas_key = manifest.cas_key(TargetPlatform::DarwinArm64)?;
            blobs.put(&cas_key, b"tampered-bytes".to_vec(), Put::default()).await?;
            let fresh_root = tempfile::tempdir()?;
            let mut tampered_manifest = manifest.clone();
            if let Some(art) = tampered_manifest.artifacts.get_mut(&TargetPlatform::DarwinArm64) {
                art.size = None;
            }
            let act_err = activate(&blobs, &tampered_manifest, TargetPlatform::DarwinArm64, fresh_root.path()).await;
            assert!(matches!(act_err, Err(ToolchainError::DigestMismatch { .. })), "got {act_err:?}");
            assert!(std::fs::read_dir(fresh_root.path())?.next().is_none(), "fail-closed: nothing extracted on mismatch");
            Ok(())
        })
    }

    #[test]
    fn ad3_toolchain_rejects_distro_pkg_managers_and_path_traversal() -> anyhow::Result<()> {
        let mut bad_manifest = ToolchainManifest::new("cmake", "3.30.5").with_artifact(ToolchainArtifact {
            target: TargetPlatform::LinuxAmd64,
            url: String::new(),
            sha256: "a".repeat(64),
            size: None,
            format: ArchiveFormat::RawBinary { executable: "cmake".to_owned() },
            bin_subdir: "bin".to_owned(),
            env: BTreeMap::from([("SETUP".to_owned(), "apt-get install -y cmake".to_owned())]),
        });
        assert!(matches!(bad_manifest.validate(), Err(ToolchainError::ForbiddenPackageManager(_))));
        bad_manifest.artifacts.clear();

        // Path traversal in zip archive is rejected before writing (both `/` and `\`).
        for evil_name in ["../escape.txt", r"..\escape.txt", "/abs.txt", r"C:\evil.exe"] {
            let evil_zip = make_zip(&[(evil_name, b"nope")])?;
            let tmp = tempfile::tempdir()?;
            let err = extract_atomically(&evil_zip, &ArchiveFormat::Zip, "", &tmp.path().join("out"), &"b".repeat(64));
            assert!(matches!(err, Err(ToolchainError::InvalidArchive(_))), "expected refusal for `{evil_name}`, got {err:?}");
            assert!(!tmp.path().join("escape.txt").exists());
        }

        // Cross-OS Windows backslash paths in ZIP extract cleanly without failing on Unix.
        let win_zip = make_zip(&[(r"bin\uv.exe", b"MZ-win")])?;
        let tmp_win = tempfile::tempdir()?;
        extract_atomically(&win_zip, &ArchiveFormat::Zip, "bin", &tmp_win.path().join("out"), &"c".repeat(64))?;
        assert!(tmp_win.path().join("out").join("bin").join("uv.exe").is_file());

        // Standard `tar -czf tool.tar.gz -C stage .` emits `"./"` root dir entry + `"./bin/tool"`.
        let mut dot_gz = GzEncoder::new(Vec::new(), Compression::default());
        {
            let mut builder = tar::Builder::new(&mut dot_gz);
            let mut dir_hdr = tar::Header::new_gnu();
            dir_hdr.set_entry_type(tar::EntryType::Directory);
            dir_hdr.set_size(0);
            dir_hdr.set_mode(0o755);
            dir_hdr.set_cksum();
            builder.append_data(&mut dir_hdr, "./", std::io::empty())?;
            let mut file_hdr = tar::Header::new_gnu();
            file_hdr.set_size(2);
            file_hdr.set_mode(0o755);
            file_hdr.set_cksum();
            builder.append_data(&mut file_hdr, "./bin/tool", b"ok".as_slice())?;
            builder.finish()?;
        }
        let dot_tar = dot_gz.finish()?;
        extract_atomically(&dot_tar, &ArchiveFormat::TarGz, "bin", &tmp_win.path().join("dot-tar"), &"2".repeat(64))?;
        assert!(tmp_win.path().join("dot-tar").join("bin").join("tool").is_file());
        // Non-directory entry named "." / "./" must still fail closed.
        assert!(matches!(sanitize_archive_path_str("./", false), Err(ToolchainError::InvalidArchive(_))));
        assert_eq!(sanitize_archive_path_str("./", true)?, None);

        // Decompression-bomb limits: cumulative total bytes & entry count enforced in BOTH tar.gz and zip.
        let tight = ExtractLimits { max_file_bytes: 100, max_total_bytes: 150, max_entries: 3 };
        let two_files = [("a.txt", [b'x'; 90].as_slice()), ("b.txt", [b'y'; 90].as_slice())];
        let tmp_bomb = tempfile::tempdir()?;
        let tar_bomb = make_tar_gz(&two_files)?;
        let err = extract_atomically_with_limits(&tar_bomb, &ArchiveFormat::TarGz, "", &tmp_bomb.path().join("t"), &"d".repeat(64), tight);
        assert!(matches!(err, Err(ToolchainError::InvalidArchive(ref m)) if m.contains("limit")), "tar total bomb: {err:?}");
        let zip_bomb = make_zip(&two_files)?;
        let err = extract_atomically_with_limits(&zip_bomb, &ArchiveFormat::Zip, "", &tmp_bomb.path().join("z"), &"d".repeat(64), tight);
        assert!(matches!(err, Err(ToolchainError::InvalidArchive(ref m)) if m.contains("limit")), "zip total bomb: {err:?}");
        let many_zip = make_zip(&[("1", b"a"), ("2", b"a"), ("3", b"a"), ("4", b"a")])?;
        let err = extract_atomically_with_limits(&many_zip, &ArchiveFormat::Zip, "", &tmp_bomb.path().join("m"), &"d".repeat(64), tight);
        assert!(matches!(err, Err(ToolchainError::InvalidArchive(ref m)) if m.contains("entry count")), "zip entry bomb: {err:?}");

        // Special tar entries (FIFO) are rejected fail-closed.
        let mut fifo_gz = GzEncoder::new(Vec::new(), Compression::default());
        {
            let mut builder = tar::Builder::new(&mut fifo_gz);
            let mut hdr = tar::Header::new_gnu();
            hdr.set_entry_type(tar::EntryType::Fifo);
            hdr.set_size(0);
            hdr.set_mode(0o644);
            hdr.set_cksum();
            builder.append_data(&mut hdr, "pipe", std::io::empty())?;
            builder.finish()?;
        }
        let fifo_tar = fifo_gz.finish()?;
        let err = extract_atomically(&fifo_tar, &ArchiveFormat::TarGz, "", &tmp_bomb.path().join("fifo"), &"e".repeat(64));
        assert!(matches!(err, Err(ToolchainError::InvalidArchive(ref m)) if m.contains("special tar entry")), "fifo tar: {err:?}");

        // Non-destructive race: if target_dir already exists without matching marker, never delete it.
        let race_dir = tmp_bomb.path().join("existing");
        std::fs::create_dir_all(&race_dir)?;
        std::fs::write(race_dir.join("sentinel.txt"), b"keep-me")?;
        let ok_zip = make_zip(&[("bin/tool", b"ok")])?;
        let race_err = extract_atomically(&ok_zip, &ArchiveFormat::Zip, "bin", &race_dir, &"f".repeat(64));
        assert!(race_err.is_err(), "must not overwrite unverified existing target_dir");
        assert!(race_dir.join("sentinel.txt").is_file(), "existing target_dir contents must stay intact");

        // RawBinary respects custom bin_subdir (and defaults empty bin_subdir to `bin`).
        let raw_dir = tmp_bomb.path().join("raw-custom");
        extract_atomically(b"#!/bin/sh\n", &ArchiveFormat::RawBinary { executable: "zig".to_owned() }, "tools/bin", &raw_dir, &"1".repeat(64))?;
        assert!(raw_dir.join("tools").join("bin").join("zig").is_file());

        // Artifact URL validation: allows legit https URLs even with "homebrew", rejects non-https.
        validate_artifact_url("https://github.com/homebrew/portable-ruby/releases/download/v1.tar.gz")?;
        assert!(matches!(validate_artifact_url("http://insecure.example/tool.tgz"), Err(ToolchainError::InvalidPin(_))));

        // Order-independent deterministic toolchain_digest.
        let d1 = compute_toolchain_digest(TargetPlatform::DarwinArm64, &[("rust", "1.85.0", &"a".repeat(64)), ("pnpm", "9.12.0", &"b".repeat(64))]);
        let d2 = compute_toolchain_digest(TargetPlatform::DarwinArm64, &[("pnpm", "9.12.0", &"B".repeat(64)), ("rust", "1.85.0", &"A".repeat(64))]);
        let d3 = compute_toolchain_digest(TargetPlatform::LinuxAmd64, &[("rust", "1.85.0", &"a".repeat(64)), ("pnpm", "9.12.0", &"b".repeat(64))]);
        assert_eq!(d1, d2);
        assert_ne!(d1, d3);
        Ok(())
    }
}
