//! Pure deterministic multi-root detectors for all 9 ecosystems (AD-3, CI-W1-B).
//!
//! Every ecosystem detector scans the bounded-depth, `.gitignore`-filtered file list
//! simultaneously — never stopping after the first root match — so polyglot monorepos
//! (e.g. Rust + pnpm + uv + CMake + `.mise.toml`) discover all nested subprojects with
//! isolated input globs, CoW cache volumes, and 5-target native commands.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

use super::ignore::glob_match;
use super::platform::{StepCommand, StepKind, TargetPlatform, TargetSpec};
use super::snapshot::{Snapshot, dir_depth, is_under, join_file, join_rel, path_base, path_dir, strip_dir};
use super::toolchains::{ToolchainPin, compute_toolchain_digest, pins_for_subproject, toolchain_source_files};
use super::{CowPromoteMode, CowVolumeSpec, PruneReason, PrunedEntry, Subproject, WorkspaceMember};

/// The 9 first-class project ecosystems detected by Kiln CI (AD-3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Ecosystem {
    Rust,
    JavaScript,
    Python,
    Go,
    Jvm,
    Native,
    DotNet,
    Swift,
    Docker,
}

impl Ecosystem {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::JavaScript => "javascript",
            Self::Python => "python",
            Self::Go => "go",
            Self::Jvm => "jvm",
            Self::Native => "native",
            Self::DotNet => "dotnet",
            Self::Swift => "swift",
            Self::Docker => "docker",
        }
    }
}

/// Specific build tool or package manager within an [`Ecosystem`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolKind {
    Cargo,
    Npm,
    Pnpm,
    Yarn,
    Bun,
    Uv,
    Poetry,
    Pdm,
    Pip,
    Go,
    Gradle,
    Maven,
    CMake,
    Meson,
    Zig,
    DotNet,
    SwiftPm,
    Xcode,
    Docker,
}

impl ToolKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cargo => "cargo",
            Self::Npm => "npm",
            Self::Pnpm => "pnpm",
            Self::Yarn => "yarn",
            Self::Bun => "bun",
            Self::Uv => "uv",
            Self::Poetry => "poetry",
            Self::Pdm => "pdm",
            Self::Pip => "pip",
            Self::Go => "go",
            Self::Gradle => "gradle",
            Self::Maven => "maven",
            Self::CMake => "cmake",
            Self::Meson => "meson",
            Self::Zig => "zig",
            Self::DotNet => "dotnet",
            Self::SwiftPm => "swift",
            Self::Xcode => "xcodebuild",
            Self::Docker => "docker",
        }
    }

    pub fn relevant_toolchain_names(self) -> &'static [&'static str] {
        match self {
            Self::Cargo => &["rust", "mise"],
            Self::Npm => &["node", "npm", "mise"],
            Self::Pnpm => &["node", "pnpm", "mise"],
            Self::Yarn => &["node", "yarn", "mise"],
            Self::Bun => &["bun", "node", "mise"],
            Self::Uv => &["python", "uv", "mise"],
            Self::Poetry => &["python", "poetry", "mise"],
            Self::Pdm => &["python", "pdm", "mise"],
            Self::Pip => &["python", "mise"],
            Self::Go => &["go", "mise"],
            Self::Gradle => &["java", "gradle", "mise"],
            Self::Maven => &["java", "maven", "mise"],
            Self::CMake => &["cmake", "ninja", "mise"],
            Self::Meson => &["meson", "ninja", "python", "mise"],
            Self::Zig => &["zig", "mise"],
            Self::DotNet => &["dotnet", "mise"],
            Self::SwiftPm | Self::Xcode => &["swift", "mise"],
            Self::Docker => &["docker", "mise"],
        }
    }

    pub fn required_runner_tools(self) -> Vec<String> {
        match self {
            Self::Cargo => vec!["cargo".to_owned()],
            Self::Npm => vec!["node".to_owned(), "npm".to_owned()],
            Self::Pnpm => vec!["node".to_owned(), "pnpm".to_owned()],
            Self::Yarn => vec!["node".to_owned(), "yarn".to_owned()],
            Self::Bun => vec!["bun".to_owned()],
            Self::Uv => vec!["uv".to_owned()],
            Self::Poetry => vec!["python".to_owned(), "poetry".to_owned()],
            Self::Pdm => vec!["python".to_owned(), "pdm".to_owned()],
            Self::Pip => vec!["python".to_owned()],
            Self::Go => vec!["go".to_owned()],
            Self::Gradle => vec!["java".to_owned()],
            Self::Maven => vec!["java".to_owned()],
            Self::CMake => vec!["cmake".to_owned()],
            Self::Meson => vec!["meson".to_owned()],
            Self::Zig => vec!["zig".to_owned()],
            Self::DotNet => vec!["dotnet".to_owned()],
            Self::SwiftPm => vec!["swift".to_owned()],
            Self::Xcode => vec!["xcodebuild".to_owned()],
            Self::Docker => vec!["docker".to_owned()],
        }
    }
}

/// Shared scan context passed into every ecosystem detector.
pub struct ScanContext<'a> {
    pub snapshot: &'a Snapshot,
    pub paths: &'a [String],
    pub toolchains: &'a [ToolchainPin],
    pub targets: &'a [TargetPlatform],
    pub pruned: &'a mut Vec<PrunedEntry>,
}

/// Runs all 9 ecosystem detectors simultaneously and returns all discovered subprojects,
/// with isolated input globs and unique deterministic job IDs.
pub fn detect_all(ctx: &mut ScanContext<'_>) -> Vec<Subproject> {
    let mut subprojects = Vec::new();
    detect_rust(ctx, &mut subprojects);
    detect_javascript(ctx, &mut subprojects);
    detect_python(ctx, &mut subprojects);
    detect_go(ctx, &mut subprojects);
    detect_jvm(ctx, &mut subprojects);
    detect_native(ctx, &mut subprojects);
    detect_dotnet(ctx, &mut subprojects);
    detect_swift(ctx, &mut subprojects);
    detect_docker(ctx, &mut subprojects);

    subprojects.sort_by(|a, b| {
        dir_depth(&a.root_dir)
            .cmp(&dir_depth(&b.root_dir))
            .then_with(|| a.root_dir.cmp(&b.root_dir))
            .then_with(|| a.ecosystem.cmp(&b.ecosystem))
            .then_with(|| a.tool.cmp(&b.tool))
            .then_with(|| a.manifest.cmp(&b.manifest))
    });

    assign_unique_ids(&mut subprojects);
    isolate_root_input_globs(&mut subprojects);
    subprojects
}

// ------------------------------------------------------------------ 1. Rust

fn detect_rust(ctx: &mut ScanContext<'_>, out: &mut Vec<Subproject>) {
    let mut cargo_paths: Vec<String> = ctx.paths.iter().filter(|p| path_base(p) == "Cargo.toml").cloned().collect();
    cargo_paths.sort_by(|a, b| dir_depth(path_dir(a)).cmp(&dir_depth(path_dir(b))).then_with(|| a.cmp(b)));

    let all_cargo_dirs: Vec<String> = cargo_paths.iter().map(|p| path_dir(p).to_owned()).collect();
    let mut claimed: BTreeMap<String, String> = BTreeMap::new();

    for manifest_path in &cargo_paths {
        let dir = path_dir(manifest_path).to_owned();
        if let Some(parent_root) = claimed.get(&dir) {
            ctx.pruned.push(PrunedEntry {
                path: manifest_path.clone(),
                reason: PruneReason::WorkspaceMemberOf { parent_root: parent_root.clone() },
            });
            continue;
        }

        let doc = ctx.snapshot.file(manifest_path).and_then(|t| t.parse::<toml::Table>().ok());
        let mut members = Vec::new();
        let mut reasons = vec![format!("detected Rust manifest `{manifest_path}`")];

        if let Some(ws) = doc.as_ref().and_then(|d| d.get("workspace")).and_then(toml::Value::as_table) {
            reasons.push("Cargo workspace root".to_owned());
            let member_patterns = toml_string_list(ws.get("members"));
            let exclude_patterns = toml_string_list(ws.get("exclude"));
            let is_excluded = |rel: &str| {
                exclude_patterns.iter().any(|e| {
                    let norm = e.trim_start_matches("./").trim_end_matches('/');
                    is_under(norm, rel) || glob_match(e, rel)
                })
            };
            for candidate_dir in &all_cargo_dirs {
                if candidate_dir == &dir {
                    continue;
                }
                let Some(rel) = strip_dir(&dir, candidate_dir) else { continue };
                if rel.is_empty() {
                    continue;
                }
                let matched = member_patterns.iter().any(|pat| {
                    let norm = pat.trim_start_matches("./").trim_end_matches('/');
                    norm == rel || glob_match(pat, rel)
                });
                if matched && !is_excluded(rel) {
                    claimed.insert(candidate_dir.clone(), manifest_path.clone());
                    let m_manifest = join_file(candidate_dir, "Cargo.toml");
                    let m_name = ctx
                        .snapshot
                        .file(&m_manifest)
                        .and_then(|t| t.parse::<toml::Table>().ok())
                        .and_then(|d| d.get("package")?.get("name")?.as_str().map(str::to_owned))
                        .unwrap_or_else(|| path_base(candidate_dir).to_owned());
                    members.push(WorkspaceMember { name: m_name, dir: candidate_dir.clone(), manifest: m_manifest });
                }
            }
        }

        let pkg_name = doc
            .as_ref()
            .and_then(|d| d.get("package")?.get("name")?.as_str().map(str::to_owned))
            .unwrap_or_else(|| default_display_name(&dir, "rust"));

        let mut lockfiles = Vec::new();
        let lock_path = join_file(&dir, "Cargo.lock");
        if ctx.snapshot.exists(&lock_path) {
            lockfiles.push(lock_path);
        }

        let pins = pins_for_subproject(ctx.toolchains, &dir, ToolKind::Cargo.relevant_toolchain_names());
        let tc_digest = compute_toolchain_digest("cargo", &pins);
        let lane = lane_id("rust", &dir);

        let (build_cmd, test_cmd) = if !lockfiles.is_empty() {
            ("cargo build --locked", "cargo test --locked")
        } else {
            ("cargo build", "cargo test")
        };
        let commands = vec![
            step("Build", build_cmd, StepKind::Build),
            step("Test", test_cmd, StepKind::Test),
        ];
        let target_specs = build_target_specs(ctx.targets, |_| commands.clone());

        let mut key_files = lockfiles.clone();
        if key_files.is_empty() {
            key_files.push(manifest_path.clone());
        }
        let cow_volumes = vec![
            CowVolumeSpec {
                cache_id: "cargo-registry".to_owned(),
                mount_path: "$CARGO_HOME/registry".to_owned(),
                lane: lane.clone(),
                toolchain_digest: tc_digest.clone(),
                promote: CowPromoteMode::AppendUnion,
                key_files: key_files.clone(),
            },
            CowVolumeSpec {
                cache_id: "cargo-git".to_owned(),
                mount_path: "$CARGO_HOME/git".to_owned(),
                lane: lane.clone(),
                toolchain_digest: tc_digest.clone(),
                promote: CowPromoteMode::AppendUnion,
                key_files: key_files.clone(),
            },
            CowVolumeSpec {
                cache_id: "cargo-target".to_owned(),
                mount_path: join_file(&dir, "target"),
                lane: lane.clone(),
                toolchain_digest: tc_digest.clone(),
                promote: CowPromoteMode::CasLww,
                key_files: key_files.clone(),
            },
        ];

        let mut input_globs = base_input_globs(&dir, manifest_path, &lockfiles, &pins);
        if dir.is_empty() && !members.is_empty() && doc.as_ref().is_none_or(|d| !d.contains_key("package")) {
            // Virtual root workspace: scope strictly to Cargo.toml, Cargo.lock, toolchain files, and member dirs.
            input_globs.clear();
            input_globs.push(manifest_path.clone());
            input_globs.extend(lockfiles.iter().cloned());
            input_globs.extend(toolchain_source_files(&pins));
            for m in &members {
                input_globs.push(format!("{}/**", m.dir));
            }
            dedup_sorted(&mut input_globs);
        }

        let cache_key = make_cache_key("cargo", &dir, &tc_digest, &key_files);
        out.push(Subproject {
            id: String::new(),
            name: pkg_name,
            root_dir: dir,
            ecosystem: Ecosystem::Rust,
            tool: ToolKind::Cargo,
            manifest: manifest_path.clone(),
            lockfiles,
            members,
            input_globs,
            toolchains: pins,
            toolchain_digest: tc_digest,
            cache_key,
            cow_volumes,
            required_tools: ToolKind::Cargo.required_runner_tools(),
            targets: target_specs,
            reasons,
        });
    }
}

