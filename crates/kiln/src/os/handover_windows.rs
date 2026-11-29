//! Cross-platform blue/green handover and supervisor control IPC on Windows:
//! - Named Pipes (`\\.\pipe\kiln-sup-*`, `\\.\pipe\kiln-handover-*`) with explicit current-user
//!   `TokenUser` SID + LocalSystem (`SY`) DACL
//! - OS kernel peer-PID authentication (`GetNamedPipeClientProcessId` / `GetNamedPipeServerProcessId`)
//! - Dedicated background overlapped acceptor thread for `ControlListener` (cancellation-safe
//!   `accept()`, zero `SHARE_FS` pool thread leaks, zero-instance pipe window prevented)
//! - Overlapped (`FILE_FLAG_OVERLAPPED`) connect/read/write adhering strictly to Win32 async I/O
//!   contracts (`lpNumberOfBytes* = NULL`, `GetOverlappedResult(..., TRUE)`, single deadlines)
//! - Live handle transfer via `OpenProcess(PROCESS_DUP_HANDLE)` + `DuplicateHandle` with leak-free rollback

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::io;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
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

#[allow(dead_code)]
#[repr(C)]
struct SidAndAttributes {
    sid: *mut c_void,
    attributes: u32,
}

#[allow(dead_code)]
#[repr(C)]
struct TokenUser {
    user: SidAndAttributes,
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
    fn SetEvent(handle: *mut c_void) -> i32;
    fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32;
    fn WaitForMultipleObjects(
        count: u32,
        handles: *const *mut c_void,
        wait_all: i32,
        milliseconds: u32,
    ) -> u32;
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
        buffer: *mut c_void,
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
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        string_sd: *const u16,
        sd_revision: u32,
        sd: *mut *mut c_void,
        sd_size: *mut u32,
    ) -> i32;
    fn OpenProcessToken(
        process_handle: *mut c_void,
        desired_access: u32,
        token_handle: *mut *mut c_void,
    ) -> i32;
    fn GetTokenInformation(
        token_handle: *mut c_void,
        token_info_class: u32,
        token_info: *mut c_void,
        token_info_len: u32,
        return_len: *mut u32,
    ) -> i32;
    fn ConvertSidToStringSidW(sid: *mut c_void, string_sid: *mut *mut u16) -> i32;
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
const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_BROKEN_PIPE: u32 = 109;
const ERROR_SEM_TIMEOUT: u32 = 121;
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
const ERROR_PIPE_BUSY: u32 = 231;
const ERROR_PIPE_CONNECTED: u32 = 535;
const ERROR_OPERATION_ABORTED: u32 = 995;
const ERROR_IO_PENDING: u32 = 997;
const WAIT_OBJECT_0: u32 = 0x0000_0000;
const WAIT_TIMEOUT: u32 = 0x0000_0102;
const INFINITE: u32 = 0xFFFF_FFFF;
const SDDL_REVISION_1: u32 = 1;
const TOKEN_QUERY: u32 = 0x0008;
const TOKEN_USER_CLASS: u32 = 1;
const PROCESS_DUP_HANDLE: u32 = 0x0040;
const DUPLICATE_CLOSE_SOURCE: u32 = 0x0000_0001;
const DUPLICATE_SAME_ACCESS: u32 = 0x0000_0002;
const PIPE_BUF: u32 = 64 * 1024;
/// Upper bound on one supervisor JSON-line control message (matches `PIPE_BUF`).
const MAX_CONTROL_LINE: usize = PIPE_BUF as usize;
/// Server-side supervisor control read/write timeout (parity with Unix `handover_unix.rs`).
const CONTROL_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Client-side supervisor control round-trip timeout (parity with Unix `handover_unix.rs`).
const CONTROL_ASK_TIMEOUT: Duration = Duration::from_secs(30);
/// Upper bound on OS handles duplicated in a single handover frame (5 process handles + journal + headroom).
const MAX_FRAME_HANDLES: usize = 16;
/// Fallback protected DACL if current token SID lookup fails: owner (`OW`) and LocalSystem (`SY`)
/// for Windows service / scheduled-task elevation parity.
const OWNER_ONLY_SDDL_FALLBACK: &str = "D:P(A;;GA;;;OW)(A;;GA;;;SY)";

