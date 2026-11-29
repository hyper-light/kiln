//! Antigravity's usage limits, read from Google as t3code reads them (agy-t3code A52-A56, A28,
//! A66, W8). `kiln_ci::agy::quota` decides each step of a read; this is its edge: agy's token from
//! the account's profile or the OS keyring, the requests through kiln's HTTP client with their own
//! head, and one read at a time per profile, its result kept for the sessions that ask (A55).

use std::collections::HashMap;
use std::sync::LazyLock;

use kiln_ci::agy::quota::{Call, Google, Limits, READ_TIMEOUT, REQUEST_TIMEOUT, Read, Reads, Spans, Step, Window};
use kiln_ci::agy::{Arch, Method, Os};
use parking_lot::Mutex;

use super::core::{Core, Effect};
use super::model::{Known, Limit, account_id, window_words};

/// The job a read's result comes back to its session under (`run_done`), and how often the account's limits had gone
/// as it was read ([`lands`]).
pub const JOB: &str = "agy-limits";

/// Maximum bytes accepted from a single Google userinfo/quota JSON response (raw or decoded):
/// quota summaries and model lists are small JSON payloads (kilobytes), bounded at 4 MiB to guard
/// against unbounded HTTP bodies and gzip/deflate decompression bombs.
const MAX_QUOTA_BYTES: usize = 4 * 1024 * 1024;

/// Each profile's reads in this process.
static READS: LazyLock<Mutex<HashMap<String, Shared>>> = LazyLock::new(Default::default);

#[derive(Default)]
struct Shared {
    reads: Reads,
    /// The sessions waiting on the read under way.
    waiting: Vec<futures::channel::oneshot::Sender<Given>>,
    /// Stops the read under way.
    stop: Option<futures::future::AbortHandle>,
}

/// A read's result, and [`Reads::dropped`] as it was given.
type Given = (Limits, u64);

/// Asks for the account's limits where its sign-in has some (A52, A55): `fresh` reads them anew (a
/// pause's check), else a good result kept will do (a session starting, PROV:459). False where
/// there are none to read.
pub fn ask(core: &mut Core, method: Option<Method>, fresh: bool) -> bool {
    let Some(method) = method.filter(|m| Google::of(*m).is_some()) else { return false };
    core.effects.push(Effect::AgyLimits { method: method.id().to_owned(), fresh });
    true
}

/// A read's result (`Effect::AgyLimits`'s output) as the session's limits: its windows in kiln's
/// terms, or none, the limits then unsupported.
pub fn landed(core: &mut Core, method: Method, output: &str) {
    match serde_json::from_str::<Limits>(output) {
        Ok(Limits::Read { windows, account, .. }) => {
            let account = account_id("antigravity", method.id(), Some(account.as_str()));
            core.state.limits = windows.into_iter().map(|w| limit(w, &account)).collect();
            core.state.inventory.limits = Known::Ready;
        }
        Ok(Limits::Unavailable { .. }) | Err(_) => clear(core),
    }
    core.touch_state();
}

/// The session has no limits to show: none were read, or the account they were of has gone (A30).
pub fn clear(core: &mut Core) {
    core.state.limits.clear();
    core.state.inventory.limits = Known::Unsupported;
    core.touch_state();
}

/// Whether `job` is one of these reads', and if so whether its result is still the account's: its limits haven't gone
/// since it was read (A30; AntigravityProvider.test.ts:800-824). Reads `READS` for `profile_dir` when supplied,
/// else this machine's Antigravity profile. Empty `Some("")` profile paths are explicitly rejected.
pub fn lands_in(profile_dir: Option<&str>, job: &str) -> Option<bool> {
    if profile_dir.is_some_and(|p| p.trim().is_empty()) {
        return job.strip_prefix(JOB).map(|_| false);
    }
    let key = profile_dir.map_or_else(profile, str::to_owned);
    lands_at(job, READS.lock().get(&key).map_or(0, |shared| shared.reads.dropped()))
}

/// [`lands_in`] for this machine's Antigravity profile.
pub fn lands(job: &str) -> Option<bool> {
    lands_in(None, job)
}

fn lands_at(job: &str, dropped: u64) -> Option<bool> {
    let read_at = job.strip_prefix(JOB)?.strip_prefix(':').and_then(|at| at.parse::<u64>().ok());
    Some(read_at.is_none_or(|at| at == dropped))
}

