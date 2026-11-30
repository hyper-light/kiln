//! Folder changes on macOS (goal 9): an FSEvents stream for each [`Watched`], file-level events
//! (`kFSEventStreamCreateFlagFileEvents`) delivered on one serial dispatch queue as they come
//! (latency 0, `NoDefer`), never on a clock. FSEvents goes by path and watches everything below a
//! path, so a watch's depth and names are kept here, against its folders as the OS names them
//! (links resolved: `/tmp` is `/private/tmp`); a folder not there yet is watched by its path, and
//! `FileEvents` delivers its creation, rename, and removal without `WatchRoot` (which opens
//! `O_EVTONLY` descriptors for every path and ancestor and triggers an Apple `FSEvents.framework`
//! bug calling `close(0)` in `_FSEventStreamDeallocate` on partial creation failure). Events the OS
//! dropped or coalesced (it must scan below, the root changed) count as a change.

#![allow(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, c_char, c_void};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};

use parking_lot::Mutex;

use super::Watched;
use crate::os::sense::cf;

type StreamRef = *mut c_void;

#[repr(C)]
struct Context {
    version: isize,
    info: *mut c_void,
    retain: Option<extern "C" fn(*const c_void) -> *const c_void>,
    release: Option<extern "C" fn(*const c_void)>,
    copy_description: Option<extern "C" fn(*const c_void) -> *const c_void>,
}

#[repr(C)]
struct ArrayCallBacks {
    version: isize,
    retain: *const c_void,
    release: *const c_void,
    copy_description: *const c_void,
    equal: *const c_void,
}

type Callback = extern "C" fn(stream: *const c_void, info: *mut c_void, n: usize, paths: *mut c_void, flags: *const u32, ids: *const u64);

#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
    fn FSEventStreamCreate(alloc: *const c_void, callback: Callback, context: *mut Context, paths: *const c_void, since: u64, latency: f64, flags: u32) -> StreamRef;
    fn FSEventStreamSetDispatchQueue(stream: StreamRef, queue: *mut c_void);
    fn FSEventStreamStart(stream: StreamRef) -> u8;
    fn FSEventStreamStop(stream: StreamRef);
    fn FSEventStreamInvalidate(stream: StreamRef);
    fn FSEventStreamRelease(stream: StreamRef);
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFTypeArrayCallBacks: ArrayCallBacks;
    fn CFArrayCreate(alloc: *const c_void, values: *const *const c_void, n: isize, callbacks: *const ArrayCallBacks) -> *const c_void;
    fn CFStringGetFileSystemRepresentation(string: *const c_void, buffer: *mut c_char, max_buf_len: isize) -> u8;
}

unsafe extern "C" {
    fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> *mut c_void;
}

/// `kFSEventStreamEventIdSinceNow`.
const SINCE_NOW: u64 = u64::MAX;
/// `kFSEventStreamCreateFlagNoDefer | kFSEventStreamCreateFlagFileEvents`.
///
/// `kFSEventStreamCreateFlagWatchRoot` (`0x04`) is deliberately omitted: inside Apple's
/// `FSEvents.framework`, `_FSEventStreamCreate` allocates a zero-filled `watch_root_info` array
/// (leaving unvisited `.fd` slots as `0`) and opens `O_EVTONLY` descriptors for every watched path
/// and every ancestor (`watch_all_parents`), exhausting `RLIMIT_NOFILE` on wide watches like
/// `PATH`. When creation fails partway through (e.g. `EMFILE`/`ENFILE` or `PATH_MAX`),
/// `_FSEventStreamDeallocate` calls `close(fd)` on every slot without checking whether it was
/// initialized, invoking `close(0)` and terminating the process under macOS `EXC_GUARD`
/// (`GUARD_TYPE_FD`). Without `WatchRoot`, `FSEventStreamCreate` opens no file descriptors and
/// `FileEvents` still delivers creation, removal, and rename events for watched roots (including
/// ones that do not exist yet).
const FLAGS: u32 = 0x02 | 0x10;
/// `kFSEventStreamEventFlagMustScanSubDirs | UserDropped | KernelDropped | RootChanged`: what the OS
/// couldn't say file by file.
const LOST: u32 = 0x01 | 0x02 | 0x04 | 0x20;
/// `kFSEventStreamEventFlagItemCreated`.
const ITEM_CREATED: u32 = 0x0100;
/// `kFSEventStreamEventFlagItemRemoved | ItemRenamed | ItemModified`: root-level events that are
/// never a delayed pre-start directory creation event.
const ROOT_CHANGED_FLAGS: u32 = 0x0200 | 0x0800 | 0x1000;
/// `kFSEventStreamEventFlagItemCreated | ItemRemoved | ItemRenamed`: structural changes to a
/// watched directory root itself (excludes `ItemModified` `0x1000`, which fires whenever an
/// unrelated entry inside the directory changes and must not bypass a non-empty filename filter).
const ROOT_STRUCTURAL_FLAGS: u32 = ITEM_CREATED | 0x0200 | 0x0800;
/// macOS FSEvents' internal `CFStringGetFileSystemRepresentation` buffer (`PATH_MAX`, 1024 bytes
/// including the trailing NUL). Any path whose filesystem representation doesn't fit makes
/// `_FSEventStreamCreate` reject the entire stream.
const FS_PATH_MAX: usize = 1024;
/// Maximum paths macOS `fseventsd` accepts in a single `FSEventStreamStart` (`f2d_register_rpc`).
const MAX_STREAM_PATHS: usize = 4096;

