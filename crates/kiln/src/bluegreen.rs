//! Cross-platform blue/green runner upgrades (docs/releases.md). The runner that is upgraded
//! ("blue") never replaces itself: its supervisor starts the new build beside it ("green") as
//! another instance of the same machine. Green must prove itself first, connected to the server
//! and welcomed, within a deadline (emitting `Frame::Phase` liveness heartbeats during startup);
//! until then blue goes on with everything and new work still comes to it. Once green is ready,
//! blue quiesces and drains active turns, hands over every agent session and terminal over an
//! OS-authenticated local channel (Unix domain socket + `SO_PEERCRED`/`LOCAL_PEERPID` +
//! `SCM_RIGHTS` on Linux/macOS; owner-DACL Named Pipe + `GetNamedPipeClientProcessId` +
//! `DuplicateHandle` on Windows), commits a local handover receipt, and promotes green. If green
//! doesn't come up, or dies before promotion, it is stopped and blue rolls back cleanly without
//! losing live processes or resurrecting closed conversations.

use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};

pub use crate::os::handover::{OwnedTransferHandle, RawTransferHandle};

/// Where a supervised runner reaches its supervisor (set by `kiln supervise` for its child).
pub const SUPERVISOR_ENV: &str = "KILN_SUPERVISOR";
/// Where a new build's runner finds the runner it takes over from (set when it is started).
pub const TAKE_OVER_ENV: &str = "KILN_TAKE_OVER_FROM";
/// Initial deadline for the new build to connect to the server and say it is ready.
pub const READY_WITHIN: Duration = Duration::from_secs(180);
/// Per-frame local handover IPC read timeout shared across Unix sockets and Windows Named Pipes.
/// `harness::host::transfer::native_phase` derives its wait budget strictly below this bound.
pub const HANDOVER_IO_TIMEOUT: Duration = Duration::from_secs(60);
/// Synchronous `Frame::ForwardAck` timeout for forwarded closes, derived as 1/6 of `HANDOVER_IO_TIMEOUT`
/// so a stalled green cannot wedge blue's forward pump for a full handover window.
pub const FORWARD_ACK_TIMEOUT: Duration = Duration::from_secs(HANDOVER_IO_TIMEOUT.as_secs() / 6);
/// Additional grace granted each time green emits a `Frame::Phase` progress heartbeat (half `READY_WITHIN`).
const PHASE_GRACE: Duration = Duration::from_secs(READY_WITHIN.as_secs() / 2);
/// Upper bound on total readiness wait across all `Frame::Phase` heartbeats (`3 * READY_WITHIN`).
const MAX_READY_WAIT: Duration = Duration::from_secs(READY_WITHIN.as_secs() * 3);
/// Largest frame: a session's whole state, with room to spare.
const MAX_FRAME: usize = 256 << 20;
/// Compact `closed-sessions.log` once it exceeds one 64 KiB read chunk so tombstone checks stay bounded.
const TOMBSTONE_COMPACT_BYTES: u64 = 64 << 10;
/// Retain historical tombstones for at least 7 days during compaction so offline restarts never resurrect.
const TOMBSTONE_RETAIN_SECS: i64 = 7 * 86_400;

fn is_zero(v: &u64) -> bool {
    *v == 0
}

/// Cryptographically HMAC-SHA256 authenticated handover completion receipt committed by blue on
/// promotion and carried by green to the server so `Updates::through` completes cleanly even if
/// blue's QUIC link drops right after promote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedReceipt {
    pub job: String,
    pub from_instance: String,
    pub to_instance: String,
    pub build: String,
    pub sessions: usize,
    pub terminals: usize,
    pub at: i64,
    /// Hex-encoded HMAC-SHA256 over all receipt fields keyed by `<state_dir>/handover.key`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mac: String,
}

