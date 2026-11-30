//! Pure deterministic version-manager & toolchain pin discovery (AD-3, CI-W1-B).
//!
//! Discovers toolchain pins from:
//! - `.mise.toml` / `mise.toml`
//! - `flake.nix` (plus `flake.lock` digest when present)
//! - `.tool-versions`
//! - `rust-toolchain.toml` / `rust-toolchain`
//! - `.nvmrc` / `.node-version`
//! - `.python-version`
//! - `package.json` (`packageManager`, `engines.node`)
//! - `go.mod` / `go.work` (`go`, `toolchain` directives)
//! - `global.json` (`.NET` SDK)
//! - `.swift-version`
//! - `build.zig.zon` (`.minimum_zig_version`)
//! - `.java-version` / `.sdkmanrc`

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::snapshot::{Snapshot, ancestor_dirs, join_file, path_base, path_dir};

/// Which version manager or toolchain manifest declared a [`ToolchainPin`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VersionManager {
    Mise,
    NixFlake,
    ToolVersions,
    RustToolchain,
    NodeVersion,
    PythonVersion,
    PackageManagerField,
    PackageEngines,
    GoDirective,
    DotNetGlobalJson,
    SwiftVersion,
    ZigZon,
    JavaVersion,
}

impl VersionManager {
    /// Explicit precedence within the same directory (lower wins):
    /// dedicated tool pin file > `packageManager` > `.mise.toml` > `.tool-versions` >
    /// `flake.nix` > `package.json` `engines`.
    pub fn precedence(self) -> u8 {
        match self {
            Self::RustToolchain
            | Self::NodeVersion
            | Self::PythonVersion
            | Self::GoDirective
            | Self::DotNetGlobalJson
            | Self::SwiftVersion
            | Self::ZigZon
            | Self::JavaVersion => 0,
            Self::PackageManagerField => 1,
            Self::Mise => 2,
            Self::ToolVersions => 3,
            Self::NixFlake => 4,
            Self::PackageEngines => 5,
        }
    }
}

/// One pinned toolchain or runtime version discovered in the repository snapshot.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ToolchainPin {
    /// Canonical tool identifier (`rust`, `node`, `python`, `go`, `java`, `zig`, `cmake`,
    /// `meson`, `dotnet`, `swift`, `pnpm`, `yarn`, `bun`, `npm`, `uv`, `poetry`, `pdm`, `nix`).
    pub tool: String,
    /// Pinned version, channel, or lock identifier (e.g. `"1.82.0"`, `"22"`, `"3.12"`, `"flake"`).
    pub version: String,
    pub manager: VersionManager,
    /// Repository-relative source file that declared this pin.
    pub source_file: String,
    /// Directory scope (`""` for repo root, `"ui"` for nested subproject).
    pub scope_dir: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub components: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<String>,
}

/// Canonicalizes common version-manager tool aliases (e.g. `nodejs` -> `node`, `golang` -> `go`).
pub fn canonical_tool_name(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "nodejs" | "node.js" => "node".to_owned(),
        "golang" => "go".to_owned(),
        "python3" => "python".to_owned(),
        "rustc" | "cargo" | "rustup" => "rust".to_owned(),
        "dotnet-core" | "dotnet-sdk" => "dotnet".to_owned(),
        "openjdk" | "jdk" => "java".to_owned(),
        other => other.to_owned(),
    }
}