/// What a stream's callback reads: its watch, its folders as the OS names them, and each
/// already-existing folder's `(st_dev, st_ino)` at stream creation so delayed pre-start
/// `ItemCreated` events for an existing root aren't mistaken for new changes.
struct Info {
    watched: Weak<Watched>,
    roots: Vec<PathBuf>,
    initial_inodes: Vec<Option<(u64, u64)>>,
}

fn dir_inode(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::metadata(path).ok()?;
    meta.is_dir().then(|| (meta.dev(), meta.ino()))
}

extern "C" fn retain(info: *const c_void) -> *const c_void {
    // SAFETY: `info` is an `Arc<Info>`'s pointer (`Arc::into_raw`), alive while counted.
    unsafe { Arc::increment_strong_count(info.cast::<Info>()) };
    info
}

extern "C" fn release(info: *const c_void) {
    // SAFETY: as `retain`'s: one count taken there (or by `start`) given back.
    unsafe { Arc::decrement_strong_count(info.cast::<Info>()) };
}

extern "C" fn heard(_stream: *const c_void, info: *mut c_void, n: usize, paths: *mut c_void, flags: *const u32, _ids: *const u64) {
    if n == 0 || info.is_null() || paths.is_null() || flags.is_null() {
        return;
    }
    // SAFETY: the stream's info, kept by its retain while it can call this.
    let info = unsafe { &*info.cast_const().cast::<Info>() };
    let Some(w) = info.watched.upgrade() else { return };
    // SAFETY: FSEvents passes `n` C strings (no `UseCFTypes`) and `n` flags.
    let (paths, flags) = unsafe { (std::slice::from_raw_parts(paths.cast_const().cast::<*const c_char>(), n), std::slice::from_raw_parts(flags, n)) };
    let stale_root_create = |path: &Path, f: u32| -> bool {
        if f & ITEM_CREATED == 0 || f & ROOT_CHANGED_FLAGS != 0 {
            return false;
        }
        info.roots.iter().zip(&info.initial_inodes).any(|(r, initial)| r == path && initial.is_some() && dir_inode(r) == *initial)
    };
    let kept = paths.iter().zip(flags).any(|(p, f)| {
        if f & LOST != 0 {
            return true;
        }
        if p.is_null() {
            return false;
        }
        // SAFETY: a NUL-terminated path FSEvents owns for the call.
        let path = Path::new(std::ffi::OsStr::from_bytes(unsafe { CStr::from_ptr(*p) }.to_bytes()));
        if stale_root_create(path, *f) {
            return false;
        }
        w.covers_from_event(&info.roots, path, (*f & ROOT_STRUCTURAL_FLAGS) != 0)
    });
    if kept {
        w.tell();
    }
}

/// `dir` as the OS names it: its nearest folder that's there, links resolved, and the rest.
fn real(dir: &Path) -> PathBuf {
    let Some((at, _)) = super::nearest(dir) else { return dir.to_path_buf() };
    let rest = dir.strip_prefix(&at).map(Path::to_path_buf).unwrap_or_default();
    at.canonicalize().map_or_else(|_| dir.to_path_buf(), |c| c.join(rest))
}