fn limit(w: Window, account: &str) -> Limit {
    Limit { id: w.id, label: w.label, used_percent: Some(w.used_percent), resets_at: w.resets_at, window: w.minutes.map(window_words), account: Some(account.to_owned()), ..Limit::default() }
}

/// The read `Effect::AgyLimits` asks for, off the event loop: its result as [`landed`] takes it, and the job it comes
/// back under.
pub async fn answer(method: &str, fresh: bool) -> (String, String) {
    answer_in(None, method, fresh).await
}

/// [`answer`], reading from `profile_dir` (for isolated microVM sessions) when supplied, else this
/// machine's Antigravity profile. Isolated reads never access the host OS keyring, and empty
/// `Some("")` profile paths are rejected without touching host files or the host keyring.
pub async fn answer_in(profile_dir: Option<&str>, method: &str, fresh: bool) -> (String, String) {
    if profile_dir.is_some_and(|p| p.trim().is_empty()) {
        let found = Limits::failed(crate::util::now_ms());
        return (format!("{JOB}:0"), serde_json::to_string(&found).unwrap_or_default());
    }
    let allow_host_keyring = profile_dir.is_none();
    let profile_path = profile_dir.map_or_else(profile, str::to_owned);
    let (found, dropped) = match Method::parse(method).and_then(Google::of) {
        Some(google) => limits_in(&profile_path, google, fresh, allow_host_keyring).await,
        None => (Limits::failed(crate::util::now_ms()), 0),
    };
    (format!("{JOB}:{dropped}"), serde_json::to_string(&found).unwrap_or_default())
}

/// The account's profile: agy's `GEMINI_HOME` under kiln's state folder (A3), as the launch gives it.
pub fn profile() -> String {
    let state = crate::os::state_home().join("kiln");
    kiln_ci::agy::Profile::of(os(), &state.to_string_lossy(), kiln_ci::agy::ACCOUNT).dir
}

/// The limits of `google`'s account from the profile at `profile` (A55): the read under way's, or a
/// new read's; without `fresh`, a good result kept will do. Each read is run by the session that
/// began it, and one a sign-in or sign-out stopped is followed by another.
pub async fn limits(profile: &str, google: Google, fresh: bool) -> Given {
    limits_in(profile, google, fresh, true).await
}

async fn limits_in(profile: &str, google: Google, fresh: bool, allow_host_keyring: bool) -> Given {
    let answer = {
        let mut all = READS.lock();
        let shared = all.entry(profile.to_owned()).or_default();
        if !fresh && let Some(good) = shared.reads.good() {
            return (good.clone(), shared.reads.dropped());
        }
        let (tx, rx) = futures::channel::oneshot::channel();
        shared.waiting.push(tx);
        rx
    };
    loop {
        let (reading, stop) = futures::future::abortable(read(profile, google, allow_host_keyring));
        let ticket = {
            let mut all = READS.lock();
            let Some(shared) = all.get_mut(profile) else { break };
            let ticket = shared.reads.begin();
            if ticket.is_some() {
                shared.stop = Some(stop);
            }
            ticket
        };
        let Some(ticket) = ticket else { break };
        let ended = match crate::rt::timeout(READ_TIMEOUT, reading).await {
            Ok(Ok(found)) => found,
            Ok(Err(_)) | Err(_) => Limits::failed(crate::util::now_ms()),
        };
        let mut all = READS.lock();
        let Some(shared) = all.get_mut(profile) else { break };
        if let Some(kept) = shared.reads.end(ticket, ended) {
            let given = (kept.clone(), shared.reads.dropped());
            shared.stop = None;
            for waiting in shared.waiting.drain(..) {
                let _ = waiting.send(given.clone());
            }
            break;
        }
    }
    answer.await.unwrap_or_else(|_| (Limits::failed(crate::util::now_ms()), 0))
}

/// A sign-in or sign-out of the account at `profile`, or agy asking for one (A55; PROV:300-303,
/// 507-531, 573-591): the read under way stops and what's kept goes, so another account's limits
/// never land. Sessions waiting get the next read's.
pub fn interrupt(profile: &str) {
    if profile.trim().is_empty() {
        return;
    }
    if let Some(shared) = READS.lock().get_mut(profile) {
        shared.reads.interrupt();
        if let Some(stop) = shared.stop.take() {
            stop.abort();
        }
    }
}

