//! Pure `.gitignore` rule matcher and bounded-depth directory pruning (AD-3, CI-W1-B).
//!
//! Reads root and nested `.gitignore` files directly from [`Snapshot`] with zero disk I/O,
//! supporting comments, blank lines, `!` negation, trailing `/` directory-only rules,
//! leading `/` / `./` / internal `/` anchored rules, trailing `/**` (children-only per
//! `gitignore(5)`), `*`, `?`, `[...]`, and `**` in $O(n \cdot m)$ time (no exponential
//! backtracking). Braces `{a,b}` are literal in `.gitignore` rules (preserving Next.js /
//! SvelteKit route folders) and expanded only in workspace/input [`glob_match`].

use super::snapshot::{Snapshot, dir_depth, normalize_path, path_base, path_dir, strip_dir};

/// Directories always skipped during polyglot scanning (VCS metadata, dependency caches,
/// build outputs).
pub const DEFAULT_SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    ".venv",
    "venv",
    "__pycache__",
    ".tox",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".gradle",
    ".next",
    ".nuxt",
    ".turbo",
    ".cache",
    ".build",
    "DerivedData",
    "zig-out",
    ".zig-cache",
    "obj",
    ".kiln-cache",
];

/// Vendored third-party dependency directories skipped unless `include_vendored` is set.
pub const VENDOR_DIRS: &[&str] = &["vendor", "third_party"];

/// Returns the first default-skip directory segment in `path`, if any.
pub fn default_skip_segment(path: &str) -> Option<&'static str> {
    let dir = path_dir(path);
    for seg in dir.split('/').filter(|s| !s.is_empty()) {
        if let Some(&hit) = DEFAULT_SKIP_DIRS.iter().find(|&&s| s == seg) {
            return Some(hit);
        }
    }
    None
}

