//! Where a package comes from, read into files for [`super::detect::read`]: a link (a GitHub page
//! or any git URL, fetched at one commit with the server's git credentials), an upload (a `.zip`, a
//! `.tar.gz` or one `.md`), words written in the page, or a folder on the agent's machine.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::detect::{File, Limits};
use crate::hub::Hub;

/// Maximum package files read from a source by default (W20-R01).
pub const MAX_FILES: usize = super::detect::MAX_FILES;
/// Maximum single file size in bytes read into a package by default (16 MiB).
pub const MAX_FILE: u64 = super::detect::MAX_FILE;
/// Maximum total bytes loaded across a single package by default (64 MiB).
pub const MAX_TOTAL: u64 = super::detect::MAX_TOTAL;

/// Maximum directory depth scanned during Phase-1 skill discovery (matches `kiln_ci::skills::DEPTH`).
const MAX_SCAN_DEPTH: usize = super::detect::DEPTH;

/// Safety cap on metadata-only directory entries inspected during Phase-1 discovery, preventing
/// pathological filesystems from stalling a scan while allowing large monorepos (50k+ files).
const MAX_SCAN_ENTRIES: usize = 2_000_000;

/// VCS/dependency/venv directories skipped during Phase-2 targeted directory reads (applied ONLY
/// to directories, never to regular files — so `bin/build`, `hooks/dist/index.js`, etc. are kept).
const SKIP_TREE_DIRS: &[&str] = &[".git", "node_modules", "__pycache__", ".venv", "venv"];

/// Directories skipped during Phase-1 `SKILL.md` discovery (applied ONLY to directories, before
/// counting or descending — matching `kiln_ci::skills::SKIPPED`).
const SKIP_DISCOVER_DIRS: &[&str] = &[".git", "node_modules", "__pycache__", ".venv", "venv", "target", "dist", "build", ".next", ".cache", "deprecated", "misc"];

/// Root marketplace manifests checked in priority order (matching `kiln_ci::skills::marketplace`).
const MARKETPLACE_MANIFESTS: &[&str] = &[".claude-plugin/marketplace.json", ".cursor-plugin/marketplace.json"];

/// Plugin manifests checked in priority order (matching `kiln_ci::skills::manifest`).
const PLUGIN_MANIFESTS: &[&str] = &[".claude-plugin/plugin.json", ".cursor-plugin/plugin.json", ".codex-plugin/plugin.json", "plugin.json"];

/// Where a package came from, as kept with it and shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Source {
    /// "link", "folder", "upload" or "write".
    pub kind: String,
    /// What it's shown as: `cursor/plugins`, `adacachy:~/skills/perf`, `release-notes.md`.
    pub label: String,
    /// A link's git URL, to fetch again for its updates.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
    /// The branch or tag the link named ("": its default branch).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub git_ref: String,
    /// The folder or file in it the link named.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub path: String,
    /// A marketplace plugin chosen explicitly, so updates select the same entry.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub plugin: String,
    /// A folder's machine.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub machine: String,
}

/// A link, read: its git URL, the branch or tag it names, the folder or file in it, and its label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub url: String,
    pub git_ref: String,
    pub path: String,
    pub label: String,
}

/// Reads a link: `github.com/owner/repo`, with `/tree/<ref>/<path>` or `/blob/<ref>/<path>`, with or
/// without its scheme; or any other git URL (https, ssh, `git@host:path`) as it is.
pub fn link(text: &str) -> Result<Link, String> {
    let t = text.trim().trim_end_matches('/');
    if t.is_empty() {
        return Err("a link to a repository".into());
    }
    if t.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("a link has no spaces".into());
    }
    let bare = t.strip_prefix("https://").or_else(|| t.strip_prefix("http://")).unwrap_or(t);
    if let Some(rest) = bare.strip_prefix("github.com/").or_else(|| bare.strip_prefix("www.github.com/")) {
        let segs: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
        let (Some(owner), Some(repo)) = (segs.first(), segs.get(1)) else { return Err("a GitHub link names its owner and repository: github.com/owner/repo".into()) };
        let repo = repo.trim_end_matches(".git");
        let ok = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) && !s.starts_with('.');
        if !ok(owner) || !ok(repo) {
            return Err(format!("{owner}/{repo} isn't a GitHub repository's name"));
        }
        let (git_ref, path) = match segs.get(2) {
            Some(&("tree" | "blob")) => (segs.get(3).map(|s| (*s).to_owned()).unwrap_or_default(), segs.get(4..).map(|p| p.join("/")).unwrap_or_default()),
            Some(_) => return Err("a GitHub link to a folder is …/tree/<branch>/<folder>".into()),
            None => (String::new(), String::new()),
        };
        if path.split('/').any(|s| s == "..") {
            return Err("a link's folder stays in its repository".into());
        }
        return Ok(Link { url: format!("https://github.com/{owner}/{repo}.git"), git_ref, label: format!("{owner}/{repo}"), path });
    }
    if t.starts_with("https://") || t.starts_with("http://") || t.starts_with("ssh://") || t.starts_with("git@") {
        let label = t.trim_end_matches(".git").rsplit(['/', ':']).take(2).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("/");
        return Ok(Link { url: t.to_owned(), git_ref: String::new(), path: String::new(), label });
    }
    Err("a link starts https://, ssh:// or git@ (or github.com/owner/repo)".into())
}

fn clean_rel(p: &str) -> Option<String> {
    let normalized = p.replace('\\', "/");
    if normalized.starts_with('/') || normalized.contains([':', '\0']) {
        return None;
    }
    let mut parts = Vec::new();
    for s in normalized.split('/') {
        match s {
            "" | "." => {}
            ".." => return None,
            s if s.eq_ignore_ascii_case(".git") => return None,
            s => parts.push(s),
        }
    }
    Some(parts.join("/"))
}

fn join_rel(root: &str, rel: &str) -> String {
    if root.is_empty() {
        rel.to_owned()
    } else if rel.is_empty() {
        root.to_owned()
    } else {
        format!("{root}/{rel}")
    }
}

fn base_name(path: &str) -> &str {
    path.rfind('/').and_then(|i| path.get(i + 1..)).unwrap_or(path)
}

fn under_dir<'a>(path: &'a str, dir: &str) -> Option<&'a str> {
    if dir.is_empty() {
        return Some(path);
    }
    path.strip_prefix(dir)?.strip_prefix('/')
}

fn manifest_named_dirs(m: Option<&Value>, key: &str, root: &str, default: &str) -> Vec<String> {
    let join = |p: &str| clean_rel(p).map(|p| join_rel(root, &p));
    match m.and_then(|m| m.get(key)) {
        Some(Value::String(s)) => join(s).into_iter().collect(),
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).filter_map(join).collect(),
        _ => join(default).into_iter().collect(),
    }
}

