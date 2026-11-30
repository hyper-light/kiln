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
use std::path::{Component, Path, PathBuf};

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
            check_no_distro_pkg_managers(&art.url)?;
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
    let bin_dir = resolve_bin_dir(&install_dir, &art.bin_subdir);
    let toolchain_digest = compute_toolchain_digest(target, &[(&manifest.tool, &manifest.version, &expected_sha)]);

    // Reuse an already-verified local activation if its marker matches the exact pinned SHA-256.
    let marker = install_dir.join(READY_MARKER);
    if std::fs::read_to_string(&marker).is_ok_and(|s| s.trim().eq_ignore_ascii_case(&expected_sha)) {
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
    crate::rt::blocking(move || extract_atomically(&bytes, &format, &target_dir, &sha_for_marker))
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

fn resolve_bin_dir(install_dir: &Path, bin_subdir: &str) -> PathBuf {
    let trimmed = bin_subdir.trim();
    if trimmed.is_empty() || trimmed == "." {
        install_dir.to_path_buf()
    } else {
        install_dir.join(trimmed)
    }
}

fn extract_atomically(bytes: &[u8], format: &ArchiveFormat, target_dir: &Path, verified_sha: &str) -> Result<(), ToolchainError> {
    let parent = target_dir
        .parent()
        .ok_or_else(|| ToolchainError::Io("toolchain install dir has no parent".to_owned()))?;
    std::fs::create_dir_all(parent).map_err(|e| ToolchainError::Io(format!("creating {}: {e}", parent.display())))?;

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let name = target_dir.file_name().and_then(|n| n.to_str()).unwrap_or("tc");
    let staging = parent.join(format!(".{name}.{}.{nanos}", std::process::id()));
    std::fs::create_dir_all(&staging).map_err(|e| ToolchainError::Io(format!("creating staging {}: {e}", staging.display())))?;

    let res = (|| -> Result<(), ToolchainError> {
        match format {
            ArchiveFormat::TarGz => extract_tar_gz(bytes, &staging)?,
            ArchiveFormat::Zip => extract_zip(bytes, &staging)?,
            ArchiveFormat::RawBinary { executable } => extract_raw_binary(bytes, executable, &staging)?,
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

    if std::fs::rename(&staging, target_dir).is_ok() {
        return Ok(());
    }
    // Another concurrent activator may have placed the identical verified SHA already.
    if std::fs::read_to_string(target_dir.join(READY_MARKER))
        .is_ok_and(|s| s.trim().eq_ignore_ascii_case(verified_sha))
    {
        let _ = std::fs::remove_dir_all(&staging);
        return Ok(());
    }
    let _ = std::fs::remove_dir_all(target_dir);
    if let Err(e) = std::fs::rename(&staging, target_dir) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(ToolchainError::Io(format!("moving staging into {}: {e}", target_dir.display())));
    }
    Ok(())
}

fn extract_tar_gz(bytes: &[u8], dest: &Path) -> Result<(), ToolchainError> {
    let gz = flate2::read::GzDecoder::new(Cursor::new(bytes));
    let mut archive = tar::Archive::new(gz);
    let entries = archive.entries().map_err(|e| ToolchainError::InvalidArchive(format!("tar.gz header: {e}")))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| ToolchainError::InvalidArchive(format!("tar.gz entry: {e}")))?;
        let rel = entry.path().map_err(|e| ToolchainError::InvalidArchive(format!("tar.gz path: {e}")))?.into_owned();
        let safe_rel = sanitize_archive_path(&rel)?;
        let out_path = dest.join(&safe_rel);
        let entry_type = entry.header().entry_type();
        if entry_type.is_dir() {
            std::fs::create_dir_all(&out_path).map_err(|e| ToolchainError::Io(format!("mkdir {}: {e}", out_path.display())))?;
            continue;
        }
        if entry_type.is_symlink() || entry_type.is_hard_link() {
            return Err(ToolchainError::InvalidArchive(format!(
                "symlinks and hard links are refused in pinned toolchain archives: `{}`",
                rel.display()
            )));
        }
        if !entry_type.is_file() {
            continue;
        }
        let size = entry.header().size().map_err(|e| ToolchainError::InvalidArchive(format!("tar.gz size: {e}")))?;
        if size > MAX_EXTRACT_FILE_BYTES {
            return Err(ToolchainError::InvalidArchive(format!("entry `{}` exceeds max file size", rel.display())));
        }
        if let Some(p) = out_path.parent() {
            std::fs::create_dir_all(p).map_err(|e| ToolchainError::Io(format!("mkdir {}: {e}", p.display())))?;
        }
        let mut out = std::fs::File::create(&out_path).map_err(|e| ToolchainError::Io(format!("create {}: {e}", out_path.display())))?;
        std::io::copy(&mut entry, &mut out).map_err(|e| ToolchainError::Io(format!("extract {}: {e}", out_path.display())))?;
        #[cfg(unix)]
        if let Ok(mode) = entry.header().mode() {
            use std::os::unix::fs::PermissionsExt as _;
            let safe_mode = (mode & 0o755) | 0o600;
            let _ = std::fs::set_permissions(&out_path, std::fs::Permissions::from_mode(safe_mode));
        }
    }
    Ok(())
}

fn extract_zip(bytes: &[u8], dest: &Path) -> Result<(), ToolchainError> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
        .map_err(|e| ToolchainError::InvalidArchive(format!("zip header: {e}")))?;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| ToolchainError::InvalidArchive(format!("zip entry {i}: {e}")))?;
        let raw_name = entry
            .name()
            .map_err(|e| ToolchainError::InvalidArchive(format!("zip entry name {i}: {e}")))?
            .into_owned();
        if entry.is_symlink() {
            return Err(ToolchainError::InvalidArchive(format!("symlinks are refused in pinned toolchain archives: `{raw_name}`")));
        }
        let safe_rel = sanitize_archive_path(Path::new(&raw_name))?;
        let out_path = dest.join(&safe_rel);
        if entry.is_dir() {
            std::fs::create_dir_all(&out_path).map_err(|e| ToolchainError::Io(format!("mkdir {}: {e}", out_path.display())))?;
            continue;
        }
        if entry.size() > MAX_EXTRACT_FILE_BYTES {
            return Err(ToolchainError::InvalidArchive(format!("entry `{raw_name}` exceeds max file size")));
        }
        if let Some(p) = out_path.parent() {
            std::fs::create_dir_all(p).map_err(|e| ToolchainError::Io(format!("mkdir {}: {e}", p.display())))?;
        }
        let mut out = std::fs::File::create(&out_path).map_err(|e| ToolchainError::Io(format!("create {}: {e}", out_path.display())))?;
        let mut limited = (&mut entry).take(MAX_EXTRACT_FILE_BYTES.saturating_add(1));
        let written = std::io::copy(&mut limited, &mut out).map_err(|e| ToolchainError::Io(format!("extract {}: {e}", out_path.display())))?;
        if written > MAX_EXTRACT_FILE_BYTES {
            return Err(ToolchainError::InvalidArchive(format!("entry `{raw_name}` exceeded max extracted size")));
        }
        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            use std::os::unix::fs::PermissionsExt as _;
            let safe_mode = (mode & 0o755) | 0o600;
            let _ = std::fs::set_permissions(&out_path, std::fs::Permissions::from_mode(safe_mode));
        }
    }
    Ok(())
}

