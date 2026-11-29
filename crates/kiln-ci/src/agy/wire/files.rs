//! The files kiln reads for agy (A36, A48): what a machine says of a path is passed in ([`Files`]), and paths are
//! read by the platform's rules, so every platform's forms are checked on any host.

use serde_json::{Value, json};

use super::RpcError;
use crate::agy::Os;

/// What a machine says of its files.
pub trait Files {
    /// `path` with every link resolved, as `realpath` gives it; none where that fails.
    fn real(&self, path: &str) -> Option<String>;
    /// Something is at `path`, a dangling link included, or it can't be told what is.
    fn entry(&self, path: &str) -> bool;
    /// What `path` is, links followed; none where it can't be told.
    fn stat(&self, path: &str) -> Option<Stat>;
    /// Up to `most` of the file's first bytes; none where it can't be read.
    fn read(&self, path: &str, most: u64) -> Option<Vec<u8>>;
    /// What is at `path` itself (`lstat`); none where that fails.
    fn at(&self, path: &str) -> Option<At>;
    /// The names in the folder at `path`; none where it can't be read.
    fn list(&self, path: &str) -> Option<Vec<String>>;
    /// Up to `most` of the file's bytes from `from` on, a link at `path` not followed; none where it can't be read.
    fn tail(&self, path: &str, from: u64, most: u64) -> Option<Vec<u8>>;
}

/// What is at a path itself, a link as a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct At {
    pub is: Is,
    pub size: u64,
    /// A file's device and its number there: what a path still names where both are as they were.
    pub identity: (u64, u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Is {
    File,
    Folder,
    Link,
    Other,
}

/// What is at a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stat {
    File { size: u64 },
    Other,
}

/// A path split by its platform's rules: its root (`/`, `C:\`, `\\server\share\`) and the names under it, with `.`
/// and `..` taken out as `path.resolve` takes them out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Parts {
    pub root: String,
    pub names: Vec<String>,
}

impl Parts {
    /// An absolute path's parts; none for a relative one.
    pub fn of(os: Os, path: &str) -> Option<Parts> {
        let (root, rest) = match os {
            Os::Windows => windows_root(path)?,
            Os::Linux | Os::Macos => ("/".to_owned(), path.strip_prefix('/')?),
        };
        let mut names: Vec<String> = Vec::new();
        for name in rest.split(|c| c == '/' || (os == Os::Windows && c == '\\')) {
            match name {
                "" | "." => {}
                ".." => {
                    names.pop();
                }
                n => names.push(n.to_owned()),
            }
        }
        Some(Parts { root, names })
    }

    pub fn path(&self, os: Os) -> String {
        format!("{}{}", self.root, self.names.join(&os.sep().to_string()))
    }

    /// The folder it's in; none at the root.
    pub fn parent(&self) -> Option<(Parts, String)> {
        let mut names = self.names.clone();
        let last = names.pop()?;
        Some((Parts { root: self.root.clone(), names }, last))
    }

    /// Whether `self` is `root` or under it, by `path.relative`: on Windows letters' case doesn't count. A first name
    /// under the root starting with `..` counts as outside, as upstream's check reads it (CLIENTFILES:10-13).
    pub fn inside(&self, os: Os, root: &Parts) -> bool {
        let same = |a: &str, b: &str| if os == Os::Windows { a.to_lowercase() == b.to_lowercase() } else { a == b };
        if !same(&self.root, &root.root) || self.names.len() < root.names.len() {
            return false;
        }
        if !self.names.iter().zip(&root.names).all(|(a, b)| same(a, b)) {
            return false;
        }
        self.names.get(root.names.len()).is_none_or(|first| !first.starts_with(".."))
    }
}