/// Returns whether `path` lies inside a vendored directory (`vendor/` or `third_party/`).
pub fn is_vendored_path(path: &str) -> bool {
    let dir = path_dir(path);
    dir.split('/').any(|seg| VENDOR_DIRS.contains(&seg))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct IgnoreRule {
    base_dir: String,
    pattern: String,
    negated: bool,
    dir_only: bool,
    anchored: bool,
    /// Trailing `/**` per `gitignore(5)`: matches paths strictly beneath the prefix (`>= 1`
    /// segment), never the prefix directory itself, so `dir/**` + `!dir/keep/` works cleanly.
    children_only: bool,
}

/// Pure, compiled set of `.gitignore` rules extracted from a [`Snapshot`].
#[derive(Debug, Clone, Default)]
pub struct GitIgnoreSet {
    rules: Vec<IgnoreRule>,
}

impl GitIgnoreSet {
    /// Parses every `.gitignore` file in `snapshot`, ordered from shallowest to deepest so nested
    /// `.gitignore` rules cleanly override parent rules.
    pub fn from_snapshot(snapshot: &Snapshot) -> Self {
        let mut ignore_files: Vec<(&str, &str)> = snapshot
            .paths()
            .filter(|p| path_base(p) == ".gitignore")
            .filter_map(|p| snapshot.file(p).map(|text| (path_dir(p), text)))
            .collect();
        ignore_files.sort_by(|(a, _), (b, _)| dir_depth(a).cmp(&dir_depth(b)).then_with(|| a.cmp(b)));

        let mut rules = Vec::new();
        for (base_dir, text) in ignore_files {
            for raw_line in text.lines() {
                if let Some(rule) = parse_rule(base_dir, raw_line) {
                    rules.push(rule);
                }
            }
        }
        Self { rules }
    }

    /// Returns true if `path` (normalized with `\` -> `/` and leading `./` stripped) or any of
    /// its parent directories is ignored by `.gitignore` rules.
    pub fn is_ignored(&self, path: &str) -> bool {
        if self.rules.is_empty() {
            return false;
        }
        let Some(norm) = normalize_path(path) else {
            return false;
        };
        // Check parent directories top-down: in git, once a parent directory is ignored,
        // files beneath it cannot be un-ignored unless the directory itself is un-ignored.
        let mut prefix = String::new();
        let parts: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
        let last_idx = parts.len().saturating_sub(1);
        for (idx, seg) in parts.iter().enumerate() {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(seg);
            let is_dir = idx < last_idx;
            if self.matches_path(&prefix, is_dir) {
                return true;
            }
        }
        false
    }

    /// Returns true if directory `dir` (normalized with `\` -> `/` and leading `./` stripped) or
    /// any of its ancestor directories is ignored when evaluated with directory semantics
    /// (`is_dir = true`). Safe for tree-walk pruning with allowlists (`*` + `!ui/`) and
    /// children-only rules (`dir/**` + `!dir/keep/`).
    pub fn is_dir_ignored(&self, dir: &str) -> bool {
        if self.rules.is_empty() {
            return false;
        }
        let Some(norm) = normalize_path(dir) else {
            return false;
        };
        let mut prefix = String::new();
        for seg in norm.split('/').filter(|s| !s.is_empty()) {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(seg);
            if self.matches_path(&prefix, true) {
                return true;
            }
        }
        false
    }

    fn matches_path(&self, path: &str, is_dir: bool) -> bool {
        let mut ignored = false;
        for rule in &self.rules {
            let Some(rel) = strip_dir(&rule.base_dir, path) else { continue };
            if rel.is_empty() {
                continue;
            }
            if rule.dir_only && !is_dir {
                continue;
            }
            if rule_matches(rule, rel) {
                ignored = !rule.negated;
            }
        }
        ignored
    }
}

fn parse_rule(base_dir: &str, raw_line: &str) -> Option<IgnoreRule> {
    let line = raw_line.trim_end_matches('\r');
    let line = trim_unescaped_trailing_spaces(line);
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let (negated, rest) = match line.strip_prefix('!') {
        Some(r) => (true, r),
        None => (false, line),
    };
    let rest = rest.strip_prefix('\\').filter(|s| s.starts_with(['#', '!'])).unwrap_or(rest);
    let (dir_only, rest) = match rest.strip_suffix('/') {
        Some(r) => (true, r),
        None => (false, rest),
    };
    let (leading_slash, rest) = match rest.strip_prefix('/') {
        Some(r) => (true, r),
        None => (false, rest),
    };
    let (leading_dot_slash, rest) = match rest.strip_prefix("./") {
        Some(r) => (true, r.trim_start_matches("./")),
        None => (false, rest),
    };
    if rest.is_empty() {
        return None;
    }
    let anchored = leading_slash || leading_dot_slash || rest.contains('/');
    let (children_only, pattern) = if let Some(prefix) = rest.strip_suffix("/**") {
        if prefix.is_empty() {
            (false, rest.to_owned())
        } else {
            (true, prefix.to_owned())
        }
    } else {
        (false, rest.to_owned())
    };
    Some(IgnoreRule {
        base_dir: base_dir.to_owned(),
        pattern,
        negated,
        dir_only,
        anchored,
        children_only,
    })
}

/// Trims trailing spaces that are NOT escaped by an odd number of preceding backslashes
/// (`foo\ ` keeps its space; `foo\\ ` trims its space).
pub(crate) fn trim_unescaped_trailing_spaces(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut end = bytes.len();
    while end > 0 && bytes.get(end - 1) == Some(&b' ') {
        let mut backslashes = 0usize;
        let mut k = end - 1;
        while k > 0 && bytes.get(k - 1) == Some(&b'\\') {
            backslashes += 1;
            k -= 1;
        }
        if backslashes % 2 == 1 {
            break;
        }
        end -= 1;
    }
    s.get(..end).unwrap_or(s)
}

fn rule_matches(rule: &IgnoreRule, rel: &str) -> bool {
    if !rule.anchored && !rule.children_only && !rule.pattern.contains("**") {
        // Matches against the basename at any depth beneath `base_dir` (no brace expansion!).
        name_matches(&rule.pattern, path_base(rel))
    } else {
        gitignore_glob_match(&rule.pattern, rel, rule.children_only)
    }
}

/// Segment kind for $O(n \cdot m)$ DP path glob matching.
#[derive(Clone, Copy)]
enum Seg<'a> {
    /// `**`: zero or more path segments.
    StarStarZeroOrMore,
    /// Trailing `/**` in `.gitignore`: one or more path segments strictly beneath prefix.
    StarStarOneOrMore,
    /// Single path segment pattern (`*`, `?`, `[...]`, `\`).
    Literal(&'a str),
}

/// `.gitignore` glob matcher (NO `{a,b}` brace expansion, $O(n \cdot m)$ DP).
fn gitignore_glob_match(pattern: &str, path: &str, children_only: bool) -> bool {
    let names: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let mut segs: Vec<Seg<'_>> = pattern
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .map(|s| if s == "**" { Seg::StarStarZeroOrMore } else { Seg::Literal(s) })
        .collect();
    if children_only {
        segs.push(Seg::StarStarOneOrMore);
    }
    match_segments_dp(&segs, &names)
}

/// Pure path glob matcher supporting `*`, `?`, `[...]`, `{a,b}`, and `**` segments in $O(n \cdot m)$ time.
pub fn glob_match(pattern: &str, path: &str) -> bool {
    let mut alts = Vec::new();
    expand_braces(pattern, &mut alts);
    let names: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    alts.iter().any(|p| {
        let segs: Vec<Seg<'_>> = p
            .split('/')
            .filter(|s| !s.is_empty() && *s != ".")
            .map(|s| if s == "**" { Seg::StarStarZeroOrMore } else { Seg::Literal(s) })
            .collect();
        match_segments_dp(&segs, &names)
    })
}

fn expand_braces(pattern: &str, out: &mut Vec<String>) {
    if out.len() >= 64 {
        return;
    }
    let Some(open) = pattern.find('{') else {
        out.push(pattern.to_owned());
        return;
    };
    let (mut depth, mut commas, mut close) = (0usize, Vec::new(), None);
    for (i, c) in pattern.char_indices().skip_while(|(i, _)| *i < open) {
        match c {
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    close = Some(i);
                    break;
                }
            }
            ',' if depth == 1 => commas.push(i),
            _ => {}
        }
    }
    let (Some(close), Some(before), false) = (close, pattern.get(..open), commas.is_empty()) else {
        out.push(pattern.to_owned());
        return;
    };
    let after = pattern.get(close + 1..).unwrap_or_default();
    let mut start = open + 1;
    for end in commas.into_iter().chain([close]) {
        expand_braces(&format!("{before}{}{after}", pattern.get(start..end).unwrap_or_default()), out);
        start = end + 1;
    }
}