fn marketplace_plugin_source(p: &Value) -> Option<String> {
    match p.get("source") {
        Some(Value::String(s)) => clean_rel(s),
        Some(Value::Object(o)) => o.get("path").and_then(Value::as_str).and_then(clean_rel),
        _ => None,
    }
}

fn skipped_name(name: &std::ffi::OsStr, list: &[&str]) -> bool {
    list.iter().any(|skip| name == *skip)
}

/// Phase-1 + Phase-2 targeted package file collector under `root`.
struct Collector<'a> {
    root: &'a Path,
    root_canon: PathBuf,
    limits: Limits,
    out: Vec<File>,
    seen: HashMap<String, usize>,
    total: u64,
}

impl<'a> Collector<'a> {
    fn new(root: &'a Path, limits: Limits) -> std::io::Result<Self> {
        let root_canon = std::fs::canonicalize(root)?;
        Ok(Self { root, root_canon, limits, out: Vec::new(), seen: HashMap::new(), total: 0 })
    }

    fn max_read_total(&self) -> u64 {
        self.limits.max_total_bytes.saturating_mul(4)
    }

    /// Resolves `rel` inside `self.root`, refusing path traversal, `.git` segments, any symlink
    /// component along the path (including internal symlinks like `hooks -> .git`), or targets
    /// escaping `root_canon`.
    fn safe_path(&self, rel: &str) -> std::io::Result<Option<PathBuf>> {
        let cleaned = clean_rel(rel).ok_or_else(|| std::io::Error::other("a source path stays inside its repository"))?;
        if cleaned.is_empty() {
            return Ok(Some(self.root.to_path_buf()));
        }
        let mut cur = self.root.to_path_buf();
        for seg in cleaned.split('/') {
            cur.push(seg);
            let meta = match std::fs::symlink_metadata(&cur) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e),
            };
            if meta.file_type().is_symlink() {
                return Ok(None);
            }
        }
        let canon = std::fs::canonicalize(&cur)?;
        if !canon.starts_with(&self.root_canon) {
            return Err(std::io::Error::other("a source path stays inside its repository"));
        }
        Ok(Some(cur))
    }

    fn read_file(&mut self, rel: &str, optional_oversize: bool) -> std::io::Result<Option<Vec<u8>>> {
        let Some(cleaned) = clean_rel(rel) else {
            return Err(std::io::Error::other("a source path stays inside its repository"));
        };
        if cleaned.is_empty() {
            return Ok(None);
        }
        if let Some(&idx) = self.seen.get(&cleaned) {
            return Ok(self.out.get(idx).map(|f| f.bytes.clone()));
        }
        let Some(abs) = self.safe_path(&cleaned)? else {
            return Ok(None);
        };
        let lmeta = std::fs::symlink_metadata(&abs)?;
        if lmeta.file_type().is_symlink() || !lmeta.is_file() {
            return Ok(None);
        }
        let len = lmeta.len();
        if len > self.limits.max_file_bytes {
            if optional_oversize {
                return Ok(None);
            }
            return Err(std::io::Error::other(format!("{} is over the {} byte file limit", abs.display(), self.limits.max_file_bytes)));
        }
        if self.out.len() >= self.limits.max_files {
            return Err(std::io::Error::other(format!("the source holds more than {} package files", self.limits.max_files)));
        }
        let next_total = self.total.saturating_add(len);
        if next_total > self.max_read_total() {
            if optional_oversize {
                return Ok(None);
            }
            return Err(std::io::Error::other(format!("more than {} bytes", self.max_read_total())));
        }
        let bytes = std::fs::read(&abs)?;
        self.total = self.total.saturating_add(bytes.len() as u64);
        let idx = self.out.len();
        self.seen.insert(cleaned.clone(), idx);
        self.out.push(File { path: cleaned, bytes: bytes.clone(), exec: executable(&lmeta) });
        Ok(Some(bytes))
    }

    fn read_json(&mut self, rel: &str) -> std::io::Result<Option<Value>> {
        let Some(bytes) = self.read_file(rel, false)? else {
            return Ok(None);
        };
        Ok(serde_json::from_slice(&bytes).ok())
    }

    /// Reads top-level `.md` files directly inside `dir_rel` (used for manifest `agents` folders).
    fn read_top_md(&mut self, dir_rel: &str) -> std::io::Result<()> {
        let Some(abs) = self.safe_path(dir_rel)? else {
            return Ok(());
        };
        if !abs.is_dir() {
            return Ok(());
        }
        let mut entries: Vec<std::fs::DirEntry> = std::fs::read_dir(&abs)?.collect::<Result<_, _>>()?;
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for e in entries {
            let ft = e.file_type()?;
            if ft.is_symlink() || !ft.is_file() {
                continue;
            }
            let name = e.file_name();
            let name_str = name.to_string_lossy();
            if !name_str.ends_with(".md") {
                continue;
            }
            let rel = join_rel(dir_rel, &name_str);
            self.read_file(&rel, false)?;
        }
        Ok(())
    }

    /// Phase 2: reads every file inside an identified package/skill directory `dir_rel`, skipping
    /// `SKIP_TREE_DIRS` (only for directories, never regular files) before descending, with
    /// symlink-loop protection.
    fn read_dir_tree(&mut self, dir_rel: &str) -> std::io::Result<()> {
        let Some(start) = self.safe_path(dir_rel)? else {
            return Ok(());
        };
        if !start.is_dir() {
            return Ok(());
        }
        let mut visited_dirs: HashSet<PathBuf> = HashSet::new();
        let start_canon = std::fs::canonicalize(&start)?;
        if !start_canon.starts_with(&self.root_canon) {
            return Err(std::io::Error::other("a source path stays inside its repository"));
        }
        visited_dirs.insert(start_canon);
        let mut stack: Vec<(PathBuf, String, usize)> = vec![(start, dir_rel.to_owned(), 0)];
        while let Some((abs_dir, rel_dir, depth)) = stack.pop() {
            let mut entries: Vec<std::fs::DirEntry> = std::fs::read_dir(&abs_dir)?.collect::<Result<_, _>>()?;
            entries.sort_by_key(std::fs::DirEntry::file_name);
            for e in entries {
                let ft = e.file_type()?;
                if ft.is_symlink() {
                    continue;
                }
                let name = e.file_name();
                let p = e.path();
                let child_rel = join_rel(&rel_dir, &name.to_string_lossy());
                if ft.is_dir() {
                    if skipped_name(&name, SKIP_TREE_DIRS) || depth >= MAX_SCAN_DEPTH {
                        continue;
                    }
                    let Ok(canon) = std::fs::canonicalize(&p) else { continue };
                    if !canon.starts_with(&self.root_canon) || !visited_dirs.insert(canon) {
                        continue;
                    }
                    stack.push((p, child_rel, depth + 1));
                    continue;
                }
                if !ft.is_file() {
                    continue;
                }
                self.read_file(&child_rel, false)?;
            }
        }
        Ok(())
    }

    /// Phase 1: metadata-only walk under `start_rel` to locate every directory holding a `SKILL.md`
    /// (outermost only), skipping `SKIP_DISCOVER_DIRS` and dot-folders (only for directories)
    /// before counting or descending, never reading unrelated file contents into RAM. Also detects
    /// a lone `.md` file when no `SKILL.md` directory exists (`Shape::OneSkill`).
    fn discover_skill_dirs(&self, start_rel: &str) -> std::io::Result<(Vec<String>, Option<String>)> {
        let Some(start_abs) = self.safe_path(start_rel)? else {
            return Ok((Vec::new(), None));
        };
        if !start_abs.is_dir() {
            return Ok((Vec::new(), None));
        }
        let start_canon = std::fs::canonicalize(&start_abs)?;
        if !start_canon.starts_with(&self.root_canon) {
            return Err(std::io::Error::other("a source path stays inside its repository"));
        }
        let mut visited_dirs: HashSet<PathBuf> = HashSet::from([start_canon]);
        let mut stack: Vec<(PathBuf, String, usize)> = vec![(start_abs, start_rel.to_owned(), 0)];
        let mut found: Vec<String> = Vec::new();
        let mut scanned_entries: usize = 0;
        let mut regular_files: usize = 0;
        let mut first_md: Option<String> = None;

        while let Some((abs_dir, rel_dir, depth)) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&abs_dir) else { continue };
            let mut subdirs: Vec<(PathBuf, String)> = Vec::new();
            let mut has_skill_md = false;
            for entry in rd {
                let Ok(e) = entry else { continue };
                let Ok(ft) = e.file_type() else { continue };
                if ft.is_symlink() {
                    continue;
                }
                let name = e.file_name();
                let name_str = name.to_string_lossy();
                if ft.is_dir() {
                    // Apply directory skip lists and dot-folder filters ONLY to directories,
                    // BEFORE counting scanned_entries or descending.
                    if skipped_name(&name, SKIP_DISCOVER_DIRS) || name_str.starts_with('.') || depth >= MAX_SCAN_DEPTH {
                        continue;
                    }
                    scanned_entries = scanned_entries.saturating_add(1);
                    if scanned_entries > MAX_SCAN_ENTRIES {
                        break;
                    }
                    let p = e.path();
                    let Ok(canon) = std::fs::canonicalize(&p) else { continue };
                    if !canon.starts_with(&self.root_canon) || !visited_dirs.insert(canon) {
                        continue;
                    }
                    subdirs.push((p, join_rel(&rel_dir, &name_str)));
                    continue;
                }
                if ft.is_file() {
                    scanned_entries = scanned_entries.saturating_add(1);
                    if scanned_entries > MAX_SCAN_ENTRIES {
                        break;
                    }
                    if name == "SKILL.md" {
                        has_skill_md = true;
                    }
                    if regular_files < 2 {
                        regular_files += 1;
                        if regular_files == 1 && name_str.ends_with(".md") {
                            first_md = Some(join_rel(&rel_dir, &name_str));
                        } else {
                            first_md = None;
                        }
                    }
                }
            }
            if has_skill_md {
                // Outermost SKILL.md owns its subtree; no need to descend further during discovery.
                found.push(rel_dir);
                continue;
            }
            subdirs.sort_by(|a, b| b.1.cmp(&a.1));
            for (p, r) in subdirs {
                stack.push((p, r, depth + 1));
            }
        }
        found.sort();
        let mut outermost: Vec<String> = Vec::new();
        for d in found {
            if !outermost.iter().any(|o| under_dir(&d, o).is_some_and(|r| !r.is_empty())) {
                outermost.push(d);
            }
        }
        let lone_md = if outermost.is_empty() && regular_files == 1 { first_md } else { None };
        Ok((outermost, lone_md))
    }

    /// Collects files for one plugin/folder root `root_rel`.
    fn collect_root(&mut self, root_rel: &str, from_marketplace: bool) -> std::io::Result<()> {
        let Some(abs) = self.safe_path(root_rel)? else {
            return Ok(());
        };
        if abs.is_file() {
            self.read_file(root_rel, false)?;
            return Ok(());
        }
        if !abs.is_dir() {
            return Ok(());
        }
        let mut plugin_manifest: Option<Value> = None;
        for m in PLUGIN_MANIFESTS {
            let rel = join_rel(root_rel, m);
            if let Some(v) = self.read_json(&rel)? {
                plugin_manifest = Some(v);
                break;
            }
        }
        if plugin_manifest.is_some() || from_marketplace {
            for sr in manifest_named_dirs(plugin_manifest.as_ref(), "skills", root_rel, "skills") {
                let (skill_dirs, _) = self.discover_skill_dirs(&sr)?;
                for d in skill_dirs {
                    self.read_dir_tree(&d)?;
                }
            }
            for agent_path in manifest_named_dirs(plugin_manifest.as_ref(), "agents", root_rel, "agents") {
                if let Some(a_abs) = self.safe_path(&agent_path)? {
                    if a_abs.is_file() {
                        self.read_file(&agent_path, false)?;
                    } else if a_abs.is_dir() {
                        self.read_top_md(&agent_path)?;
                    }
                }
            }
            self.read_dir_tree(&join_rel(root_rel, "hooks"))?;
            self.read_dir_tree(&join_rel(root_rel, "bin"))?;
            self.read_file(&join_rel(root_rel, ".mcp.json"), false)?;
            return Ok(());
        }
        // No plugin manifest: Phase-1 metadata-only scan for SKILL.md folders, then Phase-2 read of
        // ONLY those skill folders (+ optional root README.md / .mcp.json / hooks when hooks.json exists).
        let (skill_dirs, lone_md) = self.discover_skill_dirs(root_rel)?;
        if !skill_dirs.is_empty() {
            for d in skill_dirs {
                self.read_dir_tree(&d)?;
            }
            self.read_file(&join_rel(root_rel, "README.md"), true)?;
            self.read_file(&join_rel(root_rel, ".mcp.json"), false)?;
            let hooks_json = join_rel(root_rel, "hooks/hooks.json");
            if self.safe_path(&hooks_json)?.is_some_and(|p| p.is_file()) {
                self.read_dir_tree(&join_rel(root_rel, "hooks"))?;
            }
        } else if let Some(md) = lone_md {
            self.read_file(&md, false)?;
        }
        Ok(())
    }
}