/// A Windows path's root: a drive's (`C:\`, `C:/`) or a share's (`\\server\share\`).
fn windows_root(path: &str) -> Option<(String, &str)> {
    let sep = |c: char| c == '\\' || c == '/';
    let mut chars = path.chars();
    let (a, b, c) = (chars.next()?, chars.next()?, chars.next());
    if a.is_ascii_alphabetic() && b == ':' && c.is_some_and(sep) {
        return Some((format!("{a}:\\"), path.get(3..)?));
    }
    if sep(a) && sep(b) {
        let rest = path.get(2..)?;
        let mut parts = rest.splitn(3, sep);
        let (server, share) = (parts.next().filter(|s| !s.is_empty())?, parts.next().filter(|s| !s.is_empty())?);
        return Some((format!("\\\\{server}\\{share}\\"), parts.next().unwrap_or("")));
    }
    None
}

/// The most of a file agy may read (CLIENTFILES:8).
pub const READ_MAX: u64 = 8 * 1024 * 1024;

/// A48: agy's `fs/read_text_file`, served from `roots`: the current turn's folder (`roots[0]`, the
/// session's `cwd`) and kiln's attachments folder, whatever session the request names. Relative
/// paths resolve against `roots[0]` (`cwd`) before canonicalization and containment checks
/// (CLIENTFILES:31-38). The deepest part of the path that exists is resolved, so a link above
/// missing folders can't lead out; a dangling or unreadable link counts as outside (CLIENTFILES:15-111;
/// ADAPT:150-151, 275-283). Params that aren't the request's get `-32603 "Internal error"`, as a
/// request upstream can't decode does (packages/effect-acp/src/protocol.test.ts:840).
pub fn read_text_file(os: Os, files: &dyn Files, roots: &[&str], params: &Value) -> Result<Value, RpcError> {
    let (path, line, limit) = decode(params).ok_or_else(|| RpcError::internal("Internal error"))?;
    let outside = || RpcError::invalid_params(format!("Path '{path}' is outside the session workspace."));
    let mut candidate = resolve_candidate(os, roots.first().copied(), path).ok_or_else(outside)?;
    let mut missing: Vec<String> = Vec::new();
    let real = loop {
        if let Some(real) = files.real(&candidate.path(os)).and_then(|r| Parts::of(os, &r)) {
            let mut real = real;
            real.names.extend(missing);
            break real;
        }
        if files.entry(&candidate.path(os)) {
            return Err(outside());
        }
        let Some((parent, name)) = candidate.parent() else { return Err(outside()) };
        missing.insert(0, name);
        candidate = parent;
    };
    let inside = roots.iter().any(|root| files.real(root).or_else(|| Some((*root).to_owned())).and_then(|r| Parts::of(os, &r)).is_some_and(|r| real.inside(os, &r)));
    if !inside {
        return Err(outside());
    }
    let file = real.path(os);
    let unreadable = || RpcError::invalid_params(format!("File '{path}' is not a readable text file under {READ_MAX} bytes."));
    match files.stat(&file) {
        None => return Err(RpcError::not_found(format!("File '{path}' not found."))),
        Some(Stat::File { size }) if size <= READ_MAX => {}
        Some(_) => return Err(unreadable()),
    }
    let bytes = files.read(&file, READ_MAX + 1).ok_or_else(|| RpcError::internal(format!("Could not read '{path}'.")))?;
    if u64::try_from(bytes.len()).map_or(true, |n| n > READ_MAX) {
        return Err(unreadable());
    }
    let text = utf8(&bytes).ok_or_else(|| RpcError::invalid_params(format!("File '{path}' is not a UTF-8 text file.")))?;
    if text.contains('\0') {
        return Err(RpcError::invalid_params(format!("File '{path}' contains binary data.")));
    }
    if line.is_none() && limit.is_none() {
        return Ok(json!({"content": text}));
    }
    let lines: Vec<&str> = text.split('\n').collect();
    let len = i64::try_from(lines.len()).unwrap_or(i64::MAX);
    let start = line.unwrap_or(1).saturating_sub(1).clamp(0, len);
    let end = limit.map_or(len, |limit| start.saturating_add(limit).min(len)).max(start);
    let take = |n: i64| usize::try_from(n).unwrap_or(0);
    Ok(json!({"content": lines.get(take(start)..take(end)).unwrap_or_default().join("\n")}))
}

