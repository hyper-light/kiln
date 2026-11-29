//! Cross-platform blue/green handover and supervisor control IPC on Windows:
//! - Named Pipes (`\\.\pipe\kiln-sup-*`, `\\.\pipe\kiln-handover-*`) with owner-SID-only DACL
//! - OS kernel peer-PID authentication (`GetNamedPipeClientProcessId` / `GetNamedPipeServerProcessId`)
//! - Overlapped (`FILE_FLAG_OVERLAPPED`) handover connect/read/write honoring deadlines and timeouts
//! - Live handle transfer via `OpenProcess(PROCESS_DUP_HANDLE)` + `DuplicateHandle` with leak-free rollback

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::fs::File;
use std::io::{self, BufRead as _, Write as _};
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use serde::de::DeserializeOwned;

pub type RawTransferHandle = u64;
pub type OwnedTransferHandle = OwnedHandle;

#[repr(C)]
struct SecurityAttributes {
    n_length: u32,
    lp_security_descriptor: *mut c_void,
    b_inherit_handle: i32,
}

#[repr(C)]
struct Overlapped {
    internal: usize,
    internal_high: usize,
    offset: u32,
    offset_high: u32,
    h_event: *mut c_void,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateNamedPipeW(
        name: *const u16,
        open_mode: u32,
        pipe_mode: u32,
        max_instances: u32,
        out_buffer_size: u32,
        in_buffer_size: u32,
        default_timeout: u32,
        security_attributes: *const SecurityAttributes,
    ) -> *mut c_void;
    fn ConnectNamedPipe(pipe: *mut c_void, overlapped: *mut Overlapped) -> i32;
    fn WaitNamedPipeW(name: *const u16, timeout_ms: u32) -> i32;
    fn CreateFileW(
        name: *const u16,
        desired_access: u32,
        share_mode: u32,
        security_attributes: *const SecurityAttributes,
        creation_disposition: u32,
        flags_and_attributes: u32,
        template_file: *mut c_void,
    ) -> *mut c_void;
    fn CreateEventW(
        event_attributes: *const c_void,
        manual_reset: i32,
        initial_state: i32,
        name: *const u16,
    ) -> *mut c_void;
    fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32;
    fn GetOverlappedResult(
        file: *mut c_void,
        overlapped: *const Overlapped,
        transferred: *mut u32,
        wait: i32,
    ) -> i32;
    fn CancelIoEx(file: *mut c_void, overlapped: *const Overlapped) -> i32;
    fn ReadFile(
        file: *mut c_void,
        buffer: *mut c_void,
        to_read: u32,
        read: *mut u32,
        overlapped: *mut Overlapped,
    ) -> i32;
    fn WriteFile(
        file: *mut c_void,
        buffer: *const c_void,
        to_write: u32,
        written: *mut u32,
        overlapped: *mut Overlapped,
    ) -> i32;
    fn GetNamedPipeClientProcessId(pipe: *mut c_void, client_pid: *mut u32) -> i32;
    fn GetNamedPipeServerProcessId(pipe: *mut c_void, server_pid: *mut u32) -> i32;
    fn GetCurrentProcess() -> *mut c_void;
    fn OpenProcess(desired_access: u32, inherit: i32, process_id: u32) -> *mut c_void;
    fn DuplicateHandle(
        src_proc: *mut c_void,
        src_handle: *mut c_void,
        dst_proc: *mut c_void,
        dst_handle: *mut *mut c_void,
        desired_access: u32,
        inherit: i32,
        options: u32,
    ) -> i32;
    fn CloseHandle(handle: *mut c_void) -> i32;
    fn GetLastError() -> u32;
    fn LocalFree(hmem: *mut c_void) -> *mut c_void;
    fn FlushFileBuffers(file: *mut c_void) -> i32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        string_sd: *const u16,
        sd_revision: u32,
        sd: *mut *mut c_void,
        sd_size: *mut u32,
    ) -> i32;
}