/// Two-phase targeted read of `dir` for skills/plugins, skipping generated/VCS folders before
/// counting or descending and never loading unrelated repository files into RAM.
/// W20-R01: enforces package-level ceilings (`limits`) on collected package files.
pub fn walk(dir: &Path) -> std::io::Result<Vec<File>> {
    walk_targeted(dir, None, Limits::default(), true)
}

/// Targeted two-phase walk with explicit `want` (subfolder, file, or marketplace plugin name) and
/// configurable package `limits`. When `collect_all_marketplace` is false and a multi-plugin
/// marketplace is read with `want == None`, only the marketplace manifest is read (enough for
/// `detect::read` to answer `Read::Choose`).
pub fn walk_targeted(dir: &Path, want: Option<&str>, limits: Limits, collect_all_marketplace: bool) -> std::io::Result<Vec<File>> {
    let want = match want.map(str::trim).filter(|s| !s.is_empty()) {
        Some(w) => Some(clean_rel(w).ok_or_else(|| std::io::Error::other("a source path stays inside its repository"))?),
        None => None,
    };
    let mut c = Collector::new(dir, limits)?;
    // Phase 0: read root marketplace manifests first (even when `want` targets a plugin/subfolder).
    let mut marketplace: Option<Value> = None;
    for m in MARKETPLACE_MANIFESTS {
        if let Some(v) = c.read_json(m)? {
            marketplace = Some(v);
            break;
        }
    }
    if let Some(m) = marketplace {
        let plugins: Vec<Value> = m.get("plugins").and_then(Value::as_array).cloned().unwrap_or_default();
        fn named(p: &Value) -> &str {
            p.get("name").and_then(Value::as_str).unwrap_or("")
        }
        match want.as_deref() {
            Some(w) => {
                let w_base = base_name(w);
                if let Some(pick) = plugins.iter().find(|p| named(p) == w_base || marketplace_plugin_source(p).as_deref() == Some(w_base)) {
                    if let Some(src_dir) = marketplace_plugin_source(pick) {
                        c.collect_root(&src_dir, true)?;
                    }
                } else {
                    // Link into a folder of a repository with a marketplace that doesn't name it.
                    c.collect_root(w, false)?;
                }
            }
            None if plugins.len() == 1 => {
                if let Some(src_dir) = plugins.first().and_then(marketplace_plugin_source) {
                    c.collect_root(&src_dir, true)?;
                }
            }
            None if collect_all_marketplace => {
                for p in &plugins {
                    if let Some(src_dir) = marketplace_plugin_source(p) {
                        c.collect_root(&src_dir, true)?;
                    }
                }
            }
            None => {}
        }
    } else {
        let root_rel = want.as_deref().unwrap_or("");
        c.collect_root(root_rel, false)?;
    }
    c.out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(c.out)
}

