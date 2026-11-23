//! Managed installs of agy from Google's manifest, and the version gates (agy-t3code A12 to A18), the pure part:
//! which release to take, where it goes, what its records say, and what its checks accept. The kiln crate makes
//! the requests, files, locks and processes (`harness::agy_install`). Names in citations: REL
//! `apps/server/src/provider/antigravityCliRelease.ts`, INST `apps/server/src/provider/AntigravityInstallation.ts`,
//! MAN `apps/server/src/provider/model-manifest.json`, COMPAT `apps/server/src/provider/providerCompatibility.ts`,
//! DRV `apps/server/src/provider/Drivers/AntigravityDriver.ts`, at t3code f58085a1c2.

use std::cmp::Ordering;
use std::time::Duration;

use serde_json::Value;

use super::{Arch, Os};

// ------------------------------------------------------------------------------------------- versions (A12)

/// How kiln rates an agy version: MAN:89-98's ranges for the antigravity driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// `>=1.5.0 <2`.
    Supported,
    /// `<1.5.0`.
    Broken,
    /// In no range: 2.0.0 and later, and anything that doesn't read as a version (COMPAT:87-91).
    Unknown,
}

/// The versions MAN:93 recommends, named in refusals as the version to update to (`brokenVersionDetail`,
/// packages/provider-core/src/server/compatibility.ts:20-22).
pub const RECOMMENDED: &str = ">=1.5.12 <2";

/// The version in what agy reports, as COMPAT:83-86 reads it: a leading `v` dropped, then MAN:92's
/// `^(?:agy_acp_server_)?(\d+\.\d+\.\d+)(?:-[0-9A-Za-z.-]+)?$`, digits ASCII as in JavaScript.
pub fn stable(reported: &str) -> Option<[u64; 3]> {
    let s = reported.strip_prefix('v').unwrap_or(reported);
    let s = s.strip_prefix("agy_acp_server_").unwrap_or(s);
    let (core, pre) = s.split_once('-').map_or((s, None), |(c, p)| (c, Some(p)));
    if pre.is_some_and(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')) {
        return None;
    }
    triple(core)
}

/// `X.Y.Z` in ASCII digits, as `^\d+\.\d+\.\d+$`; a number past `u64` saturates, which orders as JavaScript's
/// `Number` does against the ranges' small bounds.
fn triple(s: &str) -> Option<[u64; 3]> {
    let mut parts = s.split('.');
    let mut out = [0; 3];
    for slot in &mut out {
        let part = parts.next().filter(|p| digits(p))?;
        *slot = part.bytes().fold(0u64, |n, b| n.saturating_mul(10).saturating_add(u64::from(b - b'0')));
    }
    parts.next().is_none().then_some(out)
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// What agy's `reported` version rates (COMPAT:73-91; MAN:94-97).
pub fn status(reported: &str) -> Status {
    match stable(reported) {
        Some(v) if v < [1, 5, 0] => Status::Broken,
        Some(v) if v < [2, 0, 0] => Status::Supported,
        _ => Status::Unknown,
    }
}

/// Install, activation and resolution refuse a withdrawn version: broken or unsupported (INST:238-241), and
/// agy's ranges rate none unsupported.
pub fn withdrawn(version: &str) -> bool {
    status(version) == Status::Broken
}

/// Where the agy a session runs came from (A1), as its refusal names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Runtime {
    /// kiln's managed install.
    Managed,
    /// A configured path or one on `PATH`, invoked as this.
    At(String),
}

/// A session start refuses only a broken version, and only one agy reported (A12, A22; DRV:337-357): why, for
/// the person, as `brokenVersionDetail` words it.
pub fn start_refusal(version: &str, runtime: &Runtime) -> Option<String> {
    if version.is_empty() || status(version) != Status::Broken {
        return None;
    }
    let action = match runtime {
        Runtime::Managed => format!("Update it with {INSTALL}"),
        Runtime::At(path) => format!("Update the Antigravity executable at {path}"),
    };
    Some(format!("Antigravity {version} does not work with this kiln release. {action} to {RECOMMENDED}, then retry."))
}

/// What a person updates a managed agy with: kiln's place for upstream's "Antigravity setup".
const INSTALL: &str = "kiln's Antigravity install";

/// Install and activation of a withdrawn release (INST:242-250).
pub const WITHDRAWN_RELEASE: &str = "This Antigravity release was withdrawn. Check for updates and try again.";

/// Resolving a managed release that was withdrawn since it was installed (INST:656-660).
pub fn withdrawn_installed(version: &str) -> String {
    format!("Antigravity {version} no longer works with this kiln release. Update it with {INSTALL}.")
}

/// Resolving that failed otherwise, as a record that doesn't parse (INST:704-709).
pub const READ_FAILED: &str = "Could not read the Antigravity installation. Reinstall it or set a custom executable path.";

/// Which of two versions is newer, as upstream's `compareSemverVersions` (packages/shared/src/semver.ts:97-141)
/// orders the plain `X.Y.Z` versions kiln records; others fall back to their text.
pub fn compare(a: &str, b: &str) -> Ordering {
    match (triple(a), triple(b)) {
        (Some(x), Some(y)) => x.cmp(&y),
        _ => a.cmp(b),
    }
}

// ---------------------------------------------------------------------------------- the host and Google's targets (A13)

/// The platform and processor, named as Rust's `std::env::consts` names them, where Google publishes agy
/// (REL:21-24): none elsewhere, and no request goes out there (INST:1226).
pub fn host(os: &str, arch: &str) -> Option<(Os, Arch)> {
    let os = match os {
        "linux" => Os::Linux,
        "macos" => Os::Macos,
        "windows" => Os::Windows,
        _ => return None,
    };
    let arch = match arch {
        "x86_64" => Arch::X64,
        "aarch64" => Arch::Arm64,
        _ => return None,
    };
    Some((os, arch))
}

/// Refusing a host Google publishes no agy for: `platform` and `arch` as the host names them (INST:671, 1279).
pub fn unpublished(platform: &str, arch: &str) -> String {
    format!("Google does not publish an Antigravity runtime for {platform}-{arch}. Use a supported environment or a custom executable.")
}

/// Google's manifests (REL:3-4).
pub const MANIFEST_BASE: &str = "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests";

/// A manifest read's time (INST:1242); a read that fails or runs out is ignored (INST:1243).
pub const MANIFEST_TIMEOUT: Duration = Duration::from_secs(10);

/// The loader whose presence makes a Linux host musl (INST:1232-1236).
pub fn musl_loader(arch: Arch) -> &'static str {
    match arch {
        Arch::Arm64 => "/lib/libc.musl-aarch64.so.1",
        Arch::X64 => "/lib/libc.musl-x86_64.so.1",
    }
}

/// Google's name for a host (REL:21-27): `<darwin|linux|windows>_<amd64|arm64>`, `_musl` on a musl Linux.
pub fn target(os: Os, arch: Arch, musl: bool) -> String {
    let platform = match os {
        Os::Linux => "linux",
        Os::Macos => "darwin",
        Os::Windows => "windows",
    };
    let cpu = match arch {
        Arch::X64 => "amd64",
        Arch::Arm64 => "arm64",
    };
    format!("{platform}_{cpu}{}", if os == Os::Linux && musl { "_musl" } else { "" })
}

/// The manifest to read for a host (INST:1238).
pub fn manifest_url(os: Os, arch: Arch, musl: bool) -> String {
    format!("{MANIFEST_BASE}/{}.json", target(os, arch, musl))
}

// ---------------------------------------------------------------------------------------- releases (A13, A14)

/// A release Google offers, checked (REL:13-19, 29-58).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: String,
    pub url: String,
    /// Lowercase hex.
    pub sha512: String,
    pub format: Format,
}

/// What the asset is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// A gzip tar holding only the executable (Linux, macOS).
    TarGz,
    /// The executable itself (Windows).
    Executable,
}