fn extract_raw_binary(bytes: &[u8], executable: &str, dest: &Path) -> Result<(), ToolchainError> {
    validate_executable_name(executable)?;
    let bin = dest.join("bin");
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

fn sanitize_archive_path(path: &Path) -> Result<PathBuf, ToolchainError> {
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                if s.contains('\\') || s.contains(':') {
                    return Err(ToolchainError::InvalidArchive(format!("unsafe path segment `{s}`")));
                }
                clean.push(seg);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(ToolchainError::InvalidArchive(format!("path traversal refused: `{}`", path.display())));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(ToolchainError::InvalidArchive("empty archive entry path".to_owned()));
    }
    Ok(clean)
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

fn check_no_distro_pkg_managers(text: &str) -> Result<(), ToolchainError> {
    let lower = text.to_ascii_lowercase();
    for forbidden in FORBIDDEN_DISTRO_PKG_MANAGERS {
        if lower.contains(forbidden) {
            return Err(ToolchainError::ForbiddenPackageManager(text.to_owned()));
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

        // Path traversal in zip archive is rejected before writing.
        let evil_zip = make_zip(&[("../escape.txt", b"nope")])?;
        let tmp = tempfile::tempdir()?;
        let err = extract_atomically(&evil_zip, &ArchiveFormat::Zip, &tmp.path().join("out"), &"b".repeat(64));
        assert!(matches!(err, Err(ToolchainError::InvalidArchive(ref msg)) if msg.contains("traversal")), "got {err:?}");
        assert!(!tmp.path().join("escape.txt").exists());

        // Order-independent deterministic toolchain_digest.
        let d1 = compute_toolchain_digest(TargetPlatform::DarwinArm64, &[("rust", "1.85.0", &"a".repeat(64)), ("pnpm", "9.12.0", &"b".repeat(64))]);
        let d2 = compute_toolchain_digest(TargetPlatform::DarwinArm64, &[("pnpm", "9.12.0", &"B".repeat(64)), ("rust", "1.85.0", &"A".repeat(64))]);
        let d3 = compute_toolchain_digest(TargetPlatform::LinuxAmd64, &[("rust", "1.85.0", &"a".repeat(64)), ("pnpm", "9.12.0", &"b".repeat(64))]);
        assert_eq!(d1, d2);
        assert_ne!(d1, d3);
        Ok(())
    }
}