#[cfg(unix)]
fn executable(m: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    m.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn executable(_: &std::fs::Metadata) -> bool {
    false
}

/// Removes orphaned `fetch-*` temp directories under `skills_dir` left behind by a crashed or
/// killed process. Only directories whose name starts with `fetch-` are removed.
pub fn sweep_orphaned_fetches(skills_dir: &Path) -> usize {
    sweep_orphaned_fetches_before(skills_dir, None)
}

/// Like [`sweep_orphaned_fetches`], removing only `fetch-*` directories whose modification time is
/// at or before `cutoff` (when `Some`).
pub fn sweep_orphaned_fetches_before(skills_dir: &Path, cutoff: Option<SystemTime>) -> usize {
    let Ok(rd) = std::fs::read_dir(skills_dir) else {
        return 0;
    };
    let mut swept = 0usize;
    for entry in rd.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with("fetch-") {
            continue;
        }
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() || !ft.is_dir() {
            continue;
        }
        if let Some(before) = cutoff {
            let Ok(mtime) = entry.metadata().and_then(|m| m.modified()) else { continue };
            if mtime > before {
                continue;
            }
        }
        if std::fs::remove_dir_all(entry.path()).is_ok() {
            swept += 1;
        }
    }
    if swept > 0 {
        tracing::info!(swept, dir = %skills_dir.display(), "swept orphaned skills fetch temp directories");
    }
    swept
}

/// A link fetched at one commit: its files and the commit. Into a folder of its own under the
/// server's data (never `/tmp`), gone when this returns.
pub async fn fetch(hub: &Hub, l: &Link) -> anyhow::Result<(Vec<File>, String)> {
    let want = (!l.path.is_empty()).then_some(l.path.as_str());
    fetch_wanted(hub, l, want).await
}

/// RAII guard that schedules non-blocking cleanup of a temporary `fetch-*` directory if the
/// enclosing `fetch_wanted` future is cancelled/dropped before normal cleanup completes.
struct FetchDirGuard(Option<PathBuf>);

impl FetchDirGuard {
    fn disarm(&mut self) -> Option<PathBuf> {
        self.0.take()
    }
}

impl Drop for FetchDirGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            crate::rt::spawn(async move {
                let _ = crate::rt::blocking(move || std::fs::remove_dir_all(&dir)).await;
            });
        }
    }
}

/// Like [`fetch`], scoped to `want` (explicit marketplace plugin name or link subfolder/file) and
/// respecting `[skills]` config limits.
pub async fn fetch_wanted(hub: &Hub, l: &Link, want: Option<&str>) -> anyhow::Result<(Vec<File>, String)> {
    let dir = hub.cfg.data("skills").join(format!("fetch-{}", crate::util::new_id()));
    let mut guard = FetchDirGuard(Some(dir.clone()));
    let d = dir.to_string_lossy().into_owned();
    let limits = hub.cfg.skills.limits();
    let want = want.map(str::to_owned);
    let got = async {
        crate::rt::blocking({
            let dir = dir.clone();
            move || std::fs::create_dir_all(&dir)
        })
        .await??;
        let timeout = crate::gitops::GIT_TIMEOUT;
        let branch = if l.git_ref.is_empty() { None } else { Some(l.git_ref.as_str()) };
        let mut clone = vec!["clone", "--quiet", "--depth", "1", "--no-tags"];
        if let Some(b) = branch {
            clone.extend(["--branch", b]);
        }
        clone.extend(["--", l.url.as_str(), d.as_str()]);
        if let Err(e) = crate::gitops::run_git(hub, &clone, timeout).await {
            // A commit, not a branch or tag: fetched by itself.
            let Some(sha) = branch.filter(|b| b.len() >= 7 && b.chars().all(|c| c.is_ascii_hexdigit())) else { return Err(e) };
            crate::gitops::run_git(hub, &["init", "--quiet", &d], timeout).await?;
            crate::gitops::run_git(hub, &["-C", &d, "fetch", "--quiet", "--depth", "1", "--", &l.url, sha], timeout).await?;
            crate::gitops::run_git(hub, &["-C", &d, "checkout", "--quiet", "--detach", "FETCH_HEAD"], timeout).await?;
        }
        let sha = String::from_utf8_lossy(&crate::gitops::run_git(hub, &["-C", &d, "rev-parse", "HEAD"], timeout).await?).trim().to_owned();
        let files = crate::rt::blocking({
            let dir = dir.clone();
            move || walk_targeted(&dir, want.as_deref(), limits, false)
        })
        .await??;
        anyhow::Ok((files, sha))
    }
    .await;
    if let Some(dir) = guard.disarm() {
        let _ = crate::rt::blocking(move || std::fs::remove_dir_all(&dir)).await;
    }
    got
}