fn to_wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

fn path_wide(p: &Path) -> Vec<u16> {
    p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

/// RAII guard closing a Win32 handle obtained via `OpenProcessToken`.
struct TokenHandle(*mut c_void);

impl Drop for TokenHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: handle opened by `OpenProcessToken` and owned exclusively here.
            unsafe { CloseHandle(self.0) };
        }
    }
}

/// RAII guard freeing memory allocated by Win32 `LocalAlloc` APIs (`ConvertSidToStringSidW`).
struct LocalWideStr(*mut u16);

impl Drop for LocalWideStr {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: pointer allocated by `ConvertSidToStringSidW`.
            unsafe { LocalFree(self.0.cast()) };
        }
    }
}

/// Build an explicit protected DACL granting full access ONLY to the current process token's
/// `TokenUser` SID plus LocalSystem (`SY`, for Windows service / scheduled-task elevation parity).
/// Falls back to `OWNER_ONLY_SDDL_FALLBACK` only if Win32 token lookup fails.
fn pipe_sddl() -> &'static str {
    static CACHED: OnceLock<String> = OnceLock::new();
    CACHED.get_or_init(|| {
        query_current_user_sid()
            .filter(|sid| sid.starts_with("S-1-"))
            .map_or_else(|| OWNER_ONLY_SDDL_FALLBACK.to_owned(), |sid| format!("D:P(A;;GA;;;{sid})(A;;GA;;;SY)"))
    })
}

fn query_current_user_sid() -> Option<String> {
    let mut raw_token: *mut c_void = std::ptr::null_mut();
    // SAFETY: `GetCurrentProcess()` returns the current pseudo-handle; `raw_token` is a valid out pointer.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut raw_token) } == 0 || raw_token.is_null() {
        return None;
    }
    let token = TokenHandle(raw_token);
    let mut needed = 0u32;
    // SAFETY: probing required buffer size for `TokenUser` info.
    let probe = unsafe { GetTokenInformation(token.0, TOKEN_USER_CLASS, std::ptr::null_mut(), 0, &raw mut needed) };
    if probe != 0 || unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER || needed == 0 {
        return None;
    }
    let Ok(buf_len) = usize::try_from(needed) else { return None };
    let words = buf_len.div_ceil(std::mem::size_of::<usize>());
    let mut aligned_buf = vec![0usize; words];
    let mut actual = 0u32;
    // SAFETY: `aligned_buf` is pointer-aligned and at least `needed` bytes long.
    if unsafe { GetTokenInformation(token.0, TOKEN_USER_CLASS, aligned_buf.as_mut_ptr().cast(), needed, &raw mut actual) } == 0 {
        return None;
    }
    if usize::try_from(actual).unwrap_or(0) < std::mem::size_of::<TokenUser>() {
        return None;
    }
    // SAFETY: `GetTokenInformation(TokenUser)` initializes a `TokenUser` struct at buffer start.
    let user_sid = unsafe { (*aligned_buf.as_ptr().cast::<TokenUser>()).user.sid };
    if user_sid.is_null() {
        return None;
    }
    let mut raw_str: *mut u16 = std::ptr::null_mut();
    // SAFETY: `user_sid` points inside live `aligned_buf`; `raw_str` is a valid out pointer.
    if unsafe { ConvertSidToStringSidW(user_sid, &raw mut raw_str) } == 0 || raw_str.is_null() {
        return None;
    }
    let guard = LocalWideStr(raw_str);
    let mut len = 0usize;
    // SAFETY: `ConvertSidToStringSidW` returns a NUL-terminated UTF-16 string; cap at 1024 code units.
    while len < 1024 && unsafe { *guard.0.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: `len` code units precede the NUL terminator inside the valid allocation.
    let slice = unsafe { std::slice::from_raw_parts(guard.0, len) };
    Some(String::from_utf16_lossy(slice))
}