/// One read (LIM:350-484), each step as `kiln_ci::agy::quota::Read` says.
async fn read(profile: &str, google: Google, allow_host_keyring: bool) -> Limits {
    read_with(profile, google, allow_host_keyring, keyring).await
}

async fn read_with(profile: &str, google: Google, allow_host_keyring: bool, read_keyring: fn() -> anyhow::Result<Option<Vec<u8>>>) -> Limits {
    let now = crate::util::now_ms;
    let Some(arch) = arch() else { return Limits::failed(now()) };
    let user_agent = kiln_ci::agy::http::user_agent(env!("CARGO_PKG_VERSION"), os(), arch);
    let Ok(client) = crate::http::client::Client::public() else { return Limits::failed(now()) };
    let (mut read, mut step) = Read::start(os(), profile, google, spans(), now());
    loop {
        step = match step {
            Step::Done(limits) => return limits,
            Step::File(path) => match crate::rt::blocking(move || token_file(&path)).await {
                Ok(Ok(text)) => read.file(text, now()),
                _ => return Limits::failed(now()),
            },
            Step::Keyring if !allow_host_keyring => read.keyring(None, now()),
            Step::Keyring => match crate::rt::blocking(read_keyring).await {
                Ok(Ok(secret)) => read.keyring(secret, now()),
                _ => return Limits::failed(now()),
            },
            Step::Send(calls) => {
                let answers = futures::future::join_all(calls.iter().map(|call| send(&client, call, &user_agent))).await;
                read.answers(&answers, now())
            }
        };
    }
}

/// One request: its own head in A56's order, no redirect followed (A53), and the body of a 2xx
/// answer within its time, decoded as `fetch` decodes it.
async fn send(client: &crate::http::client::Client, call: &Call, user_agent: &str) -> Option<Vec<u8>> {
    let method = if call.body().is_some() { crate::http::client::Method::Post } else { crate::http::client::Method::Get };
    let mut req = client.request(method, &call.url).own_head().followed();
    for (name, value) in call.headers(user_agent, &hex::encode(rand::random::<[u8; 8]>())) {
        req = req.header(name, &value);
    }
    if let Some(body) = call.body() {
        req = req.body(body);
    }
    let answered = async move {
        let resp = req.send().await.ok()?;
        if !resp.is_success() {
            return None;
        }
        let coding = resp.header("content-encoding").map(str::to_owned);
        let body = resp.bytes(MAX_QUOTA_BYTES).await.ok()?;
        decoded(&body, coding.as_deref())
    };
    crate::rt::timeout(REQUEST_TIMEOUT, answered).await.ok().flatten()
}

/// The body as `fetch` hands it over, the `accept-encoding` A56 sends undone, capped at
/// [`MAX_QUOTA_BYTES`] so gzip/deflate decompression bombs are rejected cleanly.
fn decoded(body: &[u8], coding: Option<&str>) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let cap = (MAX_QUOTA_BYTES as u64).saturating_add(1);
    let mut out = Vec::new();
    let read = match coding.map(|c| c.trim().to_ascii_lowercase()).as_deref() {
        None | Some("" | "identity") => return (body.len() <= MAX_QUOTA_BYTES).then(|| body.to_vec()),
        Some("gzip" | "x-gzip") => flate2::read::MultiGzDecoder::new(body).take(cap).read_to_end(&mut out),
        Some("deflate") => {
            // Match `agy_install::Decoder` / undici InflateStream: try zlib-wrapped deflate first,
            // falling back to raw RFC 1951 deflate if zlib header/checksum fails (never past cap).
            let zlib = flate2::read::ZlibDecoder::new(body).take(cap).read_to_end(&mut out);
            if zlib.is_ok() {
                zlib
            } else if out.len() > MAX_QUOTA_BYTES {
                return None;
            } else {
                out.clear();
                flate2::read::DeflateDecoder::new(body).take(cap).read_to_end(&mut out)
            }
        }
        Some(_) => return None,
    };
    read.ok().filter(|_| out.len() <= MAX_QUOTA_BYTES).map(|_| out)
}