const INVALID_HANDLE_VALUE: *mut c_void = -1isize as *mut c_void;
const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
const PIPE_READMODE_BYTE: u32 = 0x0000_0000;
const PIPE_WAIT: u32 = 0x0000_0000;
const PIPE_REJECT_REMOTE_CLIENTS: u32 = 0x0000_0008;
const PIPE_UNLIMITED_INSTANCES: u32 = 255;
const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const OPEN_EXISTING: u32 = 3;
const ERROR_BROKEN_PIPE: u32 = 109;
const ERROR_SEM_TIMEOUT: u32 = 121;
const ERROR_PIPE_BUSY: u32 = 231;
const ERROR_PIPE_CONNECTED: u32 = 535;
const ERROR_OPERATION_ABORTED: u32 = 995;
const ERROR_IO_PENDING: u32 = 997;
const WAIT_OBJECT_0: u32 = 0x0000_0000;
const WAIT_TIMEOUT: u32 = 0x0000_0102;
const INFINITE: u32 = 0xFFFF_FFFF;
const SDDL_REVISION_1: u32 = 1;
const PROCESS_DUP_HANDLE: u32 = 0x0040;
const DUPLICATE_CLOSE_SOURCE: u32 = 0x0000_0001;
const DUPLICATE_SAME_ACCESS: u32 = 0x0000_0002;
const PIPE_BUF: u32 = 64 * 1024;
/// Protected DACL granting full access only to the owner (OW) and LocalSystem (SY).
const OWNER_ONLY_SDDL: &str = "D:P(A;;GA;;;OW)(A;;GA;;;SY)";

fn to_wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

fn path_wide(p: &Path) -> Vec<u16> {
    p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

/// RAII wrapper for a Win32 security descriptor allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
struct OwnerSd(*mut c_void);

impl OwnerSd {
    fn new() -> io::Result<Self> {
        let sddl = to_wide(OWNER_ONLY_SDDL);
        let mut sd: *mut c_void = std::ptr::null_mut();
        // SAFETY: valid NUL-terminated UTF-16 string and valid out pointer.
        let ok = unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &raw mut sd, std::ptr::null_mut()) };
        if ok == 0 || sd.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(sd))
    }

    fn attrs(&self) -> SecurityAttributes {
        SecurityAttributes {
            n_length: u32::try_from(std::mem::size_of::<SecurityAttributes>()).unwrap_or(24),
            lp_security_descriptor: self.0,
            b_inherit_handle: 0,
        }
    }
}

impl Drop for OwnerSd {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
            unsafe { LocalFree(self.0) };
        }
    }
}

/// RAII wrapper for a Win32 manual-reset event handle used in overlapped I/O.
struct WinEvent(*mut c_void);

impl WinEvent {
    fn new_manual_reset() -> io::Result<Self> {
        // SAFETY: null security attrs and name; manual-reset = 1, initial state = nonsignaled.
        let h = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(h))
    }

    fn raw(&self) -> *mut c_void {
        self.0
    }
}

impl Drop for WinEvent {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: handle created by CreateEventW and owned exclusively here.
            unsafe { CloseHandle(self.0) };
        }
    }
}

/// RAII wrapper for a remote process handle opened via `OpenProcess`.
struct ProcHandle(*mut c_void);

impl ProcHandle {
    fn open(pid: u32) -> io::Result<Self> {
        // SAFETY: Win32 OpenProcess with PROCESS_DUP_HANDLE on authenticated peer PID.
        let h = unsafe { OpenProcess(PROCESS_DUP_HANDLE, 0, pid) };
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(h))
    }

    fn raw(&self) -> *mut c_void {
        self.0
    }
}

impl Drop for ProcHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: handle opened by OpenProcess and owned exclusively here.
            unsafe { CloseHandle(self.0) };
        }
    }
}