// ------------------------------------------------------------------ 2. JS/TS

fn detect_javascript(ctx: &mut ScanContext<'_>, out: &mut Vec<Subproject>) {
    let mut pkg_dirs: BTreeSet<String> = BTreeSet::new();
    for p in ctx.paths {
        if matches!(path_base(p), "package.json" | "pnpm-workspace.yaml") {
            pkg_dirs.insert(path_dir(p).to_owned());
        }
    }
    let mut sorted_dirs: Vec<String> = pkg_dirs.into_iter().collect();
    sorted_dirs.sort_by(|a, b| dir_depth(a).cmp(&dir_depth(b)).then_with(|| a.cmp(b)));

    let mut claimed: BTreeMap<String, String> = BTreeMap::new();

    for dir in &sorted_dirs {
        let pkg_path = join_file(dir, "package.json");
        let pnpm_ws_path = join_file(dir, "pnpm-workspace.yaml");
        let manifest_path = if ctx.snapshot.exists(&pkg_path) { pkg_path.clone() } else { pnpm_ws_path.clone() };

        if let Some(parent_root) = claimed.get(dir) {
            ctx.pruned.push(PrunedEntry {
                path: manifest_path,
                reason: PruneReason::WorkspaceMemberOf { parent_root: parent_root.clone() },
            });
            continue;
        }

        let pkg_doc: Option<Json> = ctx.snapshot.file(&pkg_path).and_then(|t| serde_json::from_str(t).ok());
        let pnpm_ws_doc: Option<Json> = ctx.snapshot.file(&pnpm_ws_path).and_then(|t| serde_yaml::from_str(t).ok());

        let (tool, pm_reason) = detect_js_manager(ctx.snapshot, dir, pkg_doc.as_ref());
        let mut reasons = vec![format!("detected JS/TS manifest `{manifest_path}`"), pm_reason];

        // Collect workspace patterns from `package.json` `workspaces` and `pnpm-workspace.yaml` `packages`.
        let mut ws_patterns: Vec<String> = Vec::new();
        if let Some(ws) = pkg_doc.as_ref().and_then(|d| d.get("workspaces")) {
            ws_patterns.extend(json_string_list(ws.get("packages").or(Some(ws))));
        }
        if let Some(pkgs) = pnpm_ws_doc.as_ref().and_then(|d| d.get("packages")) {
            ws_patterns.extend(json_string_list(Some(pkgs)));
        }

        let mut members = Vec::new();
        if !ws_patterns.is_empty() {
            reasons.push(format!("{} workspace root", tool.as_str()));
            let (excludes, includes): (Vec<&String>, Vec<&String>) = ws_patterns.iter().partition(|p| p.starts_with('!'));
            for cand in &sorted_dirs {
                if cand == dir {
                    continue;
                }
                let Some(rel) = strip_dir(dir, cand) else { continue };
                if rel.is_empty() {
                    continue;
                }
                let inc = includes.iter().any(|p| glob_match(p, rel));
                let exc = excludes.iter().any(|p| glob_match(p.trim_start_matches('!'), rel));
                if inc && !exc {
                    claimed.insert(cand.clone(), manifest_path.clone());
                    let m_manifest = join_file(cand, "package.json");
                    let m_name = ctx
                        .snapshot
                        .file(&m_manifest)
                        .and_then(|t| serde_json::from_str::<Json>(t).ok())
                        .and_then(|d| d.get("name")?.as_str().filter(|s| !s.is_empty()).map(str::to_owned))
                        .unwrap_or_else(|| path_base(cand).to_owned());
                    members.push(WorkspaceMember { name: m_name, dir: cand.clone(), manifest: m_manifest });
                }
            }
        }

        let mut lockfiles = Vec::new();
        for lf in ["pnpm-lock.yaml", "pnpm-workspace.yaml", "package-lock.json", "npm-shrinkwrap.json", "yarn.lock", "bun.lock", "bun.lockb"] {
            let candidate = join_file(dir, lf);
            if ctx.snapshot.exists(&candidate) {
                lockfiles.push(candidate);
            }
        }

        let pins = pins_for_subproject(ctx.toolchains, dir, tool.relevant_toolchain_names());
        let tc_digest = compute_toolchain_digest(tool.as_str(), &pins);
        let lane = lane_id(tool.as_str(), dir);

        let commands = js_commands(ctx.snapshot, dir, tool, pkg_doc.as_ref());
        let target_specs = build_target_specs(ctx.targets, |_| commands.clone());

        let mut key_files = lockfiles.clone();
        if key_files.is_empty() {
            key_files.push(manifest_path.clone());
        }
        let store_mount = match tool {
            ToolKind::Pnpm => "$PNPM_HOME/store".to_owned(),
            ToolKind::Yarn => "$YARN_CACHE_FOLDER".to_owned(),
            ToolKind::Bun => "$BUN_INSTALL_CACHE_DIR".to_owned(),
            _ => "$NPM_CONFIG_CACHE".to_owned(),
        };
        let cow_volumes = vec![
            CowVolumeSpec {
                cache_id: format!("{}-store", tool.as_str()),
                mount_path: store_mount,
                lane: lane.clone(),
                toolchain_digest: tc_digest.clone(),
                promote: CowPromoteMode::AppendUnion,
                key_files: key_files.clone(),
            },
            CowVolumeSpec {
                cache_id: "node-modules".to_owned(),
                mount_path: join_file(dir, "node_modules"),
                lane: lane.clone(),
                toolchain_digest: tc_digest.clone(),
                promote: CowPromoteMode::CasLww,
                key_files: key_files.clone(),
            },
        ];

        let pkg_name = pkg_doc
            .as_ref()
            .and_then(|d| d.get("name")?.as_str().filter(|s| !s.is_empty()).map(str::to_owned))
            .unwrap_or_else(|| default_display_name(dir, tool.as_str()));

        let input_globs = base_input_globs(dir, &manifest_path, &lockfiles, &pins);
        let cache_key = make_cache_key(tool.as_str(), dir, &tc_digest, &key_files);

        out.push(Subproject {
            id: String::new(),
            name: pkg_name,
            root_dir: dir.clone(),
            ecosystem: Ecosystem::JavaScript,
            tool,
            manifest: manifest_path,
            lockfiles,
            members,
            input_globs,
            toolchains: pins,
            toolchain_digest: tc_digest,
            cache_key,
            cow_volumes,
            required_tools: tool.required_runner_tools(),
            targets: target_specs,
            reasons,
        });
    }
}