/// Scans `filtered_paths` (already bounded-depth and `.gitignore`-filtered) in `snapshot`
/// for every version-manager and toolchain pin.
pub fn scan_toolchains(snapshot: &Snapshot, filtered_paths: &[String]) -> Vec<ToolchainPin> {
    let mut pins = Vec::new();
    for path in filtered_paths {
        let base = path_base(path);
        let dir = path_dir(path);
        match base {
            ".mise.toml" | "mise.toml" => parse_mise_toml(snapshot, path, dir, &mut pins),
            "flake.nix" => parse_nix_flake(snapshot, path, dir, &mut pins),
            ".tool-versions" => parse_tool_versions(snapshot, path, dir, &mut pins),
            "rust-toolchain.toml" => parse_rust_toolchain_toml(snapshot, path, dir, &mut pins),
            "rust-toolchain" => parse_rust_toolchain_plain(snapshot, path, dir, &mut pins),
            ".nvmrc" | ".node-version" => parse_simple_version(snapshot, path, dir, "node", VersionManager::NodeVersion, &mut pins),
            ".python-version" => parse_simple_version(snapshot, path, dir, "python", VersionManager::PythonVersion, &mut pins),
            ".swift-version" => parse_simple_version(snapshot, path, dir, "swift", VersionManager::SwiftVersion, &mut pins),
            ".java-version" => parse_simple_version(snapshot, path, dir, "java", VersionManager::JavaVersion, &mut pins),
            ".sdkmanrc" => parse_sdkmanrc(snapshot, path, dir, &mut pins),
            "package.json" => parse_package_json_pins(snapshot, path, dir, &mut pins),
            "go.mod" | "go.work" => parse_go_directives(snapshot, path, dir, &mut pins),
            "global.json" => parse_dotnet_global_json(snapshot, path, dir, &mut pins),
            "build.zig.zon" => parse_zig_zon(snapshot, path, dir, &mut pins),
            _ => {}
        }
    }
    pins.sort();
    pins.dedup();
    pins
}

/// Selects the effective toolchain pins in scope for a subproject at `dir` given the tools its
/// ecosystem uses. Closer directories win over parent directories for the same tool; within the
/// same directory, explicit [`VersionManager::precedence`] wins (dedicated tool file >
/// `packageManager` > `.mise.toml` > `.tool-versions` > `flake.nix` > `engines`).
pub fn pins_for_subproject(all_pins: &[ToolchainPin], dir: &str, relevant_tools: &[&str]) -> Vec<ToolchainPin> {
    let ancestors = ancestor_dirs(dir);
    let mut chosen: BTreeMap<String, ToolchainPin> = BTreeMap::new();
    // Walk from closest directory up to root so nearer pins win per tool.
    for anc in ancestors {
        let mut here: Vec<&ToolchainPin> = all_pins
            .iter()
            .filter(|pin| pin.scope_dir == anc && (relevant_tools.contains(&pin.tool.as_str()) || pin.tool == "nix"))
            .collect();
        here.sort_by(|a, b| {
            a.manager
                .precedence()
                .cmp(&b.manager.precedence())
                .then_with(|| a.source_file.cmp(&b.source_file))
                .then_with(|| a.version.cmp(&b.version))
        });
        for pin in here {
            chosen.entry(pin.tool.clone()).or_insert_with(|| pin.clone());
        }
    }
    chosen.into_values().collect()
}

/// Computes a deterministic 16-hex-character toolchain digest over the tool name and its
/// effective [`ToolchainPin`]s (for CoW volume isolation & cache keys).
pub fn compute_toolchain_digest(tool_label: &str, pins: &[ToolchainPin]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"kiln-polyglot-toolchain/v1\n");
    hasher.update(tool_label.as_bytes());
    hasher.update(b"\n");
    let mut sorted: Vec<&ToolchainPin> = pins.iter().collect();
    sorted.sort();
    for pin in sorted {
        hasher.update(pin.tool.as_bytes());
        hasher.update(b"=");
        hasher.update(pin.version.as_bytes());
        if !pin.components.is_empty() {
            hasher.update(b";components=");
            hasher.update(pin.components.join(",").as_bytes());
        }
        if !pin.targets.is_empty() {
            hasher.update(b";targets=");
            hasher.update(pin.targets.join(",").as_bytes());
        }
        hasher.update(b"\n");
    }
    let digest = hasher.finalize();
    let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    hex
}

