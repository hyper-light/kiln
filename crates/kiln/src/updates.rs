//! Upgrading kiln from its own UI (System → Updates).
//!
//! * **Runners**, without a restart and without losing anything, always through
//!   `kiln install --agent --upgrade` on the machine: a runner from before in-place upgrades gets
//!   a new runner beside it (the old one keeps its terminals, agent sessions and jobs, and is
//!   retired once they end; see `crate::upgrade`), a newer one takes the new binary in place.
//!   Runners that announce [`CAP_UPGRADE`] are sent [`ServerMsg::Upgrade`] and do it themselves.
//!   Older ones are upgraded through a terminal session kiln opens on them for the purpose (never
//!   listed as anyone's terminal) that downloads the binary from this server, checks it and runs
//!   the same command, so a runner that knows nothing of this can still be upgraded.
//!   Runners are brought to this server's build (the one it speaks the protocol of); machines of
//!   another platform get the matching build: one uploaded here, else this version's GitHub
//!   release, fetched once and then served from here.
//! * **The server**: in Kubernetes, a rollout restart of its Deployment (the new pod starts on the
//!   image now on the node; a check pod reads which build that image holds, so kiln can say
//!   whether restarting changes anything). Installed as a service under `kiln supervise`, it
//!   replaces its own binary (an uploaded one, or a newer GitHub release) and the supervisor
//!   restarts it.
//!
//! Jobs live in memory (the latest few) and reach the UI as `update_job` events; `updates`
//! events say the overview changed.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use parking_lot::Mutex;
use serde::Serialize;
use sha2::{Digest as _, Sha256};

use crate::hub::Hub;
use crate::proto::{AgentMsg, CAP_UPGRADE, ServerMsg};

/// Jobs kept for the UI.
const KEEP_JOBS: usize = 40;
/// Output lines kept per job.
const KEEP_LINES: usize = 400;
/// How long `install --agent --upgrade` may take on a runner. How long the server waits on an
/// upgrade is [`Waits`].
const INSTALL_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// How long the new runner has to report in after its install finished.
const REPORT_IN: Duration = Duration::from_secs(90);
/// How often GitHub is asked about releases (it allows 60 unauthenticated requests an hour).
const RELEASE_TTL: Duration = Duration::from_secs(15 * 60);
/// How long an image check stays good.
const IMAGE_TTL: Duration = Duration::from_secs(10 * 60);
/// Terminal sessions kiln opens to upgrade older runners carry this in their command: they are
/// never listed (no one's terminal tab), also after a restart that adopts them back.
pub const HIDDEN_MARK: &str = "# kiln-upgrade ";
/// What a terminal-driven upgrade prints when it ends, for the job to read.
pub(crate) const OK_MARK: &str = "KILN-UPGRADE-OK";
pub(crate) const FAIL_MARK: &str = "KILN-UPGRADE-FAIL";
/// Labels of the pod that reads which build an image holds. Deliberately not
/// `app.kubernetes.io/managed-by=kiln`: the job-pod reaper owns those.
const CHECK_SELECTOR: &str = "kiln.dev/role=image-check";

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(rename = "UpdateJobState"))]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Running,
    Done,
    Failed,
}

/// One upgrade, as the UI follows it.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(rename = "UpdateJob"))]
pub struct Job {
    pub id: String,
    /// "runner" or "server".
    pub kind: &'static str,
    /// The machine, or "server".
    pub target: String,
    /// "native" (the runner's own upgrade command), "terminal" (through a terminal on an older
    /// runner), "build" (the machine builds the newest kiln itself, `crate::fleet`), "restart"
    /// (Kubernetes rollout) or "replace" (the server's binary).
    pub method: &'static str,
    pub state: JobState,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub from_build: Option<String>,
    pub to_build: Option<String>,
    /// The commit it brings the machine to, when kiln knows it.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub commit: Option<String>,
    /// A build's: the machine that builds it, when another than the runner's own
    /// (`crate::fleet`); the runner downloads that build.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub on: Option<String>,
    /// The machine reported running `to_build`.
    pub reached: bool,
    pub log: Vec<String>,
    pub error: Option<String>,
    /// Kiln stopped waiting for it: which of its [`Waits`] ran out ("upgrade", "jobs" or "build").
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub timed_out: Option<&'static str>,
    /// Its last log line is a progress line (a terminal's carriage return draws it over): the
    /// next line takes its place.
    #[serde(skip)]
    progress: bool,
    /// The runner upgrades blue/green ([`crate::proto::CAP_BLUE_GREEN`]), and (`handed_over`) it
    /// said the new build took over.
    #[serde(skip)]
    blue_green: bool,
    #[serde(skip)]
    handed_over: bool,
    /// A blue/green upgrade's: the agent sessions its machine held as it began, which its replant's
    /// record lists the transfers of (docs/ci.md W27-R08).
    #[serde(skip)]
    sessions: Vec<String>,
}

/// A binary kiln can hand out for a platform.
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct Binary {
    pub target: String,
    pub sha256: String,
    pub size: u64,
    /// "server" (this server's own), "upload", "release" (a GitHub release), "built" (by kiln's
    /// own release pipeline, `run` and `sha`) or "machine" (a machine built it of itself, `by`
    /// and `sha`; `crate::fleet`).
    pub origin: String,
    pub at: i64,
    #[serde(default)]
    pub build: String,
    /// The run of the release pipeline that built it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<i64>,
    /// The commit it was built from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha: Option<String>,
    /// The machine that built it of itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct ReleaseInfo {
    /// The latest release's version, when there is one.
    pub latest: Option<String>,
    /// It is newer than this server.
    pub newer: bool,
    pub url: Option<String>,
    pub error: Option<String>,
    /// 0: not asked yet.
    pub checked_at: i64,
}

/// Which build the server's image holds on its node (Kubernetes).
#[derive(Debug, Clone, Serialize, Default)]
pub struct ImageCheck {
    pub image: String,
    pub node: Option<String>,
    pub build: Option<String>,
    /// It differs from the running server's build: a restart starts that one.
    pub newer: bool,
    pub error: Option<String>,
    /// 0: not checked yet.
    pub checked_at: i64,
}

#[derive(Default)]
pub struct Updates {
    jobs: Mutex<VecDeque<Job>>,
    release: Mutex<Option<(Instant, ReleaseInfo)>>,
    image: Mutex<Option<(Instant, ImageCheck)>>,
    checking_release: AtomicBool,
    checking_image: AtomicBool,
    /// A push to the release branch: the server's commit may be there now (`in_step_loop`).
    in_step_wake: crate::rt::Notify,
    /// How long upgrades are waited on, once read (`waits`).
    waits: Mutex<Option<Waits>>,
    /// Every runner on the newest kiln.
    pub fleet: crate::fleet::Fleet,
    /// The newest binary kept per platform, by target, as kiln's store of bytes holds them
    /// ([`load`]).
    kept: Mutex<HashMap<String, Binary>>,
    /// Immutable content-addressed binaries retained per platform (newest first, `>= 3` plus any
    /// build referenced by an active rollout job) so concurrent rollouts never 404 or truncate.
    retained: Mutex<HashMap<String, Vec<Binary>>>,
}

impl Updates {
    /// The release branch moved (a push kiln saw): look again at once whether every platform can
    /// be built from the server's commit, rather than at the next tick.
    pub fn wake_in_step(&self) {
        self.in_step_wake.notify();
    }
}

/// A short, stable id of a build: the start of its binary's SHA-256.
pub fn build_id(sha256_hex: &str) -> String {
    sha256_hex.get(..12).unwrap_or(sha256_hex).to_owned()
}

/// This binary, as kiln tells builds apart ([`own_binary`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Own {
    pub sha256: String,
    pub size: u64,
    /// The build it is ([`build_id`]), or the build it was before kiln signed it on this Mac
    /// (`crate::os::macsign`).
    pub build: String,
}

/// Where knowing this binary stands ([`own_binary`]). Nothing reads it before something asks, and
/// no ask holds a thread while it's read.
enum OwnState {
    /// Opened ([`open_own`]), none of it read. A server or runner opens it as it starts, so a binary
    /// another process puts at its path meanwhile (an upgrade's) is never taken for this one.
    Unasked(Result<Arc<std::fs::File>, String>),
    /// Being read on a thread of its own ([`OwnBinary::start`]).
    Reading,
    /// Read: what it is, or why it couldn't be.
    Known(Result<Own, String>),
}

/// What an ask of [`OwnBinary`] does next.
enum OwnNext {
    Known(Result<Own, String>),
    Wait,
    Read(Result<Arc<std::fs::File>, String>),
}

struct OwnBinary {
    /// Startup-opened handle to this executable, kept across the process lifetime so serving
    /// `/dl/kiln` never re-opens a mutable/deleted `/proc/self/exe` path.
    file: Result<Arc<std::fs::File>, String>,
    state: Mutex<OwnState>,
    /// Told as the state turns `Known`.
    known: crate::rt::Changed,
}

impl OwnBinary {
    fn opening(path: std::io::Result<PathBuf>) -> Self {
        let file = path.and_then(|p| crate::os::open_read_once(&p)).map(Arc::new).map_err(|e| format!("open this binary: {e}"));
        Self { file: file.clone(), state: Mutex::new(OwnState::Unasked(file)), known: crate::rt::Changed::new() }
    }

    /// The first ask takes the opened file to read; asks while it's read wait.
    fn next(&self) -> OwnNext {
        let mut state = self.state.lock();
        match std::mem::replace(&mut *state, OwnState::Reading) {
            OwnState::Unasked(file) => OwnNext::Read(file),
            OwnState::Reading => OwnNext::Wait,
            OwnState::Known(own) => {
                *state = OwnState::Known(own.clone());
                OwnNext::Known(own)
            }
        }
    }

    fn read(&self, file: Result<Arc<std::fs::File>, String>) -> Result<Own, String> {
        #[cfg(test)]
        tests::wait_while_reads_held();
        let own = file.and_then(|f| identify(&f).map_err(|e| format!("read this binary: {e}")));
        self.set(own.clone());
        own
    }

    fn set(&self, own: Result<Own, String>) {
        *self.state.lock() = OwnState::Known(own);
        self.known.notify();
    }

    /// Reads it on a thread of its own, below the priority of the process's other threads
    /// (`crate::os::lower_thread_priority`): whatever waits for it waits on, and nothing else does.
    fn start(&'static self, file: Result<Arc<std::fs::File>, String>) {
        let reader = std::thread::Builder::new().name("kiln-own-binary".to_owned()).spawn(move || {
            crate::os::lower_thread_priority();
            self.read(file)
        });
        if let Err(e) = reader {
            self.set(Err(format!("start reading this binary: {e}")));
        }
    }

    async fn get(&'static self) -> Result<Own, String> {
        loop {
            let known = self.known.listen();
            match self.next() {
                OwnNext::Known(own) => return own,
                OwnNext::Wait => known.await,
                OwnNext::Read(file) => {
                    self.start(file);
                    known.await;
                }
            }
        }
    }

    fn now(&'static self) -> Option<Result<Own, String>> {
        match self.next() {
            OwnNext::Known(own) => Some(own),
            OwnNext::Wait => None,
            OwnNext::Read(file) => {
                self.start(file);
                None
            }
        }
    }

    fn get_blocking(&self) -> Result<Own, String> {
        loop {
            let known = self.known.listen();
            match self.next() {
                OwnNext::Known(own) => return own,
                OwnNext::Wait => known.wait(),
                OwnNext::Read(file) => return self.read(file),
            }
        }
    }
}

fn own() -> &'static OwnBinary {
    static OWN: OnceLock<OwnBinary> = OnceLock::new();
    OWN.get_or_init(|| OwnBinary::opening(std::env::current_exe()))
}

/// Opens this binary, reading none of it: a server and a runner do as they start
/// ([`OwnState::Unasked`]).
pub fn open_own() {
    own();
}

/// Starts reading this binary now, for a process that wants it soon: a runner says its build as it
/// connects, and the read goes on beside the connection.
pub fn read_own() {
    let own = own();
    if let OwnNext::Read(file) = own.next() {
        own.start(file);
    }
}

/// This binary's SHA-256, size and build. The first ask starts reading it, on a thread of its own,
/// through the page cache without filling it ([`hash_through`]); every ask waits for it without
/// holding a thread.
pub async fn own_binary() -> Result<Own, String> {
    own().get().await
}

/// Startup-opened handle to this executable and its verified metadata (`sha256`, `size`, `build`),
/// safe on Linux even after the binary on disk has been replaced (never re-opens `/proc/self/exe`).
pub async fn own_file() -> anyhow::Result<(Arc<std::fs::File>, Own)> {
    let file = own().file.clone().map_err(anyhow::Error::msg)?;
    let info = own_binary().await.map_err(anyhow::Error::msg)?;
    Ok((file, info))
}

/// What's known of this binary now, never waiting (an ask starts reading it): `None` while it's read.
pub fn own_binary_now() -> Option<Result<Own, String>> {
    own().now()
}

/// [`own_binary`] for a command's own work and the blocking pool's jobs, never a server's or a
/// runner's shard: the calling thread reads the binary when nothing has started to.
pub fn own_binary_blocking() -> Result<Own, String> {
    own().get_blocking()
}

/// This binary's build id ("unknown" if it can't be read), waited for as [`own_binary`] is.
pub async fn own_build() -> String {
    build_or_unknown(&own_binary().await)
}

/// [`own_build`] as [`own_binary_blocking`] waits.
pub fn own_build_blocking() -> String {
    build_or_unknown(&own_binary_blocking())
}

fn build_or_unknown(own: &Result<Own, String>) -> String {
    own.as_ref().map_or_else(|_| "unknown".to_owned(), |o| o.build.clone())
}

/// What the binary open at `f` is.
fn identify(f: &std::fs::File) -> std::io::Result<Own> {
    let (sha256, size) = hash_through(f)?;
    let build = std::env::current_exe().ok().and_then(|p| crate::os::macsign::build_of(&p, &sha256)).unwrap_or_else(|| build_id(&sha256));
    Ok(Own { sha256, size, build })
}

/// The SHA-256 (hex) and size of the file open at `f`, read from its start once, through: each
/// piece let go of the page cache once hashed (`crate::os::read_once_past`), so a binary of hundreds
/// of MB read under a small memory limit leaves the pages the process works from where they were.
fn hash_through(f: &std::fs::File) -> std::io::Result<(String, u64)> {
    let mut h = Sha256::new();
    let mut buf = vec![0u8; crate::rt::FILE_CHUNK];
    let mut at = 0u64;
    loop {
        let n = crate::os::read_at(f, &mut buf, at)?;
        if n == 0 {
            break;
        }
        h.update(buf.get(..n).unwrap_or_default());
        let len = u64::try_from(n).unwrap_or(u64::MAX);
        crate::os::read_once_past(f, at, len);
        at = at.saturating_add(len);
    }
    Ok((hex::encode(h.finalize()), at))
}

pub(crate) fn hash_file(p: &Path) -> anyhow::Result<(String, u64)> {
    let f = crate::os::open_read_once(p).with_context(|| format!("open {}", p.display()))?;
    Ok(hash_through(&f)?)
}

/// The release build for an OS and architecture (Linux gets the static one). An Intel Mac has
/// none: kiln runs on Apple silicon only.
fn release_target(os: &str, arch: &str) -> Option<&'static str> {
    Some(match (os, arch) {
        ("linux", "x86_64") => "x86_64-unknown-linux-musl",
        ("linux", "aarch64") => "aarch64-unknown-linux-musl",
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("windows", "x86_64") => "x86_64-pc-windows-msvc",
        ("windows", "aarch64") => "aarch64-pc-windows-msvc",
        _ => return None,
    })
}

/// The build a machine of this OS and architecture is given: this server's own binary when it
/// is of the same platform, else the release build for it.
pub fn target_for(os: &str, arch: &str) -> Option<String> {
    if os == std::env::consts::OS && arch == std::env::consts::ARCH {
        return Some(crate::api::TARGET.to_owned());
    }
    release_target(os, arch).map(str::to_owned)
}

/// The release asset that could replace this server's binary.
fn own_release_target() -> Option<&'static str> {
    let t = crate::api::TARGET;
    crate::api::RELEASE_TARGETS.iter().copied().find(|r| *r == t).or_else(|| release_target(std::env::consts::OS, std::env::consts::ARCH))
}

fn release_asset_url(version: &str, target: &str) -> String {
    let exe = if target.contains("-windows-") { ".exe" } else { "" };
    format!("{}/v{version}/kiln-{version}-{target}{exe}", crate::api::RELEASES)
}

/// Platforms a binary may be kept for.
pub fn known_target(target: &str) -> bool {
    target == crate::api::TARGET || crate::api::RELEASE_TARGETS.contains(&target)
}

// ------------------------------------------------------------------ binaries kept here

/// Minimum number of recent immutable builds retained per target (in addition to any build
/// referenced by an active rollout job) so concurrent runner downloads never 404 or truncate.
const RETAIN_RECENT_BUILDS: usize = 3;

/// Legacy mutable binary key (retained for pre-migration `take_in` files and `blobs::known_prefixes`).
pub fn binary_key(target: &str) -> String {
    format!("binaries/kiln-{target}")
}

/// Immutable content-addressed key for a platform binary: `binaries/<target>/<sha256>`.
pub fn content_binary_key(target: &str, sha256: &str) -> String {
    format!("binaries/{target}/{sha256}")
}

fn meta_key(target: &str) -> String {
    format!("binaries/kiln-{target}.json")
}

fn index_key(target: &str) -> String {
    format!("binaries/index-{target}.json")
}

#[derive(Debug, Clone, Default, Serialize, serde::Deserialize)]
struct BinaryIndex {
    versions: Vec<Binary>,
}

/// Where binaries were kept before they were in kiln's store of bytes.
fn old_dir(cfg: &crate::config::Config) -> PathBuf {
    cfg.server.data_dir.join("binaries")
}

/// The newest binary kept here for `target`, if any.
pub fn stored(hub: &Hub, target: &str) -> Option<Binary> {
    known_target(target).then(|| hub.updates.kept.lock().get(target).cloned()).flatten()
}

/// Look up a specific retained build (by 12-char `build` id or full 64-char `sha256`) for `target`.
pub fn stored_build(hub: &Hub, target: &str, build_or_sha: &str) -> Option<Binary> {
    if !known_target(target) {
        return None;
    }
    let matches = |b: &Binary| b.build.eq_ignore_ascii_case(build_or_sha) || b.sha256.eq_ignore_ascii_case(build_or_sha);
    if let Some(found) = hub.updates.retained.lock().get(target).and_then(|list| list.iter().find(|b| matches(b)).cloned()) {
        return Some(found);
    }
    hub.updates.kept.lock().get(target).filter(|b| matches(b)).cloned()
}

/// Reads what the store keeps of each platform's binary into [`Updates`]: a binary whose bytes
/// aren't whole there is left out. Whether every one could be read (one the store couldn't answer
/// for is read again later: [`load_until_read`]).
pub async fn load(hub: &Hub) -> bool {
    load_into_all(hub.blobs.blobs.as_ref(), &hub.updates.kept, &hub.updates.retained).await
}

/// [`load`] from `blobs` into `kept`.
#[cfg_attr(not(test), allow(dead_code))]
async fn load_into(blobs: &dyn kiln_seams::blobs::Blobs, kept: &Mutex<HashMap<String, Binary>>) -> bool {
    let retained = Mutex::new(HashMap::new());
    load_into_all(blobs, kept, &retained).await
}

async fn head_binary_key(blobs: &dyn kiln_seams::blobs::Blobs, target: &str, meta: &Binary) -> Result<Option<String>, kiln_seams::blobs::Refusal> {
    use kiln_seams::blobs::Refusal;
    let immutable = content_binary_key(target, &meta.sha256);
    match blobs.head(&immutable).await {
        Ok(m) if m.size == meta.size && m.etag == meta.sha256 => return Ok(Some(immutable)),
        Err(e @ Refusal::Unavailable(_)) => return Err(e),
        Ok(_) | Err(_) => {}
    }
    let legacy = binary_key(target);
    match blobs.head(&legacy).await {
        Ok(m) if m.size == meta.size && m.etag == meta.sha256 => Ok(Some(legacy)),
        Err(e @ Refusal::Unavailable(_)) => Err(e),
        Ok(_) | Err(_) => Ok(None),
    }
}

/// [`load`] from `blobs` into `kept` (newest per target) and `retained` (all immutable builds per target).
async fn load_into_all(blobs: &dyn kiln_seams::blobs::Blobs, kept: &Mutex<HashMap<String, Binary>>, retained: &Mutex<HashMap<String, Vec<Binary>>>) -> bool {
    use kiln_seams::blobs::Refusal;
    // Each platform the store answered for: its retained builds (newest first), or empty;
    // one the store couldn't answer for is left untouched.
    let mut answered: Vec<(&str, Vec<Binary>)> = Vec::new();
    let mut targets: Vec<&str> = crate::api::RELEASE_TARGETS.to_vec();
    if !targets.contains(&crate::api::TARGET) {
        targets.push(crate::api::TARGET);
    }
    let all = targets.len();
    for t in targets {
        let mut candidates: Vec<Binary> = Vec::new();
        let mut unavailable = false;
        match crate::blobs::io::get_all(blobs, &index_key(t), 1 << 20).await {
            Ok((_, bytes)) => {
                if let Ok(idx) = serde_json::from_slice::<BinaryIndex>(&bytes) {
                    candidates.extend(idx.versions);
                }
            }
            Err(Refusal::NotFound(_)) => {}
            Err(e @ Refusal::Unavailable(_)) => {
                tracing::warn!(target: "kiln.blobs", event = "get", key = %index_key(t), error = %e, "a binary index couldn't be read: read again later");
                unavailable = true;
            }
            Err(e) => {
                tracing::warn!(target: "kiln.blobs", event = "get", key = %index_key(t), error = %e, "a binary index couldn't be read");
            }
        }
        if unavailable {
            continue;
        }
        match crate::blobs::io::get_all(blobs, &meta_key(t), 1 << 20).await {
            Ok((_, bytes)) => {
                if let Ok(meta) = serde_json::from_slice::<Binary>(&bytes)
                    && !candidates.iter().any(|b| b.sha256 == meta.sha256)
                {
                    candidates.insert(0, meta);
                }
            }
            Err(Refusal::NotFound(_)) => {}
            Err(e @ Refusal::Unavailable(_)) => {
                tracing::warn!(target: "kiln.blobs", event = "get", key = %meta_key(t), error = %e, "a kept binary couldn't be read: read again later");
                continue;
            }
            Err(e) => {
                tracing::warn!(target: "kiln.blobs", event = "get", key = %meta_key(t), error = %e, "a kept binary couldn't be read");
            }
        }
        let mut valid = Vec::new();
        for mut meta in candidates {
            if meta.build.is_empty() && !meta.sha256.is_empty() {
                meta.build = build_id(&meta.sha256);
            }
            match head_binary_key(blobs, t, &meta).await {
                Ok(Some(_)) => valid.push(meta),
                Ok(None) => tracing::warn!(target: "kiln.blobs", event = "get", target_platform = t, sha256 = %meta.sha256, "a kept binary isn't whole: left out"),
                Err(e) => {
                    tracing::warn!(target: "kiln.blobs", event = "get", target_platform = t, error = %e, "a kept binary couldn't be read: read again later");
                    unavailable = true;
                    break;
                }
            }
        }
        if !unavailable {
            answered.push((t, valid));
        }
    }
    let read = answered.len() == all;
    let mut kept_g = kept.lock();
    let mut ret_g = retained.lock();
    for (t, list) in answered {
        match list.first().cloned() {
            Some(latest) => {
                kept_g.insert(t.to_owned(), latest);
                ret_g.insert(t.to_owned(), list);
            }
            None => {
                kept_g.remove(t);
                ret_g.remove(t);
            }
        }
    }
    read
}

/// [`load`] (at once, when `now`; else a minute on), and again a while apart (a minute, doubling to
/// a quarter of an hour), until the store answers for every binary: one unavailable when the server
/// started isn't left out for good.
#[allow(clippy::disallowed_methods)] // (b) retry backoff, doubling from a picked start
pub async fn load_until_read(hub: Arc<Hub>, now: bool) {
    let mut wait = Duration::from_secs(60);
    if !now {
        crate::rt::sleep(wait).await;
    }
    while !load(&hub).await {
        crate::rt::sleep(wait).await;
        wait = wait.saturating_mul(2).min(Duration::from_secs(900));
    }
    tracing::info!(target: "kiln.blobs", event = "get", "the kept binaries are all read");
}

/// Takes the binaries kept as files (`<data>/binaries`) into the local store, where they lie: each
/// one the store doesn't hold for its platform, or holds an older one of (an older kiln run on this
/// store again, a rollback, kept a newer one). Each start; a file taken stays where it lies.
pub async fn take_in(hub: &Hub, local: &crate::blobs::local::LocalBlobs) -> anyhow::Result<()> {
    take_in_from(&hub.cfg, local).await
}

/// [`take_in`] for the server `cfg` names (`kiln blobs copy`).
pub async fn take_in_from(cfg: &crate::config::Config, local: &crate::blobs::local::LocalBlobs) -> anyhow::Result<()> {
    use kiln_seams::blobs::{Blobs as _, Refusal};
    let dir = old_dir(cfg);
    if !dir.is_dir() {
        return Ok(());
    }
    let d = dir.clone();
    // Each platform's binary kept as a file whole, its modification time, and what kiln knew of it.
    let found = crate::rt::blocking(move || -> Vec<(&'static str, PathBuf, PathBuf, i64, Binary)> {
        let mut out = Vec::new();
        for t in crate::api::RELEASE_TARGETS.iter().copied().chain([crate::api::TARGET]) {
            let (bin, meta) = (d.join(format!("kiln-{t}")), d.join(format!("kiln-{t}.json")));
            let Some(m) = std::fs::read(&meta).ok().and_then(|b| serde_json::from_slice::<Binary>(&b).ok()) else { continue };
            let Ok(md) = std::fs::metadata(&bin) else { continue };
            let at = crate::blobs::local::modified_ms(&md);
            if md.len() == m.size && !out.iter().any(|(k, ..): &(&str, PathBuf, PathBuf, i64, Binary)| *k == t) {
                out.push((t, bin, meta, at, m));
            }
        }
        out
    })
    .await?;
    let mut files = Vec::new();
    for (t, bin, meta, at, m) in found {
        match local.head(&binary_key(t)).await {
            // The file taken before, or the same binary kept another way; or a newer one kept.
            Ok(kept) if kept.etag == m.sha256 || kept.modified_ms >= at => continue,
            // An older kiln kept a newer one: it's the platform's.
            Ok(_) => {
                for k in [binary_key(t), meta_key(t), index_key(t)] {
                    match local.delete(&k).await {
                        Ok(()) | Err(Refusal::NotFound(_)) => {}
                        Err(e) => anyhow::bail!("{k}: {e}"),
                    }
                }
            }
            Err(Refusal::NotFound(_)) => {
                // Content-addressed builds remove `binary_key(t)` while keeping `meta_key(t)` and
                // `index_key(t)`: respect a newer content-addressed build, and clear stale
                // metadata/index keys when adopting a newer rollback file from an older kiln.
                match local.head(&meta_key(t)).await {
                    Ok(kept_meta) if kept_meta.modified_ms >= at => continue,
                    Ok(_) => {
                        for k in [meta_key(t), index_key(t)] {
                            match local.delete(&k).await {
                                Ok(()) | Err(Refusal::NotFound(_)) => {}
                                Err(e) => anyhow::bail!("{k}: {e}"),
                            }
                        }
                    }
                    Err(Refusal::NotFound(_)) => {}
                    Err(e) => anyhow::bail!("{}: {e}", meta_key(t)),
                }
            }
            Err(e) => anyhow::bail!("{}: {e}", binary_key(t)),
        }
        files.push((binary_key(t), bin, Some(m.sha256.clone())));
        files.push((meta_key(t), meta, None));
    }
    let taken = local.adopt(files).await?.taken;
    if taken > 0 {
        tracing::info!(target: "kiln.blobs", event = "adopt", taken, "runner binaries kept as files taken in where they lie");
    }
    Ok(())
}

/// The binary kept for `target` as a stream, resolving the immutable content-addressed key (with
/// legacy `binary_key` fallback matching [`stream_range_checked`]).
pub async fn stream(hub: &Hub, target: &str) -> Option<(Binary, crate::memory::queue::Receiver<bytes::Bytes>)> {
    let b = stored(hub, target)?;
    let key = match head_binary_key(hub.blobs.blobs.as_ref(), target, &b).await {
        Ok(Some(k)) => k,
        _ => return None,
    };
    let rx = crate::blobs::io::read_stream(Arc::clone(&hub.blobs.blobs), key, Some(b.sha256.clone()), 0, b.size.saturating_sub(1));
    Some((b, rx))
}

/// Resolve the immutable content-addressed blob key (falling back to the pre-migration legacy key
/// only for files adopted before content addressing) and stream `range` (`first..=last`) with
/// explicit I/O error propagation (zero silent truncation).
pub async fn stream_range_checked(
    hub: &Hub,
    target: &str,
    build_or_sha: Option<&str>,
    range: Option<(u64, u64)>,
) -> Option<(Binary, crate::memory::queue::Receiver<crate::blobs::io::StreamChunk>)> {
    let b = match build_or_sha {
        Some(id) => stored_build(hub, target, id)?,
        None => stored(hub, target)?,
    };
    let key = match head_binary_key(hub.blobs.blobs.as_ref(), target, &b).await {
        Ok(Some(k)) => k,
        _ => return None,
    };
    let (first, last) = match range {
        Some((s, e)) => (s, e),
        None => (0, b.size.saturating_sub(1)),
    };
    let rx = crate::blobs::io::read_stream_checked(Arc::clone(&hub.blobs.blobs), key, Some(b.sha256.clone()), first, last);
    Some((b, rx))
}

/// Stream a byte range `[first, last]` from an already-opened file handle on the `SHARE_FS`
/// blocking pool, propagating every I/O error explicitly (never silently truncating).
pub fn file_range_stream_checked(file: Arc<std::fs::File>, first: u64, last: u64) -> crate::memory::queue::Receiver<crate::blobs::io::StreamChunk> {
    let (tx, rx) = crate::memory::queue::pipe::<crate::blobs::io::StreamChunk>(&crate::memory::owners::CHANNELS);
    crate::rt::spawn(async move {
        let mut offset = first;
        while offset <= last {
            let remaining = last.saturating_sub(offset).saturating_add(1);
            let want = usize::try_from(remaining.min(u64::try_from(crate::rt::FILE_CHUNK).unwrap_or(u64::MAX))).unwrap_or(crate::rt::FILE_CHUNK);
            let f = Arc::clone(&file);
            let read = crate::rt::blocking_in(crate::rt::SHARE_FS, move || {
                let mut buf = vec![0u8; want];
                let n = crate::os::read_at(&f, &mut buf, offset)?;
                buf.truncate(n);
                crate::os::read_once_past(&f, offset, u64::try_from(n).unwrap_or(0));
                Ok::<_, std::io::Error>(buf)
            })
            .await;
            match read {
                Ok(Ok(buf)) if buf.is_empty() => {
                    let _ = tx.send(crate::blobs::io::StreamChunk(Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, format!("file ended short at byte {offset} of {last}"))))).await;
                    return;
                }
                Ok(Ok(buf)) => {
                    offset = offset.saturating_add(u64::try_from(buf.len()).unwrap_or(u64::MAX));
                    crate::rt::consume_budget().await;
                    if tx.send(crate::blobs::io::StreamChunk(Ok(bytes::Bytes::from(buf)))).await.is_err() {
                        return;
                    }
                }
                Ok(Err(e)) => {
                    let _ = tx.send(crate::blobs::io::StreamChunk(Err(e))).await;
                    return;
                }
                Err(e) => {
                    let _ = tx.send(crate::blobs::io::StreamChunk(Err(std::io::Error::other(format!("file range worker failed: {e:#}"))))).await;
                    return;
                }
            }
        }
    });
    rx
}