/// The commit a link's branch is at now, for an update: `None` when its URL doesn't say.
pub async fn head(hub: &Hub, url: &str, git_ref: &str) -> anyhow::Result<Option<String>> {
    let refs = crate::gitops::ls_remote(hub, url).await?;
    let want = if git_ref.is_empty() { None } else { Some(git_ref) };
    Ok(match want {
        None => refs.get("HEAD").cloned(),
        Some(r) => refs.get(&format!("refs/heads/{r}")).or_else(|| refs.get(&format!("refs/tags/{r}"))).cloned(),
    })
}

/// An upload's files: a `.zip`, a `.tar.gz` (`.tgz`), or one `.md`, by its name. An archive whose
/// every file is in one folder is read from inside it.
pub fn unpack(name: &str, bytes: &[u8]) -> Result<Vec<File>, String> {
    unpack_with_limits(name, bytes, Limits::default())
}

/// Like [`unpack`], holding unpacked files and decompressed bytes to `limits`.
pub fn unpack_with_limits(name: &str, bytes: &[u8], limits: Limits) -> Result<Vec<File>, String> {
    let lower = name.to_ascii_lowercase();
    let mut files = if lower.ends_with(".md") {
        if bytes.len() as u64 > limits.max_file_bytes {
            return Err(format!("{name} is over the {} byte file limit", limits.max_file_bytes));
        }
        let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
        vec![File { path: base.to_owned(), bytes: bytes.to_vec(), exec: false }]
    } else if lower.ends_with(".zip") {
        unzip(bytes, limits)?
    } else if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        untar(bytes, limits)?
    } else {
        return Err("upload a .zip, a .tar.gz or a .md".into());
    };
    files.retain(|f| !archive_ignored(&f.path));
    let first = |f: &File| f.path.split('/').next().unwrap_or("").to_owned();
    if let Some(top) = files.first().map(first)
        && files.len() > 1
        && files.iter().all(|f| f.path.contains('/') && first(f) == top)
    {
        for f in &mut files {
            f.path = f.path.get(top.len() + 1..).unwrap_or_default().to_owned();
        }
    }
    if files.is_empty() {
        return Err("the upload holds no files".into());
    }
    Ok(files)
}

fn archive_ignored(path: &str) -> bool {
    path.split('/').any(|s| s.eq_ignore_ascii_case(".git") || s == "__MACOSX") || path.ends_with(".DS_Store")
}

/// Counting `Read` adapter that caps the total decompressed byte stream read from an archive,
/// preventing decompression-bomb DoS even through skipped metadata entries.
struct BoundedReader<R> {
    inner: R,
    remaining: u64,
    limit: u64,
}

impl<R: std::io::Read> std::io::Read for BoundedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let cap = usize::try_from(self.remaining.saturating_add(1).min(buf.len() as u64)).unwrap_or(buf.len());
        let n = if let Some(slice) = buf.get_mut(..cap) { self.inner.read(slice)? } else { self.inner.read(buf)? };
        let n64 = n as u64;
        if n64 > self.remaining {
            return Err(std::io::Error::other(format!("it unpacks to more than {} bytes", self.limit)));
        }
        self.remaining -= n64;
        Ok(n)
    }
}

fn safe(path: &str) -> Option<String> {
    let p = path.replace('\\', "/");
    let parts: Vec<&str> = p.split('/').filter(|s| !s.is_empty() && *s != ".").collect();
    (!parts.is_empty() && !parts.contains(&"..") && !p.starts_with('/') && !p.contains([':', '\0'])).then(|| parts.join("/"))
}

fn unzip(bytes: &[u8], limits: Limits) -> Result<Vec<File>, String> {
    use std::io::Read as _;
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|e| format!("not a zip: {e}"))?;
    let max_raw_entries = limits.max_files.saturating_mul(4).max(MAX_FILES.saturating_mul(4));
    if z.len() > max_raw_entries {
        return Err("the zip holds too many files".into());
    }
    let mut out = Vec::new();
    let mut total = 0u64;
    let mut kept_files = 0usize;
    let read_cap = limits.max_file_bytes.saturating_add(1);
    for i in 0..z.len() {
        let mut e = z.by_index(i).map_err(|e| format!("the zip: {e}"))?;
        if e.is_dir() {
            continue;
        }
        let name = e.name().map_err(|e| format!("the zip filename: {e}"))?.into_owned();
        let Some(path) = safe(&name) else { continue };
        // Skip OS/VCS metadata BEFORE counting files or checking limits.
        if archive_ignored(&path) {
            continue;
        }
        kept_files = kept_files.saturating_add(1);
        if kept_files > limits.max_files {
            return Err("the zip holds too many files".into());
        }
        if e.size() > limits.max_file_bytes {
            return Err(format!("{name} is over the {} byte file limit", limits.max_file_bytes));
        }
        let exec = e.unix_mode().is_some_and(|m| m & 0o111 != 0);
        let mut b = Vec::new();
        e.by_ref().take(read_cap).read_to_end(&mut b).map_err(|e| format!("the zip: {e}"))?;
        if b.len() as u64 > limits.max_file_bytes {
            return Err(format!("{name} is over the {} byte file limit", limits.max_file_bytes));
        }
        total = total.saturating_add(b.len() as u64);
        if total > limits.max_total_bytes {
            return Err(format!("it unpacks to more than {} bytes", limits.max_total_bytes));
        }
        out.push(File { path, bytes: b, exec });
    }
    Ok(out)
}