fn parse_mise_toml(snapshot: &Snapshot, path: &str, dir: &str, out: &mut Vec<ToolchainPin>) {
    let Some(text) = snapshot.file(path) else {
        // Path present without content: still record mise presence.
        out.push(ToolchainPin {
            tool: "mise".to_owned(),
            version: "declared".to_owned(),
            manager: VersionManager::Mise,
            source_file: path.to_owned(),
            scope_dir: dir.to_owned(),
            components: Vec::new(),
            targets: Vec::new(),
        });
        return;
    };
    let Ok(doc) = text.parse::<toml::Table>() else { return };
    let Some(tools) = doc.get("tools").and_then(toml::Value::as_table) else { return };
    for (raw_tool, val) in tools {
        let tool = canonical_tool_name(raw_tool);
        if let Some(version) = mise_tool_version(val) {
            out.push(ToolchainPin {
                tool,
                version,
                manager: VersionManager::Mise,
                source_file: path.to_owned(),
                scope_dir: dir.to_owned(),
                components: Vec::new(),
                targets: Vec::new(),
            });
        }
    }
}

fn mise_tool_version(val: &toml::Value) -> Option<String> {
    match val {
        toml::Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        toml::Value::Integer(n) => Some(n.to_string()),
        toml::Value::Float(f) => Some(f.to_string()),
        toml::Value::Table(t) => t.get("version").and_then(mise_tool_version),
        toml::Value::Array(arr) => arr.first().and_then(mise_tool_version),
        _ => None,
    }
}

fn parse_nix_flake(snapshot: &Snapshot, path: &str, dir: &str, out: &mut Vec<ToolchainPin>) {
    let lock_path = join_file(dir, "flake.lock");
    let version = if let Some(lock_text) = snapshot.file(&lock_path) {
        let digest = Sha256::digest(lock_text.as_bytes());
        let short: String = digest.iter().take(6).map(|b| format!("{b:02x}")).collect();
        format!("flake-lock:{short}")
    } else if snapshot.exists(&lock_path) {
        "flake.lock".to_owned()
    } else {
        "flake".to_owned()
    };
    out.push(ToolchainPin {
        tool: "nix".to_owned(),
        version,
        manager: VersionManager::NixFlake,
        source_file: path.to_owned(),
        scope_dir: dir.to_owned(),
        components: Vec::new(),
        targets: Vec::new(),
    });
}

fn parse_tool_versions(snapshot: &Snapshot, path: &str, dir: &str, out: &mut Vec<ToolchainPin>) {
    let Some(text) = snapshot.file(path) else { return };
    for line in text.lines() {
        let clean = line.split('#').next().unwrap_or_default().trim();
        if clean.is_empty() {
            continue;
        }
        let mut parts = clean.split_whitespace();
        let (Some(raw_tool), Some(version)) = (parts.next(), parts.next()) else { continue };
        out.push(ToolchainPin {
            tool: canonical_tool_name(raw_tool),
            version: version.to_owned(),
            manager: VersionManager::ToolVersions,
            source_file: path.to_owned(),
            scope_dir: dir.to_owned(),
            components: Vec::new(),
            targets: Vec::new(),
        });
    }
}

fn parse_rust_toolchain_toml(snapshot: &Snapshot, path: &str, dir: &str, out: &mut Vec<ToolchainPin>) {
    let Some(text) = snapshot.file(path) else {
        out.push(ToolchainPin {
            tool: "rust".to_owned(),
            version: "declared".to_owned(),
            manager: VersionManager::RustToolchain,
            source_file: path.to_owned(),
            scope_dir: dir.to_owned(),
            components: Vec::new(),
            targets: Vec::new(),
        });
        return;
    };
    let Ok(doc) = text.parse::<toml::Table>() else { return };
    let Some(tc) = doc.get("toolchain").and_then(toml::Value::as_table) else { return };
    let version = tc.get("channel").and_then(toml::Value::as_str).map(str::trim).filter(|s| !s.is_empty()).unwrap_or("stable").to_owned();
    let mut components: Vec<String> = tc
        .get("components")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_str)
        .map(str::to_owned)
        .collect();
    components.sort();
    let mut targets: Vec<String> = tc
        .get("targets")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_str)
        .map(str::to_owned)
        .collect();
    targets.sort();
    out.push(ToolchainPin {
        tool: "rust".to_owned(),
        version,
        manager: VersionManager::RustToolchain,
        source_file: path.to_owned(),
        scope_dir: dir.to_owned(),
        components,
        targets,
    });
}

