//! Pure deterministic multi-root polyglot project detector (AD-3, CI-W1-B).
//!
//! Scans a bounded-depth, `.gitignore`-filtered repository [`Snapshot`] with zero disk, clock,
//! network, or random I/O, discovering **all** nested subprojects simultaneously across 9
//! ecosystems (Rust, JS/TS, Python, Go, JVM, C/C++/Zig, .NET, Swift/Xcode, Dockerfiles) and
//! version managers (`.mise.toml`, `flake.nix`, `.tool-versions`, `rust-toolchain.toml`,
//! `.nvmrc`/`.node-version`, `.python-version`, etc.).
//!
//! Emits a canonical [`DetectedPlan`] with:
//! - 5-target cross-OS matrix (`linux/amd64`, `linux/arm64`, `darwin/arm64`, `windows/amd64`,
//!   `windows/arm64`), explicitly rejecting Intel macOS (`darwin/amd64` / `x86_64-apple-darwin`),
//!   and zero distro-specific host package-manager commands (`apt-get`/`pacman`/`dnf`/`brew`).
//! - Detector-local [`CowVolumeSpec`]s (decoupled from concurrent `work::ops` edits).
//! - Isolated per-subproject input globs & affected calculation.
//! - Explainability metadata ([`DetectedPlan::explain`]) for `kiln plan --explain`.
//! - Idiomatic `.kiln/ci.yaml` synthesis ([`scaffold_yaml`]).

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub mod ecosystems;
pub mod ignore;
pub mod platform;
pub mod snapshot;
pub mod toolchains;
pub mod yaml;

#[cfg(test)]
mod tests;

pub use ecosystems::{Ecosystem, ToolKind};
pub use ignore::{DEFAULT_SKIP_DIRS, GitIgnoreSet, VENDOR_DIRS};
pub use platform::{FORBIDDEN_DISTRO_PKG_MANAGERS, RuntimeKind, StepCommand, StepKind, TargetPlatform, TargetSpec, UnsupportedTarget};
pub use snapshot::Snapshot;
pub use toolchains::{ToolchainPin, VersionManager};
pub use yaml::{ScaffoldDialect, ScaffoldOptions, scaffold_yaml, scaffold_yaml_with};

use ecosystems::{ScanContext, detect_all};
use ignore::{default_skip_segment, glob_match, is_vendored_path};
use snapshot::{dir_depth, normalize_path, path_dir};
use toolchains::scan_toolchains;

/// Default maximum directory depth scanned from the repository root (`0` = root only).
pub const DEFAULT_MAX_DEPTH: usize = 8;

/// Promotion semantics for a detector-local Tier-2 CoW cache volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CowPromoteMode {
    /// Append-only union merge (registry/package download caches).
    AppendUnion,
    /// Compare-and-swap last-writer-wins on exit 0 (build artifact directories).
    CasLww,
}

/// Detector-local CoW cache volume specification (decoupled from `work::ops` / `work::cow`
/// so Wave 1 lanes stay pairwise disjoint; mapped onto CoW bindings by Wave 2 `ci/load.rs`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CowVolumeSpec {
    /// Stable cache identifier within the subproject (e.g. `"cargo-target"`, `"pnpm-store"`).
    pub cache_id: String,
    /// Mount path relative to workspace root or env-anchored (e.g. `"ui/node_modules"`, `"$CARGO_HOME/registry"`).
    pub mount_path: String,
    /// Deterministic lane key (e.g. `"rust:root"`, `"pnpm:ui"`).
    pub lane: String,
    /// Deterministic toolchain digest for CoW key isolation.
    pub toolchain_digest: String,
    /// Promotion mode on trusted exit-0 completion.
    pub promote: CowPromoteMode,
    /// Lockfile/manifest paths keying this volume.
    pub key_files: Vec<String>,
}

/// One workspace member rolled up beneath a parent [`Subproject`] root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceMember {
    pub name: String,
    pub dir: String,
    pub manifest: String,
}

/// One detected subproject root in a repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subproject {
    /// Deterministic, YAML-safe job identifier (unique within [`DetectedPlan`]).
    pub id: String,
    /// Human-readable display name.
    pub name: String,
    /// Subproject directory relative to repository root (`""` for repo root).
    pub root_dir: String,
    pub ecosystem: Ecosystem,
    pub tool: ToolKind,
    /// Primary manifest path (e.g. `"Cargo.toml"`, `"ui/package.json"`).
    pub manifest: String,
    /// Lockfiles scoped strictly to this subproject root.
    pub lockfiles: Vec<String>,
    /// Workspace members owned by this root.
    pub members: Vec<WorkspaceMember>,
    /// Isolated affected input globs (including `!child/**` exclusions for nested sibling roots).
    pub input_globs: Vec<String>,
    /// Effective toolchain pins in scope for this subproject.
    pub toolchains: Vec<ToolchainPin>,
    /// Deterministic 16-hex digest over `tool` + `toolchains`.
    pub toolchain_digest: String,
    /// Deterministic cache key expression.
    pub cache_key: String,
    /// Detector-local CoW cache volume specs.
    pub cow_volumes: Vec<CowVolumeSpec>,
    /// Tools required on the runner (`["cargo"]`, `["node", "pnpm"]`, etc.).
    pub required_tools: Vec<String>,
    /// Per-target execution specifications across supported targets.
    pub targets: Vec<TargetSpec>,
    /// Explainability rationale (shown by `kiln plan --explain`).
    pub reasons: Vec<String>,
}