impl SignedReceipt {
    fn compute_mac(&self, key: &[u8; 32]) -> Result<String> {
        use hmac::{KeyInit as _, Mac as _};
        let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(key).map_err(|_| anyhow::anyhow!("invalid handover HMAC key"))?;
        mac.update(b"kiln-handover-receipt-v1\0");
        for field in [&self.job, &self.from_instance, &self.to_instance, &self.build] {
            mac.update(&(u64::try_from(field.len()).unwrap_or(u64::MAX)).to_le_bytes());
            mac.update(field.as_bytes());
        }
        mac.update(&(u64::try_from(self.sessions).unwrap_or(u64::MAX)).to_le_bytes());
        mac.update(&(u64::try_from(self.terminals).unwrap_or(u64::MAX)).to_le_bytes());
        mac.update(&self.at.to_le_bytes());
        Ok(hex::encode(mac.finalize().into_bytes()))
    }

    /// Authenticate this receipt with the machine-local handover key under `state_dir`.
    pub fn sign(&mut self, state_dir: &Path) -> Result<()> {
        let key = load_or_create_handover_key(state_dir)?;
        self.mac = self.compute_mac(&key)?;
        Ok(())
    }

    /// Verify that this receipt carries a valid HMAC-SHA256 under `state_dir`'s handover key.
    pub fn verify(&self, state_dir: &Path) -> bool {
        if self.mac.is_empty() {
            return false;
        }
        let Ok(key) = load_handover_key(state_dir) else {
            return false;
        };
        let Ok(expected) = self.compute_mac(&key) else {
            return false;
        };
        crate::util::ct_eq(self.mac.as_bytes(), expected.as_bytes())
    }
}

fn handover_key_path(state_dir: &Path) -> PathBuf {
    state_dir.join("handover.key")
}

fn load_handover_key(state_dir: &Path) -> Result<[u8; 32]> {
    let raw = std::fs::read(handover_key_path(state_dir))?;
    let bytes = hex::decode(String::from_utf8_lossy(&raw).trim()).context("decode handover.key")?;
    let arr: [u8; 32] = bytes.try_into().map_err(|_| anyhow::anyhow!("handover.key is not 32 bytes"))?;
    Ok(arr)
}

fn load_or_create_handover_key(state_dir: &Path) -> Result<[u8; 32]> {
    if let Ok(key) = load_handover_key(state_dir) {
        return Ok(key);
    }
    std::fs::create_dir_all(state_dir)?;
    let lock_path = state_dir.join("handover.key.lock");
    let lock = crate::os::with_mode(std::fs::OpenOptions::new().create(true).truncate(false).write(true), 0o600).open(&lock_path)?;
    lock.lock()?;
    if let Ok(key) = load_handover_key(state_dir) {
        return Ok(key);
    }
    let key: [u8; 32] = rand::random();
    let encoded = hex::encode(key);
    crate::util::write_secret(&handover_key_path(state_dir), encoded.as_bytes(), 0o600)?;
    Ok(key)
}