fn create_pipe_instance(name: &[u16], first: bool, overlapped: bool) -> io::Result<OwnedHandle> {
    let sd = OwnerSd::new()?;
    let sa = sd.attrs();
    let mut open = PIPE_ACCESS_DUPLEX;
    if first {
        open |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    if overlapped {
        open |= FILE_FLAG_OVERLAPPED;
    }
    let mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
    // SAFETY: valid NUL-terminated UTF-16 pipe name and owner-only security descriptor.
    let h = unsafe { CreateNamedPipeW(name.as_ptr(), open, mode, PIPE_UNLIMITED_INSTANCES, PIPE_BUF, PIPE_BUF, 5_000, &raw const sa) };
    if h == INVALID_HANDLE_VALUE || h.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: newly created named pipe handle owned solely here.
    Ok(unsafe { OwnedHandle::from_raw_handle(h.cast()) })
}

fn connect_pipe_client(path: &Path, wait_ms: u32, overlapped: bool) -> io::Result<OwnedHandle> {
    let wide = path_wide(path);
    let flags = if overlapped { FILE_FLAG_OVERLAPPED } else { 0 };
    let deadline = Instant::now() + Duration::from_millis(u64::from(wait_ms));
    loop {
        // SAFETY: valid NUL-terminated UTF-16 pipe path.
        let h = unsafe { CreateFileW(wide.as_ptr(), GENERIC_READ | GENERIC_WRITE, 0, std::ptr::null(), OPEN_EXISTING, flags, std::ptr::null_mut()) };
        if h != INVALID_HANDLE_VALUE && !h.is_null() {
            // SAFETY: valid newly opened handle owned solely here.
            return Ok(unsafe { OwnedHandle::from_raw_handle(h.cast()) });
        }
        let err = unsafe { GetLastError() };
        if err == ERROR_PIPE_BUSY && Instant::now() < deadline {
            let rem = deadline.saturating_duration_since(Instant::now()).as_millis();
            let step = u32::try_from(rem.min(500)).unwrap_or(500).max(1);
            // SAFETY: valid NUL-terminated pipe path.
            let _ = unsafe { WaitNamedPipeW(wide.as_ptr(), step) };
            continue;
        }
        return Err(io::Error::from_raw_os_error(err as i32));
    }
}

/// Overlapped `ConnectNamedPipe` bounded by `poll_until`. Always cancels and drains
/// `GetOverlappedResult(..., TRUE)` before returning so stack-local `Overlapped` is never
/// touched by the kernel after return.
fn overlapped_connect(handle: RawHandle, poll_until: Instant) -> io::Result<bool> {
    let ev = WinEvent::new_manual_reset()?;
    let mut ov = Overlapped { internal: 0, internal_high: 0, offset: 0, offset_high: 0, h_event: ev.raw() };
    // SAFETY: `handle` is opened with `FILE_FLAG_OVERLAPPED`; `ov` lives through completion/cancel.
    let ok = unsafe { ConnectNamedPipe(handle.cast(), &raw mut ov) };
    if ok != 0 {
        return Ok(true);
    }
    let err = unsafe { GetLastError() };
    if err == ERROR_PIPE_CONNECTED {
        return Ok(true);
    }
    if err != ERROR_IO_PENDING {
        return Err(io::Error::from_raw_os_error(err as i32));
    }
    let wait_ms = u32::try_from(poll_until.saturating_duration_since(Instant::now()).as_millis().min(u128::from(u32::MAX - 1))).unwrap_or(u32::MAX - 1);
    // SAFETY: valid event handle.
    let wait = unsafe { WaitForSingleObject(ev.raw(), wait_ms) };
    let mut transferred = 0u32;
    if wait == WAIT_OBJECT_0 {
        // SAFETY: overlapped operation signaled; `ov` still pinned on stack.
        if unsafe { GetOverlappedResult(handle.cast(), &raw const ov, &raw mut transferred, 1) } != 0 {
            return Ok(true);
        }
        return Err(io::Error::last_os_error());
    }
    // Timeout or wait error: cancel pending I/O and ALWAYS wait for kernel completion before dropping `ov`.
    // SAFETY: valid pipe handle and pending overlapped pointer.
    unsafe { CancelIoEx(handle.cast(), &raw const ov) };
    let done = unsafe { GetOverlappedResult(handle.cast(), &raw const ov, &raw mut transferred, 1) };
    if done != 0 {
        return Ok(true);
    }
    let final_err = unsafe { GetLastError() };
    if final_err == ERROR_OPERATION_ABORTED || wait == WAIT_TIMEOUT {
        return Ok(false);
    }
    Err(io::Error::from_raw_os_error(final_err as i32))
}

/// Overlapped exact read honoring an optional timeout via `CreateEventW` + `WaitForSingleObject`
/// + `CancelIoEx` + `GetOverlappedResult(..., TRUE)`.
fn overlapped_read_exact(handle: RawHandle, mut buf: &mut [u8], timeout: Option<Duration>) -> io::Result<()> {
    let deadline = timeout.map(|d| Instant::now() + d);
    while !buf.is_empty() {
        let ev = WinEvent::new_manual_reset()?;
        let mut ov = Overlapped { internal: 0, internal_high: 0, offset: 0, offset_high: 0, h_event: ev.raw() };
        let chunk_len = u32::try_from(buf.len().min(usize::try_from(PIPE_BUF).unwrap_or(65536))).unwrap_or(PIPE_BUF);
        let mut read = 0u32;
        // SAFETY: `handle` opened with `FILE_FLAG_OVERLAPPED`, `buf` and `ov` remain valid until I/O finishes.
        let ok = unsafe { ReadFile(handle.cast(), buf.as_mut_ptr().cast(), chunk_len, &raw mut read, &raw mut ov) };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            if err == ERROR_IO_PENDING {
                let wait_ms = match deadline {
                    Some(d) => u32::try_from(d.saturating_duration_since(Instant::now()).as_millis().min(u128::from(u32::MAX - 1))).unwrap_or(u32::MAX - 1),
                    None => INFINITE,
                };
                // SAFETY: valid event handle.
                let wait = unsafe { WaitForSingleObject(ev.raw(), wait_ms) };
                if wait == WAIT_OBJECT_0 {
                    // SAFETY: overlapped operation signaled; retrieve byte count.
                    if unsafe { GetOverlappedResult(handle.cast(), &raw const ov, &raw mut read, 1) } == 0 {
                        let res_err = unsafe { GetLastError() };
                        if res_err == ERROR_BROKEN_PIPE {
                            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "handover peer closed pipe"));
                        }
                        return Err(io::Error::from_raw_os_error(res_err as i32));
                    }
                } else {
                    // SAFETY: cancel pending I/O and block until kernel releases `ov` and `buf`.
                    unsafe { CancelIoEx(handle.cast(), &raw const ov) };
                    let completed = unsafe { GetOverlappedResult(handle.cast(), &raw const ov, &raw mut read, 1) };
                    if completed == 0 {
                        let final_err = unsafe { GetLastError() };
                        if final_err == ERROR_OPERATION_ABORTED || wait == WAIT_TIMEOUT {
                            return Err(io::Error::new(io::ErrorKind::TimedOut, "handover pipe read timed out"));
                        }
                        if final_err == ERROR_BROKEN_PIPE {
                            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "handover peer closed pipe"));
                        }
                        return Err(io::Error::from_raw_os_error(final_err as i32));
                    }
                }
            } else if err == ERROR_BROKEN_PIPE {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "handover peer closed pipe"));
            } else {
                return Err(io::Error::from_raw_os_error(err as i32));
            }
        }
        let n = usize::try_from(read).unwrap_or(0);
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "handover peer closed pipe"));
        }
        let Some(rest) = buf.get_mut(n..) else {
            return Err(io::Error::other("short slice during pipe read"));
        };
        buf = rest;
    }
    Ok(())
}