/// Why a candidate path was pruned during scanning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "kebab-case")]
pub enum PruneReason {
    GitIgnored,
    MaxDepth { depth: usize, limit: usize },
    DefaultSkipDir { segment: String },
    Vendored,
    WorkspaceMemberOf { parent_root: String },
}

/// Record of a path skipped during detection (for `kiln plan --explain`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrunedEntry {
    pub path: String,
    pub reason: PruneReason,
}

/// Configuration for [`detect`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectOptions {
    /// Maximum directory depth from repository root to scan (`DEFAULT_MAX_DEPTH` = 8).
    pub max_depth: usize,
    /// Default branch for scaffolded triggers (`"main"`).
    pub default_branch: String,
    /// Validated subset of the 5 supported target platforms.
    pub targets: Vec<TargetPlatform>,
    /// Whether to apply `.gitignore` files present in the snapshot (default: `true`).
    pub respect_gitignore: bool,
    /// Whether to scan `vendor/` and `third_party/` trees (default: `false`).
    pub include_vendored: bool,
}

impl Default for DetectOptions {
    fn default() -> Self {
        Self {
            max_depth: DEFAULT_MAX_DEPTH,
            default_branch: "main".to_owned(),
            targets: TargetPlatform::ALL.to_vec(),
            respect_gitignore: true,
            include_vendored: false,
        }
    }
}

impl DetectOptions {
    /// Builds [`DetectOptions`] from raw target strings, rejecting Intel macOS (`darwin/amd64`,
    /// `x86_64-apple-darwin`) with [`UnsupportedTarget::IntelMacOs`].
    pub fn with_target_strings(raw_targets: &[&str]) -> Result<Self, DetectError> {
        if raw_targets.is_empty() {
            return Err(DetectError::EmptyTargets);
        }
        let mut parsed = Vec::with_capacity(raw_targets.len());
        for raw in raw_targets {
            let t = TargetPlatform::parse(raw)?;
            if !parsed.contains(&t) {
                parsed.push(t);
            }
        }
        Ok(Self { targets: parsed, ..Self::default() })
    }
}

/// Error returned by [`detect`] when options specify unsupported or empty targets.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DetectError {
    #[error(transparent)]
    UnsupportedTarget(#[from] UnsupportedTarget),
    #[error("at least one supported target platform must be specified")]
    EmptyTargets,
}

/// Canonical deterministic detection output for a repository snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedPlan {
    pub default_branch: String,
    pub targets: Vec<TargetPlatform>,
    pub subprojects: Vec<Subproject>,
    pub toolchains: Vec<ToolchainPin>,
    pub pruned: Vec<PrunedEntry>,
    pub notes: Vec<String>,
}

/// Runs pure deterministic multi-root polyglot detection over `snapshot` with `options`.
pub fn detect(snapshot: &Snapshot, options: &DetectOptions) -> Result<DetectedPlan, DetectError> {
    if options.targets.is_empty() {
        return Err(DetectError::EmptyTargets);
    }

    let gitignore = if options.respect_gitignore {
        GitIgnoreSet::from_snapshot(snapshot)
    } else {
        GitIgnoreSet::default()
    };

    let mut filtered_paths = Vec::new();
    let mut pruned = Vec::new();

    for path in snapshot.paths() {
        if let Some(seg) = default_skip_segment(path) {
            pruned.push(PrunedEntry {
                path: path.to_owned(),
                reason: PruneReason::DefaultSkipDir { segment: seg.to_owned() },
            });
            continue;
        }
        if !options.include_vendored && is_vendored_path(path) {
            pruned.push(PrunedEntry { path: path.to_owned(), reason: PruneReason::Vendored });
            continue;
        }
        let depth = dir_depth(path_dir(path));
        if depth > options.max_depth {
            pruned.push(PrunedEntry {
                path: path.to_owned(),
                reason: PruneReason::MaxDepth { depth, limit: options.max_depth },
            });
            continue;
        }
        if options.respect_gitignore && gitignore.is_ignored(path) {
            pruned.push(PrunedEntry { path: path.to_owned(), reason: PruneReason::GitIgnored });
            continue;
        }
        filtered_paths.push(path.to_owned());
    }

    let toolchains = scan_toolchains(snapshot, &filtered_paths);

    let mut ctx = ScanContext {
        snapshot,
        paths: &filtered_paths,
        toolchains: &toolchains,
        targets: &options.targets,
        pruned: &mut pruned,
    };
    let subprojects = detect_all(&mut ctx);

    let mut notes = Vec::new();
    notes.push(format!(
        "scanned {} files (max_depth={}, gitignore={}) across {} target(s): {}",
        filtered_paths.len(),
        options.max_depth,
        options.respect_gitignore,
        options.targets.len(),
        options.targets.iter().map(|t| t.oci_slug()).collect::<Vec<_>>().join(", ")
    ));
    notes.push("Intel macOS (darwin/amd64) is explicitly unsupported (AD-3); zero distro package managers emitted".to_owned());
    if !toolchains.is_empty() {
        let pin_summary: Vec<String> = toolchains.iter().map(|p| format!("{}={} ({})", p.tool, p.version, p.source_file)).collect();
        notes.push(format!("discovered {} toolchain pin(s): {}", toolchains.len(), pin_summary.join(", ")));
    }
    if subprojects.is_empty() {
        notes.push("no supported ecosystem manifests found; scaffold will emit a minimal placeholder job".to_owned());
    } else {
        notes.push(format!("discovered {} subproject root(s) simultaneously", subprojects.len()));
    }

    Ok(DetectedPlan {
        default_branch: options.default_branch.clone(),
        targets: options.targets.clone(),
        subprojects,
        toolchains,
        pruned,
        notes,
    })
}