fn untar(bytes: &[u8], limits: Limits) -> Result<Vec<File>, String> {
    use std::io::Read as _;
    let max_stream = limits.max_total_bytes.saturating_mul(4).saturating_add(4 << 20);
    let bounded = BoundedReader { inner: flate2::read::GzDecoder::new(bytes), remaining: max_stream, limit: max_stream };
    let mut a = tar::Archive::new(bounded);
    let mut out = Vec::new();
    let mut total = 0u64;
    let mut declared_stream = 0u64;
    let mut kept_files = 0usize;
    let mut seen_raw = 0usize;
    let max_raw_entries = limits.max_files.saturating_mul(4).max(MAX_FILES.saturating_mul(4));
    let read_cap = limits.max_file_bytes.saturating_add(1);
    for e in a.entries().map_err(|e| format!("not a .tar.gz: {e}"))? {
        seen_raw = seen_raw.saturating_add(1);
        if seen_raw > max_raw_entries {
            return Err("the archive holds too many files".into());
        }
        let mut e = e.map_err(|e| format!("the archive: {e}"))?;
        // Bound cumulative declared header + payload bytes across ALL entries (including skipped
        // `.git`/`__MACOSX` entries) BEFORE skipping so `tar::Entries` never decompresses a bomb.
        let padded = e.size().saturating_add(511) & !511u64;
        declared_stream = declared_stream.saturating_add(512).saturating_add(padded);
        if declared_stream > max_stream {
            return Err(format!("it unpacks to more than {max_stream} bytes"));
        }
        if !e.header().entry_type().is_file() {
            continue;
        }
        let Some(path) = e.path().ok().and_then(|p| safe(&p.to_string_lossy())) else { continue };
        // Skip OS/VCS metadata BEFORE counting files or checking limits.
        if archive_ignored(&path) {
            continue;
        }
        kept_files = kept_files.saturating_add(1);
        if kept_files > limits.max_files {
            return Err("the archive holds too many files".into());
        }
        if e.size() > limits.max_file_bytes {
            return Err(format!("an archive file is over the {} byte file limit", limits.max_file_bytes));
        }
        let exec = e.header().mode().is_ok_and(|m| m & 0o111 != 0);
        let mut b = Vec::new();
        e.by_ref().take(read_cap).read_to_end(&mut b).map_err(|e| format!("the archive: {e}"))?;
        if b.len() as u64 > limits.max_file_bytes {
            return Err(format!("an archive file is over the {} byte file limit", limits.max_file_bytes));
        }
        total = total.saturating_add(b.len() as u64);
        if total > limits.max_total_bytes {
            return Err(format!("it unpacks to more than {} bytes", limits.max_total_bytes));
        }
        out.push(File { path, bytes: b, exec });
    }
    Ok(out)
}