/// $O(|segs| \cdot |names|)$ dynamic-programming path-segment matcher (immune to `**/**/...` DoS).
fn match_segments_dp(segs: &[Seg<'_>], names: &[&str]) -> bool {
    let n = names.len();
    let mut curr = vec![false; n + 1];
    if let Some(first) = curr.first_mut() {
        *first = true;
    }
    for &seg in segs {
        let mut next = vec![false; n + 1];
        match seg {
            Seg::StarStarZeroOrMore => {
                let mut seen = false;
                for (j, slot) in next.iter_mut().enumerate() {
                    if curr.get(j).copied().unwrap_or(false) {
                        seen = true;
                    }
                    *slot = seen;
                }
            }
            Seg::StarStarOneOrMore => {
                let mut seen = false;
                for (j, slot) in next.iter_mut().enumerate() {
                    *slot = seen;
                    if curr.get(j).copied().unwrap_or(false) {
                        seen = true;
                    }
                }
            }
            Seg::Literal(pat) => {
                for (j, &name) in names.iter().enumerate() {
                    if curr.get(j).copied().unwrap_or(false) && name_matches(pat, name)
                        && let Some(slot) = next.get_mut(j + 1)
                    {
                        *slot = true;
                    }
                }
            }
        }
        curr = next;
    }
    curr.get(n).copied().unwrap_or(false)
}

/// Single path-segment glob matcher (`*`, `?`, `[...]`, `\`).
pub fn name_matches(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let s: Vec<char> = name.chars().collect();
    let (mut i, mut j) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while let Some(&c) = s.get(j) {
        if p.get(i) == Some(&'*') {
            i += 1;
            star = Some((i, j));
        } else if let Some(width) = match_atom(&p, i, c) {
            i += width;
            j += 1;
        } else if let Some((resume, taken)) = star {
            i = resume;
            j = taken + 1;
            star = Some((resume, taken + 1));
        } else {
            return false;
        }
    }
    p.get(i..).is_some_and(|rest| rest.iter().all(|c| *c == '*'))
}

fn match_atom(p: &[char], i: usize, c: char) -> Option<usize> {
    match *p.get(i)? {
        '?' => Some(1),
        '\\' if p.get(i + 1).is_some() => (p.get(i + 1) == Some(&c)).then_some(2),
        '[' => match match_class(p, i, c) {
            Some((hit, width)) => hit.then_some(width),
            None => (c == '[').then_some(1),
        },
        x => (x == c).then_some(1),
    }
}

fn match_class(p: &[char], i: usize, c: char) -> Option<(bool, usize)> {
    let mut k = i + 1;
    let negated = matches!(p.get(k), Some(&('!' | '^')));
    if negated {
        k += 1;
    }
    let (mut hit, mut first) = (false, true);
    loop {
        let x = *p.get(k)?;
        if x == ']' && !first {
            break;
        }
        first = false;
        match (p.get(k + 1), p.get(k + 2)) {
            (Some(&'-'), Some(&end)) if end != ']' => {
                hit |= x <= c && c <= end;
                k += 3;
            }
            _ => {
                hit |= x == c;
                k += 1;
            }
        }
    }
    Some((hit != negated, k + 1 - i))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn ad3_is_dir_ignored_preserves_allowlists_and_children_only_negations() {
        let mut contents = BTreeMap::new();
        contents.insert(".gitignore".to_owned(), "*\n!ui/\n!ui/package.json\n".to_owned());
        let snap = Snapshot::new(Vec::<String>::new(), contents);
        let ignore = GitIgnoreSet::from_snapshot(&snap);
        assert!(!ignore.is_dir_ignored("ui"), "* + !ui/ must not prune ui/");
        assert!(ignore.is_dir_ignored("other"), "* must prune un-negated dir other/");
        assert!(!ignore.is_ignored("ui/package.json"));
        assert!(ignore.is_ignored("ui/ignored.txt"));

        let mut contents2 = BTreeMap::new();
        contents2.insert(".gitignore".to_owned(), "dir/**\n!dir/keep/\n!dir/keep/Cargo.toml\n".to_owned());
        let snap2 = Snapshot::new(Vec::<String>::new(), contents2);
        let ignore2 = GitIgnoreSet::from_snapshot(&snap2);
        assert!(!ignore2.is_dir_ignored("dir"), "dir/** must not prune dir/ itself");
        assert!(!ignore2.is_dir_ignored("dir/keep"), "!dir/keep/ must not prune dir/keep/");
        assert!(ignore2.is_dir_ignored("dir/drop"), "dir/** must prune dir/drop/");
        assert!(!ignore2.is_ignored("dir/keep/Cargo.toml"));
    }
}