fn detect_js_manager(snapshot: &Snapshot, dir: &str, pkg: Option<&Json>) -> (ToolKind, String) {
    if let Some(pm) = pkg.and_then(|d| d.get("packageManager")).and_then(Json::as_str) {
        let lower = pm.trim().to_ascii_lowercase();
        if lower.starts_with("pnpm@") || lower == "pnpm" {
            return (ToolKind::Pnpm, format!("selected pnpm from `packageManager: {pm}`"));
        }
        if lower.starts_with("yarn@") || lower == "yarn" {
            return (ToolKind::Yarn, format!("selected yarn from `packageManager: {pm}`"));
        }
        if lower.starts_with("bun@") || lower == "bun" {
            return (ToolKind::Bun, format!("selected bun from `packageManager: {pm}`"));
        }
        if lower.starts_with("npm@") || lower == "npm" {
            return (ToolKind::Npm, format!("selected npm from `packageManager: {pm}`"));
        }
    }
    if snapshot.has_in_dir(dir, "pnpm-lock.yaml") || snapshot.has_in_dir(dir, "pnpm-workspace.yaml") {
        return (ToolKind::Pnpm, "selected pnpm from pnpm lockfile/workspace".to_owned());
    }
    if snapshot.has_in_dir(dir, "bun.lock") || snapshot.has_in_dir(dir, "bun.lockb") {
        return (ToolKind::Bun, "selected bun from bun lockfile".to_owned());
    }
    if snapshot.has_in_dir(dir, "yarn.lock") || snapshot.has_in_dir(dir, ".yarnrc.yml") {
        return (ToolKind::Yarn, "selected yarn from yarn lockfile/config".to_owned());
    }
    if snapshot.has_in_dir(dir, "package-lock.json") || snapshot.has_in_dir(dir, "npm-shrinkwrap.json") {
        return (ToolKind::Npm, "selected npm from package-lock.json".to_owned());
    }
    (ToolKind::Npm, "defaulted to npm (no alternative JS lockfile found)".to_owned())
}

fn js_commands(snapshot: &Snapshot, dir: &str, tool: ToolKind, pkg: Option<&Json>) -> Vec<StepCommand> {
    let mut cmds = Vec::new();
    let install_cmd = match tool {
        ToolKind::Pnpm => {
            if snapshot.has_in_dir(dir, "pnpm-lock.yaml") {
                "pnpm install --frozen-lockfile"
            } else {
                "pnpm install"
            }
        }
        ToolKind::Yarn => {
            let is_berry = snapshot.has_in_dir(dir, ".yarnrc.yml")
                || pkg
                    .and_then(|d| d.get("packageManager"))
                    .and_then(Json::as_str)
                    .is_some_and(|pm| pm.starts_with("yarn@2") || pm.starts_with("yarn@3") || pm.starts_with("yarn@4"));
            if is_berry {
                "yarn install --immutable"
            } else if snapshot.has_in_dir(dir, "yarn.lock") {
                "yarn install --frozen-lockfile"
            } else {
                "yarn install"
            }
        }
        ToolKind::Bun => {
            if snapshot.has_in_dir(dir, "bun.lock") || snapshot.has_in_dir(dir, "bun.lockb") {
                "bun install --frozen-lockfile"
            } else {
                "bun install"
            }
        }
        _ => {
            if snapshot.has_in_dir(dir, "package-lock.json") || snapshot.has_in_dir(dir, "npm-shrinkwrap.json") {
                "npm ci"
            } else {
                "npm install"
            }
        }
    };
    cmds.push(step("Install dependencies", install_cmd, StepKind::Install));

    let pm = tool.as_str();
    let scripts = pkg.and_then(|d| d.get("scripts")).and_then(Json::as_object);
    if let Some(scripts) = scripts {
        let mut added = false;
        if scripts.contains_key("typecheck") {
            cmds.push(step("Typecheck", &format!("{pm} run typecheck"), StepKind::Lint));
            added = true;
        }
        if scripts.contains_key("lint") {
            cmds.push(step("Lint", &format!("{pm} run lint"), StepKind::Lint));
            added = true;
        }
        if scripts.contains_key("build") {
            cmds.push(step("Build", &format!("{pm} run build"), StepKind::Build));
            added = true;
        }
        if scripts.contains_key("test:ci") {
            cmds.push(step("Test", &format!("{pm} run test:ci"), StepKind::Test));
            added = true;
        } else if scripts.contains_key("test") {
            cmds.push(step("Test", &format!("{pm} test"), StepKind::Test));
            added = true;
        }
        if !added {
            cmds.push(step("Test", &format!("{pm} test"), StepKind::Test));
        }
    } else {
        cmds.push(step("Test", &format!("{pm} test"), StepKind::Test));
    }
    cmds
}

// ------------------------------------------------------------------ 3. Python

fn detect_python(ctx: &mut ScanContext<'_>, out: &mut Vec<Subproject>) {
    let mut py_dirs: BTreeMap<String, String> = BTreeMap::new();
    // Priority per directory: pyproject.toml > setup.py > requirements.txt.
    for p in ctx.paths {
        let base = path_base(p);
        let dir = path_dir(p).to_owned();
        let rank = match base {
            "pyproject.toml" => 0u8,
            "setup.py" => 1u8,
            "requirements.txt" => 2u8,
            _ => continue,
        };
        match py_dirs.get(&dir) {
            Some(existing) if py_manifest_rank(path_base(existing)) <= rank => {}
            _ => {
                py_dirs.insert(dir, p.clone());
            }
        }
    }

    let mut sorted_dirs: Vec<String> = py_dirs.keys().cloned().collect();
    sorted_dirs.sort_by(|a, b| dir_depth(a).cmp(&dir_depth(b)).then_with(|| a.cmp(b)));

    let mut claimed: BTreeMap<String, String> = BTreeMap::new();

    for dir in &sorted_dirs {
        let Some(manifest_path) = py_dirs.get(dir).cloned() else { continue };
        if let Some(parent_root) = claimed.get(dir) {
            ctx.pruned.push(PrunedEntry {
                path: manifest_path,
                reason: PruneReason::WorkspaceMemberOf { parent_root: parent_root.clone() },
            });
            continue;
        }

        let pyproject_path = join_file(dir, "pyproject.toml");
        let doc: Option<toml::Table> = ctx.snapshot.file(&pyproject_path).and_then(|t| t.parse::<toml::Table>().ok());
        let (tool, pm_reason) = detect_python_manager(ctx.snapshot, dir, doc.as_ref());
        let mut reasons = vec![format!("detected Python manifest `{manifest_path}`"), pm_reason];

        let mut members = Vec::new();
        if let Some(ws) = doc.as_ref().and_then(|d| d.get("tool")?.get("uv")?.get("workspace")) {
            reasons.push("uv workspace root".to_owned());
            let member_patterns = toml_string_list(ws.get("members"));
            let exclude_patterns = toml_string_list(ws.get("exclude"));
            let is_excluded = |rel: &str| exclude_patterns.iter().any(|e| glob_match(e, rel));
            for cand in &sorted_dirs {
                if cand == dir {
                    continue;
                }
                let Some(rel) = strip_dir(dir, cand) else { continue };
                if rel.is_empty() {
                    continue;
                }
                let matched = member_patterns.iter().any(|p| p.trim_start_matches("./").trim_end_matches('/') == rel || glob_match(p, rel));
                if matched && !is_excluded(rel) {
                    claimed.insert(cand.clone(), manifest_path.clone());
                    let m_manifest = py_dirs.get(cand).cloned().unwrap_or_else(|| join_file(cand, "pyproject.toml"));
                    let m_name = ctx
                        .snapshot
                        .file(&m_manifest)
                        .and_then(|t| t.parse::<toml::Table>().ok())
                        .and_then(|d| d.get("project")?.get("name")?.as_str().map(str::to_owned))
                        .unwrap_or_else(|| path_base(cand).to_owned());
                    members.push(WorkspaceMember { name: m_name, dir: cand.clone(), manifest: m_manifest });
                }
            }
        }

        let mut lockfiles = Vec::new();
        for lf in ["uv.lock", "poetry.lock", "pdm.lock", "requirements.txt"] {
            let candidate = join_file(dir, lf);
            if ctx.snapshot.exists(&candidate) {
                lockfiles.push(candidate);
            }
        }

        let pins = pins_for_subproject(ctx.toolchains, dir, tool.relevant_toolchain_names());
        let tc_digest = compute_toolchain_digest(tool.as_str(), &pins);
        let lane = lane_id(tool.as_str(), dir);

        let commands = python_commands(ctx.snapshot, dir, tool);
        let target_specs = build_target_specs(ctx.targets, |_| commands.clone());

        let mut key_files = lockfiles.clone();
        if key_files.is_empty() {
            key_files.push(manifest_path.clone());
        }
        let cache_mount = match tool {
            ToolKind::Uv => "$UV_CACHE_DIR".to_owned(),
            ToolKind::Poetry => "$POETRY_CACHE_DIR".to_owned(),
            ToolKind::Pdm => "$PDM_CACHE_DIR".to_owned(),
            _ => "$PIP_CACHE_DIR".to_owned(),
        };
        let cow_volumes = vec![
            CowVolumeSpec {
                cache_id: format!("{}-cache", tool.as_str()),
                mount_path: cache_mount,
                lane: lane.clone(),
                toolchain_digest: tc_digest.clone(),
                promote: CowPromoteMode::AppendUnion,
                key_files: key_files.clone(),
            },
            CowVolumeSpec {
                cache_id: "python-venv".to_owned(),
                mount_path: join_file(dir, ".venv"),
                lane: lane.clone(),
                toolchain_digest: tc_digest.clone(),
                promote: CowPromoteMode::CasLww,
                key_files: key_files.clone(),
            },
        ];

        let pkg_name = doc
            .as_ref()
            .and_then(|d| d.get("project")?.get("name")?.as_str().map(str::to_owned))
            .or_else(|| doc.as_ref().and_then(|d| d.get("tool")?.get("poetry")?.get("name")?.as_str().map(str::to_owned)))
            .unwrap_or_else(|| default_display_name(dir, tool.as_str()));

        let input_globs = base_input_globs(dir, &manifest_path, &lockfiles, &pins);
        let cache_key = make_cache_key(tool.as_str(), dir, &tc_digest, &key_files);

        out.push(Subproject {
            id: String::new(),
            name: pkg_name,
            root_dir: dir.clone(),
            ecosystem: Ecosystem::Python,
            tool,
            manifest: manifest_path,
            lockfiles,
            members,
            input_globs,
            toolchains: pins,
            toolchain_digest: tc_digest,
            cache_key,
            cow_volumes,
            required_tools: tool.required_runner_tools(),
            targets: target_specs,
            reasons,
        });
    }
}