/// RAII wrapper for a Win32 security descriptor allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
struct OwnerSd(*mut c_void);

impl OwnerSd {
    fn new() -> io::Result<Self> {
        let sddl = to_wide(pipe_sddl());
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

/// RAII wrapper for a Win32 manual-reset event handle used in overlapped I/O and thread shutdown.
struct WinEvent(*mut c_void);

// SAFETY: Win32 event handles are thread-safe kernel objects (`SetEvent` / `WaitFor*` across threads).
unsafe impl Send for WinEvent {}
// SAFETY: Win32 event handles are thread-safe kernel objects.
unsafe impl Sync for WinEvent {}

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

    fn set(&self) {
        if !self.0.is_null() {
            // SAFETY: valid event handle owned here.
            unsafe { SetEvent(self.0) };
        }
    }

    fn is_set(&self) -> bool {
        // SAFETY: valid event handle; 0 ms wait polls signaled state without blocking.
        !self.0.is_null() && unsafe { WaitForSingleObject(self.0, 0) } == WAIT_OBJECT_0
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
    let now = Instant::now();
    let deadline = now + Duration::from_millis(u64::from(wait_ms));
    // Briefly retry `ERROR_FILE_NOT_FOUND` within a bounded window so transient pipe-instance
    // startup races succeed without stalling 30s when a pipe genuinely does not exist.
    let not_found_deadline = now + Duration::from_millis(u64::from(wait_ms.min(2_000)));
    loop {
        // SAFETY: valid NUL-terminated UTF-16 pipe path.
        let h = unsafe { CreateFileW(wide.as_ptr(), GENERIC_READ | GENERIC_WRITE, 0, std::ptr::null(), OPEN_EXISTING, flags, std::ptr::null_mut()) };
        if h != INVALID_HANDLE_VALUE && !h.is_null() {
            // SAFETY: valid newly opened handle owned solely here.
            return Ok(unsafe { OwnedHandle::from_raw_handle(h.cast()) });
        }
        let err = unsafe { GetLastError() };
        let cur = Instant::now();
        if err == ERROR_PIPE_BUSY && cur < deadline {
            let rem = deadline.saturating_duration_since(cur).as_millis();
            let step = u32::try_from(rem.min(500)).unwrap_or(500).max(1);
            // SAFETY: valid NUL-terminated pipe path.
            let _ = unsafe { WaitNamedPipeW(wide.as_ptr(), step) };
            continue;
        }
        if err == ERROR_FILE_NOT_FOUND && cur < not_found_deadline {
            let rem = not_found_deadline.saturating_duration_since(cur);
            std::thread::sleep(rem.min(Duration::from_millis(25)));
            continue;
        }
        return Err(io::Error::from_raw_os_error(err as i32));
    }
}

fn remaining_wait_ms(deadline: Option<Instant>) -> u32 {
    match deadline {
        Some(d) => u32::try_from(d.saturating_duration_since(Instant::now()).as_millis().min(u128::from(u32::MAX - 1))).unwrap_or(u32::MAX - 1),
        None => INFINITE,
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
    let wait_ms = remaining_wait_ms(Some(poll_until));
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

/// Overlapped `ConnectNamedPipe` interruptible immediately via `shutdown` event.
/// Returns `Ok(true)` on client connection, `Ok(false)` when `shutdown` is signaled.
fn overlapped_connect_or_shutdown(handle: RawHandle, shutdown: &WinEvent) -> io::Result<bool> {
    if shutdown.is_set() {
        return Ok(false);
    }
    let ev = WinEvent::new_manual_reset()?;
    let mut ov = Overlapped { internal: 0, internal_high: 0, offset: 0, offset_high: 0, h_event: ev.raw() };
    // SAFETY: `handle` opened with `FILE_FLAG_OVERLAPPED`; `ov` lives through completion/cancel.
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
    let handles = [ev.raw(), shutdown.raw()];
    // SAFETY: both handles are valid live Win32 event handles.
    let wait = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
    let mut transferred = 0u32;
    if wait == WAIT_OBJECT_0 {
        // SAFETY: overlapped operation signaled; `ov` still pinned on stack.
        if unsafe { GetOverlappedResult(handle.cast(), &raw const ov, &raw mut transferred, 1) } != 0 {
            return Ok(true);
        }
        return Err(io::Error::last_os_error());
    }
    // Shutdown signaled (or wait failed): cancel pending I/O and drain `GetOverlappedResult(..., TRUE)`
    // before returning so stack-local `ov` is never touched by the kernel after return.
    // SAFETY: valid pipe handle and pending overlapped pointer.
    unsafe { CancelIoEx(handle.cast(), &raw const ov) };
    let done = unsafe { GetOverlappedResult(handle.cast(), &raw const ov, &raw mut transferred, 1) };
    if shutdown.is_set() {
        return Ok(false);
    }
    if done != 0 {
        return Ok(true);
    }
    let final_err = unsafe { GetLastError() };
    if final_err == ERROR_OPERATION_ABORTED {
        return Ok(false);
    }
    Err(io::Error::from_raw_os_error(final_err as i32))
}

/// Single overlapped read honoring an optional absolute `deadline`. Strictly obeys the Win32
/// `FILE_FLAG_OVERLAPPED` contract: passes `NULL` for `lpNumberOfBytesRead` and always retrieves
/// the byte count via `GetOverlappedResult(..., TRUE)`. Returns `Ok(0)` on clean EOF / broken pipe.
fn overlapped_read_some(handle: RawHandle, buf: &mut [u8], deadline: Option<Instant>) -> io::Result<usize> {
    if buf.is_empty() {
        return Ok(0);
    }
    let ev = WinEvent::new_manual_reset()?;
    let mut ov = Overlapped { internal: 0, internal_high: 0, offset: 0, offset_high: 0, h_event: ev.raw() };
    let chunk_len = u32::try_from(buf.len().min(usize::try_from(PIPE_BUF).unwrap_or(65536))).unwrap_or(PIPE_BUF);
    let mut read = 0u32;
    // SAFETY: `handle` opened with `FILE_FLAG_OVERLAPPED`, `lpNumberOfBytesRead` is NULL per
    // Microsoft Learn overlapped I/O contract, and `buf` + `ov` stay valid through completion.
    let ok = unsafe { ReadFile(handle.cast(), buf.as_mut_ptr().cast(), chunk_len, std::ptr::null_mut(), &raw mut ov) };
    if ok != 0 {
        // SAFETY: synchronous completion on overlapped handle; retrieve exact count via `GetOverlappedResult`.
        if unsafe { GetOverlappedResult(handle.cast(), &raw const ov, &raw mut read, 1) } == 0 {
            let err = unsafe { GetLastError() };
            if err == ERROR_BROKEN_PIPE {
                return Ok(0);
            }
            return Err(io::Error::from_raw_os_error(err as i32));
        }
        return Ok(usize::try_from(read).unwrap_or(0));
    }
    let err = unsafe { GetLastError() };
    if err == ERROR_BROKEN_PIPE {
        return Ok(0);
    }
    if err != ERROR_IO_PENDING {
        return Err(io::Error::from_raw_os_error(err as i32));
    }
    let wait_ms = remaining_wait_ms(deadline);
    // SAFETY: valid event handle.
    let wait = unsafe { WaitForSingleObject(ev.raw(), wait_ms) };
    if wait == WAIT_OBJECT_0 {
        // SAFETY: overlapped operation signaled; retrieve byte count.
        if unsafe { GetOverlappedResult(handle.cast(), &raw const ov, &raw mut read, 1) } == 0 {
            let res_err = unsafe { GetLastError() };
            if res_err == ERROR_BROKEN_PIPE {
                return Ok(0);
            }
            return Err(io::Error::from_raw_os_error(res_err as i32));
        }
        return Ok(usize::try_from(read).unwrap_or(0));
    }
    // SAFETY: cancel pending I/O and block until kernel releases `ov` and `buf`.
    unsafe { CancelIoEx(handle.cast(), &raw const ov) };
    if unsafe { GetOverlappedResult(handle.cast(), &raw const ov, &raw mut read, 1) } != 0 {
        return Ok(usize::try_from(read).unwrap_or(0));
    }
    let final_err = unsafe { GetLastError() };
    if final_err == ERROR_OPERATION_ABORTED || wait == WAIT_TIMEOUT {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "pipe read timed out"));
    }
    if final_err == ERROR_BROKEN_PIPE {
        return Ok(0);
    }
    Err(io::Error::from_raw_os_error(final_err as i32))
}

/// Overlapped exact read honoring a single absolute `deadline`.
fn overlapped_read_exact(handle: RawHandle, mut buf: &mut [u8], deadline: Option<Instant>) -> io::Result<()> {
    while !buf.is_empty() {
        let n = overlapped_read_some(handle, buf, deadline)?;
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

/// Overlapped bounded line reader for single-request JSON-line control IPC honoring both `max_bytes`
/// and an absolute `deadline`.
fn overlapped_read_line(handle: RawHandle, max_bytes: usize, deadline: Instant) -> io::Result<String> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if out.len() >= max_bytes {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("control message exceeds {max_bytes} bytes")));
        }
        let room = (max_bytes - out.len()).min(chunk.len());
        let Some(dst) = chunk.get_mut(..room) else {
            return Err(io::Error::other("short chunk slice during control read"));
        };
        let n = overlapped_read_some(handle, dst, Some(deadline))?;
        if n == 0 {
            if out.is_empty() {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "control peer closed pipe"));
            }
            break;
        }
        if let Some(got) = dst.get(..n) {
            out.extend_from_slice(got);
        }
        if let Some(pos) = out.iter().position(|&b| b == b'\n') {
            if pos + 1 > max_bytes {
                return Err(io::Error::new(io::ErrorKind::InvalidData, format!("control message exceeds {max_bytes} bytes")));
            }
            out.truncate(pos + 1);
            break;
        }
        if out.len() >= max_bytes {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("control message exceeds {max_bytes} bytes")));
        }
    }
    String::from_utf8(out).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Overlapped complete write for a pipe opened with `FILE_FLAG_OVERLAPPED`, honoring an optional