/// Resolves `path` as an absolute path, or relative to `cwd` when `path` is relative
/// (CLIENTFILES:31-38).
fn resolve_candidate(os: Os, cwd: Option<&str>, path: &str) -> Option<Parts> {
    if let Some(abs) = Parts::of(os, path) {
        return Some(abs);
    }
    if path.is_empty() {
        return None;
    }
    let base = cwd?;
    if os == Os::Windows {
        let mut chars = path.chars();
        let first = chars.next()?;
        let second = chars.next();
        // Drive-relative (`D:foo`) or drive-root-relative (`\foo`) paths on Windows.
        if first == '\\' || first == '/' {
            let base_parts = Parts::of(os, base)?;
            let rooted = format!("{}{}", base_parts.root, path.trim_start_matches(['\\', '/']));
            return Parts::of(os, &rooted);
        }
        if first.is_ascii_alphabetic() && second == Some(':') {
            let base_parts = Parts::of(os, base)?;
            let base_drive = base_parts.root.chars().next()?;
            if !first.eq_ignore_ascii_case(&base_drive) {
                return None;
            }
            let joined = os.join(base, &[path.get(2..)?]);
            return Parts::of(os, &joined);
        }
    }
    Parts::of(os, &os.join(base, &[path]))
}

/// `ReadTextFileRequest`: a session, a path, and a line and a limit that are whole numbers from 0, or null
/// (packages/effect-acp/src/_generated/schema-v1.gen.ts:2121-2162).
fn decode(params: &Value) -> Option<(&str, Option<i64>, Option<i64>)> {
    let path = params.get("path")?.as_str()?;
    params.get("sessionId")?.as_str()?;
    if params.get("_meta").is_some_and(|m| !m.is_object() && !m.is_null()) {
        return None;
    }
    let count = |key: &str| match params.get(key) {
        None | Some(Value::Null) => Some(None),
        Some(v) => {
            let whole = v.as_u64().or_else(|| v.as_f64().filter(|f| *f >= 0.0 && f.fract() == 0.0).map(|f| f as u64))?;
            Some(Some(i64::try_from(whole).unwrap_or(i64::MAX)))
        }
    };
    Some((path, count("line")?, count("limit")?))
}