impl Release {
    /// Its folder's name, the SHA-512's first 64 hex digits (INST:844-845).
    pub fn id(&self) -> &str {
        self.sha512.get(..64).unwrap_or(&self.sha512)
    }
}

/// The release a manifest offers for a host, or none where the manifest doesn't fit REL:6-10's schema
/// (`{version: /^\d+\.\d+\.\d+$/, url, sha512: /^[a-fA-F0-9]{128}$/}`, other fields left aside) or its asset
/// isn't exactly where Google keeps that host's (A14; REL:38-50):
/// `https://storage.googleapis.com/antigravity-public/antigravity-cli/<version>-<digits>/<folder>/<file>`.
pub fn release(manifest: &Value, os: Os, arch: Arch, musl: bool) -> Option<Release> {
    let field = |key: &str| manifest.get(key).and_then(Value::as_str);
    let (version, url, sha512) = (field("version")?, field("url")?, field("sha512")?);
    if triple(version).is_none() || sha512.len() != 128 || !sha512.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let musl = os == Os::Linux && musl;
    let (platform, folder_os, extension) = match os {
        Os::Macos => ("mac", "darwin", "tar.gz"),
        Os::Linux => ("linux", "linux", "tar.gz"),
        Os::Windows => ("windows", "windows", "exe"),
    };
    let (cpu, folder_cpu) = match arch {
        Arch::X64 => ("x64", "x64"),
        Arch::Arm64 => ("arm64", "arm"),
    };
    let (suffix, folder_suffix) = if musl { ("_musl", "-musl") } else { ("", "") };
    let rest = url.strip_prefix(&format!("https://storage.googleapis.com/antigravity-public/antigravity-cli/{version}-"))?;
    let (build, file) = rest.split_once('/')?;
    if !digits(build) || file != format!("{folder_os}-{folder_cpu}{folder_suffix}/cli_{platform}_{cpu}{suffix}.{extension}") {
        return None;
    }
    let format = if os == Os::Windows { Format::Executable } else { Format::TarGz };
    Some(Release { version: version.to_owned(), url: url.to_owned(), sha512: sha512.to_ascii_lowercase(), format })
}

/// A download's limits (INST:56-61): 45 minutes, 512 MiB for the asset and for the executable in it, and room for
/// both plus 256 MiB before it starts.
pub const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(45 * 60);
pub const MAX_DOWNLOAD_BYTES: u64 = 512 * 1024 * 1024;
pub const MAX_EXECUTABLE_BYTES: u64 = 512 * 1024 * 1024;
pub const FREE_SPACE_MARGIN: u64 = 256 * 1024 * 1024;

/// Whether a disk with `available` bytes free takes a download (INST:933-946): one whose free space can't be
/// read does.
pub fn room(available: Option<u64>) -> Result<(), String> {
    let required = MAX_DOWNLOAD_BYTES + MAX_EXECUTABLE_BYTES + FREE_SPACE_MARGIN;
    match available {
        Some(free) if free < required => Err(format!("Antigravity needs at least {} MiB of free space to install.", required.div_ceil(1024 * 1024))),
        _ => Ok(()),
    }
}

/// How often a download says how far it is (INST:974).
pub const PROGRESS_EVERY: Duration = Duration::from_millis(250);

/// Download failures (INST:966-1001).
pub const DOWNLOAD_TOO_LARGE: &str = "The Antigravity download exceeded its allowed size.";
pub const DOWNLOAD_FAILED: &str = "Could not download Antigravity from Google. Check the network connection and any proxy settings, then try again.";
pub const CHECKSUM_FAILED: &str = "The Antigravity download failed its size or checksum check. Nothing was installed.";

// ------------------------------------------------------------------------------------------ the layout (A15)

/// A host's managed agy (INST:197-205): `<base>/tools/antigravity-acp/<platform>-<arch>`, with Node's names for
/// both, its releases in `versions/`, the one in use named by `active.json`, and proper-lockfile's lock beside it
/// (INST:391-407: it locks the folder, so the lock is `<managed>.lock`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub managed: String,
    pub versions: String,
    pub active: String,
    pub lock: String,
}

impl Layout {
    pub fn of(os: Os, arch: Arch, base: &str) -> Layout {
        let managed = os.join(base, &["tools", "antigravity-acp", &format!("{}-{}", os.node_platform(), arch.node_arch())]);
        Layout { versions: os.join(&managed, &["versions"]), active: os.join(&managed, &["active.json"]), lock: format!("{managed}.lock"), managed }
    }

    /// Release `id`'s folder.
    pub fn release(&self, os: Os, id: &str) -> String {
        os.join(&self.versions, &[id])
    }
}

/// The executable in a release (REL:55; INST:197).
pub fn executable_name(os: Os) -> &'static str {
    if os == Os::Windows { "agy.exe" } else { "antigravity" }
}

/// A release's record, and the most `active.json` or it may hold (INST:62-63, 252-262).
pub const RECORD: &str = ".install-complete.json";
pub const RECORD_MAX_BYTES: u64 = 8 * 1024;

/// Where a download and a new release are made before they're published: `versions/.install-XXXXXX/` holding
/// `download` and `runtime/` (INST:947-954), and the folder `active.json` is written in first, in the managed
/// folder (INST:892-897, 1083-1086).
pub const STAGING_PREFIX: &str = ".install-";
pub const DOWNLOAD: &str = "download";
pub const STAGED_RELEASE: &str = "runtime";
pub const POINTER_PREFIX: &str = "active.json.";
pub const POINTER: &str = "contents.tmp";

/// Where a damaged release is moved aside, in the staging folder, while its replacement is published (INST:1137).
pub const DISPLACED: &str = "displaced";

/// How often, and how far apart, a file operation is tried again on Windows, which briefly keeps a fresh runtime's
/// files open after a stop or an antivirus scan (INST:206-217): 40 more times, 250 ms apart. Elsewhere, once.
pub const WINDOWS_RETRIES: u32 = 40;
pub const WINDOWS_RETRY_EVERY: Duration = Duration::from_millis(250);

/// The modes upstream gives what it makes, except on Windows (INST:321-353, 355-380, 947-953, 1041, 1051, 1073,
/// 1077-1080): a published release can't be changed by agy's own updater.
pub mod mode {
    /// A published release's executable, record and folder.
    pub const EXECUTABLE: u32 = 0o555;
    pub const RECORD: u32 = 0o400;
    pub const RELEASE: u32 = 0o500;
    /// A folder opened up again to be removed.
    pub const UNLOCKED: u32 = 0o700;
    /// The download, the record and `active.json` as first written (flag `wx`).
    pub const WRITTEN: u32 = 0o600;
    /// The executable as it is extracted (flag `wx`), then once it's whole.
    pub const EXTRACTING: u32 = 0o700;
    pub const EXTRACTED: u32 = 0o755;
}

/// Whether a folder's name is a release's: 64 lowercase hex digits (INST:67).
pub fn is_release_id(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `active.json`'s text (INST:68, 875): `{"releaseId":"<id>"}`, as `JSON.stringify` writes it.
pub fn active_json(release: &str) -> String {
    format!("{{\"releaseId\":{}}}", Value::String(release.to_owned()))
}

/// The release `active.json` names, or none where it isn't one (INST:67-68).
pub fn active_release(text: &str) -> Option<String> {
    let v: Value = serde_json::from_str(text).ok()?;
    v.get("releaseId").and_then(Value::as_str).filter(|id| is_release_id(id)).map(str::to_owned)
}

/// A release's `.install-complete.json` (INST:69-73, 1062-1069).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub release: String,
    pub version: String,
    pub executable: String,
    pub bytes: u64,
}

impl Record {
    /// Its text, as `JSON.stringify` writes it (INST:1070-1072).
    pub fn json(&self) -> String {
        let s = |v: &str| Value::String(v.to_owned()).to_string();
        format!("{{\"releaseId\":{},\"version\":{},\"executable\":{{\"name\":{},\"bytes\":{}}}}}", s(&self.release), s(&self.version), s(&self.executable), self.bytes)
    }
}