/// What blue and green say to each other, one frame at a time (length-prefixed JSON; the
/// descriptors/handles a frame carries come with it). Externally tagged: an internally tagged
/// enum is read through serde's buffer, which can't read back maps keyed by numbers.
/// Wire-format append-only: new variants go after all existing ones.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Frame {
    /// green → blue: connected to the server and welcomed; it takes over now.
    Ready {
        pid: u32,
        instance: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        custody: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        role: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        relays: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        stores: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        mail_transfer: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        forward_ack: bool,
    },
    /// blue → green: an agent session, its harness process still running (handles: stdin, stdout,
    /// stderr; plus process + job on Windows), or (`handed` none) to start again from its record.
    Session {
        id: String,
        record: Box<crate::harness::host::Saved>,
        handed: Option<Box<crate::harness::session::Handed>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hand_on: Option<String>,
    },
    /// blue → green: a terminal, its shell still running. Descriptor: its PTY master.
    Terminal { session: String, command: Option<String>, cols: u16, rows: u16, replay: String, pid: u32 },
    /// blue → green: that's everything. Green serves the machine's local sockets from now on.
    Done,
    /// blue → green, after `Done`: green is the runner now (its supervisor keeps it).
    Promoted,
    /// blue → green, after `Done`: a frame from the server about something handed over (or new
    /// that blue holds for green), which reached blue meanwhile (base64).
    Forward {
        #[serde(default, skip_serializing_if = "is_zero")]
        seq: u64,
        data: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        passed_on: Option<String>,
    },
    /// green → blue: taken over, or why not.
    Ack { id: String, ok: bool, error: Option<String> },
    /// blue → green, after its sessions, to a new build that said `role`: blue's hand-on of the
    /// machine's runner role to it (signed bundle JSON).
    Role { hand_on: String },
    /// blue → green, first, to a green that takes them (`Ready::stores`): blue's conversation
    /// store and its copy of the server's, moved into green's folder.
    Stores { own: Option<String>, mirror: Option<String> },
    /// green → blue, the answer to [`Frame::Stores`].
    StoresTaken {
        kept: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        own_aside: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mirror_aside: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// green → blue: startup readiness progress heartbeat (green emits `phase: "welcomed"` once
    /// welcomed before `Frame::Ready`; blue accepts any `Frame::Phase` heartbeat from green's PID,
    /// extending its readiness deadline up to [`MAX_READY_WAIT`]).
    Phase { pid: u32, phase: String },
    /// green → blue: synchronous acknowledgement that `Forward { seq }` was durably processed.
    ForwardAck { seq: u64 },
    /// blue → green: local handover receipt committed on promotion so green reports completion to
    /// the server even if blue's uplink drops immediately after promotion.
    HandoverReceipt(SignedReceipt),
}

/// Where a runner whose own directory is `own_dir` waits for the new build to take over from it.
pub fn handover_path(own_dir: &Path) -> PathBuf {
    crate::os::handover::handover_path(own_dir)
}

static COMPACT_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Durable per-machine closed-session tombstone log shared by blue and green under `state_dir`.
fn tombstone_log_path(state_dir: &Path) -> PathBuf {
    state_dir.join("closed-sessions.log")
}

fn tombstone_lock_path(state_dir: &Path) -> PathBuf {
    state_dir.join("closed-sessions.lock")
}

/// Durably record that `session` was explicitly closed on this machine so neither blue/green
/// handover nor rollback can ever resurrect it (Bugbash #15 M7/B4/B5).
/// Serializes concurrent blue+green writers via an OS file lock and writes a single formatted
/// buffer (one atomic `O_APPEND` write on POSIX), compacting deduplicated/aged entries when the
/// log exceeds `TOMBSTONE_COMPACT_BYTES`.
pub fn record_closed_tombstone(state_dir: &Path, session: &str) -> std::io::Result<()> {
    if session.is_empty() || session.contains(['\n', '\r', '\t', ' ']) {
        return Ok(());
    }
    std::fs::create_dir_all(state_dir)?;
    let lock_path = tombstone_lock_path(state_dir);
    let lock = crate::os::with_mode(std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true), 0o600).open(&lock_path)?;
    lock.lock()?;
    let path = tombstone_log_path(state_dir);
    let now = crate::util::now_unix();
    let line = format!("{session}\t{now}\n");
    {
        let mut f = crate::os::with_mode(std::fs::OpenOptions::new().create(true).append(true), 0o600).open(&path)?;
        f.write_all(line.as_bytes())?;
        f.sync_data()?;
    }
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > TOMBSTONE_COMPACT_BYTES) {
        let _ = compact_tombstones_locked(&path, now);
    }
    Ok(())
}