/// Strict UTF-8 without its byte-order mark, as `TextDecoder("utf-8", {fatal: true})` decodes.
pub(crate) fn utf8(bytes: &[u8]) -> Option<&str> {
    std::str::from_utf8(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)).ok()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// A machine's files as data: each path, the file's bytes or a link's target; folders are the paths above them.
    #[derive(Default)]
    pub struct Fake {
        pub os: Option<Os>,
        pub files: BTreeMap<String, Vec<u8>>,
        pub links: BTreeMap<String, String>,
        pub folders: Vec<String>,
        pub unreadable: Vec<String>,
        /// Files put in another's place: what each is now.
        pub moved: BTreeMap<String, (u64, u64)>,
    }

    impl Fake {
        fn os(&self) -> Os {
            self.os.unwrap_or(Os::Linux)
        }

        fn key(&self, path: &str) -> Option<String> {
            Parts::of(self.os(), path).map(|p| p.path(self.os()))
        }

        fn lookup<'a, V>(&'a self, map: &'a BTreeMap<String, V>, path: &str) -> Option<(&'a str, &'a V)> {
            if self.os() == Os::Windows {
                map.iter().find(|(k, _)| k.eq_ignore_ascii_case(path)).map(|(k, v)| (k.as_str(), v))
            } else {
                map.get_key_value(path).map(|(k, v)| (k.as_str(), v))
            }
        }

        fn is_folder(&self, path: &str) -> bool {
            let os = self.os();
            let same = |a: &str, b: &str| if os == Os::Windows { a.eq_ignore_ascii_case(b) } else { a == b };
            let starts = |a: &str, prefix: &str| if os == Os::Windows { a.to_lowercase().starts_with(&prefix.to_lowercase()) } else { a.starts_with(prefix) };
            let prefix = format!("{path}{}", os.sep());
            self.folders.iter().any(|f| same(f, path)) || self.files.keys().chain(self.links.keys()).any(|k| Parts::of(os, k).and_then(|p| p.parent()).is_some_and(|(up, _)| same(&up.path(os), path) || starts(&up.path(os), &prefix)))
        }

        /// The path with links resolved, part by part, as `realpath` does; none where a part is missing.
        fn resolve(&self, path: &str, depth: usize) -> Option<String> {
            let os = self.os();
            let parts = Parts::of(os, path)?;
            let mut at = Parts { root: parts.root.clone(), names: Vec::new() };
            for name in parts.names {
                at.names.push(name);
                let here = at.path(os);
                if let Some((_, target)) = self.lookup(&self.links, &here) {
                    let target = self.resolve(target, depth.checked_sub(1)?)?;
                    at = Parts::of(os, &target)?;
                } else if let Some((actual, _)) = self.lookup(&self.files, &here) {
                    at = Parts::of(os, actual)?;
                } else if !self.is_folder(&here) {
                    return None;
                }
            }
            Some(at.path(os))
        }
    }

    impl Files for Fake {
        fn real(&self, path: &str) -> Option<String> {
            self.resolve(path, 8)
        }
        fn entry(&self, path: &str) -> bool {
            self.key(path).is_some_and(|k| self.links.contains_key(&k) || self.files.contains_key(&k) || self.is_folder(&k))
        }
        fn stat(&self, path: &str) -> Option<Stat> {
            let real = self.real(path)?;
            match self.files.get(&real) {
                Some(bytes) => Some(Stat::File { size: u64::try_from(bytes.len()).ok()? }),
                None => self.is_folder(&real).then_some(Stat::Other),
            }
        }
        fn read(&self, path: &str, most: u64) -> Option<Vec<u8>> {
            let real = self.real(path)?;
            if self.unreadable.contains(&real) {
                return None;
            }
            let bytes = self.files.get(&real)?;
            Some(bytes.iter().take(usize::try_from(most).ok()?).copied().collect())
        }
        fn at(&self, path: &str) -> Option<At> {
            let key = self.key(path)?;
            let identity = |n: Option<usize>| (1, n.and_then(|n| u64::try_from(n).ok()).unwrap_or(0));
            if self.links.contains_key(&key) {
                return Some(At { is: Is::Link, size: 0, identity: identity(None) });
            }
            if let Some(i) = self.files.keys().position(|f| *f == key) {
                return Some(At { is: Is::File, size: u64::try_from(self.files.get(&key)?.len()).ok()?, identity: self.moved.get(&key).copied().unwrap_or_else(|| identity(Some(i + 1))) });
            }
            self.is_folder(&key).then_some(At { is: Is::Folder, size: 0, identity: identity(None) })
        }
        fn list(&self, path: &str) -> Option<Vec<String>> {
            let key = self.key(path)?;
            let named = self.files.keys().chain(self.links.keys());
            Some(named.filter_map(|k| Parts::of(self.os(), k)?.parent().filter(|(up, _)| up.path(self.os()) == key).map(|(_, name)| name)).collect())
        }
        fn tail(&self, path: &str, from: u64, most: u64) -> Option<Vec<u8>> {
            let bytes = self.files.get(&self.key(path)?)?;
            Some(bytes.iter().skip(usize::try_from(from).ok()?).take(usize::try_from(most).ok()?).copied().collect())
        }
    }

    fn workspace() -> Fake {
        let mut fake = Fake::default();
        fake.files.insert("/w/notes.txt".into(), b"one\ntwo\nthree\nfour".to_vec());
        fake.files.insert("/w/bom.txt".into(), b"\xef\xbb\xbfhello".to_vec());
        fake.files.insert("/w/bad.bin".into(), vec![0x80]);
        fake.files.insert("/w/nul.txt".into(), b"a\0b".to_vec());
        fake.files.insert("/w/..hidden".into(), b"x".to_vec());
        fake.files.insert("/secret/key".into(), b"k".to_vec());
        fake.files.insert("/a/upload.png".into(), b"png".to_vec());
        fake.links.insert("/w/out".into(), "/secret".into());
        fake.links.insert("/w/dangling".into(), "/nowhere/x".into());
        fake.folders.push("/w/sub".into());
        fake
    }

    fn read(fake: &Fake, mut params: Value) -> Result<Value, RpcError> {
        if let Some(o) = params.as_object_mut() {
            o.entry("sessionId").or_insert(json!("s"));
        }
        read_text_file(Os::Linux, fake, &["/w", "/a"], &params)
    }

    #[test]
    fn agy_t3code_a48_reads_whole_or_by_line_and_limit() {
        let fake = workspace();
        assert_eq!(read(&fake, json!({"sessionId": "s", "path": "/w/notes.txt"})), Ok(json!({"content": "one\ntwo\nthree\nfour"})));
        // CLIENTFILES:100-109: `line` is 1-indexed and `limit` counts lines.
        assert_eq!(read(&fake, json!({"path": "/w/notes.txt", "line": 2, "limit": 2})), Ok(json!({"content": "two\nthree"})));
        assert_eq!(read(&fake, json!({"path": "/w/notes.txt", "line": 3})), Ok(json!({"content": "three\nfour"})));
        assert_eq!(read(&fake, json!({"path": "/w/notes.txt", "limit": 1})), Ok(json!({"content": "one"})));
        assert_eq!(read(&fake, json!({"path": "/w/notes.txt", "line": 0, "limit": 2.0})), Ok(json!({"content": "one\ntwo"})), "JSON's 2.0 is a whole number to JS");
        assert_eq!(read(&fake, json!({"path": "/w/notes.txt", "limit": 0})), Ok(json!({"content": ""})));
        assert_eq!(read(&fake, json!({"path": "/w/notes.txt", "line": null, "limit": null})), Ok(json!({"content": "one\ntwo\nthree\nfour"})));
        assert_eq!(read(&fake, json!({"path": "/w/bom.txt"})), Ok(json!({"content": "hello"})), "a byte-order mark is dropped");
        assert_eq!(read(&fake, json!({"path": "/a/upload.png"})), Ok(json!({"content": "png"})), "kiln's attachments folder is the other root");
    }

    #[test]
    fn agy_t3code_a48_params_the_request_hasnt_get_an_internal_error() {
        // packages/effect-acp/src/_generated/schema-v1.gen.ts:2121-2162: what doesn't decode isn't read.
        let fake = workspace();
        for params in [
            json!({"path": "/w/notes.txt", "line": -1}),
            json!({"path": "/w/notes.txt", "limit": 1.5}),
            json!({"path": "/w/notes.txt", "line": "2"}),
            json!({"path": "/w/notes.txt", "_meta": 1}),
            json!({"line": 1}),
            json!({"path": 7}),
        ] {
            assert_eq!(read(&fake, params.clone()).err().map(|e| (e.code, e.message)), Some((-32603, "Internal error".to_owned())), "{params}");
        }
        assert_eq!(read_text_file(Os::Linux, &fake, &["/w"], &json!({"path": "/w/notes.txt"})).err().map(|e| e.code), Some(-32603), "no session");
    }

    #[test]
    fn agy_t3code_a48_errors_carry_upstreams_codes() {
        let fake = workspace();
        let err = |params: Value| read(&fake, params).err().map(|e| (e.code, e.message));
        assert_eq!(err(json!({"path": "/secret/key"})), Some((-32602, "Path '/secret/key' is outside the session workspace.".into())));
        assert_eq!(err(json!({"path": "/w/out/key"})), Some((-32602, "Path '/w/out/key' is outside the session workspace.".into())), "a link out of the folder");
        assert_eq!(err(json!({"path": "/w/out/missing/deeper"})).map(|e| e.0), Some(-32602), "a link above missing folders");
        assert_eq!(err(json!({"path": "/w/dangling/x"})).map(|e| e.0), Some(-32602), "a dangling link counts as outside");
        assert_eq!(err(json!({"path": "/w/..hidden"})).map(|e| e.0), Some(-32602), "upstream's check reads `..hidden` as outside");
        assert_eq!(err(json!({"path": "../secret/key"})).map(|e| e.0), Some(-32602), "relative path escaping cwd is outside");
        assert_eq!(err(json!({"path": "out/key"})).map(|e| e.0), Some(-32602), "relative symlink escaping cwd is outside");
        assert_eq!(read(&fake, json!({"path": "notes.txt"})), Ok(json!({"content": "one\ntwo\nthree\nfour"})), "relative path resolves against cwd");
        assert_eq!(read(&fake, json!({"path": "./sub/../notes.txt", "line": 2, "limit": 1})), Ok(json!({"content": "two"})), "normalized relative path inside cwd");
        assert_eq!(err(json!({"path": "w/notes.txt"})).map(|e| e.0), Some(-32002), "missing relative path under cwd is not found");
        assert_eq!(err(json!({"path": "/w/sub/missing.txt"})), Some((-32002, "File '/w/sub/missing.txt' not found.".into())));
        assert_eq!(err(json!({"path": "/w/sub"})), Some((-32602, "File '/w/sub' is not a readable text file under 8388608 bytes.".into())));
        assert_eq!(err(json!({"path": "/w/bad.bin"})), Some((-32602, "File '/w/bad.bin' is not a UTF-8 text file.".into())));
        assert_eq!(err(json!({"path": "/w/nul.txt"})), Some((-32602, "File '/w/nul.txt' contains binary data.".into())));
        let mut big = workspace();
        big.files.insert("/w/big.txt".into(), vec![b'a'; 8 * 1024 * 1024 + 1]);
        big.unreadable.push("/w/notes.txt".into());
        assert_eq!(read(&big, json!({"path": "/w/big.txt"})).err().map(|e| e.code), Some(-32602));
        assert_eq!(read(&big, json!({"path": "/w/notes.txt"})).err().map(|e| (e.code, e.message)), Some((-32603, "Could not read '/w/notes.txt'.".into())));
    }

    #[test]
    fn agy_t3code_a48_windows_paths_compare_without_case() {
        let mut fake = Fake { os: Some(Os::Windows), ..Fake::default() };
        fake.files.insert(r"C:\Work\a.txt".into(), b"hi".to_vec());
        fake.files.insert(r"D:\other\b.txt".into(), b"no".to_vec());
        let read = |path: &str| read_text_file(Os::Windows, &fake, &[r"c:\work"], &json!({"sessionId": "s", "path": path}));
        assert_eq!(read(r"C:\Work\a.txt"), Ok(json!({"content": "hi"})));
        assert_eq!(read("C:/Work/sub/../a.txt"), Ok(json!({"content": "hi"})));
        assert_eq!(read("a.txt"), Ok(json!({"content": "hi"})));
        assert_eq!(read(r".\sub\..\a.txt"), Ok(json!({"content": "hi"})));
        assert_eq!(read(r"..\other\a.txt").err().map(|e| e.code), Some(-32602), "relative escape on Windows is outside");
        assert_eq!(read(r"D:\other\b.txt").err().map(|e| e.code), Some(-32602), "another drive is outside");
        assert_eq!(Parts::of(Os::Windows, r"\\srv\share\x\..\y").map(|p| p.path(Os::Windows)), Some(r"\\srv\share\y".to_owned()));
    }
}
