//! A helper's session files (A35): which of them the helper provably owns, so they go once its process has closed.
//! FILES is upstream's `apps/server/src/provider/acp/AntigravitySessionFiles.ts`, PATHS its
//! `AntigravityProfilePaths.ts` and CHILD its `AntigravityChildWork.ts`. The kiln crate reads the files and the
//! database, within A65's limits, and deletes; what it read is passed in.

use serde_json::Value;

use super::wire::trim;
use super::{Os, Profile};

/// The rows that say whose agy 1.5's session is: no more than two, since one alone counts (FILES:76-79).
pub const OWNERSHIP: &str = "SELECT data FROM trajectory_metadata_blob WHERE length(data) <= ?1 LIMIT 2";

/// The largest metadata blob read (FILES:23).
pub const MAX_BLOB_BYTES: i64 = 1024 * 1024;

/// How long a read waits on agy's lock, in milliseconds: the database is opened read-only, with this
/// `PRAGMA busy_timeout`, and closed right after (FILES:74-75, 100-102).
pub const BUSY_TIMEOUT_MS: u32 = 100;

/// Field numbers of the runtime's `TrajectoryMetadata` proto (FILES:18-22).
const WORKSPACES: u64 = 1;
const WORKSPACE_URI: u64 = 1;
const SESSION_ID: u64 = 6;
const WORKSPACE_URIS: u64 = 7;

/// A helper session's files under its profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionFiles {
    os: Os,
    acp: String,
    id: String,
}

/// A path deleted where it's there: a file, or a folder with everything in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removal {
    pub path: String,
    pub folder: bool,
}

impl SessionFiles {
    /// Session `id`'s, or none: an id that isn't a UUID v4 names no file (FILES:13, 125-127).
    pub fn of(os: Os, profile: &Profile, id: &str) -> Option<SessionFiles> {
        is_uuid_v4(id).then(|| SessionFiles { os, acp: profile.app_data(os), id: id.to_owned() })
    }

    fn base(&self, suffix: &str) -> String {
        self.os.join(&self.acp, &["conversations", &format!("{}{suffix}", self.id)])
    }

    /// The sidecar agy before 1.5 wrote beside its conversation.
    pub fn meta(&self) -> String {
        self.base(".meta")
    }

    /// agy 1.5's database, as parts below the profile for [`proven`].
    pub fn database(&self) -> [String; 3] {
        ["antigravity-acp".to_owned(), "conversations".to_owned(), format!("{}.db", self.id)]
    }

    /// What goes, in order; the first that can't be deleted leaves the rest (FILES:156-167).
    pub fn removals(&self) -> Vec<Removal> {
        let file = |path: String| Removal { path, folder: false };
        let mut out: Vec<Removal> = [".db", ".db-wal", ".db-shm", ".db-journal", ".meta"].iter().map(|s| file(self.base(s))).collect();
        out.push(Removal { path: self.os.join(&self.acp, &["brain", &self.id]), folder: true });
        out.push(file(self.os.join(&self.acp, &["annotations", &format!("{}.pbtxt", self.id)])));
        out
    }

    /// Whether the helper that ran in `cwd` owns the files, given what was read of them (FILES:133-154). `real` is a
    /// path's realpath, none where it can't be read.
    pub fn owned(&self, cwd: &str, read: &Read<'_>, real: impl Fn(&str) -> Option<String>) -> bool {
        match read {
            Read::Meta(text) => {
                let meta = serde_json::from_str::<Value>(text).ok();
                meta.as_ref().and_then(|m| m.get("cwd")).and_then(Value::as_str) == Some(cwd)
            }
            Read::Rows(rows) => {
                let [blob] = rows else { return false };
                let Some(workspaces) = workspaces(self.os, blob, &self.id) else { return false };
                let key = |path: &str| {
                    let resolved = real(path).unwrap_or_else(|| resolved(self.os, path));
                    if self.os == Os::Windows { resolved.to_lowercase() } else { resolved }
                };
                let own = key(cwd);
                workspaces.iter().all(|w| key(w) == own)
            }
        }
    }
}