/// It looks like an executable kiln could hand out (ELF, Mach-O 64 thin/universal LE/BE, or PE).
fn executable(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x7fELF")
        || bytes.starts_with(b"MZ")
        || bytes.starts_with(&[0xcf, 0xfa, 0xed, 0xfe]) // MH_MAGIC_64 (LE)
        || bytes.starts_with(&[0xfe, 0xed, 0xfa, 0xcf]) // MH_CIGAM_64 (BE)
        || bytes.starts_with(&[0xca, 0xfe, 0xba, 0xbe]) // FAT_MAGIC (BE)
        || bytes.starts_with(&[0xbe, 0xba, 0xfe, 0xca]) // FAT_CIGAM (LE)
        || bytes.starts_with(&[0xca, 0xfe, 0xba, 0xbf]) // FAT_MAGIC_64 (BE)
        || bytes.starts_with(&[0xbf, 0xba, 0xfe, 0xca]) // FAT_CIGAM_64 (LE)
}

/// Bytes read from a binary header for full static format + architecture verification:
/// ELF64 header (64B), Mach-O 64/fat header (up to 512B for fat arch slices), PE DOS+COFF header (up to 4096B).
const HEADER_INSPECT: usize = 4096;

/// A binary on its way in (an upload, a machine's build, a release fetched from GitHub, a file of
/// a release run's artifacts): written to a file as its bytes come, and hashed as they pass. None
/// is held whole in memory on its way in, so none is too large for kiln: what bounds one is the
/// disk it's written to, then the store it's kept in.
pub struct Arriving {
    file: std::fs::File,
    hash: Sha256,
    so_far: Arrived,
}

/// A binary that arrived whole ([`Arriving::done`]): its file (removed when this goes), its
/// SHA-256 and size, and its header bytes for static executable validation.
pub struct Arrived {
    pub path: PathBuf,
    pub sha256: String,
    pub size: u64,
    head: Vec<u8>,
}

impl Arriving {
    /// One whose file is in `dir` (the server's `<data>/updates`).
    pub fn new(dir: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        let path = dir.join(format!(".arriving-{}", crate::util::new_id()));
        let file = std::fs::File::create(&path).with_context(|| format!("create {}", path.display()))?;
        Ok(Self { file, hash: Sha256::new(), so_far: Arrived { path, sha256: String::new(), size: 0, head: Vec::new() } })
    }

    /// Create off async shards on `SHARE_FS`.
    pub async fn new_async(dir: PathBuf) -> anyhow::Result<Self> {
        crate::rt::blocking_in(crate::rt::SHARE_FS, move || Self::new(&dir)).await?
    }

    /// Its next bytes.
    pub fn write(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        use std::io::Write as _;
        let room = HEADER_INSPECT.saturating_sub(self.so_far.head.len()).min(bytes.len());
        self.so_far.head.extend_from_slice(bytes.get(..room).unwrap_or_default());
        self.hash.update(bytes);
        self.so_far.size = self.so_far.size.saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
        self.file.write_all(bytes).with_context(|| format!("write {}", self.so_far.path.display()))
    }

    /// Write and incrementally hash `bytes` off async shards on `SHARE_FS`.
    pub async fn write_async(mut self, bytes: bytes::Bytes) -> anyhow::Result<Self> {
        crate::rt::blocking_in(crate::rt::SHARE_FS, move || {
            self.write(&bytes)?;
            Ok(self)
        })
        .await?
    }

    /// All of it: on disk, and its SHA-256 taken.
    pub fn done(mut self) -> anyhow::Result<Arrived> {
        self.file.sync_all().with_context(|| format!("write {}", self.so_far.path.display()))?;
        let hash = std::mem::replace(&mut self.hash, Sha256::new());
        let mut done = std::mem::replace(&mut self.so_far, Arrived { path: PathBuf::new(), sha256: String::new(), size: 0, head: Vec::new() });
        done.sha256 = hex::encode(hash.finalize());
        Ok(done)
    }

    /// `sync_all` and finalize SHA-256 off async shards on `SHARE_FS`.
    pub async fn done_async(self) -> anyhow::Result<Arrived> {
        crate::rt::blocking_in(crate::rt::SHARE_FS, move || self.done()).await?
    }
}

impl Drop for Arrived {
    fn drop(&mut self) {
        if !self.path.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Where binaries arrive on their way to being kept: the server's `<data>/updates`.
pub fn arriving_dir(hub: &Hub) -> PathBuf {
    hub.cfg.data("updates")
}

/// Keep the binary that `arrived` for `target` (an upload, or a release download).
pub async fn store(hub: &Hub, target: &str, arrived: &Arrived, origin: &str) -> anyhow::Result<Binary> {
    keep(hub, target, arrived, origin, None, None).await
}

/// Keep the binary `machine` built of `commit` for its own platform (`crate::fleet`): what the
/// other machines of the platform download.
pub async fn keep_built(hub: &Hub, target: &str, arrived: &Arrived, machine: &str, commit: &str) -> anyhow::Result<Binary> {
    keep(hub, target, arrived, "machine", None, Some((machine.to_owned(), commit.to_ascii_lowercase()))).await
}

/// Whether a run's binaries become what runners upgrade to: kiln's own release pipeline, built
/// from a release tag or from the release branch, and from the commit this server runs (`own`;
/// any, when it was built without knowing one), so no platform runs ahead of or behind it. A
/// manual run on any other branch (trying out a change) builds, but nothing upgrades to it.
pub fn adopts(u: &crate::config::Updates, run: &crate::store::Run, own: &str) -> bool {
    run.repo_name == u.release_repo
        && run.pipeline == u.release_pipeline
        && (run.event == "tag" || run.branch == u.release_branch)
        && (own.is_empty() || run.sha.eq_ignore_ascii_case(own))
}

/// What the release pipeline's job left in its artifacts (`dist/kiln-<target>[.exe]`): kept as the
/// binaries each other platform's runners upgrade to. This server's own platform keeps its own
/// build from a run of the server's commit; a run of a newer one (`crate::fleet`) brings that
/// platform's too.
pub async fn adopt_into(hub: &Hub, artifacts: &Path, run: &crate::store::Run) -> anyhow::Result<Vec<Binary>> {
    let (a, r, dir) = (artifacts.to_path_buf(), run.clone(), arriving_dir(hub));
    let found = crate::rt::blocking(move || binaries_in(&a, &r, &dir)).await??;
    let mut kept = Vec::new();
    for (target, arrived) in found {
        kept.push(keep(hub, &target, &arrived, "built", Some((run.number, run.sha.clone())), None).await?);
    }
    Ok(kept)
}

/// The binaries in a release run's artifacts, by target, as [`adopt_into`] takes them: v1's
/// tarball, or the zip a leg of the CI engine uploaded ([`leg_artifacts`]); each written out under
/// `dir` on its way.
fn binaries_in(artifacts: &Path, run: &crate::store::Run, dir: &Path) -> anyhow::Result<Vec<(String, Arrived)>> {
    use std::io::Read as _;
    let open = || std::fs::File::open(artifacts).with_context(|| format!("open {}", artifacts.display()));
    let mut magic = [0u8; 4];
    let zipped = open()?.read_exact(&mut magic).is_ok() && &magic == b"PK\x03\x04";
    let mut kept = Vec::new();
    if zipped {
        let mut zip = zip::ZipArchive::new(std::io::BufReader::new(open()?))?;
        for i in 0..zip.len() {
            let entry = zip.by_index(i)?;
            let (name, size) = (entry.name()?.into_owned(), entry.size());
            if !entry.is_dir() && !take_binary(&name, size, entry, run, dir, &mut kept)? {
                break;
            }
        }
    } else {
        let mut archive = tar::Archive::new(open()?);
        for entry in archive.entries()? {
            let entry = entry?;
            let (path, size) = (entry.path()?.to_string_lossy().into_owned(), entry.size());
            if !take_binary(&path, size, entry, run, dir, &mut kept)? {
                break;
            }
        }
    }
    Ok(kept)
}

/// One file of a release run's artifacts, `size` bytes at `path`: kept in `kept` when it's a
/// platform's binary, whole, and that platform's program, written out under `dir` as it's read.
/// False when it was cut short, as is everything after it.
fn take_binary(path: &str, size: u64, mut from: impl std::io::Read, run: &crate::store::Run, dir: &Path, kept: &mut Vec<(String, Arrived)>) -> anyhow::Result<bool> {
    let name = path.rsplit('/').next().unwrap_or(path);
    let Some(target) = name.strip_prefix("kiln-").map(|t| t.strip_suffix(".exe").unwrap_or(t)) else { return Ok(true) };
    if !known_target(target) || (target == crate::api::TARGET && run.sha.eq_ignore_ascii_case(crate::api::COMMIT)) {
        return Ok(true);
    }
    let mut arriving = Arriving::new(dir)?;
    let mut buf = vec![0u8; crate::blobs::io::PIECE as usize];
    loop {
        let n = from.read(&mut buf)?;
        if n == 0 {
            break;
        }
        arriving.write(buf.get(..n).unwrap_or_default())?;
    }
    let arrived = arriving.done()?;
    // An archive cut short (its upload broke off) reads as a shorter file, with no error: never
    // one runners would upgrade to. Nor what isn't its platform's program.
    if arrived.size != size {
        tracing::warn!(target, run = run.number, got = arrived.size, size, "a release binary cut short in its run's artifacts: not kept");
        return Ok(false);
    }
    if verify_executable_file(target, &arrived.path).is_err() {
        tracing::warn!(target, run = run.number, "a release binary that isn't its platform's program: not kept");
        return Ok(true);
    }
    kept.push((target.to_owned(), arrived));
    Ok(true)
}

/// What leg `leg` of a CI engine's run uploaded of its job's `artifacts:` (the artifact
/// `artifacts-<key>`, docs/ci.md W08-R08), copied out of CI's store to a zip of its own under
/// `<data>/artifacts` for [`adopt_into`] (the caller removes it); None when it uploaded none.
pub async fn leg_artifacts(hub: &Hub, leg: &str) -> anyhow::Result<Option<PathBuf>> {
    use rusqlite::OptionalExtension as _;
    let Some(job) = hub.store.job(leg.to_owned()).await? else { return Ok(None) };
    let (l, name) = (leg.to_owned(), kiln_ci::store::v1_artifacts_name(&job.key));
    let object: Option<String> = hub
        .store
        .call(move |c| Ok(c.query_row("SELECT object FROM ci_artifacts WHERE leg_id = ?1 AND name = ?2 AND finalized = 1 AND object IS NOT NULL", rusqlite::params![l, name], |r| r.get(0)).optional()?))
        .await?;
    let Some(object) = object else { return Ok(None) };
    let obj = crate::ci::services::cas::object(hub, &object).await?.ok_or_else(|| anyhow::anyhow!("leg {leg}'s artifacts are gone from CI's store"))?;
    let safe: String = leg.chars().filter(char::is_ascii_alphanumeric).collect();
    let path = hub.cfg.data("artifacts").join(format!("{safe}.zip"));
    let (tx, written) = crate::rt::file_sink(&path, obj.size)?;
    let rx = crate::ci::services::cas::read(hub, &obj, 0, obj.size);
    while let Ok(b) = rx.recv().await {
        if tx.send(b).await.is_err() {
            break;
        }
    }
    drop(tx);
    match written.await {
        // A piece that couldn't be read ends the stream early.
        Ok(n) if n == obj.size => Ok(Some(path)),
        r => {
            let _ = std::fs::remove_file(&path);
            Err(r.err().unwrap_or_else(|| anyhow::anyhow!("leg {leg}'s artifacts read short of their {} bytes", obj.size)))
        }
    }
}

/// Whether the CI engine's run `run` is of a pushed tag (its event `push`, as GitHub's).
pub async fn pushed_tag(hub: &Hub, run: &str) -> bool {
    use rusqlite::OptionalExtension as _;
    let r = run.to_owned();
    let trigger: Option<String> = hub.store.call(move |c| Ok(c.query_row("SELECT trigger FROM runs WHERE id = ?1", [r], |x| x.get::<_, Option<String>>(0)).optional()?.flatten())).await.unwrap_or_default();
    trigger.and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok()).and_then(|t| t.get("ref").and_then(serde_json::Value::as_str).map(|r| r.starts_with("refs/tags/"))).unwrap_or(false)
}

fn verify_pe_signature(target: &str, pe: &[u8]) -> Result<(), String> {
    if pe.len() < 6 || pe.get(..4) != Some(b"PE\0\0".as_slice()) {
        return Err(format!("missing PE\\0\\0 signature for {target}"));
    }
    let machine = u16::from_le_bytes([pe.get(4).copied().unwrap_or(0), pe.get(5).copied().unwrap_or(0)]);
    let want = if target.starts_with("x86_64-") { Some(0x8664u16) } else if target.starts_with("aarch64-") { Some(0xaa64u16) } else { None };
    if let Some(want) = want
        && machine != want
    {
        return Err(format!("PE machine 0x{machine:04x} does not match {target} (expected 0x{want:04x})"));
    }
    Ok(())
}

/// Static ELF64 / Mach-O 64 (thin + universal 32/64-bit) / PE header + architecture verification.
/// Replaces flaky `--version` subprocess probes that trip macOS AMFI/Gatekeeper or Windows Defender.
/// Rejects truncated headers, invalid endianness/slice counts, and out-of-bounds PE offsets.
pub(crate) fn verify_executable_for_target(target: &str, bytes: &[u8]) -> Result<(), String> {
    if target.contains("linux") {
        // ELF spec: e_ident[0..4] = 0x7f ELF, e_ident[4] = ELFCLASS64 (2), e_ident[5] = 1 (LE) or 2 (BE),
        // e_machine @ offset 18..20: EM_X86_64 = 62, EM_AARCH64 = 183.
        if bytes.get(..4) != Some(b"\x7fELF".as_slice()) {
            return Err(format!("not an ELF executable for {target}"));
        }
        if bytes.len() < 20 {
            return Err(format!("truncated ELF header ({} bytes) for {target}", bytes.len()));
        }
        let class = bytes.get(4).copied().unwrap_or(0);
        let data = bytes.get(5).copied().unwrap_or(0);
        if class != 2 {
            return Err(format!("ELF class {class} is not 64-bit for {target}"));
        }
        let m0 = bytes.get(18).copied().unwrap_or(0);
        let m1 = bytes.get(19).copied().unwrap_or(0);
        let machine = match data {
            1 => u16::from_le_bytes([m0, m1]),
            2 => u16::from_be_bytes([m0, m1]),
            _ => return Err(format!("invalid ELF data encoding {data} for {target}")),
        };
        let want = if target.starts_with("x86_64-") { Some(62u16) } else if target.starts_with("aarch64-") { Some(183u16) } else { None };
        if let Some(want) = want
            && machine != want
        {
            return Err(format!("ELF machine {machine} does not match {target} (expected {want})"));
        }
        return Ok(());
    }
    if target.contains("apple-darwin") {
        // Mach-O spec: MH_MAGIC_64 / MH_CIGAM_64, FAT_MAGIC / FAT_CIGAM (20-byte arch entries),
        // FAT_MAGIC_64 / FAT_CIGAM_64 (32-byte arch64 entries);
        // CPU_TYPE_ARM64 = 0x0100000c, CPU_TYPE_X86_64 = 0x01000007.
        if bytes.len() < 8 {
            return Err(format!("truncated Mach-O header ({} bytes) for {target}", bytes.len()));
        }
        let head = bytes.get(..4).unwrap_or_default();
        let want_cpu: Option<u32> = if target.starts_with("aarch64-") {
            Some(0x0100_000c)
        } else if target.starts_with("x86_64-") {
            Some(0x0100_0007)
        } else {
            None
        };
        if head == [0xcf, 0xfa, 0xed, 0xfe] || head == [0xfe, 0xed, 0xfa, 0xcf] {
            if let Some(want) = want_cpu {
                let b = [bytes.get(4).copied().unwrap_or(0), bytes.get(5).copied().unwrap_or(0), bytes.get(6).copied().unwrap_or(0), bytes.get(7).copied().unwrap_or(0)];
                let cpu = if head == [0xcf, 0xfa, 0xed, 0xfe] { u32::from_le_bytes(b) } else { u32::from_be_bytes(b) };
                if cpu != want {
                    return Err(format!("Mach-O cputype 0x{cpu:x} does not match {target} (expected 0x{want:x})"));
                }
            }
            return Ok(());
        }
        let fat_spec: Option<(bool, usize)> = match head {
            [0xca, 0xfe, 0xba, 0xbe] => Some((true, 20)),  // FAT_MAGIC (BE, fat_arch)
            [0xbe, 0xba, 0xfe, 0xca] => Some((false, 20)), // FAT_CIGAM (LE, fat_arch)
            [0xca, 0xfe, 0xba, 0xbf] => Some((true, 32)),  // FAT_MAGIC_64 (BE, fat_arch_64)
            [0xbf, 0xba, 0xfe, 0xca] => Some((false, 32)), // FAT_CIGAM_64 (LE, fat_arch_64)
            _ => None,
        };
        if let Some((big_endian, entry_size)) = fat_spec {
            let read_u32 = |off: usize| -> u32 {
                let b = [
                    bytes.get(off).copied().unwrap_or(0),
                    bytes.get(off + 1).copied().unwrap_or(0),
                    bytes.get(off + 2).copied().unwrap_or(0),
                    bytes.get(off + 3).copied().unwrap_or(0),
                ];
                if big_endian { u32::from_be_bytes(b) } else { u32::from_le_bytes(b) }
            };
            let nfat = read_u32(4);
            if nfat == 0 || nfat > 64 {
                return Err(format!("invalid universal Mach-O slice count {nfat} for {target}"));
            }
            let count = usize::try_from(nfat).unwrap_or(usize::MAX);
            let need = 8usize.saturating_add(count.saturating_mul(entry_size));
            if bytes.len() < need {
                return Err(format!("truncated universal Mach-O header ({} bytes, need {need}) for {target}", bytes.len()));
            }
            if let Some(want) = want_cpu {
                let mut matched = false;
                for i in 0..count {
                    if read_u32(8 + i * entry_size) == want {
                        matched = true;
                        break;
                    }
                }
                if !matched {
                    return Err(format!("universal Mach-O contains no slice for {target}"));
                }
            }
            return Ok(());
        }
        return Err(format!("not a Mach-O executable for {target}"));
    }
    if target.contains("windows") {
        // PE/COFF spec: DOS MZ magic + e_lfanew @ 0x3c -> "PE\0\0" + Machine (AMD64 = 0x8664, ARM64 = 0xaa64).
        if bytes.get(..2) != Some(b"MZ".as_slice()) {
            return Err(format!("not a PE executable for {target}"));
        }
        if bytes.len() < 64 {
            return Err(format!("truncated PE DOS header ({} bytes) for {target}", bytes.len()));
        }
        let off = u32::from_le_bytes([
            bytes.get(60).copied().unwrap_or(0),
            bytes.get(61).copied().unwrap_or(0),
            bytes.get(62).copied().unwrap_or(0),
            bytes.get(63).copied().unwrap_or(0),
        ]);
        let off = usize::try_from(off).unwrap_or(usize::MAX);
        if off < 64 {
            return Err(format!("invalid PE header offset {off} (< 64) for {target}"));
        }
        let Some(pe) = bytes.get(off..off.saturating_add(6)) else {
            return Err(format!("PE header offset {off} out of bounds ({} bytes) for {target}", bytes.len()));
        };
        return verify_pe_signature(target, pe);
    }
    Ok(())
}

/// File-backed executable header verification that also handles PE executables whose `e_lfanew`
/// lies beyond the initial `HEADER_INSPECT` window by seeking safely within the file bounds.
pub(crate) fn verify_executable_file(target: &str, path: &Path) -> Result<(), String> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut f = std::fs::File::open(path).map_err(|e| format!("{} can't be read: {e}", path.display()))?;
    let file_len = f.metadata().map_err(|e| format!("{} metadata can't be read: {e}", path.display()))?.len();
    let mut head = vec![0u8; HEADER_INSPECT.min(usize::try_from(file_len).unwrap_or(HEADER_INSPECT))];
    let n = f.read(&mut head).map_err(|e| format!("{} can't be read: {e}", path.display()))?;
    head.truncate(n);
    if target.contains("windows") && head.len() >= 64 && head.get(..2) == Some(b"MZ".as_slice()) {
        let off = u64::from(u32::from_le_bytes([
            head.get(60).copied().unwrap_or(0),
            head.get(61).copied().unwrap_or(0),
            head.get(62).copied().unwrap_or(0),
            head.get(63).copied().unwrap_or(0),
        ]));
        if off < 64 || off.saturating_add(6) > file_len {
            return Err(format!("PE header offset {off} out of bounds ({file_len} bytes) for {target}"));
        }
        if off.saturating_add(6) > u64::try_from(head.len()).unwrap_or(0) {
            f.seek(SeekFrom::Start(off)).map_err(|e| format!("seek PE header in {}: {e}", path.display()))?;
            let mut pe = [0u8; 6];
            f.read_exact(&mut pe).map_err(|e| format!("read PE header in {}: {e}", path.display()))?;
            return verify_pe_signature(target, &pe);
        }
    }
    verify_executable_for_target(target, &head)
}

/// Test helper producing a minimal executable buffer with valid ELF64 / Mach-O 64 / PE headers
/// for `target`, padded to `size` bytes with `fill` (used across unit tests).
#[cfg(test)]
pub(crate) fn fake_executable_for(target: &str, fill: u8, size: usize) -> Vec<u8> {
    let mut b = vec![fill; size.max(128)];
    if target.contains("linux") {
        if let Some(dst) = b.get_mut(..4) {
            dst.copy_from_slice(b"\x7fELF");
        }
        if let Some(c) = b.get_mut(4) {
            *c = 2; // ELFCLASS64
        }
        if let Some(d) = b.get_mut(5) {
            *d = 1; // ELFDATA2LSB
        }
        let mach: u16 = if target.starts_with("aarch64-") { 183 } else { 62 };
        if let Some(dst) = b.get_mut(18..20) {
            dst.copy_from_slice(&mach.to_le_bytes());
        }
    } else if target.contains("apple-darwin") {
        if let Some(dst) = b.get_mut(..4) {
            dst.copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe]); // MH_MAGIC_64
        }
        let cpu: u32 = if target.starts_with("aarch64-") { 0x0100_000c } else { 0x0100_0007 };
        if let Some(dst) = b.get_mut(4..8) {
            dst.copy_from_slice(&cpu.to_le_bytes());
        }
    } else if target.contains("windows") {
        if let Some(dst) = b.get_mut(..2) {
            dst.copy_from_slice(b"MZ");
        }
        let off: u32 = 64;
        if let Some(dst) = b.get_mut(60..64) {
            dst.copy_from_slice(&off.to_le_bytes());
        }
        if let Some(dst) = b.get_mut(64..68) {
            dst.copy_from_slice(b"PE\0\0");
        }
        let mach: u16 = if target.starts_with("aarch64-") { 0xaa64 } else { 0x8664 };
        if let Some(dst) = b.get_mut(68..70) {
            dst.copy_from_slice(&mach.to_le_bytes());
        }
    }
    b
}

/// The least a kiln binary can be: a release is ~600 MB, a lab's build without its UI server or
/// Shards still far more than this (`ci/release/build.sh`'s `KILN_MIN_BINARY` is the same floor).
pub const MIN_BINARY: u64 = 8 << 20;

/// Why the file at `path` isn't a whole kiln for this machine, read from its size and executable
/// header (ELF64 / Mach-O 64 / PE magic + target architecture).
pub(crate) fn not_whole(path: &Path) -> Option<String> {
    let size = match std::fs::metadata(path) {
        Ok(m) => m.len(),
        Err(e) => return Some(format!("{} can't be read: {e}", path.display())),
    };
    if size < MIN_BINARY {
        return Some(format!("{} is {size} bytes, less than any kiln ({MIN_BINARY})", path.display()));
    }
    if let Err(why) = verify_executable_file(crate::api::TARGET, path) {
        return Some(format!("{} isn't a {} program ({why})", path.display(), crate::api::TARGET));
    }
    None
}

/// Verify statically (off async shards on `SHARE_FS`) that `path` is a whole executable matching
/// this machine's target architecture and minimum binary size (replacing the flaky 30s `--version`
/// subprocess that tripped macOS AMFI/Gatekeeper and Windows Defender scans).
pub async fn whole_kiln(path: &Path) -> Result<(), String> {
    let p = path.to_path_buf();
    if let Some(why) = crate::rt::blocking_in(crate::rt::SHARE_FS, move || not_whole(&p)).await.map_err(|e| format!("{e:#}"))? {
        return Err(why);
    }
    Ok(())
}

// ------------------------------------------------------------------ every platform in step

/// How often the other platforms' binaries are checked against the server's commit.
const IN_STEP_EVERY: Duration = Duration::from_secs(5 * 60);
/// A build of the server's commit that failed is tried again after this long.
const IN_STEP_RETRY: Duration = Duration::from_secs(30 * 60);
/// At most this many builds of one commit.
const IN_STEP_TRIES: usize = 3;
/// A build that couldn't start, because the commit isn't in the repository yet (deployed before
/// it was pushed), is started again after this long, for as long as it takes.
const IN_STEP_WAIT: Duration = Duration::from_secs(10 * 60);

/// The other platforms' binaries against the commit this server runs.
#[derive(Debug, Clone, Serialize, Default, PartialEq, Eq)]
pub struct InStep {
    /// The commit this server is built from; None: built without one (`KILN_COMMIT`), so nothing
    /// can be kept in step with it.
    pub commit: Option<String>,
    /// Every other platform's binary kept here is built from that commit.
    pub in_step: bool,
    /// The platforms whose binary isn't (all of them, when none is kept yet).
    pub behind: Vec<String>,
}

/// The other platforms' binaries kept here against `commit`. This server's own platform is one
/// of them when `commit` is a newer one than the server's (`crate::fleet`).
pub fn in_step(hub: &Hub, commit: &str) -> InStep {
    let own = commit.eq_ignore_ascii_case(crate::api::COMMIT);
    let others: Vec<&str> = crate::api::RELEASE_TARGETS.iter().copied().filter(|t| !(own && *t == crate::api::TARGET)).collect();
    let kept: Vec<Binary> = others.iter().filter_map(|t| stored(hub, t)).collect();
    let mut s = in_step_of(&others, &kept, commit);
    if !own && !kept.iter().any(|b| b.target == crate::api::TARGET) && !s.behind.iter().any(|t| t == crate::api::TARGET) {
        s.behind.push(crate::api::TARGET.to_owned());
        s.in_step = false;
    }
    s
}

fn in_step_of(others: &[&str], kept: &[Binary], commit: &str) -> InStep {
    let behind: Vec<String> = if kept.is_empty() {
        others.iter().map(|t| (*t).to_owned()).collect()
    } else {
        kept.iter().filter(|b| !b.sha.as_deref().is_some_and(|s| s.eq_ignore_ascii_case(commit))).map(|b| b.target.clone()).collect()
    };
    InStep { in_step: !commit.is_empty() && behind.is_empty(), commit: (!commit.is_empty()).then(|| commit.to_owned()), behind }
}

/// The last build of the server's commit that couldn't start, here (it leaves no run).
#[derive(Debug, Default)]
struct Starts {
    /// Unix seconds.
    last: Option<i64>,
    /// Release jobs whose binaries were kept here already (`keep_in_step`).
    kept: std::collections::HashSet<String>,
}