/// absolute `deadline` via `WaitForSingleObject` + `CancelIoEx` + `GetOverlappedResult(..., TRUE)`.
fn overlapped_write_all(handle: RawHandle, mut buf: &[u8], deadline: Option<Instant>) -> io::Result<()> {
    while !buf.is_empty() {
        let ev = WinEvent::new_manual_reset()?;
        let mut ov = Overlapped { internal: 0, internal_high: 0, offset: 0, offset_high: 0, h_event: ev.raw() };
        let chunk_len = u32::try_from(buf.len().min(usize::try_from(PIPE_BUF).unwrap_or(65536))).unwrap_or(PIPE_BUF);
        let mut written = 0u32;
        // SAFETY: `handle` opened with `FILE_FLAG_OVERLAPPED`, `lpNumberOfBytesWritten` is NULL per
        // Microsoft Learn overlapped I/O contract, and `buf` + `ov` live through completion.
        let ok = unsafe { WriteFile(handle.cast(), buf.as_ptr().cast(), chunk_len, std::ptr::null_mut(), &raw mut ov) };
        if ok != 0 {
            // SAFETY: synchronous completion on overlapped handle; retrieve exact count via `GetOverlappedResult`.
            if unsafe { GetOverlappedResult(handle.cast(), &raw const ov, &raw mut written, 1) } == 0 {
                return Err(io::Error::last_os_error());
            }
        } else {
            let err = unsafe { GetLastError() };
            if err != ERROR_IO_PENDING {
                return Err(io::Error::from_raw_os_error(err as i32));
            }
            let wait_ms = remaining_wait_ms(deadline);
            // SAFETY: valid event handle.
            let wait = unsafe { WaitForSingleObject(ev.raw(), wait_ms) };
            if wait == WAIT_OBJECT_0 {
                // SAFETY: wait for overlapped write to complete before releasing stack-local `ov`.
                if unsafe { GetOverlappedResult(handle.cast(), &raw const ov, &raw mut written, 1) } == 0 {
                    return Err(io::Error::last_os_error());
                }
            } else {
                // SAFETY: cancel pending I/O and block until kernel releases `ov` and `buf`.
                unsafe { CancelIoEx(handle.cast(), &raw const ov) };
                if unsafe { GetOverlappedResult(handle.cast(), &raw const ov, &raw mut written, 1) } == 0 {
                    let final_err = unsafe { GetLastError() };
                    if final_err == ERROR_OPERATION_ABORTED || wait == WAIT_TIMEOUT {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "pipe write timed out"));
                    }
                    return Err(io::Error::from_raw_os_error(final_err as i32));
                }
            }
        }
        let n = usize::try_from(written).unwrap_or(0);
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "pipe wrote zero bytes"));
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