/// What makes a managed release unusable, each with what the person is told (INST:444-540).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Damage {
    /// Missing, partly written, a link, or not executable.
    Incomplete,
    /// A record that isn't one, too large, or unreadable.
    Invalid,
    /// From before the CLI: its executable has another name (a 1.4 install's `agy_acp_server.par`).
    Predates { version: String },
    /// Its executable isn't the size recorded: changed in place, as by agy's own updater.
    Changed,
}

impl Damage {
    pub fn message(&self) -> String {
        match self {
            Damage::Incomplete => "The managed Antigravity runtime is incomplete. Reinstall it.".to_owned(),
            Damage::Invalid => "The managed runtime record is invalid. Reinstall Antigravity.".to_owned(),
            Damage::Predates { version } => format!("Antigravity {version} predates the Antigravity CLI and no longer works with this kiln release. Update it with {INSTALL}."),
            Damage::Changed => format!("The managed Antigravity runtime changed on disk. Reinstall it with {INSTALL}."),
        }
    }
}

/// Release `release`'s record read from `text` (INST:499-518).
pub fn read_record(text: &str, release: &str, os: Os) -> Result<Record, Damage> {
    let v: Value = serde_json::from_str(text).map_err(|_| Damage::Invalid)?;
    let id = v.get("releaseId").and_then(Value::as_str).filter(|id| is_release_id(id)).ok_or(Damage::Invalid)?;
    let version = v.get("version").and_then(Value::as_str).ok_or(Damage::Invalid)?;
    let executable = v.get("executable").ok_or(Damage::Invalid)?;
    let name = executable.get("name").and_then(Value::as_str).ok_or(Damage::Invalid)?;
    let bytes = executable.get("bytes").and_then(Value::as_f64).ok_or(Damage::Invalid)?;
    if id == release && name != executable_name(os) {
        return Err(Damage::Predates { version: version.to_owned() });
    }
    // JavaScript's safe integers, above zero (`Number.isSafeInteger`).
    let whole = bytes.fract() == 0.0 && bytes > 0.0 && bytes <= 9_007_199_254_740_991.0;
    if id != release || !whole || js_trim(version).is_empty() {
        return Err(Damage::Incomplete);
    }
    Ok(Record { release: id.to_owned(), version: version.to_owned(), executable: name.to_owned(), bytes: bytes as u64 })
}

/// A file as the installer found it, a link not followed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub link: bool,
    pub file: bool,
    pub mode: u32,
    pub size: u64,
}

/// Whether a release's executable (`None`: not there) is the one its record names (INST:423-442, 519-530).
pub fn check_executable(found: Option<Entry>, record: &Record, os: Os) -> Result<(), Damage> {
    match found {
        Some(e) if !e.link && e.file && (os == Os::Windows || e.mode & 0o111 != 0) => {
            if e.size == record.bytes {
                Ok(())
            } else {
                Err(Damage::Changed)
            }
        }
        _ => Err(Damage::Incomplete),
    }
}

/// The releases in `versions/` to prune (INST:821-830): every release but the active one and those leased to a
/// running agy. A staging folder isn't a release.
pub fn prunable<'a>(entries: &'a [String], active: &str, leased: impl Fn(&str) -> bool) -> Vec<&'a str> {
    entries.iter().map(String::as_str).filter(|e| *e != active && is_release_id(e) && !leased(e)).collect()
}

/// proper-lockfile's settings as upstream gives them (INST:401-406): a lock goes stale 30 s after its last
/// refresh, and its holder refreshes it every 10 s.
pub const LOCK_STALE: Duration = Duration::from_secs(30);
pub const LOCK_UPDATE: Duration = Duration::from_secs(10);

/// Whether a lock last refreshed `age` ago is stale (proper-lockfile's `isLockStale`: older than `stale`).
pub fn lock_stale(age: Duration) -> bool {
    age > LOCK_STALE
}

/// The waits between tries to take the lock (INST:405): 60 retries, from 25 ms doubling to at most 150 ms, as the
/// `retry` package spaces them (factor 2, no randomizing).
pub fn lock_waits() -> impl Iterator<Item = Duration> {
    (0..60u32).map(|attempt| Duration::from_millis(25u64.saturating_mul(1u64 << attempt.min(8)).min(150)))
}

/// Refusals at the lock (INST:408-417).
pub const LOCK_HELD: &str = "Another Antigravity installation is already in progress. Try again.";
pub const LOCK_FAILED: &str = "Could not lock the managed Antigravity directory. Try again.";

/// A managed folder or its `versions/` that is a symbolic link (INST:304-313), and a release that holds one
/// (INST:339-343).
pub const LINKED_ROOT: &str = "The managed Antigravity directory is a symbolic link. Remove it and reinstall.";
pub const LINKED_RELEASE: &str = "The managed Antigravity runtime contains an unexpected symbolic link. Reinstall it.";

/// Activation that didn't take (INST:866-871, 906-910).
pub const ACTIVATE_FAILED: &str = "Could not activate Antigravity. The previous runtime is unchanged. Check for locked files and try again.";

/// A release already there with another version (INST:917-921).
pub const WRONG_VERSION: &str = "The existing managed release has the wrong version. Remove it before reinstalling.";

/// Publishing a new release (INST:1111-1197): one that didn't move into place, one another process published
/// first at another version, a damaged one a running agy holds, and a damaged one that couldn't be replaced.
pub const PUBLISH_FAILED: &str = "Could not publish the Antigravity runtime. The previous release is unchanged. Try again.";
pub const PUBLISHED_ELSEWHERE: &str = "Another installation published a different Antigravity release.";
pub const RELEASE_HELD: &str = "Stop Antigravity sessions and sign-in flows before reinstalling its managed runtime.";
pub const REPLACE_FAILED: &str = "Could not replace the damaged Antigravity runtime. Check for open processes and try again.";
pub const REPLACE_RESTORED: &str = "Could not replace the damaged Antigravity runtime. The previous files were restored. Try again.";
pub const REPLACE_LOST: &str = "Could not replace the damaged Antigravity runtime, and the damaged files could not be restored. Reinstall Antigravity.";
pub const REPAIR_RESTORED: &str = "Could not activate the repaired Antigravity runtime. The previous files were restored. Try again.";
pub const REPAIR_LOST: &str = "Could not activate the repaired Antigravity runtime, and the damaged files could not be restored. Reinstall Antigravity.";

/// An install that failed for a reason of the machine's (INST:1213-1219), a check of the release installed that
/// failed so (INST:1331-1333), and a start that couldn't begin (INST:1365).
pub const INSTALL_FAILED: &str = "Could not install Antigravity. Check free disk space and directory access, then try again.";
pub const VERIFY_FAILED: &str = "Could not verify the installed Antigravity runtime.";
pub const START_FAILED: &str = "Could not start the Antigravity installation.";

/// What an install says as it goes (INST:923, 1004, 1052, 1308-1311).
pub const DOWNLOADING: &str = "Downloading Google's official Antigravity runtime.";
pub const CHECKING_INSTALLED: &str = "Checking the installed runtime.";
pub const EXTRACTING: &str = "Extracting the verified runtime.";
pub const CHECKING_DOWNLOADED: &str = "Checking the downloaded runtime.";

// ------------------------------------------------------------------------------ requests as `fetch` makes them (A56)

/// The most redirects Node's `fetch` follows: the Fetch Standard's HTTP-redirect fetch, step 5 ("If request's
/// redirect count is 20, then return a network error"), which undici implements.
pub const MAX_REDIRECTS: usize = 20;