impl Starts {
    /// The newest kiln moved to `commit`: kept for it afresh. Another commit's binaries may have
    /// been kept since this one's were (a server just started, its own commit not yet fetched,
    /// takes a runner's older one as the newest for a moment): its runs' are kept again.
    fn moved(&mut self, commit: &str, was: &mut String) {
        if commit != was {
            self.last = None;
            self.kept.clear();
            was.clone_from(&commit.to_owned());
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Next {
    /// One is on its way or done, or builds of it failed enough.
    Nothing,
    /// The last try was too recent.
    Wait,
    Build,
}

/// What to do about the server's commit, from the release runs of it and the last start that
/// failed. Only builds that ran and failed count against it: a commit that isn't pushed yet is
/// waited for.
fn next(runs: &[crate::store::Run], starts: &Starts, now: i64) -> Next {
    if runs.iter().any(|r| !r.status.is_terminal() || r.status.is_success()) || runs.len() >= IN_STEP_TRIES {
        return Next::Nothing;
    }
    let within = |at: Option<i64>, d: Duration| at.is_some_and(|t| now.saturating_sub(t) < i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
    let ran = runs.iter().map(|r| r.finished_at.unwrap_or(r.created_at)).max();
    if within(ran, IN_STEP_RETRY) || within(starts.last, IN_STEP_WAIT) { Next::Wait } else { Next::Build }
}

fn short(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

/// Runs the release pipeline on `commit` of the release branch: on the CI engine when kiln's own
/// workflows run there (the repository's `kiln_workflows`, else `[ci] kiln_workflows`), else on v1. Its binaries are what runners of every
/// other platform upgrade to once it succeeds (`adopts`). A run of it at that commit still under
/// way is the build: nothing more starts.
pub async fn build_commit(hub: &Hub, repo: &crate::store::Repo, commit: &str) -> anyhow::Result<crate::store::Run> {
    let u = &hub.cfg.updates;
    let runs = hub.store.runs(Some(repo.id.clone()), 200, None).await?;
    if let Some(run) = runs.into_iter().find(|r| r.pipeline == u.release_pipeline && r.sha.eq_ignore_ascii_case(commit) && !r.status.is_terminal()) {
        return Ok(run);
    }
    let missing = || anyhow::anyhow!("{} has no pipeline called {} at {}", u.release_repo, u.release_pipeline, short(commit));
    let t = crate::gitops::Trigger { event: "manual", branch: u.release_branch.clone(), sha: commit.to_owned(), before: None, pipeline: Some(u.release_pipeline.clone()), payload: None };
    if crate::ci::repo_config::kiln_workflows(hub, repo).await && hub.ci.enabled() {
        let id = crate::ci::events::start_one(hub, repo, &t).await?.ok_or_else(missing)?;
        return hub.store.run(id).await?.ok_or_else(missing);
    }
    let runs = crate::gitops::trigger(hub, repo, t).await?;
    runs.into_iter().next().ok_or_else(missing)
}

/// Keeps every platform in step with the server (`[updates] in_step`): whenever the binaries kept
/// for the other platforms aren't built from the commit this server runs, it runs the release
/// pipeline on that commit, so every runner can be upgraded to exactly what the server runs. A
/// commit not in the repository yet is tried again later.
#[allow(clippy::disallowed_methods)] // (c) an upgrade's step followed every IN_STEP_EVERY; the runner's word could tell
pub async fn in_step_loop(hub: Arc<Hub>) -> anyhow::Result<()> {
    use futures::FutureExt as _;
    if crate::api::COMMIT.is_empty() || !hub.cfg.updates.in_step {
        hub.shutdown.cancelled().await;
        return Ok(());
    }
    let mut tick = crate::rt::Interval::new(IN_STEP_EVERY);
    let mut starts = Starts::default();
    let mut was = String::new();
    loop {
        futures::select_biased! {
            () = hub.shutdown.cancelled().fuse() => return Ok(()),
            // Pushed: a commit that wasn't in the repository may be now, so no waiting.
            () = hub.updates.in_step_wake.notified().fuse() => starts.last = None,
            () = tick.tick().fuse() => {}
        }
        // The newest kiln (`crate::fleet`): the server's commit, or a newer one a runner runs.
        let commit = hub.updates.fleet.target().map_or_else(|| crate::api::COMMIT.to_owned(), |t| t.commit);
        starts.moved(&commit, &mut was);
        if let Err(e) = keep_in_step(&hub, &commit, &mut starts).await {
            tracing::warn!(commit = short(&commit), error = %format!("{e:#}"), "couldn't build every platform from the newest commit");
        }
    }
}

async fn keep_in_step(hub: &Hub, commit: &str, starts: &mut Starts) -> anyhow::Result<()> {
    if in_step(hub, commit).in_step {
        return Ok(());
    }
    let u = &hub.cfg.updates;
    let repo = hub.store.repos().await?.into_iter().find(|r| r.name == u.release_repo).ok_or_else(|| anyhow::anyhow!("kiln doesn't build {} (no repository of that name)", u.release_repo))?;
    let runs: Vec<crate::store::Run> =
        hub.store.runs(Some(repo.id.clone()), 200, None).await?.into_iter().filter(|r| r.pipeline == u.release_pipeline && r.sha.eq_ignore_ascii_case(commit)).collect();
    // Built when it was pushed, before this server ran it (nothing then took it): kept now.
    for run in &runs {
        for job in hub.store.jobs(run.id.clone(), false).await.unwrap_or_default() {
            if job.status == crate::store::Status::Succeeded && starts.kept.insert(job.id.clone()) {
                hub.adopt_release(&job.id, run).await;
            }
        }
    }
    if in_step(hub, commit).in_step || next(&runs, starts, crate::util::now_unix()) != Next::Build {
        return Ok(());
    }
    match build_commit(hub, &repo, commit).await {
        Ok(run) => {
            tracing::info!(run = run.number, commit = short(commit), "building every platform from the server's commit");
            hub.store.audit("kiln".into(), "upgrade.build".into(), format!("{} {} #{} for the server's commit {}", u.release_repo, u.release_pipeline, run.number, short(commit))).await;
            hub.emit(&crate::wire::events::ServerEvent::Updates);
            Ok(())
        }
        Err(e) => {
            starts.last = Some(crate::util::now_unix());
            Err(e)
        }
    }
}

/// Keep what `arrived` as `target`'s binary under immutable content-addressed key
/// `binaries/<target>/<sha256>`, retaining at least `RETAIN_RECENT_BUILDS` recent builds plus
/// any build referenced by an active rollout job so concurrent downloads never 404 or truncate.
async fn keep(hub: &Hub, target: &str, arrived: &Arrived, origin: &str, built: Option<(i64, String)>, by: Option<(String, String)>) -> anyhow::Result<Binary> {
    anyhow::ensure!(known_target(target), "kiln has no platform called {target}");
    anyhow::ensure!(arrived.size >= MIN_BINARY, "that file is too small to be a kiln binary ({} bytes < {MIN_BINARY})", arrived.size);
    anyhow::ensure!(executable(&arrived.head), "that file is not an executable (ELF, Mach-O or PE)");
    let (target_chk, path_chk) = (target.to_owned(), arrived.path.clone());
    crate::rt::blocking_in(crate::rt::SHARE_FS, move || verify_executable_file(&target_chk, &path_chk)).await?.map_err(anyhow::Error::msg)?;
    let blobs = &hub.blobs.blobs;
    let key = content_binary_key(target, &arrived.sha256);
    crate::blobs::io::put_file(blobs.as_ref(), &key, &arrived.path, Some(&arrived.sha256)).await.map_err(|e| anyhow::anyhow!("keeping the binary for {target}: {e}"))?;
    let (run, sha) = built.map_or((None, None), |(n, s)| (Some(n), Some(s)));
    let mut meta = Binary { target: target.to_owned(), build: build_id(&arrived.sha256), sha256: arrived.sha256.clone(), size: arrived.size, origin: origin.to_owned(), at: crate::util::now_unix(), run, sha, by: None };
    if let Some((machine, commit)) = by {
        meta.sha = Some(commit);
        meta.by = Some(machine);
    }
    let active_builds: std::collections::HashSet<String> = hub
        .updates
        .jobs()
        .into_iter()
        .filter(|j| j.state == JobState::Running)
        .filter_map(|j| j.to_build)
        .collect();
    // Compute `(keep_now, drop_now)` on a snapshot WITHOUT mutating in-memory state yet so a
    // blob store persistence failure never leaves `kept` / `retained` out of sync with storage.
    let (keep_now, drop_now): (Vec<Binary>, Vec<Binary>) = {
        let mut list = hub.updates.retained.lock().get(target).cloned().unwrap_or_default();
        list.retain(|b| b.sha256 != meta.sha256);
        list.insert(0, meta.clone());
        let mut keep_now = Vec::new();
        let mut drop_now = Vec::new();
        for (i, b) in list.into_iter().enumerate() {
            if i < RETAIN_RECENT_BUILDS || active_builds.contains(&b.build) {
                keep_now.push(b);
            } else {
                drop_now.push(b);
            }
        }
        (keep_now, drop_now)
    };
    let idx = BinaryIndex { versions: keep_now.clone() };
    blobs.put(&index_key(target), serde_json::to_vec(&idx)?, kiln_seams::blobs::Put::default()).await.map_err(|e| anyhow::anyhow!("keeping binary index for {target}: {e}"))?;
    blobs.put(&meta_key(target), serde_json::to_vec(&meta)?, kiln_seams::blobs::Put::default()).await.map_err(|e| anyhow::anyhow!("keeping what kiln knows of the binary for {target}: {e}"))?;
    // Commit in-memory maps ONLY after both `blobs.put` succeed, strictly respecting the global
    // lock order (`kept` before `retained`).
    {
        let mut kept_g = hub.updates.kept.lock();
        let mut ret_g = hub.updates.retained.lock();
        kept_g.insert(target.to_owned(), meta.clone());
        ret_g.insert(target.to_owned(), keep_now.clone());
    }
    // Delete legacy `binary_key(target)` ONLY after confirming EVERY build in `keep_now` exists
    // at its immutable `content_binary_key` (migrating any adopted pre-migration build from
    // `legacy` into `content_binary_key` first so retained builds never 404 when `legacy` goes).
    let legacy = binary_key(target);
    let mut all_content_addressed = true;
    for b in &keep_now {
        let ckey = content_binary_key(target, &b.sha256);
        let ok = matches!(blobs.head(&ckey).await, Ok(m) if m.size == b.size && m.etag == b.sha256);
        if ok {
            continue;
        }
        let in_legacy = matches!(blobs.head(&legacy).await, Ok(m) if m.size == b.size && m.etag == b.sha256);
        if in_legacy && let Ok(initial) = Arriving::new_async(arriving_dir(hub)).await {
            let pieces = crate::blobs::io::read_stream_checked(Arc::clone(blobs), legacy.clone(), Some(b.sha256.clone()), 0, b.size.saturating_sub(1));
            let mut migrating = Some(initial);
            while let Ok(chunk) = pieces.recv().await {
                let Some(cur) = migrating.take() else { break };
                match chunk.0 {
                    Ok(bytes) => match cur.write_async(bytes).await {
                        Ok(next) => migrating = Some(next),
                        Err(_) => break,
                    },
                    Err(_) => break,
                }
            }
            if let Some(cur) = migrating
                && let Ok(done) = cur.done_async().await
                && done.size == b.size
                && done.sha256 == b.sha256
                && crate::blobs::io::put_file(blobs.as_ref(), &ckey, &done.path, Some(&b.sha256)).await.is_ok()
            {
                continue;
            }
        }
        all_content_addressed = false;
        break;
    }
    if all_content_addressed
        && let Err(e) = blobs.delete(&legacy).await
        && !matches!(e, kiln_seams::blobs::Refusal::NotFound(_))
    {
        tracing::warn!(target: "kiln.blobs", event = "collect", key = %legacy, error = %e, "legacy binary key could not be deleted");
    }
    for old in drop_now {
        if keep_now.iter().any(|k| k.sha256 == old.sha256) {
            continue;
        }
        let old_key = content_binary_key(target, &old.sha256);
        if let Err(e) = blobs.delete(&old_key).await {
            tracing::warn!(target: "kiln.blobs", event = "collect", key = %old_key, error = %e, "an evicted binary couldn't be deleted");
        }
    }
    // A binary arrived: what waits for one (a runner joining a build) looks again (goal 9).
    hub.updates.fleet.wake();
    Ok(meta)
}

/// Forget the binaries kept for `target`.
pub async fn unstore(hub: &Hub, target: &str) -> bool {
    if !known_target(target) {
        return false;
    }
    let removed_latest = hub.updates.kept.lock().remove(target);
    let removed_list = hub.updates.retained.lock().remove(target).unwrap_or_default();
    let had = removed_latest.is_some() || !removed_list.is_empty();
    let mut keys = vec![index_key(target), meta_key(target), binary_key(target)];
    for b in removed_list.into_iter().chain(removed_latest) {
        let k = content_binary_key(target, &b.sha256);
        if !keys.contains(&k) {
            keys.push(k);
        }
    }
    for k in keys {
        if let Err(e) = hub.blobs.blobs.delete(&k).await {
            tracing::warn!(target: "kiln.blobs", event = "collect", key = %k, error = %e, "a binary let go couldn't be deleted");
        }
    }
    had
}

/// Every binary kiln can hand out right now (including retained recent builds per platform).
pub fn binaries(hub: &Hub) -> Vec<Binary> {
    let mut v = Vec::new();
    // Listed once it's read: an ask starts reading it ([`own_binary_now`]).
    if let Some(Ok(Own { sha256, size, .. })) = own_binary_now() {
        let sha = (!crate::api::COMMIT.is_empty()).then(|| crate::api::COMMIT.to_owned());
        v.push(Binary { target: crate::api::TARGET.to_owned(), build: build_id(&sha256), sha256, size, origin: "server".to_owned(), at: 0, run: None, sha, by: None });
    }
    let mut targets: Vec<&str> = crate::api::RELEASE_TARGETS.to_vec();
    if !targets.contains(&crate::api::TARGET) {
        targets.push(crate::api::TARGET);
    }
    // Lock strictly in global lock order (`kept` before `retained`) to prevent AB-BA deadlocks
    // with `load_into_all` and `keep`.
    let kept_g = hub.updates.kept.lock();
    let ret_g = hub.updates.retained.lock();
    for t in targets {
        if let Some(list) = ret_g.get(t) {
            for b in list {
                if !v.iter().any(|x| x.target == b.target && x.sha256 == b.sha256) {
                    v.push(b.clone());
                }
            }
        }
        if known_target(t)
            && let Some(b) = kept_g.get(t)
            && !v.iter().any(|x| x.target == b.target && x.sha256 == b.sha256)
        {
            v.push(b.clone());
        }
    }
    v
}

/// GET with redirects followed (GitHub release assets redirect to their storage).
pub(crate) async fn get_following(client: &crate::http::client::Client, url: &str, timeout: Duration) -> anyhow::Result<crate::http::client::Response> {
    get_following_from(client, url, Some(timeout), 0).await
}

/// `url`, its redirects followed as [`get_following`] follows them, asked from byte `from` where that's past its
/// start (RFC 9110 §14.2, `Range: bytes=<from>-`), within `timeout` where one is given, else following its
/// connection ([`crate::http::client::RequestBuilder::followed`]).
/// Whether an HTTP ETag is a weak validator (`W/` or `w/`). RFC 9110 §13.1.5 forbids sending
/// weak entity-tags in `If-Range`.
fn is_weak_etag(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.starts_with("W/") || trimmed.starts_with("w/")
}

/// Normalize an HTTP ETag by stripping optional weak validator prefix (`W/` / `w/`) and outer quotes.
fn normalize_etag(raw: &str) -> &str {
    let trimmed = raw.trim();
    let strong = trimmed.strip_prefix("W/").or_else(|| trimmed.strip_prefix("w/")).unwrap_or(trimmed);
    strong.trim().trim_matches('"')
}

/// Parse the total byte length from an HTTP `Content-Range: bytes <first>-<last>/<total>` header.
fn parse_content_range_total(header: &str) -> Option<u64> {
    header.rsplit_once('/').and_then(|(_, total)| total.trim().parse::<u64>().ok())
}

/// Verify an HTTP 206 Partial Content response carries a `Content-Range` matching `offset`.
fn content_range_matches_offset(resp: &crate::http::client::Response, offset: u64) -> bool {
    let expected_prefix = format!("bytes {offset}-");
    resp.header("content-range").is_some_and(|cr| cr.trim().starts_with(&expected_prefix))
}

pub(crate) async fn get_following_from(client: &crate::http::client::Client, url: &str, timeout: Option<Duration>, from: u64) -> anyhow::Result<crate::http::client::Response> {
    get_following_from_with(client, url, timeout, from, None).await
}

async fn get_following_from_with(client: &crate::http::client::Client, url: &str, timeout: Option<Duration>, from: u64, if_range: Option<&str>) -> anyhow::Result<crate::http::client::Response> {
    let mut url = url.to_owned();
    for _ in 0..6 {
        let mut asked = client.get(&url);
        if from > 0 {
            asked = asked.header("range", &format!("bytes={from}-"));
            if let Some(tag) = if_range {
                asked = asked.header("if-range", tag);
            }
        }
        let asked = match timeout {
            Some(t) => asked.timeout(t),
            None => asked.followed(),
        };
        let resp = asked.send().await?;
        if (300..400).contains(&resp.status())
            && let Some(loc) = resp.header("location")
        {
            url = loc.to_owned();
            continue;
        }
        return Ok(resp);
    }
    anyhow::bail!("too many redirects from {url}")
}

/// RFC 6298 RTT/RTO estimator for adaptive chunk stall detection and retry backoff (no picked constants).
#[derive(Debug, Clone)]
struct ChunkRto {
    srtt: Duration,
    rttvar: Duration,
    measured: bool,
}

impl ChunkRto {
    fn new(initial_rtt: Duration) -> Self {
        let r = initial_rtt.max(Duration::from_millis(50));
        Self { srtt: r, rttvar: r / 2, measured: true }
    }

    fn observe(&mut self, sample: Duration) {
        let sample = sample.max(Duration::from_millis(1));
        if !self.measured {
            self.srtt = sample;
            self.rttvar = sample / 2;
            self.measured = true;
            return;
        }
        // RFC 6298 §2.3: alpha = 1/8, beta = 1/4.
        let diff = self.srtt.abs_diff(sample);
        self.rttvar = (self.rttvar * 3 + diff) / 4;
        self.srtt = (self.srtt * 7 + sample) / 8;
    }

    /// Chunk idle stall timeout derived from observed RTT + TCP retransmission headroom
    /// (`8 * (SRTT + 4 * RTTVAR)` bounded by RFC 6298 minimum 1s and 2*MSL 120s).
    fn stall_timeout(&self) -> Duration {
        let rto = self.srtt.saturating_add(self.rttvar.saturating_mul(4)).max(Duration::from_secs(1));
        rto.saturating_mul(8).clamp(Duration::from_secs(15), Duration::from_secs(120))
    }

    /// Jittered exponential retry delay derived from measured RTT (attempt 0, 1, 2, ...).
    fn retry_delay(&self, attempt: u32) -> Duration {
        let base = self.srtt.saturating_mul(4).max(Duration::from_millis(250));
        let scaled = base.saturating_mul(1u32.checked_shl(attempt.min(6)).unwrap_or(64)).min(Duration::from_secs(30));
        crate::sup::jitter(scaled)
    }
}

/// Fetch a release `.sha256` companion file if published alongside the release asset.
async fn fetch_release_sha256(client: &crate::http::client::Client, asset_url: &str) -> Option<String> {
    let url = format!("{asset_url}.sha256");
    let resp = get_following_from(client, &url, None, 0).await.ok()?;
    if !resp.is_success() {
        return None;
    }
    let raw = resp.bytes(4096).await.ok()?;
    let text = String::from_utf8(raw.to_vec()).ok()?;
    let hex = text.split_whitespace().next()?;
    (hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then(|| hex.to_ascii_lowercase())
}

/// RAII cleanup guard for staged `.part` downloads (Redteam-R3): removes the partial file on every
/// early `?` exit, verification failure, checksum mismatch, 404, or task cancellation unless
/// explicitly disarmed right before returning a verified download.
struct PartGuard {
    path: Option<PathBuf>,
}

impl PartGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for PartGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Download a release asset into a file under `dir` (`None`: the release has no such asset),
/// using resumable RFC 9110 `Range` retries, off-shard disk writes on `SHARE_FS`, `Content-Length`
/// verification, static target header validation, and SHA-256 verification when published.
async fn download_release(version: &str, target: &str, dir: &Path) -> anyhow::Result<Option<Arrived>> {
    let url = release_asset_url(version, target);
    let client = crate::http::client::Client::public()?;
    let expected_sha = fetch_release_sha256(&client, &url).await;
    download_release_from(&client, &url, expected_sha, target, dir).await
}

#[allow(clippy::disallowed_methods)] // (b) jittered exponential retry backoff on transient network drops
async fn download_release_from(client: &crate::http::client::Client, url: &str, expected_sha: Option<String>, target: &str, dir: &Path) -> anyhow::Result<Option<Arrived>> {
    let part = dir.join(format!(".release-{target}-{}.part", crate::util::new_id()));
    let mut part_guard = PartGuard::new(part.clone());
    let dir_owned = dir.to_path_buf();
    crate::rt::blocking_in(crate::rt::SHARE_FS, move || std::fs::create_dir_all(&dir_owned)).await??;
    let mut offset = 0u64;
    let mut expected_len: Option<u64> = None;
    let mut etag: Option<String> = None;
    let mut rto = ChunkRto::new(Duration::from_millis(250));
    let mut last_err = None;
    const MAX_ATTEMPTS: u32 = 6;
    let mut attempt = 0u32;
    let mut reset_used = false;
    while attempt < MAX_ATTEMPTS {
        let req_start = Instant::now();
        // RFC 9110 §13.1.5: omit `If-Range` when ETag is weak (`W/` / `w/`).
        let if_range = (offset > 0).then_some(etag.as_deref()).flatten().filter(|t| !is_weak_etag(t));
        let mut resp = match get_following_from_with(client, url, None, offset, if_range).await {
            Ok(r) => r,
            Err(e) => {
                last_err = Some(e);
                attempt += 1;
                if attempt < MAX_ATTEMPTS {
                    crate::rt::sleep(rto.retry_delay(attempt.saturating_sub(1))).await;
                }
                continue;
            }
        };
        rto.observe(req_start.elapsed());
        if resp.status() == 404 {
            let p = part.clone();
            let _ = crate::rt::blocking_in(crate::rt::SHARE_FS, move || std::fs::remove_file(&p)).await;
            part_guard.disarm();
            return Ok(None);
        }
        if resp.status() == 416 {
            if expected_len.is_some_and(|len| offset == len) {
                last_err = None;
                break;
            }
            offset = 0;
            expected_len = None;
            last_err = Some(anyhow::anyhow!("GitHub answered 416 for {url}"));
            if !reset_used {
                reset_used = true;
                continue;
            }
            attempt += 1;
            if attempt < MAX_ATTEMPTS {
                crate::rt::sleep(rto.retry_delay(attempt.saturating_sub(1))).await;
            }
            continue;
        }
        if !resp.is_success() {
            last_err = Some(anyhow::anyhow!("GitHub answered {} for {url}", resp.status()));
            attempt += 1;
            if attempt < MAX_ATTEMPTS {
                crate::rt::sleep(rto.retry_delay(attempt.saturating_sub(1))).await;
            }
            continue;
        }
        let resp_etag = resp.header("etag").map(str::to_owned);
        if resp.status() == 200 {
            offset = 0;
            expected_len = resp.header("content-length").and_then(|v| v.trim().parse::<u64>().ok());
            etag = resp_etag;
        } else if resp.status() == 206 {
            let etag_changed = match (&etag, &resp_etag) {
                (Some(prev), Some(now)) => normalize_etag(prev) != normalize_etag(now),
                _ => false,
            };
            let cr_total = resp.header("content-range").and_then(parse_content_range_total);
            let total_mismatch = expected_len.is_some_and(|want| cr_total != Some(want));
            if etag_changed || !content_range_matches_offset(&resp, offset) || total_mismatch {
                offset = 0;
                expected_len = None;
                if etag_changed {
                    etag = resp_etag;
                }
                last_err = Some(anyhow::anyhow!("release 206 range/ETag/length mismatch for {url}; restarting from byte 0"));
                if !reset_used {
                    reset_used = true;
                    continue;
                }
                attempt += 1;
                if attempt < MAX_ATTEMPTS {
                    crate::rt::sleep(rto.retry_delay(attempt.saturating_sub(1))).await;
                }
                continue;
            }
            if expected_len.is_none() {
                expected_len = cr_total;
            }
        }
        let p = part.clone();
        let start_at = offset;
        let open_res = crate::rt::blocking_in(crate::rt::SHARE_FS, move || {
            let mut opts = std::fs::OpenOptions::new();
            opts.create(true).write(true);
            if start_at == 0 {
                opts.truncate(true);
            }
            let f = opts.open(&p)?;
            if start_at > 0 {
                f.set_len(start_at)?;
            }
            Ok::<_, std::io::Error>(f)
        })
        .await?;
        let file = Arc::new(open_res?);
        let mut failed = None;
        loop {
            let chunk_start = Instant::now();
            match crate::rt::timeout(rto.stall_timeout(), resp.chunk()).await {
                Ok(Ok(Some(chunk))) => {
                    rto.observe(chunk_start.elapsed());
                    let write_at = offset;
                    let len = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
                    let f = Arc::clone(&file);
                    let write_res = crate::rt::blocking_in(crate::rt::SHARE_FS, move || crate::os::write_all_at(&f, &chunk, write_at)).await?;
                    if let Err(e) = write_res {
                        failed = Some(anyhow::Error::from(e));
                        break;
                    }
                    offset = offset.saturating_add(len);
                }
                Ok(Ok(None)) => break,
                Ok(Err(e)) => {
                    failed = Some(e);
                    break;
                }
                Err(_) => {
                    failed = Some(anyhow::anyhow!("release download stalled after {:?}", rto.stall_timeout()));
                    break;
                }
            }
        }
        let _ = crate::rt::blocking_in(crate::rt::SHARE_FS, move || {
            let _ = file.sync_all();
        })
        .await;
        if let Some(e) = failed {
            last_err = Some(e);
            attempt += 1;
            if attempt < MAX_ATTEMPTS {
                crate::rt::sleep(rto.retry_delay(attempt.saturating_sub(1))).await;
            }
            continue;
        }
        if let Some(want) = expected_len
            && offset != want
        {
            last_err = Some(anyhow::anyhow!("release download ended short: {offset} of {want} bytes"));
            attempt += 1;
            if attempt < MAX_ATTEMPTS {
                crate::rt::sleep(rto.retry_delay(attempt.saturating_sub(1))).await;
            }
            continue;
        }
        last_err = None;
        break;
    }
    if let Some(e) = last_err {
        let p = part.clone();
        let _ = crate::rt::blocking_in(crate::rt::SHARE_FS, move || std::fs::remove_file(&p)).await;
        part_guard.disarm();
        return Err(e.context(format!("download {url}")));
    }
    let p = part.clone();
    let target_chk = target.to_owned();
    let verified = crate::rt::blocking_in(crate::rt::SHARE_FS, move || -> anyhow::Result<Arrived> {
        use std::io::Read as _;
        let (sha256, size) = hash_file(&p)?;
        let mut head = vec![0u8; HEADER_INSPECT.min(usize::try_from(size).unwrap_or(HEADER_INSPECT))];
        let n = std::fs::File::open(&p)?.read(&mut head)?;
        head.truncate(n);
        verify_executable_file(&target_chk, &p).map_err(anyhow::Error::msg)?;
        Ok(Arrived { path: p, sha256, size, head })
    })
    .await??;
    if let Some(want) = expected_sha
        && !verified.sha256.eq_ignore_ascii_case(&want)
    {
        let p = part.clone();
        let _ = crate::rt::blocking_in(crate::rt::SHARE_FS, move || std::fs::remove_file(&p)).await;
        part_guard.disarm();
        anyhow::bail!("release download sha256 mismatch: got {}, expected {want}", verified.sha256);
    }
    part_guard.disarm();
    Ok(Some(verified))
}

/// The binary for `target`, made available at `/dl/kiln/<target>`: this server's own, one kept
/// here, else this version's release fetched from GitHub. Returns (sha256, size).
pub async fn ensure_binary(hub: &Hub, target: &str) -> anyhow::Result<(String, u64)> {
    if target == crate::api::TARGET {
        return own_binary().await.map(|o| (o.sha256, o.size)).map_err(|e| anyhow::anyhow!("can't read this server's own binary: {e}"));
    }
    if let Some(b) = stored(hub, target) {
        return Ok((b.sha256, b.size));
    }
    let version = env!("CARGO_PKG_VERSION");
    let Some(arrived) = download_release(version, target, &arriving_dir(hub)).await? else {
        anyhow::bail!(
            "kiln has no binary for {target}: this server is {}, none was uploaded for {target}, and GitHub has no v{version} release with one. Upload a kiln binary for {target} under System → Builds.",
            crate::api::TARGET
        );
    };
    let b = store(hub, target, &arrived, "release").await?;
    Ok((b.sha256, b.size))
}

// ------------------------------------------------------------------ checks

/// The latest GitHub release as last seen, asking again in the background when that is stale.
pub fn release(hub: &Arc<Hub>, force: bool) -> ReleaseInfo {
    let cached = hub.updates.release.lock().clone();
    let stale = cached.as_ref().is_none_or(|(at, _)| at.elapsed() > RELEASE_TTL);
    if (stale || force) && !hub.updates.checking_release.swap(true, Ordering::AcqRel) {
        let h = Arc::clone(hub);
        crate::rt::spawn(async move {
            let r = fetch_release()
                .await
                .unwrap_or_else(|e| ReleaseInfo { error: Some(format!("{e:#}")), checked_at: crate::util::now_unix(), ..ReleaseInfo::default() });
            *h.updates.release.lock() = Some((Instant::now(), r));
            h.updates.checking_release.store(false, Ordering::Release);
            h.emit(&crate::wire::events::ServerEvent::Updates);
        });
    }
    cached.map(|(_, r)| r).unwrap_or_default()
}

async fn fetch_release() -> anyhow::Result<ReleaseInfo> {
    let client = crate::http::client::Client::public()?;
    let resp = client
        .get("https://api.github.com/repos/hyper-light/kiln/releases/latest")
        .header("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(15))
        .send()
        .await?;
    let now = crate::util::now_unix();
    if resp.status() == 404 {
        // No release published (or the repository isn't public).
        return Ok(ReleaseInfo { checked_at: now, ..ReleaseInfo::default() });
    }
    anyhow::ensure!(resp.is_success(), "GitHub answered {}", resp.status());
    #[derive(serde::Deserialize)]
    struct Rel {
        tag_name: String,
        html_url: Option<String>,
    }
    let rel: Rel = resp.json(4 << 20).await?;
    let latest = rel.tag_name.trim_start_matches('v').to_owned();
    Ok(ReleaseInfo { newer: newer_than(&latest, env!("CARGO_PKG_VERSION")), latest: Some(latest), url: rel.html_url, error: None, checked_at: now })
}

/// Semantic-version comparison of `a` against `b` (a pre-release is older than its release).
pub fn newer_than(a: &str, b: &str) -> bool {
    fn parts(v: &str) -> (Vec<u64>, bool) {
        let (core, pre) = v.split_once('-').map_or((v, false), |(c, _)| (c, true));
        (core.split('.').map(|p| p.parse::<u64>().unwrap_or(0)).collect(), pre)
    }
    let (pa, pre_a) = parts(a);
    let (pb, pre_b) = parts(b);
    match pa.cmp(&pb) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => !pre_a && pre_b,
    }
}

/// Which build the server's image holds, as last checked; checked again in the background when
/// that is stale (Kubernetes only).
pub fn image(hub: &Arc<Hub>, force: bool) -> Option<ImageCheck> {
    kube_identity()?;
    let cached = hub.updates.image.lock().clone();
    let stale = cached.as_ref().is_none_or(|(at, _)| at.elapsed() > IMAGE_TTL);
    if (stale || force) && !hub.updates.checking_image.swap(true, Ordering::AcqRel) {
        let h = Arc::clone(hub);
        crate::rt::spawn(async move {
            let node = std::env::var("NODE_NAME").ok().filter(|n| !n.is_empty());
            let image = h.cfg.kubernetes.agent_image.clone();
            let c = match check_image(&h, &image, node.as_deref()).await {
                Ok(c) => c,
                Err(e) => ImageCheck { image, node, error: Some(format!("{e:#}")), checked_at: crate::util::now_unix(), ..ImageCheck::default() },
            };
            *h.updates.image.lock() = Some((Instant::now(), c));
            h.updates.checking_image.store(false, Ordering::Release);
            h.emit(&crate::wire::events::ServerEvent::Updates);
        });
    }
    Some(cached.map(|(_, c)| c).unwrap_or_default())
}

/// The image check pod: the image's own `sha256sum` over its kiln binary, as small and locked
/// down as a pod gets (it passes the `restricted` Pod Security level and the job quota).
fn check_pod(name: &str, image: &str, pull_policy: &str, node: Option<&str>, priority_class: Option<&str>) -> serde_json::Value {
    let mut spec = serde_json::json!({
        "restartPolicy": "Never",
        "automountServiceAccountToken": false,
        "activeDeadlineSeconds": 120,
        "terminationGracePeriodSeconds": 0,
        "securityContext": { "runAsNonRoot": true, "seccompProfile": { "type": "RuntimeDefault" } },
        "containers": [{
            "name": "check",
            "image": image,
            "imagePullPolicy": pull_policy,
            "command": ["sha256sum", "/usr/local/bin/kiln"],
            "resources": { "requests": { "cpu": "10m", "memory": "16Mi" }, "limits": { "memory": "64Mi" } },
            "securityContext": { "allowPrivilegeEscalation": false, "readOnlyRootFilesystem": true, "capabilities": { "drop": ["ALL"] } }
        }]
    });
    if let Some(obj) = spec.as_object_mut() {
        if let Some(n) = node {
            obj.insert("nodeName".into(), n.into());
        }
        if let Some(pc) = priority_class {
            obj.insert("priorityClassName".into(), pc.into());
        }
    }
    serde_json::json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": { "name": name, "labels": { "kiln.dev/role": "image-check", "app.kubernetes.io/name": "kiln-image-check" } },
        "spec": spec,
    })
}

/// Start a short pod on the server's node with the server's image (as a restart would) and read
/// the SHA-256 of the kiln binary in it. Uses the job namespace and the access kiln already has
/// there (create pods, read their logs).
#[allow(clippy::disallowed_methods)] // (e) a picked settle before it looks again
async fn check_image(hub: &Hub, image: &str, node: Option<&str>) -> anyhow::Result<ImageCheck> {
    let k = &hub.cfg.kubernetes;
    anyhow::ensure!(!image.is_empty(), "no kiln image is configured (kubernetes.agent_image)");
    let api = crate::kubeapi::KubeApi::discover(&k.namespace)?;
    // Leftovers of a check that never finished.
    for p in api.list_pods(CHECK_SELECTOR).await.unwrap_or_default() {
        if let Some(n) = p.metadata.name {
            let _ = api.delete_pod(&n).await;
        }
    }
    let id = crate::util::new_id();
    let name = format!("kiln-image-check-{}", id.get(id.len().saturating_sub(8)..).unwrap_or("x"));
    let pod: crate::kubeapi::types::Pod = serde_json::from_value(check_pod(&name, image, &k.image_pull_policy, node, k.priority_class.as_deref()))?;
    api.create_pod(&pod).await.context("start the image check pod")?;
    let out = async {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            crate::rt::sleep(Duration::from_secs(1)).await;
            let Some(p) = api.get_pod(&name).await? else { anyhow::bail!("the check pod disappeared") };
            let status = p.status.unwrap_or_default();
            match status.phase.as_deref() {
                Some("Succeeded") => break,
                Some("Failed") => anyhow::bail!("the check pod failed: {}", status.message.unwrap_or_default()),
                _ => {}
            }
            let waiting = status.container_statuses.iter().flatten().filter_map(|c| c.state.as_ref()?.waiting.as_ref()).find_map(|w| {
                let r = w.reason.clone().unwrap_or_default();
                matches!(r.as_str(), "ErrImagePull" | "ImagePullBackOff" | "ErrImageNeverPull" | "InvalidImageName" | "CreateContainerError")
                    .then(|| format!("{r}: {}", w.message.clone().unwrap_or_default()))
            });
            if let Some(w) = waiting {
                anyhow::bail!("the image can't start: {w}");
            }
            if Instant::now() > deadline {
                anyhow::bail!("the check pod didn't finish in 90 s");
            }
        }
        api.pod_log(&name).await
    }
    .await;
    let _ = api.delete_pod(&name).await;
    let log = out?;
    let sha = log.split_whitespace().next().unwrap_or_default();
    anyhow::ensure!(sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit()), "unexpected output from the check pod: {}", log.trim());
    let build = build_id(sha);
    Ok(ImageCheck { image: image.to_owned(), node: node.map(str::to_owned), newer: build != own_build().await, build: Some(build), error: None, checked_at: crate::util::now_unix() })
}

// ------------------------------------------------------------------ jobs

impl Updates {
    pub(crate) fn insert(&self, job: Job) {
        let mut jobs = self.jobs.lock();
        jobs.push_back(job);
        while jobs.len() > KEEP_JOBS {
            jobs.pop_front();
        }
    }

    /// Newest first.
    pub fn jobs(&self) -> Vec<Job> {
        self.jobs.lock().iter().rev().cloned().collect()
    }

    pub fn job(&self, id: &str) -> Option<Job> {
        self.jobs.lock().iter().find(|j| j.id == id).cloned()
    }

    /// A blue/green runner upgrade's replant (docs/ci.md W27-R08): its machine, when it began, and
    /// the agent sessions the machine held then. None for another job.
    pub fn replant(j: &Job) -> Option<(String, i64, Vec<String>)> {
        (j.kind == "runner" && j.blue_green).then(|| (j.target.clone(), j.started_at, j.sessions.clone()))
    }

    pub(crate) fn running(&self, id: &str) -> bool {
        self.jobs.lock().iter().any(|j| j.id == id && j.state == JobState::Running)
    }

    pub(crate) fn reached(&self, id: &str) -> bool {
        self.jobs.lock().iter().any(|j| j.id == id && j.reached)
    }

    /// A runner that reports the commit job `id` brings it to, on a build other than the one it
    /// ran before, has arrived as well. Its machine signed the build again (a Mac's `kiln
    /// signing`), which changes its bytes and so the build it reports.
    pub(crate) fn reached_commit(&self, hub: &Hub, id: &str, machine: &str) {
        let Some(j) = self.jobs.lock().iter().find(|j| j.id == id && !j.reached && j.commit.is_some()).cloned() else { return };
        let build = crate::fleet::newest_build(hub, machine);
        let commit = build.as_deref().and_then(|b| crate::fleet::runner_commit(hub, machine, Some(b)));
        if let (true, Some(build), Some(commit)) = (arrived_by_commit(&j, build.as_deref(), commit.as_deref()), build, commit) {
            let shown = hub.shown(machine);
            self.update(hub, id, |j| {
                j.reached = true;
                push_line(j, format!("{shown} is running {} (build {build}, signed again on the machine)", crate::fleet::short(&commit)));
            });
        }
    }

    /// The upgrade is through: the new build reported in and, on a runner that upgrades
    /// blue/green, the old one said it took over.
    pub(crate) fn through(&self, id: &str) -> bool {
        self.jobs.lock().iter().any(|j| j.id == id && j.reached && (!j.blue_green || j.handed_over))
    }

    /// A job already running for `target`.
    pub(crate) fn running_for(&self, kind: &str, target: &str) -> Option<Job> {
        self.jobs.lock().iter().find(|j| j.kind == kind && j.target == target && j.state == JobState::Running).cloned()
    }

    /// Change a job and tell the UI.
    fn update(&self, hub: &Hub, id: &str, f: impl FnOnce(&mut Job)) {
        let snapshot = {
            let mut jobs = self.jobs.lock();
            let Some(j) = jobs.iter_mut().find(|j| j.id == id) else { return };
            f(j);
            j.clone()
        };
        hub.emit(&crate::wire::events::ServerEvent::UpdateJob { job: Box::new(snapshot) });
    }

    pub(crate) fn say(&self, hub: &Hub, id: &str, line: impl Into<String>) {
        let line = line.into();
        self.update(hub, id, |j| push_line(j, line));
    }

    /// The line a terminal is drawing over (a progress bar): shown last, in place of the one before.
    pub(crate) fn progress(&self, hub: &Hub, id: &str, line: impl Into<String>) {
        let line = line.into();
        self.update(hub, id, |j| {
            push_line(j, line);
            j.progress = true;
        });
    }

    /// The progress line showing, if any, goes: what was drawn there finished as a hidden line.
    pub(crate) fn end_progress(&self, hub: &Hub, id: &str) {
        if self.jobs.lock().iter().any(|j| j.id == id && j.progress) {
            self.update(hub, id, |j| {
                if std::mem::take(&mut j.progress) {
                    j.log.pop();
                }
            });
        }
    }

    /// A build job's machine says which build it made: the job is reached when that reports in.
    pub(crate) fn set_to_build(&self, hub: &Hub, id: &str, build: &str) {
        self.update(hub, id, |j| j.to_build = Some(build.to_owned()));
    }

    pub(crate) fn finish(&self, hub: &Hub, id: &str, result: Result<String, String>) {
        let now = crate::util::now_unix();
        let error = result.as_ref().err().cloned();
        self.update(hub, id, |j| {
            if j.state != JobState::Running {
                return;
            }
            j.ended_at = Some(now);
            match result {
                Ok(note) => {
                    j.state = JobState::Done;
                    if !note.is_empty() {
                        push_line(j, note);
                    }
                }
                Err(e) => {
                    j.state = JobState::Failed;
                    push_line(j, format!("failed: {e}"));
                    j.error = Some(e);
                }
            }
        });
        if let Some(j) = self.job(id) {
            crate::fleet::on_job_end(hub, &j, error.as_deref());
        }
        hub.emit(&crate::wire::events::ServerEvent::Updates);
    }

    /// Kiln stops waiting for it: its `which` wait ([`Waits`]) ran out.
    pub(crate) fn time_out(&self, hub: &Hub, id: &str, which: &'static str, error: String) {
        self.update(hub, id, |j| j.timed_out = Some(which));
        self.finish(hub, id, Err(error));
    }

    /// [`AgentMsg::UpgradeLog`].
    pub fn on_log(&self, hub: &Hub, job: &str, line: String) {
        self.say(hub, job, line);
    }

    /// [`AgentMsg::UpgradeDone`]. A success completes the job once the new build has reported
    /// in (the job's driver waits for that); a failure completes it now. One kiln had stopped
    /// waiting for is upgraded after all once it is through ([`Self::late`]).
    pub fn on_done(&self, hub: &Hub, job: &str, ok: bool, error: Option<String>) {
        if ok {
            self.update(hub, job, |j| {
                j.handed_over = j.blue_green;
                push_line(j, if j.blue_green { "the new build took over" } else { "the runner finished installing" }.to_owned());
            });
            self.late(hub, job);
        } else {
            self.finish(hub, job, Err(error.unwrap_or_else(|| "the runner reported a failure".to_owned())));
        }
    }

    /// [`AgentMsg::Build`] from a machine: an upgrade of it to that build has arrived, also one
    /// kiln had stopped waiting for ([`Self::late`]).
    pub fn on_build(&self, hub: &Hub, machine: &str, build: &str) {
        let ids: Vec<String> = self
            .jobs
            .lock()
            .iter()
            .filter(|j| j.awaits(machine, build))
            .map(|j| j.id.clone())
            .collect();
        let shown = if ids.is_empty() { String::new() } else { hub.shown(machine) };
        for id in ids {
            self.update(hub, &id, |j| {
                j.reached = true;
                push_line(j, format!("{shown} is running build {build}"));
            });
            self.late(hub, &id);
        }
        self.late_by_commit(hub, machine);
    }

    /// The commit `machine`'s runner runs may be known now ([`AgentMsg::Facts`], or a build kiln
    /// knows the commit of): an upgrade kiln had stopped waiting for that brought it there on a build
    /// its machine signed again ([`Self::reached_commit`]) is upgraded after all.
    pub(crate) fn late_by_commit(&self, hub: &Hub, machine: &str) {
        let ids: Vec<String> =
            self.jobs.lock().iter().filter(|j| j.kind == "runner" && j.target == machine && j.state == JobState::Failed && !j.reached).map(|j| j.id.clone()).collect();
        for id in ids {
            self.reached_commit(hub, &id, machine);
            self.late(hub, &id);
        }
    }

    /// A job kiln had stopped waiting for whose machine got through after all (the new build
    /// reported in and, on a runner that upgrades blue/green, took over): it is upgraded, and
    /// reads so.
    fn late(&self, hub: &Hub, id: &str) {
        let now = crate::util::now_unix();
        let mut through = None;
        self.update(hub, id, |j| {
            if j.through_late(now) {
                through = Some(j.clone());
            }
        });
        if let Some(j) = through {
            crate::fleet::on_job_end(hub, &j, None);
            hub.emit(&crate::wire::events::ServerEvent::Updates);
        }
    }
}

impl Job {
    /// It waits for `machine` to run `build`: a runner's upgrade, not done (also one kiln stopped
    /// waiting for), whose build hasn't reported in.
    fn awaits(&self, machine: &str, build: &str) -> bool {
        self.kind == "runner" && self.target == machine && self.state != JobState::Done && !self.reached && self.to_build.as_deref() == Some(build)
    }

    /// Kiln had stopped waiting for it, and its machine got through since (the new build reported
    /// in and, upgrading blue/green, took over): it is done after all, and says so. Whether it was.
    fn through_late(&mut self, now: i64) -> bool {
        if self.state != JobState::Failed || !self.reached || (self.blue_green && !self.handed_over) {
            return false;
        }
        let was = self.error.take().unwrap_or_default();
        self.timed_out = None;
        self.state = JobState::Done;
        self.ended_at = Some(now);
        push_line(self, format!("upgraded after all: it got there after kiln had stopped waiting ({was})"));
        true
    }
}

/// Whether a runner whose newest process runs `build`, built from `commit`, is where job `j`
/// brings it: a build other than the one it ran before, of the job's commit.
fn arrived_by_commit(j: &Job, build: Option<&str>, commit: Option<&str>) -> bool {
    let (Some(want), Some(build), Some(commit)) = (j.commit.as_deref(), build, commit) else { return false };
    !j.reached && j.from_build.as_deref() != Some(build) && commit.eq_ignore_ascii_case(want)
}

fn push_line(j: &mut Job, line: String) {
    // A progress line gives way to the next line (the terminal draws it again after).
    if std::mem::take(&mut j.progress) {
        j.log.pop();
    }
    j.log.push(line);
    if j.log.len() > KEEP_LINES {
        let cut = j.log.len() - KEEP_LINES;
        j.log.drain(..cut);
    }
}

pub(crate) fn new_job(kind: &'static str, target: &str, method: &'static str, from_build: Option<String>, to_build: Option<String>) -> Job {
    Job {
        id: crate::util::new_id(),
        kind,
        target: target.to_owned(),
        method,
        state: JobState::Running,
        started_at: crate::util::now_unix(),
        ended_at: None,
        from_build,
        to_build,
        commit: None,
        on: None,
        reached: false,
        log: Vec::new(),
        error: None,
        timed_out: None,
        progress: false,
        blue_green: false,
        handed_over: false,
        sessions: Vec::new(),
    }
}

// ------------------------------------------------------------------ runners

/// A machine's runner as System → Updates shows it.
#[derive(Debug, Clone, Serialize)]
pub struct RunnerInfo {
    pub name: String,
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub connected: bool,
    pub version: String,
    /// The platform build it is given.
    pub target: Option<String>,
    /// The build it would be upgraded to (`None`: no binary for its platform here yet; an
    /// upgrade tries this version's GitHub release).
    pub target_build: Option<String>,
    /// The build its newest runner process runs (`None`: too old to say).
    pub build: Option<String>,
    /// It runs the newest kiln (`crate::fleet`); without a newest known, the build kiln has for
    /// its platform.
    pub up_to_date: bool,
    /// The commit it runs, when kiln knows it.
    pub commit: Option<String>,
    /// Where it stands against the newest kiln (`None`: no newest known).
    pub standing: Option<crate::fleet::Standing>,
    /// What it does next to reach the newest kiln, as the end of a sentence about it ("builds
    /// 94f0847a1b2c itself", "waits for …").
    pub next: Option<String>,
    /// How: "download", "build", "wait", "upgrading" (it is), or "left" (left alone).
    pub how: Option<&'static str>,
    /// The release run it waits for, and how far that is.
    pub waits_on: Option<crate::fleet::ReleaseRun>,
    /// Its kiln checkout, as it reports it.
    pub checkout: Option<String>,
    /// "native" or "terminal".
    pub method: &'static str,
    /// Terminals are allowed on it (an older runner is upgraded through one).
    pub terminal: bool,
    /// What it does with a newer kiln, as chosen for it.
    pub policy: Policy,
    /// Its machine refuses upgrades (its own kiln config: `[updates] accept = false`): it is never
    /// upgraded, whatever its policy here.
    pub locked: bool,
    /// Where the build it would get comes from ("this server's own build", "built by release run
    /// #141", "built by adas-macbook", ...), when there is one.
    pub from: Option<String>,
    /// The ways a person can have it upgraded to the newest kiln now, each with what it does or
    /// why it can't (empty when it runs the newest, or kiln knows no newest).
    pub ways: Vec<WayOpen>,
    pub instances: Vec<crate::instances::InstanceView>,
}

/// How a person has a runner upgraded: a binary of the newest kiln, downloaded; or kiln built from
/// the server's source, on the machine itself or, for a Mac that can't, on another machine whose
/// build it then downloads (`crate::fleet`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Way {
    Download,
    Build,
}

/// One way a runner can be upgraded now, or why it can't.
#[derive(Debug, Clone, Serialize)]
pub struct WayOpen {
    pub way: Way,
    pub ok: bool,
    /// What it does ("downloads build 493003c712b0"), or why it can't ("no binary of 31c0bbaf734c
    /// for aarch64-apple-darwin yet").
    pub why: String,
    /// A build's: the machine it's made on, when another than the runner's own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on: Option<String>,
}

/// What a runner does with a newer kiln (`crate::fleet`), as chosen for it in System → Updates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Policy {
    /// Upgraded as soon as there is a build of the newest kiln for it.
    Auto,
    /// Told a newer kiln is available, and where it comes from; upgraded when someone chooses to.
    #[default]
    Notify,
    /// Left alone: never upgraded, on its own or with the others, until its policy changes.
    Off,
}