/// Overlapped complete write for a pipe opened with `FILE_FLAG_OVERLAPPED`.
fn overlapped_write_all(handle: RawHandle, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        let ev = WinEvent::new_manual_reset()?;
        let mut ov = Overlapped { internal: 0, internal_high: 0, offset: 0, offset_high: 0, h_event: ev.raw() };
        let chunk_len = u32::try_from(buf.len().min(usize::try_from(PIPE_BUF).unwrap_or(65536))).unwrap_or(PIPE_BUF);
        let mut written = 0u32;
        // SAFETY: `handle` opened with `FILE_FLAG_OVERLAPPED`, `buf` and `ov` live through completion.
        let ok = unsafe { WriteFile(handle.cast(), buf.as_ptr().cast(), chunk_len, &raw mut written, &raw mut ov) };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            if err == ERROR_IO_PENDING {
                // SAFETY: wait for overlapped write to complete before releasing stack-local `ov`.
                if unsafe { GetOverlappedResult(handle.cast(), &raw const ov, &raw mut written, 1) } == 0 {
                    return Err(io::Error::last_os_error());
                }
            } else {
                return Err(io::Error::from_raw_os_error(err as i32));
            }
        }
        let n = usize::try_from(written).unwrap_or(0);
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "handover pipe wrote zero bytes"));
        }
        let Some(rest) = buf.get(n..) else {
            return Err(io::Error::other("short slice during pipe write"));
        };
        buf = rest;
    }
    Ok(())
}