/// Supervisor control Named Pipe listener backed by ONE dedicated overlapped acceptor thread and a
/// lock-free bounded `memory::queue`. `accept()` is 100% cancellation-safe in `select_biased!` and
/// leaks zero `SHARE_FS` pool threads, while always keeping `>= 1` DACL-protected listening pipe
/// instance open in the Windows kernel namespace until dropped.
pub struct ControlListener {
    rx: Option<crate::memory::queue::Receiver<ControlStream>>,
    shutdown: Arc<WinEvent>,
    acceptor: Option<std::thread::JoinHandle<()>>,
}

/// Accepted supervisor control Named Pipe connection (overlapped) with OS-verified client PID.
pub struct ControlStream {
    pipe: OwnedHandle,
    peer: Option<u32>,
}

impl ControlListener {
    pub fn bind(path: &Path) -> Result<Self> {
        let name = path_wide(path);
        let first = create_pipe_instance(&name, true, true).with_context(|| format!("create supervisor control pipe {}", path.display()))?;
        let shutdown = Arc::new(WinEvent::new_manual_reset().context("create supervisor control shutdown event")?);
        let (tx, rx) = crate::memory::queue::places::<ControlStream>(&crate::memory::owners::CHANNELS, 16);
        let sd = Arc::clone(&shutdown);
        let acceptor = std::thread::Builder::new()
            .name("kiln-ctl-accept".to_owned())
            .spawn(move || {
                let mut current = Some(first);
                loop {
                    if sd.is_set() || tx.is_closed() {
                        break;
                    }
                    let pipe = match current.take() {
                        Some(h) => h,
                        None => match create_pipe_instance(&name, false, true) {
                            Ok(h) => h,
                            Err(e) => {
                                tracing::warn!(error = %e, "supervisor control pipe creation failed");
                                // Wait interruptibly on shutdown event before retrying.
                                // SAFETY: valid event handle.
                                let _ = unsafe { WaitForSingleObject(sd.raw(), 200) };
                                continue;
                            }
                        },
                    };
                    match overlapped_connect_or_shutdown(pipe.as_raw_handle(), &sd) {
                        Ok(true) => {
                            // Pre-create replacement listening instance BEFORE handing off `pipe`
                            // so >= 1 DACL-protected instance always exists in the kernel.
                            match create_pipe_instance(&name, false, true) {
                                Ok(next) => current = Some(next),
                                Err(e) => tracing::warn!(error = %e, "failed to pre-create replacement supervisor control pipe instance"),
                            }
                            let peer = pipe_client_pid(pipe.as_raw_handle()).ok();
                            if tx.send_blocking(ControlStream { pipe, peer }).is_err() {
                                break;
                            }
                        }
                        Ok(false) => {
                            // Shutdown signaled; exit cleanly and drop `pipe`.
                            break;
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "supervisor control pipe accept failed");
                            // Pre-create replacement BEFORE dropping failed `pipe` to prevent a
                            // zero-instance window in the Windows kernel namespace.
                            if let Ok(next) = create_pipe_instance(&name, false, true) {
                                current = Some(next);
                            }
                            drop(pipe);
                            // SAFETY: valid event handle.
                            let _ = unsafe { WaitForSingleObject(sd.raw(), 200) };
                        }
                    }
                }
            })
            .context("spawn supervisor control acceptor thread")?;
        Ok(Self { rx: Some(rx), shutdown, acceptor: Some(acceptor) })
    }

    pub async fn accept(&self) -> Option<ControlStream> {
        self.rx.as_ref()?.recv().await.ok()
    }
}