/// The token file's text, or None where there's no file (A28).
fn token_file(path: &str) -> std::io::Result<Option<String>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Gemini Enterprise's sign-in in the keychain, service `gemini`, account `antigravity`, or None
/// where there's none (A28, W8). agy's go-keyring writes and reads it through `/usr/bin/security`,
/// which the entry's access list then trusts, so reading it the same way asks no one.
#[cfg(target_os = "macos")]
fn keyring() -> anyhow::Result<Option<Vec<u8>>> {
    let out = std::process::Command::new("/usr/bin/security").args(["find-generic-password", "-s", "gemini", "-wa", "antigravity"]).output()?;
    if out.status.success() {
        return Ok(Some(out.stdout.trim_ascii().to_vec()));
    }
    let said = String::from_utf8_lossy(&out.stderr);
    if said.contains("could not be found") {
        return Ok(None);
    }
    anyhow::bail!("the keychain: {}", said.trim())
}

/// The same from the Secret Service, where go-keyring keeps it under `service` and `username`.
/// A missing `secret-tool` binary (`ErrorKind::NotFound`) is treated as an absent keyring rather
/// than an error so headless Linux hosts without libsecret degrade cleanly.
#[cfg(all(unix, not(target_os = "macos")))]
fn keyring() -> anyhow::Result<Option<Vec<u8>>> {
    secret_tool_output(std::process::Command::new("secret-tool").args(["lookup", "service", "gemini", "username", "antigravity"]).output())
}