/// Resolves (`real`), deduplicates, and validates `dirs` for `FSEventStreamCreate`: every kept
/// entry has a live `CFString` whose filesystem representation fits in FSEvents' `PATH_MAX` buffer,
/// so no single oversized, non-UTF-8, or duplicate path can reject or clutter a stream.
fn prepare_roots(dirs: &[PathBuf]) -> Vec<(PathBuf, cf::Owned)> {
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut out: Vec<(PathBuf, cf::Owned)> = Vec::new();
    let mut buf = [0 as c_char; FS_PATH_MAX];
    let max_len = isize::try_from(buf.len()).unwrap_or(0);
    for dir in dirs {
        if !dir.is_absolute() {
            continue;
        }
        let resolved = real(dir.as_path());
        if !seen.insert(resolved.clone()) {
            continue;
        }
        let Ok(cstr) = CString::new(resolved.as_os_str().as_bytes()) else {
            tracing::debug!(dir = %dir.display(), "skipping macOS folder watch path with interior NUL");
            continue;
        };
        let cf_str = cf::string(&cstr);
        if cf_str.0.is_null() {
            tracing::debug!(dir = %dir.display(), "skipping macOS folder watch path that isn't valid UTF-8");
            continue;
        }
        // SAFETY: `cf_str.0` is a live CFString and `buf` is `max_len` bytes long.
        let fits = unsafe { CFStringGetFileSystemRepresentation(cf_str.0, buf.as_mut_ptr(), max_len) } != 0;
        if !fits {
            tracing::debug!(dir = %dir.display(), "skipping macOS folder watch path exceeding FSEvents PATH_MAX");
            continue;
        }
        out.push((resolved, cf_str));
    }
    out
}

/// The streams running, by their watch's id (each as an address: a stream is the OS's object; a
/// watch with more than [`MAX_STREAM_PATHS`] folders spans one stream per chunk).
fn streams() -> &'static Mutex<HashMap<u64, Vec<usize>>> {
    static S: OnceLock<Mutex<HashMap<u64, Vec<usize>>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

fn queue() -> usize {
    static Q: OnceLock<usize> = OnceLock::new();
    // SAFETY: a label that lives for good; a serial queue (no attributes). Never released: the
    // process's for its life.
    *Q.get_or_init(|| unsafe { dispatch_queue_create(c"kiln-watch".as_ptr(), std::ptr::null()) } as usize)
}

fn start_stream(w: &Arc<Watched>, q: usize, roots: Vec<PathBuf>, strings: &[cf::Owned]) -> Option<usize> {
    let values: Vec<*const c_void> = strings.iter().map(|s| s.0).collect();
    if values.is_empty() || q == 0 {
        return None;
    }
    let Ok(len) = isize::try_from(values.len()) else {
        return None;
    };
    let initial_inodes: Vec<Option<(u64, u64)>> = roots.iter().map(|r| dir_inode(r)).collect();
    let info = Arc::into_raw(Arc::new(Info { watched: Arc::downgrade(w), roots, initial_inodes }));
    let mut context = Context { version: 0, info: info.cast_mut().cast(), retain: Some(retain), release: Some(release), copy_description: None };
    // SAFETY: CF strings `strings` holds; the type callbacks CF exports; the array is released below.
    let array = cf::Owned(unsafe { CFArrayCreate(std::ptr::null(), values.as_ptr(), len, &raw const kCFTypeArrayCallBacks) });
    // SAFETY: a context copied by the call (its info retained through `retain`); a live non-empty array.
    let stream = if array.0.is_null() { std::ptr::null_mut() } else { unsafe { FSEventStreamCreate(std::ptr::null(), heard, &raw mut context, array.0, SINCE_NOW, 0.0, FLAGS) } };
    // The count `into_raw` took: the stream holds its own now, or nothing does.
    release(info.cast());
    if stream.is_null() {
        tracing::warn!(dirs = ?w.dirs(), "FSEvents wouldn't watch these folders: what waits on them waits on its other events");
        return None;
    }
    // SAFETY: a stream just made, a queue that lives for good.
    let started = unsafe {
        FSEventStreamSetDispatchQueue(stream, q as *mut c_void);
        FSEventStreamStart(stream)
    };
    if started == 0 {
        // SAFETY: the stream made above, never started: invalidated and released once.
        unsafe {
            FSEventStreamInvalidate(stream);
            FSEventStreamRelease(stream);
        }
        tracing::warn!(dirs = ?w.dirs(), "FSEvents wouldn't start watching these folders: what waits on them waits on its other events");
        return None;
    }
    Some(stream as usize)
}