fn close_remote_handles(target_proc: *mut c_void, handles: &[u64]) {
    for &h in handles {
        let remote = h as usize as *mut c_void;
        if !remote.is_null() && remote != INVALID_HANDLE_VALUE {
            // SAFETY: closes handle previously duplicated into `target_proc` on partial failure.
            unsafe {
                DuplicateHandle(
                    target_proc,
                    remote,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    0,
                    0,
                    DUPLICATE_CLOSE_SOURCE,
                );
            }
        }
    }
}

fn pipe_client_pid(handle: RawHandle) -> io::Result<u32> {
    let mut pid = 0u32;
    // SAFETY: valid server-side pipe handle and stack pointer.
    if unsafe { GetNamedPipeClientProcessId(handle.cast(), &raw mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(pid)
}

fn pipe_server_pid(handle: RawHandle) -> io::Result<u32> {
    let mut pid = 0u32;
    // SAFETY: valid client-side pipe handle and stack pointer.
    if unsafe { GetNamedPipeServerProcessId(handle.cast(), &raw mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(pid)
}

/// Supervisor control Named Pipe path for `(state_dir, args)`.
pub fn control_path(state_dir: &Path, args: &[String]) -> PathBuf {
    let tag = crate::util::sha256_hex(format!("{}\n{}", state_dir.display(), args.join(" ")).as_bytes());
    PathBuf::from(format!(r"\\.\pipe\kiln-sup-{}", tag.get(..16).unwrap_or("0")))
}

/// Blue/green handover Named Pipe path for a runner's `own_dir`.
pub fn handover_path(own_dir: &Path) -> PathBuf {
    let tag = crate::util::sha256_hex(own_dir.to_string_lossy().as_bytes());
    PathBuf::from(format!(r"\\.\pipe\kiln-handover-{}", tag.get(..12).unwrap_or("0")))
}

/// Whether the supervisor control Named Pipe is currently listening.
pub fn control_exists(path: &Path) -> bool {
    let wide = path_wide(path);
    // SAFETY: valid NUL-terminated pipe name; timeout 0 probes availability without blocking.
    if unsafe { WaitNamedPipeW(wide.as_ptr(), 0) } != 0 {
        return true;
    }
    let err = unsafe { GetLastError() };
    err == ERROR_SEM_TIMEOUT || err == ERROR_PIPE_BUSY
}

/// Supervisor control Named Pipe listener. Keeps at least one DACL-protected listening instance
/// open in the kernel namespace at all times (never leaving a zero-instance window).
pub struct ControlListener {
    name: Vec<u16>,
    first: parking_lot::Mutex<Option<OwnedHandle>>,
}

/// Accepted supervisor control Named Pipe connection with OS-verified client PID.
pub struct ControlStream {
    file: File,
    peer: Option<u32>,
}

impl ControlListener {
    pub fn bind(path: &Path) -> Result<Self> {
        let name = path_wide(path);
        let first = create_pipe_instance(&name, true, false).with_context(|| format!("create supervisor control pipe {}", path.display()))?;
        Ok(Self { name, first: parking_lot::Mutex::new(Some(first)) })
    }

    #[allow(clippy::disallowed_methods)] // (b) accept error backoff
    pub async fn accept(&self) -> Option<ControlStream> {
        // Take the listening instance and IMMEDIATELY create its replacement in `self.first`
        // BEFORE awaiting a client or returning `ControlStream`, ensuring at least one
        // DACL-protected listening instance ALWAYS exists in the Windows kernel namespace.
        let pipe = {
            let mut slot = self.first.lock();
            let current = match slot.take() {
                Some(h) => Ok(h),
                None => create_pipe_instance(&self.name, false, false),
            };
            if current.is_ok() {
                match create_pipe_instance(&self.name, false, false) {
                    Ok(replacement) => *slot = Some(replacement),
                    Err(e) => tracing::warn!(error = %e, "failed to pre-create replacement supervisor control pipe instance"),
                }
            }
            current
        };
        let pipe = match pipe {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!(error = %e, "supervisor control pipe creation failed");
                crate::rt::sleep(Duration::from_millis(500)).await;
                return None;
            }
        };
        let accepted = crate::rt::blocking(move || -> io::Result<ControlStream> {
            // SAFETY: valid synchronous server-side pipe handle on blocking pool.
            let ok = unsafe { ConnectNamedPipe(pipe.as_raw_handle().cast(), std::ptr::null_mut()) };
            if ok == 0 {
                let err = unsafe { GetLastError() };
                if err != ERROR_PIPE_CONNECTED {
                    return Err(io::Error::from_raw_os_error(err as i32));
                }
            }
            let peer = pipe_client_pid(pipe.as_raw_handle()).ok();
            let file = File::from(pipe);
            Ok(ControlStream { file, peer })
        })
        .await;
        match accepted {
            Ok(Ok(stream)) => Some(stream),
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "supervisor control pipe accept failed");
                crate::rt::sleep(Duration::from_millis(200)).await;
                None
            }
            Err(_) => None,
        }
    }
}

impl ControlStream {
    pub fn peer_pid(&self) -> Option<u32> {
        self.peer
    }

    pub async fn read_json<T: DeserializeOwned>(&self) -> Result<T> {
        let f = self.file.try_clone()?;
        let line = crate::rt::blocking(move || -> Result<String> {
            let mut line = String::new();
            io::BufReader::new(f).read_line(&mut line)?;
            Ok(line)
        })
        .await??;
        Ok(serde_json::from_str(&line)?)
    }

    pub async fn write_json(self, v: &serde_json::Value) {
        let mut line = v.to_string();
        line.push('\n');
        let _ = crate::rt::blocking(move || {
            let mut f = self.file;
            let _ = f.write_all(line.as_bytes());
            // SAFETY: valid open pipe handle.
            unsafe { FlushFileBuffers(f.as_raw_handle().cast()) };
        })
        .await;
    }
}

/// Blocking JSON-line request/response over the supervisor control Named Pipe.
pub fn control_ask(path: &Path, req: &serde_json::Value) -> Result<serde_json::Value> {
    let handle = connect_pipe_client(path, 30_000, false).with_context(|| format!("reach the supervisor at {}", path.display()))?;
    let mut f = File::from(handle);
    let mut line = req.to_string();
    line.push('\n');
    f.write_all(line.as_bytes())?;
    f.flush()?;
    let mut answer = String::new();
    io::BufReader::new(f).read_line(&mut answer)?;
    let v: serde_json::Value = serde_json::from_str(&answer).context("the supervisor's answer")?;
    if v.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
        bail!("{}", v.get("error").and_then(serde_json::Value::as_str).unwrap_or("the supervisor refused"));
    }
    Ok(v)
}