impl Policy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Notify => "notify",
            Self::Off => "off",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "auto" => Some(Self::Auto),
            "notify" => Some(Self::Notify),
            "off" => Some(Self::Off),
            _ => None,
        }
    }
}

/// Where a runner's policy is kept (none: the default).
/// Where a machine's upgrade policy is kept, its name after it.
pub(crate) const POLICY_PREFIX: &str = "updates/policy/";

fn policy_key(machine: &str) -> String {
    format!("{POLICY_PREFIX}{machine}")
}

/// `machine`'s update policy: Notify unless someone chose otherwise.
pub async fn policy(hub: &Hub, machine: &str) -> Policy {
    hub.store.kv_get(policy_key(machine)).await.ok().flatten().and_then(|v| Policy::parse(&v)).unwrap_or_default()
}

/// Set `machine`'s update policy.
pub async fn set_policy(hub: &Hub, machine: &str, p: Policy) -> anyhow::Result<()> {
    if p == Policy::default() { hub.store.kv_delete(policy_key(machine)).await } else { hub.store.kv_set(policy_key(machine), p.as_str().to_owned()).await }
}

/// How long kiln waits on a runner's upgrade before it calls it failed: `[updates]` in kiln.toml,
/// unless changed in System → Updates. A change applies to upgrades under way too.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Waits {
    /// Minutes a runner has to switch to its new build and report in, once it has no jobs running.
    pub upgrade_minutes: u64,
    /// Minutes kiln keeps an upgrade open while the runner finishes the jobs it is running.
    pub wait_for_jobs_minutes: u64,
    /// Minutes a machine has to build kiln itself, install included.
    pub build_minutes: u64,
}

/// What each wait may be, in minutes.
const WAIT_LIMITS: [(&str, u64, u64); 3] = [("upgrade_minutes", 1, 24 * 60), ("wait_for_jobs_minutes", 1, 7 * 24 * 60), ("build_minutes", 5, 24 * 60)];

impl Waits {
    /// As kiln.toml sets them.
    pub fn of(u: &crate::config::Updates) -> Self {
        Self { upgrade_minutes: u.upgrade_minutes, wait_for_jobs_minutes: u.wait_for_jobs_minutes, build_minutes: u.build_minutes }
    }

    fn values(self) -> [u64; 3] {
        [self.upgrade_minutes, self.wait_for_jobs_minutes, self.build_minutes]
    }

    fn from_values([upgrade_minutes, wait_for_jobs_minutes, build_minutes]: [u64; 3]) -> Self {
        Self { upgrade_minutes, wait_for_jobs_minutes, build_minutes }
    }

    /// Each one within what kiln takes.
    pub fn check(self) -> anyhow::Result<()> {
        for ((name, lo, hi), v) in WAIT_LIMITS.into_iter().zip(self.values()) {
            anyhow::ensure!((lo..=hi).contains(&v), "{name} is {v}: it can be from {lo} to {hi} minutes");
        }
        Ok(())
    }

    /// Brought within what kiln takes (a kiln.toml can say anything).
    fn clamped(self) -> Self {
        let mut v = self.values();
        for (x, (_, lo, hi)) in v.iter_mut().zip(WAIT_LIMITS) {
            *x = (*x).clamp(lo, hi);
        }
        Self::from_values(v)
    }

    pub fn upgrade(self) -> Duration {
        minutes(self.upgrade_minutes)
    }

    pub fn jobs(self) -> Duration {
        minutes(self.wait_for_jobs_minutes)
    }

    pub fn build(self) -> Duration {
        minutes(self.build_minutes)
    }
}

fn minutes(m: u64) -> Duration {
    Duration::from_secs(m.saturating_mul(60))
}

/// A wait as a person says it: "15 minutes", "an hour", "6 hours", "90 minutes".
pub fn said(d: Duration) -> String {
    let m = d.as_secs() / 60;
    match m {
        60 => "an hour".to_owned(),
        1 => "a minute".to_owned(),
        m if m >= 120 && m % 60 == 0 => format!("{} hours", m / 60),
        m => format!("{m} minutes"),
    }
}

/// Where the waits chosen in System → Updates are kept (none: kiln.toml's).
const WAITS_KEY: &str = "updates/waits";

/// How long upgrades are waited on now.
pub async fn waits(hub: &Hub) -> Waits {
    if let Some(w) = *hub.updates.waits.lock() {
        return w;
    }
    let chosen = hub.store.kv_get(WAITS_KEY.to_owned()).await.ok().flatten().and_then(|v| serde_json::from_str::<Waits>(&v).ok());
    let w = chosen.unwrap_or_else(|| Waits::of(&hub.cfg.updates)).clamped();
    *hub.updates.waits.lock() = Some(w);
    w
}

/// The waits were changed in System → Updates: kiln.toml's don't apply.
pub async fn waits_changed(hub: &Hub) -> bool {
    hub.store.kv_get(WAITS_KEY.to_owned()).await.ok().flatten().is_some()
}

/// Wait this long from now on (`None`: as kiln.toml says).
pub async fn set_waits(hub: &Hub, w: Option<Waits>) -> anyhow::Result<()> {
    match w {
        Some(w) => {
            w.check()?;
            hub.store.kv_set(WAITS_KEY.to_owned(), serde_json::to_string(&w)?).await?;
        }
        None => hub.store.kv_delete(WAITS_KEY.to_owned()).await?,
    }
    *hub.updates.waits.lock() = None;
    // What waits on them (a build followed or waited for) looks again (goal 9).
    hub.updates.fleet.wake();
    Ok(())
}

/// The runners' gauges (`crate::metrics`): up, behind, update policy and the kiln each runs.
pub async fn measure(hub: &Arc<Hub>) {
    let rs = runners(hub).await;
    let m = crate::metrics::global();
    m.runner_up.replace(rs.iter().map(|r| (vec![r.name.clone()], i64::from(r.connected))));
    m.runner_behind.replace(rs.iter().map(|r| (vec![r.name.clone()], i64::from(matches!(r.standing, Some(crate::fleet::Standing::Behind | crate::fleet::Standing::Unknown))))));
    m.runner_update_policy.replace(rs.iter().map(|r| (vec![r.name.clone(), r.policy.as_str().to_owned()], 1)));
    m.runner_version_info.replace(rs.iter().map(|r| {
        let version = r.commit.as_deref().map(|c| short(c).to_owned()).or_else(|| r.build.clone()).unwrap_or_else(|| "unknown".to_owned());
        (vec![r.name.clone(), version], 1)
    }));
}

/// Where a build kiln hands out comes from, said for a person.
pub fn from_words(hub: &Hub, b: &Binary) -> String {
    match b.origin.as_str() {
        "server" => "this server's own build".to_owned(),
        "built" => b.run.map_or_else(|| "built by kiln's release pipeline".to_owned(), |n| format!("built by release run #{n}")),
        "machine" => b.by.as_ref().map_or_else(|| "built by one of its machines".to_owned(), |m| format!("built by {}", hub.shown(m))),
        "upload" => "uploaded here".to_owned(),
        "release" => "a GitHub release".to_owned(),
        other => other.to_owned(),
    }
}

pub async fn runners(hub: &Arc<Hub>) -> Vec<RunnerInfo> {
    let mine = own_build().await;
    // Each runner's record a piece of this turn, which ends its poll once it's over: each finds the runner's processes
    // by a look through the terminals and the sessions, and every runner's was made in one poll, with the runners' list
    // before them (the fleet's loop every minute: 0.3 to 0.6 ms on the CPU in each of rt9's rounds; goal 9, plan
    // 01a1a87b2cec step 3). Begun before the list's reads, the turn is over with the first record made after them.
    let mut turns = crate::rt::Turns::new();
    let listed = hub.agent_list().await;
    let mut out: Vec<RunnerInfo> = Vec::with_capacity(listed.len());
    // Outposts aren't installed, so there's nothing of them to upgrade.
    for a in listed.into_iter().filter(|a| !a.ephemeral && !a.outpost) {
        turns.end().await;
        out.push({
            let instances = hub.runner_processes(&a.name);
            let newest = instances.iter().find(|i| i.newest);
            let build = newest.and_then(|i| i.build.clone());
            let target = target_for(&a.os, &a.arch);
            let target_build = target.as_deref().and_then(|t| if t == crate::api::TARGET { Some(mine.clone()) } else { stored(hub, t).map(|b| b.build) });
            RunnerInfo {
                up_to_date: build.is_some() && build == target_build,
                method: if newest.is_some_and(|i| i.can_upgrade) { "native" } else { "terminal" },
                terminal: a.terminal,
                policy: Policy::default(),
                locked: false,
                from: None,
                ways: Vec::new(),
                target,
                target_build,
                build,
                name: a.name,
                hostname: a.hostname,
                os: a.os,
                arch: a.arch,
                connected: a.connected,
                version: a.version,
                instances,
                commit: None,
                standing: None,
                next: None,
                how: None,
                waits_on: None,
                checkout: None,
            }
        });
    }
    out.sort_by(|a, b| b.connected.cmp(&a.connected).then_with(|| a.name.cmp(&b.name)));
    // Against the newest kiln, when there is one: the commit each runs, and how it gets there.
    let newest = hub.updates.fleet.target();
    for r in &mut out {
        r.policy = policy(hub, &r.name).await;
        r.locked = hub.updates.fleet.refuses(&r.name);
        r.commit = crate::fleet::runner_commit(hub, &r.name, r.build.as_deref());
        r.checkout = crate::fleet::reported(hub, &r.name).and_then(|k| k.checkout);
        let Some(t) = &newest else { continue };
        let b = r.target.as_deref().and_then(|target| crate::fleet::binary_for(hub, target, &t.commit));
        r.from = b.as_ref().map(|b| from_words(hub, b));
        r.target_build = b.map(|b| b.build);
        let s = crate::fleet::standing(hub, r, t).await;
        r.up_to_date = s == crate::fleet::Standing::Current;
        r.standing = Some(s);
        if r.connected
            && let Some((how, next)) = crate::fleet::next(hub, r, t, s).await
        {
            if how == "wait" {
                r.waits_on = crate::fleet::waits_on(hub, r, t).await;
            }
            r.how = Some(how);
            r.next = Some(next);
        }
        if r.connected && !r.up_to_date && !r.locked && r.how != Some("left") {
            r.ways = crate::fleet::ways(hub, r, t).await;
        }
    }
    out
}

/// Start upgrading `machine`'s runner to the newest kiln (`crate::fleet`): the `way` asked for, or
/// a binary of it when kiln has one for its platform, else a build of it (on the machine itself,
/// or one another machine makes for its platform, which it downloads). A person asking now isn't
/// held back by the wait between automatic tries. With no newest known (a server built without
/// knowing its commit), to the build kiln has for its platform. Nothing it runs is stopped.
pub async fn upgrade_runner(hub: &Arc<Hub>, machine: &str, way: Option<Way>) -> anyhow::Result<Job> {
    if let Some(j) = hub.updates.running_for("runner", machine) {
        return Ok(j);
    }
    let r = runners(hub).await.into_iter().find(|r| r.name == machine).ok_or_else(|| anyhow::anyhow!("there is no runner called {machine}"))?;
    let shown = hub.shown(machine);
    anyhow::ensure!(r.policy != Policy::Off, "updates are off for {shown}: turn them on to upgrade it");
    anyhow::ensure!(!r.locked, "{shown} refuses upgrades: its own kiln config says [updates] accept = false");
    anyhow::ensure!(r.connected, "{shown} is not connected");
    if let Some(t) = hub.updates.fleet.target() {
        anyhow::ensure!(!r.up_to_date, "{shown} already runs the newest kiln ({})", crate::fleet::short(&t.commit));
        let plan = match way {
            None => crate::fleet::plan(hub, &r, &t).await,
            Some(w) => {
                let open = crate::fleet::ways(hub, &r, &t).await.into_iter().find(|o| o.way == w);
                match open {
                    Some(o) if !o.ok => anyhow::bail!("{shown} can't be upgraded that way: {}", o.why),
                    _ => crate::fleet::plan_by(hub, &r, &t, w)?,
                }
            }
        };
        return match plan {
            crate::fleet::Plan::Download(b) => upgrade_with(hub, &r, &b, "admin").await,
            crate::fleet::Plan::Build(b) => crate::fleet::build(hub, &r, &t.commit, &b, "admin").await,
            crate::fleet::Plan::Join { job, on } => crate::fleet::join(hub, &r, &t.commit, &job, &on, "admin").await,
            crate::fleet::Plan::Wait(why) => anyhow::bail!("{shown} can't be upgraded yet: it {why}"),
        };
    }
    anyhow::ensure!(way != Some(Way::Build), "{shown} can't build kiln itself while kiln knows no newest commit to build");
    let target = r.target.clone().ok_or_else(|| anyhow::anyhow!("kiln has no build for {} on {}", r.os, r.arch))?;
    let (sha256, size) = ensure_binary(hub, &target).await?;
    let b = binaries(hub).into_iter().find(|b| b.target == target && b.sha256 == sha256).unwrap_or_else(|| Binary {
        build: build_id(&sha256),
        target,
        sha256,
        size,
        origin: "release".to_owned(),
        at: 0,
        run: None,
        sha: None,
        by: None,
    });
    upgrade_with(hub, &r, &b, "admin").await
}

/// Which runner process is `r`'s newest, by the start of its id: the service of one set up beside
/// another is named after it (empty for the machine's usual one).
pub(crate) fn instance8(r: &RunnerInfo) -> String {
    r.instances
        .iter()
        .find(|i| i.newest && !i.legacy && i.id != crate::upgrade::MAIN)
        .map(|i| i.id.chars().filter(char::is_ascii_alphanumeric).take(8).collect::<String>())
        .unwrap_or_default()
}

/// Start upgrading `r` to binary `b` (`by`: who asked, for the audit log). Nothing it runs is
/// stopped.
pub async fn upgrade_with(hub: &Arc<Hub>, r: &RunnerInfo, b: &Binary, by: &str) -> anyhow::Result<Job> {
    let machine = &r.name;
    let shown = hub.shown(machine);
    anyhow::ensure!(
        r.method == "native" || r.terminal,
        "{shown} runs a kiln too old to upgrade itself and has terminals turned off: run `kiln install --agent --upgrade` with a new kiln binary on it"
    );
    anyhow::ensure!(r.build.as_deref() != Some(b.build.as_str()), "{shown} already runs build {}", b.build);
    let mut job = new_job("runner", machine, r.method, r.build.clone(), Some(b.build.clone()));
    job.commit.clone_from(&b.sha);
    let id = job.id.clone();
    hub.updates.insert(job.clone());
    hub.store.audit(by.into(), "upgrade.runner".into(), format!("{machine} to build {} ({}, {})", b.build, b.target, r.method)).await;
    hub.updates.say(hub, &id, format!("upgrading {shown} to build {} ({}); nothing it runs is stopped", b.build, b.target));
    let (h, machine, b) = (Arc::clone(hub), machine.clone(), b.clone());
    if r.method == "native" {
        crate::rt::spawn(async move { native(&h, &id, &machine, &b).await });
    } else {
        let inst8 = instance8(r);
        crate::rt::spawn(async move { terminal(&h, &id, &machine, &b, &inst8).await });
    }
    Ok(job)
}