impl Drop for ControlListener {
    fn drop(&mut self) {
        self.shutdown.set();
        // Drop receiver first so any blocked `tx.send_blocking` unblocks immediately.
        self.rx = None;
        if let Some(handle) = self.acceptor.take() {
            let _ = handle.join();
        }
    }
}

impl ControlStream {
    pub fn peer_pid(&self) -> Option<u32> {
        self.peer
    }

    pub async fn read_json<T: DeserializeOwned>(&self) -> Result<T> {
        let pipe = self.pipe.try_clone()?;
        let line = crate::rt::blocking(move || -> Result<String> {
            let deadline = Instant::now() + CONTROL_READ_TIMEOUT;
            Ok(overlapped_read_line(pipe.as_raw_handle(), MAX_CONTROL_LINE, deadline)?)
        })
        .await??;
        Ok(serde_json::from_str(&line)?)
    }

    pub async fn write_json(self, v: &serde_json::Value) {
        let mut line = v.to_string();
        line.push('\n');
        let _ = crate::rt::blocking(move || {
            let deadline = Instant::now() + CONTROL_READ_TIMEOUT;
            let _ = overlapped_write_all(self.pipe.as_raw_handle(), line.as_bytes(), Some(deadline));
        })
        .await;
    }
}

/// Blocking JSON-line request/response over the supervisor control Named Pipe using bounded,
/// timed overlapped I/O (parity with Unix `handover_unix.rs`).
pub fn control_ask(path: &Path, req: &serde_json::Value) -> Result<serde_json::Value> {
    let deadline = Instant::now() + CONTROL_ASK_TIMEOUT;
    let handle = connect_pipe_client(path, 30_000, true).with_context(|| format!("reach the supervisor at {}", path.display()))?;
    let mut line = req.to_string();
    line.push('\n');
    overlapped_write_all(handle.as_raw_handle(), line.as_bytes(), Some(deadline))?;
    let answer = overlapped_read_line(handle.as_raw_handle(), MAX_CONTROL_LINE, deadline)?;
    let v: serde_json::Value = serde_json::from_str(&answer).context("the supervisor's answer")?;
    if v.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
        bail!("{}", v.get("error").and_then(serde_json::Value::as_str).unwrap_or("the supervisor refused"));
    }
    Ok(v)
}