fn py_manifest_rank(base: &str) -> u8 {
    match base {
        "pyproject.toml" => 0,
        "setup.py" => 1,
        _ => 2,
    }
}

fn detect_python_manager(snapshot: &Snapshot, dir: &str, doc: Option<&toml::Table>) -> (ToolKind, String) {
    if snapshot.has_in_dir(dir, "uv.lock") || doc.and_then(|d| d.get("tool")?.get("uv")).is_some() {
        return (ToolKind::Uv, "selected uv from uv.lock or [tool.uv]".to_owned());
    }
    if snapshot.has_in_dir(dir, "poetry.lock") || doc.and_then(|d| d.get("tool")?.get("poetry")).is_some() {
        return (ToolKind::Poetry, "selected poetry from poetry.lock or [tool.poetry]".to_owned());
    }
    if snapshot.has_in_dir(dir, "pdm.lock") || doc.and_then(|d| d.get("tool")?.get("pdm")).is_some() {
        return (ToolKind::Pdm, "selected pdm from pdm.lock or [tool.pdm]".to_owned());
    }
    (ToolKind::Pip, "selected pip (standard Python manifest)".to_owned())
}

fn python_commands(snapshot: &Snapshot, dir: &str, tool: ToolKind) -> Vec<StepCommand> {
    match tool {
        ToolKind::Uv => {
            let sync = if snapshot.has_in_dir(dir, "uv.lock") { "uv sync --frozen" } else { "uv sync" };
            vec![step("Sync dependencies", sync, StepKind::Install), step("Test", "uv run pytest", StepKind::Test)]
        }
        ToolKind::Poetry => vec![
            step("Install dependencies", "poetry install --no-interaction", StepKind::Install),
            step("Test", "poetry run pytest", StepKind::Test),
        ],
        ToolKind::Pdm => {
            let inst = if snapshot.has_in_dir(dir, "pdm.lock") { "pdm install --frozen-lockfile" } else { "pdm install" };
            vec![step("Install dependencies", inst, StepKind::Install), step("Test", "pdm run pytest", StepKind::Test)]
        }
        _ => {
            let inst = if snapshot.has_in_dir(dir, "requirements.txt") {
                "python -m pip install -r requirements.txt"
            } else {
                "python -m pip install -e ."
            };
            vec![step("Install dependencies", inst, StepKind::Install), step("Test", "python -m pytest", StepKind::Test)]
        }
    }
}

// ------------------------------------------------------------------ 4. Go

fn detect_go(ctx: &mut ScanContext<'_>, out: &mut Vec<Subproject>) {
    let mut go_work_dirs: Vec<String> = ctx.paths.iter().filter(|p| path_base(p) == "go.work").map(|p| path_dir(p).to_owned()).collect();
    go_work_dirs.sort_by(|a, b| dir_depth(a).cmp(&dir_depth(b)).then_with(|| a.cmp(b)));

    let mut go_mod_dirs: Vec<String> = ctx.paths.iter().filter(|p| path_base(p) == "go.mod").map(|p| path_dir(p).to_owned()).collect();
    go_mod_dirs.sort_by(|a, b| dir_depth(a).cmp(&dir_depth(b)).then_with(|| a.cmp(b)));

    let mut claimed: BTreeMap<String, String> = BTreeMap::new();

    for dir in &go_work_dirs {
        let manifest_path = join_file(dir, "go.work");
        let mut members = Vec::new();
        if let Some(text) = ctx.snapshot.file(&manifest_path) {
            for used in parse_go_work_uses(text) {
                if let Some(m_dir) = join_rel(dir, &used) {
                    claimed.insert(m_dir.clone(), manifest_path.clone());
                    let m_manifest = join_file(&m_dir, "go.mod");
                    let m_name = ctx
                        .snapshot
                        .file(&m_manifest)
                        .and_then(parse_go_module_name)
                        .unwrap_or_else(|| default_display_name(&m_dir, "go"));
                    members.push(WorkspaceMember { name: m_name, dir: m_dir, manifest: m_manifest });
                }
            }
        }
        // Also avoid emitting a duplicate standalone entry for `dir/go.mod` when `dir/go.work` owns `dir`.
        claimed.insert(dir.clone(), manifest_path.clone());
        emit_go_subproject(ctx, dir, manifest_path, members, true, out);
    }

    for dir in &go_mod_dirs {
        let manifest_path = join_file(dir, "go.mod");
        if let Some(parent_root) = claimed.get(dir) {
            ctx.pruned.push(PrunedEntry {
                path: manifest_path,
                reason: PruneReason::WorkspaceMemberOf { parent_root: parent_root.clone() },
            });
            continue;
        }
        emit_go_subproject(ctx, dir, manifest_path, Vec::new(), false, out);
    }
}

fn emit_go_subproject(ctx: &ScanContext<'_>, dir: &str, manifest_path: String, members: Vec<WorkspaceMember>, is_work: bool, out: &mut Vec<Subproject>) {
    let mut lockfiles = Vec::new();
    for lf in ["go.work.sum", "go.sum"] {
        let candidate = join_file(dir, lf);
        if ctx.snapshot.exists(&candidate) {
            lockfiles.push(candidate);
        }
    }
    let pins = pins_for_subproject(ctx.toolchains, dir, ToolKind::Go.relevant_toolchain_names());
    let tc_digest = compute_toolchain_digest("go", &pins);
    let lane = lane_id("go", dir);

    let commands = vec![
        step("Build", "go build ./...", StepKind::Build),
        step("Test", "go test ./...", StepKind::Test),
    ];
    let target_specs = build_target_specs(ctx.targets, |_| commands.clone());

    let mut key_files = lockfiles.clone();
    if key_files.is_empty() {
        key_files.push(manifest_path.clone());
    }
    let cow_volumes = vec![
        CowVolumeSpec {
            cache_id: "go-mod-cache".to_owned(),
            mount_path: "$GOMODCACHE".to_owned(),
            lane: lane.clone(),
            toolchain_digest: tc_digest.clone(),
            promote: CowPromoteMode::AppendUnion,
            key_files: key_files.clone(),
        },
        CowVolumeSpec {
            cache_id: "go-build-cache".to_owned(),
            mount_path: "$GOCACHE".to_owned(),
            lane: lane.clone(),
            toolchain_digest: tc_digest.clone(),
            promote: CowPromoteMode::CasLww,
            key_files: key_files.clone(),
        },
    ];

    let name = if is_work {
        default_display_name(dir, "go")
    } else {
        ctx.snapshot.file(&manifest_path).and_then(parse_go_module_name).unwrap_or_else(|| default_display_name(dir, "go"))
    };
    let mut reasons = vec![format!("detected Go manifest `{manifest_path}`")];
    if is_work {
        reasons.push("Go workspace root (`go.work`)".to_owned());
    }
    let input_globs = base_input_globs(dir, &manifest_path, &lockfiles, &pins);
    let cache_key = make_cache_key("go", dir, &tc_digest, &key_files);

    out.push(Subproject {
        id: String::new(),
        name,
        root_dir: dir.to_owned(),
        ecosystem: Ecosystem::Go,
        tool: ToolKind::Go,
        manifest: manifest_path,
        lockfiles,
        members,
        input_globs,
        toolchains: pins,
        toolchain_digest: tc_digest,
        cache_key,
        cow_volumes,
        required_tools: ToolKind::Go.required_runner_tools(),
        targets: target_specs,
        reasons,
    });
}

fn parse_go_module_name(text: &str) -> Option<String> {
    for line in text.lines() {
        let clean = line.split("//").next().unwrap_or_default().trim();
        if let Some(rest) = clean.strip_prefix("module ") {
            let name = rest.trim().trim_matches(|c| c == '"' || c == '`');
            if !name.is_empty() {
                return Some(name.to_owned());
            }
        }
    }
    None
}

fn parse_go_work_uses(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_use_block = false;
    for line in text.lines() {
        let clean = line.split("//").next().unwrap_or_default().trim();
        if clean.is_empty() {
            continue;
        }
        if in_use_block {
            if clean.starts_with(')') {
                in_use_block = false;
            } else {
                let p = clean.trim_matches(|c| c == '"' || c == '`');
                if !p.is_empty() {
                    out.push(p.to_owned());
                }
            }
        } else if clean == "use (" || clean.starts_with("use (") {
            in_use_block = true;
        } else if let Some(rest) = clean.strip_prefix("use ") {
            let p = rest.trim().trim_matches(|c| c == '"' || c == '`');
            if !p.is_empty() && p != "()" {
                out.push(p.to_owned());
            }
        }
    }
    out
}

// ------------------------------------------------------------------ 5. JVM (Gradle / Maven)