/// Job `id` goes on to upgrade `machine` to `b`, a build another machine made for its platform
/// (`crate::fleet`): downloaded and installed as [`upgrade_with`] has it done. Nothing it runs is
/// stopped.
pub(crate) async fn upgrade_into(hub: &Arc<Hub>, id: &str, machine: &str, b: &Binary) {
    let u = &hub.updates;
    let Some(r) = runners(hub).await.into_iter().find(|r| r.name == machine) else {
        u.finish(hub, id, Err(format!("there is no runner called {machine}")));
        return;
    };
    let shown = hub.shown(machine);
    let cant = if !r.connected {
        Some(format!("{shown} is not connected"))
    } else if r.method != "native" && !r.terminal {
        Some(format!("{shown} runs a kiln too old to upgrade itself and has terminals turned off: run `kiln install --agent --upgrade` with a new kiln binary on it"))
    } else {
        None
    };
    if let Some(e) = cant {
        u.finish(hub, id, Err(e));
        return;
    }
    if r.build.as_deref() == Some(b.build.as_str()) {
        u.finish(hub, id, Ok(format!("{shown} runs build {} already", b.build)));
        return;
    }
    u.update(hub, id, |j| {
        j.from_build.clone_from(&r.build);
        j.to_build = Some(b.build.clone());
    });
    hub.store.audit("kiln".into(), "upgrade.runner".into(), format!("{machine} to build {} ({}, {}), built by {}", b.build, b.target, r.method, b.by.as_deref().unwrap_or("another machine"))).await;
    u.say(hub, id, format!("upgrading {shown} to build {} ({}); nothing it runs is stopped", b.build, b.target));
    if r.method == "native" {
        native(hub, id, machine, b).await;
    } else {
        terminal(hub, id, machine, b, &instance8(&r)).await;
    }
}

/// The runner does it itself: it fetches the binary from this server, checks it and runs
/// `install --agent --upgrade`, reporting back (UpgradeLog / UpgradeDone). A runner that takes
/// the binary in place restarts its own process (same pid, terminals handed over) and so may
/// never send UpgradeDone: the new build reporting in is what completes the job.
#[allow(clippy::disallowed_methods)] // (e) a picked settle before it looks again
async fn native(hub: &Arc<Hub>, id: &str, machine: &str, b: &Binary) {
    let u = &hub.updates;
    // That exact build: the server may hand out more than one for a platform.
    let msg = ServerMsg::Upgrade { job: id.to_owned(), path: format!("/dl/kiln/{}/{}", b.target, b.build), sha256: b.sha256.clone(), size: b.size };
    // A live command: refused at once while its runner is away. Refused, the upgrade ends there;
    // unanswered (the runner restarting into its new build, say), it goes on to see what came of it.
    match hub.command_start(machine, &msg).await.answer(crate::hub::COMMAND_WITHIN).await {
        crate::wire::commands::Answer::Taken | crate::wire::commands::Answer::Sent | crate::wire::commands::Answer::Unanswered { .. } | crate::wire::commands::Answer::Parked => {}
        other => {
            u.finish(hub, id, Err(format!("{}: {}", hub.shown(machine), other.words())));
            return;
        }
    }
    // A runner that upgrades blue/green is through once it says its new build took over.
    let blue_green = {
        let inst = hub.instances.load();
        inst.newest(machine).and_then(|p| inst.get(p)).is_some_and(|i| i.caps & crate::proto::CAP_BLUE_GREEN != 0)
    };
    let held: Vec<String> = if blue_green { hub.harness.list().into_iter().filter(|i| i.target == format!("agent:{machine}")).map(|i| i.id).collect() } else { Vec::new() };
    u.update(hub, id, |j| {
        j.blue_green = blue_green;
        j.sessions = held;
    });
    u.say(hub, id, if blue_green { "asked the runner to upgrade itself: the new build starts beside it and takes over" } else { "asked the runner to upgrade itself" });
    let since = Instant::now();
    // The runner switches once its running jobs are done: that wait is theirs, not the upgrade's,
    // so the upgrade's own starts once they are.
    let mut idle_since = since;
    let (mut waiting_on, mut waited) = (0, false);
    loop {
        crate::rt::sleep(Duration::from_secs(1)).await;
        if !u.running(id) {
            return;
        }
        u.reached_commit(hub, id, machine);
        if u.through(id) {
            u.finish(hub, id, Ok(String::new()));
            return;
        }
        let w = waits(hub).await;
        let busy: usize = hub.runner_processes(machine).iter().map(|i| i.jobs).sum();
        if busy > 0 {
            if since.elapsed() > w.jobs() {
                let e = format!("{} kept running jobs for {}, so it never switched; it does once it is idle", hub.shown(machine), said(w.jobs()));
                u.time_out(hub, id, "jobs", e);
                return;
            }
            idle_since = Instant::now();
            waited = true;
            if busy != waiting_on {
                u.say(hub, id, format!("{} waits for {} before it switches", hub.shown(machine), if busy == 1 { "its running job".to_owned() } else { format!("its {busy} running jobs") }));
            }
        } else if idle_since.elapsed() > w.upgrade() {
            let after = if waited { " of its last job ending" } else { "" };
            u.time_out(hub, id, "upgrade", format!("the new runner didn't report in within {}{after}; see the runner's log", said(w.upgrade())));
            return;
        }
        waiting_on = busy;
    }
}

/// The upgrade script for a runner from before [`CAP_UPGRADE`], run through its terminal support
/// so it needs nothing new on the machine. It finds the service the runner belongs to (its
/// cgroup; `inst8` names a runner set up beside another, whose service is `<base>-<inst8>`) and
/// runs `install --agent --upgrade` for it. Free of single quotes and backslashes, so that
/// `sh -c '<script>'` means the same in sh, bash, zsh and fish, whichever the user's shell is.
pub fn terminal_script(job: &str, urls: &[String], sha256: &str, inst8: &str) -> String {
    let urls = urls.join(" ");
    let strip = if inst8.is_empty() { String::new() } else { format!("case \"$svc\" in *-{inst8}) svc=${{svc%-{inst8}}} ;; esac\n") };
    format!(
        r#"{HIDDEN_MARK}{job}
set -u
dir=$(mktemp -d 2>/dev/null || echo "${{TMPDIR:-/tmp}}/kiln-upgrade-$$")
mkdir -p "$dir"
bin="$dir/kiln"
svc=kiln-agent
if [ -r /proc/self/cgroup ]; then
  cg=$(grep -m1 -E "^0::|name=systemd" /proc/self/cgroup | cut -d: -f3)
  case "$cg" in
    */kiln*.service) svc=$(basename "$cg" .service) ;;
  esac
fi
{strip}echo "service $svc"
fetched=""
for url in {urls}; do
  echo "downloading $url"
  if command -v curl >/dev/null 2>&1; then
    (curl -fsSL -C - --retry 5 --retry-all-errors --connect-timeout 30 -o "$bin" "$url" || curl -fsSL -C - --retry 5 --connect-timeout 30 -o "$bin" "$url") && fetched=1 && break
  elif command -v wget >/dev/null 2>&1; then
    wget -q -c --tries=5 --timeout=30 -O "$bin" "$url" && fetched=1 && break
  else
    echo "{FAIL_MARK} this machine has neither curl nor wget"; rm -rf "$dir"; exit 3
  fi
done
if [ -z "$fetched" ]; then echo "{FAIL_MARK} could not download the new kiln binary"; rm -rf "$dir"; exit 4; fi
want="{sha256}"
if command -v sha256sum >/dev/null 2>&1; then got=$(sha256sum "$bin" | cut -d" " -f1)
elif command -v shasum >/dev/null 2>&1; then got=$(shasum -a 256 "$bin" | cut -d" " -f1)
elif command -v openssl >/dev/null 2>&1; then got=$(openssl dgst -sha256 -r "$bin" | cut -d" " -f1)
else echo "{FAIL_MARK} no sha256sum, shasum or openssl here: refusing unverified download"; rm -rf "$dir"; exit 5; fi
if [ "$got" != "$want" ]; then echo "{FAIL_MARK} the download does not match: sha256 $got, expected $want"; rm -rf "$dir"; exit 5; fi
echo "verified the download"
chmod 755 "$bin"
"$bin" install --agent --upgrade --service "$svc"
rc=$?
rm -rf "$dir"
if [ "$rc" = 0 ]; then echo "{OK_MARK}"; else echo "{FAIL_MARK} install --agent --upgrade exited with $rc"; fi
exit "$rc"
"#
    )
}

/// Where a machine can reach this server: its public URL, then the one pods use.
pub(crate) fn server_bases(hub: &Hub) -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    for base in [hub.cfg.server.public_url.as_str(), hub.cfg.kubernetes.server_url.as_deref().unwrap_or("")] {
        let base = base.trim_end_matches('/');
        let usable = (base.starts_with("http://") || base.starts_with("https://")) && !base.contains(|c: char| c.is_whitespace() || "'\\\"`$;&|<>()".contains(c));
        if usable && !v.iter().any(|u| u == base) {
            v.push(base.to_owned());
        }
    }
    v
}

/// Where a machine can fetch build `build` for `target` from this server.
fn download_urls(hub: &Hub, target: &str, build: &str) -> Vec<String> {
    server_bases(hub).into_iter().map(|base| format!("{base}/dl/kiln/{target}/{build}")).collect()
}

/// Terminal output line by line, as the terminal shows it: a carriage return starts the line over,
/// so a progress bar that keeps drawing itself is one line, its latest drawing.
#[derive(Default)]
pub(crate) struct Screen {
    line: String,
    /// A carriage return came last: what follows draws over the line.
    back: bool,
    /// The line under way has been drawn over.
    redrawn: bool,
}

/// What [`Screen::feed`] shows.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Shown {
    /// A line a newline ended.
    Line(String),
    /// The line being drawn over (a progress bar), as it is now.
    Progress(String),
}

impl Screen {
    /// The lines `text` ends, then the line under way when it's being drawn over.
    pub(crate) fn feed(&mut self, text: &str) -> Vec<Shown> {
        let mut out = Vec::new();
        for c in strip(text).chars() {
            match c {
                '\n' => {
                    out.push(Shown::Line(std::mem::take(&mut self.line)));
                    self.back = false;
                    self.redrawn = false;
                }
                '\r' => self.back = true,
                c => {
                    if std::mem::take(&mut self.back) {
                        self.redrawn |= !self.line.trim().is_empty();
                        self.line.clear();
                    }
                    self.line.push(c);
                }
            }
        }
        if (self.back || self.redrawn) && !self.line.trim().is_empty() {
            out.push(Shown::Progress(self.line.clone()));
        }
        out
    }
}

/// A line of an upgrade's script that is kiln's own: never shown as it's being drawn.
pub(crate) fn marked(line: &str) -> bool {
    line.starts_with(HIDDEN_MARK) || line.contains(OK_MARK) || line.contains(FAIL_MARK)
}

