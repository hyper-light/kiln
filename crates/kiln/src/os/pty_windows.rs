//! PTY plumbing on Windows (ConPTY through portable-pty). The pseudoconsole's pipes cannot be
//! awaited by readiness, so output is drained by one thread and input written by another; the
//! shell's exit is awaited event-driven through `RegisterWaitForSingleObject` (zero 50 ms polling).
//! Closing a pseudoconsole can wait for conhost to flush, so masters are closed on the existing
//! `SHARE_FS` blocking pool without spawning a third OS thread per session.

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::io::{Read as _, Write as _};
use std::sync::Arc;
use std::time::Duration;

use portable_pty::{Child, MasterPty};

use crate::terminal::PtyOut;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
    fn RegisterWaitForSingleObject(wait: *mut *mut c_void, object: *mut c_void, callback: unsafe extern "system" fn(*mut c_void, u8), context: *mut c_void, ms: u32, flags: u32) -> i32;
    fn UnregisterWaitEx(wait: *mut c_void, completion: *mut c_void) -> i32;
    fn CloseHandle(handle: *mut c_void) -> i32;
}

/// `SYNCHRONIZE`: enough to wait for a process handle to become signalled.
const SYNCHRONIZE: u32 = 0x0010_0000;
const INFINITE: u32 = u32::MAX;
/// `WT_EXECUTEONLYONCE`.
const WT_EXECUTEONLYONCE: u32 = 0x8;
/// `INVALID_HANDLE_VALUE` as `UnregisterWaitEx`'s completion: waits for any running callback.
const WAIT_FOR_CALLBACKS: isize = -1;

unsafe extern "system" fn on_process_exit(context: *mut c_void, _timed_out: u8) {
    // SAFETY: `context` points to a heap-allocated `Notify` kept alive until `ProcessWait` drops
    // and unregisters this wait with `WAIT_FOR_CALLBACKS`.
    let notify = unsafe { &*context.cast_const().cast::<crate::rt::Notify>() };
    notify.notify();
}

/// RAII registration for a single process wait handle: unregisters (waiting for any active
/// callback), closes the process handle, and ONLY THEN reclaims the `Arc<Notify>` it handed to
/// `RegisterWaitForSingleObject` (eliminating `Box` `noalias` UB risk).
struct ProcessWait {
    wait: usize,
    process: usize,
    notify_raw: usize,
}

impl Drop for ProcessWait {
    fn drop(&mut self) {
        // SAFETY: `self.wait` was registered by `RegisterWaitForSingleObject`, `self.process` was
        // opened by `OpenProcess`, and `self.notify_raw` came from `Arc::into_raw`; reclaiming the
        // `Arc` strictly after `UnregisterWaitEx(..., WAIT_FOR_CALLBACKS)` guarantees no callback
        // is still running or can run again.
        unsafe {
            UnregisterWaitEx(self.wait as *mut c_void, WAIT_FOR_CALLBACKS as *mut c_void);
            CloseHandle(self.process as *mut c_void);
            drop(Arc::from_raw(self.notify_raw as *const crate::rt::Notify));
        }
    }
}

/// Event-driven wait for `pid` to exit via the Windows thread pool (`RegisterWaitForSingleObject`).
/// Returns `true` once the process has signalled or is already gone; `false` if the wait could not
/// be registered (caller falls back to `on_thread` `child.wait()`).
async fn wait_process_exit(pid: u32) -> bool {
    let notify = Arc::new(crate::rt::Notify::new());
    let guard = {
        // SAFETY: `OpenProcess` with `SYNCHRONIZE` returns a handle or null.
        let process = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
        if process.is_null() {
            return true;
        }
        let mut wait: *mut c_void = std::ptr::null_mut();
        let notify_raw = Arc::into_raw(Arc::clone(&notify));
        let context = notify_raw.cast_mut().cast::<c_void>();
        // SAFETY: `process` is a valid waitable handle; `notify_raw` keeps the `Notify` alive until
        // `ProcessWait::drop` unregisters this wait with `WAIT_FOR_CALLBACKS`.
        if unsafe { RegisterWaitForSingleObject(&raw mut wait, process, on_process_exit, context, INFINITE, WT_EXECUTEONLYONCE) } == 0 {
            // SAFETY: registration failed so no callback was scheduled; reclaim both handle and Arc.
            unsafe {
                CloseHandle(process);
                drop(Arc::from_raw(notify_raw));
            }
            return false;
        }
        ProcessWait { wait: wait as usize, process: process as usize, notify_raw: notify_raw as usize }
    };
    notify.notified().await;
    drop(guard);
    true
}

/// The I/O side of a PTY session: the pseudoconsole's output reader and input writer.
pub struct PtyIo {
    reader: Box<dyn std::io::Read + Send>,
    writer: Box<dyn std::io::Write + Send>,
}