/// Blue's overlapped handover Named Pipe listener with owner-SID DACL and `GetNamedPipeClientProcessId` verification.
pub struct HandoverListener {
    path: PathBuf,
    name: Vec<u16>,
    first: parking_lot::Mutex<Option<OwnedHandle>>,
}

impl HandoverListener {
    pub fn bind(path: &Path) -> Result<Self> {
        let name = path_wide(path);
        let first = create_pipe_instance(&name, true, true).with_context(|| format!("listen at {}", path.display()))?;
        Ok(Self { path: path.to_path_buf(), name, first: parking_lot::Mutex::new(Some(first)) })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Overlapped accept waiting up to `poll_until` for `expected_pid` on the Named Pipe.
    /// Returns `Ok(None)` cleanly on timeout or unexpected peer PID, retaining the pipe instance
    /// across timeout ticks so candidate crashes and readiness deadlines are detected promptly.
    pub fn accept_for_pid(&self, expected_pid: u32, poll_until: Instant) -> Result<Option<HandoverConn>> {
        let pipe = match self.first.lock().take() {
            Some(h) => h,
            None => create_pipe_instance(&self.name, false, true)?,
        };
        let connected = match overlapped_connect(pipe.as_raw_handle(), poll_until) {
            Ok(c) => c,
            Err(e) => return Err(e.into()),
        };
        if !connected {
            // Preserve the listening pipe instance for the next readiness poll tick.
            *self.first.lock() = Some(pipe);
            return Ok(None);
        }
        let actual = pipe_client_pid(pipe.as_raw_handle())?;
        if actual != expected_pid {
            tracing::warn!(actual, expected = expected_pid, "handover pipe connection from unexpected peer pid; rejected");
            return Ok(None);
        }
        Ok(Some(HandoverConn {
            pipe,
            peer_pid: actual,
            read_timeout: parking_lot::Mutex::new(Some(crate::bluegreen::HANDOVER_IO_TIMEOUT)),
        }))
    }
}

/// Connected blue/green overlapped handover Named Pipe capable of duplicating OS handles into the peer process.
pub struct HandoverConn {
    pipe: OwnedHandle,
    peer_pid: u32,
    read_timeout: parking_lot::Mutex<Option<Duration>>,
}

impl HandoverConn {
    pub fn connect(path: &Path) -> Result<Self> {
        let pipe = connect_pipe_client(path, 30_000, true).with_context(|| format!("reach the runner being upgraded at {}", path.display()))?;
        let peer_pid = pipe_server_pid(pipe.as_raw_handle())?;
        Ok(Self {
            pipe,
            peer_pid,
            read_timeout: parking_lot::Mutex::new(Some(crate::bluegreen::HANDOVER_IO_TIMEOUT)),
        })
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        *self.read_timeout.lock() = timeout;
        Ok(())
    }