/// Where a GET that was answered `status` goes next, as `fetch` follows redirects by default (A56; INST:959-961,
/// 1238): a 301, 302, 303, 307 or 308 with a `Location`, resolved against the URL that answered. None for any
/// other answer, which is the response.
pub fn redirect(status: u16, url: &str, location: Option<&str>) -> Option<String> {
    if !matches!(status, 301 | 302 | 303 | 307 | 308) {
        return None;
    }
    resolve(url, js_trim(location?))
}

/// `reference` resolved against absolute URL `base` (RFC 3986 §5.2, the fragment left off as a request leaves it).
fn resolve(base: &str, reference: &str) -> Option<String> {
    let reference = reference.split('#').next().unwrap_or_default();
    let (scheme, rest) = base.split_once("://")?;
    let has_scheme = reference.split_once(':').is_some_and(|(s, _)| s.starts_with(|c: char| c.is_ascii_alphabetic()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')));
    if has_scheme {
        return Some(reference.to_owned());
    }
    if let Some(net) = reference.strip_prefix("//") {
        return Some(format!("{scheme}://{net}"));
    }
    let (authority, target) = rest.find(['/', '?']).map_or((rest, "/"), |at| (rest.get(..at).unwrap_or(rest), rest.get(at..).unwrap_or("/")));
    let (path, query) = target.split_once('?').map_or((target, None), |(p, q)| (p, Some(q)));
    let path = if path.is_empty() { "/" } else { path };
    let joined = if reference.is_empty() {
        format!("{path}{}", query.map(|q| format!("?{q}")).unwrap_or_default())
    } else if reference.starts_with('?') {
        format!("{path}{reference}")
    } else if reference.starts_with('/') {
        reference.to_owned()
    } else {
        format!("{}{reference}", path.get(..path.rfind('/').map_or(0, |i| i + 1)).unwrap_or("/"))
    };
    let (path, query) = joined.split_once('?').map_or((joined.as_str(), None), |(p, q)| (p, Some(q)));
    Some(format!("{scheme}://{authority}{}{}", without_dots(path), query.map(|q| format!("?{q}")).unwrap_or_default()))
}

/// A path's `.` and `..` segments taken out (RFC 3986 §5.2.4).
fn without_dots(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let segments: Vec<&str> = path.split('/').collect();
    let last = segments.len().saturating_sub(1);
    for (i, segment) in segments.iter().enumerate() {
        match *segment {
            "." | ".." => {
                if *segment == ".." && out.len() > 1 {
                    out.pop();
                }
                if i == last {
                    out.push("");
                }
            }
            s => out.push(s),
        }
    }
    let joined = out.join("/");
    if joined.starts_with('/') { joined } else { format!("/{joined}") }
}

/// A content coding `fetch` takes off a response body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coding {
    /// `gzip` or `x-gzip`, members one after another.
    Gzip,
    /// `deflate`: zlib's wrapping, or raw where the first byte says so (`(b & 0x0F) != 0x08`).
    Deflate,
}

/// The codings to take off a body with `content-encoding` (A56), in the order to take them off, as undici's fetch
/// does: names lowercased, split on commas and trimmed, the last applied first. A coding it doesn't know stops it,
/// and the body is handed over as it came. `br` and `zstd`, which undici takes off, kiln can't: refused, so a body
/// is never checked as other bytes than upstream's.
pub fn codings(content_encoding: Option<&str>) -> Result<Vec<Coding>, String> {
    let header = content_encoding.unwrap_or_default().to_lowercase();
    let mut out = Vec::new();
    for name in header.split(',').map(js_trim).rev() {
        match name {
            "gzip" | "x-gzip" => out.push(Coding::Gzip),
            "deflate" => out.push(Coding::Deflate),
            "br" | "zstd" => return Err(format!("kiln can't take {name} off a response")),
            _ => return Ok(Vec::new()),
        }
    }
    Ok(out)
}

/// A body read as `response.json()` reads it: UTF-8, a byte-order mark dropped and what isn't UTF-8 replaced.
pub fn json_body(body: &[u8]) -> Option<Value> {
    let text = String::from_utf8_lossy(body);
    serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(&text)).ok()
}

// ------------------------------------------------------------------------------------------- the archive (A16)

/// Whether a gzip tar holds exactly the executable `name`, a regular file (INST:1009-1021): `list` is what
/// `tar -tzf` printed and `types` what `tar -tvzf` printed.
pub fn archive_holds_only(list: &str, types: &str, name: &str) -> bool {
    js_trim(list) == name && !js_trim(types).contains('\n') && types.starts_with('-')
}

/// The archive and extraction failures (INST:1017-1047).
pub const ARCHIVE_NOT_ONE: &str = "The Antigravity archive must contain one regular executable.";
pub const EXECUTABLE_TOO_LARGE: &str = "The Antigravity executable exceeded its size limit.";
pub const EXTRACT_FAILED: &str = "Could not extract the Antigravity executable.";

/// JavaScript's `String.prototype.trim`: Unicode's white space less U+0085, plus U+FEFF.
fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}

// --------------------------------------------------------------------------------------- update checks (A17)

/// How often opening an installation's status reads Google's manifest again (INST:60).
pub const UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Whether to read Google's manifest now (INST:1226-1231), `last` and `now` in milliseconds: a person's install
/// always does, and opening the status does once an hour has passed since the last read. Nothing else reads it.
pub fn check_due(last: Option<u64>, now: u64, install: bool) -> bool {
    install || last.is_none_or(|last| u128::from(now.saturating_sub(last)) >= UPDATE_CHECK_INTERVAL.as_millis())
}

/// What a manifest read leaves offered (INST:1245-1250): the last offer where the read failed, none where Google's
/// latest is withdrawn.
pub fn offered(previous: Option<Release>, read: Option<Release>) -> Option<Release> {
    match read {
        None => previous,
        Some(r) if withdrawn(&r.version) => None,
        Some(r) => Some(r),
    }
}

/// The version an installation's status shows once a release is offered (INST:1251-1264): the installed one where
/// it is newer than the offer and still works, else the offer's.
pub fn shown_version(installed: Option<&str>, offer: &str) -> String {
    match installed {
        Some(v) if compare(v, offer) == Ordering::Greater && !withdrawn(v) => v.to_owned(),
        _ => offer.to_owned(),
    }
}

/// What an install does (INST:1282-1297).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Work {
    /// Download, check and publish the offered release.
    Download(Release),
    /// Check the managed release installed, newer than any offer, again.
    Reverify(String),
}

/// What an install does, given the release Google offers and the managed release installed (its version): the
/// offer unless it is withdrawn or older than what's installed.
pub fn choose(offer: Option<&Release>, installed: Option<&str>) -> Result<Work, &'static str> {
    let offer = offer.filter(|r| !withdrawn(&r.version));
    match (offer, installed) {
        (Some(o), Some(v)) if compare(v, &o.version) != Ordering::Greater => Ok(Work::Download(o.clone())),
        (_, Some(v)) => Ok(Work::Reverify(v.to_owned())),
        (Some(o), None) => Ok(Work::Download(o.clone())),
        (None, None) => Err("Could not find a native Antigravity CLI release. Check the network connection and try again."),
    }
}

// ---------------------------------------------------------------------------------- validating a runtime (A18)

/// The throwaway profile a new runtime is checked on, made in the system's temp folder (INST:750, where upstream's
/// prefix is `t3-antigravity-validate-`; kiln names itself, as in `initialize`).
pub const VALIDATE_PREFIX: &str = "kiln-antigravity-validate-";

/// How long a new runtime has to answer `initialize` (INST:57).
pub const VALIDATION_TIMEOUT: Duration = Duration::from_secs(90);