/// Convenience helper for path-only callers (such as [`crate::scaffold`]) using default options.
pub fn detect_paths(paths: &[&str]) -> DetectedPlan {
    let snap = Snapshot::from_paths(paths.iter().copied());
    match detect(&snap, &DetectOptions::default()) {
        Ok(plan) => plan,
        Err(_) => DetectedPlan {
            default_branch: "main".to_owned(),
            targets: TargetPlatform::ALL.to_vec(),
            subprojects: Vec::new(),
            toolchains: Vec::new(),
            pruned: Vec::new(),
            notes: Vec::new(),
        },
    }
}

impl DetectedPlan {
    /// Returns the IDs of all subprojects affected by `changed_files` according to each
    /// subproject's isolated `input_globs` (including negative `!child/**` exclusions).
    pub fn affected_subprojects(&self, changed_files: &[String]) -> BTreeSet<String> {
        let mut hit = BTreeSet::new();
        for raw in changed_files {
            let Some(path) = normalize_path(raw) else { continue };
            for sub in &self.subprojects {
                if subproject_matches_path(sub, &path) {
                    hit.insert(sub.id.clone());
                }
            }
        }
        hit
    }

    /// Formats a deterministic human-readable plan explanation (used by `kiln plan --explain`).
    pub fn explain(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("Kiln Polyglot Plan ({} subproject(s))\n", self.subprojects.len()));
        out.push_str(&format!(
            "Targets ({}): {}\n",
            self.targets.len(),
            self.targets.iter().map(|t| t.oci_slug()).collect::<Vec<_>>().join(", ")
        ));
        if !self.toolchains.is_empty() {
            out.push_str("Toolchains:\n");
            for tc in &self.toolchains {
                let scope = if tc.scope_dir.is_empty() { "." } else { tc.scope_dir.as_str() };
                out.push_str(&format!("  - {}={} (from {}, scope `{}`)\n", tc.tool, tc.version, tc.source_file, scope));
            }
        }
        for sub in &self.subprojects {
            let root = if sub.root_dir.is_empty() { "." } else { sub.root_dir.as_str() };
            out.push_str(&format!(
                "Subproject `{}` [{} / {}] at `{}` (manifest `{}`)\n",
                sub.id,
                sub.ecosystem.as_str(),
                sub.tool.as_str(),
                root,
                sub.manifest
            ));
            out.push_str(&format!("  cache_key: {}\n", sub.cache_key));
            out.push_str(&format!("  toolchain_digest: {}\n", sub.toolchain_digest));
            if !sub.lockfiles.is_empty() {
                out.push_str(&format!("  lockfiles: {}\n", sub.lockfiles.join(", ")));
            }
            if !sub.members.is_empty() {
                let names: Vec<&str> = sub.members.iter().map(|m| m.name.as_str()).collect();
                out.push_str(&format!("  members ({}): {}\n", names.len(), names.join(", ")));
            }
            out.push_str(&format!(
                "  cow_volumes: {}\n",
                sub.cow_volumes
                    .iter()
                    .map(|v| format!("{}->{} ({:?})", v.cache_id, v.mount_path, v.promote))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            out.push_str(&format!(
                "  targets: {}\n",
                sub.targets
                    .iter()
                    .map(|t| format!("{} [{:?}, {}]", t.target.oci_slug(), t.runtime, t.cow_backend))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            for reason in &sub.reasons {
                out.push_str(&format!("  why: {reason}\n"));
            }
        }
        if !self.pruned.is_empty() {
            out.push_str(&format!("Pruned entries: {}\n", self.pruned.len()));
        }
        out
    }
}

fn subproject_matches_path(sub: &Subproject, path: &str) -> bool {
    let mut matched = false;
    for pattern in &sub.input_globs {
        if let Some(neg) = pattern.strip_prefix('!') {
            if glob_match(neg, path) {
                return false;
            }
        } else if glob_match(pattern, path) {
            matched = true;
        }
    }
    matched
}