fn detect_jvm(ctx: &mut ScanContext<'_>, out: &mut Vec<Subproject>) {
    // Gradle: settings.gradle(.kts) first, then standalone build.gradle(.kts).
    let mut gradle_roots: Vec<(String, String)> = Vec::new();
    for p in ctx.paths {
        if matches!(path_base(p), "settings.gradle" | "settings.gradle.kts") {
            gradle_roots.push((path_dir(p).to_owned(), p.clone()));
        }
    }
    gradle_roots.sort_by(|a, b| dir_depth(&a.0).cmp(&dir_depth(&b.0)).then_with(|| a.1.cmp(&b.1)));

    let mut gradle_build_files: Vec<(String, String)> = Vec::new();
    for p in ctx.paths {
        if matches!(path_base(p), "build.gradle" | "build.gradle.kts") {
            gradle_build_files.push((path_dir(p).to_owned(), p.clone()));
        }
    }
    gradle_build_files.sort_by(|a, b| dir_depth(&a.0).cmp(&dir_depth(&b.0)).then_with(|| a.1.cmp(&b.1)));

    let mut claimed_gradle: BTreeMap<String, String> = BTreeMap::new();
    for (dir, settings_path) in &gradle_roots {
        if let Some(parent) = claimed_gradle.get(dir) {
            ctx.pruned.push(PrunedEntry {
                path: settings_path.clone(),
                reason: PruneReason::WorkspaceMemberOf { parent_root: parent.clone() },
            });
            continue;
        }
        let mut members = Vec::new();
        for (b_dir, b_path) in &gradle_build_files {
            if b_dir != dir && is_under(dir, b_dir) {
                claimed_gradle.insert(b_dir.clone(), settings_path.clone());
                members.push(WorkspaceMember {
                    name: path_base(b_dir).to_owned(),
                    dir: b_dir.clone(),
                    manifest: b_path.clone(),
                });
            }
        }
        claimed_gradle.insert(dir.clone(), settings_path.clone());
        emit_gradle_subproject(ctx, dir, settings_path.clone(), members, out);
    }

    for (dir, build_path) in &gradle_build_files {
        if let Some(parent) = claimed_gradle.get(dir) {
            if parent != build_path {
                ctx.pruned.push(PrunedEntry {
                    path: build_path.clone(),
                    reason: PruneReason::WorkspaceMemberOf { parent_root: parent.clone() },
                });
            }
            continue;
        }
        claimed_gradle.insert(dir.clone(), build_path.clone());
        emit_gradle_subproject(ctx, dir, build_path.clone(), Vec::new(), out);
    }

    // Maven: top-most pom.xml roots, rolling up nested module pom.xmls.
    let mut pom_files: Vec<(String, String)> = ctx.paths.iter().filter(|p| path_base(p) == "pom.xml").map(|p| (path_dir(p).to_owned(), p.clone())).collect();
    pom_files.sort_by(|a, b| dir_depth(&a.0).cmp(&dir_depth(&b.0)).then_with(|| a.1.cmp(&b.1)));

    let mut claimed_maven: BTreeMap<String, String> = BTreeMap::new();
    for (dir, pom_path) in &pom_files {
        if let Some(parent) = claimed_maven.get(dir) {
            ctx.pruned.push(PrunedEntry {
                path: pom_path.clone(),
                reason: PruneReason::WorkspaceMemberOf { parent_root: parent.clone() },
            });
            continue;
        }
        let mut members = Vec::new();
        if let Some(text) = ctx.snapshot.file(pom_path) {
            for module in parse_maven_modules(text) {
                if let Some(m_dir) = join_rel(dir, &module) {
                    claimed_maven.insert(m_dir.clone(), pom_path.clone());
                    let m_manifest = join_file(&m_dir, "pom.xml");
                    members.push(WorkspaceMember { name: module, dir: m_dir, manifest: m_manifest });
                }
            }
        }
        emit_maven_subproject(ctx, dir, pom_path.clone(), members, out);
    }
}

fn emit_gradle_subproject(ctx: &ScanContext<'_>, dir: &str, manifest_path: String, members: Vec<WorkspaceMember>, out: &mut Vec<Subproject>) {
    let has_unix_wrapper = ctx.snapshot.has_in_dir(dir, "gradlew");
    let has_win_wrapper = ctx.snapshot.has_in_dir(dir, "gradlew.bat");
    let mut lockfiles = Vec::new();
    for lf in ["gradle.lockfile", "gradle/libs.versions.toml", "gradle/wrapper/gradle-wrapper.properties"] {
        let candidate = join_file(dir, lf);
        if ctx.snapshot.exists(&candidate) {
            lockfiles.push(candidate);
        }
    }
    let pins = pins_for_subproject(ctx.toolchains, dir, ToolKind::Gradle.relevant_toolchain_names());
    let tc_digest = compute_toolchain_digest("gradle", &pins);
    let lane = lane_id("gradle", dir);

    let target_specs = build_target_specs(ctx.targets, |t| {
        let bin = if t.is_windows() {
            if has_win_wrapper { ".\\gradlew.bat" } else { "gradle" }
        } else if has_unix_wrapper {
            "./gradlew"
        } else {
            "gradle"
        };
        vec![
            step("Build", &format!("{bin} assemble"), StepKind::Build),
            step("Test", &format!("{bin} test"), StepKind::Test),
        ]
    });

    let mut key_files = lockfiles.clone();
    key_files.push(manifest_path.clone());
    dedup_sorted(&mut key_files);

    let cow_volumes = vec![
        CowVolumeSpec {
            cache_id: "gradle-cache".to_owned(),
            mount_path: "$GRADLE_USER_HOME/caches".to_owned(),
            lane: lane.clone(),
            toolchain_digest: tc_digest.clone(),
            promote: CowPromoteMode::AppendUnion,
            key_files: key_files.clone(),
        },
        CowVolumeSpec {
            cache_id: "gradle-build".to_owned(),
            mount_path: join_file(dir, "build"),
            lane: lane.clone(),
            toolchain_digest: tc_digest.clone(),
            promote: CowPromoteMode::CasLww,
            key_files: key_files.clone(),
        },
    ];

    let input_globs = base_input_globs(dir, &manifest_path, &lockfiles, &pins);
    let cache_key = make_cache_key("gradle", dir, &tc_digest, &key_files);
    let mut reasons = vec![format!("detected Gradle manifest `{manifest_path}`")];
    if has_unix_wrapper || has_win_wrapper {
        reasons.push("uses Gradle wrapper (`./gradlew` / `.\\gradlew.bat`) when present per target OS".to_owned());
    }

    out.push(Subproject {
        id: String::new(),
        name: default_display_name(dir, "gradle"),
        root_dir: dir.to_owned(),
        ecosystem: Ecosystem::Jvm,
        tool: ToolKind::Gradle,
        manifest: manifest_path,
        lockfiles,
        members,
        input_globs,
        toolchains: pins,
        toolchain_digest: tc_digest,
        cache_key,
        cow_volumes,
        required_tools: ToolKind::Gradle.required_runner_tools(),
        targets: target_specs,
        reasons,
    });
}

fn emit_maven_subproject(ctx: &ScanContext<'_>, dir: &str, manifest_path: String, members: Vec<WorkspaceMember>, out: &mut Vec<Subproject>) {
    let has_unix_wrapper = ctx.snapshot.has_in_dir(dir, "mvnw");
    let has_win_wrapper = ctx.snapshot.has_in_dir(dir, "mvnw.cmd");
    let pins = pins_for_subproject(ctx.toolchains, dir, ToolKind::Maven.relevant_toolchain_names());
    let tc_digest = compute_toolchain_digest("maven", &pins);
    let lane = lane_id("maven", dir);

    let target_specs = build_target_specs(ctx.targets, |t| {
        let bin = if t.is_windows() {
            if has_win_wrapper { ".\\mvnw.cmd" } else { "mvn" }
        } else if has_unix_wrapper {
            "./mvnw"
        } else {
            "mvn"
        };
        vec![
            step("Compile", &format!("{bin} -B test-compile"), StepKind::Build),
            step("Test", &format!("{bin} -B test"), StepKind::Test),
        ]
    });

    let key_files = vec![manifest_path.clone()];
    let cow_volumes = vec![
        CowVolumeSpec {
            cache_id: "maven-repo".to_owned(),
            mount_path: "$HOME/.m2/repository".to_owned(),
            lane: lane.clone(),
            toolchain_digest: tc_digest.clone(),
            promote: CowPromoteMode::AppendUnion,
            key_files: key_files.clone(),
        },
        CowVolumeSpec {
            cache_id: "maven-target".to_owned(),
            mount_path: join_file(dir, "target"),
            lane: lane.clone(),
            toolchain_digest: tc_digest.clone(),
            promote: CowPromoteMode::CasLww,
            key_files: key_files.clone(),
        },
    ];

    let input_globs = base_input_globs(dir, &manifest_path, &[], &pins);
    let cache_key = make_cache_key("maven", dir, &tc_digest, &key_files);
    let mut reasons = vec![format!("detected Maven manifest `{manifest_path}`")];
    if has_unix_wrapper || has_win_wrapper {
        reasons.push("uses Maven wrapper (`./mvnw` / `.\\mvnw.cmd`) when present per target OS".to_owned());
    }

    out.push(Subproject {
        id: String::new(),
        name: default_display_name(dir, "maven"),
        root_dir: dir.to_owned(),
        ecosystem: Ecosystem::Jvm,
        tool: ToolKind::Maven,
        manifest: manifest_path,
        lockfiles: Vec::new(),
        members,
        input_globs,
        toolchains: pins,
        toolchain_digest: tc_digest,
        cache_key,
        cow_volumes,
        required_tools: ToolKind::Maven.required_runner_tools(),
        targets: target_specs,
        reasons,
    });
}

fn parse_maven_modules(xml: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some((_, after_open)) = rest.split_once("<module>") {
        let Some((val, after_close)) = after_open.split_once("</module>") else { break };
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            out.push(trimmed.to_owned());
        }
        rest = after_close;
    }
    out
}