#[cfg(any(test, all(unix, not(target_os = "macos"))))]
fn secret_tool_output(result: std::io::Result<std::process::Output>) -> anyhow::Result<Option<Vec<u8>>> {
    let out = match result {
        Ok(out) => out,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if out.status.success() {
        return Ok(Some(out.stdout));
    }
    // It says nothing when no item matches.
    if out.stderr.is_empty() {
        return Ok(None);
    }
    anyhow::bail!("the Secret Service: {}", String::from_utf8_lossy(&out.stderr).trim())
}

/// The same from Windows' credentials, go-keyring's generic credential `gemini:antigravity`.
#[cfg(windows)]
fn keyring() -> anyhow::Result<Option<Vec<u8>>> {
    wincred::read()
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod wincred {
    use std::ffi::c_void;

    /// `CREDENTIALW`.
    #[repr(C)]
    struct Credential {
        _flags: u32,
        _kind: u32,
        _target_name: *mut u16,
        _comment: *mut u16,
        _last_written: [u32; 2],
        blob_size: u32,
        blob: *mut u8,
        _persist: u32,
        _attribute_count: u32,
        _attributes: *mut c_void,
        _target_alias: *mut u16,
        _user_name: *mut u16,
    }

    /// `CRED_TYPE_GENERIC`.
    const GENERIC: u32 = 1;
    /// `ERROR_NOT_FOUND`: there's no such credential.
    const NOT_FOUND: i32 = 1168;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn CredReadW(target: *const u16, kind: u32, flags: u32, credential: *mut *mut Credential) -> i32;
        fn CredFree(buffer: *mut c_void);
    }

    /// Its blob as it is, go-keyring's UTF-8 (LIM:172-228). Read where upstream reads it, on x64 and
    /// arm64 (W8).
    pub(super) fn read() -> anyhow::Result<Option<Vec<u8>>> {
        anyhow::ensure!(cfg!(any(target_arch = "x86_64", target_arch = "aarch64")), "no credential access on this processor");
        let target: Vec<u16> = "gemini:antigravity".encode_utf16().chain(std::iter::once(0)).collect();
        let mut credential: *mut Credential = std::ptr::null_mut();
        // SAFETY: `target` is NUL-terminated UTF-16 that outlives the call, and `credential` takes the pointer it writes.
        if unsafe { CredReadW(target.as_ptr(), GENERIC, 0, &mut credential) } == 0 {
            let e = std::io::Error::last_os_error();
            return if e.raw_os_error() == Some(NOT_FOUND) { Ok(None) } else { Err(e.into()) };
        }
        // SAFETY: the read succeeded, so `credential` is a CREDENTIALW whose blob holds `blob_size` bytes until CredFree.
        let blob = unsafe {
            let c = &*credential;
            let blob = if c.blob.is_null() || c.blob_size == 0 { None } else { Some(std::slice::from_raw_parts(c.blob, c.blob_size as usize).to_vec()) };
            CredFree(credential.cast());
            blob
        };
        Ok(blob)
    }
}

/// A read's trace and the spans its requests run in, drawn as upstream's tracer draws them (A56).
fn spans() -> Spans {
    let span = || hex::encode(rand::random::<[u8; 8]>());
    Spans { trace: hex::encode(rand::random::<[u8; 16]>()), read: span(), summary: span(), models: span() }
}

fn os() -> Os {
    if cfg!(windows) {
        Os::Windows
    } else if cfg!(target_os = "macos") {
        Os::Macos
    } else {
        Os::Linux
    }
}

fn arch() -> Option<Arch> {
    if cfg!(target_arch = "x86_64") {
        Some(Arch::X64)
    } else if cfg!(target_arch = "aarch64") {
        Some(Arch::Arm64)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agy_t3code_a56_gzip_and_deflate_answers_are_read_as_fetch_reads_them() -> anyhow::Result<()> {
        use std::io::Write as _;
        let body = br#"{"buckets":[]}"#;
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gzip.write_all(body)?;
        let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        zlib.write_all(body)?;
        assert_eq!(decoded(&gzip.finish()?, Some("gzip")).as_deref(), Some(body.as_slice()));
        assert_eq!(decoded(&zlib.finish()?, Some("deflate")).as_deref(), Some(body.as_slice()));
        assert_eq!(decoded(body, None).as_deref(), Some(body.as_slice()));
        assert_eq!(decoded(body, Some("br")), None);
        assert_eq!(decoded(b"not gzip", Some("gzip")), None);
        Ok(())
    }

    #[test]
    fn agy_t3code_a54_a_reads_windows_are_the_sessions_limits_and_an_unread_one_has_none() -> anyhow::Result<()> {
        let w = |id: &str, label: &str, kind, used, resets_at, minutes| Window { id: id.into(), label: label.into(), kind, used_percent: used, resets_at, minutes };
        let read = Limits::Read {
            checked_at: 1,
            windows: vec![w("gemini-5h", "Gemini · 5-hour", kiln_ci::agy::quota::Kind::Session, 9.0, Some(1_800_000_000_000), Some(300)), w("3p-weekly", "Claude & GPT (shared) · Weekly", kiln_ci::agy::quota::Kind::Weekly, 100.0, None, Some(10080))],
            account: "1297ef214ded1eeb0d9c1761e311b620516d8935abd9f29eeaa07b18cfe89a5c".into(),
        };
        let mut core = Core::new();
        landed(&mut core, Method::OauthPersonal, &serde_json::to_string(&read)?);
        let account = account_id("antigravity", "oauth-personal", Some("1297ef214ded1eeb0d9c1761e311b620516d8935abd9f29eeaa07b18cfe89a5c"));
        let seen: Vec<(&str, &str, Option<f64>, Option<i64>, Option<&str>, Option<&str>)> =
            core.state.limits.iter().map(|l| (l.id.as_str(), l.label.as_str(), l.used_percent, l.resets_at, l.window.as_deref(), l.account.as_deref())).collect();
        assert_eq!(
            seen,
            [
                ("gemini-5h", "Gemini · 5-hour", Some(9.0), Some(1_800_000_000_000), Some("5h"), Some(account.as_str())),
                ("3p-weekly", "Claude & GPT (shared) · Weekly", Some(100.0), None, Some("7d"), Some(account.as_str())),
            ]
        );
        assert_eq!(core.state.inventory.limits, Known::Ready);
        landed(&mut core, Method::OauthPersonal, &serde_json::to_string(&Limits::failed(2))?);
        assert!(core.state.limits.is_empty() && core.state.inventory.limits == Known::Unsupported);
        Ok(())
    }

    /// A paused Antigravity session asks Google at its check, where it used to go on blind, and goes on once the
    /// window it waited for has room; an API key's session has no limits to read and goes on as before.
    #[test]
    fn agy_t3code_a55_a_paused_session_checks_its_limits_with_google_and_goes_on_when_they_have_room() -> anyhow::Result<()> {
        let spec = super::super::session::Spec { kind: "antigravity".into(), ..Default::default() };
        let mut a = super::super::acp::Acp::from_spec(&spec);
        let mut core = Core::new();
        a.start(&mut core);
        assert!(core.effects.contains(&Effect::AgyLimits { method: "oauth-personal".into(), fresh: false }), "{:?}", core.effects);
        assert_eq!(core.state.inventory.limits, Known::Loading);
        let now = crate::util::now_ms();
        let five_hours = Window { id: "gemini-5h".into(), label: "Gemini · 5-hour".into(), kind: kiln_ci::agy::quota::Kind::Session, used_percent: 100.0, resets_at: Some(now + 3_600_000), minutes: Some(300) };
        let full = Limits::Read { checked_at: now, windows: vec![five_hours.clone()], account: "a".into() };
        a.run_done(&mut core, JOB, Some(0), &serde_json::to_string(&full)?);
        assert_eq!(core.state.inventory.limits, Known::Ready);
        let hit = super::super::pause::Hit::from_limits(&core.state.limits, "usage limit reached", None, now);
        assert_eq!((hit.window.as_deref(), hit.until), (Some("gemini-5h"), Some(now + 3_600_000)));
        super::super::pause::hold(&mut core, super::super::pause::LIMIT, "harness", hit, None);
        core.effects.clear();
        if let Some(p) = core.state.pause.as_mut() {
            p.checking = Some(now);
        }
        assert!(a.check_limits(&mut core));
        assert_eq!(core.effects, [Effect::AgyLimits { method: "oauth-personal".into(), fresh: true }]);
        let room = Limits::Read { checked_at: now, windows: vec![Window { used_percent: 4.0, resets_at: Some(now + 5 * 3_600_000), ..five_hours }], account: "a".into() };
        a.run_done(&mut core, JOB, Some(0), &serde_json::to_string(&room)?);
        assert!(core.state.pause.is_none());

        let mut key = super::super::acp::Acp::from_spec(&spec).with_sign_in(Some("gemini-api-key".into()));
        let mut core = Core::new();
        key.start(&mut core);
        assert!(!core.effects.iter().any(|e| matches!(e, Effect::AgyLimits { .. })) && core.state.inventory.limits == Known::Unsupported);
        assert!(!key.check_limits(&mut core));
        Ok(())
    }

    /// AntigravityProvider.test.ts:800-824: a read a session was given before its account's limits went shows none of
    /// them after.
    #[test]
    fn agy_t3code_a30_a_read_given_before_a_sign_out_shows_no_limits_after_it() {
        let job = format!("{JOB}:3");
        assert_eq!((lands_at(&job, 3), lands_at(&job, 4)), (Some(true), Some(false)));
        assert_eq!((lands_at(JOB, 4), lands_at("agy-read:3", 3)), (Some(true), None));
        let mut core = Core::new();
        core.state.limits = vec![Limit { id: "gemini-5h".into(), ..Limit::default() }];
        core.state.inventory.limits = Known::Ready;
        clear(&mut core);
        assert!(core.state.limits.is_empty() && core.state.inventory.limits == Known::Unsupported);
    }

    #[test]
    fn agy_t3code_a52_only_googles_sign_ins_ask_for_a_read() {
        let mut core = Core::new();
        assert!(!ask(&mut core, Some(Method::GeminiApiKey), true) && !ask(&mut core, Some(Method::AgentPlatform), false) && !ask(&mut core, None, true));
        assert!(core.effects.is_empty());
        assert!(ask(&mut core, Some(Method::OauthBusiness), true));
        assert_eq!(core.effects, [Effect::AgyLimits { method: "oauth-business".into(), fresh: true }]);
    }

    #[test]
    fn linux_missing_secret_tool_is_treated_as_absent_keyring() -> anyhow::Result<()> {
        let missing = std::io::Error::new(std::io::ErrorKind::NotFound, "secret-tool not found");
        assert_eq!(secret_tool_output(Err(missing))?, None);
        let denied = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
        assert!(secret_tool_output(Err(denied)).is_err());
        Ok(())
    }

    #[test]
    fn rt3_decoded_rejects_gzip_and_deflate_decompression_bombs() -> anyhow::Result<()> {
        use std::io::Write as _;
        let bomb_raw = vec![0u8; MAX_QUOTA_BYTES + 1];
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gzip.write_all(&bomb_raw)?;
        let gz_bomb = gzip.finish()?;
        assert!(gz_bomb.len() < 64 * 1024, "compressed bomb should be tiny: {}", gz_bomb.len());
        assert_eq!(decoded(&gz_bomb, Some("gzip")), None, "gzip bomb past MAX_QUOTA_BYTES must be rejected");

        let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        zlib.write_all(&bomb_raw)?;
        let zlib_bomb = zlib.finish()?;
        assert_eq!(decoded(&zlib_bomb, Some("deflate")), None, "deflate bomb past MAX_QUOTA_BYTES must be rejected");

        assert_eq!(decoded(&bomb_raw, None), None, "identity payload past MAX_QUOTA_BYTES must be rejected");
        Ok(())
    }

    #[test]
    fn rt3_isolated_agy_quota_never_touches_host_keyring_or_host_reads_entry() -> anyhow::Result<()> {
        use std::sync::atomic::{AtomicBool, Ordering};
        static KEYRING_CALLED: AtomicBool = AtomicBool::new(false);
        fn trap_keyring() -> anyhow::Result<Option<Vec<u8>>> {
            KEYRING_CALLED.store(true, Ordering::SeqCst);
            anyhow::bail!("host keyring must never be called for isolated profiles")
        }

        let dir = tempfile::tempdir()?;
        let iso_profile = dir.path().to_string_lossy().into_owned();
        let iso_profile_run = iso_profile.clone();
        let found = crate::rt::block_on(async move { Ok(read_with(&iso_profile_run, Google::Enterprise, false, trap_keyring).await) })?;
        assert!(!KEYRING_CALLED.load(Ordering::SeqCst), "isolated enterprise read must never invoke host keyring");
        assert!(
            matches!(found, Limits::Unavailable { why: kiln_ci::agy::quota::Unavailable::SignedOut, .. }),
            "isolated profile without token file must return SignedOut, got {found:?}"
        );

        // Interrupting an isolated profile must not alter host READS, and vice versa.
        let host_profile = profile();
        let host_before = READS.lock().get(&host_profile).map_or(0, |s| s.reads.dropped());
        {
            READS.lock().entry(iso_profile.clone()).or_default();
        }
        interrupt(&iso_profile);
        let host_after = READS.lock().get(&host_profile).map_or(0, |s| s.reads.dropped());
        assert_eq!(host_before, host_after, "interrupting isolated profile must not disturb host READS");
        assert_eq!(lands_in(Some(&iso_profile), &format!("{JOB}:0")), Some(false), "isolated job before interrupt must not land");
        assert_eq!(lands_in(Some(&iso_profile), &format!("{JOB}:1")), Some(true), "isolated job at current dropped count must land");
        READS.lock().remove(&iso_profile);
        Ok(())
    }

    #[test]
    fn rt3_empty_profile_path_is_rejected_by_lands_in_and_answer_in() -> anyhow::Result<()> {
        assert_ne!(
            lands_in(Some(""), &format!("{JOB}:0")),
            Some(true),
            "empty profile path must never match host generation 0"
        );
        assert_ne!(
            lands_in(Some("   "), &format!("{JOB}:0")),
            Some(true),
            "whitespace-only profile path must never match host generation 0"
        );
        assert_eq!(lands_in(Some(""), "agy-read:0"), None, "non-quota job remains None");

        let (job, output) = crate::rt::block_on(async { Ok(answer_in(Some(""), "oauth-personal", true).await) })?;
        assert!(job.starts_with(JOB), "job keeps quota prefix: {job}");
        let parsed: Limits = serde_json::from_str(&output)?;
        assert!(
            matches!(parsed, Limits::Unavailable { .. }),
            "empty profile path must return Unavailable without touching host profile or keyring, got {parsed:?}"
        );
        assert!(!READS.lock().contains_key(""), "empty profile path must never create a READS entry");
        Ok(())
    }

    #[test]
    fn rt3_decoded_supports_raw_deflate_and_rejects_raw_deflate_bomb() -> anyhow::Result<()> {
        use std::io::Write as _;
        let body = br#"{"buckets":[]}"#;
        let mut raw = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        raw.write_all(body)?;
        let raw_bytes = raw.finish()?;
        assert_eq!(decoded(&raw_bytes, Some("deflate")).as_deref(), Some(body.as_slice()), "raw RFC 1951 deflate must decode");

        let bomb_raw = vec![0u8; MAX_QUOTA_BYTES + 1];
        let mut raw_bomb = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
        raw_bomb.write_all(&bomb_raw)?;
        let raw_bomb_bytes = raw_bomb.finish()?;
        assert_eq!(decoded(&raw_bomb_bytes, Some("deflate")), None, "raw deflate bomb past MAX_QUOTA_BYTES must be rejected");
        Ok(())
    }
}