/// Whether agy's `initialize` answer (the JSON-RPC result) identifies the release expected (INST:788-801):
/// Google's ACP server at that version, protocol 1 or 2, sessions it loads and resumes, sign-out, and a Google
/// sign-in. Values are tested as JavaScript tests them (`!x` where upstream wrote it).
pub fn identifies(answer: &Value, version: &str) -> bool {
    let caps = answer.get("agentCapabilities");
    let at = |path: &[&str]| path.iter().try_fold(caps?, |v, key| v.get(*key));
    answer.pointer("/agentInfo/name").and_then(Value::as_str) == Some("Antigravity ACP Server")
        && answer.pointer("/agentInfo/version").and_then(Value::as_str) == Some(version)
        && answer.get("protocolVersion").and_then(Value::as_f64).is_some_and(|p| p == 1.0 || p == 2.0)
        && at(&["loadSession"]) == Some(&Value::Bool(true))
        && at(&["sessionCapabilities", "resume"]).is_some_and(truthy)
        && at(&["auth", "logout"]).is_some_and(truthy)
        && answer.get("authMethods").and_then(Value::as_array).is_some_and(|m| m.iter().any(|m| m.get("id").and_then(Value::as_str) == Some("oauth-personal")))
}

/// JavaScript's truthiness.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// A runtime that answered something else (INST:797-800).
pub const NOT_IDENTIFIED: &str = "The downloaded runtime did not identify as the expected Google Antigravity release.";

/// A runtime that didn't answer in time (INST:734-743).
pub const VALIDATION_TIMED_OUT: &str = "Antigravity runtime verification timed out after 90 seconds. Check this machine's kiln logs for startup errors, then retry installation.";

/// Why a new runtime that exited before it answered couldn't start, from what it wrote to stderr (INST:807-816).
pub fn start_failure(stderr: &str) -> &'static str {
    if word(stderr, "AF_INET6") || word(stderr, "enforce_kernel_ipv6_support") {
        "Antigravity requires IPv6 socket support. Enable IPv6 in this environment. On WSL, remove ipv6.disable=1 from .wslconfig and run wsl --shutdown."
    } else if stderr.contains("page-size.cc") || stderr.contains("Compile-time page size does not match") {
        // INST:64-65.
        "Google's linux-arm64 Antigravity runtime needs a kernel with 4 KiB memory pages, and this kernel uses larger pages (as on Asahi Linux or Raspberry Pi 5). Use another machine or a custom Antigravity executable."
    } else {
        "The downloaded Antigravity runtime could not start in this environment."
    }
}