/// Terminal output without escape sequences or control characters, but for line ends (`\n`, and
/// `\r`, for [`Screen`]) and tabs.
fn strip(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.peek() {
                // CSI: ESC [ … final byte in @..~
                Some('[') => {
                    chars.next();
                    for n in chars.by_ref() {
                        if ('@'..='~').contains(&n) {
                            break;
                        }
                    }
                }
                // OSC: ESC ] … BEL or ESC \
                Some(']') => {
                    chars.next();
                    while let Some(n) = chars.next() {
                        if n == '\x07' || (n == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                _ => {
                    chars.next();
                }
            },
            '\n' | '\r' | '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Through a terminal on the runner (it knows nothing of upgrades): download, check, install.
#[allow(clippy::disallowed_methods)] // (e) a picked settle before it looks again
async fn terminal(hub: &Arc<Hub>, id: &str, machine: &str, b: &Binary, inst8: &str) {
    use crate::termsess::Frame;
    let u = &hub.updates;
    let urls = download_urls(hub, &b.target, &b.build);
    if urls.is_empty() {
        u.finish(hub, id, Err("kiln has no public URL (server.public_url) the machine could download from".to_owned()));
        return;
    }
    let script = terminal_script(id, &urls, &b.sha256, inst8);
    let session = crate::termsess::open_agent(hub, machine.to_owned(), Some(format!("sh -c '{script}'")), 200, 50);
    u.say(hub, id, "this runner predates upgrade commands: running the upgrade in a terminal on it (not listed anywhere)");
    let mut att = session.attach();
    let mut screen = Screen::default();
    let mut ok_marked = false;
    let mut feed = |text: &str| {
        for shown in screen.feed(text) {
            let line = match shown {
                Shown::Line(line) => line,
                Shown::Progress(p) => {
                    if !marked(&p) {
                        u.progress(hub, id, p.trim());
                    }
                    continue;
                }
            };
            let line = line.trim_end();
            if line.is_empty() {
                continue;
            }
            if line.starts_with(HIDDEN_MARK) {
                u.end_progress(hub, id);
                continue;
            }
            if line.contains(OK_MARK) {
                ok_marked = true;
                u.end_progress(hub, id);
                continue;
            }
            u.say(hub, id, line.strip_prefix(FAIL_MARK).map_or(line, str::trim));
        }
    };
    feed(&String::from_utf8_lossy(&att.replay));
    let started = Instant::now();
    let mut timed_out = false;
    let result = loop {
        // Looked at again at least every minute: a longer wait chosen meanwhile applies.
        let limit = waits(hub).await.upgrade();
        let left = limit.saturating_sub(started.elapsed());
        if left.is_zero() {
            timed_out = true;
            break Err(format!("the upgrade didn't finish in {}", said(limit)));
        }
        let Ok(frame) = crate::rt::timeout(left.min(Duration::from_secs(60)), att.live.recv()).await else {
            continue;
        };
        match frame {
            Ok(Frame::Data(d)) => feed(&String::from_utf8_lossy(&d)),
            Ok(Frame::Exit { code, error }) => {
                feed("\n");
                break match (code, error) {
                    (Some(0), _) => Ok(()),
                    (_, Some(e)) if e == "__reconnect__" => Err(format!("{} disconnected during the upgrade", hub.shown(machine))),
                    (_, Some(e)) => Err(e),
                    (c, None) => Err(format!("the upgrade exited with {}", c.map_or_else(|| "a signal".to_owned(), |c| c.to_string()))),
                };
            }
            Ok(Frame::Size { .. }) | Err(async_broadcast::RecvError::Overflowed(_)) => {}
            Err(async_broadcast::RecvError::Closed) => break Err("the upgrade's terminal closed".to_owned()),
        }
    };
    session.detach();
    if let Err(e) = result
        && !ok_marked
    {
        if timed_out {
            session.close();
            u.time_out(hub, id, "upgrade", e);
        } else {
            u.finish(hub, id, Err(e));
        }
        return;
    }
    // Installed: the new runner reports its build when it connects, which completes the job.
    let until = Instant::now() + REPORT_IN;
    while Instant::now() < until {
        if !u.running(id) {
            return;
        }
        if u.reached(id) {
            u.finish(hub, id, Ok(String::new()));
            return;
        }
        crate::rt::sleep(Duration::from_secs(1)).await;
    }
    u.finish(hub, id, Ok("installed; the new runner hasn't reported in yet (it shows under Runners when it does)".to_owned()));
}

/// Upgrade every connected runner that isn't on the newest kiln (one running a branch or a local
/// build on purpose is left alone: upgrade it by itself).
pub async fn upgrade_all(hub: &Arc<Hub>) -> Vec<Result<Job, String>> {
    let mut out = Vec::new();
    for r in runners(hub).await {
        // Runners whose updates are off are left alone, with the others too.
        if r.policy != Policy::Off && !r.locked && r.connected && !r.up_to_date && !matches!(r.standing, Some(crate::fleet::Standing::Branch | crate::fleet::Standing::Local)) {
            out.push(upgrade_runner(hub, &r.name, None).await.map_err(|e| format!("{}: {e:#}", hub.shown(&r.name))));
        }
    }
    out
}

// ------------------------------------------------------------------ the server

/// What could replace this server's binary.
#[derive(Debug, Clone, Serialize)]
pub struct Replacement {
    /// "upload" or "release".
    pub origin: &'static str,
    /// Known for an upload; a release's is known once downloaded.
    pub build: Option<String>,
    pub version: Option<String>,
}

/// How this server runs and what upgrading it means.
#[derive(Debug, Clone, Serialize)]
pub struct ServerInfo {
    pub version: &'static str,
    pub build: String,
    pub target: &'static str,
    /// "kubernetes", "service" (under `kiln supervise`) or "standalone".
    pub mode: &'static str,
    pub deployment: Option<String>,
    pub namespace: Option<String>,
    pub image: Option<ImageCheck>,
    /// A check (GitHub, the image) is under way; an `updates` event follows.
    pub checking: bool,
    /// A newer build is ready to run: an image on the node (Kubernetes) or a binary.
    pub newer: bool,
    /// The action that upgrades it: "restart" (Kubernetes), "replace" (service) or none.
    pub action: Option<&'static str>,
    pub replacement: Option<Replacement>,
    pub release: ReleaseInfo,
    /// Plain words about upgrading this server.
    pub note: String,
}

/// The Deployment a pod belongs to: pods are named `<deployment>-<replicaset hash>-<pod hash>`.
pub fn deployment_of(pod: &str) -> Option<String> {
    let mut parts: Vec<&str> = pod.rsplitn(3, '-').collect();
    if parts.len() != 3 {
        return None;
    }
    parts.pop().filter(|d| !d.is_empty()).map(str::to_owned)
}

/// (Deployment, namespace) when this server runs as a pod.
pub(crate) fn kube_identity() -> Option<(String, String)> {
    std::env::var("KUBERNETES_SERVICE_HOST").ok()?;
    let pod = std::env::var("POD_NAME").or_else(|_| std::env::var("HOSTNAME")).ok()?;
    let ns = std::env::var("POD_NAMESPACE")
        .ok()
        .filter(|n| !n.is_empty())
        .or_else(|| std::fs::read_to_string("/var/run/secrets/kubernetes.io/serviceaccount/namespace").ok().map(|s| s.trim().to_owned()))?;
    Some((deployment_of(&pod)?, ns))
}

fn supervised() -> bool {
    std::env::var("KILN_SUPERVISED").is_ok_and(|v| v == "1")
}

pub async fn server(hub: &Arc<Hub>, force: bool) -> ServerInfo {
    let release = release(hub, force);
    let own = own_binary().await;
    let build = build_or_unknown(&own);
    let image = image(hub, force);
    let mut s = ServerInfo {
        version: env!("CARGO_PKG_VERSION"),
        build: build.clone(),
        target: crate::api::TARGET,
        mode: "standalone",
        deployment: None,
        namespace: None,
        image: image.clone(),
        checking: hub.updates.checking_release.load(Ordering::Acquire) || hub.updates.checking_image.load(Ordering::Acquire),
        newer: false,
        action: None,
        replacement: None,
        release: release.clone(),
        note: String::new(),
    };
    if let Some((deployment, ns)) = kube_identity() {
        let img = image.unwrap_or_default();
        let node = img.node.as_deref().unwrap_or("its node");
        s.mode = "kubernetes";
        s.newer = img.newer;
        s.action = Some("restart");
        s.note = match (&img.build, &img.error) {
            (Some(b), _) if img.newer => format!("The {} image on {node} holds build {b}; this server runs {build}. Restarting Deployment {deployment} starts a pod on it.", img.image),
            (Some(_), _) => format!("Up to date: the {} image on {node} holds this build. Load a newer kiln image onto the nodes, then check again.", img.image),
            (None, Some(e)) => format!("kiln couldn't check which build the {} image holds ({e}). A restart starts a pod on whatever image is on the node.", img.image),
            (None, None) => "Checking which build the image on the node holds…".to_owned(),
        };
        s.deployment = Some(deployment);
        s.namespace = Some(ns);
        return s;
    }
    // A kept binary replaces this server only when it may be newer, never for differing alone: an
    // upload of a09fa59a3 kept from 2026-11-12, offered as newer than each later deploy's file,
    // put production back on it twice on 2026-11-13, and with it a refusal of agents' messages
    // fixed since (`harness::mail::publish_on`).
    let differing = stored(hub, crate::api::TARGET).filter(|b| !own.as_ref().is_ok_and(|o| o.sha256 == b.sha256));
    let superseded = match &differing {
        Some(b) => superseded(hub, b, crate::api::COMMIT).await.map(|commit| (b.build.clone(), commit)),
        None => None,
    };
    let upload = differing.filter(|_| superseded.is_none());
    let replacement = match (&upload, &release) {
        (Some(b), _) => Some(Replacement { origin: "upload", build: Some(b.build.clone()), version: None }),
        (None, r) if r.newer && own_release_target().is_some() => Some(Replacement { origin: "release", build: None, version: r.latest.clone() }),
        _ => None,
    };
    let sup = supervised();
    s.mode = if sup { "service" } else { "standalone" };
    s.newer = replacement.is_some();
    s.action = (sup && replacement.is_some()).then_some("replace");
    s.note = match (&replacement, sup) {
        (Some(r), true) if r.origin == "upload" => format!(
            "The uploaded build {} is ready. Installing it replaces this server's binary; kiln's supervisor restarts the server into it within seconds.",
            r.build.as_deref().unwrap_or("?")
        ),
        (Some(r), true) => format!(
            "kiln {} is released. Installing it downloads it from GitHub and replaces this server's binary; kiln's supervisor restarts the server into it within seconds.",
            r.version.as_deref().unwrap_or("?")
        ),
        (Some(_), false) => "A newer build is ready, but this server isn't running under its supervisor (`kiln supervise`), so it can't restart itself: replace the binary and restart it the way you started it.".to_owned(),
        (None, _) if release.checked_at == 0 => "Checking GitHub for a newer release…".to_owned(),
        (None, _) if release.error.is_some() => "No newer build here, and GitHub couldn't be asked. Upload a kiln binary for this platform to install it.".to_owned(),
        (None, _) if release.latest.is_none() => "No newer build: no kiln release is published on GitHub yet. Upload a kiln binary for this platform to install it.".to_owned(),
        (None, _) => format!("Up to date: kiln {} is the latest release. Upload a kiln binary for this platform to install another build.", env!("CARGO_PKG_VERSION")),
    };
    if replacement.is_none()
        && let Some((build, commit)) = &superseded
    {
        s.note = format!(
            "Up to date: the build kept here ({build}, of {}) is this server's commit or an older one ({} runs now), so it isn't offered: installing it would put this server back. Upload a kiln binary for this platform to install another build.",
            crate::fleet::short(commit),
            crate::fleet::short(crate::api::COMMIT),
        );
    }
    s.replacement = replacement;
    s
}

/// The commit of `kept`, a binary kept for this server's platform, when it's no newer than the
/// server's commit `own`: the same commit, or one `own` leads to, as the release repository's
/// mirror has them. Such a binary is never offered in the server's place: installing it would
/// put the server back. None when kiln can't tell (it knows no commit for the binary, the server
/// knows none of its own, or the mirror can't place them): an upload is offered as it is.
async fn superseded(hub: &Hub, kept: &Binary, own: &str) -> Option<String> {
    if own.is_empty() {
        return None;
    }
    let commit = kept.sha.clone().or_else(|| crate::fleet::commit_of(hub, &kept.build))?;
    if commit.eq_ignore_ascii_case(own) {
        return Some(commit);
    }
    let repo = crate::fleet::release_repo(hub).await?;
    // The server's own commit fetched when the mirror hasn't it yet (just deployed); every older
    // one comes with it.
    let mirror = crate::gitops::ensure_commit(hub, &repo, own).await.ok()?.to_string_lossy().into_owned();
    crate::fleet::is_ancestor(hub, &mirror, &commit, own).await.then_some(commit)
}

/// Upgrade the server: a rollout restart (Kubernetes) or its binary replaced (supervised).
pub async fn upgrade_server(hub: &Arc<Hub>, action: &str) -> anyhow::Result<Job> {
    if let Some(j) = hub.updates.running_for("server", "server") {
        return Ok(j);
    }
    let info = server(hub, false).await;
    match action {
        "restart" => {
            let (deployment, ns) = kube_identity().ok_or_else(|| anyhow::anyhow!("kiln isn't running in Kubernetes"))?;
            let to = info.image.as_ref().and_then(|i| i.build.clone());
            let job = new_job("server", "server", "restart", Some(info.build.clone()), to);
            let id = job.id.clone();
            hub.updates.insert(job.clone());
            hub.store.audit("admin".into(), "upgrade.server".into(), format!("rollout restart of {ns}/{deployment}")).await;
            hub.updates.say(hub, &id, format!("restarting Deployment {ns}/{deployment}"));
            let res = match crate::kubeapi::KubeApi::discover(&ns) {
                Ok(api) => api.restart_deployment(&deployment).await,
                Err(e) => Err(e),
            };
            match res {
                Ok(()) => hub.updates.finish(
                    hub,
                    &id,
                    Ok("Kubernetes is starting the new pod; this page reconnects when it is up. Terminals and agents on runners keep running.".to_owned()),
                ),
                Err(e) => {
                    let forbidden = e.downcast_ref::<crate::kubeapi::ApiError>().is_some_and(|a| a.code == 403);
                    hub.updates.finish(
                        hub,
                        &id,
                        Err(if forbidden {
                            format!(
                                "kiln's service account may not restart Deployment {deployment}: apply the current kiln chart (its Role allows get and patch on that Deployment). ({e:#})"
                            )
                        } else {
                            format!("{e:#}")
                        }),
                    );
                }
            }
            Ok(hub.updates.job(&id).unwrap_or(job))
        }
        "replace" => {
            anyhow::ensure!(info.mode == "service", "kiln isn't running under its supervisor, so it can't restart into a new binary");
            let r = info.replacement.clone().ok_or_else(|| anyhow::anyhow!("there is no newer kiln binary for {}: upload one first", crate::api::TARGET))?;
            let exe = std::env::current_exe()?;
            let job = new_job("server", "server", "replace", Some(info.build.clone()), r.build.clone());
            let id = job.id.clone();
            hub.updates.insert(job.clone());
            hub.store.audit("admin".into(), "upgrade.server".into(), format!("replace {} ({})", exe.display(), r.origin)).await;
            let h = Arc::clone(hub);
            let id2 = id.clone();
            crate::rt::spawn(async move {
                let res = replace_binary(&h, &id2, &r, exe).await;
                h.updates.finish(
                    &h,
                    &id2,
                    res.map(|()| "installed; kiln's supervisor restarts the server into it within seconds and this page reconnects".to_owned()).map_err(|e| format!("{e:#}")),
                );
            });
            Ok(job)
        }
        other => anyhow::bail!("unknown server action {other:?} (restart or replace)"),
    }
}

async fn replace_binary(hub: &Arc<Hub>, id: &str, r: &Replacement, exe: PathBuf) -> anyhow::Result<()> {
    let u = &hub.updates;
    // Read into a file as it comes, never whole into memory.
    let arrived = if r.origin == "upload" {
        let (b, pieces) = stream_range_checked(hub, crate::api::TARGET, None, None).await.ok_or_else(|| anyhow::anyhow!("the uploaded binary is gone"))?;
        let mut arriving = Arriving::new_async(arriving_dir(hub)).await?;
        while let Ok(piece) = pieces.recv().await {
            let piece = piece.0.map_err(|e| anyhow::anyhow!("reading the uploaded binary failed: {e}"))?;
            arriving = arriving.write_async(piece).await?;
        }
        let arrived = arriving.done_async().await?;
        anyhow::ensure!(arrived.size == b.size && arrived.sha256 == b.sha256, "the uploaded binary didn't read back whole: {} bytes, sha256 {}; kept as {} bytes, {}", arrived.size, arrived.sha256, b.size, b.sha256);
        arrived
    } else {
        let version = r.version.clone().ok_or_else(|| anyhow::anyhow!("no release version"))?;
        let target = own_release_target().ok_or_else(|| anyhow::anyhow!("releases have no build for this platform"))?;
        u.say(hub, id, format!("downloading kiln {version} for {target} from GitHub"));
        download_release(&version, target, &arriving_dir(hub)).await?.ok_or_else(|| anyhow::anyhow!("the v{version} release has no binary for {target}"))?
    };
    let path_chk = arrived.path.clone();
    crate::rt::blocking_in(crate::rt::SHARE_FS, move || verify_executable_file(crate::api::TARGET, &path_chk)).await?.map_err(anyhow::Error::msg)?;
    let build = build_id(&arrived.sha256);
    anyhow::ensure!(build != own_build().await, "that is the build already running");
    u.update(hub, id, |j| j.to_build = Some(build.clone()));
    u.say(hub, id, format!("installing build {build} over {}", exe.display()));
    let build_for_sign = build.clone();
    crate::rt::blocking_in(crate::rt::SHARE_FS, move || {
        crate::install::atomic_replace_binary(&arrived.path, &exe, Some(&build_for_sign))
    })
    .await?
}

// ------------------------------------------------------------------ the runner's side

static UPGRADING: AtomicBool = AtomicBool::new(false);

/// This runner's upgrade under way: [`UPGRADING`] until it's dropped, however the upgrade ends.
struct Upgrading;

impl Upgrading {
    fn start() -> anyhow::Result<Self> {
        anyhow::ensure!(!UPGRADING.swap(true, Ordering::AcqRel), "an upgrade is already running on this runner");
        Ok(Self)
    }
}

impl Drop for Upgrading {
    fn drop(&mut self) {
        UPGRADING.store(false, Ordering::Release);
    }
}

/// Whether this runner is fetching an upgrade now (`crate::doctor` leaves the caches alone meanwhile).
pub fn upgrading() -> bool {
    UPGRADING.load(Ordering::Acquire)
}

/// The downloaded binary and its install's output, in the runner's own directory.
fn upgrade_files(own_dir: &Path) -> (PathBuf, PathBuf) {
    (own_dir.join(if cfg!(windows) { "kiln-upgrade.exe" } else { "kiln-upgrade" }), own_dir.join("kiln-upgrade.log"))
}

/// Remove what an upgrade left behind (a runner that took the new binary in place restarted
/// before it could clean up).
pub fn clean_leftovers(own_dir: &Path) {
    let (bin, _) = upgrade_files(own_dir);
    let _ = std::fs::remove_file(bin);
}

/// What a runner is told to upgrade to ([`ServerMsg::Upgrade`]).
pub struct Order<'a> {
    pub job: &'a str,
    pub path: &'a str,
    pub sha256: &'a str,
    pub size: u64,
}

/// [`ServerMsg::Upgrade`] on a runner: fetch the binary from the server, check it, run its
/// `install --agent --upgrade --service <service>` (beside the installed service, or in place
/// for a runner set up that way), reporting each line of its output. Nothing this runner runs is
/// stopped by it.
pub async fn run_on_runner(http: &crate::http::client::Client, server_url: &str, order: &Order<'_>, own_dir: &Path, service: &str, up: &crate::exec::Uplink) -> anyhow::Result<()> {
    let _upgrading = Upgrading::start()?;
    upgrade_here(http, server_url, order, own_dir, service, up).await
}

#[derive(serde::Serialize, serde::Deserialize, PartialEq, Eq)]
struct PartMeta {
    sha256: String,
    size: u64,
}

fn part_meta_path(bin: &Path) -> PathBuf {
    let mut name = bin.file_name().map(std::ffi::OsStr::to_os_string).unwrap_or_default();
    name.push(".meta");
    bin.with_file_name(name)
}

/// Download the binary `order` names from the server into `bin` with RFC 9110 `Range` + `If-Range`
/// resume, jittered exponential backoff, RFC 6298 RTT-derived chunk stall timeout, off-shard disk
/// writes + SHA-256 hashing on `SHARE_FS`, and static executable header verification.
#[allow(clippy::disallowed_methods)] // (b) jittered exponential retry backoff on transient transport failures
async fn download_verified(http: &crate::http::client::Client, server_url: &str, order: &Order<'_>, bin: &Path, up: &crate::exec::Uplink) -> anyhow::Result<String> {
    let say = |line: String| up.say(AgentMsg::UpgradeLog { job: order.job.to_owned(), line });
    let (path, sha256, size) = (order.path, order.sha256, order.size);
    anyhow::ensure!(path.starts_with("/dl/kiln/") && !path.contains(".."), "refusing to fetch {path}");
    let url = format!("{}{path}", server_url.trim_end_matches('/'));
    let meta_path = part_meta_path(bin);
    let want_meta = PartMeta { sha256: sha256.to_ascii_lowercase(), size };
    let etag_val = format!("\"{}\"", want_meta.sha256);

    // Check whether an existing `.part` file matches this exact target digest + size so we can resume.
    let (bin_p, mp_p, wm_sha, wm_size) = (bin.to_path_buf(), meta_path.clone(), want_meta.sha256.clone(), want_meta.size);
    let mut offset: u64 = crate::rt::blocking_in(crate::rt::SHARE_FS, move || {
        let same = std::fs::read(&mp_p)
            .ok()
            .and_then(|b| serde_json::from_slice::<PartMeta>(&b).ok())
            .is_some_and(|m| m.sha256 == wm_sha && m.size == wm_size);
        if same && let Ok(md) = std::fs::metadata(&bin_p) && md.len() <= wm_size {
            return md.len();
        }
        let _ = std::fs::remove_file(&bin_p);
        let _ = std::fs::remove_file(&mp_p);
        0
    })
    .await?;

    if offset > 0 && offset < size {
        say(format!("resuming {url} from byte {offset} of {size}"));
    } else if offset == 0 {
        say(format!("downloading {url}"));
    }

    let mut rto = ChunkRto::new(Duration::from_millis(250));
    let mut last_err: Option<anyhow::Error> = None;
    const MAX_ATTEMPTS: u32 = 8;
    let mut attempt = 0u32;
    let mut reset_used = false;

    while attempt < MAX_ATTEMPTS {
        if offset == size && size > 0 {
            last_err = None;
            break;
        }
        let req_start = Instant::now();
        let mut req = http.get(&url);
        if offset > 0 {
            req = req.header("range", &format!("bytes={offset}-")).header("if-range", &etag_val);
        }
        let mut resp = match req.followed().send().await {
            Ok(r) => r,
            Err(e) => {
                last_err = Some(e);
                attempt += 1;
                if attempt < MAX_ATTEMPTS {
                    crate::rt::sleep(rto.retry_delay(attempt.saturating_sub(1))).await;
                }
                continue;
            }
        };
        rto.observe(req_start.elapsed());
        let status = resp.status();
        if status == 416 {
            // Range not satisfiable: reset offset to 0 unless we already have all bytes,
            // allowing one clean full retry without silently exiting with `last_err == None`.
            if offset == size {
                last_err = None;
                break;
            }
            offset = 0;
            last_err = Some(anyhow::anyhow!("the server answered 416 for {url}"));
            if !reset_used {
                reset_used = true;
                continue;
            }
            attempt += 1;
            if attempt < MAX_ATTEMPTS {
                crate::rt::sleep(rto.retry_delay(attempt.saturating_sub(1))).await;
            }
            continue;
        }
        if status == 503 || status == 429 || (500..600).contains(&status) {
            last_err = Some(anyhow::anyhow!("the server answered {status} for {url}"));
            attempt += 1;
            if attempt < MAX_ATTEMPTS {
                crate::rt::sleep(rto.retry_delay(attempt.saturating_sub(1))).await;
            }
            continue;
        }
        anyhow::ensure!(resp.is_success(), "the server answered {status} for {url}");

        // Validate server ETag if present (stripping optional weak `W/` prefix; fail-fast on mismatch).
        if let Some(got_etag) = resp.header("etag") {
            let trimmed = normalize_etag(got_etag);
            if trimmed.len() == 64 && !trimmed.eq_ignore_ascii_case(&want_meta.sha256) {
                let (bp, mp) = (bin.to_path_buf(), meta_path.clone());
                let _ = crate::rt::blocking_in(crate::rt::SHARE_FS, move || {
                    let _ = std::fs::remove_file(&bp);
                    let _ = std::fs::remove_file(&mp);
                })
                .await;
                anyhow::bail!("server ETag {trimmed} does not match expected sha256 {}", want_meta.sha256);
            }
        }
        if status == 200 {
            offset = 0;
        } else if status == 206 {
            // Require a valid Content-Range header matching our requested offset (and total size) on every 206.
            let cr_total = resp.header("content-range").and_then(parse_content_range_total);
            if !content_range_matches_offset(&resp, offset) || cr_total.is_some_and(|total| total != size) {
                offset = 0;
                last_err = Some(anyhow::anyhow!("missing or mismatched Content-Range on 206 for {url}"));
                if !reset_used {
                    reset_used = true;
                    continue;
                }
                attempt += 1;
                if attempt < MAX_ATTEMPTS {
                    crate::rt::sleep(rto.retry_delay(attempt.saturating_sub(1))).await;
                }
                continue;
            }
        }

        // Open `.part` and write `.meta` off async shards.
        let (bp, mp, wm_bytes, start_at) = (bin.to_path_buf(), meta_path.clone(), serde_json::to_vec(&want_meta)?, offset);
        let file = Arc::new(
            crate::rt::blocking_in(crate::rt::SHARE_FS, move || -> anyhow::Result<std::fs::File> {
                if let Some(parent) = bp.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&mp, &wm_bytes)?;
                let mut opts = std::fs::OpenOptions::new();
                opts.create(true).write(true);
                if start_at == 0 {
                    opts.truncate(true);
                }
                let f = opts.open(&bp).with_context(|| format!("create {}", bp.display()))?;
                if start_at > 0 {
                    f.set_len(start_at)?;
                }
                Ok(f)
            })
            .await??,
        );

        let mut chunk_err: Option<anyhow::Error> = None;
        loop {
            let chunk_start = Instant::now();
            match crate::rt::timeout(rto.stall_timeout(), resp.chunk()).await {
                Ok(Ok(Some(chunk))) => {
                    rto.observe(chunk_start.elapsed());
                    let len = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
                    if offset.saturating_add(len) > size {
                        let (bp, mp) = (bin.to_path_buf(), meta_path.clone());
                        let _ = crate::rt::blocking_in(crate::rt::SHARE_FS, move || {
                            let _ = std::fs::remove_file(&bp);
                            let _ = std::fs::remove_file(&mp);
                        })
                        .await;
                        anyhow::bail!("the download is larger than announced ({size} bytes)");
                    }
                    let write_at = offset;
                    let f = Arc::clone(&file);
                    let w = crate::rt::blocking_in(crate::rt::SHARE_FS, move || crate::os::write_all_at(&f, &chunk, write_at)).await?;
                    if let Err(e) = w {
                        chunk_err = Some(anyhow::Error::from(e));
                        break;
                    }
                    offset = offset.saturating_add(len);
                }
                Ok(Ok(None)) => break,
                Ok(Err(e)) => {
                    chunk_err = Some(e);
                    break;
                }
                Err(_) => {
                    chunk_err = Some(anyhow::anyhow!("download stalled after {:?} at byte {offset}/{size}", rto.stall_timeout()));
                    break;
                }
            }
        }
        let f_sync = Arc::clone(&file);
        crate::rt::blocking_in(crate::rt::SHARE_FS, move || f_sync.sync_all()).await??;
        drop(file);

        if let Some(e) = chunk_err {
            last_err = Some(e);
            attempt += 1;
            if attempt < MAX_ATTEMPTS {
                say(format!("download interrupted at {offset}/{size} bytes; retrying with Range resume"));
                crate::rt::sleep(rto.retry_delay(attempt.saturating_sub(1))).await;
            }
            continue;
        }
        if offset < size {
            last_err = Some(anyhow::anyhow!("download ended short at {offset}/{size} bytes"));
            attempt += 1;
            if attempt < MAX_ATTEMPTS {
                crate::rt::sleep(rto.retry_delay(attempt.saturating_sub(1))).await;
            }
            continue;
        }
        last_err = None;
        break;
    }

    if let Some(e) = last_err {
        // Keep `.part` intact across transient network drops so the next attempt can resume.
        return Err(e);
    }

    // Off-shard full SHA-256 + exact size + file-backed static executable header verification.
    let (bp, mp) = (bin.to_path_buf(), meta_path.clone());
    let (hash, got, header_check) = crate::rt::blocking_in(crate::rt::SHARE_FS, move || -> anyhow::Result<(String, u64, Result<(), String>)> {
        let (hash, got) = hash_file(&bp)?;
        let header_check = verify_executable_file(crate::api::TARGET, &bp);
        Ok((hash, got, header_check))
    })
    .await??;

    if !hash.eq_ignore_ascii_case(sha256) || got != size {
        let bp = bin.to_path_buf();
        let _ = crate::rt::blocking_in(crate::rt::SHARE_FS, move || {
            let _ = std::fs::remove_file(&bp);
            let _ = std::fs::remove_file(&mp);
        })
        .await;
        anyhow::bail!("the download does not match: sha256 {hash}, {got} bytes; expected {sha256}, {size} bytes");
    }
    if let Err(why) = header_check {
        let bp = bin.to_path_buf();
        let _ = crate::rt::blocking_in(crate::rt::SHARE_FS, move || {
            let _ = std::fs::remove_file(&bp);
            let _ = std::fs::remove_file(&mp);
        })
        .await;
        anyhow::bail!("the downloaded binary failed static executable verification: {why}");
    }
    let bp = bin.to_path_buf();
    let mp_rm = meta_path;
    crate::rt::blocking_in(crate::rt::SHARE_FS, move || {
        let _ = std::fs::remove_file(&mp_rm);
        crate::os::make_executable(&bp)
    })
    .await??;
    let build = build_id(&hash);
    say(format!("verified build {build} ({got} bytes)"));
    Ok(build)
}

/// For a blue/green upgrade (`crate::bluegreen`): the binary `order` names, downloaded, checked and
/// kept under `<state>/versions/<build>/`, where the new build's runner runs from (nothing that
/// runs is replaced). Checks already-staged local hash first to skip redundant 600 MB downloads;
/// on macOS signs the staged `.part` fail-fast BEFORE atomic rename with `macsign::sign_as`.
pub async fn fetch_build(http: &crate::http::client::Client, server_url: &str, order: &Order<'_>, state_dir: &Path, up: &crate::exec::Uplink) -> anyhow::Result<(PathBuf, String)> {
    let _upgrading = Upgrading::start()?;
    let versions = state_dir.join("versions");
    let expected_build = build_id(order.sha256);
    let dir = versions.join(&expected_build);
    let exe = dir.join(if cfg!(windows) { "kiln.exe" } else { "kiln" });

    // Check if the exact target build is already staged and verified locally (skips redundant download).
    let (exe_check, want_sha, want_build, want_size) = (exe.clone(), order.sha256.to_ascii_lowercase(), expected_build.clone(), order.size);
    let already_staged = crate::rt::blocking_in(crate::rt::SHARE_FS, move || -> bool {
        if !exe_check.is_file() {
            return false;
        }
        let Ok((got_sha, got_size)) = hash_file(&exe_check) else { return false };
        if got_sha.eq_ignore_ascii_case(&want_sha) && got_size == want_size && not_whole(&exe_check).is_none() {
            return true;
        }
        // On macOS, a previously signed binary has a different SHA-256 recorded in `.kiln-build`
        // matching `want_build`.
        crate::os::macsign::build_of(&exe_check, &got_sha).is_some_and(|b| b == want_build) && not_whole(&exe_check).is_none()
    })
    .await
    .unwrap_or(false);

    if already_staged {
        up.say(AgentMsg::UpgradeLog { job: order.job.to_owned(), line: format!("build {expected_build} is already staged and verified locally") });
        return Ok((exe, expected_build));
    }

    let v_mk = versions.clone();
    let d_mk = dir.clone();
    crate::rt::blocking_in(crate::rt::SHARE_FS, move || -> anyhow::Result<()> {
        let mut mk = std::fs::DirBuilder::new();
        mk.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut mk, 0o700);
        mk.create(&v_mk)?;
        mk.create(&d_mk)?;
        Ok(())
    })
    .await??;

    // Persistent `.part` named by build so interrupted downloads resume across retries.
    let part = versions.join(format!(".download-{expected_build}.part"));
    let build = download_verified(http, server_url, order, &part, up).await?;
    if let Err(why) = whole_kiln(&part).await {
        let p_rm = part.clone();
        let _ = crate::rt::blocking_in(crate::rt::SHARE_FS, move || std::fs::remove_file(&p_rm)).await;
        anyhow::bail!("the new build isn't a whole kiln, so it isn't taken up: {why}");
    }

    // Fail-fast macOS sign the staged `.part` BEFORE atomic rename into `<state>/versions/<build>/kiln`
    // so an unsigned binary is never visible at `exe`, then touch `<versions>/.latest` so
    // non-recursive macOS kqueue/launchd `WatchPaths` notices the new version.
    let (p_mv, exe_mv, versions_mv, b_sign) = (part.clone(), exe.clone(), versions.clone(), build.clone());
    crate::rt::blocking_in(crate::rt::SHARE_FS, move || -> anyhow::Result<()> {
        let signed = match crate::os::macsign::sign_as(&p_mv) {
            Ok(s) => s,
            Err(e) => {
                let _ = std::fs::remove_file(&p_mv);
                return Err(e).context("couldn't sign the new build with kiln's macOS identity");
            }
        };
        crate::install::rename_into_place(&p_mv, &exe_mv).with_context(|| format!("keep {}", exe_mv.display()))?;
        if signed {
            crate::os::macsign::remember(&exe_mv, &exe_mv, &b_sign).context("couldn't record signed build sidecar")?;
        }
        let _ = std::fs::write(versions_mv.join(".latest"), b_sign.as_bytes());
        Ok(())
    })
    .await??;
    Ok((exe, build))
}

/// Every build kept under `<state>/versions/` but `keep`'s (the one running) and the newest few:
/// removed.
pub fn prune_versions(state_dir: &Path, keep: &str) {
    let Ok(entries) = std::fs::read_dir(state_dir.join("versions")) else { return };
    let mut dirs: Vec<(std::time::SystemTime, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_str().is_some_and(|n| n != keep && !n.starts_with('.')))
        .filter_map(|e| Some((e.metadata().and_then(|m| m.modified()).ok()?, e.path())))
        .collect();
    dirs.sort_by_key(|d| std::cmp::Reverse(d.0));
    // The newest two besides the running one stay: what a rollback goes back to.
    for (_, d) in dirs.into_iter().skip(2) {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[allow(clippy::disallowed_methods)] // (e) a picked settle before it looks again
async fn upgrade_here(http: &crate::http::client::Client, server_url: &str, order: &Order<'_>, own_dir: &Path, service: &str, up: &crate::exec::Uplink) -> anyhow::Result<()> {
    use std::io::{Read as _, Seek as _};
    let say = |line: String| up.say(AgentMsg::UpgradeLog { job: order.job.to_owned(), line });
    let (bin, log_path) = upgrade_files(own_dir);
    download_verified(http, server_url, order, &bin, up).await?;
    // Whole and runnable before it installs itself over this runner: never one that isn't.
    if let Err(why) = whole_kiln(&bin).await {
        let _ = std::fs::remove_file(&bin);
        anyhow::bail!("the new build isn't a whole kiln, so it isn't installed: {why}");
    }
    say(format!("kiln install --agent --upgrade --service {service}"));

    // Its output goes to a file, not a pipe: a runner that takes the binary in place re-executes
    // itself while the install runs, and the install must not die writing to a closed pipe.
    let log = std::fs::File::create(&log_path).with_context(|| format!("create {}", log_path.display()))?;
    let mut cmd = std::process::Command::new(&bin);
    cmd.args(["install", "--agent", "--upgrade", "--service", service]).stdin(std::process::Stdio::null()).stdout(log.try_clone()?).stderr(log);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().with_context(|| format!("run {}", bin.display()))?;
    let started = Instant::now();
    let mut offset = 0u64;
    let mut pending = String::new();
    let status = loop {
        crate::rt::sleep(Duration::from_millis(300)).await;
        let exited = child.try_wait()?;
        if let Ok(mut f) = std::fs::File::open(&log_path)
            && f.seek(std::io::SeekFrom::Start(offset)).is_ok()
        {
            let mut buf = Vec::new();
            if let Ok(n) = f.read_to_end(&mut buf) {
                offset += n as u64;
                pending.push_str(&String::from_utf8_lossy(&buf));
            }
        }
        while let Some(i) = pending.find('\n') {
            let line: String = pending.drain(..=i).collect();
            if !line.trim().is_empty() {
                say(line.trim_end().to_owned());
            }
        }
        if let Some(st) = exited {
            break st;
        }
        if started.elapsed() > INSTALL_TIMEOUT {
            let _ = child.kill();
            let _ = std::fs::remove_file(&bin);
            anyhow::bail!("install --agent --upgrade didn't finish in 15 minutes");
        }
    };
    if !pending.trim().is_empty() {
        say(pending.trim_end().to_owned());
    }
    let _ = std::fs::remove_file(&bin);
    anyhow::ensure!(status.success(), "install --agent --upgrade exited with {status}");
    Ok(())
}

/// The service a runner process belongs to: the one it replaces (a runner set up beside another
/// upgrades in place through that), else its own unit (Linux: from its cgroup; macOS: from the
/// label of the launchd job that started it), else the default.
pub fn runner_service(state_dir: &Path, instance: Option<&str>) -> String {
    if let Some(id) = instance
        && let Ok(b) = std::fs::read(crate::upgrade::instance_dir(state_dir, id).join("replaces.json"))
        && let Ok(r) = serde_json::from_slice::<crate::upgrade::Replaces>(&b)
    {
        return r.unit;
    }
    // launchd names its job here (`io.github.hyper-light.<unit>`); a runner started otherwise
    // (by hand, from a terminal) has "0" or nothing.
    if cfg!(target_os = "macos")
        && let Some(unit) = std::env::var("XPC_SERVICE_NAME").ok().and_then(|l| l.strip_prefix("io.github.hyper-light.").map(str::to_owned))
        && unit.starts_with("kiln")
    {
        return unit;
    }
    #[cfg(target_os = "linux")]
    if let Ok(cg) = std::fs::read_to_string("/proc/self/cgroup")
        && let Some(unit) = cg.lines().filter_map(|l| l.rsplit('/').next()).find_map(|seg| seg.strip_suffix(".service"))
        && unit.starts_with("kiln")
    {
        return unit.to_owned();
    }
    "kiln-agent".to_owned()
}

/// What a runner announces after Hello ([`AgentMsg::Build`]): what this build can do,
/// `CAP_DOCKER` when a container CLI works here (docs/ci.md W13-R01: probed until it answers,
/// waited for 10 s at a time), and `CAP_FIRECRACKER` when it can boot microVMs (W13-R05).
pub async fn runner_build() -> AgentMsg {
    let docker = if crate::rt::blocking(crate::runner::docker::available).await.unwrap_or(false) { crate::proto::CAP_DOCKER } else { 0 };
    #[cfg(target_os = "linux")]
    let microvms = if crate::runner::firecracker::Machine::find().is_some() { crate::proto::CAP_FIRECRACKER } else { 0 };
    #[cfg(not(target_os = "linux"))]
    let microvms = 0;
    // Under a supervisor that can start a new build beside it (`kiln supervise` on Unix).
    let blue_green = if crate::bluegreen::Supervisor::from_env().is_some() { crate::proto::CAP_BLUE_GREEN } else { 0 };
    // Rootless engines are where untrusted legs may run (docs/ci.md W18-R07).
    let rootless = if docker != 0 && crate::rt::blocking(crate::runner::docker::rootless_engine).await.unwrap_or(false) { crate::proto::CAP_DOCKER_ROOTLESS } else { 0 };
    AgentMsg::Build { build: own_build().await, caps: RUNNER_CAPS | docker | microvms | blue_green | rootless }
}

/// What a runner says of itself after its build ([`AgentMsg::Facts`]): for now, the kiln it
/// runs and where its kiln checkout is (`crate::fleet`), when it's one of the fleet (`fleet`); and
/// what its own end of its connection to the server negotiated (`link`, kiln plan
/// 01a1cd8e862e7169a074db3d5fa33f3d, step 34).
pub async fn runner_facts(fleet: bool, link: Option<kiln_ci::facts::Negotiated>) -> AgentMsg {
    let facts = kiln_ci::facts::RunnerFacts {
        os: std::env::consts::OS.to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
        kiln: if fleet { Some(kiln_facts().await) } else { None },
        probed_at: crate::util::now_unix(),
        link,
        ..kiln_ci::facts::RunnerFacts::default()
    };
    AgentMsg::Facts { json: serde_json::to_string(&facts).unwrap_or_default() }
}

/// The kiln this runner runs, and where kiln's source is on its machine.
pub async fn kiln_facts() -> kiln_ci::facts::KilnFacts {
    kiln_ci::facts::KilnFacts {
        commit: crate::api::COMMIT.to_owned(),
        build: own_build().await,
        version: env!("CARGO_PKG_VERSION").to_owned(),
        target: crate::api::TARGET.to_owned(),
        checkout: kiln_checkout().map(|p| p.to_string_lossy().into_owned()),
    }
}

/// A checkout of kiln on this machine: `KILN_SOURCE`, else one of the usual places in the home
/// directory (`crate::fleet::USUAL`).
pub fn kiln_checkout() -> Option<PathBuf> {
    let looks = |p: &Path| p.join("crates/kiln/Cargo.toml").is_file() && p.join("ui/package.json").is_file();
    if let Some(p) = std::env::var_os("KILN_SOURCE").map(PathBuf::from).filter(|p| looks(p)) {
        return Some(p);
    }
    let home = crate::os::home_dir();
    crate::fleet::USUAL.iter().map(|u| home.join(u)).find(|p| looks(p))
}

/// Everything this build's runner can do ([`AgentMsg::Build`]).
pub const RUNNER_CAPS: u32 = CAP_UPGRADE
    | crate::proto::CAP_DOCTOR
    | crate::proto::CAP_UPDATES
    | crate::proto::CAP_FACTS
    | crate::proto::CAP_TAKEOVER
    | crate::proto::CAP_DIRS
    | crate::proto::CAP_TAKEOVER_STOP
    | crate::proto::CAP_SYNC
    | crate::proto::CAP_REPOS
    | crate::proto::CAP_FRONT_DOOR
    | crate::proto::CAP_CI2
    | crate::proto::CAP_ACTIONS
    | crate::proto::CAP_REACH
    | crate::proto::CAP_JOB_TTY
    | crate::proto::CAP_FILES
    | crate::proto::CAP_STREAM
    | crate::proto::CAP_PREVIEW
    | crate::proto::CAP_PORTS
    | crate::proto::CAP_ENGINES
    | crate::proto::CAP_WORKSPACE
    | crate::proto::CAP_POOLS
    | crate::proto::CAP_RECEIVED
    | crate::proto::CAP_UNDEPLOY
    | crate::proto::CAP_CLUSTER
    | crate::proto::CAP_OBSERVE;

/// What an outpost (`kiln outpost`) does ([`AgentMsg::Build`]): a runner's terminals, AI sessions
/// and agents (taking a session over, listing folders), none of its jobs, upgrades, front door,
/// repo copies or reach.
pub const OUTPOST_CAPS: u32 =
    crate::proto::CAP_OUTPOST | crate::proto::CAP_TAKEOVER | crate::proto::CAP_DIRS | crate::proto::CAP_TAKEOVER_STOP | crate::proto::CAP_FILES;

/// An outpost's [`AgentMsg::Build`].
pub async fn outpost_build() -> AgentMsg {
    AgentMsg::Build { build: own_build().await, caps: OUTPOST_CAPS }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An empty build was installed on a Mac (2026-11-21) and its runner never came back: nothing
    /// takes up a kiln that isn't whole. Empty, or as long as one but not its platform's program,
    /// it's refused; this test's own executable (a whole program of this platform, longer than any
    /// floor) passes the reading of its size and header.
    #[test]
    fn an_empty_or_foreign_build_is_never_a_whole_kiln() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let empty = dir.path().join("kiln");
        std::fs::write(&empty, b"")?;
        anyhow::ensure!(not_whole(&empty).is_some_and(|why| why.contains("0 bytes")), "{:?}", not_whole(&empty));
        let foreign = dir.path().join("zeros");
        std::fs::write(&foreign, vec![0u8; usize::try_from(MIN_BINARY)?])?;
        anyhow::ensure!(not_whole(&foreign).is_some_and(|why| why.contains("isn't a")), "{:?}", not_whole(&foreign));
        anyhow::ensure!(not_whole(&dir.path().join("missing")).is_some());
        let me = std::env::current_exe()?;
        anyhow::ensure!(not_whole(&me).is_none(), "{:?}", not_whole(&me));
        Ok(())
    }

    /// An upgrade's progress never waits on a full uplink (adacachy's sat 40 minutes after its
    /// download, its build never started), and the upgrade under way is over once it ends, so the
    /// next one can start.
    #[test]
    fn an_upgrade_neither_waits_on_a_full_uplink_nor_outlives_itself() -> anyhow::Result<()> {
        let (tx, rx) = crate::memory::queue::places(&crate::memory::owners::CHANNELS, 1);
        let up = crate::exec::Uplink(tx);
        let line = |l: &str| AgentMsg::UpgradeLog { job: "j".into(), line: l.into() };
        up.say(line("downloading"));
        up.say(line("verified build"));
        assert_eq!(rx.len(), 1);
        {
            let _u = Upgrading::start()?;
            assert!(upgrading() && Upgrading::start().is_err());
        }
        assert!(!upgrading());
        let _again = Upgrading::start()?;
        Ok(())
    }

    /// A runner upgrade kiln gave up on: the machine got there later.
    fn given_up(blue_green: bool) -> Job {
        let mut j = new_job("runner", "adacachy", "native", Some("1e8fb739442b".into()), Some("493003c712b0".into()));
        j.blue_green = blue_green;
        j.state = JobState::Failed;
        j.error = Some("the new runner didn't report in within 15 minutes; see the runner's log".into());
        j.timed_out = Some("upgrade");
        j
    }

    #[test]
    fn an_upgrade_that_got_there_late_is_upgraded_after_all() {
        let mut j = given_up(false);
        assert!(j.awaits("adacachy", "493003c712b0"), "a job given up on still waits for its build");
        assert!(!j.awaits("adacachy", "another"), "only for its own build");
        assert!(!j.awaits("fedora", "493003c712b0"), "and its own machine");
        j.reached = true;
        assert!(j.through_late(42));
        assert_eq!((j.state, j.error.as_deref(), j.timed_out, j.ended_at), (JobState::Done, None, None, Some(42)));
        assert!(j.log.last().is_some_and(|l| l.starts_with("upgraded after all") && l.contains("15 minutes")), "{:?}", j.log);
        assert!(!j.through_late(43), "once");
        assert!(!j.awaits("adacachy", "493003c712b0"), "done: it waits for nothing");
    }

    #[test]
    fn a_given_up_upgrade_that_arrived_on_a_build_signed_again_is_upgraded_after_all() {
        let mut j = given_up(false);
        j.commit = Some("94f0847a1b2c3d4e5f60718293a4b5c6d7e8f901".into());
        // The Mac signed the build again: it reports another build id, of the same commit.
        assert!(!j.awaits("adacachy", "7c0ffee12345"), "not the build it was handed");
        assert!(arrived_by_commit(&j, Some("7c0ffee12345"), Some("94F0847A1B2C3D4E5F60718293A4B5C6D7E8F901")));
        assert!(!arrived_by_commit(&j, Some("1e8fb739442b"), Some("94f0847a1b2c3d4e5f60718293a4b5c6d7e8f901")), "still the build it ran before");
        j.reached = true;
        assert!(j.through_late(7));
        assert_eq!(j.state, JobState::Done);
    }

    #[test]
    fn a_blue_green_upgrade_needs_its_handover_too() {
        let mut j = given_up(true);
        j.reached = true;
        assert!(!j.through_late(1), "the new build reported in, but the old runner never said it took over");
        assert_eq!(j.state, JobState::Failed);
        j.handed_over = true;
        assert!(j.through_late(2));
        assert_eq!(j.state, JobState::Done);
    }

    #[test]
    fn a_failure_its_machine_never_got_past_stays_failed() {
        let mut j = given_up(false);
        assert!(!j.through_late(1), "nothing reported in");
        let mut running = given_up(false);
        running.state = JobState::Running;
        running.reached = true;
        assert!(!running.through_late(1), "a running job finishes the usual way");
    }

    #[test]
    fn waits_come_from_kiln_toml_and_stay_within_reason() {
        let w = Waits::of(&crate::config::Updates::default());
        assert_eq!((w.upgrade(), w.jobs(), w.build()), (Duration::from_secs(15 * 60), Duration::from_secs(6 * 3600), Duration::from_secs(3600)));
        assert!(w.check().is_ok());
        let odd = Waits { upgrade_minutes: 0, wait_for_jobs_minutes: 1_000_000, build_minutes: 2 };
        assert!(odd.check().is_err_and(|e| e.to_string().contains("upgrade_minutes is 0")), "a change is refused");
        assert_eq!(odd.clamped(), Waits { upgrade_minutes: 1, wait_for_jobs_minutes: 7 * 24 * 60, build_minutes: 5 }, "a kiln.toml is brought within");
        assert!(serde_json::from_str::<Waits>(r#"{"upgrade_minutes": 30, "wait_for_jobs_minutes": 60, "build_minutes": 90, "other": 1}"#).is_err(), "nothing unknown");
    }

    #[test]
    fn waits_read_as_a_person_says_them() {
        let said_of = |m: u64| said(minutes(m));
        assert_eq!([said_of(1), said_of(15), said_of(60), said_of(90), said_of(120), said_of(360)], ["a minute", "15 minutes", "an hour", "90 minutes", "2 hours", "6 hours"]);
    }

    #[test]
    fn runners_announce_every_capability_they_have() -> anyhow::Result<()> {
        use crate::proto::{CAP_DIRS, CAP_FRONT_DOOR, CAP_TAKEOVER, CAP_TAKEOVER_STOP};
        let AgentMsg::Build { caps, build } = crate::rt::block_on(async { Ok(runner_build().await) })? else { anyhow::bail!("runner_build is not a Build") };
        assert!(!build.is_empty());
        for cap in [CAP_UPGRADE, CAP_TAKEOVER, CAP_DIRS, CAP_TAKEOVER_STOP, CAP_FRONT_DOOR] {
            assert_eq!(caps & cap, cap, "capability {cap} is announced");
        }
        Ok(())
    }

    #[test]
    fn only_releases_from_a_tag_or_the_release_branch_are_adopted() {
        let u = crate::config::Updates::default();
        let run = |pipeline: &str, event: &str, branch: &str| crate::store::Run {
            id: "r".into(),
            repo_id: "k".into(),
            repo_name: "hyper-light/kiln".into(),
            number: 1,
            pipeline: pipeline.into(),
            event: event.into(),
            branch: branch.into(),
            sha: "0d21482abcdef".into(),
            message: String::new(),
            author: String::new(),
            status: crate::store::Status::Succeeded,
            created_at: 0,
            started_at: None,
            finished_at: None,
            error: None,
            concurrency_group: None,
        };
        assert!(adopts(&u, &run("release", "manual", "main"), ""));
        assert!(adopts(&u, &run("release", "tag", "v0.2.0"), ""));
        assert!(!adopts(&u, &run("release", "manual", "try-something"), ""));
        assert!(!adopts(&u, &run("ci", "push", "main"), ""));
        let mut other = run("release", "manual", "main");
        other.repo_name = "hyper-light/focal".into();
        assert!(!adopts(&u, &other, ""));
        // A server that knows its commit takes only builds of that commit: none ahead, none behind.
        assert!(adopts(&u, &run("release", "manual", "main"), "0D21482ABCDEF"));
        assert!(!adopts(&u, &run("release", "manual", "main"), "1111111111111"));
        assert!(!adopts(&u, &run("release", "tag", "v0.2.0"), "1111111111111"));
    }

    #[test]
    fn every_other_platform_is_in_step_once_its_binary_is_built_from_the_servers_commit() {
        let others = ["aarch64-apple-darwin", "x86_64-pc-windows-msvc"];
        let built = |target: &str, sha: Option<&str>, origin: &str| Binary {
            target: target.into(),
            sha256: String::new(),
            size: 0,
            origin: origin.into(),
            at: 0,
            build: String::new(),
            run: None,
            sha: sha.map(str::to_owned),
            by: None,
        };
        let c = "a".repeat(40);
        // Nothing kept yet: every platform is behind.
        let none = in_step_of(&others, &[], &c);
        assert_eq!((none.in_step, none.behind.len()), (false, 2));
        // One from an older commit, one uploaded (no commit): both behind.
        let old = in_step_of(&others, &[built(others[0], Some(&"b".repeat(40)), "built"), built(others[1], None, "upload")], &c);
        assert_eq!(old.behind, vec![others[0].to_owned(), others[1].to_owned()]);
        // Both built from it (in any case): in step.
        let now = in_step_of(&others, &[built(others[0], Some(&c), "built"), built(others[1], Some(&c.to_ascii_uppercase()), "built")], &c);
        assert_eq!((now.in_step, now.behind.len(), now.commit.as_deref()), (true, 0, Some(c.as_str())));
        // A server that doesn't know its commit is never in step with one.
        assert!(!in_step_of(&others, &[built(others[0], Some(&c), "built")], "").in_step);
    }

    #[test]
    fn the_servers_commit_is_built_once_waited_for_until_pushed_and_given_up_after_three_failed_builds() {
        let run = |status: crate::store::Status, finished: Option<i64>| crate::store::Run {
            id: String::new(),
            repo_id: String::new(),
            repo_name: "hyper-light/kiln".into(),
            number: 1,
            pipeline: "release".into(),
            event: "manual".into(),
            branch: "main".into(),
            sha: "c".repeat(40),
            message: String::new(),
            author: String::new(),
            status,
            created_at: finished.unwrap_or(0),
            started_at: None,
            finished_at: finished,
            error: None,
            concurrency_group: None,
        };
        use crate::store::Status::{Failed, Running, Succeeded};
        let now = 1_000_000;
        let none = Starts::default();
        assert_eq!(next(&[], &none, now), Next::Build);
        assert_eq!(next(&[run(Running, None)], &none, now), Next::Nothing);
        assert_eq!(next(&[run(Succeeded, Some(now - 10))], &none, now), Next::Nothing);
        assert_eq!(next(&[run(Failed, Some(now - 60))], &none, now), Next::Wait);
        assert_eq!(next(&[run(Failed, Some(now - 3600))], &none, now), Next::Build);
        // A start that failed (the commit wasn't pushed yet) waits 10 minutes, then tries again, for
        // as long as it takes: only builds that ran and failed count.
        assert_eq!(next(&[], &Starts { last: Some(now - 60), ..Starts::default() }, now), Next::Wait);
        assert_eq!(next(&[], &Starts { last: Some(now - 11 * 60), ..Starts::default() }, now), Next::Build);
        assert_eq!(next(&[run(Failed, Some(now - 7200))], &Starts { last: Some(now - 11 * 60), ..Starts::default() }, now), Next::Build);
        let failed3 = [run(Failed, Some(now - 9000)), run(Failed, Some(now - 8000)), run(Failed, Some(now - 7200))];
        assert_eq!(next(&failed3, &none, now), Next::Nothing);
    }

    /// A server just started took a runner's older commit as the newest for a moment (its own not
    /// fetched yet), and kept that commit's binaries over its own: back on its own, its release
    /// run's binaries are kept again (2026-10-20: jupiter waited for a Windows build of 5806c0d
    /// its server had, overwritten by df17c34's).
    #[test]
    fn the_newest_moving_back_keeps_its_binaries_again() {
        let mut starts = Starts { last: Some(5), ..Starts::default() };
        let mut was = String::new();
        starts.moved("5806c0d", &mut was);
        starts.kept.insert("release-597-windows".to_owned());
        starts.moved("5806c0d", &mut was);
        assert!(starts.kept.contains("release-597-windows"), "still the same commit: nothing kept again");
        starts.moved("df17c34", &mut was);
        starts.kept.insert("release-525-windows".to_owned());
        starts.moved("5806c0d", &mut was);
        assert!(starts.kept.is_empty() && starts.last.is_none() && was == "5806c0d", "{starts:?}");
    }

    fn fake_binary_for(target: &str, fill: u8, size: usize) -> Vec<u8> {
        fake_executable_for(target, fill, size)
    }

    #[test]
    fn the_release_pipelines_binaries_are_kept_for_the_other_platforms() -> anyhow::Result<()> {
        crate::rt::block_on(async { release_binaries_are_kept().await })
    }

    async fn release_binaries_are_kept() -> anyhow::Result<()> {
        let hub = crate::hub::tests::scratch_hub().await?;
        let dir = tempfile::tempdir()?;
        let bin_size = usize::try_from(MIN_BINARY)?;
        // A Mac's and Windows' binaries, and the server's own platform's (one of those two on a
        // server that is one).
        const OTHERS: [&str; 2] = ["aarch64-apple-darwin", "x86_64-pc-windows-msvc"];
        let mut entries = vec![
            ("dist/kiln-aarch64-apple-darwin".to_owned(), fake_binary_for("aarch64-apple-darwin", 7, bin_size)),
            ("dist/kiln-x86_64-pc-windows-msvc.exe".to_owned(), fake_binary_for("x86_64-pc-windows-msvc", 7, bin_size)),
        ];
        if !OTHERS.contains(&crate::api::TARGET) {
            entries.push((format!("dist/kiln-{}", crate::api::TARGET), fake_binary_for(crate::api::TARGET, 7, bin_size)));
        }
        entries.push(("dist/SHA256SUMS".to_owned(), b"sums".to_vec()));
        let mut tar = tar::Builder::new(Vec::new());
        for (name, bytes) in entries {
            let mut h = tar::Header::new_gnu();
            h.set_size(bytes.len() as u64);
            h.set_mode(0o755);
            h.set_cksum();
            tar.append_data(&mut h, &name, bytes.as_slice())?;
        }
        let artifacts = dir.path().join("artifacts.tar");
        std::fs::write(&artifacts, tar.into_inner()?)?;
        let run = crate::store::Run {
            id: "r".into(),
            repo_id: "k".into(),
            repo_name: "hyper-light/kiln".into(),
            number: 12,
            pipeline: "release".into(),
            event: "manual".into(),
            branch: "main".into(),
            sha: "0d21482abcdef".into(),
            message: String::new(),
            author: String::new(),
            status: crate::store::Status::Succeeded,
            created_at: 0,
            started_at: None,
            finished_at: None,
            error: None,
            concurrency_group: None,
        };
        // A run of a newer commit than the server's (`crate::fleet`): every platform's, the
        // server's own included.
        let kept = adopt_into(&hub, &artifacts, &run).await?;
        let mut targets: Vec<&str> = kept.iter().map(|b| b.target.as_str()).collect();
        targets.sort_unstable();
        let mut all = vec!["aarch64-apple-darwin", "x86_64-pc-windows-msvc", crate::api::TARGET];
        all.sort_unstable();
        all.dedup();
        assert_eq!(targets, all);
        assert!(kept.iter().all(|b| b.origin == "built" && b.run == Some(12) && b.sha.as_deref() == Some("0d21482abcdef")));
        // Kept in kiln's immutable content-addressed store of bytes, and read back as kept when the server starts again.
        let mac_bin = stored(&hub, "aarch64-apple-darwin").ok_or_else(|| anyhow::anyhow!("mac binary missing"))?;
        let mac = hub.blobs.blobs.head(&content_binary_key("aarch64-apple-darwin", &mac_bin.sha256)).await?;
        assert_eq!((mac.size, mac.etag), (MIN_BINARY, mac_bin.sha256));
        hub.updates.kept.lock().clear();
        hub.updates.retained.lock().clear();
        load(&hub).await;
        assert_eq!(stored(&hub, "aarch64-apple-darwin").map(|b| b.run), Some(Some(12)));
        // A run of the server's own commit: its platform keeps the server's own build.
        if !crate::api::COMMIT.is_empty() {
            let own = crate::store::Run { sha: crate::api::COMMIT.to_owned(), ..run };
            let kept = adopt_into(&hub, &artifacts, &own).await?;
            let mut targets: Vec<&str> = kept.iter().map(|b| b.target.as_str()).collect();
            targets.sort_unstable();
            let others: Vec<&str> = OTHERS.into_iter().filter(|t| *t != crate::api::TARGET).collect();
            assert_eq!(targets, others, "this server's own platform keeps its own build");
        }
        Ok(())
    }

    /// The release repository, as kiln follows it.
    async fn release_repo(hub: &Hub) -> anyhow::Result<crate::store::Repo> {
        hub.store
            .upsert_repo(crate::store::Repo {
                id: crate::util::new_id(),
                name: hub.cfg.updates.release_repo.clone(),
                clone_url: String::new(),
                branches: vec!["main".into()],
                poll_seconds: 0,
                enabled: true,
                created_at: 0,
                last_polled_at: None,
                last_error: None,
                mode: "upstream".into(),
                default_branch: None,
                mirror: None,
            })
            .await
    }

    /// W28 step 3: with kiln's own workflows on the CI engine, release.yaml's legs upload their
    /// `artifacts:` to CI's store, each as `artifacts-<key>`: a leg's binaries are kept as
    /// [`release_binaries_are_kept`] keeps a v1 run's, with its run's number and commit.
    #[test]
    fn an_engine_release_runs_binaries_are_kept_for_the_other_platforms() -> anyhow::Result<()> {
        use std::io::Write as _;
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            let repo = release_repo(&hub).await?;
            // The server's commit when it knows it (it keeps only that commit's), else any.
            let sha = if crate::api::COMMIT.is_empty() { "0d21482abcdef".to_owned() } else { crate::api::COMMIT.to_owned() };
            let new = |id: &str, event: &str, git_ref: &str| crate::ci::runs::NewRun {
                id: id.into(),
                workflow: ".kiln/release.yaml".into(),
                name: "release".into(),
                event: event.into(),
                branch: git_ref.rsplit('/').next().unwrap_or_default().into(),
                sha: sha.clone(),
                trigger: serde_json::json!({ "event": event, "ref": git_ref }),
                trusted: true,
                ..crate::ci::runs::NewRun::default()
            };
            let (number, _) = crate::ci::runs::create(&hub, &repo, new("engine-run", "workflow_dispatch", "refs/heads/main")).await?;
            hub.store
                .call(|c| {
                    Ok(c.execute(
                        "INSERT INTO jobs (id, run_id, key, display, status, conclusion, labels, needs, spec, queued_at, job_id) VALUES ('leg-macos', 'engine-run', 'macos', 'macOS', 'succeeded', 'success', '[]', '[]', '{}', 0, 'macos')",
                        [],
                    )?)
                })
                .await?;
            // What kiln/upload@v1 makes of `artifacts: ["dist/*"]`: a zip of dist's files.
            let dir = tempfile::tempdir()?;
            let zipped = dir.path().join("artifacts.zip");
            let mut z = zip::ZipWriter::new(std::fs::File::create(&zipped)?);
            let bin_size = usize::try_from(MIN_BINARY)?;
            for (name, bytes) in [
                ("kiln-x86_64-pc-windows-msvc.exe", fake_binary_for("x86_64-pc-windows-msvc", 7, bin_size)),
                ("kiln-aarch64-apple-darwin", fake_binary_for("aarch64-apple-darwin", 7, bin_size)),
                ("SHA256SUMS", b"sums".to_vec()),
            ] {
                z.start_file(name, zip::write::SimpleFileOptions::default())?;
                z.write_all(&bytes)?;
            }
            z.finish()?;
            let obj = crate::ci::services::cas::put_file(&hub, &zipped).await?;
            let (object, size) = (obj.digest.clone(), i64::try_from(obj.size)?);
            hub.store
                .call(move |c| {
                    Ok(c.execute(
                        "INSERT INTO ci_artifacts (run_id, leg_id, name, object, size, digest, mime_type, created_at, finalized) VALUES ('engine-run', 'leg-macos', 'artifacts-macos', ?1, ?2, 'sha256:' || ?1, 'application/zip', 0, 1)",
                        rusqlite::params![object, size],
                    )?)
                })
                .await?;
            let run = hub.store.run("engine-run".into()).await?.ok_or_else(|| anyhow::anyhow!("no run"))?;
            hub.adopt_release("leg-macos", &run).await;
            // A server of one of these platforms keeps its own build of its own commit.
            for t in ["aarch64-apple-darwin", "x86_64-pc-windows-msvc"].into_iter().filter(|t| *t != crate::api::TARGET || crate::api::COMMIT.is_empty()) {
                let b = stored(&hub, t).ok_or_else(|| anyhow::anyhow!("{t} wasn't kept"))?;
                assert_eq!((b.origin.as_str(), b.run, b.sha.as_deref(), b.size), ("built", Some(number), Some(sha.as_str()), MIN_BINARY), "{t}");
            }
            assert!(!hub.cfg.data("artifacts").join("legmacos.zip").exists(), "its copy goes once read");
            // The engine's run of a tag is a push of it.
            crate::ci::runs::create(&hub, &repo, new("engine-tag", "push", "refs/tags/v0.3.0")).await?;
            assert!(pushed_tag(&hub, "engine-tag").await && !pushed_tag(&hub, "engine-run").await);
            Ok(())
        })
    }

    /// W28 step 3: `[updates] in_step`'s build of the server's commit, with kiln's own workflows on
    /// the CI engine, is one engine run of release at that commit; asked again while it runs, it's
    /// that run again and nothing more starts.
    #[test]
    fn the_servers_commit_is_built_once_by_the_engine() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub_with(|c| {
                c.ci.enabled = true;
                c.ci.kiln_workflows = true;
            })
            .await?;
            crate::ci::dispatch::spawn(Arc::clone(&hub));
            let repo = release_repo(&hub).await?;
            // The repository as kiln mirrors it: one commit, its release.yaml in the kiln dialect.
            let work = tempfile::tempdir()?;
            let w = work.path().to_owned();
            let mirror = crate::gitops::mirror_path(&hub, &repo.name);
            let sha = crate::rt::blocking(move || -> anyhow::Result<String> {
                let git = |dir: &Path, args: &[&str]| -> anyhow::Result<String> {
                    let o = std::process::Command::new("git")
                        .current_dir(dir)
                        .args(["-c", "user.name=kiln", "-c", "user.email=kiln@localhost", "-c", "commit.gpgsign=false"])
                        .args(args)
                        .env("GIT_CONFIG_GLOBAL", "/dev/null")
                        .env("GIT_CONFIG_NOSYSTEM", "1")
                        .output()?;
                    anyhow::ensure!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
                    Ok(String::from_utf8_lossy(&o.stdout).trim().to_owned())
                };
                std::fs::create_dir_all(w.join(".kiln"))?;
                std::fs::write(
                    w.join(".kiln/release.yaml"),
                    "name: release\non:\n  push: { branches: [main] }\n  manual: true\njobs:\n  linux:\n    runs-on: [baremetal, local]\n    steps:\n      - name: build\n        run: ci/release/build.sh\n    artifacts: [\"dist/*\"]\n",
                )?;
                git(&w, &["init", "--quiet", "--initial-branch=main"])?;
                git(&w, &["add", "."])?;
                git(&w, &["commit", "--quiet", "-m", "release"])?;
                git(&w, &["clone", "--quiet", "--bare", &w.to_string_lossy(), &mirror.to_string_lossy()])?;
                git(&w, &["rev-parse", "HEAD"])
            })
            .await??;
            let run = build_commit(&hub, &repo, &sha).await?;
            assert_eq!((run.pipeline.as_str(), run.sha.as_str(), run.event.as_str(), run.branch.as_str()), ("release", sha.as_str(), "workflow_dispatch", "main"));
            assert!(!run.status.is_terminal(), "no runner takes its legs: it waits");
            let again = build_commit(&hub, &repo, &sha).await?;
            assert_eq!(again.id, run.id, "the run under way is the build");
            let releases = hub.store.runs(Some(repo.id.clone()), 50, None).await?.into_iter().filter(|r| r.pipeline == "release").count();
            assert_eq!(releases, 1, "nothing more started");
            Ok(())
        })
    }

    /// 2026-11-13: an upload of a09fa59a3 kept from the day before was offered as newer than each
    /// later deploy, for differing from it, and Install put production back on it twice. A kept
    /// binary of the server's commit or an older one is superseded, never offered in its place;
    /// a newer one, or one whose commit kiln can't place, is offered as an upload is.
    #[test]
    fn a_kept_build_no_newer_than_the_server_is_never_offered_in_its_place() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            let repo = release_repo(&hub).await?;
            // The release repository as kiln mirrors it: an older commit, then a newer one.
            let work = tempfile::tempdir()?;
            let w = work.path().to_owned();
            let mirror = crate::gitops::mirror_path(&hub, &repo.name);
            let (older, newer) = crate::rt::blocking(move || -> anyhow::Result<(String, String)> {
                let git = |args: &[&str]| -> anyhow::Result<String> {
                    let o = std::process::Command::new("git")
                        .current_dir(&w)
                        .args(["-c", "user.name=kiln", "-c", "user.email=kiln@localhost", "-c", "commit.gpgsign=false"])
                        .args(args)
                        .env("GIT_CONFIG_GLOBAL", "/dev/null")
                        .env("GIT_CONFIG_NOSYSTEM", "1")
                        .output()?;
                    anyhow::ensure!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
                    Ok(String::from_utf8_lossy(&o.stdout).trim().to_owned())
                };
                git(&["init", "--quiet", "--initial-branch=main"])?;
                git(&["commit", "--quiet", "--allow-empty", "-m", "older"])?;
                let older = git(&["rev-parse", "HEAD"])?;
                git(&["commit", "--quiet", "--allow-empty", "-m", "newer"])?;
                let newer = git(&["rev-parse", "HEAD"])?;
                git(&["clone", "--quiet", "--bare", &w.to_string_lossy(), &mirror.to_string_lossy()])?;
                Ok((older, newer))
            })
            .await??;
            let kept = |build: &str, sha: Option<&str>| Binary {
                target: crate::api::TARGET.into(),
                sha256: "ab".repeat(32),
                size: 2 << 20,
                origin: "upload".into(),
                at: 0,
                build: build.into(),
                run: None,
                sha: sha.map(str::to_owned),
                by: None,
            };
            // The upload of 2026-11-12: kept with no commit, which kiln knows by its build alone,
            // as the server and the runners that ran it reported it.
            crate::fleet::remember(&hub, "6708040045e9", crate::api::TARGET, &older);
            let stale = kept("6708040045e9", None);
            assert_eq!(superseded(&hub, &stale, &newer).await, Some(older.clone()), "older than the server's commit: never offered");
            assert_eq!(superseded(&hub, &stale, &older).await, Some(older.clone()), "the server's own commit is no newer");
            assert_eq!(superseded(&hub, &kept("built", Some(&newer)), &older).await, None, "newer than the server's commit: offered");
            assert_eq!(superseded(&hub, &kept("nameless", None), &newer).await, None, "a build kiln knows no commit of: offered, as an upload is");
            assert_eq!(superseded(&hub, &kept("off", Some("0123456789abcdef0123456789abcdef01234567")), &newer).await, None, "a commit the mirror can't place: offered");
            assert_eq!(superseded(&hub, &stale, "").await, None, "a server that knows no commit of its own can't tell");
            Ok(())
        })
    }

    /// CP-T10.1: binaries kept as files (`<data>/binaries`) are taken into the local store where
    /// they lie; one an older kiln kept since (run on the store again: a rollback) replaces the
    /// store's older one, and an older file leaves the store's newer one alone.
    #[test]
    fn binaries_kept_as_files_are_taken_in_and_the_newest_is_kept() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            let local = hub.blobs.local.clone().ok_or_else(|| anyhow::anyhow!("not the local store"))?;
            let (dir, t) = (old_dir(&hub.cfg), crate::api::TARGET);
            std::fs::create_dir_all(&dir)?;
            let bin_size = usize::try_from(MIN_BINARY)?;
            let bin = |n: u8| -> Vec<u8> { fake_binary_for(t, n, bin_size) };
            // As an older kiln keeps one: the binary and what it knows of it, as of `at`.
            let as_files = |bytes: &[u8], at: std::time::SystemTime| -> anyhow::Result<String> {
                let sha256 = crate::util::sha256_hex(bytes);
                let meta = Binary { target: t.into(), sha256: sha256.clone(), size: bytes.len() as u64, origin: "upload".into(), at: 0, build: String::new(), run: None, sha: None, by: None };
                let bin = dir.join(format!("kiln-{t}"));
                std::fs::write(&bin, bytes)?;
                std::fs::write(dir.join(format!("kiln-{t}.json")), serde_json::to_vec(&meta)?)?;
                std::fs::File::options().write(true).open(&bin)?.set_modified(at)?;
                Ok(sha256)
            };
            let now = std::time::SystemTime::now();
            let first = as_files(&bin(1), now - Duration::from_secs(60))?;
            take_in(&hub, &local).await?;
            load(&hub).await;
            assert_eq!(stored(&hub, t).map(|b| b.sha256), Some(first));
            // Replaced here: the files it was taken from go.
            let mut arriving = Arriving::new(&arriving_dir(&hub))?;
            arriving.write(&bin(2))?;
            let uploaded = store(&hub, t, &arriving.done()?, "upload").await?.sha256;
            assert!(!dir.join(format!("kiln-{t}")).exists());
            // Rolled back, the older kiln kept a newer one; started again, it's the one.
            let newer = as_files(&bin(3), now + Duration::from_secs(60))?;
            take_in(&hub, &local).await?;
            load(&hub).await;
            assert_eq!(hub.blobs.blobs.head(&binary_key(t)).await?.etag, newer);
            assert_eq!(stored(&hub, t).map(|b| b.sha256), Some(newer.clone()));
            assert_ne!(uploaded, newer);
            // A file older than what the store keeps changes nothing.
            as_files(&bin(4), now - Duration::from_secs(3600))?;
            take_in(&hub, &local).await?;
            assert_eq!(hub.blobs.blobs.head(&binary_key(t)).await?.etag, newer);
            Ok(())
        })
    }

    #[test]
    fn a_release_binary_cut_short_or_not_a_program_is_never_kept() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = crate::config::Config::default();
        cfg.server.data_dir = dir.path().to_owned();
        let mut mac = vec![0xcf, 0xfa, 0xed, 0xfe];
        mac.resize(2 << 20, 7);
        // Windows' isn't its program; the Mac's is cut short, as an upload that broke off leaves it.
        let mut tar = tar::Builder::new(Vec::new());
        for (name, bytes) in [("dist/kiln-x86_64-pc-windows-msvc.exe", b"not a program".to_vec()), ("dist/kiln-aarch64-apple-darwin", mac)] {
            let mut h = tar::Header::new_gnu();
            h.set_size(bytes.len() as u64);
            h.set_mode(0o755);
            h.set_cksum();
            tar.append_data(&mut h, name, bytes.as_slice())?;
        }
        let mut archive = tar.into_inner()?;
        archive.truncate(archive.len().saturating_sub(1 << 20));
        let artifacts = dir.path().join("artifacts.tar");
        std::fs::write(&artifacts, archive)?;
        let run = crate::store::Run {
            id: "r".into(),
            repo_id: "k".into(),
            repo_name: "hyper-light/kiln".into(),
            number: 13,
            pipeline: "release".into(),
            event: "push".into(),
            branch: "main".into(),
            sha: "0d21482abcdef".into(),
            message: String::new(),
            author: String::new(),
            status: crate::store::Status::Succeeded,
            created_at: 0,
            started_at: None,
            finished_at: None,
            error: None,
            concurrency_group: None,
        };
        crate::rt::block_on(async move {
            let hub = crate::hub::tests::scratch_hub_with(|c| c.server.data_dir = cfg.server.data_dir.clone()).await?;
            let kept = adopt_into(&hub, &artifacts, &run).await?;
            assert!(kept.is_empty(), "{kept:?}");
            for t in ["aarch64-apple-darwin", "x86_64-pc-windows-msvc"] {
                assert!(matches!(hub.blobs.blobs.head(&binary_key(t)).await, Err(kiln_seams::blobs::Refusal::NotFound(_))), "{t} kept");
            }
            Ok(())
        })
    }

    /// CP-T10.1, AC-T10.1.1: a store that can't answer leaves what kiln knows of each binary as it
    /// was, and says not all of it was read; once it answers, every binary it keeps is read.
    #[test]
    fn binaries_are_read_again_once_the_store_answers() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            use kiln_seams::blobs::{Blobs, Put, SimBlobs, SimLimits};
            let sim: Arc<dyn Blobs> = Arc::new(SimBlobs::new(crate::rt::clock(), SimLimits::default()));
            let t = crate::api::TARGET;
            let binary = |bytes: &[u8]| Binary { target: t.into(), sha256: crate::util::sha256_hex(bytes), size: bytes.len() as u64, origin: "upload".into(), at: 0, build: String::new(), run: None, sha: None, by: None };
            let (older, newer) = (binary(b"older"), binary(b"\x7fELF, newer"));
            sim.put(&binary_key(t), b"\x7fELF, newer".to_vec(), Put::default()).await?;
            sim.put(&meta_key(t), serde_json::to_vec(&newer)?, Put::default()).await?;
            let flaky = crate::blobs::tests::Flaky::down(Arc::clone(&sim));
            let kept = Mutex::new(HashMap::from([(t.to_owned(), older.clone())]));
            assert!(!load_into(&flaky, &kept).await, "the store didn't answer");
            assert_eq!(kept.lock().get(t).map(|b| b.sha256.clone()), Some(older.sha256), "what it knew, it knows still");
            flaky.down.store(false, Ordering::Release);
            assert!(load_into(&flaky, &kept).await);
            assert_eq!(kept.lock().get(t).map(|b| b.sha256.clone()), Some(newer.sha256));
            Ok(())
        })
    }

    #[test]
    fn versions_compare_semantically() {
        assert!(newer_than("0.2.0", "0.1.0"));
        assert!(newer_than("0.10.0", "0.9.9"));
        assert!(!newer_than("0.1.0", "0.1.0"));
        assert!(!newer_than("0.1.0-rc1", "0.1.0"));
        assert!(newer_than("0.1.0", "0.1.0-rc1"));
        assert!(!newer_than("0.0.9", "0.1.0"));
    }

    #[test]
    fn deployments_from_pod_names() {
        assert_eq!(deployment_of("kiln-755cd5cb98-29w8b").as_deref(), Some("kiln"));
        assert_eq!(deployment_of("my-kiln-server-5d4f-abcde").as_deref(), Some("my-kiln-server"));
        assert_eq!(deployment_of("kiln"), None);
    }

    #[test]
    fn platforms() {
        assert_eq!(target_for(std::env::consts::OS, std::env::consts::ARCH).as_deref(), Some(crate::api::TARGET), "same platform: this server's own binary");
        assert_eq!(release_target("macos", "aarch64"), Some("aarch64-apple-darwin"));
        assert_eq!(release_target("linux", "x86_64"), Some("x86_64-unknown-linux-musl"));
        assert_eq!(target_for("plan9", "mips"), None);
        assert!(known_target(crate::api::TARGET));
        assert!(!known_target("../../etc/passwd"));
        assert_eq!(release_asset_url("1.2.3", "x86_64-pc-windows-msvc"), format!("{}/v1.2.3/kiln-1.2.3-x86_64-pc-windows-msvc.exe", crate::api::RELEASES));
    }

    #[test]
    fn the_terminal_script_reads_the_same_in_every_shell() {
        for inst8 in ["", "0199a2b3"] {
            let s = terminal_script("job1", &["http://h:7070/dl/kiln/x".to_owned()], "abc123", inst8);
            // `sh -c '<script>'` must reach sh unchanged from sh, bash, zsh and fish.
            assert!(!s.contains('\''), "no single quotes");
            assert!(!s.contains('\\'), "no backslashes");
            assert!(s.starts_with(HIDDEN_MARK));
            assert!(s.contains("install --agent --upgrade --service \"$svc\""));
            assert!(s.contains("abc123"));
            assert_eq!(s.contains("svc=${svc%-0199a2b3}"), !inst8.is_empty());
        }
    }

    #[test]
    fn the_terminal_script_runs() -> anyhow::Result<()> {
        if std::process::Command::new("curl").arg("--version").output().is_err() {
            return Ok(());
        }
        // A fake `kiln` behind a file:// URL stands in for the download: its path with forward
        // slashes (`file:///C:/…` on Windows, whose backslashes the shell would take as escapes).
        let dir = tempfile::tempdir()?;
        let fake = dir.path().join("kiln");
        std::fs::write(&fake, "#!/bin/sh\necho \"fake kiln $*\"\n")?;
        let sha = hex::encode(Sha256::digest(std::fs::read(&fake)?));
        let url = format!("file:///{}", fake.display().to_string().replace('\\', "/").trim_start_matches('/'));
        let script = terminal_script("j", std::slice::from_ref(&url), &sha, "");
        let out = std::process::Command::new("sh").arg("-c").arg(&script).env("TMPDIR", dir.path()).output()?;
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{text}");
        assert!(text.contains("fake kiln install --agent --upgrade --service"), "{text}");
        assert!(text.contains(OK_MARK), "{text}");
        // As a runner's terminal runs it: `sh -c '<script>'` handed to the user's own shell.
        // A shell that can't run `true` isn't there (Windows' WSL `bash.exe` with no distribution).
        for shell in ["sh", "bash", "zsh", "fish"] {
            if !std::process::Command::new(shell).arg("-c").arg("true").output().is_ok_and(|o| o.status.success()) {
                continue;
            }
            let out = std::process::Command::new(shell).arg("-c").arg(format!("sh -c '{script}'")).env("TMPDIR", dir.path()).output()?;
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success() && text.contains(OK_MARK), "{shell}: {text} {}", String::from_utf8_lossy(&out.stderr));
        }
        let bad = terminal_script("j", &[url], "0000", "");
        let out = std::process::Command::new("sh").arg("-c").arg(&bad).env("TMPDIR", dir.path()).output()?;
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(!out.status.success());
        assert!(text.contains(FAIL_MARK) && text.contains("does not match"), "{text}");
        Ok(())
    }

    #[test]
    fn terminal_output_becomes_plain_lines() {
        let mut screen = Screen::default();
        assert_eq!(screen.feed("\x1b[2mhello\x1b[0m\r\nworld\x1b]0;title\x07!\n"), [Shown::Line("hello".into()), Shown::Line("world!".into())]);
        assert_eq!(screen.feed("a\x1b]2;t\x1b\\b\n"), [Shown::Line("ab".into())]);
    }

    #[test]
    fn a_runner_signed_again_on_its_machine_has_arrived_once_it_reports_the_jobs_commit() {
        let to = "31c0bbaf734c4b130b43dcfaec93cc647c1ce536";
        let mut j = new_job("runner", "mac", "native", Some("89cfa54c0577".into()), Some("b8a054982136".into()));
        j.commit = Some(to.into());
        // Still the build it ran before: not yet, whatever commit it says.
        assert!(!arrived_by_commit(&j, Some("89cfa54c0577"), Some(to)));
        // Another build (its machine signed the new one again) of the job's commit: arrived.
        assert!(arrived_by_commit(&j, Some("46a3145906a2"), Some(&to.to_ascii_uppercase())));
        // Another commit, or none known: not.
        assert!(!arrived_by_commit(&j, Some("46a3145906a2"), Some("561a240d637481421c8a402205027de71b100b2e")));
        assert!(!arrived_by_commit(&j, Some("46a3145906a2"), None));
        // A job that doesn't know its commit waits for its build to be reported.
        j.commit = None;
        assert!(!arrived_by_commit(&j, Some("46a3145906a2"), Some(to)));
    }

    #[test]
    fn a_progress_bar_is_one_line_that_keeps_up() {
        // cargo's: drawn, then drawn over (a carriage return), lines it finishes printed above it.
        let mut screen = Screen::default();
        assert_eq!(screen.feed("   Building [=> ] 1/364: a\r"), [Shown::Progress("   Building [=> ] 1/364: a".into())]);
        assert_eq!(screen.feed("   Building [==> ] 2/364: b\r"), [Shown::Progress("   Building [==> ] 2/364: b".into())]);
        assert_eq!(
            screen.feed("\x1b[K   Compiling kiln\n   Building [===> ] 363/364: kiln\r"),
            [Shown::Line("   Compiling kiln".into()), Shown::Progress("   Building [===> ] 363/364: kiln".into())]
        );
        // A line's CR and LF in two reads: the line, once it ends.
        let mut screen = Screen::default();
        assert_eq!(screen.feed("done\r"), [Shown::Progress("done".into())]);
        assert_eq!(screen.feed("\n"), [Shown::Line("done".into())]);
        // In the job's log it's the last line, drawn over in place, and gives way to the next line.
        let mut j = new_job("runner", "m", "build", None, None);
        push_line(&mut j, "Compiling a".into());
        for p in ["Building 1/3", "Building 2/3"] {
            push_line(&mut j, p.into());
            j.progress = true;
        }
        assert_eq!(j.log, ["Compiling a", "Building 2/3"]);
        push_line(&mut j, "Compiling b".into());
        assert_eq!(j.log, ["Compiling a", "Compiling b"]);
    }

    #[test]
    fn job_bookkeeping() {
        let u = Updates::default();
        let j = new_job("runner", "box", "native", None, Some("abc".into()));
        u.insert(j.clone());
        assert_eq!(u.running_for("runner", "box").map(|x| x.id), Some(j.id.clone()));
        assert!(u.running_for("runner", "other").is_none());
        for _ in 0..(KEEP_JOBS + 5) {
            u.insert(new_job("server", "server", "restart", None, None));
        }
        assert_eq!(u.jobs().len(), KEEP_JOBS);
    }

    #[test]
    fn the_image_check_pod_is_not_a_job_pod() -> anyhow::Result<()> {
        let v = check_pod("kiln-image-check-x", "kiln:dev", "IfNotPresent", Some("minikube-m02"), Some("kiln-job"));
        let pod: crate::kubeapi::types::Pod = serde_json::from_value(v.clone())?;
        let labels = pod.metadata.labels.unwrap_or_default();
        // The job-pod reaper deletes everything labelled managed-by=kiln that isn't a job.
        assert!(!labels.contains_key("app.kubernetes.io/managed-by"));
        assert_eq!(labels.get("kiln.dev/role").map(String::as_str), Some("image-check"));
        assert_eq!(CHECK_SELECTOR, "kiln.dev/role=image-check");
        let spec = pod.spec.unwrap_or_default();
        assert_eq!(spec.node_name.as_deref(), Some("minikube-m02"));
        assert_eq!(spec.priority_class_name.as_deref(), Some("kiln-job"));
        assert_eq!(spec.automount_service_account_token, Some(false));
        let c = spec.containers.first().ok_or_else(|| anyhow::anyhow!("no container"))?;
        assert_eq!(c.command.as_deref(), Some(&["sha256sum".to_owned(), "/usr/local/bin/kiln".to_owned()][..]));
        assert!(c.resources.as_ref().and_then(|r| r.requests.as_ref()).is_some_and(|r| r.contains_key("cpu") && r.contains_key("memory")), "the job quota needs requests");
        let none = check_pod("n", "i", "Always", None, None);
        assert!(none.pointer("/spec/nodeName").is_none() && none.pointer("/spec/priorityClassName").is_none());
        Ok(())
    }

    #[test]
    fn job_logs_are_bounded() {
        let mut j = new_job("runner", "box", "native", None, None);
        for i in 0..(KEEP_LINES + 10) {
            push_line(&mut j, i.to_string());
        }
        assert_eq!(j.log.len(), KEEP_LINES);
        assert_eq!(j.log.first().map(String::as_str), Some("10"));
    }

    // ------------------------------------------------------------ this binary, read off the startup path

    /// In a process of its own, every read of its binary held ([`g11_startup_a_server_serves_before_it_reads_its_binary`]).
    const HOLD_READS: &str = "KILN_TEST_HOLD_OWN_READS";
    /// What that process says once its server answered with its binary unread.
    const SERVED: &str = "served, its binary unread";
    /// How long a test build's server may take to answer, on a loaded machine.
    const SERVE_WITHIN: Duration = Duration::from_secs(120);

    static READS_HELD: AtomicBool = AtomicBool::new(false);

    /// A read of this binary waits here while reads are held ([`OwnBinary::read`]): for good, in the process that holds
    /// them, which ends without letting them go.
    pub(super) fn wait_while_reads_held() {
        while READS_HELD.load(Ordering::SeqCst) {
            std::thread::park();
        }
    }

    /// Goal 11, the constrained instance (Ada, 2026-11-07): a server held to 128 MB was killed for memory 8.4 s after it
    /// started, and its start had read its whole binary (270 MB, a release build) to hash it, filling its page cache
    /// with it and faulting its own code back in 4,300 times. Now nothing reads the binary until something asks for
    /// its build, and the server serves without waiting for that. In a process of its own, with every read of its
    /// binary held, a server answers `/readyz` and its binary is still unread; one whose start waits for the hash, as it
    /// did, never answers.
    #[test]
    fn g11_startup_a_server_serves_before_it_reads_its_binary() -> anyhow::Result<()> {
        if std::env::var_os(HOLD_READS).is_some() {
            return serve_with_reads_held();
        }
        let me = "updates::tests::g11_startup_a_server_serves_before_it_reads_its_binary";
        let out = std::process::Command::new(std::env::current_exe()?).args(["--exact", me, "--nocapture", "--test-threads=1"]).env(HOLD_READS, "1").output()?;
        let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        anyhow::ensure!(out.status.success() && said.contains(SERVED), "the server's start, its binary's reads held:\n{said}");
        Ok(())
    }

    fn serve_with_reads_held() -> anyhow::Result<()> {
        READS_HELD.store(true, Ordering::SeqCst);
        let dir = tempfile::tempdir()?;
        let http = std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
        let quic = std::net::UdpSocket::bind("127.0.0.1:0")?.local_addr()?.port();
        let mut cfg = crate::config::Config::default();
        cfg.server.http_addr = format!("127.0.0.1:{http}");
        cfg.server.quic_addr = format!("127.0.0.1:{quic}");
        cfg.server.public_url = format!("http://127.0.0.1:{http}");
        cfg.server.quic_advertise = cfg.server.quic_addr.clone();
        cfg.server.data_dir = dir.path().to_path_buf();
        cfg.server.admin_token_file = None;
        cfg.server.https = false;
        cfg.repos.clear();
        cfg.gitops.orgs.clear();
        cfg.secrets.clear();
        cfg.local_agent.enabled = false;
        cfg.kubernetes.enabled = false;
        cfg.terminal.enabled = false;
        cfg.discovery.enabled = false;
        cfg.discovery.announce = false;
        cfg.discovery.browse = false;
        cfg.discovery.join_requests = false;
        cfg.observe.enabled = false;
        crate::rt::block_on(async move {
            use futures::FutureExt as _;
            let shutdown = crate::rt::Shutdown::new();
            let server = crate::rt::spawn(crate::server::run(cfg, shutdown.clone()));
            let ready = async {
                let client = crate::http::client::Client::public()?;
                let url = format!("http://127.0.0.1:{http}/readyz");
                let began = Instant::now();
                while !client.get(&url).send().await.is_ok_and(|r| r.is_success()) {
                    anyhow::ensure!(began.elapsed() < SERVE_WITHIN, "no answer from /readyz within {SERVE_WITHIN:?}");
                    crate::rt::sleep(Duration::from_millis(20)).await;
                }
                anyhow::Ok(())
            };
            let answered = futures::select! {
                ended = server.fuse() => Err(anyhow::anyhow!("the server ended before it answered: {ended:?}")),
                ready = ready.fuse() => ready,
            };
            let unread = matches!(*own().state.lock(), OwnState::Unasked(_) | OwnState::Reading);
            shutdown.cancel();
            answered?;
            anyhow::ensure!(unread, "the server read its binary before it answered");
            println!("{SERVED}");
            Ok(())
        })
    }

    /// Goal 11, the constrained instance: what asks for this binary waits for one read of it, made on a thread of its
    /// own, however many ask at once and however they ask; the file read is the one opened before anyone asked.
    #[test]
    fn g11_startup_its_binary_is_read_once_for_every_ask() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("kiln");
        let bytes: Vec<u8> = (0..crate::rt::FILE_CHUNK * 3 + 17).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &bytes)?;
        let own: &'static OwnBinary = Box::leak(Box::new(OwnBinary::opening(Ok(path.clone()))));
        anyhow::ensure!(matches!(*own.state.lock(), OwnState::Unasked(Ok(_))), "opened, unread");
        // Another binary at its path now (an upgrade's) isn't the one read.
        std::fs::remove_file(&path)?;
        std::fs::write(&path, b"another build")?;
        let want = Own { sha256: hex::encode(Sha256::digest(&bytes)), size: u64::try_from(bytes.len())?, build: build_id(&hex::encode(Sha256::digest(&bytes))) };
        let asked = crate::rt::block_on(async move { Ok(futures::future::join_all((0..8).map(|_| own.get())).await) })?;
        anyhow::ensure!(asked.iter().all(|a| a.as_ref() == Ok(&want)), "every ask, one read: {asked:?}");
        anyhow::ensure!(own.now().as_ref() == Some(&Ok(want.clone())) && own.get_blocking() == Ok(want), "known, without waiting");
        Ok(())
    }

    /// Goal 11, the constrained instance: hashing a file reads it through without keeping it in the page cache, where a
    /// server held to 128 MB had kept 120 MB of its binary 0.6 s after it started. Before: every page read stayed.
    #[cfg(unix)]
    #[test]
    fn g11_startup_hashing_a_file_leaves_none_of_it_in_the_page_cache() -> anyhow::Result<()> {
        // Beside the test binary: a file system with a page cache (a temporary directory may be in memory).
        let near = std::env::current_exe()?.parent().map(Path::to_path_buf).ok_or_else(|| anyhow::anyhow!("the test binary's directory"))?;
        let dir = tempfile::tempdir_in(near)?;
        let path = dir.path().join("kiln");
        let bytes: Vec<u8> = (0..crate::rt::FILE_CHUNK * 8).map(|i| (i % 253) as u8).collect();
        let file = crate::os::write_uncached(&path, &bytes)?;
        let (before, pages) = crate::os::cached_pages(&file)?;
        anyhow::ensure!(before == 0 && pages > 0, "written out of the cache: {before} of {pages} pages cached");
        let (sha256, size) = hash_file(&path)?;
        anyhow::ensure!(sha256 == hex::encode(Sha256::digest(&bytes)) && size == u64::try_from(bytes.len())?, "its hash and size");
        let (after, _) = crate::os::cached_pages(&file)?;
        anyhow::ensure!(after == 0, "{after} of its {pages} pages left in the page cache by reading it");
        Ok(())
    }

    #[test]
    fn immutable_binary_store_retains_recent_and_active_rollout_builds() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            let target = "x86_64-unknown-linux-musl";
            let bin_size = usize::try_from(MIN_BINARY)?;
            let mut stored_builds = Vec::new();
            for fill in 1u8..=4 {
                let mut arriving = Arriving::new(&arriving_dir(&hub))?;
                arriving.write(&fake_binary_for(target, fill, bin_size))?;
                let b = store(&hub, target, &arriving.done()?, "upload").await?;
                if fill == 1 {
                    // Pin build 1 with an active running rollout job so GC keeps it alongside the 3 newest builds.
                    let job = Job {
                        id: "active-job".into(),
                        kind: "runner",
                        target: "r1".into(),
                        method: "native",
                        state: JobState::Running,
                        started_at: 0,
                        ended_at: None,
                        from_build: None,
                        to_build: Some(b.build.clone()),
                        commit: None,
                        on: None,
                        reached: false,
                        log: Vec::new(),
                        error: None,
                        timed_out: None,
                        progress: false,
                        blue_green: true,
                        handed_over: false,
                        sessions: Vec::new(),
                    };
                    hub.updates.jobs.lock().push_front(job);
                }
                stored_builds.push(b);
            }
            // Build 4 is latest; builds 2, 3, 4 are the 3 recent builds; build 1 is protected by active-job.
            for (idx, b) in stored_builds.iter().enumerate() {
                assert!(stored_build(&hub, target, &b.build).is_some(), "build {} should remain addressable", idx + 1);
                assert!(hub.blobs.blobs.head(&content_binary_key(target, &b.sha256)).await.is_ok(), "blob {} should remain immutable", idx + 1);
            }
            // Once active-job finishes and a 5th build lands, build 1 is evicted while builds 3, 4, 5 stay.
            if let Some(j) = hub.updates.jobs.lock().front_mut() {
                j.state = JobState::Done;
            }
            let mut arriving = Arriving::new(&arriving_dir(&hub))?;
            arriving.write(&fake_binary_for(target, 5, bin_size))?;
            let b5 = store(&hub, target, &arriving.done()?, "upload").await?;
            stored_builds.push(b5);
            let b1 = stored_builds.first().ok_or_else(|| anyhow::anyhow!("missing b1"))?;
            let b2 = stored_builds.get(1).ok_or_else(|| anyhow::anyhow!("missing b2"))?;
            assert!(stored_build(&hub, target, &b1.build).is_none(), "evicted build 1 must be removed");
            assert!(stored_build(&hub, target, &b2.build).is_none(), "evicted build 2 must be removed");
            for b in stored_builds.iter().skip(2) {
                assert!(stored_build(&hub, target, &b.build).is_some(), "recent build {} must remain", b.build);
            }
            Ok(())
        })
    }

    #[test]
    fn static_header_validation_checks_format_and_architecture() -> anyhow::Result<()> {
        assert!(verify_executable_for_target("x86_64-unknown-linux-musl", &fake_binary_for("x86_64-unknown-linux-musl", 0, 256)).is_ok());
        assert!(verify_executable_for_target("aarch64-unknown-linux-musl", &fake_binary_for("aarch64-unknown-linux-musl", 0, 256)).is_ok());
        assert!(verify_executable_for_target("aarch64-apple-darwin", &fake_binary_for("aarch64-apple-darwin", 0, 256)).is_ok());
        assert!(verify_executable_for_target("x86_64-pc-windows-msvc", &fake_binary_for("x86_64-pc-windows-msvc", 0, 256)).is_ok());
        assert!(verify_executable_for_target("aarch64-pc-windows-msvc", &fake_binary_for("aarch64-pc-windows-msvc", 0, 256)).is_ok());
        // Cross-arch / wrong-OS mismatches must fail fast statically.
        assert!(verify_executable_for_target("x86_64-unknown-linux-musl", &fake_binary_for("aarch64-unknown-linux-musl", 0, 256)).is_err());
        assert!(verify_executable_for_target("aarch64-apple-darwin", &fake_binary_for("x86_64-unknown-linux-musl", 0, 256)).is_err());
        assert!(verify_executable_for_target("x86_64-pc-windows-msvc", &fake_binary_for("aarch64-pc-windows-msvc", 0, 256)).is_err());
        assert!(verify_executable_for_target("x86_64-pc-windows-msvc", b"not an executable").is_err());

        // Strict truncated header rejection (P1-6): never accept magic-only headers!
        assert!(verify_executable_for_target("x86_64-unknown-linux-musl", b"\x7fELF").is_err());
        assert!(verify_executable_for_target("aarch64-apple-darwin", &[0xcf, 0xfa, 0xed, 0xfe]).is_err());
        assert!(verify_executable_for_target("x86_64-pc-windows-msvc", b"MZ\0\0").is_err());

        // Universal Mach-O: FAT_MAGIC (BE 20B), FAT_CIGAM (LE 20B), FAT_MAGIC_64 (BE 32B), FAT_CIGAM_64 (LE 32B).
        let fat_zero = [0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 0];
        assert!(verify_executable_for_target("aarch64-apple-darwin", &fat_zero).is_err(), "nfat == 0 must fail");
        let fat_trunc = [0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 2]; // claims 2 slices without table bytes
        assert!(verify_executable_for_target("aarch64-apple-darwin", &fat_trunc).is_err(), "truncated fat table must fail");

        let mut fat64_be = Vec::with_capacity(8 + 32);
        fat64_be.extend_from_slice(&[0xca, 0xfe, 0xba, 0xbf]); // FAT_MAGIC_64
        fat64_be.extend_from_slice(&1u32.to_be_bytes());
        fat64_be.extend_from_slice(&0x0100_000cu32.to_be_bytes()); // CPU_TYPE_ARM64
        fat64_be.resize(8 + 32, 0);
        assert!(verify_executable_for_target("aarch64-apple-darwin", &fat64_be).is_ok());
        assert!(verify_executable_for_target("x86_64-apple-darwin", &fat64_be).is_err());

        let mut fat64_le = Vec::with_capacity(8 + 32);
        fat64_le.extend_from_slice(&[0xbf, 0xba, 0xfe, 0xca]); // FAT_CIGAM_64
        fat64_le.extend_from_slice(&1u32.to_le_bytes());
        fat64_le.extend_from_slice(&0x0100_000cu32.to_le_bytes());
        fat64_le.resize(8 + 32, 0);
        assert!(verify_executable_for_target("aarch64-apple-darwin", &fat64_le).is_ok());
        assert!(verify_executable_for_target("x86_64-apple-darwin", &fat64_le).is_err());

        let mut fat32_le = Vec::with_capacity(8 + 20);
        fat32_le.extend_from_slice(&[0xbe, 0xba, 0xfe, 0xca]); // FAT_CIGAM
        fat32_le.extend_from_slice(&1u32.to_le_bytes());
        fat32_le.extend_from_slice(&0x0100_0007u32.to_le_bytes()); // CPU_TYPE_X86_64
        fat32_le.resize(8 + 20, 0);
        assert!(verify_executable_for_target("x86_64-apple-darwin", &fat32_le).is_ok());
        assert!(verify_executable_for_target("aarch64-apple-darwin", &fat32_le).is_err());

        // PE OOB e_lfanew rejection + file-backed high-offset e_lfanew validation.
        let mut pe_oob = vec![0u8; 128];
        if let Some(s) = pe_oob.get_mut(..2) {
            s.copy_from_slice(b"MZ");
        }
        if let Some(s) = pe_oob.get_mut(60..64) {
            s.copy_from_slice(&9999u32.to_le_bytes());
        }
        assert!(verify_executable_for_target("x86_64-pc-windows-msvc", &pe_oob).is_err());
        let dir = tempfile::tempdir()?;
        let oob_path = dir.path().join("oob.exe");
        std::fs::write(&oob_path, &pe_oob)?;
        assert!(verify_executable_file("x86_64-pc-windows-msvc", &oob_path).is_err());

        let mut pe_far = vec![0u8; HEADER_INSPECT + 128];
        if let Some(s) = pe_far.get_mut(..2) {
            s.copy_from_slice(b"MZ");
        }
        let far_off = u32::try_from(HEADER_INSPECT + 32)?;
        if let Some(s) = pe_far.get_mut(60..64) {
            s.copy_from_slice(&far_off.to_le_bytes());
        }
        let start = usize::try_from(far_off)?;
        if let Some(s) = pe_far.get_mut(start..start + 4) {
            s.copy_from_slice(b"PE\0\0");
        }
        if let Some(s) = pe_far.get_mut(start + 4..start + 6) {
            s.copy_from_slice(&0x8664u16.to_le_bytes());
        }
        let far_path = dir.path().join("far.exe");
        std::fs::write(&far_path, &pe_far)?;
        assert!(verify_executable_file("x86_64-pc-windows-msvc", &far_path).is_ok());
        assert!(verify_executable_file("aarch64-pc-windows-msvc", &far_path).is_err());

        // Weak ETag normalization and `If-Range` weak-validator detection (RFC 9110 §13.1.5).
        let sha = "a".repeat(64);
        assert_eq!(normalize_etag(&format!("W/\"{sha}\"")), sha);
        assert_eq!(normalize_etag(&format!("w/\"{sha}\"")), sha);
        assert_eq!(normalize_etag(&format!("\"{sha}\"")), sha);
        assert!(is_weak_etag(&format!("W/\"{sha}\"")));
        assert!(is_weak_etag(&format!("w/\"{sha}\"")));
        assert!(!is_weak_etag(&format!("\"{sha}\"")));
        assert_eq!(parse_content_range_total("bytes 100-199/200"), Some(200));
        assert_eq!(parse_content_range_total("bytes 100-199/*"), None);

        // `executable()` accepts all Mach-O thin/universal LE/BE magics matching `verify_executable_for_target`.
        assert!(executable(&[0xfe, 0xed, 0xfa, 0xcf, 0, 0, 0, 0])); // MH_CIGAM_64
        assert!(executable(&[0xbe, 0xba, 0xfe, 0xca, 0, 0, 0, 0])); // FAT_CIGAM
        assert!(executable(&[0xca, 0xfe, 0xba, 0xbf, 0, 0, 0, 0])); // FAT_MAGIC_64
        assert!(executable(&[0xbf, 0xba, 0xfe, 0xca, 0, 0, 0, 0])); // FAT_CIGAM_64
        Ok(())
    }

    #[test]
    fn binaries_and_load_into_all_never_deadlock_concurrently() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            let target = "aarch64-unknown-linux-musl";
            let mut arriving = Arriving::new(&arriving_dir(&hub))?;
            arriving.write(&fake_binary_for(target, 7, usize::try_from(MIN_BINARY)? + 64))?;
            let _ = store(&hub, target, &arriving.done()?, "upload").await?;

            // Hammer `binaries()` on OS threads concurrently with `load_into_all` to prove strict
            // `kept -> retained` lock ordering has zero AB-BA deadlock.
            let stop = Arc::new(AtomicBool::new(false));
            let mut readers = Vec::new();
            for _ in 0..4 {
                let h = Arc::clone(&hub);
                let s = Arc::clone(&stop);
                readers.push(std::thread::spawn(move || {
                    let mut seen = 0usize;
                    while !s.load(Ordering::Acquire) {
                        seen += binaries(&h).len();
                    }
                    seen
                }));
            }
            for _ in 0..50 {
                let ok = load_into_all(hub.blobs.blobs.as_ref(), &hub.updates.kept, &hub.updates.retained).await;
                assert!(ok);
            }
            stop.store(true, Ordering::Release);
            for r in readers {
                let _ = r.join().map_err(|_| anyhow::anyhow!("reader thread panicked"))?;
            }
            Ok(())
        })
    }

    #[test]
    fn keep_migrates_or_preserves_legacy_key_so_retained_builds_never_404() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            let target = "aarch64-unknown-linux-musl";
            let size = usize::try_from(MIN_BINARY)? + 64;
            let legacy_bytes = fake_binary_for(target, 1, size);
            let legacy_sha = crate::util::sha256_hex(&legacy_bytes);
            let legacy_key = binary_key(target);
            hub.blobs.blobs.put(&legacy_key, legacy_bytes, kiln_seams::blobs::Put { sha256: Some(legacy_sha.clone()), ..Default::default() }).await.map_err(anyhow::Error::msg)?;
            let legacy_meta = Binary {
                target: target.to_owned(),
                build: build_id(&legacy_sha),
                sha256: legacy_sha.clone(),
                size: u64::try_from(size)?,
                origin: "legacy".to_owned(),
                at: 1,
                run: None,
                sha: None,
                by: None,
            };
            hub.updates.retained.lock().insert(target.to_owned(), vec![legacy_meta.clone()]);

            // Storing a newer content-addressed build migrates the retained legacy build to its
            // immutable `content_binary_key` BEFORE retiring `binary_key(target)` so it stays addressable.
            let mut arriving = Arriving::new(&arriving_dir(&hub))?;
            arriving.write(&fake_binary_for(target, 2, size))?;
            let _ = store(&hub, target, &arriving.done()?, "upload").await?;
            assert!(
                hub.blobs.blobs.head(&content_binary_key(target, &legacy_sha)).await.is_ok(),
                "retained legacy build must exist at immutable content_binary_key after retirement of legacy key"
            );
            assert!(stored_build(&hub, target, &legacy_meta.build).is_some());

            // And if a retained entry has NO backing blob at its content_binary_key (nor matching legacy),
            // `keep()` must NOT delete a live `binary_key(target)`!
            let orphan = Binary {
                target: target.to_owned(),
                build: "deadbeef0000".into(),
                sha256: "f".repeat(64),
                size: u64::try_from(size)?,
                origin: "legacy".to_owned(),
                at: 2,
                run: None,
                sha: None,
                by: None,
            };
            hub.blobs.blobs.put(&legacy_key, fake_binary_for(target, 9, size), kiln_seams::blobs::Put::default()).await.map_err(anyhow::Error::msg)?;
            hub.updates.retained.lock().entry(target.to_owned()).or_default().insert(0, orphan);
            let mut arriving2 = Arriving::new(&arriving_dir(&hub))?;
            arriving2.write(&fake_binary_for(target, 3, size))?;
            let _ = store(&hub, target, &arriving2.done()?, "upload").await?;
            assert!(hub.blobs.blobs.head(&legacy_key).await.is_ok(), "legacy key must NOT be deleted when a retained build lacks its content_binary_key");
            Ok(())
        })
    }

    /// Redteam-R3 (P4): `download_release_from` cleans up its `.part` file on EVERY error path
    /// (invalid binary header, sha256 mismatch, 404, early `?` drop) via `PartGuard`, and retains
    /// the verified `.part` only when disarmed on `Ok(Some(_))`.
    #[test]
    fn download_release_part_guard_cleans_up_on_errors_and_keeps_on_success() -> anyhow::Result<()> {
        use std::io::{Read as _, Write as _};

        // 1. Direct RAII guard checks (armed drop removes; disarmed drop preserves).
        let dir = tempfile::tempdir()?;
        let armed = dir.path().join("armed.part");
        let disarmed = dir.path().join("disarmed.part");
        std::fs::write(&armed, b"partial")?;
        std::fs::write(&disarmed, b"complete")?;
        {
            let _g1 = PartGuard::new(armed.clone());
            let mut g2 = PartGuard::new(disarmed.clone());
            g2.disarm();
        }
        assert!(!armed.exists(), "armed PartGuard must remove .part file on drop");
        assert!(disarmed.exists(), "disarmed PartGuard must preserve verified .part file");
        let _ = std::fs::remove_file(&disarmed);

        // 2. End-to-end `download_release_from` checks against a local HTTP stub.
        let target = "x86_64-unknown-linux-musl";
        let valid_bin = fake_binary_for(target, 7, usize::try_from(MIN_BINARY)?);
        let valid_sha = hex::encode(Sha256::digest(&valid_bin));
        let invalid_bin = b"not an executable header".to_vec();

        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let responses: Vec<(&'static str, Vec<u8>)> = vec![
            ("200 OK", invalid_bin),
            ("200 OK", valid_bin.clone()),
            ("404 Not Found", Vec::new()),
            ("200 OK", valid_bin),
        ];
        let server = std::thread::spawn(move || {
            for (status, body) in responses {
                let Ok((mut stream, _)) = listener.accept() else { break };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut req = [0u8; 2048];
                let _ = stream.read(&mut req);
                let head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            }
        });

        let part_files = |d: &Path| -> Vec<PathBuf> {
            std::fs::read_dir(d)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|e| e == "part"))
                .collect()
        };

        let result = crate::rt::block_on(async move {
            let client = crate::http::client::Client::public()?;
            let url = format!("http://127.0.0.1:{port}/kiln");
            let staging = dir.path().join("staging");

            // Case A: executable header verification fails -> Err and zero .part files left.
            let res_bad = download_release_from(&client, &url, None, target, &staging).await;
            assert!(res_bad.is_err(), "invalid binary must fail verification");
            assert!(part_files(&staging).is_empty(), "verification error left orphan .part files: {:?}", part_files(&staging));

            // Case B: sha256 mismatch -> Err and zero .part files left.
            let res_sha = download_release_from(&client, &url, Some("0".repeat(64)), target, &staging).await;
            assert!(res_sha.is_err(), "mismatched sha256 must fail");
            assert!(part_files(&staging).is_empty(), "sha256 mismatch left orphan .part files: {:?}", part_files(&staging));

            // Case C: 404 -> Ok(None) and zero .part files left.
            let res_404 = download_release_from(&client, &url, None, target, &staging).await?;
            assert!(res_404.is_none());
            assert!(part_files(&staging).is_empty(), "404 left orphan .part files: {:?}", part_files(&staging));

            // Case D: valid binary + matching sha256 -> Ok(Some(arrived)) and file retained.
            let arrived = download_release_from(&client, &url, Some(valid_sha.clone()), target, &staging)
                .await?
                .ok_or_else(|| anyhow::anyhow!("expected Ok(Some(arrived))"))?;
            assert_eq!(arrived.sha256, valid_sha);
            assert!(arrived.path.exists(), "verified download must disarm PartGuard and retain file");
            Ok(())
        });
        let _ = server.join();
        result
    }
}
