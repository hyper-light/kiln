//! Cross-platform blue/green handover and supervisor control IPC on Unix:
//! - Unix domain sockets (`0o600` permissions in runtime dir)
//! - OS kernel peer-PID authentication (`SO_PEERCRED` on Linux, `LOCAL_PEERPID` on macOS)
//! - File descriptor passing via `SCM_RIGHTS` (`FD_CLOEXEC` enforced on receive)

use std::io::{self, BufRead as _, IoSlice, IoSliceMut, Read as _, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use nix::sys::socket::{ControlMessage, ControlMessageOwned, MsgFlags, recvmsg, sendmsg};
use serde::de::DeserializeOwned;

pub type RawTransferHandle = RawFd;
pub type OwnedTransferHandle = OwnedFd;

/// Upper bound on one JSON-line supervisor control message (matches Windows Named Pipe buffer size).
const MAX_CONTROL_LINE: u64 = 64 * 1024;

fn read_bounded_line(stream: UnixStream) -> Result<String> {
    let mut line = String::new();
    let n = io::BufReader::new(stream.take(MAX_CONTROL_LINE + 1)).read_line(&mut line)?;
    anyhow::ensure!(u64::try_from(n).unwrap_or(u64::MAX) <= MAX_CONTROL_LINE, "control message exceeds {MAX_CONTROL_LINE} bytes");
    Ok(line)
}

/// Supervisor control endpoint path for `(state_dir, args)`.
pub fn control_path(state_dir: &Path, args: &[String]) -> PathBuf {
    let tag = crate::util::sha256_hex(format!("{}\n{}", state_dir.display(), args.join(" ")).as_bytes());
    crate::harness::socket::runtime_path(&format!("supervise-{}.sock", tag.get(..16).unwrap_or("0")))
}

/// Blue/green handover endpoint path for a runner's `own_dir`.
pub fn handover_path(own_dir: &Path) -> PathBuf {
    let tag = crate::util::sha256_hex(own_dir.to_string_lossy().as_bytes());
    crate::harness::socket::runtime_path(&format!("handover-{}.sock", tag.get(..12).unwrap_or("0")))
}

/// Whether the supervisor control socket exists on disk.
pub fn control_exists(path: &Path) -> bool {
    path.exists()
}

/// OS-authenticated peer PID on a connected Unix domain stream socket.
#[cfg(target_os = "linux")]
pub fn peer_pid(stream: &UnixStream) -> io::Result<u32> {
    let cred = nix::sys::socket::getsockopt(stream, nix::sys::socket::sockopt::PeerCredentials).map_err(io::Error::from)?;
    u32::try_from(cred.pid()).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "negative peer pid"))
}

/// OS-authenticated peer PID on a connected Unix domain stream socket (`LOCAL_PEERPID` on macOS).
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn peer_pid(stream: &UnixStream) -> io::Result<u32> {
    use nix::libc;
    let mut pid: libc::pid_t = 0;
    let mut len = u32::try_from(std::mem::size_of::<libc::pid_t>()).unwrap_or(4);
    // SAFETY: valid open socket fd; `pid` and `len` are valid writable stack pointers.
    let rc = unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_LOCAL, libc::LOCAL_PEERPID, (&raw mut pid).cast(), &raw mut len) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    u32::try_from(pid).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "negative peer pid"))
}

/// Fallback for other Unix targets without `SO_PEERCRED` or `LOCAL_PEERPID`.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn peer_pid(_stream: &UnixStream) -> io::Result<u32> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "peer pid authentication unavailable"))
}

/// Supervisor control listener bound with owner-only `0o600` permissions.
pub struct ControlListener {
    listener: UnixListener,
    path: PathBuf,
}

/// Accepted supervisor control connection with OS-verified peer PID.
pub struct ControlStream {
    stream: UnixStream,
    peer: Option<u32>,
}

impl ControlListener {
    pub fn bind(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
        let _ = std::fs::remove_file(path);
        let listener = UnixListener::bind(path).with_context(|| format!("bind supervisor control at {}", path.display()))?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        Ok(Self { listener, path: path.to_path_buf() })
    }

    #[allow(clippy::disallowed_methods)] // (b) accept error backoff
    pub async fn accept(&self) -> Option<ControlStream> {
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    let peer = peer_pid(&stream).ok();
                    return Some(ControlStream { stream, peer });
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if hyper_rt::readiness::readable(self.listener.as_raw_fd()).await.is_err() {
                        crate::rt::sleep(Duration::from_millis(200)).await;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    tracing::warn!(error = %e, "supervisor control accept failed");
                    crate::rt::sleep(Duration::from_millis(500)).await;
                    return None;
                }
            }
        }
    }
}

impl Drop for ControlListener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

impl ControlStream {
    pub fn peer_pid(&self) -> Option<u32> {
        self.peer
    }

    pub async fn read_json<T: DeserializeOwned>(&self) -> Result<T> {
        let s = self.stream.try_clone()?;
        let line = crate::rt::blocking(move || -> Result<String> {
            s.set_nonblocking(false)?;
            s.set_read_timeout(Some(Duration::from_secs(10)))?;
            read_bounded_line(s)
        })
        .await??;
        Ok(serde_json::from_str(&line)?)
    }

    pub async fn write_json(self, v: &serde_json::Value) {
        let mut line = v.to_string();
        line.push('\n');
        let _ = crate::rt::blocking(move || {
            let mut s = self.stream;
            let _ = s.set_nonblocking(false);
            let _ = s.set_write_timeout(Some(Duration::from_secs(10)));
            s.write_all(line.as_bytes())
        })
        .await;
    }
}