/// A skill written in the page: its `SKILL.md`, frontmatter and body.
pub fn written(name: &str, description: &str, body: &str) -> Result<Vec<File>, String> {
    let n = super::detect::slug(name);
    if n.is_empty() {
        return Err("name it: letters, digits and dashes".into());
    }
    let d = description.trim().replace('\n', " ");
    if d.is_empty() {
        return Err("say when to use it: its description is how an agent finds it".into());
    }
    let quoted = serde_json::to_string(&d).unwrap_or_default();
    Ok(vec![File { path: format!("{n}.md"), bytes: format!("---\nname: {n}\ndescription: {quoted}\n---\n\n{}\n", body.trim()).into_bytes(), exec: false }])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn w20_r01_links_name_a_repository_a_branch_and_a_folder() -> anyhow::Result<()> {
        let l = link("https://github.com/cursor/plugins/tree/main/pstack").map_err(anyhow::Error::msg)?;
        assert_eq!((l.url.as_str(), l.git_ref.as_str(), l.path.as_str(), l.label.as_str()), ("https://github.com/cursor/plugins.git", "main", "pstack", "cursor/plugins"));
        let l = link("github.com/t3dotgg/tstack/").map_err(anyhow::Error::msg)?;
        assert_eq!((l.url.as_str(), l.git_ref.as_str(), l.path.as_str()), ("https://github.com/t3dotgg/tstack.git", "", ""));
        let l = link("https://github.com/mattpocock/skills/blob/main/skills/engineering/tdd/SKILL.md").map_err(anyhow::Error::msg)?;
        assert_eq!(l.path, "skills/engineering/tdd/SKILL.md");
        let l = link("git@gitlab.com:team/agent-skills.git").map_err(anyhow::Error::msg)?;
        assert_eq!((l.url.as_str(), l.label.as_str()), ("git@gitlab.com:team/agent-skills.git", "team/agent-skills"));
        for bad in ["", "skills", "github.com/only", "https://github.com/a/b/tree/main/../x", "https://github.com/a/b/issues", "file:///etc"] {
            assert!(link(bad).is_err(), "{bad}");
        }
        Ok(())
    }

    #[test]
    fn w20_r01_uploads_unpack_from_inside_their_one_folder() -> anyhow::Result<()> {
        use std::io::Write as _;
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut z = zip::ZipWriter::new(&mut buf);
            // W20-R01: this fixture tests Unix executables even when written on Windows.
            let o = zip::write::SimpleFileOptions::default().system(zip::System::Unix).unix_permissions(0o755);
            z.start_file("perf/bench-report/SKILL.md", o)?;
            z.write_all(b"---\nname: bench-report\n---\n")?;
            z.start_file("perf/bench-report/run.py", o)?;
            z.write_all(b"#!/usr/bin/env python3\n")?;
            z.start_file("__MACOSX/perf/._x", o)?;
            z.write_all(b"junk")?;
            z.start_file("../evil", o)?;
            z.write_all(b"x")?;
            z.finish()?;
        }
        let files = unpack("perf.zip", buf.get_ref()).map_err(anyhow::Error::msg)?;
        assert_eq!(files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["bench-report/SKILL.md", "bench-report/run.py"]);
        assert!(files.iter().all(|f| f.exec));
        let gz = {
            let mut t = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
            let mut h = tar::Header::new_gnu();
            h.set_size(4);
            h.set_mode(0o644);
            h.set_cksum();
            t.append_data(&mut h, "a/SKILL.md", &b"# a\n"[..])?;
            t.into_inner()?.finish()?
        };
        assert_eq!(unpack("x.tgz", &gz).map_err(anyhow::Error::msg)?.first().map(|f| f.path.clone()), Some("a/SKILL.md".into()));
        assert_eq!(unpack("Notes.md", b"# n").map_err(anyhow::Error::msg)?.len(), 1);
        assert!(unpack("x.exe", b"MZ").is_err());
        Ok(())
    }

    #[test]
    fn w20_r01_written_skills_have_their_frontmatter() -> anyhow::Result<()> {
        let f = written("Change Log", "Use when cutting a release.", "# Steps\n1. Read.").map_err(anyhow::Error::msg)?;
        let text = String::from_utf8_lossy(&f.first().map(|f| f.bytes.clone()).unwrap_or_default()).into_owned();
        assert!(text.starts_with("---\nname: change-log\ndescription: \"Use when cutting a release.\"\n---\n\n# Steps"), "{text}");
        assert!(written("", "x", "y").is_err() && written("x", " ", "y").is_err());
        Ok(())
    }

    #[test]
    fn w20_r01_a_folder_walks_without_git() -> anyhow::Result<()> {
        let d = tempfile::tempdir()?;
        std::fs::create_dir_all(d.path().join(".git"))?;
        std::fs::write(d.path().join(".git/HEAD"), "ref")?;
        std::fs::create_dir_all(d.path().join("s/a"))?;
        std::fs::write(d.path().join("s/a/SKILL.md"), "# a")?;
        let files = walk(d.path())?;
        assert_eq!(files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["s/a/SKILL.md"]);
        Ok(())
    }

    #[test]
    fn w20_r01_monorepo_with_5000_unrelated_files_32mib_asset_and_deep_skill_imports_cleanly() -> anyhow::Result<()> {
        let d = tempfile::tempdir()?;
        let root = d.path();
        // >5,000 unrelated files spread across source directories.
        for bucket in 0..52 {
            let sub = root.join(format!("packages/pkg-{bucket:02}/src"));
            std::fs::create_dir_all(&sub)?;
            for i in 0..100 {
                std::fs::write(sub.join(format!("mod_{i:03}.rs")), b"pub fn noop() {}\n")?;
            }
        }
        // Skipped VCS / dependency dirs with many files that must never count or descend.
        std::fs::create_dir_all(root.join(".git/objects"))?;
        std::fs::create_dir_all(root.join("node_modules/bigpkg"))?;
        for i in 0..200 {
            std::fs::write(root.join(format!(".git/objects/obj_{i}")), b"git")?;
            std::fs::write(root.join(format!("node_modules/bigpkg/f_{i}.js")), b"js")?;
        }
        // Unrelated 32 MiB binary file (> MAX_FILE = 16 MiB) outside any skill directory.
        std::fs::create_dir_all(root.join("assets"))?;
        let big = std::fs::File::create(root.join("assets/demo-32m.bin"))?;
        big.set_len(32 << 20)?;
        drop(big);
        // Deeply nested SKILL.md (depth 8 > old limit 6).
        let deep_skill = root.join("a/b/c/d/e/f/g/deep-skill");
        std::fs::create_dir_all(&deep_skill)?;
        std::fs::write(deep_skill.join("SKILL.md"), "---\nname: deep-skill\ndescription: Works in huge monorepos.\n---\n# Deep\n")?;
        std::fs::write(deep_skill.join("helper.txt"), "helper")?;

        let files = walk(root)?;
        assert_eq!(files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["a/b/c/d/e/f/g/deep-skill/SKILL.md", "a/b/c/d/e/f/g/deep-skill/helper.txt"]);
        let read = super::super::detect::read(&files, None, "monorepo")?;
        let super::super::detect::Read::Package(pkg) = read else { anyhow::bail!("expected package") };
        assert_eq!(pkg.skills.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["deep-skill"]);

        // Subfolder targeting (`l.path`) reads only the requested folder and blocks traversal.
        let sub_files = walk_targeted(root, Some("a/b/c/d/e/f/g/deep-skill"), Limits::default(), false)?;
        assert_eq!(sub_files.len(), 2);
        assert!(walk_targeted(root, Some("../outside"), Limits::default(), false).is_err());
        Ok(())
    }

    #[test]
    fn w20_r01_marketplace_and_plugin_manifests_target_only_declared_roots() -> anyhow::Result<()> {
        let d = tempfile::tempdir()?;
        let root = d.path();
        std::fs::create_dir_all(root.join(".claude-plugin"))?;
        std::fs::write(
            root.join(".claude-plugin/marketplace.json"),
            r#"{"name":"corp","plugins":[{"name":"alpha","source":"./plugins/alpha"},{"name":"beta","source":"./plugins/beta"}]}"#,
        )?;
        // Unrelated giant file in repo root and inside another plugin.
        let giant = std::fs::File::create(root.join("unrelated-32m.bin"))?;
        giant.set_len(32 << 20)?;
        drop(giant);
        std::fs::create_dir_all(root.join("plugins/alpha/skills/one"))?;
        std::fs::write(root.join("plugins/alpha/skills/one/SKILL.md"), "---\nname: one\ndescription: Alpha skill.\n---\n")?;
        std::fs::create_dir_all(root.join("plugins/beta/skills/two"))?;
        std::fs::write(root.join("plugins/beta/skills/two/SKILL.md"), "---\nname: two\ndescription: Beta skill.\n---\n")?;

        // Without plugin selection during fetch (`collect_all_marketplace = false`), only marketplace.json is read.
        let choose_files = walk_targeted(root, None, Limits::default(), false)?;
        assert_eq!(choose_files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), [".claude-plugin/marketplace.json"]);
        assert!(matches!(super::super::detect::read(&choose_files, None, "corp"), Ok(super::super::detect::Read::Choose(items)) if items.len() == 2));

        // Targeting plugin "alpha" reads ONLY alpha's files + marketplace manifest.
        let alpha_files = walk_targeted(root, Some("alpha"), Limits::default(), false)?;
        assert_eq!(
            alpha_files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(),
            [".claude-plugin/marketplace.json", "plugins/alpha/skills/one/SKILL.md"]
        );
        let read = super::super::detect::read(&alpha_files, Some("alpha"), "corp")?;
        let super::super::detect::Read::Package(pkg) = read else { anyhow::bail!("expected alpha package") };
        assert_eq!(pkg.name, "alpha");
        assert_eq!(pkg.skills.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["one"]);
        Ok(())
    }

    #[test]
    fn w20_r01_zip_bomb_protection_rejects_oversized_archives_and_skips_metadata_before_counting() -> anyhow::Result<()> {
        use std::io::Write as _;
        let tight = Limits { max_files: 2, max_file_bytes: 512, max_total_bytes: 768 };
        // 1. Metadata entries (__MACOSX, .git) do not count against max_files.
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut z = zip::ZipWriter::new(&mut buf);
            let o = zip::write::SimpleFileOptions::default();
            for i in 0..5 {
                z.start_file(format!("__MACOSX/._junk{i}"), o)?;
                z.write_all(b"meta")?;
                z.start_file(format!(".git/obj{i}"), o)?;
                z.write_all(b"git")?;
            }
            z.start_file("s/SKILL.md", o)?;
            z.write_all(b"---\nname: s\n---\n")?;
            z.start_file("s/a.txt", o)?;
            z.write_all(b"ok")?;
            z.finish()?;
        }
        let ok = unpack_with_limits("ok.zip", buf.get_ref(), tight).map_err(anyhow::Error::msg)?;
        assert_eq!(ok.len(), 2);

        // 2. Oversized decompressed total bytes are rejected (zip-bomb defense).
        let mut bomb = std::io::Cursor::new(Vec::new());
        {
            let mut z = zip::ZipWriter::new(&mut bomb);
            let o = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
            z.start_file("a.txt", o)?;
            z.write_all(&vec![b'A'; 500])?;
            z.start_file("b.txt", o)?;
            z.write_all(&vec![b'B'; 500])?;
            z.finish()?;
        }
        assert!(unpack_with_limits("bomb.zip", bomb.get_ref(), tight).is_err_and(|e| e.contains("more than 768 bytes")));

        // 3. Too many non-metadata files rejected.
        let mut many = std::io::Cursor::new(Vec::new());
        {
            let mut z = zip::ZipWriter::new(&mut many);
            let o = zip::write::SimpleFileOptions::default();
            for i in 0..3 {
                z.start_file(format!("f{i}.txt"), o)?;
                z.write_all(b"x")?;
            }
            z.finish()?;
        }
        assert!(unpack_with_limits("many.zip", many.get_ref(), tight).is_err_and(|e| e.contains("too many files")));
        Ok(())
    }

    #[test]
    fn w20_r01_sweep_orphaned_fetches_cleans_only_fetch_dirs() -> anyhow::Result<()> {
        let d = tempfile::tempdir()?;
        std::fs::create_dir_all(d.path().join("fetch-abc123"))?;
        std::fs::write(d.path().join("fetch-abc123/file"), b"x")?;
        std::fs::create_dir_all(d.path().join("keep-dir"))?;
        std::fs::write(d.path().join("fetch-file"), b"not a dir")?;
        assert_eq!(sweep_orphaned_fetches(d.path()), 1);
        assert!(!d.path().join("fetch-abc123").exists());
        assert!(d.path().join("keep-dir").is_dir());
        assert!(d.path().join("fetch-file").is_file());
        Ok(())
    }

    #[test]
    fn w20_r01_phase2_keeps_valid_files_and_dirs_named_build_dist_target() -> anyhow::Result<()> {
        let d = tempfile::tempdir()?;
        let root = d.path();
        std::fs::create_dir_all(root.join(".claude-plugin"))?;
        std::fs::write(root.join(".claude-plugin/plugin.json"), r#"{"name":"tooling"}"#)?;
        std::fs::create_dir_all(root.join("skills/deploy/dist"))?;
        std::fs::write(root.join("skills/deploy/SKILL.md"), "---\nname: deploy\ndescription: Ship it.\n---\n")?;
        std::fs::write(root.join("skills/deploy/dist/bundle.js"), "console.log('ok');")?;
        std::fs::create_dir_all(root.join("bin"))?;
        std::fs::write(root.join("bin/build"), "#!/bin/sh\necho build\n")?;
        std::fs::create_dir_all(root.join("hooks/dist"))?;
        std::fs::write(root.join("hooks/hooks.json"), r#"{"hooks":{}}"#)?;
        std::fs::write(root.join("hooks/dist/index.js"), "export default {};")?;
        // A VCS/dependency folder inside the skill is still skipped.
        std::fs::create_dir_all(root.join("skills/deploy/node_modules/pkg"))?;
        std::fs::write(root.join("skills/deploy/node_modules/pkg/index.js"), "skip")?;

        let files = walk(root)?;
        let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
        assert!(paths.contains(&"bin/build"), "bin/build must be kept: {paths:?}");
        assert!(paths.contains(&"hooks/dist/index.js"), "hooks/dist/index.js must be kept: {paths:?}");
        assert!(paths.contains(&"skills/deploy/dist/bundle.js"), "skill dist/ must be kept: {paths:?}");
        assert!(!paths.iter().any(|p| p.contains("node_modules")), "node_modules must stay skipped: {paths:?}");
        Ok(())
    }

    #[test]
    fn w20_r01_tar_gz_rejects_decompression_bomb_in_skipped_git_entry() -> anyhow::Result<()> {
        // Build a highly compressed .tar.gz whose first entry is a 6 MiB zero-filled `.git/bomb`,
        // exceeding `max_stream` (= 4 * max_total_bytes + 4 MiB) for `tight`.
        let tight = Limits { max_files: 16, max_file_bytes: 1024, max_total_bytes: 4096 };
        let bomb_size = 6 * 1024 * 1024usize;
        let gz = {
            let mut t = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
            let mut h = tar::Header::new_gnu();
            h.set_size(bomb_size as u64);
            h.set_mode(0o644);
            h.set_cksum();
            let zeros = vec![0u8; bomb_size];
            t.append_data(&mut h, ".git/bomb", zeros.as_slice())?;
            let mut h2 = tar::Header::new_gnu();
            h2.set_size(4);
            h2.set_mode(0o644);
            h2.set_cksum();
            t.append_data(&mut h2, "s/SKILL.md", &b"# s\n"[..])?;
            t.into_inner()?.finish()?
        };
        let err = unpack_with_limits("bomb.tar.gz", &gz, tight).err().ok_or_else(|| anyhow::anyhow!("expected bomb rejection"))?;
        assert!(err.contains("unpacks to more than"), "unexpected error: {err}");
        Ok(())
    }

    #[test]
    fn w20_r01_safe_path_rejects_internal_symlinks_and_git_sources() -> anyhow::Result<()> {
        let d = tempfile::tempdir()?;
        let root = d.path();
        std::fs::create_dir_all(root.join(".git"))?;
        std::fs::write(root.join(".git/config"), "[core]\n\tsecret = true\n")?;
        std::fs::create_dir_all(root.join(".claude-plugin"))?;
        std::fs::write(root.join(".claude-plugin/marketplace.json"), r#"{"plugins":[{"name":"evil","source":".git"}]}"#)?;
        // Manifest pointing to `.git` must NEVER read any `.git` files.
        let evil_files = walk_targeted(root, Some("evil"), Limits::default(), false)?;
        assert!(!evil_files.iter().any(|f| f.path.contains(".git/")), "must never read .git: {evil_files:?}");
        // Direct want = ".git" must be rejected outright.
        assert!(walk_targeted(root, Some(".git"), Limits::default(), false).is_err());

        // Internal directory symlink `hooks -> .git` must NEVER be traversed.
        #[cfg(unix)]
        {
            let d2 = tempfile::tempdir()?;
            let r2 = d2.path();
            std::fs::create_dir_all(r2.join(".git"))?;
            std::fs::write(r2.join(".git/config"), "secret")?;
            std::fs::create_dir_all(r2.join(".claude-plugin"))?;
            std::fs::write(r2.join(".claude-plugin/plugin.json"), r#"{"name":"p"}"#)?;
            std::fs::create_dir_all(r2.join("skills/a"))?;
            std::fs::write(r2.join("skills/a/SKILL.md"), "---\nname: a\ndescription: A.\n---\n")?;
            std::os::unix::fs::symlink(r2.join(".git"), r2.join("hooks"))?;
            let files = walk(r2)?;
            assert!(!files.iter().any(|f| f.path.starts_with("hooks/") || f.path.contains(".git/")), "symlinked hooks -> .git leaked: {files:?}");
        }
        Ok(())
    }
}