// ------------------------------------------------------------------ 6. C / C++ / Zig

fn detect_native(ctx: &mut ScanContext<'_>, out: &mut Vec<Subproject>) {
    // CMakeLists.txt
    let mut cmake_files: Vec<(String, String)> = ctx.paths.iter().filter(|p| path_base(p) == "CMakeLists.txt").map(|p| (path_dir(p).to_owned(), p.clone())).collect();
    cmake_files.sort_by(|a, b| dir_depth(&a.0).cmp(&dir_depth(&b.0)).then_with(|| a.1.cmp(&b.1)));
    let mut claimed_cmake: BTreeMap<String, String> = BTreeMap::new();
    for (dir, path) in &cmake_files {
        if let Some(parent) = claimed_cmake.get(dir) {
            ctx.pruned.push(PrunedEntry {
                path: path.clone(),
                reason: PruneReason::WorkspaceMemberOf { parent_root: parent.clone() },
            });
            continue;
        }
        let mut members = Vec::new();
        for (c_dir, c_path) in &cmake_files {
            if c_dir != dir && is_under(dir, c_dir) {
                claimed_cmake.insert(c_dir.clone(), path.clone());
                members.push(WorkspaceMember { name: path_base(c_dir).to_owned(), dir: c_dir.clone(), manifest: c_path.clone() });
            }
        }
        let pins = pins_for_subproject(ctx.toolchains, dir, ToolKind::CMake.relevant_toolchain_names());
        let tc_digest = compute_toolchain_digest("cmake", &pins);
        let lane = lane_id("cmake", dir);
        let cmds = vec![
            step("Configure", "cmake -B build -DCMAKE_BUILD_TYPE=Release", StepKind::Setup),
            step("Build", "cmake --build build --config Release", StepKind::Build),
            step("Test", "ctest --test-dir build -C Release --output-on-failure", StepKind::Test),
        ];
        let target_specs = build_target_specs(ctx.targets, |_| cmds.clone());
        let key_files = vec![path.clone()];
        let cow_volumes = vec![
            CowVolumeSpec {
                cache_id: "ccache".to_owned(),
                mount_path: "$CCACHE_DIR".to_owned(),
                lane: lane.clone(),
                toolchain_digest: tc_digest.clone(),
                promote: CowPromoteMode::AppendUnion,
                key_files: key_files.clone(),
            },
            CowVolumeSpec {
                cache_id: "cmake-build".to_owned(),
                mount_path: join_file(dir, "build"),
                lane: lane.clone(),
                toolchain_digest: tc_digest.clone(),
                promote: CowPromoteMode::CasLww,
                key_files: key_files.clone(),
            },
        ];
        let input_globs = base_input_globs(dir, path, &[], &pins);
        let cache_key = make_cache_key("cmake", dir, &tc_digest, &key_files);
        out.push(Subproject {
            id: String::new(),
            name: default_display_name(dir, "cmake"),
            root_dir: dir.clone(),
            ecosystem: Ecosystem::Native,
            tool: ToolKind::CMake,
            manifest: path.clone(),
            lockfiles: Vec::new(),
            members,
            input_globs,
            toolchains: pins,
            toolchain_digest: tc_digest,
            cache_key,
            cow_volumes,
            required_tools: ToolKind::CMake.required_runner_tools(),
            targets: target_specs,
            reasons: vec![format!("detected CMake manifest `{path}`")],
        });
    }

    // meson.build
    let mut meson_files: Vec<(String, String)> = ctx.paths.iter().filter(|p| path_base(p) == "meson.build").map(|p| (path_dir(p).to_owned(), p.clone())).collect();
    meson_files.sort_by(|a, b| dir_depth(&a.0).cmp(&dir_depth(&b.0)).then_with(|| a.1.cmp(&b.1)));
    let mut claimed_meson: BTreeMap<String, String> = BTreeMap::new();
    for (dir, path) in &meson_files {
        if let Some(parent) = claimed_meson.get(dir) {
            ctx.pruned.push(PrunedEntry {
                path: path.clone(),
                reason: PruneReason::WorkspaceMemberOf { parent_root: parent.clone() },
            });
            continue;
        }
        let mut members = Vec::new();
        for (m_dir, m_path) in &meson_files {
            if m_dir != dir && is_under(dir, m_dir) {
                claimed_meson.insert(m_dir.clone(), path.clone());
                members.push(WorkspaceMember { name: path_base(m_dir).to_owned(), dir: m_dir.clone(), manifest: m_path.clone() });
            }
        }
        let pins = pins_for_subproject(ctx.toolchains, dir, ToolKind::Meson.relevant_toolchain_names());
        let tc_digest = compute_toolchain_digest("meson", &pins);
        let lane = lane_id("meson", dir);
        let target_specs = build_target_specs(ctx.targets, |t| {
            let setup = if t.is_windows() {
                "if (Test-Path build) { meson setup build --reconfigure } else { meson setup build }"
            } else {
                "if [ -d build ]; then meson setup build --reconfigure; else meson setup build; fi"
            };
            vec![
                step("Setup", setup, StepKind::Setup),
                step("Compile", "meson compile -C build", StepKind::Build),
                step("Test", "meson test -C build", StepKind::Test),
            ]
        });
        let key_files = vec![path.clone()];
        let cow_volumes = vec![
            CowVolumeSpec {
                cache_id: "ccache".to_owned(),
                mount_path: "$CCACHE_DIR".to_owned(),
                lane: lane.clone(),
                toolchain_digest: tc_digest.clone(),
                promote: CowPromoteMode::AppendUnion,
                key_files: key_files.clone(),
            },
            CowVolumeSpec {
                cache_id: "meson-build".to_owned(),
                mount_path: join_file(dir, "build"),
                lane: lane.clone(),
                toolchain_digest: tc_digest.clone(),
                promote: CowPromoteMode::CasLww,
                key_files: key_files.clone(),
            },
        ];
        let input_globs = base_input_globs(dir, path, &[], &pins);
        let cache_key = make_cache_key("meson", dir, &tc_digest, &key_files);
        out.push(Subproject {
            id: String::new(),
            name: default_display_name(dir, "meson"),
            root_dir: dir.clone(),
            ecosystem: Ecosystem::Native,
            tool: ToolKind::Meson,
            manifest: path.clone(),
            lockfiles: Vec::new(),
            members,
            input_globs,
            toolchains: pins,
            toolchain_digest: tc_digest,
            cache_key,
            cow_volumes,
            required_tools: ToolKind::Meson.required_runner_tools(),
            targets: target_specs,
            reasons: vec![format!("detected Meson manifest `{path}`")],
        });
    }

    // build.zig
    let mut zig_files: Vec<(String, String)> = ctx.paths.iter().filter(|p| path_base(p) == "build.zig").map(|p| (path_dir(p).to_owned(), p.clone())).collect();
    zig_files.sort_by(|a, b| dir_depth(&a.0).cmp(&dir_depth(&b.0)).then_with(|| a.1.cmp(&b.1)));
    for (dir, path) in &zig_files {
        let mut lockfiles = Vec::new();
        let zon = join_file(dir, "build.zig.zon");
        if ctx.snapshot.exists(&zon) {
            lockfiles.push(zon);
        }
        let pins = pins_for_subproject(ctx.toolchains, dir, ToolKind::Zig.relevant_toolchain_names());
        let tc_digest = compute_toolchain_digest("zig", &pins);
        let lane = lane_id("zig", dir);
        let cmds = vec![
            step("Build", "zig build", StepKind::Build),
            step("Test", "zig build test", StepKind::Test),
        ];
        let target_specs = build_target_specs(ctx.targets, |_| cmds.clone());
        let mut key_files = lockfiles.clone();
        if key_files.is_empty() {
            key_files.push(path.clone());
        }
        let cow_volumes = vec![
            CowVolumeSpec {
                cache_id: "zig-global-cache".to_owned(),
                mount_path: "$ZIG_GLOBAL_CACHE_DIR".to_owned(),
                lane: lane.clone(),
                toolchain_digest: tc_digest.clone(),
                promote: CowPromoteMode::AppendUnion,
                key_files: key_files.clone(),
            },
            CowVolumeSpec {
                cache_id: "zig-cache".to_owned(),
                mount_path: join_file(dir, ".zig-cache"),
                lane: lane.clone(),
                toolchain_digest: tc_digest.clone(),
                promote: CowPromoteMode::CasLww,
                key_files: key_files.clone(),
            },
        ];
        let input_globs = base_input_globs(dir, path, &lockfiles, &pins);
        let cache_key = make_cache_key("zig", dir, &tc_digest, &key_files);
        out.push(Subproject {
            id: String::new(),
            name: default_display_name(dir, "zig"),
            root_dir: dir.clone(),
            ecosystem: Ecosystem::Native,
            tool: ToolKind::Zig,
            manifest: path.clone(),
            lockfiles,
            members: Vec::new(),
            input_globs,
            toolchains: pins,
            toolchain_digest: tc_digest,
            cache_key,
            cow_volumes,
            required_tools: ToolKind::Zig.required_runner_tools(),
            targets: target_specs,
            reasons: vec![format!("detected Zig build manifest `{path}`")],
        });
    }
}

// ------------------------------------------------------------------ 7. .NET