pub(super) fn start(w: &Arc<Watched>) {
    let prepared = prepare_roots(w.dirs());
    if prepared.is_empty() {
        return;
    }
    let q = queue();
    if q == 0 {
        tracing::warn!(dirs = ?w.dirs(), "FSEvents dispatch queue couldn't be created: what waits on them waits on its other events");
        return;
    }
    let mut started = Vec::new();
    let mut iter = prepared.into_iter();
    loop {
        let mut roots = Vec::new();
        let mut strings = Vec::new();
        for (r, s) in iter.by_ref().take(MAX_STREAM_PATHS) {
            roots.push(r);
            strings.push(s);
        }
        if roots.is_empty() {
            break;
        }
        if let Some(stream) = start_stream(w, q, roots, &strings) {
            started.push(stream);
        }
    }
    if !started.is_empty() {
        streams().lock().insert(w.id, started);
    }
}

pub(super) fn forget(id: u64) {
    let Some(list) = streams().lock().remove(&id) else { return };
    for stream in list {
        let stream = stream as StreamRef;
        // SAFETY: a stream `start` started and only this removes: stopped, invalidated and released once.
        unsafe {
            FSEventStreamStop(stream);
            FSEventStreamInvalidate(stream);
            FSEventStreamRelease(stream);
        }
    }
}