/// What says whose the files are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Read<'a> {
    /// The `.meta` file's text, where there is one (agy before 1.5).
    Meta(&'a str),
    /// [`OWNERSHIP`]'s blobs otherwise; none where the database isn't at its proven path or couldn't be read, or a
    /// row isn't a blob.
    Rows(&'a [Vec<u8>]),
}

/// `/^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i`, Effect's `isUUID(4)`
/// (`.repos/effect/packages/effect/src/Schema.ts:7029-7034`).
fn is_uuid_v4(id: &str) -> bool {
    let groups: Vec<&str> = id.split('-').collect();
    let [a, b, c, d, e] = groups.as_slice() else { return false };
    let hex = |g: &str, n: usize| g.len() == n && g.bytes().all(|b| b.is_ascii_hexdigit());
    hex(a, 8) && hex(b, 4) && hex(c, 4) && c.starts_with('4') && hex(d, 4) && d.starts_with(['8', '9', 'a', 'b', 'A', 'B']) && hex(e, 12)
}

/// The workspaces a trajectory's metadata names, as paths: none where it's corrupt, names none, or names another
/// session (FILES:27-55, 89-97).
fn workspaces(os: Os, blob: &[u8], id: &str) -> Option<Vec<String>> {
    let mut session: Option<String> = None;
    let mut uris: Vec<String> = Vec::new();
    for (field, value) in fields(blob)? {
        if field == SESSION_ID && session.is_none() {
            session = Some(text(value)?).filter(|s| !s.is_empty());
        } else if field == WORKSPACES {
            for (nested, value) in fields(value)? {
                if nested == WORKSPACE_URI {
                    uris.extend(Some(text(value)?).filter(|u| !u.is_empty()));
                }
            }
        } else if field == WORKSPACE_URIS {
            uris.extend(Some(text(value)?).filter(|u| !u.is_empty()));
        }
    }
    if uris.is_empty() || session.is_some_and(|s| s != id) {
        return None;
    }
    uris.iter().map(|uri| file_url_path(os, uri)).collect()
}

/// Strict UTF-8 without its byte-order mark, trimmed as JavaScript trims.
fn text(bytes: &[u8]) -> Option<String> {
    std::str::from_utf8(bytes).ok().map(|s| trim(s).to_owned())
}

/// A message's length-delimited fields, none where it's malformed (CHILD:83-112).
fn fields(bytes: &[u8]) -> Option<Vec<(u64, &[u8])>> {
    let mut out = Vec::new();
    let mut at = 0usize;
    while at < bytes.len() {
        let key = varint(bytes, &mut at)?;
        match key % 8 {
            0 => {
                varint(bytes, &mut at)?;
            }
            1 => at = at.checked_add(8)?,
            5 => at = at.checked_add(4)?,
            2 => {
                let length = usize::try_from(varint(bytes, &mut at)?).ok()?;
                let end = at.checked_add(length)?;
                out.push((u64::try_from(key / 8).ok()?, bytes.get(at..end)?));
                at = end;
            }
            _ => return None,
        }
    }
    (at == bytes.len()).then_some(out)
}

/// Ten bytes at most, as upstream's reader takes (CHILD:86-95).
fn varint(bytes: &[u8], at: &mut usize) -> Option<u128> {
    let mut value = 0u128;
    for shift in (0..64).step_by(7) {
        let byte = *bytes.get(*at)?;
        *at += 1;
        value |= u128::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(value);
        }
    }
    None
}

/// Node's `fileURLToPath` (FILES:97): none for anything but a `file:` URL of this machine's, or a UNC one on Windows.
fn file_url_path(os: Os, url: &str) -> Option<String> {
    let rest = url.get(..5).filter(|scheme| scheme.eq_ignore_ascii_case("file:")).and_then(|_| url.get(5..))?;
    let rest = rest.split(['?', '#']).next().unwrap_or("").replace('\\', "/");
    let (host, path) = match rest.strip_prefix("//") {
        Some(authority) => authority.split_at_checked(authority.find('/')?)?,
        None => ("", rest.as_str()),
    };
    let host = if host.eq_ignore_ascii_case("localhost") { "" } else { host };
    let lower = path.to_ascii_lowercase();
    if !path.starts_with('/') || lower.contains("%2f") || (os == Os::Windows && lower.contains("%5c")) {
        return None;
    }
    let path = decoded(&without_dots(path))?;
    if os != Os::Windows {
        return host.is_empty().then_some(path);
    }
    let path = path.replace('/', "\\");
    if !host.is_empty() {
        return Some(format!("\\\\{host}{path}"));
    }
    let drive = path.get(1..)?;
    (drive.starts_with(|c: char| c.is_ascii_alphabetic()) && drive.get(1..2) == Some(":")).then(|| drive.to_owned())
}

/// A URL path's dot segments taken out, as the URL Standard takes them.
fn without_dots(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let segments: Vec<&str> = path.split('/').skip(1).collect();
    let last = segments.len().saturating_sub(1);
    for (i, segment) in segments.iter().enumerate() {
        match segment.to_ascii_lowercase().replace("%2e", ".").as_str() {
            ".." => {
                out.pop();
            }
            "." => {}
            _ => {
                out.push(segment);
                continue;
            }
        }
        if i == last {
            out.push("");
        }
    }
    format!("/{}", out.join("/"))
}

/// JavaScript's `decodeURIComponent`: none for a bad escape, or bytes that aren't UTF-8.
fn decoded(s: &str) -> Option<String> {
    let mut out = Vec::with_capacity(s.len());
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        if b != b'%' {
            out.push(b);
            continue;
        }
        let mut nibble = || bytes.next().and_then(|d| char::from(d).to_digit(16)).and_then(|d| u8::try_from(d).ok());
        let (high, low) = (nibble()?, nibble()?);
        out.push(high * 16 + low);
    }
    String::from_utf8(out).ok()
}

/// `path.resolve` of an absolute path, for one whose realpath can't be read: dots and doubled or trailing separators out.
fn resolved(os: Os, path: &str) -> String {
    let path = if os == Os::Windows { path.replace('/', "\\") } else { path.to_owned() };
    let sep = os.sep();
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split(sep) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    let lead = if os == Os::Windows { "" } else { "/" };
    format!("{lead}{}", parts.join(&sep.to_string()))
}

/// What is at a path, links not followed (A65).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entry {
    Missing,
    Link,
    File,
    Folder,
    Other,
}

/// agy's own file at `parts` below the profile, where it is at its literal path: from the profile's realpath `root`,
/// every folder and the file are there with their type, none a link, and the file's realpath is that path (A65;
/// PATHS:6-37). A link could point at another session's database.
pub fn proven(os: Os, root: &str, parts: &[impl AsRef<str>], entry: impl Fn(&str) -> Entry, real: impl Fn(&str) -> Option<String>) -> Option<String> {
    let mut at = root.to_owned();
    let last = parts.len().checked_sub(1)?;
    for (i, part) in parts.iter().enumerate() {
        at = os.join(&at, &[part.as_ref()]);
        if entry(&at) != if i == last { Entry::File } else { Entry::Folder } {
            return None;
        }
    }
    (real(&at).as_deref() == Some(at.as_str())).then_some(at)
}

#[cfg(test)]
mod tests;