/// Blocking JSON-line request/response to the supervisor control socket.
pub fn control_ask(path: &Path, req: &serde_json::Value) -> Result<serde_json::Value> {
    let mut s = UnixStream::connect(path).with_context(|| format!("reach the supervisor at {}", path.display()))?;
    s.set_read_timeout(Some(Duration::from_secs(30)))?;
    s.set_write_timeout(Some(Duration::from_secs(30)))?;
    let mut line = req.to_string();
    line.push('\n');
    s.write_all(line.as_bytes())?;
    let answer = read_bounded_line(s)?;
    let v: serde_json::Value = serde_json::from_str(&answer).context("the supervisor's answer")?;
    if v.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
        bail!("{}", v.get("error").and_then(serde_json::Value::as_str).unwrap_or("the supervisor refused"));
    }
    Ok(v)
}

/// Blue's handover listener with owner-only `0o600` permissions and kernel peer-PID verification.
pub struct HandoverListener {
    listener: UnixListener,
    path: PathBuf,
}

impl HandoverListener {
    pub fn bind(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
        let _ = std::fs::remove_file(path);
        let listener = UnixListener::bind(path).with_context(|| format!("listen at {}", path.display()))?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        Ok(Self { listener, path: path.to_path_buf() })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Blocking accept loop for one connection from `expected_pid`, verifying the OS-authenticated
    /// peer PID before returning. Returns `Ok(None)` if `poll_until` elapsed without a matching peer.
    pub fn accept_for_pid(&self, expected_pid: u32, poll_until: Instant) -> Result<Option<HandoverConn>> {
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    match peer_pid(&stream) {
                        Ok(actual) if actual == expected_pid => {
                            stream.set_nonblocking(false)?;
                            stream.set_read_timeout(Some(crate::bluegreen::HANDOVER_IO_TIMEOUT))?;
                            return Ok(Some(HandoverConn { stream }));
                        }
                        Ok(actual) => {
                            tracing::warn!(actual, expected = expected_pid, "handover connection from unexpected peer pid; rejected");
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, expected = expected_pid, "handover connection failed peer pid authentication; rejected");
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            }
            if Instant::now() >= poll_until {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for HandoverListener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Connected blue/green handover stream capable of sending and receiving `SCM_RIGHTS` file descriptors.
pub struct HandoverConn {
    stream: UnixStream,
}

impl HandoverConn {
    pub fn connect(path: &Path) -> Result<Self> {
        let stream = UnixStream::connect(path).with_context(|| format!("reach the runner being upgraded at {}", path.display()))?;
        Ok(Self { stream })
    }

    #[cfg(test)]
    pub fn pair() -> io::Result<(Self, Self)> {
        let (a, b) = UnixStream::pair()?;
        Ok((Self { stream: a }, Self { stream: b }))
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.stream.set_read_timeout(timeout)
    }

    pub fn peer_pid(&self) -> Option<u32> {
        peer_pid(&self.stream).ok()
    }

    pub fn send_raw(&self, payload: &[u8], handles: &[RawTransferHandle]) -> Result<()> {
        let len = u32::try_from(payload.len())?.to_be_bytes();
        let iov = [IoSlice::new(&len)];
        let cmsgs = if handles.is_empty() { Vec::new() } else { vec![ControlMessage::ScmRights(handles)] };
        let sent = sendmsg::<()>(self.stream.as_raw_fd(), &iov, &cmsgs, MsgFlags::empty(), None)?;
        if let Some(rest) = len.get(sent..)
            && !rest.is_empty()
        {
            (&self.stream).write_all(rest)?;
        }
        (&self.stream).write_all(payload)?;
        Ok(())
    }

    pub fn recv_raw(&self, max_frame: usize) -> Result<(Vec<u8>, Vec<OwnedTransferHandle>)> {
        let mut len = [0u8; 4];
        let mut got = 0usize;
        let mut fds: Vec<OwnedFd> = Vec::new();
        while got < len.len() {
            let mut space = nix::cmsg_space!([RawFd; 8]);
            let (n, mut taken) = {
                let Some(rest) = len.get_mut(got..) else { break };
                let mut iov = [IoSliceMut::new(rest)];
                let msg = recvmsg::<()>(self.stream.as_raw_fd(), &mut iov, Some(&mut space), MsgFlags::empty())?;
                let mut taken = Vec::new();
                for c in msg.cmsgs()? {
                    if let ControlMessageOwned::ScmRights(raw) = c {
                        taken.extend(raw);
                    }
                }
                (msg.bytes, taken)
            };
            for raw in taken.drain(..) {
                #[allow(unsafe_code)]
                // SAFETY: the kernel just installed `raw` in this process for this message (`SCM_RIGHTS`).
                fds.push(unsafe { OwnedFd::from_raw_fd(raw) });
            }
            if n == 0 {
                bail!("the other runner closed the connection");
            }
            got += n;
        }
        for fd in &fds {
            rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::CLOEXEC)?;
        }
        let n = usize::try_from(u32::from_be_bytes(len))?;
        anyhow::ensure!(n <= max_frame, "a frame of {n} bytes is too large");
        let mut buf = vec![0u8; n];
        (&self.stream).read_exact(&mut buf)?;
        Ok((buf, fds))
    }
}