/// Until one of `pids` exits (goal 9): a kqueue of their `EVFILT_PROC`/`NOTE_EXIT`, readable once
/// one has, as hyper-rt's readiness says; one already gone at once; with none to watch, never.
/// Refused, each with the OS's error number, where it can watch none: no kqueue, or every
/// registration refused other than for a process gone.
pub(super) async fn exited(pids: &[u32]) -> Result<(), Vec<super::Unwatched>> {
    use nix::libc;
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    let refused = |pid: u32, errno: Option<i32>| super::Unwatched { pid, why: super::Unwatchable::Refused(errno.unwrap_or(0)) };
    // SAFETY: kqueue() takes nothing and returns a descriptor or -1, owned from here.
    let raw = unsafe { libc::kqueue() };
    if raw < 0 {
        let errno = std::io::Error::last_os_error().raw_os_error();
        return if pids.is_empty() { std::future::pending().await } else { Err(pids.iter().map(|pid| refused(*pid, errno)).collect()) };
    }
    // SAFETY: a descriptor kqueue() just returned, owned by nothing else.
    let kq = unsafe { OwnedFd::from_raw_fd(raw) };
    let mut watched = 0usize;
    let mut unwatched = Vec::new();
    for pid in pids {
        let Ok(ident) = usize::try_from(*pid) else {
            unwatched.push(super::Unwatched { pid: *pid, why: super::Unwatchable::NotAPid });
            continue;
        };
        // SAFETY: an all-zero kevent is a valid value of the C struct.
        let mut ev: libc::kevent = unsafe { std::mem::zeroed() };
        ev.ident = ident;
        ev.filter = libc::EVFILT_PROC;
        ev.flags = libc::EV_ADD | libc::EV_ONESHOT;
        ev.fflags = libc::NOTE_EXIT;
        // SAFETY: one change, no events asked back, no timeout.
        let r = unsafe { libc::kevent(kq.as_raw_fd(), &raw const ev, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
        if r < 0 {
            let errno = std::io::Error::last_os_error().raw_os_error();
            if errno == Some(libc::ESRCH) {
                return Ok(());
            }
            unwatched.push(refused(*pid, errno));
            continue;
        }
        watched += 1;
    }
    if watched == 0 {
        return if unwatched.is_empty() { std::future::pending().await } else { Err(unwatched) };
    }
    loop {
        crate::os::proc::wait_readable(&kq).await;
        // Readiness said so; the queue says whether it's so (a refused wait returns early).
        // SAFETY: an all-zero kevent is a valid value of the C struct.
        let mut out: libc::kevent = unsafe { std::mem::zeroed() };
        let zero = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: no changes; room for one event; no wait.
        if unsafe { libc::kevent(kq.as_raw_fd(), std::ptr::null(), 0, &raw mut out, 1, &raw const zero) } > 0 {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::{Duration, Instant};

    /// Restores a restricted test directory's mode so `TempDir` can remove it on any exit path.
    struct RestoreMode(PathBuf);

    impl Drop for RestoreMode {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
        }
    }

    fn fd0_open() -> bool {
        // SAFETY: `F_GETFD` inspects descriptor 0 without modifying it.
        unsafe { nix::libc::fcntl(0, nix::libc::F_GETFD) >= 0 }
    }

    /// Goal 9 / macOS EXC_GUARD fix: `prepare_roots` resolves symlinks, deduplicates aliases, and
    /// drops relative, interior-NUL, non-UTF-8, oversized (`>= PATH_MAX`), and NFD-overflow paths
    /// while preserving every valid existing, nonexistent, and Unicode path.
    #[test]
    fn g9_macos_prepare_roots_dedups_and_filters_invalid_paths() -> anyhow::Result<()> {
        assert!(prepare_roots(&[]).is_empty());

        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let real_dir = root.join("real");
        let link_dir = root.join("link");
        let missing_dir = root.join("not_yet").join("bin");
        let unicode_dir = root.join("caf\u{00e9}");
        std::fs::create_dir_all(&real_dir)?;
        std::fs::create_dir_all(&unicode_dir)?;
        std::os::unix::fs::symlink(&real_dir, &link_dir)?;

        let oversized = PathBuf::from(format!("/{}", "a".repeat(FS_PATH_MAX)));
        // 350 copies of U+00E9 ("é"): 701 bytes in NFC UTF-8, 1051 bytes in macOS NFD (> 1024).
        let nfd_overflow = PathBuf::from(format!("/{}", "\u{00e9}".repeat(350)));
        let non_utf8 = PathBuf::from(OsStr::from_bytes(b"/tmp/kiln-\xff-watch"));
        let with_nul = PathBuf::from(OsStr::from_bytes(b"/tmp/kiln-\0-watch"));
        let relative = PathBuf::from("relative/dir");

        let inputs = vec![relative, real_dir.clone(), link_dir, real_dir.clone(), missing_dir.clone(), unicode_dir.clone(), oversized, nfd_overflow, non_utf8, with_nul];
        let kept: Vec<PathBuf> = prepare_roots(&inputs).into_iter().map(|(p, _)| p).collect();
        assert_eq!(kept, vec![real_dir, missing_dir, unicode_dir]);
        Ok(())
    }

    /// Goal 9 / macOS EXC_GUARD fix: empty and all-invalid path lists never call
    /// `FSEventStreamCreate`, start no stream, leave fd 0 untouched, and drop cleanly.
    #[test]
    fn g9_macos_watch_empty_and_all_invalid_dirs_starts_no_stream() {
        const {
            assert!(FLAGS & 0x04 == 0, "kFSEventStreamCreateFlagWatchRoot must stay off");
        }
        let had_fd0 = fd0_open();
        let empty = Watched::new(&[], false, &[]);
        assert!(!streams().lock().contains_key(&empty.id));
        drop(empty);

        let invalid = vec![
            PathBuf::from("relative/only"),
            PathBuf::from(format!("/{}", "x".repeat(FS_PATH_MAX))),
            PathBuf::from(format!("/{}", "\u{00e9}".repeat(350))),
            PathBuf::from(OsStr::from_bytes(b"/tmp/bad-\xff-utf8")),
            PathBuf::from(OsStr::from_bytes(b"/tmp/bad-\0-nul")),
        ];
        let w = Watched::new(&invalid, false, &[]);
        assert!(!streams().lock().contains_key(&w.id));
        drop(w);

        if had_fd0 {
            assert!(fd0_open(), "fd 0 must remain open");
        }
    }

    /// Goal 9 / macOS EXC_GUARD fix: a mixed PATH-like list containing valid dirs, duplicate
    /// symlinks, nonexistent dirs, restricted (`chmod 000`) dirs, regular files, broken symlinks,
    /// cryptexd paths, oversized/non-UTF-8 paths, and the host's own `PATH` never crashes or
    /// closes fd 0, and still watches the valid and not-yet-created folders cleanly.
    #[test]
    fn g9_macos_watch_mixed_path_and_invalid_dirs_hears_valid_and_keeps_fd0() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let had_fd0 = fd0_open();
            let dir = tempfile::tempdir()?;
            let root = dir.path().canonicalize()?;

            let valid = root.join("valid");
            let alias = root.join("alias");
            let later = root.join("later").join("bin");
            let restricted = root.join("restricted");
            let regular = root.join("regular_file");
            let broken = root.join("broken_link");
            std::fs::create_dir_all(&valid)?;
            std::fs::create_dir_all(&restricted)?;
            std::fs::write(&regular, b"not a dir")?;
            std::os::unix::fs::symlink(&valid, &alias)?;
            std::os::unix::fs::symlink(root.join("missing_target"), &broken)?;
            std::fs::set_permissions(&restricted, std::fs::Permissions::from_mode(0o000))?;
            let _restore = RestoreMode(restricted.clone());

            let mut dirs = vec![
                valid.clone(),
                alias,
                valid.clone(),
                later.clone(),
                restricted.clone(),
                restricted.join("inside"),
                regular,
                broken,
                PathBuf::from("/var/run/com.apple.security.cryptexd/codex.system/bootstrap/usr/bin"),
                PathBuf::from("/System/Cryptexes/App/usr/bin"),
                PathBuf::from("/definitely/nonexistent/kiln/watch/dir"),
                PathBuf::from(format!("/{}", "z".repeat(FS_PATH_MAX))),
                PathBuf::from(format!("/{}", "\u{00e9}".repeat(350))),
                PathBuf::from(OsStr::from_bytes(b"/tmp/kiln-bad-\xff")),
                PathBuf::from("relative/ignored"),
            ];
            if let Some(path_env) = std::env::var_os("PATH") {
                dirs.extend(std::env::split_paths(&path_env).filter(|p| p.is_absolute()));
            }

            let w = Watched::new(&dirs, false, &[]);
            let id = w.id;
            if had_fd0 {
                anyhow::ensure!(fd0_open(), "fd 0 was closed by FSEventStreamCreate");
            }
            anyhow::ensure!(streams().lock().get(&id).is_some_and(|s| !s.is_empty()), "valid paths should start an FSEvents stream");

            // A change in the valid folder wakes the watch.
            crate::rt::sleep(Duration::from_millis(300)).await;
            let _ = super::super::settle(&w, Duration::from_millis(200), Instant::now() + Duration::from_secs(5)).await;
            let before = w.wakes();
            std::fs::write(valid.join("hello"), b"1")?;
            let after = super::super::settle(&w, Duration::from_millis(300), Instant::now() + Duration::from_secs(20)).await;
            anyhow::ensure!(after > before, "a write in the valid folder woke nothing");

            // Creating the previously nonexistent folder and writing into it wakes the watch.
            std::fs::create_dir_all(&later)?;
            let _ = super::super::settle(&w, Duration::from_millis(300), Instant::now() + Duration::from_secs(10)).await;
            let before = w.wakes();
            std::fs::write(later.join("tool"), b"#!/bin/sh\n")?;
            let after = super::super::settle(&w, Duration::from_millis(300), Instant::now() + Duration::from_secs(20)).await;
            anyhow::ensure!(after > before, "a write in a folder created later woke nothing");

            drop(w);
            anyhow::ensure!(!streams().lock().contains_key(&id), "dropped watch should release its FSEvents stream");
            Ok(())
        })
    }

    /// Goal 9 / macOS EXC_GUARD fix: without `WatchRoot`, removing, recreating, and writing into a
    /// watched root folder still wakes the watch via `FileEvents`.
    #[test]
    fn g9_macos_watch_root_removed_and_recreated_wakes() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let root = dir.path().canonicalize()?;
            let target = root.join("target");
            std::fs::create_dir_all(&target)?;

            let w = Watched::new(std::slice::from_ref(&target), false, &["entry"]);
            crate::rt::sleep(Duration::from_millis(300)).await;
            let _ = super::super::settle(&w, Duration::from_millis(200), Instant::now() + Duration::from_secs(5)).await;

            let before = w.wakes();
            std::fs::remove_dir(&target)?;
            let after = super::super::settle(&w, Duration::from_millis(300), Instant::now() + Duration::from_secs(20)).await;
            anyhow::ensure!(after > before, "removing the watched folder woke nothing");

            let before = w.wakes();
            std::fs::create_dir(&target)?;
            let after = super::super::settle(&w, Duration::from_millis(300), Instant::now() + Duration::from_secs(20)).await;
            anyhow::ensure!(after > before, "recreating the watched folder woke nothing");

            let before = w.wakes();
            std::fs::write(target.join("entry"), b"ok")?;
            let after = super::super::settle(&w, Duration::from_millis(300), Instant::now() + Duration::from_secs(20)).await;
            anyhow::ensure!(after > before, "writing into the recreated folder woke nothing");
            Ok(())
        })
    }
}