/// Blue's overlapped handover Named Pipe listener with explicit user-SID DACL and
/// `GetNamedPipeClientProcessId` verification. Maintains `>= 1` listening instance in the kernel
/// across rejections and errors until dropped (preventing `ERROR_FILE_NOT_FOUND` & pipe squatting).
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

    fn ensure_replacement(&self) {
        let mut slot = self.first.lock();
        if slot.is_none() {
            match create_pipe_instance(&self.name, false, true) {
                Ok(replacement) => *slot = Some(replacement),
                Err(e) => tracing::warn!(error = %e, "failed to pre-create replacement handover pipe instance"),
            }
        }
    }

    /// Overlapped accept waiting up to `poll_until` for `expected_pid` on the Named Pipe.
    /// Returns `Ok(None)` cleanly on timeout or unexpected peer PID, always retaining or
    /// pre-creating a listening pipe instance BEFORE dropping any rejected/errored pipe.
    pub fn accept_for_pid(&self, expected_pid: u32, poll_until: Instant) -> Result<Option<HandoverConn>> {
        let pipe = match self.first.lock().take() {
            Some(h) => h,
            None => create_pipe_instance(&self.name, false, true)?,
        };
        let connected = match overlapped_connect(pipe.as_raw_handle(), poll_until) {
            Ok(c) => c,
            Err(e) => {
                // Pre-create replacement BEFORE dropping `pipe` so no zero-instance window occurs.
                self.ensure_replacement();
                drop(pipe);
                return Err(e.into());
            }
        };
        if !connected {
            // Preserve the listening pipe instance for the next readiness poll tick.
            *self.first.lock() = Some(pipe);
            return Ok(None);
        }
        // Pre-create replacement BEFORE verifying or dropping `pipe` so >= 1 instance always exists.
        self.ensure_replacement();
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
        // Validate frame header limits BEFORE calling OpenProcess / DuplicateHandle so invalid
        // frames never duplicate handles into the peer process.
        let len = u32::try_from(payload.len())?.to_be_bytes();
        anyhow::ensure!(handles.len() <= MAX_FRAME_HANDLES, "too many handles in one handover frame ({})", handles.len());
        let hcount = u16::try_from(handles.len())?.to_be_bytes();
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
            let mut frame = Vec::with_capacity(6 + duplicated.len().saturating_mul(8) + payload.len());
            frame.extend_from_slice(&len);
            frame.extend_from_slice(&hcount);
            for &h in &duplicated {
                frame.extend_from_slice(&h.to_be_bytes());
            }
            frame.extend_from_slice(payload);
            let deadline = Instant::now() + crate::bluegreen::HANDOVER_IO_TIMEOUT;
            overlapped_write_all(self.pipe.as_raw_handle(), &frame, Some(deadline))?;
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
        let deadline = (*self.read_timeout.lock()).map(|d| Instant::now() + d);
        let handle = self.pipe.as_raw_handle();
        let mut header = [0u8; 6];
        overlapped_read_exact(handle, &mut header, deadline)?;
        let [b0, b1, b2, b3, h0, h1] = header;
        let n = usize::try_from(u32::from_be_bytes([b0, b1, b2, b3]))?;
        let hcount = usize::from(u16::from_be_bytes([h0, h1]));
        let drain_and_close_handles = |count: usize| {
            let drain_deadline = deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(5));
            for _ in 0..count {
                let mut hbuf = [0u8; 8];
                if overlapped_read_exact(handle, &mut hbuf, Some(drain_deadline)).is_err() {
                    break;
                }
                let raw = u64::from_be_bytes(hbuf) as usize as *mut c_void;
                if !raw.is_null() && raw != INVALID_HANDLE_VALUE {
                    // SAFETY: handle duplicated into this process by authenticated peer; wrap and drop to close.
                    let _ = unsafe { OwnedHandle::from_raw_handle(raw.cast()) };
                }
            }
        };
        if n > max_frame {
            drain_and_close_handles(hcount);
            bail!("a frame of {n} bytes is too large");
        }
        if hcount > MAX_FRAME_HANDLES {
            drain_and_close_handles(hcount);
            bail!("too many handles in one handover frame ({hcount})");
        }
        let mut owned = Vec::with_capacity(hcount);
        for _ in 0..hcount {
            let mut hbuf = [0u8; 8];
            overlapped_read_exact(handle, &mut hbuf, deadline)?;
            let raw = u64::from_be_bytes(hbuf) as usize as *mut c_void;
            if !raw.is_null() && raw != INVALID_HANDLE_VALUE {
                // SAFETY: handle duplicated into this process by authenticated peer via DuplicateHandle.
                owned.push(unsafe { OwnedHandle::from_raw_handle(raw.cast()) });
            }
        }
        let mut buf = vec![0u8; n];
        overlapped_read_exact(handle, &mut buf, deadline)?;
        Ok((buf, owned))
    }
}