fn detect_dotnet(ctx: &mut ScanContext<'_>, out: &mut Vec<Subproject>) {
    let mut slns: Vec<(String, String)> = Vec::new();
    let mut projs: Vec<(String, String)> = Vec::new();
    for p in ctx.paths {
        let base = path_base(p);
        if base.ends_with(".sln") || base.ends_with(".slnx") {
            slns.push((path_dir(p).to_owned(), p.clone()));
        } else if base.ends_with(".csproj") || base.ends_with(".fsproj") || base.ends_with(".vbproj") {
            projs.push((path_dir(p).to_owned(), p.clone()));
        }
    }
    slns.sort_by(|a, b| dir_depth(&a.0).cmp(&dir_depth(&b.0)).then_with(|| a.1.cmp(&b.1)));
    projs.sort_by(|a, b| dir_depth(&a.0).cmp(&dir_depth(&b.0)).then_with(|| a.1.cmp(&b.1)));

    let mut claimed: BTreeMap<String, String> = BTreeMap::new();
    for (dir, sln_path) in &slns {
        let mut members = Vec::new();
        for (p_dir, p_path) in &projs {
            if is_under(dir, p_dir) {
                claimed.insert(p_path.clone(), sln_path.clone());
                let stem = path_base(p_path).rsplit_once('.').map_or_else(|| path_base(p_path), |(s, _)| s);
                members.push(WorkspaceMember { name: stem.to_owned(), dir: p_dir.clone(), manifest: p_path.clone() });
            }
        }
        emit_dotnet_subproject(ctx, dir, sln_path.clone(), members, true, out);
    }

    for (dir, proj_path) in &projs {
        if let Some(parent) = claimed.get(proj_path) {
            ctx.pruned.push(PrunedEntry {
                path: proj_path.clone(),
                reason: PruneReason::WorkspaceMemberOf { parent_root: parent.clone() },
            });
            continue;
        }
        emit_dotnet_subproject(ctx, dir, proj_path.clone(), Vec::new(), false, out);
    }
}

fn emit_dotnet_subproject(ctx: &ScanContext<'_>, dir: &str, manifest_path: String, members: Vec<WorkspaceMember>, is_sln: bool, out: &mut Vec<Subproject>) {
    let mut lockfiles = Vec::new();
    for lf in ["packages.lock.json", "Directory.Packages.props", "global.json"] {
        let candidate = join_file(dir, lf);
        if ctx.snapshot.exists(&candidate) {
            lockfiles.push(candidate);
        }
    }
    let has_packages_lock = ctx.snapshot.has_in_dir(dir, "packages.lock.json");
    let pins = pins_for_subproject(ctx.toolchains, dir, ToolKind::DotNet.relevant_toolchain_names());
    let tc_digest = compute_toolchain_digest("dotnet", &pins);
    let lane = lane_id("dotnet", dir);

    let target_file = path_base(&manifest_path);
    let target_specs = build_target_specs(ctx.targets, |t| {
        let q_target = shell_quote(t, target_file);
        let restore = if has_packages_lock {
            format!("dotnet restore {q_target} --locked-mode")
        } else {
            format!("dotnet restore {q_target}")
        };
        vec![
            step("Restore", &restore, StepKind::Install),
            step("Build", &format!("dotnet build {q_target} --no-restore -c Release"), StepKind::Build),
            step("Test", &format!("dotnet test {q_target} --no-build -c Release"), StepKind::Test),
        ]
    });

    let mut key_files = lockfiles.clone();
    key_files.push(manifest_path.clone());
    dedup_sorted(&mut key_files);

    let cow_volumes = vec![
        CowVolumeSpec {
            cache_id: "nuget-packages".to_owned(),
            mount_path: "$NUGET_PACKAGES".to_owned(),
            lane: lane.clone(),
            toolchain_digest: tc_digest.clone(),
            promote: CowPromoteMode::AppendUnion,
            key_files: key_files.clone(),
        },
        CowVolumeSpec {
            cache_id: "dotnet-obj".to_owned(),
            mount_path: join_file(dir, "obj"),
            lane: lane.clone(),
            toolchain_digest: tc_digest.clone(),
            promote: CowPromoteMode::CasLww,
            key_files: key_files.clone(),
        },
    ];

    let stem = target_file.rsplit_once('.').map_or(target_file, |(s, _)| s);
    let mut reasons = vec![format!("detected .NET manifest `{manifest_path}`")];
    if is_sln {
        reasons.push(".NET solution root".to_owned());
    }
    let input_globs = base_input_globs(dir, &manifest_path, &lockfiles, &pins);
    let cache_key = make_cache_key("dotnet", dir, &tc_digest, &key_files);

    out.push(Subproject {
        id: String::new(),
        name: stem.to_owned(),
        root_dir: dir.to_owned(),
        ecosystem: Ecosystem::DotNet,
        tool: ToolKind::DotNet,
        manifest: manifest_path,
        lockfiles,
        members,
        input_globs,
        toolchains: pins,
        toolchain_digest: tc_digest,
        cache_key,
        cow_volumes,
        required_tools: ToolKind::DotNet.required_runner_tools(),
        targets: target_specs,
        reasons,
    });
}

// ------------------------------------------------------------------ 8. Swift / Xcode

fn detect_swift(ctx: &mut ScanContext<'_>, out: &mut Vec<Subproject>) {
    let mut swiftpm_dirs: BTreeSet<String> = BTreeSet::new();
    for p in ctx.paths {
        if path_base(p) == "Package.swift" {
            let dir = path_dir(p).to_owned();
            swiftpm_dirs.insert(dir.clone());
            let mut lockfiles = Vec::new();
            let resolved = join_file(&dir, "Package.resolved");
            if ctx.snapshot.exists(&resolved) {
                lockfiles.push(resolved);
            }
            let pins = pins_for_subproject(ctx.toolchains, &dir, ToolKind::SwiftPm.relevant_toolchain_names());
            let tc_digest = compute_toolchain_digest("swift", &pins);
            let lane = lane_id("swift", &dir);
            let cmds = vec![
                step("Build", "swift build", StepKind::Build),
                step("Test", "swift test", StepKind::Test),
            ];
            let target_specs = build_target_specs(ctx.targets, |_| cmds.clone());
            let mut key_files = lockfiles.clone();
            if key_files.is_empty() {
                key_files.push(p.clone());
            }
            let cow_volumes = vec![
                CowVolumeSpec {
                    cache_id: "swiftpm-cache".to_owned(),
                    mount_path: "$HOME/.cache/org.swift.swiftpm".to_owned(),
                    lane: lane.clone(),
                    toolchain_digest: tc_digest.clone(),
                    promote: CowPromoteMode::AppendUnion,
                    key_files: key_files.clone(),
                },
                CowVolumeSpec {
                    cache_id: "swift-build".to_owned(),
                    mount_path: join_file(&dir, ".build"),
                    lane: lane.clone(),
                    toolchain_digest: tc_digest.clone(),
                    promote: CowPromoteMode::CasLww,
                    key_files: key_files.clone(),
                },
            ];
            let input_globs = base_input_globs(&dir, p, &lockfiles, &pins);
            let cache_key = make_cache_key("swift", &dir, &tc_digest, &key_files);
            out.push(Subproject {
                id: String::new(),
                name: default_display_name(&dir, "swift"),
                root_dir: dir,
                ecosystem: Ecosystem::Swift,
                tool: ToolKind::SwiftPm,
                manifest: p.clone(),
                lockfiles,
                members: Vec::new(),
                input_globs,
                toolchains: pins,
                toolchain_digest: tc_digest,
                cache_key,
                cow_volumes,
                required_tools: ToolKind::SwiftPm.required_runner_tools(),
                targets: target_specs,
                reasons: vec![format!("detected SwiftPM manifest `{p}`")],
            });
        }
    }

    // Xcode projects (`Foo.xcodeproj` or `Foo.xcodeproj/project.pbxproj`), deduplicated by `.xcodeproj` path.
    let mut xcodeprojs: BTreeMap<String, String> = BTreeMap::new();
    for p in ctx.paths {
        if let Some(proj_path) = xcodeproj_root_of(p) {
            let parent_dir = path_dir(&proj_path).to_owned();
            if swiftpm_dirs.contains(&parent_dir) {
                continue;
            }
            xcodeprojs.entry(proj_path).or_insert_with(|| parent_dir);
        }
    }

    for (proj_path, dir) in xcodeprojs {
        let pins = pins_for_subproject(ctx.toolchains, &dir, ToolKind::Xcode.relevant_toolchain_names());
        let tc_digest = compute_toolchain_digest("xcodebuild", &pins);
        let lane = lane_id("xcode", &dir);
        let proj_base = path_base(&proj_path);
        let scheme = proj_base.strip_suffix(".xcodeproj").unwrap_or(proj_base);
        // Xcode runs exclusively on Apple Silicon macOS (darwin/arm64); Intel macOS is explicitly unsupported (AD-3).
        let darwin_targets: Vec<TargetPlatform> = ctx.targets.iter().copied().filter(|t| t.is_darwin()).collect();
        let target_specs = build_target_specs(&darwin_targets, |t| {
            let q_proj = shell_quote(t, proj_base);
            let q_scheme = shell_quote(t, scheme);
            vec![
                step("Build", &format!("xcodebuild -project {q_proj} -scheme {q_scheme} -derivedDataPath DerivedData build-for-testing"), StepKind::Build),
                step("Test", &format!("xcodebuild -project {q_proj} -scheme {q_scheme} -derivedDataPath DerivedData test"), StepKind::Test),
            ]
        });
        let key_files = vec![proj_path.clone()];
        let cow_volumes = vec![CowVolumeSpec {
            cache_id: "xcode-derived-data".to_owned(),
            mount_path: join_file(&dir, "DerivedData"),
            lane: lane.clone(),
            toolchain_digest: tc_digest.clone(),
            promote: CowPromoteMode::CasLww,
            key_files: key_files.clone(),
        }];
        let input_globs = base_input_globs(&dir, &proj_path, &[], &pins);
        let cache_key = make_cache_key("xcode", &dir, &tc_digest, &key_files);
        out.push(Subproject {
            id: String::new(),
            name: scheme.to_owned(),
            root_dir: dir,
            ecosystem: Ecosystem::Swift,
            tool: ToolKind::Xcode,
            manifest: proj_path.clone(),
            lockfiles: Vec::new(),
            members: Vec::new(),
            input_globs,
            toolchains: pins,
            toolchain_digest: tc_digest,
            cache_key,
            cow_volumes,
            required_tools: ToolKind::Xcode.required_runner_tools(),
            targets: target_specs,
            reasons: vec![
                format!("detected Xcode project `{proj_path}`"),
                "restricted to Apple Silicon `darwin/arm64` (Intel macOS `darwin/amd64` unsupported per AD-3)".to_owned(),
            ],
        });
    }
}