fn parse_rust_toolchain_plain(snapshot: &Snapshot, path: &str, dir: &str, out: &mut Vec<ToolchainPin>) {
    // Legacy `rust-toolchain` can be either a plain channel name or TOML.
    if let Some(text) = snapshot.file(path) {
        if text.contains("[toolchain]") {
            parse_rust_toolchain_toml(snapshot, path, dir, out);
            return;
        }
        if let Some(line) = first_meaningful_line(text) {
            out.push(ToolchainPin {
                tool: "rust".to_owned(),
                version: line.to_owned(),
                manager: VersionManager::RustToolchain,
                source_file: path.to_owned(),
                scope_dir: dir.to_owned(),
                components: Vec::new(),
                targets: Vec::new(),
            });
        }
    } else {
        out.push(ToolchainPin {
            tool: "rust".to_owned(),
            version: "declared".to_owned(),
            manager: VersionManager::RustToolchain,
            source_file: path.to_owned(),
            scope_dir: dir.to_owned(),
            components: Vec::new(),
            targets: Vec::new(),
        });
    }
}

fn parse_simple_version(snapshot: &Snapshot, path: &str, dir: &str, tool: &str, manager: VersionManager, out: &mut Vec<ToolchainPin>) {
    let version = match snapshot.file(path).and_then(first_meaningful_line) {
        Some(line) => line.strip_prefix('v').unwrap_or(line).to_owned(),
        None if snapshot.file(path).is_none() => "declared".to_owned(),
        None => return,
    };
    out.push(ToolchainPin {
        tool: tool.to_owned(),
        version,
        manager,
        source_file: path.to_owned(),
        scope_dir: dir.to_owned(),
        components: Vec::new(),
        targets: Vec::new(),
    });
}

fn parse_sdkmanrc(snapshot: &Snapshot, path: &str, dir: &str, out: &mut Vec<ToolchainPin>) {
    let Some(text) = snapshot.file(path) else { return };
    for line in text.lines() {
        let clean = line.split('#').next().unwrap_or_default().trim();
        let Some((k, v)) = clean.split_once('=') else { continue };
        let (k, v) = (k.trim(), v.trim());
        if !k.is_empty() && !v.is_empty() {
            out.push(ToolchainPin {
                tool: canonical_tool_name(k),
                version: v.to_owned(),
                manager: VersionManager::JavaVersion,
                source_file: path.to_owned(),
                scope_dir: dir.to_owned(),
                components: Vec::new(),
                targets: Vec::new(),
            });
        }
    }
}

fn parse_package_json_pins(snapshot: &Snapshot, path: &str, dir: &str, out: &mut Vec<ToolchainPin>) {
    let Some(text) = snapshot.file(path) else { return };
    let Ok(doc) = serde_json::from_str::<serde_json::Value>(text) else { return };
    if let Some(pm) = doc.get("packageManager").and_then(serde_json::Value::as_str) {
        // e.g. "pnpm@9.12.0+sha512..." -> ("pnpm", "9.12.0")
        if let Some((name, ver_rest)) = pm.trim().split_once('@') {
            let ver = ver_rest.split('+').next().unwrap_or(ver_rest).trim();
            if !name.is_empty() && !ver.is_empty() {
                out.push(ToolchainPin {
                    tool: canonical_tool_name(name),
                    version: ver.to_owned(),
                    manager: VersionManager::PackageManagerField,
                    source_file: path.to_owned(),
                    scope_dir: dir.to_owned(),
                    components: Vec::new(),
                    targets: Vec::new(),
                });
            }
        }
    }
    if let Some(node_ver) = doc.get("engines").and_then(|e| e.get("node")).and_then(serde_json::Value::as_str) {
        let trimmed = node_ver.trim();
        if !trimmed.is_empty() {
            out.push(ToolchainPin {
                tool: "node".to_owned(),
                version: trimmed.to_owned(),
                manager: VersionManager::PackageEngines,
                source_file: path.to_owned(),
                scope_dir: dir.to_owned(),
                components: Vec::new(),
                targets: Vec::new(),
            });
        }
    }
}