/// Whether `w` appears in `s` between word boundaries, as JavaScript's `\b` (ASCII word characters) has it.
fn word(s: &str, w: &str) -> bool {
    let is_word = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
    s.match_indices(w).any(|(at, _)| !is_word(s.get(..at).and_then(|b| b.chars().next_back())) && !is_word(s.get(at + w.len()..).and_then(|a| a.chars().next())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    /// The release id of `SHA`.
    fn id() -> &'static str {
        SHA.get(..64).unwrap_or_default()
    }

    fn manifest(url: &str) -> Value {
        json!({"version": "1.5.7", "url": url, "sha512": SHA})
    }

    /// The URL upstream's own test offers (antigravityCliRelease.test.ts:3-7).
    const DARWIN_ARM: &str = "https://storage.googleapis.com/antigravity-public/antigravity-cli/1.5.7-123/darwin-arm/cli_mac_arm64.tar.gz";

    /// Ported from antigravityCliRelease.test.ts:11-37: each host's target, and the asset each takes.
    #[test]
    fn agy_t3code_a13_a14_each_host_takes_googles_target_and_asset() {
        let table = [
            (Os::Macos, Arch::Arm64, false, "darwin_arm64", "darwin-arm/cli_mac_arm64.tar.gz"),
            (Os::Macos, Arch::X64, false, "darwin_amd64", "darwin-x64/cli_mac_x64.tar.gz"),
            (Os::Linux, Arch::Arm64, false, "linux_arm64", "linux-arm/cli_linux_arm64.tar.gz"),
            (Os::Linux, Arch::X64, false, "linux_amd64", "linux-x64/cli_linux_x64.tar.gz"),
            (Os::Linux, Arch::Arm64, true, "linux_arm64_musl", "linux-arm-musl/cli_linux_arm64_musl.tar.gz"),
            (Os::Linux, Arch::X64, true, "linux_amd64_musl", "linux-x64-musl/cli_linux_x64_musl.tar.gz"),
            (Os::Windows, Arch::Arm64, false, "windows_arm64", "windows-arm/cli_windows_arm64.exe"),
            (Os::Windows, Arch::X64, false, "windows_amd64", "windows-x64/cli_windows_x64.exe"),
        ];
        for (os, arch, musl, target_name, file) in table {
            assert_eq!(target(os, arch, musl), target_name);
            assert_eq!(manifest_url(os, arch, musl), format!("https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests/{target_name}.json"));
            let url = format!("https://storage.googleapis.com/antigravity-public/antigravity-cli/1.5.7-123/{file}");
            let r = release(&manifest(&url), os, arch, musl);
            let format = if os == Os::Windows { Format::Executable } else { Format::TarGz };
            assert_eq!(r, Some(Release { version: "1.5.7".into(), url, sha512: SHA.into(), format }), "{target_name}");
            assert_eq!(executable_name(os), if os == Os::Windows { "agy.exe" } else { "antigravity" });
        }
        assert_eq!(target(Os::Macos, Arch::Arm64, true), "darwin_arm64", "musl is Linux's alone");
    }

    /// Ported from antigravityCliRelease.test.ts:39-49: metadata that is invalid or names another asset is refused.
    #[test]
    fn agy_t3code_a14_a_release_elsewhere_or_unchecked_is_refused() {
        let changed = [
            json!({"version": "1.5.7", "url": DARWIN_ARM, "sha512": "invalid"}),
            manifest(&DARWIN_ARM.replace("https:", "http:")),
            manifest(&DARWIN_ARM.replace("storage.googleapis.com", "storage.googleapis.com.evil.test")),
            manifest(&DARWIN_ARM.replace("antigravity-public", "another-bucket")),
            manifest(&DARWIN_ARM.replace("darwin-arm", "linux-arm")),
            manifest(&format!("{DARWIN_ARM}?redirect=elsewhere")),
            manifest(&DARWIN_ARM.replace("1.5.7-123", "1.5.6-123")),
        ];
        for m in changed {
            assert_eq!(release(&m, Os::Macos, Arch::Arm64, false), None, "{m}");
        }
        assert!(release(&manifest(DARWIN_ARM), Os::Macos, Arch::Arm64, false).is_some());
        // AntigravityInstallation.test.ts:508-523: a "foreign download" offered to Windows.
        assert_eq!(release(&manifest("https://example.com/agy.exe"), Os::Windows, Arch::X64, false), None);
    }

    /// REL:6-10's schema: a version of three numbers, 128 hex digits (either case, kept lowercase), other fields
    /// ignored, and the build number in the asset's folder all digits.
    #[test]
    fn agy_t3code_a13_the_manifest_fits_upstreams_schema() {
        let upper = json!({"version": "1.5.7", "url": DARWIN_ARM, "sha512": SHA.to_ascii_uppercase(), "notes": "x"});
        let r = release(&upper, Os::Macos, Arch::Arm64, false);
        assert_eq!(r.as_ref().map(|r| (r.sha512.as_str(), r.id())), Some((SHA, id())));
        for bad in [
            json!({"version": "1.5", "url": DARWIN_ARM.replace("1.5.7", "1.5"), "sha512": SHA}),
            json!({"version": "1.5.7-rc.1", "url": DARWIN_ARM.replace("1.5.7", "1.5.7-rc.1"), "sha512": SHA}),
            json!({"version": "1.5.7", "url": DARWIN_ARM, "sha512": SHA.get(1..).unwrap_or_default()}),
            json!({"version": "1.5.7", "url": DARWIN_ARM}),
            json!({"version": 157, "url": DARWIN_ARM, "sha512": SHA}),
            json!([DARWIN_ARM]),
            manifest(&DARWIN_ARM.replace("1.5.7-123", "1.5.7-12a")),
            manifest(&DARWIN_ARM.replace("1.5.7-123/", "1.5.7-/")),
        ] {
            assert_eq!(release(&bad, Os::Macos, Arch::Arm64, false), None, "{bad}");
        }
    }

    /// Ported from providerCompatibility.test.ts:132-150 (MAN:89-98): below 1.5 broken, 1.5 up to 2 supported,
    /// 1.5.12 recommended; and COMPAT:83-91's reading, a leading `v` and agy's old prefix dropped.
    #[test]
    fn agy_t3code_a12_versions_rate_as_upstreams_manifest_says() {
        for v in ["1.1.1", "1.3.0", "1.4.1", "1.4.5", "1.4.9", "agy_acp_server_1.4.5", "1.4.5-beta"] {
            assert_eq!(status(v), Status::Broken, "{v}");
            assert!(withdrawn(v), "{v}");
        }
        for v in ["1.5.11", "1.5.0", "1.5.14", "v1.5.14", "1.99.99", "1.5.14-rc.1", "agy_acp_server_1.5.0"] {
            assert_eq!(status(v), Status::Supported, "{v}");
        }
        for v in ["2.0.0", "2.0.0-beta.1", "3.1.4", "", "1.5", "1.5.14+build", "1.5.14-", "V1.5.14", " 1.5.14", "1.5.14.1", "１.５.１４"] {
            assert_eq!(status(v), Status::Unknown, "{v:?}");
            assert!(!withdrawn(v), "{v:?}: nothing refuses an unknown version");
        }
        assert_eq!(RECOMMENDED, ">=1.5.12 <2");
    }

    /// Ported from AntigravityDriver.test.ts:538-571: a start on a version below 1.5 is refused after `initialize`,
    /// naming the executable to update; kiln's own install where it is the managed one.
    #[test]
    fn agy_t3code_a12_a22_a_start_refuses_only_a_broken_version() {
        assert_eq!(
            start_refusal("1.4.5", &Runtime::At("/opt/agy/bin/agy".into())).as_deref(),
            Some("Antigravity 1.4.5 does not work with this kiln release. Update the Antigravity executable at /opt/agy/bin/agy to >=1.5.12 <2, then retry.")
        );
        assert_eq!(
            start_refusal("1.4.9", &Runtime::Managed).as_deref(),
            Some("Antigravity 1.4.9 does not work with this kiln release. Update it with kiln's Antigravity install to >=1.5.12 <2, then retry.")
        );
        for v in ["", "1.5.0", "1.5.7", "2.0.0", "nightly"] {
            assert_eq!(start_refusal(v, &Runtime::Managed), None, "{v:?}");
        }
    }

    /// INST:197-205 and 1232-1236: the managed folder in Node's names, its records and lock beside it, on every
    /// platform; the musl loaders upstream looks for.
    #[test]
    fn agy_t3code_a15_the_managed_folder_is_laid_out_as_upstreams() {
        let linux = Layout::of(Os::Linux, Arch::X64, "/home/ada/.local/state/kiln");
        assert_eq!(linux.managed, "/home/ada/.local/state/kiln/tools/antigravity-acp/linux-x64");
        assert_eq!(linux.versions, "/home/ada/.local/state/kiln/tools/antigravity-acp/linux-x64/versions");
        assert_eq!(linux.active, "/home/ada/.local/state/kiln/tools/antigravity-acp/linux-x64/active.json");
        assert_eq!(linux.lock, "/home/ada/.local/state/kiln/tools/antigravity-acp/linux-x64.lock");
        assert_eq!(linux.release(Os::Linux, id()), format!("{}/{}", linux.versions, id()));
        assert_eq!(Layout::of(Os::Macos, Arch::Arm64, "/Users/ada/.kiln/").managed, "/Users/ada/.kiln/tools/antigravity-acp/darwin-arm64");
        let windows = Layout::of(Os::Windows, Arch::X64, r"C:\Users\ada\AppData\Local\kiln");
        assert_eq!(windows.managed, r"C:\Users\ada\AppData\Local\kiln\tools\antigravity-acp\win32-x64");
        assert_eq!(windows.active, r"C:\Users\ada\AppData\Local\kiln\tools\antigravity-acp\win32-x64\active.json");
        assert_eq!(windows.lock, r"C:\Users\ada\AppData\Local\kiln\tools\antigravity-acp\win32-x64.lock");
        assert_eq!((musl_loader(Arch::Arm64), musl_loader(Arch::X64)), ("/lib/libc.musl-aarch64.so.1", "/lib/libc.musl-x86_64.so.1"));
    }

    /// The records' bytes as upstream writes them (INST:1062-1074, 874-878; AntigravityInstallation.test.ts:59-83
    /// writes the same shapes), read back.
    #[test]
    fn agy_t3code_a15_records_are_written_and_read_as_upstreams() {
        let id = id();
        assert_eq!(active_json(id), format!("{{\"releaseId\":\"{id}\"}}"));
        assert_eq!(active_release(&active_json(id)).as_deref(), Some(id));
        assert_eq!(active_release(&format!("{{\"releaseId\":\"{}\",\"extra\":1}}", "1".repeat(64))), Some("1".repeat(64)));
        let upper = format!("{{\"releaseId\":\"{}\"}}", "A".repeat(64));
        for bad in ["", "{}", "{\"releaseId\":\"../evil\"}", upper.as_str(), "[1]"] {
            assert_eq!(active_release(bad), None, "{bad}");
        }
        let record = Record { release: id.into(), version: "1.5.7".into(), executable: "antigravity".into(), bytes: 20 };
        assert_eq!(record.json(), format!("{{\"releaseId\":\"{id}\",\"version\":\"1.5.7\",\"executable\":{{\"name\":\"antigravity\",\"bytes\":20}}}}"));
        assert_eq!(read_record(&record.json(), id, Os::Linux), Ok(record.clone()));
        assert_eq!(read_record(&record.json().replace("\"bytes\":20", "\"bytes\":20.0"), id, Os::Linux), Ok(record));
        assert_eq!(RECORD, ".install-complete.json");
        assert_eq!(RECORD_MAX_BYTES, 8192);
    }

    /// INST:444-540: what makes a release unusable, and what the person is told. Ported in part from
    /// AntigravityInstallation.test.ts:267-301 (a 1.4.5 release whose executable is `agy_acp_server.par`) and
    /// :1350-1362 (an executable changed on disk).
    #[test]
    fn agy_t3code_a15_a_damaged_release_says_what_is_wrong() {
        let id = "2".repeat(64);
        let legacy = format!("{{\"releaseId\":\"{id}\",\"version\":\"1.4.5\",\"executable\":{{\"name\":\"agy_acp_server.par\",\"bytes\":20}},\"harness\":{{\"name\":\"localharness_external\",\"bytes\":1}}}}");
        let predates = read_record(&legacy, &id, Os::Linux);
        assert_eq!(predates, Err(Damage::Predates { version: "1.4.5".into() }));
        assert!(predates.err().map(|d| d.message()).is_some_and(|m| m.contains("Antigravity 1.4.5 predates the Antigravity CLI")));
        let good = |bytes: &str, version: &str| format!("{{\"releaseId\":\"{id}\",\"version\":\"{version}\",\"executable\":{{\"name\":\"agy.exe\",\"bytes\":{bytes}}}}}");
        assert!(read_record(&good("20", "1.5.7"), &id, Os::Windows).is_ok());
        assert_eq!(read_record(&good("20", "1.5.7"), &id, Os::Linux), Err(Damage::Predates { version: "1.5.7".into() }), "Windows' name on Linux");
        for incomplete in [good("0", "1.5.7"), good("-3", "1.5.7"), good("2.5", "1.5.7"), good("9007199254740992", "1.5.7"), good("20", " \u{feff}")] {
            assert_eq!(read_record(&incomplete, &id, Os::Windows), Err(Damage::Incomplete), "{incomplete}");
        }
        assert_eq!(read_record(&good("20", "1.5.7"), &"3".repeat(64), Os::Windows), Err(Damage::Incomplete), "another release's record");
        let (quoted, upper) = (good("\"20\"", "1.5.7"), good("20", "1.5.7").replace(&id, &"A".repeat(64)));
        for invalid in ["", "{", "{}", quoted.as_str(), upper.as_str()] {
            assert_eq!(read_record(invalid, &id, Os::Windows), Err(Damage::Invalid), "{invalid}");
        }
        let record = Record { release: id.clone(), version: "1.5.7".into(), executable: "antigravity".into(), bytes: 20 };
        let exe = Entry { link: false, file: true, mode: 0o555, size: 20 };
        assert_eq!(check_executable(Some(exe), &record, Os::Linux), Ok(()));
        assert_eq!(check_executable(Some(Entry { size: 33, ..exe }), &record, Os::Linux), Err(Damage::Changed));
        assert!(Damage::Changed.message().contains("changed on disk"));
        for (found, os) in [(None, Os::Linux), (Some(Entry { link: true, ..exe }), Os::Linux), (Some(Entry { file: false, ..exe }), Os::Linux), (Some(Entry { mode: 0o644, ..exe }), Os::Linux)] {
            assert_eq!(check_executable(found, &record, os), Err(Damage::Incomplete), "{found:?}");
        }
        assert_eq!(check_executable(Some(Entry { mode: 0o644, ..exe }), &record, Os::Windows), Ok(()), "Windows has no execute bits");
        assert_eq!(Damage::Incomplete.message(), "The managed Antigravity runtime is incomplete. Reinstall it.");
        assert_eq!(Damage::Invalid.message(), "The managed runtime record is invalid. Reinstall Antigravity.");
    }

    /// AntigravityInstallation.test.ts:1327-1348 pins a published release's modes; INST:947-953, 1041 and 1051 the
    /// rest.
    #[test]
    fn agy_t3code_a15_modes_lock_a_published_release() {
        assert_eq!((mode::RELEASE, mode::EXECUTABLE, mode::RECORD), (0o500, 0o555, 0o400));
        assert_eq!((mode::WRITTEN, mode::EXTRACTING, mode::EXTRACTED, mode::UNLOCKED), (0o600, 0o700, 0o755, 0o700));
        assert_eq!((WINDOWS_RETRIES, WINDOWS_RETRY_EVERY), (40, Duration::from_millis(250)));
    }

    /// INST:821-830: pruning keeps the active release, leased ones and anything that isn't a release.
    #[test]
    fn agy_t3code_a15_pruning_spares_the_active_and_leased_releases() {
        let (active, leased, old) = ("a".repeat(64), "b".repeat(64), "c".repeat(64));
        let entries = vec![active.clone(), leased.clone(), old.clone(), ".install-x1y2z3".to_owned(), "notes".to_owned()];
        assert_eq!(prunable(&entries, &active, |e| e == leased), vec![old.as_str()]);
    }

    /// proper-lockfile as INST:401-406 sets it.
    #[test]
    fn agy_t3code_a15_the_lock_waits_and_goes_stale_as_upstreams() {
        let waits: Vec<u128> = lock_waits().map(|d| d.as_millis()).collect();
        assert_eq!(waits.len(), 60);
        assert_eq!(waits.get(..5), Some(&[25, 50, 100, 150, 150][..]));
        assert!(waits.iter().skip(3).all(|w| *w == 150));
        assert!(!lock_stale(Duration::from_secs(30)) && lock_stale(Duration::from_millis(30_001)));
        assert_eq!(LOCK_UPDATE, Duration::from_secs(10));
    }

    /// A56: the requests to Google follow redirects as `fetch` does, resolving where each says to go.
    #[test]
    fn agy_t3code_a56_downloads_follow_redirects_as_fetch_does() {
        let at = "https://storage.googleapis.com/antigravity-public/antigravity-cli/1.5.7-123/linux-x64/cli_linux_x64.tar.gz";
        for status in [301, 302, 303, 307, 308] {
            assert_eq!(redirect(status, at, Some("https://dl.google.com/x.tar.gz")).as_deref(), Some("https://dl.google.com/x.tar.gz"), "{status}");
        }
        for status in [200, 304, 300, 404] {
            assert_eq!(redirect(status, at, Some("https://dl.google.com/x.tar.gz")), None, "{status}");
        }
        assert_eq!(redirect(302, at, None), None, "no Location: the response is the answer");
        assert_eq!(redirect(302, at, Some("//mirror.example/a?b=1#c")).as_deref(), Some("https://mirror.example/a?b=1"));
        assert_eq!(redirect(302, at, Some("/elsewhere/agy.tar.gz")).as_deref(), Some("https://storage.googleapis.com/elsewhere/agy.tar.gz"));
        assert_eq!(redirect(302, at, Some("../../2.0.0-1/x.tar.gz")).as_deref(), Some("https://storage.googleapis.com/antigravity-public/antigravity-cli/2.0.0-1/x.tar.gz"));
        assert_eq!(redirect(302, at, Some("./y.tar.gz")).as_deref(), Some("https://storage.googleapis.com/antigravity-public/antigravity-cli/1.5.7-123/linux-x64/y.tar.gz"));
        assert_eq!(redirect(307, "https://example.run.app/manifests/linux_amd64.json?a=1", Some("?a=2")).as_deref(), Some("https://example.run.app/manifests/linux_amd64.json?a=2"));
        assert_eq!(redirect(301, "https://example.run.app", Some("next")).as_deref(), Some("https://example.run.app/next"));
        assert_eq!(MAX_REDIRECTS, 20);
    }

    /// A56: `accept-encoding: gzip, deflate` is sent, so what comes back encoded is taken off as undici takes it off.
    #[test]
    fn agy_t3code_a56_bodies_are_decoded_as_undici_decodes_them() {
        assert_eq!(codings(None), Ok(vec![]));
        assert_eq!(codings(Some("gzip")), Ok(vec![Coding::Gzip]));
        assert_eq!(codings(Some("X-GZIP")), Ok(vec![Coding::Gzip]));
        assert_eq!(codings(Some("gzip, deflate")), Ok(vec![Coding::Deflate, Coding::Gzip]), "the last applied comes off first");
        assert_eq!(codings(Some("identity")), Ok(vec![]));
        assert_eq!(codings(Some("deflate, identity")), Ok(vec![]), "a coding it doesn't know stops it");
        assert!(codings(Some("br")).is_err() && codings(Some("gzip, zstd")).is_err());
        assert_eq!(json_body(b"\xef\xbb\xbf{\"version\":\"1.5.7\"}"), Some(json!({"version": "1.5.7"})));
        assert_eq!(json_body(b"{\"version\":\"1.5.7\",\"notes\":\"\xff\"}").and_then(|v| v.get("version").cloned()), Some(json!("1.5.7")));
        assert_eq!(json_body(b"not json"), None);
    }

    /// Ported from AntigravityInstallation.test.ts:339-361, whose three archives are a link named `antigravity`, a
    /// member `../antigravity`, and `antigravity` twice: `tar`'s listings of each, and of the archive it accepts.
    #[test]
    fn agy_t3code_a16_only_one_regular_executable_passes() {
        let good_types = "-rwxr-xr-x 0/0              20 1969-12-31 16:00 antigravity\n";
        assert!(archive_holds_only("antigravity\n", good_types, "antigravity"));
        assert!(!archive_holds_only("antigravity\n", "lrw-r--r-- 0/0               0 1969-12-31 16:00 antigravity -> ../../outside\n", "antigravity"));
        assert!(!archive_holds_only("../antigravity\n", "-rwxr-xr-x 0/0              20 1969-12-31 16:00 ../antigravity\n", "antigravity"));
        assert!(!archive_holds_only("antigravity\nantigravity\n", &format!("{good_types}{good_types}"), "antigravity"));
        assert!(!archive_holds_only("", "", "antigravity"));
        assert!(!archive_holds_only("antigravity\n", &format!(" {good_types}"), "antigravity"), "the long listing must start with `-` itself");
        assert!(archive_holds_only("antigravity\r\n", good_types.replace('\n', "\r\n").as_str(), "antigravity"));
    }

    /// INST:56-61 and 933-946: the download's limits, and room for it.
    #[test]
    fn agy_t3code_a14_a_download_needs_room_and_has_limits() {
        assert_eq!((MAX_DOWNLOAD_BYTES, MAX_EXECUTABLE_BYTES), (512 << 20, 512 << 20));
        assert_eq!(DOWNLOAD_TIMEOUT, Duration::from_secs(2700));
        assert_eq!(room(Some(1280 << 20)), Ok(()));
        assert_eq!(room(Some((1280 << 20) - 1)), Err("Antigravity needs at least 1280 MiB of free space to install.".to_owned()));
        assert_eq!(room(None), Ok(()), "free space that can't be read doesn't stop it");
    }

    /// Ported from AntigravityInstallation.test.ts:362-387 (INST:1222-1231): a person's install always reads the
    /// manifest; opening the status does at most hourly.
    #[test]
    fn agy_t3code_a17_the_manifest_is_read_on_install_and_hourly_on_a_look() {
        let hour = 3_600_000;
        assert!(check_due(None, 5, false), "the first look reads it");
        assert!(!check_due(Some(1_000), 1_000 + hour - 1, false));
        assert!(check_due(Some(1_000), 1_000 + hour, false));
        assert!(check_due(Some(1_000), 1_001, true), "an install always reads it");
        assert!(!check_due(Some(5_000), 1_000, false), "a clock gone back waits, as upstream's negative difference does");
    }

    fn offer(version: &str) -> Release {
        Release { version: version.into(), url: String::new(), sha512: SHA.into(), format: Format::TarGz }
    }

    /// Ported from AntigravityInstallation.test.ts:389-456 and 458-506 (INST:1245-1297): a withdrawn latest clears
    /// the offer, a failed read keeps the last one, a newer managed release is checked again rather than replaced,
    /// and an older or equal one is replaced.
    #[test]
    fn agy_t3code_a17_offers_and_what_an_install_does() {
        assert_eq!(offered(Some(offer("1.5.7")), None), Some(offer("1.5.7")));
        assert_eq!(offered(Some(offer("1.5.7")), Some(offer("1.4.9"))), None);
        assert_eq!(offered(None, Some(offer("1.5.8"))), Some(offer("1.5.8")));
        assert_eq!(shown_version(Some("1.5.7"), "1.5.6"), "1.5.7");
        assert_eq!(shown_version(Some("1.5.7"), "1.5.8"), "1.5.8");
        assert_eq!(shown_version(Some("1.4.9"), "1.4.1"), "1.4.1", "a withdrawn install isn't kept");
        assert_eq!(shown_version(None, "1.5.6"), "1.5.6");
        assert_eq!(choose(Some(&offer("1.5.8")), Some("1.5.7")), Ok(Work::Download(offer("1.5.8"))));
        assert_eq!(choose(Some(&offer("1.5.7")), Some("1.5.7")), Ok(Work::Download(offer("1.5.7"))), "the same version installs again, reusing a valid release");
        assert_eq!(choose(Some(&offer("1.5.6")), Some("1.5.7")), Ok(Work::Reverify("1.5.7".into())));
        assert_eq!(choose(None, Some("1.5.7")), Ok(Work::Reverify("1.5.7".into())));
        assert_eq!(choose(Some(&offer("1.4.9")), None).map_err(str::to_owned), Err("Could not find a native Antigravity CLI release. Check the network connection and try again.".to_owned()));
        assert_eq!(compare("1.5.10", "1.5.9"), Ordering::Greater);
    }

    /// Hosts Google publishes for, and the refusal elsewhere (REL:21-24; AntigravityInstallation.test.ts:1296-1306).
    #[test]
    fn agy_t3code_a13_only_hosts_google_publishes_for_are_supported() {
        assert_eq!(host("linux", "x86_64"), Some((Os::Linux, Arch::X64)));
        assert_eq!(host("macos", "aarch64"), Some((Os::Macos, Arch::Arm64)));
        assert_eq!(host("windows", "aarch64"), Some((Os::Windows, Arch::Arm64)));
        assert_eq!(host("freebsd", "x86_64"), None);
        assert_eq!(host("linux", "riscv64"), None);
        assert_eq!(unpublished("freebsd", "x86_64"), "Google does not publish an Antigravity runtime for freebsd-x86_64. Use a supported environment or a custom executable.");
    }

    /// agy 1.5.14's `initialize` answer (docs/research/agy-acp/live-1.5.14-macos-arm64.log:10).
    fn answer() -> Value {
        json!({
            "protocolVersion": 1,
            "agentCapabilities": {"loadSession": true, "promptCapabilities": {"image": true}, "sessionCapabilities": {"resume": {}, "close": {}}, "auth": {"logout": {}}},
            "agentInfo": {"name": "Antigravity ACP Server", "version": "1.5.14"},
            "authMethods": [{"id": "oauth-personal", "name": "Log in with Google"}, {"id": "gemini-api-key"}],
        })
    }

    /// INST:788-801: the answer must name Google's server at the expected version, with what kiln relies on; `{}`
    /// counts as present, as in JavaScript.
    #[test]
    fn agy_t3code_a18_a_new_runtime_must_identify_as_the_release() {
        assert!(identifies(&answer(), "1.5.14"));
        assert!(!identifies(&answer(), "1.5.13"), "another version");
        let mut two = answer();
        if let Some(p) = two.pointer_mut("/protocolVersion") {
            *p = json!(2.0);
        }
        assert!(identifies(&two, "1.5.14"));
        let changes: [(&str, Value); 8] = [
            ("/protocolVersion", json!(3)),
            ("/agentInfo/name", json!("Antigravity")),
            ("/agentCapabilities/loadSession", json!("true")),
            ("/agentCapabilities/sessionCapabilities/resume", json!(null)),
            ("/agentCapabilities/sessionCapabilities/resume", json!(false)),
            ("/agentCapabilities/auth/logout", json!("")),
            ("/agentCapabilities/auth/logout", json!(0)),
            ("/authMethods/0/id", json!("oauth-business")),
        ];
        for (at, value) in changes {
            let mut a = answer();
            if let Some(slot) = a.pointer_mut(at) {
                *slot = value.clone();
            }
            assert!(!identifies(&a, "1.5.14"), "{at} = {value}");
        }
        let mut no_auth = answer();
        if let Some(caps) = no_auth.get_mut("agentCapabilities").and_then(Value::as_object_mut) {
            caps.remove("auth");
        }
        assert!(!identifies(&no_auth, "1.5.14"));
        assert!(!identifies(&json!({}), "1.5.14"));
        assert_eq!(VALIDATION_TIMEOUT, Duration::from_secs(90));
    }

    /// Ported from AntigravityInstallation.test.ts:643-675 (INST:807-816): the stderr of a runtime that couldn't
    /// start says why.
    #[test]
    fn agy_t3code_a18_a_runtime_that_cannot_start_says_why() {
        let page = "F1111 11:50:12.383176 page-size.cc:19] Check failed: sysconf(_SC_PAGE_SIZE) == kPageSize (16384 vs. 4096) Compile-time page size does not match runtime page size";
        assert!(start_failure(page).contains("4 KiB memory pages"));
        assert!(start_failure("OSError: [Errno 97] socket.AF_INET6 not supported").starts_with("Antigravity requires IPv6 socket support."));
        assert!(start_failure("abseil enforce_kernel_ipv6_support failed").starts_with("Antigravity requires IPv6"));
        assert_eq!(start_failure("XAF_INET6 AF_INET6_x"), "The downloaded Antigravity runtime could not start in this environment.", "only as a word");
        assert_eq!(start_failure(""), "The downloaded Antigravity runtime could not start in this environment.");
    }
}
