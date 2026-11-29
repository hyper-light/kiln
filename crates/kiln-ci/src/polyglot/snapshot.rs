//! Pure zero-I/O repository snapshot for deterministic polyglot detection (AD-3, CI-W1-B).
//!
//! Callers pass file paths and (optionally) manifest/lockfile/toolchain/`.gitignore` contents from
//! a git tree, mirror, or in-memory fixture. Nothing touches disk, clock, network, or randomness.

use std::collections::{BTreeMap, BTreeSet};

/// Pure in-memory repository snapshot: normalized file paths and optional file text contents.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    paths: BTreeSet<String>,
    contents: BTreeMap<String, String>,
}

impl Snapshot {
    /// Builds a snapshot from file paths alone (no file contents).
    pub fn from_paths<'a>(paths: impl IntoIterator<Item = &'a str>) -> Self {
        let mut out = Self::default();
        for p in paths {
            if let Some(norm) = normalize_path(p) {
                out.paths.insert(norm);
            }
        }
        out
    }

    /// Builds a snapshot from `(path, content)` pairs.
    pub fn from_files<'a>(files: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        let mut out = Self::default();
        for (p, text) in files {
            if let Some(norm) = normalize_path(p) {
                out.paths.insert(norm.clone());
                out.contents.insert(norm, text.to_owned());
            }
        }
        out
    }

    /// Builds a snapshot from owned paths and a map of file contents.
    pub fn new(paths: impl IntoIterator<Item = String>, contents: BTreeMap<String, String>) -> Self {
        let mut out = Self::default();
        for p in paths {
            if let Some(norm) = normalize_path(&p) {
                out.paths.insert(norm);
            }
        }
        for (p, text) in contents {
            if let Some(norm) = normalize_path(&p) {
                out.paths.insert(norm.clone());
                out.contents.insert(norm, text);
            }
        }
        out
    }

    /// Inserts a file path and its text content.
    pub fn with_file(mut self, path: impl AsRef<str>, content: impl Into<String>) -> Self {
        if let Some(norm) = normalize_path(path.as_ref()) {
            self.paths.insert(norm.clone());
            self.contents.insert(norm, content.into());
        }
        self
    }

    /// Inserts a path without content.
    pub fn with_path(mut self, path: impl AsRef<str>) -> Self {
        if let Some(norm) = normalize_path(path.as_ref()) {
            self.paths.insert(norm);
        }
        self
    }

    /// Every normalized path in the snapshot, in deterministic lexicographical order.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.paths.iter().map(String::as_str)
    }

    /// Returns whether `path` exists in the snapshot.
    pub fn exists(&self, path: &str) -> bool {
        normalize_path(path).is_some_and(|p| self.paths.contains(&p))
    }

    /// Returns the text content of `path`, if provided in the snapshot.
    pub fn file(&self, path: &str) -> Option<&str> {
        let norm = normalize_path(path)?;
        self.contents.get(&norm).map(String::as_str)
    }

    /// Returns true if any path in the snapshot resides directly inside `dir` with basename `name`.
    pub fn has_in_dir(&self, dir: &str, name: &str) -> bool {
        self.exists(&join_file(dir, name))
    }

    /// Returns text of `name` inside `dir`, if present.
    pub fn file_in_dir(&self, dir: &str, name: &str) -> Option<&str> {
        self.file(&join_file(dir, name))
    }
}

/// Normalizes a repository-relative path: converts `\` to `/`, strips leading `./` and `/`,
/// drops empty/`.` segments, and rejects any path containing `..`.
pub fn normalize_path(raw: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for seg in raw.trim_matches(['\r', '\n']).split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => return None,
            other => parts.push(other),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Parent directory of a normalized path (`""` for files at repo root).
pub fn path_dir(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// File basename of a normalized path.
pub fn path_base(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, base)| base)
}

/// Joins a directory (`""` for root) and a file/relative name.
pub fn join_file(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else if name.is_empty() {
        dir.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

/// Directory depth of `dir` (`""` => 0, `"ui"` => 1, `"apps/web"` => 2).
pub fn dir_depth(dir: &str) -> usize {
    if dir.is_empty() { 0 } else { dir.split('/').filter(|s| !s.is_empty()).count() }
}

/// Resolves relative path `rel` from directory `base`, returning `None` if it escapes the repo
/// or is absolute (including POSIX `/`, UNC `\\`, and Windows drive prefixes like `C:`).
pub fn join_rel(base: &str, rel: &str) -> Option<String> {
    let trimmed = rel.trim();
    let bytes = trimmed.as_bytes();
    let has_drive_prefix = bytes.len() >= 2 && bytes.first().is_some_and(u8::is_ascii_alphabetic) && bytes.get(1) == Some(&b':');
    if trimmed.starts_with('/') || trimmed.starts_with('\\') || has_drive_prefix {
        return None;
    }
    let mut parts: Vec<&str> = base.split('/').filter(|s| !s.is_empty()).collect();
    for seg in trimmed.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            s => parts.push(s),
        }
    }
    Some(parts.join("/"))
}

/// Whether `path` equals `dir` or lies beneath `dir` (`""` contains everything).
pub fn is_under(dir: &str, path: &str) -> bool {
    dir.is_empty() || path.strip_prefix(dir).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Relative path of `path` beneath `base` (`""` returns `path` unchanged).
pub fn strip_dir<'a>(base: &str, path: &'a str) -> Option<&'a str> {
    if base.is_empty() {
        Some(path)
    } else {
        path.strip_prefix(base).and_then(|rest| if rest.is_empty() { Some("") } else { rest.strip_prefix('/') })
    }
}

/// Ancestor directories of `dir` from deepest to root (`"a/b"` -> `["a/b", "a", ""]`).
pub fn ancestor_dirs(dir: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut cur = dir;
    loop {
        out.push(cur);
        if cur.is_empty() {
            break;
        }
        cur = path_dir(cur);
    }
    out
}