impl PtyIo {
    /// Take hold of the master's I/O. Called before the child is spawned.
    pub fn new(master: &dyn MasterPty) -> anyhow::Result<Self> {
        Ok(Self { reader: master.try_clone_reader()?, writer: master.take_writer()? })
    }

    /// Pump PTY output (then the exit status) into `out`, and `input` into the PTY.
    /// Sessions are never handed over on Windows (no exec).
    pub fn handle(&self, _pid: u32) -> Handle {
        Handle
    }

    pub fn start(self, mut child: Box<dyn Child + Send + Sync>, out: crate::memory::queue::Sender<PtyOut>, input: crate::memory::queue::Receiver<Vec<u8>>) {
        let Self { mut reader, mut writer } = self;
        let reader_done = Arc::new(crate::rt::Notify::new());
        // PTY → channel. Keeps draining after the consumer is gone: an undrained pseudoconsole
        // blocks both the shell and ClosePseudoConsole.
        let data = out.clone();
        let done_signal = Arc::clone(&reader_done);
        let spawned = std::thread::Builder::new().name("kiln-pty-read".into()).spawn(move || {
            let mut buf = vec![0u8; 32 * 1024];
            let mut wanted = true;
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if wanted {
                            wanted = data.send_blocking(PtyOut::Data(buf.get(..n).map(<[u8]>::to_vec).unwrap_or_default())).is_ok();
                        }
                    }
                }
            }
            done_signal.notify();
        });
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "cannot start the PTY reader thread");
            reader_done.notify();
        }
        // Channel → PTY.
        let spawned = std::thread::Builder::new().name("kiln-pty-write".into()).spawn(move || {
            while let Ok(bytes) = input.recv_blocking() {
                if writer.write_all(&bytes).and_then(|()| writer.flush()).is_err() {
                    break;
                }
            }
        });
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "cannot start the PTY writer thread");
        }
        // Event-driven exit wait via `RegisterWaitForSingleObject`, then wait briefly for the
        // reader thread to drain any trailing ConPTY output before emitting `PtyOut::Exit`.
        let pid = child.process_id();
        crate::rt::spawn(async move {
            let code = match child.try_wait() {
                Ok(Some(st)) => i32::try_from(st.exit_code()).ok(),
                Err(_) => None,
                Ok(None) => {
                    let waited = match pid {
                        Some(pid) => wait_process_exit(pid).await,
                        None => false,
                    };
                    if waited && let Ok(Some(st)) = child.try_wait() {
                        i32::try_from(st.exit_code()).ok()
                    } else {
                        crate::rt::on_thread("kiln-pty-wait", move || child.wait())
                            .await
                            .ok()
                            .and_then(Result::ok)
                            .and_then(|st| i32::try_from(st.exit_code()).ok())
                    }
                }
            };
            let _ = crate::rt::timeout(Duration::from_millis(200), reader_done.notified()).await;
            let _ = out.send(PtyOut::Exit(code)).await;
        });
    }
}

/// Close a pseudoconsole off-shard on a dedicated short-lived thread (`crate::rt::on_thread` when
/// called from a shard, else a spawned thread): `ClosePseudoConsole` may wait for conhost, so it
/// must neither pin a `SHARE_FS` worker nor drop inline on a shard.
pub fn close_master(master: Box<dyn MasterPty + Send>) {
    if crate::rt::shard_index().is_some() {
        crate::rt::spawn(async move {
            if let Err(e) = crate::rt::on_thread("kiln-pty-close", move || drop(master)).await {
                tracing::debug!(error = %format!("{e:#}"), "failed to offload PTY master close");
            }
        });
    } else if let Err(e) = std::thread::Builder::new().name("kiln-pty-close".into()).spawn(move || drop(master)) {
        tracing::debug!(error = %e, "closing the PTY inline");
    }
}

/// Windows has no in-place upgrade, so a session never needs handing over.
pub struct Handle;

impl Handle {
    pub fn raw_fd(&self) -> i32 {
        -1
    }

    pub fn pid(&self) -> u32 {
        0
    }

    pub fn keep_across_exec(&self) -> std::io::Result<()> {
        Err(std::io::Error::other("in-place upgrade is not supported on Windows"))
    }

    pub fn resize(&self, _cols: u16, _rows: u16) {}

    pub fn hangup(&self) {}
}

/// Never reached on Windows ([`crate::os::reclaim_fd`] yields nothing to adopt).
pub fn adopt(_fd: (), _pid: u32, _foreign: bool, _out: crate::memory::queue::Sender<PtyOut>, _input: crate::memory::queue::Receiver<Vec<u8>>) -> Handle {
    Handle
}