fn xcodeproj_root_of(path: &str) -> Option<String> {
    let mut parts = Vec::new();
    for seg in path.split('/') {
        parts.push(seg);
        if seg.ends_with(".xcodeproj") {
            return Some(parts.join("/"));
        }
    }
    None
}

// ------------------------------------------------------------------ 9. Dockerfiles

fn detect_docker(ctx: &mut ScanContext<'_>, out: &mut Vec<Subproject>) {
    for p in ctx.paths {
        let base = path_base(p);
        if !is_dockerfile_name(base) {
            continue;
        }
        let dir = path_dir(p).to_owned();
        let pins = pins_for_subproject(ctx.toolchains, &dir, ToolKind::Docker.relevant_toolchain_names());
        let tc_digest = compute_toolchain_digest("docker", &pins);
        let lane = lane_id("docker", &dir);
        let linux_targets: Vec<TargetPlatform> = ctx.targets.iter().copied().filter(|t| t.is_linux()).collect();
        let target_specs = build_target_specs(&linux_targets, |t| {
            let q_base = shell_quote(t, base);
            vec![step("Build container image", &format!("docker build -f {q_base} ."), StepKind::Image)]
        });
        let key_files = vec![p.clone()];
        let cow_volumes = vec![CowVolumeSpec {
            cache_id: "oci-layer-cache".to_owned(),
            mount_path: "$KILN_OCI_CACHE".to_owned(),
            lane: lane.clone(),
            toolchain_digest: tc_digest.clone(),
            promote: CowPromoteMode::AppendUnion,
            key_files: key_files.clone(),
        }];
        let input_globs = base_input_globs(&dir, p, &[], &pins);
        let cache_key = make_cache_key("docker", &dir, &tc_digest, &key_files);
        out.push(Subproject {
            id: String::new(),
            name: if dir.is_empty() { base.to_owned() } else { format!("{dir}/{base}") },
            root_dir: dir,
            ecosystem: Ecosystem::Docker,
            tool: ToolKind::Docker,
            manifest: p.clone(),
            lockfiles: Vec::new(),
            members: Vec::new(),
            input_globs,
            toolchains: pins,
            toolchain_digest: tc_digest,
            cache_key,
            cow_volumes,
            required_tools: ToolKind::Docker.required_runner_tools(),
            targets: target_specs,
            reasons: vec![format!("detected Dockerfile `{p}` (Linux OCI targets)")],
        });
    }
}

fn is_dockerfile_name(base: &str) -> bool {
    if base == ".dockerignore" || base.ends_with(".dockerignore") {
        return false;
    }
    base == "Dockerfile" || base.starts_with("Dockerfile.") || base.ends_with(".Dockerfile")
}

// ------------------------------------------------------------------ Helpers

fn is_shell_safe_bare(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'+' | b'-'))
}

/// Quotes an untrusted filename or scheme argument for `target`'s shell (`sh` on Unix, `pwsh` on
/// Windows) while breaking any `${{` sequence so `wf::validate` never interprets untrusted
/// repository filenames as workflow expressions.
pub(crate) fn shell_quote(target: TargetPlatform, arg: &str) -> String {
    if is_shell_safe_bare(arg) {
        return arg.to_owned();
    }
    if target.is_windows() {
        shell_quote_pwsh(arg)
    } else {
        shell_quote_sh(arg)
    }
}

fn shell_quote_sh(arg: &str) -> String {
    if !arg.contains("${{") {
        return format!("'{}'", arg.replace('\'', "'\\''"));
    }
    let parts: Vec<String> = arg
        .split("${{")
        .map(|part| format!("'{}'", part.replace('\'', "'\\''")))
        .collect();
    parts.join("'$''{{'")
}

fn shell_quote_pwsh(arg: &str) -> String {
    if !arg.contains("${{") {
        return format!("'{}'", arg.replace('\'', "''"));
    }
    let parts: Vec<String> = arg
        .split("${{")
        .map(|part| format!("'{}'", part.replace('\'', "''")))
        .collect();
    format!("({})", parts.join(" + '$' + '{{' + "))
}

fn step(name: &str, run: &str, kind: StepKind) -> StepCommand {
    StepCommand { name: name.to_owned(), run: run.to_owned(), kind }
}

fn build_target_specs(targets: &[TargetPlatform], make_cmds: impl Fn(TargetPlatform) -> Vec<StepCommand>) -> Vec<TargetSpec> {
    targets
        .iter()
        .copied()
        .map(|target| TargetSpec {
            target,
            runtime: target.runtime_kind(),
            shell: target.default_shell().to_owned(),
            cow_backend: target.cow_backend().to_owned(),
            commands: make_cmds(target),
        })
        .collect()
}

fn lane_id(tool: &str, dir: &str) -> String {
    if dir.is_empty() { format!("{tool}:root") } else { format!("{tool}:{dir}") }
}

fn default_display_name(dir: &str, fallback: &str) -> String {
    if dir.is_empty() { fallback.to_owned() } else { path_base(dir).to_owned() }
}

fn make_cache_key(tool: &str, dir: &str, tc_digest: &str, key_files: &[String]) -> String {
    let scope = if dir.is_empty() { "root".to_owned() } else { sanitize_id(dir) };
    let short_tc = tc_digest.get(..8).unwrap_or(tc_digest);
    if key_files.is_empty() {
        format!("{tool}-{scope}-{short_tc}")
    } else {
        // Escape `'` as `''` per GHA/Kiln expression string rules to prevent expression breakout.
        let quoted: Vec<String> = key_files
            .iter()
            .map(|f| format!("'{}'", f.replace('\'', "''")))
            .collect();
        format!("{tool}-{scope}-{short_tc}-${{{{ hashFiles({}) }}}}", quoted.join(", "))
    }
}

fn base_input_globs(dir: &str, manifest: &str, lockfiles: &[String], pins: &[ToolchainPin]) -> Vec<String> {
    let mut globs = Vec::new();
    if dir.is_empty() {
        globs.push("**".to_owned());
    } else {
        globs.push(format!("{dir}/**"));
    }
    globs.push(manifest.to_owned());
    globs.extend(lockfiles.iter().cloned());
    globs.extend(toolchain_source_files(pins));
    dedup_sorted(&mut globs);
    globs
}

/// For any subproject whose `input_globs` covers `**` (repo root) or an ancestor directory of
/// another distinct subproject root, append negative globs (`!<child_dir>/**`) so editing a
/// nested subproject (e.g. `ui/pnpm-lock.yaml`) never invalidates an unrelated root subproject!
fn isolate_root_input_globs(subprojects: &mut [Subproject]) {
    let all_dirs: Vec<String> = subprojects.iter().map(|s| s.root_dir.clone()).filter(|d| !d.is_empty()).collect();
    for sub in subprojects.iter_mut() {
        let covers_subtree = if sub.root_dir.is_empty() {
            sub.input_globs.iter().any(|g| g == "**")
        } else {
            sub.input_globs.iter().any(|g| g == &format!("{}/**", sub.root_dir))
        };
        if !covers_subtree {
            continue;
        }
        let own_member_dirs: BTreeSet<&str> = sub.members.iter().map(|m| m.dir.as_str()).collect();
        for other_dir in &all_dirs {
            if other_dir == &sub.root_dir || own_member_dirs.contains(other_dir.as_str()) {
                continue;
            }
            if is_under(&sub.root_dir, other_dir) {
                let neg = format!("!{other_dir}/**");
                if !sub.input_globs.contains(&neg) {
                    sub.input_globs.push(neg);
                }
            }
        }
    }
}

fn assign_unique_ids(subprojects: &mut [Subproject]) {
    let mut used: BTreeSet<String> = BTreeSet::new();
    for sub in subprojects.iter_mut() {
        let base = if sub.root_dir.is_empty() {
            if sub.ecosystem == Ecosystem::Docker && path_base(&sub.manifest) != "Dockerfile" {
                format!("docker-{}", sanitize_id(path_base(&sub.manifest)))
            } else {
                sanitize_id(sub.tool.as_str())
            }
        } else {
            format!("{}-{}", sanitize_id(&sub.root_dir), sanitize_id(sub.tool.as_str()))
        };
        let mut candidate = if base.is_empty() { "job".to_owned() } else { base };
        if !candidate.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') {
            candidate = format!("job-{candidate}");
        }
        let mut unique = candidate.clone();
        let mut n = 2usize;
        while !used.insert(unique.clone()) {
            unique = format!("{candidate}-{n}");
            n += 1;
        }
        sub.id = unique;
    }
}

/// Converts an arbitrary path/name into a valid YAML workflow job id (`[a-zA-Z0-9_-]+`).
pub fn sanitize_id(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

fn toml_string_list(v: Option<&toml::Value>) -> Vec<String> {
    v.and_then(toml::Value::as_array).into_iter().flatten().filter_map(toml::Value::as_str).map(str::to_owned).collect()
}

fn json_string_list(v: Option<&Json>) -> Vec<String> {
    v.and_then(Json::as_array).into_iter().flatten().filter_map(Json::as_str).map(str::to_owned).collect()
}

fn dedup_sorted(v: &mut Vec<String>) {
    v.sort();
    v.dedup();
}