    pub fn peer_pid(&self) -> Option<u32> {
        Some(self.peer_pid)
    }

    pub fn send_raw(&self, payload: &[u8], handles: &[RawTransferHandle]) -> Result<()> {
        let mut duplicated = Vec::with_capacity(handles.len());
        let target_proc = if !handles.is_empty() {
            let proc_h = ProcHandle::open(self.peer_pid).with_context(|| format!("OpenProcess({}) for handle handover", self.peer_pid))?;
            for &raw in handles {
                let mut dup: *mut c_void = std::ptr::null_mut();
                let src = raw as usize as *mut c_void;
                // SAFETY: valid source handle in current process, valid target process handle.
                let ok = unsafe { DuplicateHandle(GetCurrentProcess(), src, proc_h.raw(), &raw mut dup, 0, 0, DUPLICATE_SAME_ACCESS) };
                if ok == 0 {
                    let err = io::Error::last_os_error();
                    close_remote_handles(proc_h.raw(), &duplicated);
                    return Err(err).context("DuplicateHandle into handover peer");
                }
                duplicated.push(dup as usize as u64);
            }
            Some(proc_h)
        } else {
            None
        };
        let write_result = (|| -> Result<()> {
            let len = u32::try_from(payload.len())?.to_be_bytes();
            let hcount = u16::try_from(duplicated.len())?.to_be_bytes();
            let mut frame = Vec::with_capacity(6 + duplicated.len().saturating_mul(8) + payload.len());
            frame.extend_from_slice(&len);
            frame.extend_from_slice(&hcount);
            for &h in &duplicated {
                frame.extend_from_slice(&h.to_be_bytes());
            }
            frame.extend_from_slice(payload);
            overlapped_write_all(self.pipe.as_raw_handle(), &frame)?;
            Ok(())
        })();
        if let Err(e) = write_result {
            if let Some(proc_h) = target_proc {
                close_remote_handles(proc_h.raw(), &duplicated);
            }
            return Err(e);
        }
        Ok(())
    }

    pub fn recv_raw(&self, max_frame: usize) -> Result<(Vec<u8>, Vec<OwnedTransferHandle>)> {
        let timeout = *self.read_timeout.lock();
        let handle = self.pipe.as_raw_handle();
        let mut header = [0u8; 6];
        overlapped_read_exact(handle, &mut header, timeout)?;
        let [b0, b1, b2, b3, h0, h1] = header;
        let n = usize::try_from(u32::from_be_bytes([b0, b1, b2, b3]))?;
        let hcount = usize::from(u16::from_be_bytes([h0, h1]));
        anyhow::ensure!(n <= max_frame, "a frame of {n} bytes is too large");
        anyhow::ensure!(hcount <= 16, "too many handles in one handover frame ({hcount})");
        let mut owned = Vec::with_capacity(hcount);
        for _ in 0..hcount {
            let mut hbuf = [0u8; 8];
            overlapped_read_exact(handle, &mut hbuf, timeout)?;
            let raw = u64::from_be_bytes(hbuf) as usize as *mut c_void;
            if !raw.is_null() && raw != INVALID_HANDLE_VALUE {
                // SAFETY: handle duplicated into this process by authenticated peer via DuplicateHandle.
                owned.push(unsafe { OwnedHandle::from_raw_handle(raw.cast()) });
            }
        }
        let mut buf = vec![0u8; n];
        overlapped_read_exact(handle, &mut buf, timeout)?;
        Ok((buf, owned))
    }
}