fn compact_tombstones_locked(path: &Path, now: i64) -> std::io::Result<()> {
    let text = std::fs::read_to_string(path)?;
    let cutoff = now.saturating_sub(TOMBSTONE_RETAIN_SECS);
    let mut latest: HashMap<String, i64> = HashMap::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(id) = parts.next().filter(|s| !s.is_empty()) else { continue };
        let ts = parts.next().and_then(|t| t.parse::<i64>().ok()).unwrap_or(now);
        if ts >= cutoff {
            latest.entry(id.to_owned()).and_modify(|prev| *prev = (*prev).max(ts)).or_insert(ts);
        }
    }
    let mut rows: Vec<(String, i64)> = latest.into_iter().collect();
    rows.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    let mut out = String::with_capacity(rows.len().saturating_mul(48));
    for (id, ts) in rows {
        out.push_str(&id);
        out.push('\t');
        out.push_str(&ts.to_string());
        out.push('\n');
    }
    let base_name = path.file_name().map(std::ffi::OsStr::to_os_string).unwrap_or_default();
    let pid = std::process::id();
    let (tmp, mut f) = {
        let mut opened = None;
        for _ in 0..8 {
            let seq = COMPACT_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let nonce: u32 = rand::random();
            let mut name = base_name.clone();
            name.push(format!(".compact.{pid}.{seq}.{nonce:08x}"));
            let candidate = path.with_file_name(name);
            match crate::os::with_mode(std::fs::OpenOptions::new().create_new(true).write(true), 0o600).open(&candidate) {
                Ok(file) => {
                    opened = Some((candidate, file));
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        opened.ok_or_else(|| std::io::Error::new(std::io::ErrorKind::AlreadyExists, "could not allocate unique compaction temp file"))?
    };
    let write_res = (|| -> std::io::Result<()> {
        f.write_all(out.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })();
    drop(f);
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(rename_err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        // On Windows an external scanner or AV handle can occasionally reject rename-over-existing
        // with `ERROR_SHARING_VIOLATION` even while `closed-sessions.lock` is held exclusively:
        // fall back to locked truncate-and-rewrite in place so compaction still succeeds cleanly.
        #[cfg(windows)]
        {
            let _ = rename_err;
            let mut dst = crate::os::with_mode(std::fs::OpenOptions::new().create(true).truncate(true).write(true), 0o600).open(path)?;
            dst.write_all(out.as_bytes())?;
            dst.sync_all()?;
            return Ok(());
        }
        #[cfg(not(windows))]
        return Err(rename_err);
    }
    Ok(())
}

/// Whether `session` has a durable per-machine close tombstone under `state_dir`.
/// Coordinates with writers/compaction via a shared lock on `closed-sessions.lock` so readers on
/// Windows never collide with `compact_tombstones_locked`.
pub fn is_closed_tombstone(state_dir: &Path, session: &str) -> bool {
    if session.is_empty() {
        return false;
    }
    let path = tombstone_log_path(state_dir);
    if !path.exists() {
        return false;
    }
    let _shared_lock = std::fs::File::open(tombstone_lock_path(state_dir)).ok().inspect(|lf| {
        let _ = lf.lock_shared();
    });
    let Ok(text) = std::fs::read_to_string(&path) else {
        return false;
    };
    text.lines().any(|line| line.split_whitespace().next() == Some(session))
}

fn receipt_path(state_dir: &Path, job: &str) -> PathBuf {
    let safe: String = job.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
    state_dir.join(format!("handover-receipt-{safe}.json"))
}

/// Atomically persist an HMAC-authenticated handover completion receipt under `state_dir` so green
/// can deliver it to the server even if blue disconnects right after `sup.promote`.
pub fn write_receipt(state_dir: &Path, receipt: &SignedReceipt) -> Result<()> {
    std::fs::create_dir_all(state_dir)?;
    let mut signed = receipt.clone();
    if signed.mac.is_empty() {
        signed.sign(state_dir)?;
    } else if !signed.verify(state_dir) {
        bail!("refusing to persist handover receipt with invalid HMAC");
    }
    let bytes = serde_json::to_vec(&signed)?;
    crate::util::write_secret(&receipt_path(state_dir, &signed.job), &bytes, 0o600)?;
    Ok(())
}

/// Load any HMAC-verified pending handover receipts persisted under `state_dir` addressed to
/// `to_instance` (strictly filtering by `to_instance` so retiring blue never consumes green's
/// receipt and stale receipts for another instance are never accepted).
pub fn pending_receipts_for(state_dir: &Path, to_instance: &str) -> Vec<SignedReceipt> {
    pending_receipts(state_dir).into_iter().filter(|r| r.to_instance == to_instance).collect()
}

/// Load any HMAC-verified pending handover receipts persisted under `state_dir`.
pub fn pending_receipts(state_dir: &Path) -> Vec<SignedReceipt> {
    let Ok(entries) = std::fs::read_dir(state_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("handover-receipt-") && name.ends_with(".json")
            && let Ok(bytes) = std::fs::read(entry.path())
            && let Ok(r) = serde_json::from_slice::<SignedReceipt>(&bytes)
        {
            if r.verify(state_dir) {
                out.push(r);
            } else {
                tracing::warn!(file = %name, job = %r.job, "ignoring handover receipt with missing or invalid HMAC");
            }
        }
    }
    out
}

/// Remove a handover receipt once reported to the server.
pub fn clear_receipt(state_dir: &Path, job: &str) {
    let _ = std::fs::remove_file(receipt_path(state_dir, job));
}

/// The new build's runner, as its supervisor started it.
#[derive(Debug, Clone, Copy)]
pub struct Green {
    pub pid: u32,
}

/// The supervisor this runner runs under, when it can start a new build beside it.
#[derive(Debug, Clone)]
pub struct Supervisor {
    path: PathBuf,
}

impl Supervisor {
    pub fn from_env() -> Option<Self> {
        std::env::var_os(SUPERVISOR_ENV).map(|p| Self { path: PathBuf::from(p) }).filter(|s| crate::os::handover::control_exists(&s.path))
    }

    /// Connect to an existing supervisor control endpoint at `path` (used by unified manual CLI
    /// upgrade paths such as `kiln install --upgrade` when supervised).
    pub fn at(path: PathBuf) -> Option<Self> {
        crate::os::handover::control_exists(&path).then_some(Self { path })
    }

    /// Start `exe` with `args` beside this runner via the unified `start_candidate` RPC.
    pub fn start(&self, exe: &Path, args: &[String], env: &[(String, String)]) -> Result<Green> {
        self.start_candidate(exe, args, env)
    }

    /// Unified supervisor RPC for starting a blue/green candidate build (used by both auto-upgrades
    /// and manual CLI triggers).
    pub fn start_candidate(&self, exe: &Path, args: &[String], env: &[(String, String)]) -> Result<Green> {
        let v = self.ask(&serde_json::json!({ "op": "start_candidate", "exe": exe, "args": args, "env": env }))?;
        let pid = v.get("pid").and_then(serde_json::Value::as_u64).and_then(|p| u32::try_from(p).ok()).context("the supervisor didn't say which process it started")?;
        Ok(Green { pid })
    }

    /// From now on the new build is the runner the supervisor keeps (this one is about to end).
    pub fn promote(&self, green: Green) -> Result<()> {
        self.ask(&serde_json::json!({ "op": "promote", "pid": green.pid })).map(|_| ())
    }

    /// Stop the new build: it didn't come up.
    pub fn stop(&self, green: Green) -> Result<()> {
        self.ask(&serde_json::json!({ "op": "stop", "pid": green.pid })).map(|_| ())
    }

    /// Kill the new build outright (a rollback once it may hold what was handed over).
    pub fn kill(&self, green: Green) -> Result<()> {
        self.ask(&serde_json::json!({ "op": "stop", "pid": green.pid, "kill": true })).map(|_| ())
    }

    fn ask(&self, req: &serde_json::Value) -> Result<serde_json::Value> {
        crate::os::handover::control_ask(&self.path, req)
    }
}

/// Whether process `pid` still runs.
pub fn alive(pid: u32) -> bool {
    crate::os::pid_alive(pid)
}

/// Blue's end, waiting for green.
pub struct Listener {
    inner: crate::os::handover::HandoverListener,
}

impl Listener {
    /// Listen at `path` (owner-only permissions / owner-SID DACL).
    pub fn bind(path: &Path) -> Result<Self> {
        Ok(Self { inner: crate::os::handover::HandoverListener::bind(path)? })
    }

    pub fn path(&self) -> &Path {
        self.inner.path()
    }

    /// Wait (blocking) for green (process `pid`) to connect (OS peer-PID verified) and say it's
    /// ready, extending the deadline on `Frame::Phase` heartbeats up to `MAX_READY_WAIT`.
    #[allow(clippy::type_complexity)]
    pub fn ready(&self, pid: u32, initial_deadline: Instant) -> Result<(Conn, String, bool, bool, bool, bool, bool, bool)> {
        let mut deadline = initial_deadline;
        let hard_cap = Instant::now() + MAX_READY_WAIT;
        loop {
            let step = (Instant::now() + Duration::from_millis(250)).min(deadline);
            if let Some(raw_conn) = self.inner.accept_for_pid(pid, step)? {
                let conn = Conn { inner: raw_conn };
                loop {
                    match conn.recv() {
                        Ok((Frame::Phase { pid: said, phase }, _)) if said == pid => {
                            tracing::info!(pid, phase = %phase, "blue/green candidate progress heartbeat");
                            deadline = (Instant::now() + PHASE_GRACE).min(hard_cap);
                        }
                        Ok((Frame::Ready { pid: said, instance, custody, role, relays, stores, mail_transfer, forward_ack }, _)) if said == pid => {
                            return Ok((conn, instance, custody, role, relays, stores, mail_transfer, forward_ack));
                        }
                        Ok((Frame::Ready { pid: said, .. }, _)) => {
                            tracing::warn!(said, expected = pid, "a runner that isn't the new build tried to take over; ignored");
                            break;
                        }
                        Ok(_) => {
                            tracing::warn!("a connection to the handover socket didn't open by saying it's ready; ignored");
                            break;
                        }
                        Err(e) => {
                            tracing::warn!(error = %format!("{e:#}"), "a connection to the handover socket broke off; ignored");
                            break;
                        }
                    }
                    if !alive(pid) {
                        bail!("the new runner (pid {pid}) exited before it was ready");
                    }
                    if Instant::now() >= deadline {
                        bail!("the new runner didn't finish startup before readiness deadline");
                    }
                }
            }
            if !alive(pid) {
                bail!("the new runner (pid {pid}) exited before it was ready");
            }
            if Instant::now() >= deadline {
                bail!("the new runner didn't say it was ready within {} s (it connects to the server, then to this runner)", READY_WITHIN.as_secs());
            }
        }
    }
}

/// Green's end: connect to the runner it takes over from at `path`.
pub fn connect(path: &Path) -> Result<Conn> {
    Ok(Conn { inner: crate::os::handover::HandoverConn::connect(path)? })
}

/// One end of blue and green's connection. Blocking: used off the runtime.
pub struct Conn {
    inner: crate::os::handover::HandoverConn,
}

impl Conn {
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.inner.set_read_timeout(timeout)
    }

    pub fn peer_pid(&self) -> Option<u32> {
        self.inner.peer_pid()
    }

    /// Send `frame`, with raw OS handles (`RawFd` on Unix, raw `HANDLE` as `u64` on Windows).
    pub fn send(&self, frame: &Frame, handles: &[RawTransferHandle]) -> Result<()> {
        let json = serde_json::to_vec(frame)?;
        anyhow::ensure!(json.len() <= MAX_FRAME, "a frame of {} bytes is too large", json.len());
        self.inner.send_raw(&json, handles)
    }

    /// The next frame, and the OS handles that came with it (owned by this process now).
    pub fn recv(&self) -> Result<(Frame, Vec<OwnedTransferHandle>)> {
        let (buf, handles) = self.inner.recv_raw(MAX_FRAME)?;
        Ok((serde_json::from_slice(&buf).context("an unreadable frame")?, handles))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A new build says it takes the runner's conversation stores over; one from before says
    /// nothing, read as not taking them, and is never sent `Stores`.
    #[test]
    fn a_ready_from_a_build_from_before_takes_no_stores_and_stores_read_back() -> anyhow::Result<()> {
        let before: Frame = serde_json::from_str(r#"{"ready":{"pid":7,"instance":"g"}}"#)?;
        assert!(matches!(before, Frame::Ready { pid: 7, stores: false, .. }));
        assert_eq!(serde_json::to_string(&Frame::Ready { pid: 7, instance: "g".into(), custody: false, role: false, relays: false, stores: false, mail_transfer: false, forward_ack: false })?, r#"{"ready":{"pid":7,"instance":"g"}}"#);
        assert_eq!(serde_json::to_string(&Frame::Ready { pid: 7, instance: "g".into(), custody: false, role: false, relays: false, stores: true, mail_transfer: false, forward_ack: false })?, r#"{"ready":{"pid":7,"instance":"g","stores":true}}"#);
        let said = serde_json::to_string(&Frame::Stores { own: Some("/s/instances/g/conversations.db".into()), mirror: None })?;
        assert!(matches!(serde_json::from_str::<Frame>(&said)?, Frame::Stores { own: Some(o), mirror: None } if o.ends_with("/g/conversations.db")));
        assert_eq!(serde_json::to_string(&Frame::StoresTaken { kept: true, own_aside: None, mirror_aside: None, note: None })?, r#"{"stores_taken":{"kept":true}}"#);
        let taken = serde_json::to_string(&Frame::StoresTaken { kept: true, own_aside: Some("/s/instances/g/conversations.db.unopened".into()), mirror_aside: None, note: Some("set aside".into()) })?;
        assert!(matches!(serde_json::from_str::<Frame>(&taken)?, Frame::StoresTaken { kept: true, own_aside: Some(a), mirror_aside: None, note: Some(_) } if a.ends_with(".unopened")));
        // Legacy Forward without `seq` deserializes cleanly with `seq == 0`.
        let legacy_fwd: Frame = serde_json::from_str(r#"{"forward":{"data":"AAE="}}"#)?;
        assert!(matches!(legacy_fwd, Frame::Forward { seq: 0, ref data, passed_on: None } if data == "AAE="));
        // New Phase / ForwardAck / HandoverReceipt round-trip cleanly.
        let ack_json = serde_json::to_string(&Frame::ForwardAck { seq: 42 })?;
        assert!(matches!(serde_json::from_str::<Frame>(&ack_json)?, Frame::ForwardAck { seq: 42 }));
        let phase_json = serde_json::to_string(&Frame::Phase { pid: 99, phase: "connecting".into() })?;
        assert!(matches!(serde_json::from_str::<Frame>(&phase_json)?, Frame::Phase { pid: 99, ref phase } if phase == "connecting"));
        Ok(())
    }

    #[test]
    fn machine_close_tombstone_and_handover_receipt_persist_atomically() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        assert!(!is_closed_tombstone(dir.path(), "sess-closed"));
        record_closed_tombstone(dir.path(), "sess-closed")?;
        assert!(is_closed_tombstone(dir.path(), "sess-closed"));
        assert!(!is_closed_tombstone(dir.path(), "sess-other"));

        // Concurrent writers must never interleave partial lines.
        std::thread::scope(|s| -> anyhow::Result<()> {
            let mut handles = Vec::new();
            for t in 0..4usize {
                let p = dir.path();
                handles.push(s.spawn(move || -> anyhow::Result<()> {
                    for i in 0..25usize {
                        record_closed_tombstone(p, &format!("sess-t{t}-i{i}"))?;
                    }
                    Ok(())
                }));
            }
            for h in handles {
                h.join().map_err(|_| anyhow::anyhow!("tombstone writer panicked"))??;
            }
            Ok(())
        })?;
        for t in 0..4usize {
            for i in 0..25usize {
                assert!(is_closed_tombstone(dir.path(), &format!("sess-t{t}-i{i}")));
            }
        }

        let mut receipt = SignedReceipt {
            job: "job-123".into(),
            from_instance: "inst-blue".into(),
            to_instance: "inst-green".into(),
            build: "abcdef123456".into(),
            sessions: 2,
            terminals: 1,
            at: 1_700_000_000,
            mac: String::new(),
        };
        receipt.sign(dir.path())?;
        assert!(!receipt.mac.is_empty() && receipt.verify(dir.path()));
        write_receipt(dir.path(), &receipt)?;
        assert_eq!(pending_receipts_for(dir.path(), "inst-green"), vec![receipt.clone()]);
        assert!(pending_receipts_for(dir.path(), "inst-blue").is_empty(), "blue must never consume green's receipt");

        // Tampered receipt on disk must be rejected by HMAC verification.
        let mut tampered = receipt.clone();
        tampered.to_instance = "inst-attacker".into();
        assert!(!tampered.verify(dir.path()));
        std::fs::write(receipt_path(dir.path(), &receipt.job), serde_json::to_vec(&tampered)?)?;
        assert!(pending_receipts(dir.path()).is_empty(), "tampered receipt must fail HMAC check");
        assert!(pending_receipts_for(dir.path(), "inst-attacker").is_empty());

        clear_receipt(dir.path(), &receipt.job);
        assert!(pending_receipts(dir.path()).is_empty());

        // Exercise compaction while concurrent readers query `is_closed_tombstone` (ensures zero
        // `.compact.*` temp leaks and shared-lock coordination). Exceed `TOMBSTONE_COMPACT_BYTES` (64 KiB).
        let log = tombstone_log_path(dir.path());
        let big_pad: String = (0..5_000).map(|i| format!("old-sess-{i:04}\t1\n")).collect();
        std::fs::write(&log, format!("{big_pad}sess-keep\t{}\n", crate::util::now_unix()))?;
        std::thread::scope(|s| -> anyhow::Result<()> {
            let p = dir.path();
            let reader = s.spawn(move || {
                for _ in 0..50 {
                    let _ = is_closed_tombstone(p, "sess-keep");
                }
            });
            record_closed_tombstone(p, "sess-after-compact")?;
            reader.join().map_err(|_| anyhow::anyhow!("tombstone reader panicked"))?;
            Ok(())
        })?;
        assert!(is_closed_tombstone(dir.path(), "sess-keep"));
        assert!(is_closed_tombstone(dir.path(), "sess-after-compact"));
        assert!(!is_closed_tombstone(dir.path(), "old-sess-0000"), "aged entries past retention must be compacted");
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())?
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".compact."))
            .collect();
        assert!(leftovers.is_empty(), "leftover compaction temp files: {leftovers:?}");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn frames_carry_descriptors_both_ways() -> anyhow::Result<()> {
        use std::os::fd::AsRawFd as _;
        let (a, b) = crate::os::handover::HandoverConn::pair()?;
        let (a, b) = (Conn { inner: a }, Conn { inner: b });
        let (r, w) = rustix::pipe::pipe()?;
        a.send(&Frame::Forward { seq: 7, data: "AAE=".into(), passed_on: None }, &[w.as_raw_fd()])?;
        drop(w);
        let (frame, fds) = b.recv()?;
        assert!(matches!(frame, Frame::Forward { seq: 7, data, passed_on: None } if data == "AAE="));
        assert_eq!(fds.len(), 1);
        rustix::io::write(fds.first().context("no fd")?, b"through")?;
        let mut buf = [0u8; 7];
        rustix::io::read(&r, &mut buf)?;
        assert_eq!(&buf, b"through");
        // Synchronous ForwardAck round-trip.
        b.send(&Frame::ForwardAck { seq: 7 }, &[])?;
        let (ack, ack_fds) = a.recv()?;
        assert!(matches!(ack, Frame::ForwardAck { seq: 7 }) && ack_fds.is_empty());
        // A frame without any descriptors, larger than socket buffer.
        let big = "x".repeat(3 << 20);
        let (frame, fds) = std::thread::scope(|s| {
            let sender = s.spawn(|| b.send(&Frame::Ack { id: big.clone(), ok: true, error: None }, &[]));
            let got = a.recv();
            let sent = sender.join().map_err(|_| anyhow::anyhow!("the sender panicked"));
            sent.and_then(|r| r).and(got)
        })?;
        assert!(matches!(frame, Frame::Ack { id, ok: true, .. } if id == big) && fds.is_empty());
        Ok(())
    }
}