fn parse_go_directives(snapshot: &Snapshot, path: &str, dir: &str, out: &mut Vec<ToolchainPin>) {
    let Some(text) = snapshot.file(path) else { return };
    let mut go_ver: Option<String> = None;
    let mut toolchain_ver: Option<String> = None;
    for line in text.lines() {
        let clean = line.split("//").next().unwrap_or_default().trim();
        if let Some(rest) = clean.strip_prefix("toolchain ") {
            let v = rest.trim().strip_prefix("go").unwrap_or(rest.trim());
            if !v.is_empty() {
                toolchain_ver = Some(v.to_owned());
            }
        } else if let Some(rest) = clean.strip_prefix("go ") {
            let v = rest.trim();
            if !v.is_empty() && go_ver.is_none() {
                go_ver = Some(v.to_owned());
            }
        }
    }
    if let Some(ver) = toolchain_ver.or(go_ver) {
        out.push(ToolchainPin {
            tool: "go".to_owned(),
            version: ver,
            manager: VersionManager::GoDirective,
            source_file: path.to_owned(),
            scope_dir: dir.to_owned(),
            components: Vec::new(),
            targets: Vec::new(),
        });
    }
}

fn parse_dotnet_global_json(snapshot: &Snapshot, path: &str, dir: &str, out: &mut Vec<ToolchainPin>) {
    let Some(text) = snapshot.file(path) else { return };
    let Ok(doc) = serde_json::from_str::<serde_json::Value>(text) else { return };
    if let Some(ver) = doc.get("sdk").and_then(|s| s.get("version")).and_then(serde_json::Value::as_str) {
        let trimmed = ver.trim();
        if !trimmed.is_empty() {
            out.push(ToolchainPin {
                tool: "dotnet".to_owned(),
                version: trimmed.to_owned(),
                manager: VersionManager::DotNetGlobalJson,
                source_file: path.to_owned(),
                scope_dir: dir.to_owned(),
                components: Vec::new(),
                targets: Vec::new(),
            });
        }
    }
}

fn parse_zig_zon(snapshot: &Snapshot, path: &str, dir: &str, out: &mut Vec<ToolchainPin>) {
    let Some(text) = snapshot.file(path) else { return };
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix(".minimum_zig_version")
            && let Some((_, rhs)) = rest.split_once('=')
        {
            let ver = rhs.trim().trim_end_matches(',').trim().trim_matches('"');
            if !ver.is_empty() {
                out.push(ToolchainPin {
                    tool: "zig".to_owned(),
                    version: ver.to_owned(),
                    manager: VersionManager::ZigZon,
                    source_file: path.to_owned(),
                    scope_dir: dir.to_owned(),
                    components: Vec::new(),
                    targets: Vec::new(),
                });
                break;
            }
        }
    }
}

fn first_meaningful_line(text: &str) -> Option<&str> {
    text.lines().map(|l| l.split('#').next().unwrap_or_default().trim()).find(|l| !l.is_empty())
}

/// Deduplicates toolchain source files referenced by a subproject's effective pins.
pub fn toolchain_source_files(pins: &[ToolchainPin]) -> Vec<String> {
    let set: BTreeSet<&str> = pins.iter().map(|p| p.source_file.as_str()).collect();
    set.into_iter().map(str::to_owned).collect()
}
