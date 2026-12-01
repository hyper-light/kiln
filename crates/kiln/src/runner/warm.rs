//! Warm workspaces on this runner (docs/ci.md W24-R11, R15). A leg whose job keeps folders warm
//! (`work: { warm: [target] }`) works in one of its lane's workspaces ("slots") instead of a fresh
//! one: each at a stable path, `<work>/warm/<repository>/<lane>/<n>` (the leg's runner workspace:
//! the repository's directory in it, `_temp` beside), leased to one leg at a time. What a lease
//! takes, clones, makes or drops is `kiln_ci::work::slots`'s to decide; this carries it out.
//!
//! - **Leases** are decided under the lane's lock (`<lane>/.lock`), so the machine's other runner
//!   processes, which share the work directory, decide one at a time too. A slot is then held by
//!   its own lock (`<n>.lease`) until its leg lets its workspace go; its record (`<n>.json`) says
//!   what it holds.
//! - **In place.** A slot's checkout ([`check_out`]) fetches the leg's commit (from this runner's
//!   mirror of the repository when it has it), refreshes git's index, then `git checkout --force`s
//!   it, which rewrites only the files that differ: the rest keep their mtimes, as cargo's
//!   freshness needs. Everything but the kept folders is cleaned (`git clean -ffdx -e …`).
//! - **Clones** are copy-on-write, never copies: `cp -a --reflink=always` on Linux (btrfs, XFS),
//!   `cp -c -a` on APFS. Taking a lane's last free slot first clones a spare from it, for a second
//!   leg of the lane. A volume that can't clone keeps workspaces in place: a second leg of a lane
//!   gets a new slot, or runs cold.
//! - **Untrusted legs** work on a throwaway clone (`<lane>/t-<id>`), removed as they end.
//! - **Budgets** (R15): every lane together keeps at most `KILN_WARM_MAX` (a quarter of the
//!   volume by default, at most 512 GiB), a lane at most its job's `warm.budget`, and below a floor
//!   of free space, `KILN_WARM_FLOOR` (a tenth of the volume, at most 100 GiB), nothing new is
//!   kept. A slot is measured (the blocks its files hold) as it's let go, and what's over then
//!   goes, least recently used first. A clone counts whole once measured: the volume's shared
//!   extents aren't read yet.
//! - **A holder that died** (its runner stopped mid-leg) left its slot leased with no lock held:
//!   the next lease of the lane resets it to its repository, or drops it.
//! - **For placement** (W24-R18) each lane keeps how long its trusted legs that succeeded took
//!   here, warm or cold (`<lane>/runs.json`, [`ran`]), and the runner tells the server what it
//!   holds warm ([`state`]) whenever that changed ([`changes`]).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, LazyLock};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use kiln_ci::wire::AssignmentV2;
use kiln_ci::work::cow::{
    self, ChunkInfo, CowCacheKey, CowPromotionPolicy, CowSnapshot, CowStore, CowTransaction,
    DiscardReason, LegExit, PrefetchPolicy, TxState, VerifyOutcome,
};
use kiln_ci::work::eclass::TrustDomain;
use kiln_ci::work::reap;
use kiln_ci::work::slots::{self, Budget, Clones, Disk, Full, LaneOf, Recovery, Slot, State, Take, Why};
use serde::{Deserialize, Serialize};

/// The most slots a lane keeps.
const SLOTS: u32 = 4;

/// How many times what this process's legs left of the warm workspaces changed: a lease, a
/// release, a measurement or an eviction, a run's history. The runner tells the server again once
/// [`changes`] moved ([`state`], W24-R18).
static CHANGES: AtomicU64 = AtomicU64::new(0);

/// Told each time [`CHANGES`] moves: what [`changed`] waits on beside the records' folders.
static OWN: LazyLock<crate::rt::Notify> = LazyLock::new(crate::rt::Notify::new);

/// The records' watches, by work directory: one made the first time a work directory is read or
/// leased in ([`state`], [`lease_with`]).
static RECORDS: LazyLock<parking_lot::Mutex<HashMap<PathBuf, Arc<crate::os::watch::Watched>>>> = LazyLock::new(|| parking_lot::Mutex::new(HashMap::new()));

/// How many times what this runner holds warm may have changed: this process's own changes, and
/// the records any runner process of the machine wrote under a work directory watched (W24-R18).
/// What it last told the server goes again once this moved.
pub fn changes() -> u64 {
    let others: u64 = RECORDS.lock().values().map(|w| w.wakes()).fold(0, u64::wrapping_add);
    CHANGES.load(Ordering::Relaxed).wrapping_add(others)
}

fn moved() {
    CHANGES.fetch_add(1, Ordering::Relaxed);
    OWN.notify();
}

/// The records under `<work>/warm` as the OS tells their changes, whoever writes them: every
/// lane's (`<repository>/<lane>/*.json`, two folders below), none in its workspaces' checkouts.
fn records(work: &Path) -> Arc<crate::os::watch::Watched> {
    let mut w = RECORDS.lock();
    Arc::clone(w.entry(work.to_path_buf()).or_insert_with(|| crate::os::watch::Watched::reaching(&[root(work)], crate::os::watch::Depth::Below(2), &["*.json"])))
}

/// What this runner holds warm may have changed since the last wake taken (W24-R18; goal 9): this
/// process's legs changed it, or a runner process of this machine (this one, or another sharing
/// the work directory) wrote a lane's record, once [`state`] or a lease has named that directory.
/// Waits for the next; a change between waits counts at the next. What changed, if anything, is
/// [`state`]'s to say. A holder that exits writes nothing and what the records say stays as it
/// was (its slot is recovered at its lane's next lease, as before), so its exit is no event here.
/// It was looked at again every 10 minutes for what other processes changed.
pub async fn changed() {
    let watches: Vec<Arc<crate::os::watch::Watched>> = RECORDS.lock().values().cloned().collect();
    if watches.is_empty() {
        OWN.notified().await;
        return;
    }
    let others = futures::future::select_all(watches.iter().map(|w| Box::pin(w.changed())));
    futures::future::select(Box::pin(OWN.notified()), others).await;
}

/// Where warm workspaces are: `<work>/warm`.
pub fn root(work: &Path) -> PathBuf {
    work.join("warm")
}

fn short(hex: &str) -> String {
    hex.chars().take(16).collect()
}

/// A lane's directory: `<work>/warm/<repository>/<lane>`, each hashed.
pub fn lane_dir(work: &Path, repo: &str, lane: &str) -> PathBuf {
    root(work).join(short(&crate::util::sha256_hex(repo.as_bytes()))).join(short(lane))
}

fn slot_dir(lane: &Path, n: u32) -> PathBuf {
    lane.join(n.to_string())
}

fn record_path(lane: &Path, n: u32) -> PathBuf {
    lane.join(format!("{n}.json"))
}

/// The lock a slot (or a throwaway clone) is held by while a leg works in it: `<dir>.lease`.
fn lease_path(dir: &Path) -> PathBuf {
    dir.with_extension("lease")
}

/// What a lane is, beside its slots (`lane.json`): for eviction, the job's budget.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct LaneFile {
    key: String,
    lane: LaneOf,
    budget: Option<u64>,
    kept: Vec<String>,
}

fn read_lane(lane: &Path) -> Option<LaneFile> {
    serde_json::from_slice(&std::fs::read(lane.join("lane.json")).ok()?).ok()
}

/// How long a lane's legs took here (`runs.json`, W24-R18); nothing yet, or unreadable, none.
fn read_runs(lane: &Path) -> slots::Runs {
    std::fs::read(lane.join("runs.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// A trusted leg of the lane at `lane` succeeded here in `ms`, having started from one of its
/// workspaces (`warm`) or from none (blocking): its history keeps it, for placement's expected
/// finish (W24-R18). Nothing for a lane a lease never made.
pub fn ran(lane: &Path, warm: bool, ms: u64) {
    if read_lane(lane).is_none() {
        return;
    }
    let Ok(_locked) = lock_file(&lane.join(".lock")) else { return };
    let mut runs = read_runs(lane);
    runs.add(warm, ms);
    let at = lane.join("runs.json");
    let tmp = at.with_extension(format!("json.{}", crate::util::new_id()));
    let wrote = serde_json::to_vec(&runs).map_err(std::io::Error::other).and_then(|b| std::fs::write(&tmp, b)).and_then(|()| std::fs::rename(&tmp, &at));
    match wrote {
        Ok(()) => moved(),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            tracing::debug!(lane = %lane.display(), error = %e, "a warm lane's history couldn't be written");
        }
    }
}

/// What this runner holds warm (blocking), as it tells the server (`AgentMsg::WorkState`,
/// W24-R18): each lane's record, its slots and its history. A lane without a record (one a lease
/// never finished making) is left out.
pub fn state(work: &Path) -> slots::WorkState {
    let _ = records(work);
    let lanes = lanes(work).into_iter().filter_map(|dir| read_lane(&dir).map(|f| slots::LaneState { key: f.key, lane: f.lane, slots: read_slots(&dir), runs: read_runs(&dir) })).collect();
    slots::WorkState { lanes }
}

/// A lane's slots, each numbered by its directory. A record whose directory is gone isn't one; a
/// directory without a readable record (a lease that stopped short) is dirty, with no checkout.
fn read_slots(lane: &Path) -> Vec<Slot> {
    let mut records: BTreeMap<u32, Slot> = BTreeMap::new();
    let mut dirs: HashSet<u32> = HashSet::new();
    for e in std::fs::read_dir(lane).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if let Some(n) = name.strip_suffix(".json").and_then(|s| s.parse::<u32>().ok()) {
            if let Some(s) = std::fs::read(e.path()).ok().and_then(|b| serde_json::from_slice::<Slot>(&b).ok()) {
                records.insert(n, Slot { n, ..s });
            }
        } else if let Ok(n) = name.parse::<u32>()
            && e.path().is_dir()
        {
            dirs.insert(n);
        }
    }
    records.retain(|n, _| dirs.contains(n));
    for n in dirs {
        records.entry(n).or_insert(Slot { n, state: State::Dirty, ..Slot::default() });
    }
    records.into_values().collect()
}

/// A slot's record, written whole or not at all.
fn write_slot(lane: &Path, s: &Slot) -> std::io::Result<()> {
    let at = record_path(lane, s.n);
    let tmp = at.with_extension(format!("json.{}", crate::util::new_id()));
    std::fs::write(&tmp, serde_json::to_vec(s).map_err(std::io::Error::other)?)?;
    std::fs::rename(tmp, at)
}

/// `path`'s lock, waiting for it.
fn lock_file(path: &Path) -> std::io::Result<File> {
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path)?;
    f.lock()?;
    Ok(f)
}

/// `path`'s lock, if no one holds it.
fn try_lock_file(path: &Path) -> Option<File> {
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path).ok()?;
    f.try_lock().ok()?;
    Some(f)
}

/// Whether a leg, of this process or another, holds `dir`'s lease. A probe that takes it lets go
/// at once, as a lease does (`Lease`'s drop).
fn held(dir: &Path) -> bool {
    let Ok(f) = File::open(lease_path(dir)) else { return false };
    match f.try_lock() {
        Ok(()) => {
            let _ = f.unlock();
            false
        }
        Err(e) => matches!(e, std::fs::TryLockError::WouldBlock),
    }
}

fn remove_any(p: &Path) -> std::io::Result<()> {
    if std::fs::symlink_metadata(p)?.is_dir() { std::fs::remove_dir_all(p) } else { std::fs::remove_file(p) }
}

/// `dir` moved aside at once, into `<work>/warm/.trash`, to be removed later ([`empty_trash`]):
/// no lease finds it half gone. Its lease's lock file goes with it.
fn trash(work: &Path, dir: &Path) {
    let bin = root(work).join(".trash");
    let aside = bin.join(crate::util::new_id());
    if std::fs::create_dir_all(&bin).and_then(|()| std::fs::rename(dir, &aside)).is_err() {
        super::workspaces::remove(dir);
    }
    let _ = std::fs::remove_file(lease_path(dir));
}

/// Drops slot `n` of `lane`: its directory, its record and what a leg left beside it.
fn drop_slot(work: &Path, lane: &Path, n: u32) {
    let dir = slot_dir(lane, n);
    if dir.exists() {
        trash(work, &dir);
    }
    for ext in ["json", "lock", "lease", "docker.sock", "buildkitd.toml"] {
        let _ = std::fs::remove_file(dir.with_extension(ext));
    }
}

/// Removes what dropped slots and throwaway clones left in the trash: as root, by a container,
/// what a Docker action wrote as root.
pub fn empty_trash(work: &Path) {
    for e in std::fs::read_dir(root(work).join(".trash")).into_iter().flatten().flatten() {
        super::workspaces::remove(&e.path());
    }
}

/// Whether the volume under `dir` clones copy-on-write, tried once per directory: on Linux by
/// cloning a file of its own (`cp --reflink=always` fails rather than copy), on macOS by the
/// volume's kind (APFS: `cp -c` would copy where it can't clone).
pub fn clones(dir: &Path) -> Clones {
    static SEEN: LazyLock<parking_lot::Mutex<HashMap<PathBuf, Clones>>> = LazyLock::new(Default::default);
    if let Some(c) = SEEN.lock().get(dir) {
        return *c;
    }
    let c = probe(dir);
    SEEN.lock().insert(dir.to_path_buf(), c);
    c
}

#[cfg(target_os = "linux")]
fn probe(dir: &Path) -> Clones {
    let id = crate::util::new_id();
    let (a, b) = (dir.join(format!(".clone-probe-{id}")), dir.join(format!(".clone-probe-{id}-b")));
    let cloned = std::fs::write(&a, b"kiln").is_ok()
        && (clone_file_cow(&a, &b).is_ok()
            || Command::new("cp")
                .arg("--reflink=always")
                .arg(&a)
                .arg(&b)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success()));
    let _ = std::fs::remove_file(&a);
    let _ = std::fs::remove_file(&b);
    if cloned { Clones::Cow } else { Clones::No }
}

#[cfg(target_os = "macos")]
fn probe(dir: &Path) -> Clones {
    match nix::sys::statfs::statfs(dir) {
        Ok(s) if s.filesystem_type_name() == "apfs" => Clones::Cow,
        _ => Clones::No,
    }
}

/// Windows ReFS probe: tests `FSCTL_DUPLICATE_EXTENTS_TO_FILE` on a small cluster-aligned file.
/// Returns `Clones::Cow` on ReFS and `Clones::No` on NTFS (where safe copy fallback applies).
#[cfg(target_os = "windows")]
fn probe(dir: &Path) -> Clones {
    let id = crate::util::new_id();
    let (a, b) = (dir.join(format!(".clone-probe-{id}")), dir.join(format!(".clone-probe-{id}-b")));
    // Probe with a non-64KiB-multiple size (5 KiB) so both 4 KiB Dev Drive and 64 KiB ReFS
    // cluster rounding + final length truncation are verified (AD-2 Blocker #8).
    let cloned = std::fs::write(&a, vec![0x42u8; 5 << 10]).is_ok() && clone_file_cow(&a, &b).is_ok();
    let _ = std::fs::remove_file(&a);
    let _ = std::fs::remove_file(&b);
    if cloned { Clones::Cow } else { Clones::No }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn probe(_dir: &Path) -> Clones {
    Clones::No
}

/// Native per-file Copy-on-Write reflink primitive (AD-2):
/// - macOS ARM64 (APFS): `clonefile(src, dst, flags)` with `CLONE_NOFOLLOW` for non-directories
/// - Linux (btrfs / XFS): `FICLONE` ioctl (`rustix::fs::ioctl_ficlone`) preserving mode & mtime
/// - Windows (ReFS): `FSCTL_DUPLICATE_EXTENTS_TO_FILE` querying volume cluster size, mirroring
///   sparse & integrity-stream flags, looping in cluster-aligned `< 4 GiB` chunks, and preserving
///   mode & mtime
#[cfg(target_os = "macos")]
#[allow(unsafe_code)] // APFS clonefile(2) has no safe wrapper in nix/rustix
pub fn clone_file_cow(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    const CLONE_NOFOLLOW: u32 = 0x0001;
    unsafe extern "C" {
        fn clonefile(src: *const core::ffi::c_char, dst: *const core::ffi::c_char, flags: u32) -> core::ffi::c_int;
    }
    let flags = if std::fs::symlink_metadata(from).is_ok_and(|m| m.is_dir()) { 0 } else { CLONE_NOFOLLOW };
    let src = CString::new(from.as_os_str().as_bytes()).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let dst = CString::new(to.as_os_str().as_bytes()).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    // SAFETY: `src` and `dst` are valid NUL-terminated C strings alive for the duration of `clonefile`.
    let rc = unsafe { clonefile(src.as_ptr(), dst.as_ptr(), flags) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
pub fn clone_file_cow(from: &Path, to: &Path) -> std::io::Result<()> {
    let src = File::open(from)?;
    let dst = std::fs::OpenOptions::new().create_new(true).write(true).open(to)?;
    if let Err(e) = rustix::fs::ioctl_ficlone(&dst, &src) {
        drop(dst);
        let _ = std::fs::remove_file(to);
        return Err(std::io::Error::from_raw_os_error(e.raw_os_error()));
    }
    if let Ok(meta) = src.metadata() {
        let _ = dst.set_permissions(meta.permissions());
        if let Ok(mtime) = meta.modified() {
            let _ = dst.set_modified(mtime);
        }
    }
    Ok(())
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)] // Win32 ReFS block-cloning ioctls & GetDiskFreeSpaceW have no safe stdlib wrapper
pub fn clone_file_cow(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt as _;
    use std::os::windows::fs::MetadataExt as _;
    use std::os::windows::io::AsRawHandle as _;

    const FSCTL_SET_SPARSE: u32 = 0x0009_00C4;
    const FSCTL_GET_INTEGRITY_INFORMATION: u32 = 0x0009_027C;
    const FSCTL_SET_INTEGRITY_INFORMATION: u32 = 0x0009_C280;
    const FSCTL_DUPLICATE_EXTENTS_TO_FILE: u32 = 0x0009_8344;
    const FILE_ATTRIBUTE_SPARSE_FILE: u32 = 0x0200;
    const MAX_DUP_EXTENTS_CHUNK: u64 = 2 << 30; // Strictly < 4 GiB per Win32 DuplicateExtents limit.

    #[repr(C)]
    struct DuplicateExtentsData {
        file_handle: *mut core::ffi::c_void,
        source_file_offset: i64,
        target_file_offset: i64,
        byte_count: i64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct FsctlGetIntegrityInfo {
        checksum_algorithm: u16,
        reserved: u16,
        flags: u32,
        checksum_chunk_size_in_bytes: u32,
        cluster_size_in_bytes: u32,
    }

    #[repr(C)]
    struct FsctlSetIntegrityInfo {
        checksum_algorithm: u16,
        reserved: u16,
        flags: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn DeviceIoControl(
            h_device: *mut core::ffi::c_void,
            dw_io_control_code: u32,
            lp_in_buffer: *const core::ffi::c_void,
            n_in_buffer_size: u32,
            lp_out_buffer: *mut core::ffi::c_void,
            n_out_buffer_size: u32,
            lp_bytes_returned: *mut u32,
            lp_overlapped: *mut core::ffi::c_void,
        ) -> i32;
        fn GetVolumePathNameW(lpsz_file_name: *const u16, lpsz_volume_path_name: *mut u16, cch_buffer_length: u32) -> i32;
        fn GetDiskFreeSpaceW(
            lp_root_path_name: *const u16,
            lp_sectors_per_cluster: *mut u32,
            lp_bytes_per_sector: *mut u32,
            lp_number_of_free_clusters: *mut u32,
            lp_total_number_of_clusters: *mut u32,
        ) -> i32;
    }

    fn query_volume_cluster_bytes(path: &Path) -> Option<u64> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let mut vol_buf = vec![0u16; wide.len().max(260)];
        // SAFETY: `wide` is NUL-terminated and `vol_buf` has `vol_buf.len()` writable UTF-16 elements.
        let ok_vol = unsafe { GetVolumePathNameW(wide.as_ptr(), vol_buf.as_mut_ptr(), u32::try_from(vol_buf.len()).unwrap_or(0)) };
        if ok_vol == 0 {
            return None;
        }
        let root_ptr = vol_buf.as_ptr();
        let (mut spc, mut bps, mut free_c, mut total_c) = (0u32, 0u32, 0u32, 0u32);
        // SAFETY: Output pointers are valid stack locals; `root_ptr` is NUL-terminated.
        let ok = unsafe { GetDiskFreeSpaceW(root_ptr, &mut spc, &mut bps, &mut free_c, &mut total_c) };
        if ok == 0 {
            return None;
        }
        let cluster = u64::from(spc).checked_mul(u64::from(bps))?;
        (cluster > 0).then_some(cluster)
    }

    let src = File::open(from)?;
    let src_meta = src.metadata()?;
    let len = src_meta.len();
    let dst = std::fs::OpenOptions::new().create_new(true).read(true).write(true).open(to)?;
    let fail = |dst: File, err: std::io::Error| -> std::io::Result<()> {
        drop(dst);
        let _ = std::fs::remove_file(to);
        Err(err)
    };
    if len == 0 {
        if let Ok(mtime) = src_meta.modified() {
            let _ = dst.set_modified(mtime);
        }
        let _ = dst.set_permissions(src_meta.permissions());
        return Ok(());
    }

    // Mirror sparse flag when present on `src` (ReFS requires sparse attribute parity).
    if (src_meta.file_attributes() & FILE_ATTRIBUTE_SPARSE_FILE) != 0 {
        let mut ret = 0u32;
        // SAFETY: `dst` handle is open for synchronous `FSCTL_SET_SPARSE`.
        let ok = unsafe {
            DeviceIoControl(
                dst.as_raw_handle(),
                FSCTL_SET_SPARSE,
                core::ptr::null(),
                0,
                core::ptr::null_mut(),
                0,
                core::ptr::from_mut(&mut ret),
                core::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return fail(dst, std::io::Error::last_os_error());
        }
    }

    // Query integrity stream settings (and ReFS cluster alignment) from `src`, mirroring them onto `dst`.
    let mut integrity = FsctlGetIntegrityInfo::default();
    let mut ret = 0u32;
    // SAFETY: `src` is open and `integrity` is a repr(C) buffer matching `FSCTL_GET_INTEGRITY_INFORMATION_BUFFER`.
    let has_integrity = unsafe {
        DeviceIoControl(
            src.as_raw_handle(),
            FSCTL_GET_INTEGRITY_INFORMATION,
            core::ptr::null(),
            0,
            core::ptr::from_mut(&mut integrity).cast::<core::ffi::c_void>(),
            u32::try_from(core::mem::size_of::<FsctlGetIntegrityInfo>()).unwrap_or(0),
            core::ptr::from_mut(&mut ret),
            core::ptr::null_mut(),
        ) != 0
    };
    if has_integrity && (integrity.checksum_algorithm != 0 || integrity.flags != 0) {
        let set_info = FsctlSetIntegrityInfo {
            checksum_algorithm: integrity.checksum_algorithm,
            reserved: 0,
            flags: integrity.flags,
        };
        let mut set_ret = 0u32;
        // SAFETY: `dst` is open and `set_info` lives across the synchronous ioctl.
        let ok_set = unsafe {
            DeviceIoControl(
                dst.as_raw_handle(),
                FSCTL_SET_INTEGRITY_INFORMATION,
                core::ptr::from_ref(&set_info).cast::<core::ffi::c_void>(),
                u32::try_from(core::mem::size_of::<FsctlSetIntegrityInfo>()).unwrap_or(0),
                core::ptr::null_mut(),
                0,
                core::ptr::from_mut(&mut set_ret),
                core::ptr::null_mut(),
            )
        };
        if ok_set == 0 {
            return fail(dst, std::io::Error::last_os_error());
        }
    }

    let cluster_align = if has_integrity && integrity.cluster_size_in_bytes > 0 {
        u64::from(integrity.cluster_size_in_bytes)
    } else {
        match query_volume_cluster_bytes(to).or_else(|| query_volume_cluster_bytes(from)) {
            Some(c) => c,
            None => return fail(dst, std::io::Error::new(std::io::ErrorKind::Unsupported, "cannot determine Windows volume cluster size")),
        }
    };
    let aligned_total = match len.div_ceil(cluster_align).checked_mul(cluster_align) {
        Some(v) => v,
        None => return fail(dst, std::io::Error::new(std::io::ErrorKind::InvalidInput, "file size overflow on cluster alignment")),
    };
    if let Err(e) = dst.set_len(aligned_total) {
        return fail(dst, e);
    }

    let max_chunk = (MAX_DUP_EXTENTS_CHUNK / cluster_align).max(1).saturating_mul(cluster_align);
    let mut offset = 0u64;
    while offset < aligned_total {
        let step = (aligned_total - offset).min(max_chunk);
        let (Ok(src_off), Ok(byte_count)) = (i64::try_from(offset), i64::try_from(step)) else {
            return fail(dst, std::io::Error::new(std::io::ErrorKind::InvalidInput, "ReFS duplicate extents offset overflow"));
        };
        let req = DuplicateExtentsData {
            file_handle: src.as_raw_handle(),
            source_file_offset: src_off,
            target_file_offset: src_off,
            byte_count,
        };
        let mut returned: u32 = 0;
        // SAFETY: `dst` and `src` handles are open and `req` lives across the synchronous Win32 call.
        let ok = unsafe {
            DeviceIoControl(
                dst.as_raw_handle(),
                FSCTL_DUPLICATE_EXTENTS_TO_FILE,
                core::ptr::from_ref(&req).cast::<core::ffi::c_void>(),
                u32::try_from(core::mem::size_of::<DuplicateExtentsData>()).unwrap_or(0),
                core::ptr::null_mut(),
                0,
                core::ptr::from_mut(&mut returned),
                core::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return fail(dst, std::io::Error::last_os_error());
        }
        offset = offset.saturating_add(step);
    }
    if aligned_total != len
        && let Err(e) = dst.set_len(len)
    {
        return fail(dst, e);
    }
    if let Ok(mtime) = src_meta.modified() {
        let _ = dst.set_modified(mtime);
    }
    let _ = dst.set_permissions(src_meta.permissions());
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
pub fn clone_file_cow(_from: &Path, _to: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "CoW reflink unsupported on this OS"))
}

/// Recursively clones `from` into `to` using native per-file CoW reflinks (`FICLONE`, `clonefile`,
/// `FSCTL_DUPLICATE_EXTENTS_TO_FILE`), optionally falling back to regular copies when `allow_copy`
/// is true (e.g., on ext4/NTFS/non-reflink filesystems).
fn clone_tree_walk(from: &Path, to: &Path, allow_copy: bool) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(from)?;
    if meta.is_dir() {
        std::fs::create_dir_all(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            clone_tree_walk(&entry.path(), &to.join(entry.file_name()), allow_copy)?;
        }
        Ok(())
    } else if meta.file_type().is_symlink() {
        let target = std::fs::read_link(from)?;
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&target, to)?;
            Ok(())
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt as _;
            const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
            if (meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY) != 0 {
                std::os::windows::fs::symlink_dir(&target, to)
            } else {
                std::os::windows::fs::symlink_file(&target, to)
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = target;
            Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "symlinks unsupported"))
        }
    } else if meta.is_file() {
        match clone_file_cow(from, to) {
            Ok(()) => Ok(()),
            Err(_) if allow_copy => {
                std::fs::copy(from, to)?;
                Ok(())
            }
            Err(e) => Err(e),
        }
    } else {
        Ok(())
    }
}

/// `from` cloned copy-on-write as `to` (which mustn't exist yet), with its modes, links and mtimes:
/// native APFS `clonefile` on macOS, `cp -a --reflink=always` / `FICLONE` on Linux, ReFS
/// `FSCTL_DUPLICATE_EXTENTS_TO_FILE` on Windows. Never copies: fails cleanly when the volume can't
/// clone, removing any partial output. How long it took.
pub fn clone_tree(from: &Path, to: &Path) -> anyhow::Result<Duration> {
    let started = Instant::now();
    #[cfg(target_os = "macos")]
    {
        // APFS `clonefile` clones entire directory trees in a single O(1) syscall; never fall back
        // to `cp -c -a`, which silently degrades to a synchronous multi-GiB physical byte copy on
        // EXDEV or non-APFS volumes (P1 #5).
        if let Err(e) = clone_file_cow(from, to) {
            if to.exists() {
                super::workspaces::remove(to);
            }
            anyhow::bail!("clonefile failed: {e}");
        }
        Ok(started.elapsed())
    }
    #[cfg(target_os = "linux")]
    {
        let out = Command::new("cp").args(["-a", "--reflink=always"]).arg(from).arg(to).stdin(Stdio::null()).output();
        match out {
            Ok(o) if o.status.success() => Ok(started.elapsed()),
            _ => {
                if to.exists() {
                    super::workspaces::remove(to);
                }
                if let Err(e) = clone_tree_walk(from, to, false) {
                    if to.exists() {
                        super::workspaces::remove(to);
                    }
                    anyhow::bail!("FICLONE clone_tree failed: {e}");
                }
                Ok(started.elapsed())
            }
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        if let Err(e) = clone_tree_walk(from, to, false) {
            if to.exists() {
                super::workspaces::remove(to);
            }
            anyhow::bail!("CoW clone_tree failed: {e}");
        }
        Ok(started.elapsed())
    }
}

/// Clones `from` into `to` via native CoW reflink when supported, falling back safely to a regular
/// recursive copy when the filesystem lacks reflink (ext4, NTFS, etc.; AD-2).
pub fn clone_tree_or_copy(from: &Path, to: &Path) -> anyhow::Result<(Duration, bool)> {
    if let Ok(d) = clone_tree(from, to) {
        return Ok((d, true));
    }
    if to.exists() {
        super::workspaces::remove(to);
    }
    let started = Instant::now();
    clone_tree_walk(from, to, true)?;
    Ok((started.elapsed(), false))
}

/// The bytes `dir` holds on its volume: the blocks of its files and folders, links not followed
/// and a file of several names counted once. Shared extents aren't read: a clone counts whole.
pub fn usage(dir: &Path) -> u64 {
    let mut total = 0u64;
    let mut seen: HashSet<(u64, u64)> = HashSet::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let Ok(m) = e.metadata() else { continue };
            if m.is_dir() {
                todo.push(e.path());
            }
            if first_name(&m, &mut seen) {
                total = total.saturating_add(on_disk(&m));
            }
        }
    }
    total
}

#[cfg(unix)]
fn on_disk(m: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt as _;
    m.blocks().saturating_mul(512)
}

#[cfg(not(unix))]
fn on_disk(m: &std::fs::Metadata) -> u64 {
    m.len()
}

/// Whether this is the first of a file's names seen (a hard link's others aren't counted again).
#[cfg(unix)]
fn first_name(m: &std::fs::Metadata, seen: &mut HashSet<(u64, u64)>) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    m.is_dir() || m.nlink() < 2 || seen.insert((m.dev(), m.ino()))
}

#[cfg(not(unix))]
fn first_name(_m: &std::fs::Metadata, _seen: &mut HashSet<(u64, u64)>) -> bool {
    true
}

/// This runner's budget for warm workspaces (W24-R15): `KILN_WARM_MAX` (`300G`) for every lane
/// together, a quarter of the volume by default and at most 512 GiB; `KILN_WARM_FLOOR`, the free
/// space below which nothing new is kept, a tenth of the volume and at most 100 GiB.
pub fn budget(work: &Path) -> Budget {
    let env = |k: &str| std::env::var(k).ok().and_then(|v| super::cache::parse_size(&v));
    let (runner, floor) = match crate::os::disk_space(work) {
        Some((size, _)) if size > 0 => ((size / 4).min(512 << 30), (size / 10).min(100 << 30)),
        _ => (64 << 30, 10 << 30),
    };
    // kiln's own tests keep no floor of the machine's volume unless they set one: theirs is shared
    // with whatever else fills it (a gate's host at 70 GiB free ran every warm leg cold). The
    // floor's own tests give their budgets one.
    let floor = if cfg!(test) { 0 } else { floor };
    Budget { runner: env("KILN_WARM_MAX").unwrap_or(runner), floor: env("KILN_WARM_FLOOR").unwrap_or(floor), slots: SLOTS }
}

/// Every lane's directory under `<work>/warm`.
fn lanes(work: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for repo in std::fs::read_dir(root(work)).into_iter().flatten().flatten() {
        if repo.file_name().to_string_lossy().starts_with('.') || !repo.path().is_dir() {
            continue;
        }
        for lane in std::fs::read_dir(repo.path()).into_iter().flatten().flatten() {
            if lane.path().is_dir() {
                out.push(lane.path());
            }
        }
    }
    out.sort();
    out
}

/// `git -C dir args…`: what it printed, or why it failed.
fn git(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    let mut cmd = Command::new("git");
    crate::os::git_no_prompts(cmd.arg("-C").arg(dir).args(args).stdin(Stdio::null()));
    let out = cmd.output()?;
    anyhow::ensure!(out.status.success(), "git {}: {}", args.first().copied().unwrap_or_default(), String::from_utf8_lossy(&out.stderr).trim());
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Whether the repository at `repo` (its own `.git`, never one it's inside) has commit `sha`.
pub fn has_commit(repo: &Path, sha: &str) -> bool {
    !sha.is_empty() && repo.join(".git").exists() && git(repo, &["cat-file", "-e", format!("{sha}^{{commit}}").as_str()]).is_ok()
}

/// The commit the repository at `repo` has checked out.
fn head(repo: &Path) -> Option<String> {
    if !repo.join(".git").exists() {
        return None;
    }
    git(repo, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]).ok().map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

/// The commit the repository at `repo` has checked out and its tree, as git computes them from
/// what it holds (docs/ci.md W27-R05: a leg's receipt of its checkout).
pub fn head_and_tree(repo: &Path) -> Option<(String, String)> {
    let commit = head(repo)?;
    let tree = git(repo, &["rev-parse", "--verify", "--quiet", "HEAD^{tree}"]).ok().map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())?;
    Some((commit, tree))
}

/// This runner's mirror of `repo` (v1's `<work>/git/<repository>.git`, or under `KILN_GIT_CACHE`),
/// when it has one.
pub fn mirror_of(work: &Path, repo: &str) -> Option<PathBuf> {
    let cache = std::env::var_os("KILN_GIT_CACHE").map_or_else(|| work.join("git"), PathBuf::from);
    let slug: String = repo.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    let m = cache.join(format!("{slug}.git"));
    m.join("HEAD").is_file().then_some(m)
}

/// This runner's mirror of `repo`, when it has commit `sha`: where a slot fetches it from without
/// asking the server.
pub fn mirror_with(work: &Path, repo: &str, sha: &str) -> Option<PathBuf> {
    let m = mirror_of(work, repo)?;
    (!sha.is_empty() && git(&m, &["cat-file", "-e", format!("{sha}^{{commit}}").as_str()]).is_ok()).then_some(m)
}

/// How many commits apart each free slot's base is from `sha`: none for its own commit, else as
/// this runner's mirror counts them (both sides of their merge base), where it has both.
fn distances(work: &Path, repo: &str, sha: &str, found: &[Slot]) -> BTreeMap<u32, u64> {
    let mirror = mirror_of(work, repo);
    found
        .iter()
        .filter(|s| s.state == State::Free)
        .filter_map(|s| {
            let base = s.base.as_deref()?;
            if base == sha {
                return Some((s.n, 0));
            }
            let out = git(mirror.as_deref()?, &["rev-list", "--count", "--left-right", format!("{base}...{sha}").as_str()]).ok()?;
            let mut sides = out.split_whitespace().map(|p| p.parse::<u64>().ok());
            let (a, b) = (sides.next()??, sides.next()??);
            Some((s.n, a.saturating_add(b)))
        })
        .collect()
}

/// A job's kept folders (`warm: [target]`) as paths in its workspace, and those that aren't (an
/// absolute path, `..`, a glob, `.git`), which aren't kept.
pub fn kept_paths(given: &[String]) -> (Vec<String>, Vec<String>) {
    let (mut ok, mut refused) = (Vec::<String>::new(), Vec::new());
    for g in given {
        let p = g.trim().trim_end_matches('/');
        let inside = !p.is_empty()
            && !p.starts_with('/')
            && !p.contains(['\\', '*', '?', '[', ':'])
            && !p.split('/').any(|c| c.is_empty() || c == "." || c == ".." || c == ".git");
        if !inside {
            refused.push(g.clone());
        } else if !ok.iter().any(|k| k == p) {
            ok.push(p.to_owned());
        }
    }
    (ok, refused)
}

/// A leg's lane (W24-R11), from its assignment: its repository; its workflow's file and its job's
/// id; its matrix values; its executor and the image it runs in. A profile, and the toolchain's
/// own identity, aren't known here yet.
pub fn lane_of(a: &AssignmentV2) -> LaneOf {
    let g = &a.contexts.github;
    let s = |k: &str| g.get(k).and_then(serde_json::Value::as_str).unwrap_or_default();
    // `owner/repo/<path>@<ref>`: the file, not the ref, so a branch's legs share trunk's lane.
    let workflow = s("workflow_ref").strip_prefix(s("repository")).map(|x| x.trim_start_matches('/')).and_then(|x| x.rsplit_once('@')).map_or("", |(p, _)| p);
    // As the server keys the lane for placement too (W24-R18), but for the toolchain.
    let toolchain = slots::toolchain(&a.executor.kind, a.executor.image.as_deref(), a.container.as_deref());
    slots::lane_for(&a.repo, workflow, &a.leg.job_id, &a.contexts.matrix, toolchain)
}

/// What a leg asks of its lane.
#[derive(Debug, Clone)]
pub struct Ask {
    pub repo: String,
    pub lane: LaneOf,
    /// The leg, named in its slot's record while it holds it.
    pub leg: String,
    /// The commit it checks out.
    pub sha: String,
    pub trusted: bool,
    /// Its kept folders, as [`kept_paths`] has them.
    pub kept: Vec<String>,
    /// Its lane's budget: the job's `warm.budget`.
    pub budget: Option<u64>,
    /// Its workspace's name in its runner workspace (its repository's).
    pub name: String,
}

/// A leg's hold on a warm workspace, until it's [`release`]d. Dropped without one (its runner
/// stopped), its slot is found leased with no one holding it: the next lease resets or drops it.
#[derive(Debug)]
pub struct Lease {
    /// The leg's runner workspace: a slot of its lane, or an untrusted leg's throwaway clone of one.
    pub dir: PathBuf,
    /// What the leg's log says of it.
    pub said: String,
    /// It holds a checkout the leg starts from: warm, not a new, empty slot (W24-R18's history).
    pub warm: bool,
    /// Its lane's directory.
    pub lane: PathBuf,
    /// The slot's number; `None` for a throwaway clone.
    n: Option<u32>,
    name: String,
    quarantine: bool,
    _lock: File,
}

impl Drop for Lease {
    /// Its lock let go of outright (W24-R18): closing it alone doesn't while a child of this
    /// process holds a copy (a fork's descriptors live until its exec), and the lane's next leg
    /// would find the slot leased and start cold.
    fn drop(&mut self) {
        let _ = self._lock.unlock();
    }
}

/// What a lease gave.
#[derive(Debug)]
pub enum Leased {
    Warm(Lease),
    /// No warm workspace (why, for the leg's log): the leg runs cold in a workspace of its own.
    Cold(String),
}

fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / f64::from(1u32 << 30))
}

fn ago(secs: i64) -> String {
    match secs.max(0) {
        s if s < 120 => format!("{s}s ago"),
        s if s < 7_200 => format!("{}m ago", s / 60),
        s if s < 172_800 => format!("{}h ago", s / 3_600),
        s => format!("{}d ago", s / 86_400),
    }
}

/// A slot's state, for the leg's log: its commit, how far from the leg's, and when it was let go.
fn at(s: &Slot, distance: Option<u64>, now: i64) -> String {
    match &s.base {
        Some(b) => {
            let far = match distance {
                Some(0) => "the leg's own commit".to_owned(),
                Some(d) => format!("{d} commits from the leg's"),
                None => "how far from the leg's isn't known here".to_owned(),
            };
            format!("at {} ({far}), let go {}", b.get(..12).unwrap_or(b), ago(now - s.used))
        }
        None => "with no checkout".to_owned(),
    }
}

/// Why a leg runs cold, for its log.
fn cold(why: Full, lane: &[Slot], budget: &Budget, lane_budget: Option<u64>, disk: &Disk) -> String {
    let leased = if lane.is_empty() { "the lane has no workspace yet".to_owned() } else { format!("each of the lane's {} workspaces is leased", lane.len()) };
    let room = match why {
        Full::Floor => format!("the volume has {} free, below the floor ({}) under which nothing new is kept", gib(disk.free), gib(budget.floor)),
        Full::Runner => format!("this runner's warm workspaces hold {} of their budget of {} (`KILN_WARM_MAX`)", gib(disk.kept), gib(budget.runner)),
        Full::Lane => format!("they hold {} of the job's `warm.budget` of {}", gib(slots::lane_bytes(lane)), gib(lane_budget.unwrap_or_default())),
        Full::Slots => format!("a lane keeps at most {} workspaces", budget.slots),
    };
    format!("No warm workspace: {leased}, and {room}. The leg runs cold.")
}

/// Leases a warm workspace for a leg (W24-R11); blocking, under the lane's lock.
pub fn lease(work: &Path, ask: &Ask) -> anyhow::Result<Leased> {
    let root = root(work);
    std::fs::create_dir_all(&root)?;
    lease_with(work, ask, clones(&root), &budget(work))
}

/// [`lease`], with whether the volume clones and the runner's budget given.
pub fn lease_with(work: &Path, ask: &Ask, clones: Clones, budget: &Budget) -> anyhow::Result<Leased> {
    use anyhow::Context as _;
    let _ = records(work);
    let key = slots::lane(&ask.lane).hex();
    let lane = lane_dir(work, &ask.repo, &key);
    std::fs::create_dir_all(&lane).with_context(|| format!("create {}", lane.display()))?;
    let _locked = lock_file(&lane.join(".lock")).context("the lane's lock")?;
    let about = LaneFile { key: key.clone(), lane: ask.lane.clone(), budget: ask.budget, kept: ask.kept.clone() };
    let _ = std::fs::write(lane.join("lane.json"), serde_json::to_vec_pretty(&about)?);
    let now = crate::util::now_unix();
    let mut found = recover_lane(work, &lane, &ask.name, now);
    let distance = distances(work, &ask.repo, &ask.sha, &found);
    let others = lanes(work).into_iter().filter(|l| *l != lane).fold(0u64, |a, l| a.saturating_add(slots::lane_bytes(&read_slots(&l))));
    let disk = Disk { free: crate::os::disk_available(&lane).unwrap_or(u64::MAX), kept: others.saturating_add(slots::lane_bytes(&found)) };
    if !ask.trusted {
        return Ok(throwaway(work, &lane, ask, &found, &distance, clones, budget, &disk));
    }
    let kept = if ask.kept.is_empty() { "nothing".to_owned() } else { ask.kept.join(", ") };
    // A free slot whose lease another process holds after all (it can't, under the lane's lock,
    // but a record is only a file) is taken for leased, and another chosen.
    for _ in 0..=SLOTS {
        let c = slots::choose(&found, &distance, clones, ask.budget, budget, &disk);
        let n = match c.take {
            Take::Slot(n) | Take::New(n) => n,
            Take::Cold(why) => return Ok(Leased::Cold(cold(why, &found, budget, ask.budget, &disk))),
        };
        let dir = slot_dir(&lane, n);
        let Some(lock) = try_lock_file(&lease_path(&dir)) else {
            match found.iter_mut().find(|s| s.n == n) {
                Some(s) => s.state = State::Leased,
                None => found.push(Slot { n, state: State::Leased, ..Slot::default() }),
            }
            continue;
        };
        let mut said = String::new();
        let mut s = found.iter().find(|s| s.n == n).cloned().unwrap_or(Slot { n, used: now, ..Slot::default() });
        if let Take::Slot(_) = c.take {
            said.push_str(&format!("Warm workspace: slot {n} of the job's lane on this runner, {}; kept: {kept}.", at(&s, distance.get(&n).copied(), now)));
        } else {
            let why = if found.is_empty() { "the lane's first: cold this time, warm for the job's next legs here".to_owned() } else { format!("cold this time: each of the lane's {} workspaces is leased", found.len()) };
            said.push_str(&format!("Warm workspace: a new slot {n} of the job's lane on this runner ({why}); kept: {kept}."));
        }
        // The spare, cloned before the leg writes: a leg of the lane that comes while this one runs
        // gets a clone of a workspace no one is writing.
        if let Some(m) = c.spare {
            match clone_tree(&dir, &slot_dir(&lane, m)) {
                Ok(took) => {
                    let shared = s.bytes.saturating_add(s.shared);
                    let spare = Slot { n: m, state: State::Free, base: s.base.clone(), used: s.used, bytes: 0, shared, holder: None };
                    s.bytes = 0;
                    s.shared = shared;
                    if write_slot(&lane, &spare).is_ok() {
                        said.push_str(&format!(" A copy-on-write clone of it (slot {m}, made in {:.1}s) waits for a leg of the lane that comes while this one runs.", took.as_secs_f64()));
                    }
                }
                Err(e) => tracing::warn!(lane = %lane.display(), error = %format!("{e:#}"), "a warm workspace's spare couldn't be cloned"),
            }
        }
        if let Err(e) = prepare(&dir, &ask.name) {
            // Something the last leg left that this runner can't remove (a container's root files):
            // the slot is never leased again, and goes at the next sweep.
            let _ = write_slot(&lane, &Slot { state: State::Quarantined, holder: None, ..s });
            return Ok(Leased::Cold(format!("No warm workspace: slot {n} of the job's lane couldn't be cleared ({e}), so it goes. The leg runs cold.")));
        }
        let warm = matches!(c.take, Take::Slot(_)) && s.base.is_some();
        write_slot(&lane, &Slot { state: State::Leased, holder: Some(ask.leg.clone()), ..s }).context("the slot's record")?;
        moved();
        return Ok(Leased::Warm(Lease { dir, said, warm, lane, n: Some(n), name: ask.name.clone(), quarantine: false, _lock: lock }));
    }
    Ok(Leased::Cold("No warm workspace: the lane's workspaces are all held. The leg runs cold.".to_owned()))
}

/// An untrusted leg's lease: a throwaway copy-on-write clone of a free slot, or cold.
#[allow(clippy::too_many_arguments)]
fn throwaway(work: &Path, lane: &Path, ask: &Ask, found: &[Slot], distance: &BTreeMap<u32, u64>, clones: Clones, budget: &Budget, disk: &Disk) -> Leased {
    let Some(n) = slots::throwaway(found, distance, clones, budget, disk) else {
        let why = if clones == Clones::No {
            "this runner's volume can't clone one".to_owned()
        } else if disk.free < budget.floor {
            format!("the volume has {} free, below its floor ({})", gib(disk.free), gib(budget.floor))
        } else {
            "the lane has no free workspace to clone".to_owned()
        };
        return Leased::Cold(format!("No warm workspace: an untrusted leg works only on a throwaway clone of one, and {why}. The leg runs cold."));
    };
    let dir = lane.join(format!("t-{}", crate::util::new_id()));
    let Some(lock) = try_lock_file(&lease_path(&dir)) else { return Leased::Cold("No warm workspace: its throwaway clone couldn't be locked. The leg runs cold.".to_owned()) };
    let now = crate::util::now_unix();
    let s = found.iter().find(|s| s.n == n).cloned().unwrap_or_default();
    match clone_tree(&slot_dir(lane, n), &dir).and_then(|took| prepare(&dir, &ask.name).map(|()| took).map_err(anyhow::Error::from)) {
        Ok(took) => Leased::Warm(Lease {
            said: format!("Warm workspace: a throwaway copy-on-write clone of slot {n} of the job's lane, {}, made in {:.1}s. The leg is untrusted: nothing it writes is kept.", at(&s, distance.get(&n).copied(), now), took.as_secs_f64()),
            dir,
            warm: s.base.is_some(),
            lane: lane.to_path_buf(),
            n: None,
            name: ask.name.clone(),
            quarantine: false,
            _lock: lock,
        }),
        Err(e) => {
            if dir.exists() {
                trash(work, &dir);
            }
            let _ = std::fs::remove_file(lease_path(&dir));
            Leased::Cold(format!("No warm workspace: the lane's workspace couldn't be cloned ({e:#}). The leg runs cold."))
        }
    }
}

/// A slot made ready for its leg: everything in it but the workspace goes (the last leg's
/// `_temp`, what it made beside its repository, a keep's mark), and what a leg left beside it
/// (its Docker socket, BuildKit's config).
fn prepare(dir: &Path, name: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(dir.join(name))?;
    for e in std::fs::read_dir(dir)?.flatten() {
        if e.file_name().to_str() != Some(name) {
            remove_any(&e.path())?;
        }
    }
    for ext in ["docker.sock", "buildkitd.toml"] {
        let _ = std::fs::remove_file(dir.with_extension(ext));
    }
    Ok(())
}

/// A slot reset to its repository: everything but its workspace's `.git` goes, with the locks a
/// git stopped mid-way left in it.
fn reset(dir: &Path, name: &str) -> std::io::Result<()> {
    for e in std::fs::read_dir(dir)?.flatten() {
        if e.file_name().to_str() != Some(name) {
            remove_any(&e.path())?;
        }
    }
    let ws = dir.join(name);
    for e in std::fs::read_dir(&ws).into_iter().flatten().flatten() {
        if e.file_name().to_str() != Some(".git") {
            remove_any(&e.path())?;
        }
    }
    for e in std::fs::read_dir(ws.join(".git")).into_iter().flatten().flatten() {
        if e.path().extension().is_some_and(|x| x == "lock") {
            let _ = std::fs::remove_file(e.path());
        }
    }
    Ok(())
}

/// A lane's slots as a lease finds them, each recovered (W24-R11): one leased by a leg that's gone
/// (no one holds its lock, and it isn't kept to look into) is reset to its repository or dropped;
/// throwaway clones no leg holds, and records of slots that are gone, go.
fn recover_lane(work: &Path, lane: &Path, name: &str, now: i64) -> Vec<Slot> {
    for e in std::fs::read_dir(lane).into_iter().flatten().flatten() {
        let (path, file) = (e.path(), e.file_name().to_string_lossy().into_owned());
        if file.starts_with("t-") && path.is_dir() && !held(&path) {
            trash(work, &path);
        } else if let Some(n) = file.strip_suffix(".json").and_then(|s| s.parse::<u32>().ok())
            && !slot_dir(lane, n).is_dir()
        {
            let _ = std::fs::remove_file(&path);
        }
    }
    let mut out = Vec::new();
    for s in read_slots(lane) {
        let dir = slot_dir(lane, s.n);
        let alive = held(&dir) || super::workspaces::kept_until(&dir).is_some_and(|t| t > now);
        match slots::recover(&s, alive) {
            Recovery::Keep => out.push(s),
            Recovery::Reset => match reset(&dir, name) {
                Ok(()) => {
                    tracing::info!(slot = %dir.display(), "a warm workspace whose leg died was reset to its repository");
                    let s = Slot { state: State::Free, base: None, holder: None, ..s };
                    let _ = write_slot(lane, &s);
                    out.push(s);
                }
                Err(e) => {
                    tracing::warn!(slot = %dir.display(), error = %e, "a warm workspace whose leg died couldn't be reset: it goes");
                    drop_slot(work, lane, s.n);
                }
            },
            Recovery::Drop => drop_slot(work, lane, s.n),
        }
    }
    out
}

/// A leg is done with its warm workspace (blocking). A slot goes back to its lane as it is, free
/// for the lane's next leg (or quarantined, when it couldn't be checked out in place or cleared),
/// its base the commit its repository has checked out; a throwaway clone goes, nothing of it
/// kept. The slot to measure, when it was one.
pub fn release(work: &Path, l: Lease) -> Option<(PathBuf, u32)> {
    let Some(n) = l.n else {
        trash(work, &l.dir);
        return None;
    };
    let base = head(&l.dir.join(&l.name));
    let lane = l.lane.clone();
    let guard = lock_file(&lane.join(".lock"));
    let s = read_slots(&lane).into_iter().find(|s| s.n == n).unwrap_or(Slot { n, ..Slot::default() });
    let state = if l.quarantine { State::Quarantined } else { State::Free };
    if let Err(e) = write_slot(&lane, &Slot { state, base, used: crate::util::now_unix(), holder: None, ..s }) {
        tracing::warn!(lane = %lane.display(), error = %e, "a warm workspace's record couldn't be written");
    }
    moved();
    // Its lock goes before the lane's: a lease never finds it free and held.
    drop(l);
    drop(guard);
    Some((lane, n))
}

/// What's over budget, dropped (W24-R15): every lane read, `slots::evict` deciding, and each slot
/// dropped under its lane's lock if no lease came for it since. What went, said.
pub fn sweep(work: &Path, budget: &Budget) -> Vec<String> {
    let dirs = lanes(work);
    let found: Vec<slots::Lane> = dirs.iter().map(|l| slots::Lane { slots: read_slots(l), budget: read_lane(l).and_then(|f| f.budget) }).collect();
    let free = crate::os::disk_available(&root(work)).unwrap_or(u64::MAX);
    let mut went = Vec::new();
    for (i, n, why) in slots::evict(&found, budget, free) {
        let Some(lane) = dirs.get(i) else { continue };
        let Ok(_locked) = lock_file(&lane.join(".lock")) else { continue };
        let now = read_slots(lane).into_iter().find(|s| s.n == n);
        if now.is_none_or(|s| s.state == State::Leased) || held(&slot_dir(lane, n)) {
            continue;
        }
        drop_slot(work, lane, n);
        let why = match why {
            Why::Quarantined => "it was quarantined",
            Why::Lane => "its lane held more than the job's budget",
            Why::Runner => "this runner's warm workspaces held more than their budget",
            Why::Floor => "the volume was below its floor",
        };
        went.push(format!("slot {n} of {}: {why}", lane.display()));
    }
    went
}

/// The runner scope's defaults (W24-R31): `KILN_WARM_MAX` as its ceiling and `KILN_WARM_FLOOR` as
/// its floor, where they're set.
pub fn env_policy() -> reap::Policy {
    let env = |k: &str| std::env::var(k).ok().and_then(|v| super::cache::parse_size(&v)).map(reap::Size::Bytes);
    reap::Policy { ceiling: env("KILN_WARM_MAX"), floor: env("KILN_WARM_FLOOR"), ..reap::Policy::default() }
}

/// What the reaper last did here (W24-R31), newest last, for the server (`WorkState`'s `reaped`).
static REAPED: LazyLock<parking_lot::Mutex<std::collections::VecDeque<reap::Eviction>>> = LazyLock::new(Default::default);

/// The reaper's evictions on this runner since the server last took them.
pub fn take_reaped() -> Vec<reap::Eviction> {
    REAPED.lock().drain(..).collect()
}

/// An eviction of the reaper's, kept for the server with the rest (the newest 200).
pub fn keep_reaped(e: reap::Eviction) {
    let mut kept = REAPED.lock();
    kept.push_back(e);
    while kept.len() > 200 {
        kept.pop_front();
    }
}

/// W24-R31's reaper over this runner's warm workspaces. The policy is `layers` (the server's
/// system and runner scopes) over [`env_policy`]; the volume `disk` (`(size, free)`, measured with
/// statvfs when `None`). When free space is under the floor, the workspaces past their ceiling, or
/// the schedule due (`last`: when it last reaped on schedule), each slot no leg holds is an entry
/// of its lane, worth the time its lane's warm runs save over its cold ones, and
/// `kiln_ci::work::reap::plan` decides; each eviction is dropped under its lane's lock, logged,
/// counted and kept for the server. Why it ran, and what went.
pub fn reap(work: &Path, layers: &[(reap::Scope, reap::Policy)], last: Option<i64>, now: i64, disk: Option<(u64, u64)>) -> (Option<reap::Trigger>, Vec<reap::Eviction>) {
    let Some((size, free)) = disk.or_else(|| crate::os::disk_space(&root(work))) else { return (None, Vec::new()) };
    let env = env_policy();
    let mut all: Vec<(reap::Scope, &reap::Policy)> = layers.iter().map(|(s, p)| (*s, p)).collect();
    all.insert(0, (reap::Scope::Runner, &env));
    let policy = reap::resolve(size, &all);
    let mut entries = Vec::new();
    let mut held_bytes = 0u64;
    for lane in lanes(work) {
        let runs = read_runs(&lane);
        let median = |v: &[u64]| -> u64 {
            let mut v = v.to_vec();
            v.sort_unstable();
            v.get(v.len() / 2).copied().unwrap_or(0)
        };
        let saved_ms = median(&runs.cold_ms).saturating_sub(median(&runs.warm_ms));
        for slot in read_slots(&lane) {
            held_bytes = held_bytes.saturating_add(slot.bytes);
            if slot.state == State::Leased || held(&slot_dir(&lane, slot.n)) {
                continue;
            }
            entries.push(reap::Entry { id: format!("{}#{}", lane.display(), slot.n), group: lane.display().to_string(), bytes: slot.bytes, used: slot.used, saved_ms });
        }
    }
    let Some(trigger) = reap::due(&policy, free, held_bytes, 0, last, now) else { return (None, Vec::new()) };
    let mut went = Vec::new();
    for e in reap::plan(&policy, &entries, free, held_bytes, now) {
        let Some((lane, n)) = e.id.rsplit_once('#').and_then(|(l, n)| Some((PathBuf::from(l), n.parse::<u32>().ok()?))) else { continue };
        let Ok(_locked) = lock_file(&lane.join(".lock")) else { continue };
        if read_slots(&lane).into_iter().find(|s| s.n == n).is_none_or(|s| s.state == State::Leased) || held(&slot_dir(&lane, n)) {
            continue;
        }
        drop_slot(work, &lane, n);
        let reason = match e.reason {
            reap::Reason::MaxAge => "max_age",
            reap::Reason::Target => "target",
            reap::Reason::Floor => "floor",
            reap::Reason::Pressure => "pressure",
        };
        tracing::info!(slot = %e.id, bytes = e.bytes, reason, rule = e.rule, scope = ?e.scope, trigger = ?trigger, "the reaper evicted a warm workspace");
        crate::metrics::global().work_reaped_bytes.add(&["warm", reason], e.bytes);
        went.push(e);
    }
    if !went.is_empty() {
        empty_trash(work);
        moved();
        let mut kept = REAPED.lock();
        kept.extend(went.iter().cloned());
        while kept.len() > 200 {
            kept.pop_front();
        }
    }
    (Some(trigger), went)
}

/// The server's reaper policies for this runner (its system and runner scopes), as it last said.
static SERVER_POLICIES: LazyLock<parking_lot::Mutex<Vec<(reap::Scope, reap::Policy)>>> = LazyLock::new(Default::default);

/// The server's reaper policies for this runner, as it last said (W24-R31).
pub fn set_server_policies(layers: Vec<(reap::Scope, reap::Policy)>) {
    *SERVER_POLICIES.lock() = layers;
}

/// The server's reaper policies for this runner (its system and runner scopes), as it last said.
pub fn server_policies() -> Vec<(reap::Scope, reap::Policy)> {
    SERVER_POLICIES.lock().clone()
}

/// W24-R31: the reaper's clock on this runner. Every minute it checks whether free space, the
/// ceiling or the schedule calls for a reap; it starts once per process.
#[allow(clippy::disallowed_methods)] // (e) warm workspaces reaped every minute; their expiries are deadlines
pub fn start_reaper(work: &Path) {
    static STARTED: std::sync::Once = std::sync::Once::new();
    let work = work.to_path_buf();
    STARTED.call_once(move || {
        crate::rt::spawn(async move {
            let mut last: Option<i64> = None;
            loop {
                crate::rt::sleep(Duration::from_secs(60)).await;
                let (w, l, layers, now) = (work.clone(), last, SERVER_POLICIES.lock().clone(), crate::util::now_unix());
                if let Ok((Some(reap::Trigger::Schedule), _)) = crate::rt::blocking(move || reap(&w, &layers, l, now, None)).await {
                    last = Some(now);
                }
            }
        });
    });
}

/// The warm workspaces this process's legs hold, by directory, each with its runner's work
/// directory.
static HELD: LazyLock<parking_lot::Mutex<HashMap<PathBuf, (PathBuf, Lease)>>> = LazyLock::new(Default::default);

/// A leg holds `lease` until its workspace is let go ([`let_go`]).
pub fn hold(work: &Path, lease: Lease) {
    HELD.lock().insert(lease.dir.clone(), (work.to_path_buf(), lease));
}

/// A held workspace that couldn't be checked out in place or cleared: never leased again, it goes
/// at the next sweep.
pub fn quarantine(dir: &Path) {
    if let Some((_, l)) = HELD.lock().get_mut(dir) {
        l.quarantine = true;
    }
}

/// The workspace at `dir` let go (its leg ended, or a kept leg's keep ran out). When it's a warm
/// one held here it goes back to its lane (a throwaway clone is removed), then the slot is
/// measured and what's over budget goes, in the background. Whether it was one.
pub async fn let_go(dir: &Path) -> bool {
    let Some((work, lease)) = HELD.lock().remove(dir) else { return false };
    let at = work.clone();
    let measured = crate::rt::blocking(move || release(&at, lease)).await.ok().flatten();
    crate::rt::spawn(async move {
        let went = crate::rt::blocking(move || settle(&work, measured, &budget(&work))).await.unwrap_or_default();
        for what in went {
            tracing::info!(slot = %what, "a warm workspace went");
        }
    });
    true
}

/// After a release (blocking): the slot measured, what's over budget dropped, and what drops left
/// in the trash removed. What went, said.
pub fn settle(work: &Path, measured: Option<(PathBuf, u32)>, budget: &Budget) -> Vec<String> {
    if let Some((lane, n)) = measured {
        let bytes = usage(&slot_dir(&lane, n));
        if let Ok(_locked) = lock_file(&lane.join(".lock"))
            && let Some(s) = read_slots(&lane).into_iter().find(|s| s.n == n)
        {
            let _ = write_slot(&lane, &Slot { bytes, shared: 0, ..s });
        }
    }
    let went = sweep(work, budget);
    empty_trash(work);
    moved();
    went
}

/// What checking out in place did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InPlace {
    /// The commit the workspace was at, if it had one.
    pub from: Option<String>,
    /// How many files differ between that commit and the leg's (all of the leg's, from none).
    pub changed: usize,
}

/// Checks `sha` out in place in the repository at `repo` (W24-R11), made if it isn't one yet.
/// `from`, a repository on this machine (this runner's mirror), is where the commit is fetched
/// from when `repo` lacks it. Git's index is refreshed first, so a clone's files (new inodes, new
/// change times) aren't taken for changed ones; `git checkout --force` then writes only the files
/// whose content differs (the rest keep their mtimes), and `git clean -ffdx` removes everything
/// else but `kept` (paths in the workspace).
pub fn check_out(repo: &Path, sha: &str, kept: &[String], from: Option<&Path>) -> anyhow::Result<InPlace> {
    anyhow::ensure!(!sha.is_empty(), "there's no commit to check out");
    if !repo.join(".git").exists() {
        std::fs::create_dir_all(repo)?;
        git(repo, &["init", "--quiet"])?;
    }
    let before = head(repo);
    if !has_commit(repo, sha) {
        let src = from.ok_or_else(|| anyhow::anyhow!("{sha} isn't in the workspace's repository, and nothing here has it"))?;
        git(repo, &["fetch", "--quiet", "--no-tags", &*src.to_string_lossy(), sha])?;
    }
    // `-q`: what really changed is left for the checkout; the rest is refreshed.
    let _ = git(repo, &["update-index", "-q", "--refresh"]);
    let changed = match before.as_deref() {
        Some(b) if b == sha => 0,
        Some(b) => git(repo, &["diff", "--name-only", "--no-renames", b, sha]).map_or(0, |o| o.lines().count()),
        None => git(repo, &["ls-tree", "-r", "--name-only", sha]).map_or(0, |o| o.lines().count()),
    };
    git(repo, &["checkout", "--quiet", "--force", "--detach", sha])?;
    let excludes: Vec<String> = kept.iter().map(|k| format!("/{}", k.trim_matches('/'))).collect();
    let mut clean = vec!["clean", "-ffdxq"];
    for e in &excludes {
        clean.extend(["-e", e.as_str()]);
    }
    git(repo, &clean)?;
    Ok(InPlace { from: before, changed })
}

/// Clears a workspace but for its kept folders (with `git`, its repository's `.git` too), for a leg
/// whose job checks nothing out (W24-R11): what a checkout in place would leave.
pub fn clear_but(ws: &Path, kept: &[String], git: bool) -> std::io::Result<()> {
    let mut keep: Vec<PathBuf> = kept.iter().map(|k| PathBuf::from(k.trim_matches('/'))).collect();
    if git {
        keep.push(PathBuf::from(".git"));
    }
    if !ws.is_dir() {
        return Ok(());
    }
    clear_in(ws, Path::new(""), &keep)
}

fn clear_in(ws: &Path, rel: &Path, keep: &[PathBuf]) -> std::io::Result<()> {
    for e in std::fs::read_dir(ws.join(rel))? {
        let e = e?;
        let r = rel.join(e.file_name());
        if keep.contains(&r) {
            continue;
        }
        if keep.iter().any(|k| k.starts_with(&r)) && e.file_type()?.is_dir() {
            clear_in(ws, &r, keep)?;
            continue;
        }
        remove_any(&e.path())?;
    }
    Ok(())
}

// ------------------------------------------------------------------ Transactional CoW volumes (AD-2)

/// Persisted volume head metadata stored atomically in `<volume>/state.json` so restarts
/// recover exact committed generations, `AppendUnion` entry digests, and chunk sets (AD-2 Blocker #9).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedVolumeState {
    key: CowCacheKey,
    owner_domain: TrustDomain,
    snapshot: CowSnapshot,
}

/// 128-bit (32 hex chars) volume directory segment avoiding 48-bit birthday collisions.
fn dir_id_128(hex: &str) -> String {
    hex.chars().take(32).collect()
}

/// On-disk transactional Copy-on-Write cache manager wiring [`kiln_ci::work::cow`] (`CowCacheKey`,
/// `CowStore`, `CowTransaction`, `CowPromotionPolicy::{CasLww, AppendUnion}`, `ChunkLeaseTable`,
/// `PrefetchPolicy`) across APFS `clonefile`, btrfs/XFS `FICLONE`, and ReFS
/// `FSCTL_DUPLICATE_EXTENTS_TO_FILE` (with safe copy fallback).
pub struct CowVolumeManager {
    root: PathBuf,
    store: Arc<parking_lot::Mutex<CowStore>>,
    /// Generation offset reloaded from persisted `state.json` heads so generations stay strictly
    /// monotonic across runner restarts without mutating `kiln_ci::work::cow::CowStore`.
    gen_offsets: Arc<parking_lot::Mutex<BTreeMap<(kiln_ci::work::key::Key, TrustDomain), u64>>>,
    /// In-process set of active `tx/` directories so `recover_orphans()` NEVER deletes live legs.
    active_tx_dirs: Arc<parking_lot::Mutex<HashSet<PathBuf>>>,
}

/// An active on-disk transactional CoW working tree (`Fork -> Verify -> AtomicPromote | Discard`).
/// Dropping without calling [`CowVolumeManager::finish`] automatically aborts the transaction in
/// `CowStore`, discards the private working tree, releases active-leg chunk leases, and unlocks
/// the per-tx sidecar flock so crashes never leak or corrupt the committed head.
pub struct DiskCowTx {
    pub tx: CowTransaction,
    pub work_dir: PathBuf,
    pub used_cow: bool,
    volume_dir: PathBuf,
    pin_id: String,
    lock_path: PathBuf,
    _tx_lock: Option<File>,
    store: Arc<parking_lot::Mutex<CowStore>>,
    active_tx_dirs: Arc<parking_lot::Mutex<HashSet<PathBuf>>>,
    settled: bool,
}

impl Drop for DiskCowTx {
    fn drop(&mut self) {
        if !self.settled {
            let _ = self.store.lock().abort(&mut self.tx, DiscardReason::Crash("transaction dropped before finish".into()));
            if self.work_dir.exists() {
                super::workspaces::remove(&self.work_dir);
            }
        }
        super::cache::release_leg_chunks(&self.pin_id);
        self.active_tx_dirs.lock().remove(&self.work_dir);
        drop(self._tx_lock.take());
        let _ = std::fs::remove_file(&self.lock_path);
    }
}

/// Outcome of finishing a [`DiskCowTx`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CowFinish {
    pub state: TxState,
    pub live_dir: PathBuf,
}

/// Walks `dir` deterministically and hashes every regular file (`rel_path -> "sha256:<hex>"`) for
/// [`CowPromotionPolicy::AppendUnion`] and [`cow::entries_digest`] verification.
fn hash_tree_entries(dir: &Path) -> std::io::Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    if !dir.is_dir() {
        return Ok(out);
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        for e in std::fs::read_dir(&cur)? {
            let e = e?;
            let path = e.path();
            let ft = e.file_type()?;
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file() {
                let rel = path.strip_prefix(dir).unwrap_or(&path).to_string_lossy().replace('\\', "/");
                let h = crate::sync::blobs::hash_file(&path)?;
                out.insert(rel, format!("sha256:{h}"));
            } else if ft.is_symlink() {
                let rel = path.strip_prefix(dir).unwrap_or(&path).to_string_lossy().replace('\\', "/");
                let target = std::fs::read_link(&path)?;
                out.insert(rel, format!("link:{}", target.to_string_lossy()));
            }
        }
    }
    Ok(out)
}

fn adjust_state_gen(state: TxState, offset: u64) -> TxState {
    if offset == 0 {
        return state;
    }
    match state {
        TxState::Promoted { generation, snapshot_digest, policy, superseded_generation } => TxState::Promoted {
            generation: generation.saturating_add(offset),
            snapshot_digest,
            policy,
            superseded_generation: superseded_generation.map(|g| g.saturating_add(offset)),
        },
        other => other,
    }
}

/// Parses the monotonic generation prefix from `.trash/old-{gen:016}-{id}` (returning `Some(0)`
/// for legacy `old-<id>` entries and `None` for unrelated files; P2 #6).
fn parse_trash_gen(name: &str) -> Option<u64> {
    let rest = name.strip_prefix("old-")?;
    if let Some((gen_str, _)) = rest.split_once('-')
        && let Ok(generation) = gen_str.parse::<u64>()
    {
        return Some(generation);
    }
    Some(0)
}

/// Recovers a missing `live/` directory from `.trash/old-*` under `vol_dir/.lock`, selecting the
/// entry matching `state.json`'s generation when present, otherwise the highest monotonic
/// generation (P2 #6).
fn recover_live_from_trash(vol_dir: &Path) {
    let live = vol_dir.join("live");
    if live.exists() {
        return;
    }
    let trash_dir = vol_dir.join(".trash");
    let saved_gen = std::fs::read(vol_dir.join("state.json"))
        .ok()
        .and_then(|raw| serde_json::from_slice::<PersistedVolumeState>(&raw).ok())
        .map(|s| s.snapshot.generation);
    let mut candidates: Vec<(PathBuf, u64, String)> = Vec::new();
    for entry in std::fs::read_dir(&trash_dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(generation) = parse_trash_gen(&name) {
            candidates.push((path, generation, name));
        }
    }
    if candidates.is_empty() {
        return;
    }
    let chosen = saved_gen
        .and_then(|want| {
            candidates
                .iter()
                .filter(|(_, g, _)| *g == want)
                .max_by(|a, b| a.2.cmp(&b.2))
        })
        .or_else(|| candidates.iter().max_by(|a, b| a.1.cmp(&b.1).then_with(|| a.2.cmp(&b.2))));
    if let Some((path, _, _)) = chosen {
        let _ = std::fs::rename(path, &live);
    }
}

/// Durably persists `state.json` via write + `sync_all` + atomic rename (cleaning up the temp file
/// on any error; P2 #6).
fn write_state_atomic(state_path: &Path, persisted: &PersistedVolumeState) -> std::io::Result<()> {
    use std::io::Write as _;
    let bytes = serde_json::to_vec(persisted).map_err(std::io::Error::other)?;
    let tmp = state_path.with_extension(format!("json.{}", crate::util::new_id()));
    let res = (|| -> std::io::Result<()> {
        let mut f = File::create(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, state_path)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Recursively sweeps lingering `.kiln-union-*` temp files inside `dir` (without following
/// symlinks) left behind by a crash mid-`AppendUnion` merge (P2 #6).
fn sweep_union_temps(dir: &Path) -> usize {
    let mut swept = 0usize;
    if !dir.is_dir() {
        return 0;
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        for entry in std::fs::read_dir(&cur).into_iter().flatten().flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            let path = entry.path();
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file()
                && entry.file_name().to_string_lossy().starts_with(".kiln-union-")
                && std::fs::remove_file(&path).is_ok()
            {
                swept = swept.saturating_add(1);
            }
        }
    }
    swept
}

/// Tracks newly created files/symlinks and directories during [`merge_append_union`] so any
/// mid-tree error or subsequent `state.json` persistence failure rolls back `live/` cleanly (P2 #6).
#[derive(Default)]
struct UnionRollback {
    created_files: Vec<PathBuf>,
    created_dirs: Vec<PathBuf>,
}

impl UnionRollback {
    fn rollback(&self) {
        for f in self.created_files.iter().rev() {
            let _ = std::fs::remove_file(f);
        }
        for d in self.created_dirs.iter().rev() {
            let _ = std::fs::remove_dir(d);
        }
    }
}

impl CowVolumeManager {
    pub fn new(work_dir: &Path, prefetch: PrefetchPolicy) -> Self {
        let root = work_dir.join("cow");
        let mut store = CowStore::new(prefetch);
        let mut gen_offsets: BTreeMap<(kiln_ci::work::key::Key, TrustDomain), u64> = BTreeMap::new();

        // Reload persisted `state.json` snapshots across restarts so committed heads,
        // `AppendUnion` entry digests, and monotonic generation numbers survive restarts (AD-2 Blocker #9).
        // Also restore missing `live/` from `.trash/old-*` under `.lock` BEFORE reading `state.json`
        // choosing the entry matching `state.json` (or highest monotonic generation; P2 #6).
        for key_dir in std::fs::read_dir(&root).into_iter().flatten().flatten() {
            for dom_dir in std::fs::read_dir(key_dir.path()).into_iter().flatten().flatten() {
                let vol_dir = dom_dir.path();
                if !vol_dir.is_dir() {
                    continue;
                }
                let Ok(_vol_lock) = lock_file(&vol_dir.join(".lock")) else { continue };
                recover_live_from_trash(&vol_dir);
                if !vol_dir.join("live").is_dir() {
                    continue;
                }
                let Ok(raw) = std::fs::read(vol_dir.join("state.json")) else { continue };
                let Ok(saved) = serde_json::from_slice::<PersistedVolumeState>(&raw) else { continue };
                if let Ok(mut tx) = store.fork(
                    saved.key.clone(),
                    saved.owner_domain.clone(),
                    saved.owner_domain.clone(),
                    CowPromotionPolicy::CasLww,
                    false,
                    &[],
                    0,
                ) {
                    let verify = VerifyOutcome::Ok {
                        snapshot_digest: saved.snapshot.digest.clone(),
                        added_entries: saved.snapshot.entries.clone(),
                    };
                    if store.complete(&mut tx, LegExit::Exited(0), verify, saved.snapshot.chunks.clone()).is_ok() {
                        let offset = saved.snapshot.generation.saturating_sub(1);
                        if offset > 0 {
                            gen_offsets.insert((saved.key.digest(), saved.owner_domain), offset);
                        }
                    }
                }
            }
        }

        Self {
            root,
            store: Arc::new(parking_lot::Mutex::new(store)),
            gen_offsets: Arc::new(parking_lot::Mutex::new(gen_offsets)),
            active_tx_dirs: Arc::new(parking_lot::Mutex::new(HashSet::new())),
        }
    }

    /// Reloads `state.json` under `vol_dir/.lock` when on-disk persisted state differs from our
    /// in-memory `CowStore` head so sibling runner processes sharing `work_dir` stay coherent
    /// (monotonic generations, accurate `AppendUnion` entries, and crash-recovered `live/`; P2 #6).
    fn sync_volume_from_disk(&self, vol_dir: &Path, key: &CowCacheKey, owner_domain: &TrustDomain) {
        recover_live_from_trash(vol_dir);
        if !vol_dir.join("live").is_dir() {
            return;
        }
        let Ok(raw) = std::fs::read(vol_dir.join("state.json")) else { return };
        let Ok(saved) = serde_json::from_slice::<PersistedVolumeState>(&raw) else { return };
        let map_key = (key.digest(), owner_domain.clone());
        let mut store = self.store.lock();
        let mut offsets = self.gen_offsets.lock();
        let cur_offset = offsets.get(&map_key).copied().unwrap_or(0);
        let matches = store.head(key, owner_domain).is_some_and(|h| {
            h.generation.saturating_add(cur_offset) == saved.snapshot.generation
                && h.digest == saved.snapshot.digest
                && h.entries == saved.snapshot.entries
                && h.chunks == saved.snapshot.chunks
        });
        if matches {
            return;
        }
        if let Ok(mut tx) = store.fork(
            key.clone(),
            owner_domain.clone(),
            owner_domain.clone(),
            CowPromotionPolicy::CasLww,
            false,
            &[],
            0,
        ) {
            let verify = VerifyOutcome::Ok {
                snapshot_digest: saved.snapshot.digest.clone(),
                added_entries: saved.snapshot.entries.clone(),
            };
            if store.complete(&mut tx, LegExit::Exited(0), verify, saved.snapshot.chunks.clone()).is_ok()
                && let Some(new_head) = store.head(key, owner_domain)
            {
                let offset = saved.snapshot.generation.saturating_sub(new_head.generation);
                if offset > 0 {
                    offsets.insert(map_key, offset);
                } else {
                    offsets.remove(&map_key);
                }
            }
        }
    }

    /// Directory for one `(CowCacheKey, owner_domain)` transactional volume (128-bit hex segments).
    pub fn volume_dir(&self, key: &CowCacheKey, owner_domain: &TrustDomain) -> PathBuf {
        let dom_hash = dir_id_128(&crate::util::sha256_hex(owner_domain.label().as_bytes()));
        self.root.join(dir_id_128(&key.digest().hex())).join(dom_hash)
    }

    /// Canonical committed head directory (`live/`) for `(key, owner_domain)`.
    pub fn live_dir(&self, key: &CowCacheKey, owner_domain: &TrustDomain) -> PathBuf {
        self.volume_dir(key, owner_domain).join("live")
    }

    /// Current committed snapshot metadata, if any (with persisted restart generation offset applied).
    pub fn head(&self, key: &CowCacheKey, owner_domain: &TrustDomain) -> Option<CowSnapshot> {
        let mut snap = self.store.lock().head(key, owner_domain).cloned()?;
        let offset = self.gen_offsets.lock().get(&(key.digest(), owner_domain.clone())).copied().unwrap_or(0);
        snap.generation = snap.generation.saturating_add(offset);
        Some(snap)
    }

    /// Whether `chunk_digest` is currently pinned by any active CoW leg at `now_ms`.
    pub fn is_chunk_pinned(&self, chunk_digest: &str, now_ms: i64) -> bool {
        let store = self.store.lock();
        let ttl = store.prefetch_policy().lease_ttl_ms;
        store.leases().is_pinned(chunk_digest, now_ms, ttl)
    }

    /// Fork a private CoW working tree from `owner_domain`'s committed head (`live/`), enforcing
    /// [`TrustDomain`] isolation (`pr:<num>` reads `trusted:<branch>` as a throwaway clone with
    /// writeback disabled) and pinning active-leg chunks until leg exit.
    #[allow(clippy::too_many_arguments)]
    pub fn fork(
        &self,
        key: CowCacheKey,
        owner_domain: TrustDomain,
        actor_domain: TrustDomain,
        policy: CowPromotionPolicy,
        readonly: bool,
        chunks: &[ChunkInfo],
        now_ms: i64,
    ) -> anyhow::Result<DiskCowTx> {
        let vol_dir = self.volume_dir(&key, &owner_domain);
        let tx_root = vol_dir.join("tx");
        std::fs::create_dir_all(&tx_root)?;
        let _lock = lock_file(&vol_dir.join(".lock"))?;
        self.sync_volume_from_disk(&vol_dir, &key, &owner_domain);

        let mut tx = {
            let mut store = self.store.lock();
            store.fork(key, owner_domain, actor_domain, policy, readonly, chunks, now_ms).map_err(|e| anyhow::anyhow!("{e}"))?
        };
        let pin_id = format!("cow-{}", tx.id);
        let pinned: Vec<String> = tx.leased_chunks.iter().cloned().collect();
        super::cache::pin_leg_chunks(&pin_id, &pinned);

        let tx_name = format!("{}-{}", tx.id, crate::util::new_id());
        let work_dir = tx_root.join(&tx_name);
        let lock_path = tx_root.join(format!("{tx_name}.lock"));
        let tx_lock = match lock_file(&lock_path) {
            Ok(f) => f,
            Err(e) => {
                super::cache::release_leg_chunks(&pin_id);
                let _ = self.store.lock().abort(&mut tx, DiscardReason::VerificationFailed(format!("tx lock failed: {e}")));
                return Err(e.into());
            }
        };
        self.active_tx_dirs.lock().insert(work_dir.clone());

        let live = vol_dir.join("live");
        let used_cow = if live.is_dir() {
            match clone_tree_or_copy(&live, &work_dir) {
                Ok((_, cow)) => cow,
                Err(e) => {
                    self.active_tx_dirs.lock().remove(&work_dir);
                    drop(tx_lock);
                    let _ = std::fs::remove_file(&lock_path);
                    super::cache::release_leg_chunks(&pin_id);
                    let _ = self.store.lock().abort(&mut tx, DiscardReason::VerificationFailed(format!("fork failed: {e}")));
                    return Err(e);
                }
            }
        } else {
            if let Err(e) = std::fs::create_dir_all(&work_dir) {
                self.active_tx_dirs.lock().remove(&work_dir);
                drop(tx_lock);
                let _ = std::fs::remove_file(&lock_path);
                super::cache::release_leg_chunks(&pin_id);
                let _ = self.store.lock().abort(&mut tx, DiscardReason::VerificationFailed(format!("mkdir failed: {e}")));
                return Err(e.into());
            }
            false
        };
        Ok(DiskCowTx {
            tx,
            work_dir,
            used_cow,
            volume_dir: vol_dir,
            pin_id,
            lock_path,
            _tx_lock: Some(tx_lock),
            store: Arc::clone(&self.store),
            active_tx_dirs: Arc::clone(&self.active_tx_dirs),
            settled: false,
        })
    }

    /// Completes a CoW transaction (`Verify -> AtomicPromote(CasLww | AppendUnion)` on exit-0
    /// trusted/owned legs vs `Discard` on crash, non-zero exit, untrusted throwaway clone, or
    /// verification failure), keeping disk & in-memory state strictly consistent with rollback on
    /// rename or `state.json` persistence errors and releasing active-leg chunk leases unconditionally.
    pub fn finish(&self, mut disk_tx: DiskCowTx, exit: LegExit, new_chunks: BTreeSet<String>) -> anyhow::Result<CowFinish> {
        let live = disk_tx.volume_dir.join("live");
        let _lock = lock_file(&disk_tx.volume_dir.join(".lock"))?;
        self.sync_volume_from_disk(&disk_tx.volume_dir, &disk_tx.tx.key, &disk_tx.tx.owner_domain);

        let (verification, verified_entries, verified_digest) = match &exit {
            LegExit::Exited(0) if disk_tx.tx.may_promote() => match hash_tree_entries(&disk_tx.work_dir) {
                Ok(entries) => {
                    let digest = cow::entries_digest(&entries);
                    (
                        VerifyOutcome::Ok { snapshot_digest: digest.clone(), added_entries: entries.clone() },
                        entries,
                        digest,
                    )
                }
                Err(e) => (VerifyOutcome::Failed(format!("verify tree failed: {e}")), BTreeMap::new(), String::new()),
            },
            _ => (
                VerifyOutcome::Ok { snapshot_digest: String::new(), added_entries: BTreeMap::new() },
                BTreeMap::new(),
                String::new(),
            ),
        };

        // Step 1: Verify transaction FIRST without mutating committed `CowStore::heads`.
        let ready = {
            let mut store = self.store.lock();
            match store.verify(&mut disk_tx.tx, exit, verification) {
                Ok(r) => r,
                Err(e) => {
                    let _ = store.abort(&mut disk_tx.tx, DiscardReason::VerificationFailed(e.to_string()));
                    false
                }
            }
        };

        let gen_offset = self
            .gen_offsets
            .lock()
            .get(&(disk_tx.tx.key.digest(), disk_tx.tx.owner_domain.clone()))
            .copied()
            .unwrap_or(0);

        if !ready {
            if disk_tx.work_dir.exists() {
                super::workspaces::remove(&disk_tx.work_dir);
            }
            let state = disk_tx.tx.state().clone();
            disk_tx.settled = true;
            super::cache::release_leg_chunks(&disk_tx.pin_id);
            return Ok(CowFinish { state, live_dir: live });
        }

        // Step 2: Pre-check AppendUnion digest conflicts AND compute the exact next persisted
        // snapshot BEFORE touching disk so conflicting runs never mutate `live/` and `state.json`
        // can be durably persisted BEFORE deleting `old_aside` (P2 #6).
        let prev_head = self.store.lock().head(&disk_tx.tx.key, &disk_tx.tx.owner_domain).cloned();
        let prev_visible_gen = prev_head.as_ref().map_or(0, |h| h.generation.saturating_add(gen_offset));
        let next_internal_gen = prev_head.as_ref().map_or(1, |h| h.generation.saturating_add(1));
        let next_visible_gen = next_internal_gen.saturating_add(gen_offset);

        let next_snapshot = match disk_tx.tx.policy {
            CowPromotionPolicy::CasLww => CowSnapshot {
                generation: next_visible_gen,
                digest: verified_digest,
                entries: verified_entries,
                chunks: new_chunks.clone(),
            },
            CowPromotionPolicy::AppendUnion => {
                let mut merged = prev_head.as_ref().map(|h| h.entries.clone()).unwrap_or_default();
                for (path, incoming) in &verified_entries {
                    if let Some(existing) = merged.get(path)
                        && existing != incoming
                    {
                        let _ = self.store.lock().abort(
                            &mut disk_tx.tx,
                            DiscardReason::AppendConflict {
                                path: path.clone(),
                                existing: existing.clone(),
                                incoming: incoming.clone(),
                            },
                        );
                        if disk_tx.work_dir.exists() {
                            super::workspaces::remove(&disk_tx.work_dir);
                        }
                        let state = disk_tx.tx.state().clone();
                        disk_tx.settled = true;
                        super::cache::release_leg_chunks(&disk_tx.pin_id);
                        return Ok(CowFinish { state, live_dir: live });
                    }
                    merged.insert(path.clone(), incoming.clone());
                }
                let mut chunks = prev_head.as_ref().map(|h| h.chunks.clone()).unwrap_or_default();
                chunks.extend(new_chunks.iter().cloned());
                let digest = if merged.is_empty() { verified_digest } else { cow::entries_digest(&merged) };
                CowSnapshot { generation: next_visible_gen, digest, entries: merged, chunks }
            }
        };

        // Step 3: Apply crash-safe on-disk promotion WITHOUT deleting `old_aside` or `work_dir` yet:
        // - `CasLww`: move previous `live/` aside into `.trash/old-{prev_gen:016}-{id}`, atomically
        //   rename `work_dir -> live`, roll back `old -> live` if rename fails.
        // - `AppendUnion`: stage newly added files into `.kiln-union-*` + rename while recording
        //   `UnionRollback` so mid-tree errors or `state.json` errors roll back cleanly.
        let (old_aside, union_rollback): (Option<PathBuf>, Option<UnionRollback>) = match disk_tx.tx.policy {
            CowPromotionPolicy::CasLww => {
                let moved_old = if live.exists() {
                    let trash_dir = disk_tx.volume_dir.join(".trash");
                    std::fs::create_dir_all(&trash_dir)?;
                    let old = trash_dir.join(format!("old-{prev_visible_gen:016}-{}", crate::util::new_id()));
                    std::fs::rename(&live, &old)?;
                    Some(old)
                } else {
                    None
                };
                if let Err(e) = std::fs::rename(&disk_tx.work_dir, &live) {
                    if let Some(old) = &moved_old {
                        let _ = std::fs::rename(old, &live);
                    }
                    let _ = self.store.lock().abort(&mut disk_tx.tx, DiscardReason::VerificationFailed(format!("atomic swap failed: {e}")));
                    if disk_tx.work_dir.exists() {
                        super::workspaces::remove(&disk_tx.work_dir);
                    }
                    disk_tx.settled = true;
                    super::cache::release_leg_chunks(&disk_tx.pin_id);
                    return Err(e.into());
                }
                (moved_old, None)
            }
            CowPromotionPolicy::AppendUnion => {
                let created_live = !live.exists();
                if created_live {
                    std::fs::create_dir_all(&live)?;
                }
                match merge_append_union(&disk_tx.work_dir, &live) {
                    Ok(mut log) => {
                        if created_live {
                            log.created_dirs.insert(0, live.clone());
                        }
                        (None, Some(log))
                    }
                    Err(e) => {
                        if created_live {
                            let _ = std::fs::remove_dir(&live);
                        }
                        let _ = self.store.lock().abort(&mut disk_tx.tx, DiscardReason::VerificationFailed(format!("append union merge failed: {e}")));
                        if disk_tx.work_dir.exists() {
                            super::workspaces::remove(&disk_tx.work_dir);
                        }
                        disk_tx.settled = true;
                        super::cache::release_leg_chunks(&disk_tx.pin_id);
                        return Err(e.into());
                    }
                }
            }
        };

        // Step 4: Persist `state.json` (write + `sync_all` + rename) BEFORE deleting `old_aside`
        // and BEFORE advancing `CowStore::heads`, rolling back disk state if persistence fails (P2 #6).
        let persisted = PersistedVolumeState {
            key: disk_tx.tx.key.clone(),
            owner_domain: disk_tx.tx.owner_domain.clone(),
            snapshot: next_snapshot,
        };
        let state_path = disk_tx.volume_dir.join("state.json");
        if let Err(e) = write_state_atomic(&state_path, &persisted) {
            match disk_tx.tx.policy {
                CowPromotionPolicy::CasLww => {
                    if let Some(old) = &old_aside {
                        if std::fs::rename(&live, &disk_tx.work_dir).is_err() && live.exists() {
                            super::workspaces::remove(&live);
                        }
                        let _ = std::fs::rename(old, &live);
                    } else if live.exists() {
                        super::workspaces::remove(&live);
                    }
                }
                CowPromotionPolicy::AppendUnion => {
                    if let Some(log) = &union_rollback {
                        log.rollback();
                    }
                }
            }
            let _ = self.store.lock().abort(&mut disk_tx.tx, DiscardReason::VerificationFailed(format!("persist state.json failed: {e}")));
            if disk_tx.work_dir.exists() {
                super::workspaces::remove(&disk_tx.work_dir);
            }
            disk_tx.settled = true;
            super::cache::release_leg_chunks(&disk_tx.pin_id);
            return Err(e.into());
        }

        // Step 5: `state.json` is durably on disk — advance `CowStore` head, then delete `old_aside`
        // (or `work_dir` for `AppendUnion`).
        let promoted_ok = {
            let mut store = self.store.lock();
            match store.promote(&mut disk_tx.tx, new_chunks) {
                Ok(_) => true,
                Err(e) => {
                    let _ = store.abort(&mut disk_tx.tx, DiscardReason::VerificationFailed(e.to_string()));
                    false
                }
            }
        };
        if promoted_ok {
            if let Some(old) = old_aside {
                super::workspaces::remove(&old);
            }
            if disk_tx.work_dir.exists() {
                super::workspaces::remove(&disk_tx.work_dir);
            }
        } else {
            if let Some(old) = &old_aside {
                if std::fs::rename(&live, &disk_tx.work_dir).is_err() && live.exists() {
                    super::workspaces::remove(&live);
                }
                let _ = std::fs::rename(old, &live);
            } else if let Some(log) = &union_rollback {
                log.rollback();
            }
            if let Some(prev) = prev_head {
                let mut restored = prev;
                restored.generation = restored.generation.saturating_add(gen_offset);
                let _ = write_state_atomic(
                    &state_path,
                    &PersistedVolumeState {
                        key: disk_tx.tx.key.clone(),
                        owner_domain: disk_tx.tx.owner_domain.clone(),
                        snapshot: restored,
                    },
                );
            }
            if disk_tx.work_dir.exists() {
                super::workspaces::remove(&disk_tx.work_dir);
            }
        }

        let state = adjust_state_gen(disk_tx.tx.state().clone(), gen_offset);
        disk_tx.settled = true;
        super::cache::release_leg_chunks(&disk_tx.pin_id);
        Ok(CowFinish { state, live_dir: live })
    }

    /// Sweeps orphaned uncommitted `tx/` directories left behind by a SIGKILL/power-loss crash
    /// while NEVER touching active legs' `tx/` directories (guarded by both `active_tx_dirs` and
    /// cross-process OS flock on `<tx_name>.lock`) or committed `live/` heads (AD-2 Blocker #9).
    /// Also recovers `live/` from `.trash/old-*` monotonically and sweeps lingering `.kiln-union-*`
    /// temp files inside `live/` (P2 #6).
    pub fn recover_orphans(&self) -> usize {
        let mut swept = 0usize;
        for key_dir in std::fs::read_dir(&self.root).into_iter().flatten().flatten() {
            for dom_dir in std::fs::read_dir(key_dir.path()).into_iter().flatten().flatten() {
                let vol_dir = dom_dir.path();
                let Ok(_vol_lock) = lock_file(&vol_dir.join(".lock")) else { continue };
                // Recover `live/` monotonically if power failed mid-swap before renaming new live.
                recover_live_from_trash(&vol_dir);
                let trash_dir = vol_dir.join(".trash");
                for stale in std::fs::read_dir(&trash_dir).into_iter().flatten().flatten() {
                    super::workspaces::remove(&stale.path());
                }
                // Sweep any `.kiln-union-*` temp files left in `live/` by a crash mid-`AppendUnion`.
                swept = swept.saturating_add(sweep_union_temps(&vol_dir.join("live")));

                let tx_root = vol_dir.join("tx");
                for entry in std::fs::read_dir(&tx_root).into_iter().flatten().flatten() {
                    let path = entry.path();
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name.ends_with(".lock") {
                        continue;
                    }
                    if self.active_tx_dirs.lock().contains(&path) {
                        continue;
                    }
                    let lock_path = tx_root.join(format!("{name}.lock"));
                    if let Ok(f) = std::fs::OpenOptions::new().read(true).write(true).open(&lock_path) {
                        match f.try_lock() {
                            Ok(()) => {
                                let _ = f.unlock();
                            }
                            Err(std::fs::TryLockError::WouldBlock) => continue,
                            Err(_) => continue,
                        }
                    }
                    super::workspaces::remove(&path);
                    let _ = std::fs::remove_file(&lock_path);
                    swept = swept.saturating_add(1);
                }
            }
        }
        swept
    }
}

/// Atomically merges newly added files from `src` into `dst` without overwriting already committed
/// files: each new file is staged to a sibling `.kiln-union-*` temp path (via CoW reflink or copy)
/// and atomically renamed into place, checking `symlink_metadata().is_err()` so broken symlinks are
/// never clobbered. On any mid-tree error, rolls back all files, symlinks, and newly created dirs
/// written during this merge before returning `Err` (AD-2 Blocker #9; P2 #6).
fn merge_append_union(src: &Path, dst: &Path) -> std::io::Result<UnionRollback> {
    let mut log = UnionRollback::default();
    if let Err(err) = merge_append_union_inner(src, dst, &mut log) {
        log.rollback();
        return Err(err);
    }
    Ok(log)
}

fn merge_append_union_inner(src: &Path, dst: &Path, log: &mut UnionRollback) -> std::io::Result<()> {
    for e in std::fs::read_dir(src)? {
        let e = e?;
        let from = e.path();
        let to = dst.join(e.file_name());
        let ft = e.file_type()?;
        if ft.is_dir() {
            if to.symlink_metadata().is_err() {
                std::fs::create_dir(&to)?;
                log.created_dirs.push(to.clone());
            } else if !to.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!("cannot merge directory over non-directory `{}`", to.display()),
                ));
            }
            merge_append_union_inner(&from, &to, log)?;
        } else if ft.is_file() && to.symlink_metadata().is_err() {
            let tmp = dst.join(format!(".kiln-union-{}", crate::util::new_id()));
            if let Err(err) = clone_file_cow(&from, &tmp).or_else(|_| std::fs::copy(&from, &tmp).map(|_| ())) {
                let _ = std::fs::remove_file(&tmp);
                return Err(err);
            }
            if to.symlink_metadata().is_ok() {
                let _ = std::fs::remove_file(&tmp);
                continue;
            }
            if let Err(err) = std::fs::rename(&tmp, &to) {
                let _ = std::fs::remove_file(&tmp);
                return Err(err);
            }
            log.created_files.push(to);
        } else if ft.is_symlink() && to.symlink_metadata().is_err() {
            let target = std::fs::read_link(&from)?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(target, &to)?;
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt as _;
                const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
                let meta = std::fs::symlink_metadata(&from)?;
                if (meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY) != 0 {
                    std::os::windows::fs::symlink_dir(target, &to)?;
                } else {
                    std::os::windows::fs::symlink_file(target, &to)?;
                }
            }
            log.created_files.push(to);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(dir: &Path, script: &str) -> anyhow::Result<String> {
        let out = Command::new("sh").arg("-c").arg(script).current_dir(dir).env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").output()?;
        anyhow::ensure!(out.status.success(), "{script}: {}", String::from_utf8_lossy(&out.stderr));
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    /// A repository of two commits, the second changing `b.txt` alone: their SHAs.
    fn source(dir: &Path) -> anyhow::Result<(String, String)> {
        sh(dir, "git init -q -b main && git config user.name Ada && git config user.email ada@example.com && git config commit.gpgsign false && mkdir -p src && echo a > a.txt && echo b1 > b.txt && echo 'fn main() {}' > src/main.rs && git add . && git commit -qm one")?;
        let one = sh(dir, "git rev-parse HEAD")?;
        sh(dir, "echo b2 > b.txt && git commit -qam two")?;
        Ok((one, sh(dir, "git rev-parse HEAD")?))
    }

    fn ask(sha: &str, trusted: bool) -> Ask {
        let lane = LaneOf { repo: "acme/app".into(), job: ".kiln/ci.yaml#build".into(), ..LaneOf::default() };
        Ask { repo: "acme/app".into(), lane, leg: format!("leg-{}", crate::util::new_id()), sha: sha.to_owned(), trusted, kept: vec!["target".into()], budget: None, name: "app".into() }
    }

    const ROOMY: Budget = Budget { runner: 1 << 40, floor: 0, slots: 4 };

    fn warm(l: anyhow::Result<Leased>) -> anyhow::Result<Lease> {
        match l? {
            Leased::Warm(l) => Ok(l),
            Leased::Cold(why) => anyhow::bail!("cold: {why}"),
        }
    }

    fn mtime(p: &Path) -> anyhow::Result<std::time::SystemTime> {
        Ok(std::fs::metadata(p)?.modified()?)
    }

    const LONG_AGO: Duration = Duration::from_secs(1_000_000_000);

    /// W24-R11, the runner's half of W24-AC02: a leg's slot comes back to the job's next leg with
    /// its build output; checked out in place for the new commit, the unchanged files keep their
    /// mtimes, the changed one is new, and what wasn't kept is gone.
    #[test]
    fn w24_r11_a_slot_keeps_its_build_output_and_unchanged_files_mtimes() -> anyhow::Result<()> {
        let d = tempfile::tempdir()?;
        let src = d.path().join("src");
        std::fs::create_dir_all(&src)?;
        let (one, two) = source(&src)?;
        let work = d.path().join("work");
        let first = warm(lease_with(&work, &ask(&one, true), Clones::No, &ROOMY))?;
        assert!(first.said.contains("new slot 0") && first.dir.ends_with("0"), "{}", first.said);
        let ws = first.dir.join("app");
        let did = check_out(&ws, &one, &["target".into()], Some(&src))?;
        assert_eq!(did, InPlace { from: None, changed: 3 });
        std::fs::create_dir_all(ws.join("target"))?;
        std::fs::write(ws.join("target/out"), "built at one")?;
        std::fs::write(ws.join("stray"), "not kept")?;
        std::fs::create_dir_all(first.dir.join("_temp"))?;
        let old = std::time::UNIX_EPOCH + LONG_AGO;
        for f in ["a.txt", "b.txt", "src/main.rs"] {
            File::options().write(true).open(ws.join(f))?.set_modified(old)?;
        }
        let measured = release(&work, first);
        assert!(settle(&work, measured, &ROOMY).is_empty());
        let lane = lane_dir(&work, "acme/app", &slots::lane(&ask(&one, true).lane).hex());
        let rec = read_slots(&lane);
        assert!(matches!(rec.as_slice(), [s] if s.state == State::Free && s.base.as_deref() == Some(one.as_str()) && s.bytes > 0), "{rec:?}");
        // The next leg, for the next commit, takes it back.
        let second = warm(lease_with(&work, &ask(&two, true), Clones::No, &ROOMY))?;
        assert!(second.said.contains("slot 0") && second.said.contains(one.get(..12).unwrap_or_default()), "{}", second.said);
        assert!(!second.dir.join("_temp").exists(), "what the last leg left beside its workspace goes");
        let ws = second.dir.join("app");
        assert_eq!(check_out(&ws, &two, &["target".into()], Some(&src))?, InPlace { from: Some(one.clone()), changed: 1 });
        assert_eq!(std::fs::read_to_string(ws.join("target/out"))?, "built at one");
        assert_eq!(std::fs::read_to_string(ws.join("b.txt"))?, "b2\n");
        assert!(!ws.join("stray").exists());
        assert_eq!(mtime(&ws.join("a.txt"))?, old, "an unchanged file isn't written again");
        assert_eq!(mtime(&ws.join("src/main.rs"))?, old);
        assert!(mtime(&ws.join("b.txt"))? > old, "the changed one is");
        let measured = release(&work, second);
        settle(&work, measured, &ROOMY);
        assert!(matches!(read_slots(&lane).as_slice(), [s] if s.base.as_deref() == Some(two.as_str())));
        Ok(())
    }

    /// W24-R11: an untrusted leg reads the lane's warm state from a throwaway clone, and nothing it
    /// writes comes back; where the volume can't clone, it runs cold.
    #[test]
    fn w24_r11_an_untrusted_leg_never_writes_back() -> anyhow::Result<()> {
        let d = tempfile::tempdir()?;
        let src = d.path().join("src");
        std::fs::create_dir_all(&src)?;
        let (one, two) = source(&src)?;
        let work = d.path().join("work");
        let l = warm(lease_with(&work, &ask(&one, true), Clones::No, &ROOMY))?;
        let slot = l.dir.clone();
        check_out(&slot.join("app"), &one, &["target".into()], Some(&src))?;
        std::fs::create_dir_all(slot.join("app/target"))?;
        std::fs::write(slot.join("app/target/out"), "trusted")?;
        release(&work, l);
        match lease_with(&work, &ask(&two, false), Clones::No, &ROOMY)? {
            Leased::Cold(why) => assert!(why.contains("can't clone"), "{why}"),
            Leased::Warm(l) => anyhow::bail!("an untrusted leg got {}", l.dir.display()),
        }
        if clones(d.path()) == Clones::Cow {
            let t = warm(lease_with(&work, &ask(&two, false), Clones::Cow, &ROOMY))?;
            assert!(t.dir != slot && t.said.contains("untrusted"), "{}", t.said);
            let ws = t.dir.join("app");
            assert_eq!(std::fs::read_to_string(ws.join("target/out"))?, "trusted", "reads go down");
            check_out(&ws, &two, &["target".into()], Some(&src))?;
            std::fs::write(ws.join("target/out"), "poisoned")?;
            std::fs::write(ws.join("target/planted"), "x")?;
            let gone = t.dir.clone();
            assert_eq!(release(&work, t), None);
            empty_trash(&work);
            assert!(!gone.exists(), "the throwaway clone is removed");
        }
        let back = warm(lease_with(&work, &ask(&two, true), Clones::No, &ROOMY))?;
        assert_eq!(back.dir, slot);
        assert_eq!(std::fs::read_to_string(slot.join("app/target/out"))?, "trusted");
        assert!(!slot.join("app/target/planted").exists());
        release(&work, back);
        Ok(())
    }

    /// W24-R11: a second leg of the lane, while the first runs, gets a copy-on-write clone of the
    /// workspace as the first found it, never a copy of one being written; without clones, a new
    /// slot of its own.
    #[test]
    fn w24_r11_a_second_leg_gets_a_clone_of_a_workspace_no_one_writes() -> anyhow::Result<()> {
        let d = tempfile::tempdir()?;
        let src = d.path().join("src");
        std::fs::create_dir_all(&src)?;
        let (one, two) = source(&src)?;
        let work = d.path().join("work");
        let mode = clones(d.path());
        let l = warm(lease_with(&work, &ask(&one, true), mode, &ROOMY))?;
        check_out(&l.dir.join("app"), &one, &["target".into()], Some(&src))?;
        std::fs::create_dir_all(l.dir.join("app/target"))?;
        std::fs::write(l.dir.join("app/target/out"), "one")?;
        let old = std::time::UNIX_EPOCH + LONG_AGO;
        File::options().write(true).open(l.dir.join("app/a.txt"))?.set_modified(old)?;
        release(&work, l);
        let first = warm(lease_with(&work, &ask(&two, true), mode, &ROOMY))?;
        std::fs::write(first.dir.join("app/target/new"), "being written")?;
        let second = warm(lease_with(&work, &ask(&two, true), mode, &ROOMY))?;
        assert_ne!(first.dir, second.dir);
        let ws = second.dir.join("app");
        if mode == Clones::Cow {
            assert!(first.said.contains("copy-on-write clone of it (slot 1"), "{}", first.said);
            assert!(second.said.contains("slot 1") && second.dir.ends_with("1"), "{}", second.said);
            assert_eq!(std::fs::read_to_string(ws.join("target/out"))?, "one");
            assert!(!ws.join("target/new").exists(), "the clone is of the workspace before its leg wrote");
            assert_eq!(mtime(&ws.join("a.txt"))?, old, "a clone keeps mtimes");
            assert_eq!(check_out(&ws, &two, &["target".into()], Some(&src))?.changed, 1);
            assert_eq!(mtime(&ws.join("a.txt"))?, old, "and its checkout doesn't write unchanged files again");
        } else {
            assert!(second.said.contains("new slot 1") && !ws.join("target").exists(), "{}", second.said);
        }
        release(&work, first);
        release(&work, second);
        Ok(())
    }

    /// W24-R11: a slot whose leg died (its runner stopped: the lease dropped, never released) is
    /// reset to its repository for the lane's next leg, its kept folders gone with the rest.
    #[test]
    fn w24_r11_a_slot_whose_leg_died_is_reset() -> anyhow::Result<()> {
        let d = tempfile::tempdir()?;
        let src = d.path().join("src");
        std::fs::create_dir_all(&src)?;
        let (one, two) = source(&src)?;
        let work = d.path().join("work");
        let l = warm(lease_with(&work, &ask(&one, true), Clones::No, &ROOMY))?;
        check_out(&l.dir.join("app"), &one, &["target".into()], Some(&src))?;
        release(&work, l);
        let dying = warm(lease_with(&work, &ask(&two, true), Clones::No, &ROOMY))?;
        let slot = dying.dir.clone();
        std::fs::create_dir_all(slot.join("app/target"))?;
        std::fs::write(slot.join("app/target/half"), "half written")?;
        std::fs::write(slot.join("app/.git/index.lock"), "")?;
        drop(dying);
        let next = warm(lease_with(&work, &ask(&two, true), Clones::No, &ROOMY))?;
        assert_eq!(next.dir, slot);
        assert!(next.said.contains("with no checkout"), "{}", next.said);
        assert!(!slot.join("app/target").exists() && !slot.join("app/a.txt").exists() && slot.join("app/.git").is_dir(), "only its repository is left");
        let did = check_out(&slot.join("app"), &two, &["target".into()], Some(&src))?;
        assert_eq!(did.from.as_deref(), Some(one.as_str()));
        assert_eq!(std::fs::read_to_string(slot.join("app/b.txt"))?, "b2\n");
        release(&work, next);
        // One that died before its first checkout holds nothing worth keeping: it goes.
        let lane = lane_dir(&work, "acme/other", &slots::lane(&LaneOf { repo: "acme/other".into(), ..LaneOf::default() }).hex());
        let fresh = Ask { repo: "acme/other".into(), lane: LaneOf { repo: "acme/other".into(), ..LaneOf::default() }, ..ask(&one, true) };
        drop(warm(lease_with(&work, &fresh, Clones::No, &ROOMY))?);
        let again = warm(lease_with(&work, &fresh, Clones::No, &ROOMY))?;
        assert!(again.said.contains("new slot 0") && read_slots(&lane).len() == 1, "{}", again.said);
        release(&work, again);
        Ok(())
    }

    /// W24-R15: past the runner's budget, the least recently used slot goes, never a leased one
    /// however old; below the floor nothing new is kept.
    #[test]
    fn w24_r15_over_budget_the_least_recently_used_slot_goes() -> anyhow::Result<()> {
        let d = tempfile::tempdir()?;
        let src = d.path().join("src");
        std::fs::create_dir_all(&src)?;
        let (one, _) = source(&src)?;
        let work = d.path().join("work");
        let job = |j: &str| Ask { lane: LaneOf { repo: "acme/app".into(), job: format!(".kiln/ci.yaml#{j}"), ..LaneOf::default() }, ..ask(&one, true) };
        let (mut leased, mut dirs) = (Vec::new(), Vec::new());
        // Three lanes' slots of 4 MiB and a little: let go long ago, lately, and still leased.
        for (j, used) in [("old", 100), ("new", 200), ("held", 0)] {
            let l = warm(lease_with(&work, &job(j), Clones::No, &ROOMY))?;
            check_out(&l.dir.join("app"), &one, &[], Some(&src))?;
            std::fs::write(l.dir.join("app/big"), vec![7u8; 4 << 20])?;
            dirs.push(l.dir.clone());
            let (lane, n) = (l.lane.clone(), l.n.unwrap_or_default());
            if j == "held" {
                leased.push(l);
            } else {
                release(&work, l);
            }
            let s = read_slots(&lane).into_iter().find(|s| s.n == n).unwrap_or_default();
            write_slot(&lane, &Slot { bytes: usage(&slot_dir(&lane, n)), used, ..s })?;
        }
        // A budget for two of them: the one let go first goes, and the leased one stays.
        let went = sweep(&work, &Budget { runner: 10 << 20, ..ROOMY });
        assert_eq!(went.len(), 1, "{went:?}");
        empty_trash(&work);
        let exist: Vec<bool> = dirs.iter().map(|p| p.exists()).collect();
        assert_eq!(exist, [false, true, true]);
        assert!(std::fs::read_dir(root(&work).join(".trash"))?.next().is_none(), "the trash is emptied");
        // Below the floor, a leg finding its lane's one slot leased runs cold.
        match lease_with(&work, &job("held"), Clones::Cow, &Budget { floor: u64::MAX, ..ROOMY })? {
            Leased::Cold(why) => assert!(why.contains("below the floor"), "{why}"),
            Leased::Warm(l) => anyhow::bail!("a slot past the floor: {}", l.dir.display()),
        }
        drop(leased);
        Ok(())
    }

    /// W24-R18: what the runner tells the server it holds warm: each lane a lease made, with its
    /// slots and the history its trusted legs left there, warm and cold. A run of a lane no lease
    /// made leaves nothing, and every change moves [`changes`].
    #[test]
    fn w24_r18_what_the_runner_says_it_holds_warm() -> anyhow::Result<()> {
        let d = tempfile::tempdir()?;
        let src = d.path().join("src");
        std::fs::create_dir_all(&src)?;
        let (one, _) = source(&src)?;
        let work = d.path().join("work");
        assert!(state(&work).lanes.is_empty(), "nothing yet");
        let before = changes();
        let first = warm(lease_with(&work, &ask(&one, true), Clones::No, &ROOMY))?;
        assert!(!first.warm, "a new, empty slot: the leg starts cold");
        check_out(&first.dir.join("app"), &one, &[], Some(&src))?;
        let lane = first.lane.clone();
        release(&work, first);
        ran(&lane, false, 90_000);
        ran(&lane, true, 20_000);
        ran(&d.path().join("no-lane"), true, 1);
        assert!(changes() >= before + 4, "a lease, a release and two runs");
        let s = state(&work);
        let [l] = s.lanes.as_slice() else { anyhow::bail!("one lane: {s:?}") };
        assert_eq!((l.key.clone(), l.lane.clone()), (slots::lane(&ask(&one, true).lane).hex(), ask(&one, true).lane));
        assert!(matches!(l.slots.as_slice(), [x] if x.state == State::Free && x.base.as_deref() == Some(one.as_str())), "{:?}", l.slots);
        assert_eq!((l.runs.warm_ms.clone(), l.runs.cold_ms.clone()), (vec![20_000], vec![90_000]));
        // The lane's next leg starts from that checkout: warm.
        let next = warm(lease_with(&work, &ask(&one, true), Clones::No, &ROOMY))?;
        assert!(next.warm, "{}", next.said);
        release(&work, next);
        Ok(())
    }

    /// W24-R18, goal 9: what the runner holds warm wakes its waiter as it changes, never on a
    /// clock: this process's own change, and a record another runner process of the machine
    /// writes in a lane made since the watch began (as one leasing a slot does, by renaming its
    /// record into place). The records' watch is still over a quiet span of seconds, and a file
    /// that isn't a record (a lease's lock) doesn't wake it. The planted mistake it catches: the records' watch left off (`changed` on `OWN` alone, `changes` on `CHANGES` alone) fails at the record.
    #[test]
    fn w24_r18_g9_what_it_holds_warm_wakes_on_its_changes_and_others_records() -> anyhow::Result<()> {
        use std::time::Duration;
        crate::rt::block_on(async {
            let d = tempfile::tempdir()?;
            let work = d.path().canonicalize()?.join("work");
            std::fs::create_dir_all(&work)?;
            // This process's own change wakes the waiter (other tests' only add to it).
            moved();
            anyhow::ensure!(crate::rt::timeout(Duration::from_secs(20), changed()).await.is_ok(), "its own change woke nothing");
            let r = records(&work);
            let before = changes();
            let quiet = |what: &'static str| {
                let r = Arc::clone(&r);
                async move { anyhow::ensure!(crate::rt::timeout(Duration::from_secs(2), r.changed()).await.is_err(), "{what} woke the records' watch"); anyhow::Ok(()) }
            };
            quiet("a quiet span").await?;
            // A lane made by another process: its folders are watched as they come.
            let lane = root(&work).join("repo").join("lane");
            std::fs::create_dir_all(&lane)?;
            while crate::rt::timeout(Duration::from_millis(500), r.changed()).await.is_ok() {}
            std::fs::write(lane.join("0.lease"), b"")?;
            quiet("a lease's lock").await?;
            std::fs::write(lane.join("0.json.tmp1"), b"{}")?;
            std::fs::rename(lane.join("0.json.tmp1"), lane.join("0.json"))?;
            anyhow::ensure!(crate::rt::timeout(Duration::from_secs(20), r.changed()).await.is_ok(), "another process's record woke nothing");
            let (seen, own) = (r.wakes(), CHANGES.load(Ordering::Relaxed));
            anyhow::ensure!(seen > 0 && changes() >= own.wrapping_add(seen) && changes() > before, "another process's record left `changes` where it was");
            Ok(())
        })
    }

    /// W24-R18: a slot released is the lane's next leg's at once, though a copy of its lock's
    /// descriptor lives on, as one does in a child this process forks until its exec: in kiln's lib
    /// run on fedora (2026-10-28) the next lease found the slot leased and started cold.
    #[test]
    fn w24_r18_a_released_slot_is_free_though_its_lock_was_copied() -> anyhow::Result<()> {
        let d = tempfile::tempdir()?;
        let src = d.path().join("src");
        std::fs::create_dir_all(&src)?;
        let (one, _) = source(&src)?;
        let work = d.path().join("work");
        let first = warm(lease_with(&work, &ask(&one, true), Clones::No, &ROOMY))?;
        check_out(&first.dir.join("app"), &one, &[], Some(&src))?;
        let copy = first._lock.try_clone()?;
        release(&work, first);
        let next = warm(lease_with(&work, &ask(&one, true), Clones::No, &ROOMY))?;
        assert!(next.warm, "{}", next.said);
        drop(copy);
        release(&work, next);
        Ok(())
    }

    #[test]
    fn w24_r11_kept_folders_are_paths_in_the_workspace() {
        let given: Vec<String> = ["target", "target/", "node_modules", "/etc", "../up", "a/../b", "**/dist", ".git", "C:/x", "", "crates/x/target"].map(str::to_owned).into();
        let (ok, refused) = kept_paths(&given);
        assert_eq!(ok, ["target", "node_modules", "crates/x/target"]);
        assert_eq!(refused, ["/etc", "../up", "a/../b", "**/dist", ".git", "C:/x", ""]);
    }

    #[test]
    fn w24_r11_a_workspace_with_no_checkout_keeps_only_its_kept_folders() -> anyhow::Result<()> {
        let d = tempfile::tempdir()?;
        let ws = d.path();
        for f in ["target/a", "crates/x/target/b", "crates/x/src/c", "crates/y", "stray", ".git/HEAD"] {
            let p = ws.join(f);
            std::fs::create_dir_all(p.parent().unwrap_or(ws))?;
            std::fs::write(p, "x")?;
        }
        clear_but(ws, &["target".into(), "crates/x/target".into()], true)?;
        let left: Vec<bool> = ["target/a", "crates/x/target/b", ".git/HEAD", "crates/x/src/c", "crates/y", "stray"].iter().map(|f| ws.join(f).exists()).collect();
        assert_eq!(left, [true, true, true, false, false, false]);
        clear_but(ws, &["target".into()], false)?;
        assert!(!ws.join(".git").exists() && !ws.join("crates").exists() && ws.join("target/a").exists());
        Ok(())
    }

    #[test]
    fn w24_r11_a_legs_lane_is_its_workflow_job_matrix_and_executor() {
        let mut a = AssignmentV2 { repo: "acme/app".into(), ..AssignmentV2::default() };
        a.leg.job_id = "build".into();
        a.contexts.github = serde_json::json!({ "repository": "acme/app", "workflow_ref": "acme/app/.kiln/ci.yaml@refs/heads/feature" });
        a.contexts.matrix = serde_json::json!({ "os": "linux", "n": 2 });
        let l = lane_of(&a);
        assert_eq!((l.job.as_str(), l.toolchain.as_str()), (".kiln/ci.yaml#build", "host||"));
        assert_eq!(l.matrix, BTreeMap::from([("n".to_owned(), "2".to_owned()), ("os".to_owned(), "linux".to_owned())]));
        // Another branch's leg of the job shares the lane; another image doesn't.
        let mut main = a.clone();
        main.contexts.github = serde_json::json!({ "repository": "acme/app", "workflow_ref": "acme/app/.kiln/ci.yaml@refs/heads/main" });
        assert_eq!(slots::lane(&lane_of(&main)), slots::lane(&l));
        main.executor.kind = "docker".into();
        main.executor.image = Some("kiln/runner-ubuntu-24.04".into());
        assert_ne!(slots::lane(&lane_of(&main)), slots::lane(&l));
    }

    /// W24-AC11 (a bench): cloning the folder `KILN_W24_AC11` names copy-on-write, beside it, takes
    /// under 10 s; the clone is removed after. Skipped without it.
    #[test]
    #[ignore = "a bench: KILN_W24_AC11=<a large folder on a volume that clones>"]
    fn w24_ac11_a_large_workspace_clones_in_under_ten_seconds() -> anyhow::Result<()> {
        let Some(from) = std::env::var_os("KILN_W24_AC11").map(PathBuf::from) else { return Ok(()) };
        let to = from.with_file_name(format!(".kiln-ac11-{}", crate::util::new_id()));
        let took = clone_tree(&from, &to);
        let removing = Instant::now();
        super::super::workspaces::remove(&to);
        let took = took?;
        eprintln!("W24-AC11: {} ({}) cloned in {:.2}s; the clone removed in {:.2}s", from.display(), gib(usage(&from)), took.as_secs_f64(), removing.elapsed().as_secs_f64());
        anyhow::ensure!(took < Duration::from_secs(10), "{took:?}");
        Ok(())
    }

    /// W24-R31 on a runner: a small volume (100 GiB) filled past its floor reaps its warm
    /// workspaces until the target is free, keeping each lane's newest; each eviction says why; a
    /// scheduled reap then drops what `max_age` names.
    #[test]
    fn w24_r31_the_runner_reaps_to_its_target_and_on_schedule() -> anyhow::Result<()> {
        const GIB: u64 = 1 << 30;
        let work = tempfile::tempdir()?;
        let now = 1_800_000_000i64;
        let mut held = 0u64;
        for l in 0..3 {
            let lane = lane_dir(work.path(), "acme/app", &format!("lane{l}"));
            std::fs::create_dir_all(&lane)?;
            for n in 0..4u32 {
                std::fs::create_dir_all(slot_dir(&lane, n))?;
                write_slot(&lane, &Slot { n, used: now - 86_400 * i64::from(1 + n), bytes: 6 * GIB, ..Slot::default() })?;
                held += 6 * GIB;
            }
        }
        let others = 13 * GIB;
        let size = 100 * GIB;
        let system = reap::Policy { floor: Some(reap::Size::Bytes(20 * GIB)), target: Some(reap::Size::Bytes(30 * GIB)), ceiling: Some(reap::Size::Bytes(size)), keep_last: Some(1), keep_within: Some(0), ..reap::Policy::default() };
        let layers = vec![(reap::Scope::System, system)];
        let free = size - held - others;
        let (why, went) = reap(work.path(), &layers, Some(now), now, Some((size, free)));
        anyhow::ensure!(why == Some(reap::Trigger::Pressure), "{why:?}");
        let freed: u64 = went.iter().map(|e| e.bytes).sum();
        anyhow::ensure!(free + freed >= 30 * GIB, "free space back to the target: {} GiB", (free + freed) / GIB);
        anyhow::ensure!(went.iter().all(|e| e.reason == reap::Reason::Target && e.rule == "target" && e.scope == Some(reap::Scope::System)), "{went:?}");
        for l in 0..3 {
            let lane = lane_dir(work.path(), "acme/app", &format!("lane{l}"));
            anyhow::ensure!(read_slots(&lane).iter().any(|s| s.n == 0) && slot_dir(&lane, 0).exists(), "lane{l}'s newest remains");
        }
        // Kept for the server; other tests' reaps in this process may be kept beside them.
        let kept = take_reaped();
        anyhow::ensure!(went.iter().all(|e| kept.iter().any(|k| k.id == e.id)), "kept for the server");
        // A day later the schedule is due: a slot unused for 40 days goes, by max_age.
        let lane = lane_dir(work.path(), "acme/app", "lane2");
        let old = read_slots(&lane).into_iter().find(|s| s.n != 0).ok_or_else(|| anyhow::anyhow!("lane2 kept only its newest"))?;
        write_slot(&lane, &Slot { used: now - 40 * 86_400, ..old.clone() })?;
        let (why, went) = reap(work.path(), &layers, Some(now - 2 * 86_400), now, Some((size, 60 * GIB)));
        anyhow::ensure!(why == Some(reap::Trigger::Schedule), "{why:?}");
        anyhow::ensure!(went.len() == 1 && went.first().is_some_and(|e| e.reason == reap::Reason::MaxAge && e.id.ends_with(&format!("#{}", old.n))), "{went:?}");
        Ok(())
    }

    /// W24-AC15 on a runner: a week of legs on a 100 GiB volume, three lanes adding two 4 GiB slots
    /// a day, the system's and the runner's policies (the runner's floor the stricter). After every
    /// reap free space is at or above the floor while anything is left to evict; what max_age names
    /// goes; each lane's newest two stay unless the floor needed them, as their records say.
    #[test]
    fn w24_ac15_a_week_on_a_runner() -> anyhow::Result<()> {
        const GIB: u64 = 1 << 30;
        let work = tempfile::tempdir()?;
        let (size, others) = (100 * GIB, 40 * GIB);
        let system = reap::Policy { floor: Some(reap::Size::Bytes(20 * GIB)), target: Some(reap::Size::Bytes(25 * GIB)), keep_last: Some(2), keep_within: Some(0), max_age: Some(3 * 86_400), schedule: Some(reap::Schedule::Every(86_400)), ..reap::Policy::default() };
        let runner = reap::Policy { floor: Some(reap::Size::Bytes(22 * GIB)), ..reap::Policy::default() };
        let layers = vec![(reap::Scope::System, system), (reap::Scope::Runner, runner)];
        let start = 1_800_000_000i64;
        let mut last: Option<i64> = None;
        let mut next = [0u32; 3];
        for day in 0..7i64 {
            let now = start + day * 86_400;
            for (l, n) in next.iter_mut().enumerate() {
                let lane = lane_dir(work.path(), "acme/app", &format!("lane{l}"));
                std::fs::create_dir_all(&lane)?;
                for _ in 0..2 {
                    std::fs::create_dir_all(slot_dir(&lane, *n))?;
                    write_slot(&lane, &Slot { n: *n, used: now - i64::from(*n % 2) * 60, bytes: 4 * GIB, ..Slot::default() })?;
                    *n += 1;
                }
            }
            let held = |w: &Path| lanes(w).iter().flat_map(|l| read_slots(l)).map(|s| s.bytes).sum::<u64>();
            let free = size - others - held(work.path());
            let (why, went) = reap(work.path(), &layers, last, now, Some((size, free)));
            if why == Some(reap::Trigger::Schedule) {
                last = Some(now);
            }
            let after = size - others - held(work.path());
            let left = lanes(work.path()).iter().map(|l| read_slots(l).len()).sum::<usize>();
            anyhow::ensure!(after >= 22 * GIB || left == 0, "day {day}: {} GiB free after the reap ({why:?})", after / GIB);
            let floor_needed = went.iter().any(|e| e.reason == reap::Reason::Floor);
            for l in 0..3 {
                let lane = lane_dir(work.path(), "acme/app", &format!("lane{l}"));
                let mut slots = read_slots(&lane);
                slots.sort_by(|a, b| b.used.cmp(&a.used).then(a.n.cmp(&b.n)));
                anyhow::ensure!(floor_needed || slots.len() >= 2, "day {day}: lane{l} keeps its newest two: {slots:?}");
                for s in slots.iter().skip(2) {
                    anyhow::ensure!(now - s.used <= 3 * 86_400 || why.is_none(), "day {day}: lane{l}'s slot {} is past max_age", s.n);
                }
            }
            anyhow::ensure!(went.iter().all(|e| matches!(e.rule, "max_age" | "target" | "ceiling" | "floor")), "each eviction names its rule: {went:?}");
        }
        anyhow::ensure!(last.is_some(), "the schedule ran");
        Ok(())
    }

    fn test_cow_key(cache_id: &str) -> anyhow::Result<CowCacheKey> {
        CowCacheKey::new("acme/app", "build", "linux", "amd64", "rustc-1.85", cache_id).map_err(|e| anyhow::anyhow!("{e}"))
    }

    /// AD-2: Mid-run crash / non-zero CoW discard leaves committed `live/` completely untouched,
    /// cleans up working trees, and recovers orphan dirs after hard crash.
    #[test]
    fn ad2_cow_mid_run_crash_and_nonzero_discard_leaves_live_untouched() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mgr = CowVolumeManager::new(dir.path(), PrefetchPolicy::default());
        let key = test_cow_key("cargo-target")?;
        let main = TrustDomain::trusted("main").map_err(|e| anyhow::anyhow!(e))?;

        // Commit generation 1 cleanly.
        let tx1 = mgr.fork(key.clone(), main.clone(), main.clone(), CowPromotionPolicy::CasLww, false, &[], 1_000)?;
        std::fs::write(tx1.work_dir.join("app.rlib"), b"good-v1")?;
        let done1 = mgr.finish(tx1, LegExit::Exited(0), BTreeSet::new())?;
        assert!(matches!(done1.state, TxState::Promoted { generation: 1, .. }));
        assert_eq!(std::fs::read(done1.live_dir.join("app.rlib"))?, b"good-v1");

        // Leg 2 modifies working tree then exits non-zero -> discarded; `live/` untouched.
        let tx2 = mgr.fork(key.clone(), main.clone(), main.clone(), CowPromotionPolicy::CasLww, false, &[], 2_000)?;
        std::fs::write(tx2.work_dir.join("app.rlib"), b"corrupt-partial")?;
        std::fs::write(tx2.work_dir.join("half.o"), b"junk")?;
        let tx2_dir = tx2.work_dir.clone();
        let done2 = mgr.finish(tx2, LegExit::Exited(101), BTreeSet::new())?;
        assert!(matches!(done2.state, TxState::Discarded(DiscardReason::NonZeroExit(101))));
        assert!(!tx2_dir.exists(), "discarded working tree must be removed");
        assert_eq!(std::fs::read(done1.live_dir.join("app.rlib"))?, b"good-v1");
        assert!(!done1.live_dir.join("half.o").exists());

        // Leg 3 crashes mid-run -> discarded; `live/` still holds exact v1.
        let tx3 = mgr.fork(key.clone(), main.clone(), main.clone(), CowPromotionPolicy::CasLww, false, &[], 3_000)?;
        std::fs::write(tx3.work_dir.join("app.rlib"), b"oom-killed")?;
        let tx3_dir = tx3.work_dir.clone();
        let done3 = mgr.finish(tx3, LegExit::Crashed("SIGKILL".into()), BTreeSet::new())?;
        assert!(matches!(done3.state, TxState::Discarded(DiscardReason::Crash(_))));
        assert!(!tx3_dir.exists());
        assert_eq!(std::fs::read(done1.live_dir.join("app.rlib"))?, b"good-v1");

        // Orphan recovery sweeps leftover `tx/` dirs from hard crashes without touching `live/`.
        let orphan = mgr.volume_dir(&key, &main).join("tx/orphan-crash");
        std::fs::create_dir_all(&orphan)?;
        std::fs::write(orphan.join("partial"), b"x")?;
        assert_eq!(mgr.recover_orphans(), 1);
        assert!(!orphan.exists());
        assert_eq!(std::fs::read(done1.live_dir.join("app.rlib"))?, b"good-v1");
        Ok(())
    }

    /// AD-2: Concurrent exit-0 promotions under `CasLww` (atomic snapshot swap, zero torn mixes)
    /// and `AppendUnion` (both concurrent legs' added immutable entries preserved).
    #[test]
    fn ad2_cow_concurrent_exit0_cas_lww_and_append_union_promote() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mgr = CowVolumeManager::new(dir.path(), PrefetchPolicy::default());
        let main = TrustDomain::trusted("main").map_err(|e| anyhow::anyhow!(e))?;

        // 1. CasLww: two concurrent legs fork from gen 1; both exit 0; atomic swap keeps one whole
        // coherent snapshot (never a half-merged mix) and records `superseded_generation = Some(2)`.
        let k_lww = test_cow_key("target-lww")?;
        let seed = mgr.fork(k_lww.clone(), main.clone(), main.clone(), CowPromotionPolicy::CasLww, false, &[], 1_000)?;
        std::fs::write(seed.work_dir.join("base.txt"), b"v1")?;
        mgr.finish(seed, LegExit::Exited(0), BTreeSet::new())?;

        let a = mgr.fork(k_lww.clone(), main.clone(), main.clone(), CowPromotionPolicy::CasLww, false, &[], 2_000)?;
        let b = mgr.fork(k_lww.clone(), main.clone(), main.clone(), CowPromotionPolicy::CasLww, false, &[], 2_001)?;
        std::fs::write(a.work_dir.join("from_a.txt"), b"A")?;
        std::fs::write(b.work_dir.join("from_b.txt"), b"B")?;
        let fa = mgr.finish(a, LegExit::Exited(0), BTreeSet::new())?;
        let fb = mgr.finish(b, LegExit::Exited(0), BTreeSet::new())?;
        assert!(matches!(fa.state, TxState::Promoted { generation: 2, superseded_generation: None, .. }));
        assert!(matches!(fb.state, TxState::Promoted { generation: 3, superseded_generation: Some(2), .. }));
        assert!(fb.live_dir.join("from_b.txt").is_file() && !fb.live_dir.join("from_a.txt").exists(), "CasLww atomically replaces snapshot whole");

        // 2. AppendUnion: two concurrent legs add disjoint immutable artifacts -> BOTH survive!
        let k_union = test_cow_key("cargo-registry-union")?;
        let seed_u = mgr.fork(k_union.clone(), main.clone(), main.clone(), CowPromotionPolicy::AppendUnion, false, &[], 3_000)?;
        std::fs::write(seed_u.work_dir.join("index.bin"), b"idx")?;
        mgr.finish(seed_u, LegExit::Exited(0), BTreeSet::new())?;

        let u1 = mgr.fork(k_union.clone(), main.clone(), main.clone(), CowPromotionPolicy::AppendUnion, false, &[], 4_000)?;
        let u2 = mgr.fork(k_union.clone(), main.clone(), main.clone(), CowPromotionPolicy::AppendUnion, false, &[], 4_001)?;
        std::fs::write(u1.work_dir.join("serde-1.0.crate"), b"serde-bytes")?;
        std::fs::write(u2.work_dir.join("sha2-0.11.crate"), b"sha2-bytes")?;
        let fu1 = mgr.finish(u1, LegExit::Exited(0), BTreeSet::new())?;
        let fu2 = mgr.finish(u2, LegExit::Exited(0), BTreeSet::new())?;
        assert!(matches!(fu1.state, TxState::Promoted { generation: 2, .. }));
        assert!(matches!(fu2.state, TxState::Promoted { generation: 3, .. }));
        assert_eq!(std::fs::read(fu2.live_dir.join("index.bin"))?, b"idx");
        assert_eq!(std::fs::read(fu2.live_dir.join("serde-1.0.crate"))?, b"serde-bytes");
        assert_eq!(std::fs::read(fu2.live_dir.join("sha2-0.11.crate"))?, b"sha2-bytes");
        Ok(())
    }

    /// AD-2: Untrusted PR throwaway clone reads `trusted:main` and can NEVER poison `trusted:main`,
    /// and active-leg chunk leases stay pinned until leg exit.
    #[test]
    fn ad2_cow_untrusted_pr_throwaway_clone_and_active_leg_chunk_leases() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mgr = CowVolumeManager::new(dir.path(), PrefetchPolicy::default());
        let key = test_cow_key("shared-build")?;
        let main = TrustDomain::trusted("main").map_err(|e| anyhow::anyhow!(e))?;
        let pr43 = TrustDomain::untrusted("43").map_err(|e| anyhow::anyhow!(e))?;
        let chunk_d = crate::util::sha256_hex(b"hot-chunk-payload");

        // Trusted main commits live snapshot with chunk metadata.
        let seed = mgr.fork(key.clone(), main.clone(), main.clone(), CowPromotionPolicy::CasLww, false, &[], 1_000)?;
        std::fs::write(seed.work_dir.join("lib.rlib"), b"trusted-main-binary")?;
        let mut chunks = BTreeSet::new();
        chunks.insert(chunk_d.clone());
        let done = mgr.finish(seed, LegExit::Exited(0), chunks)?;
        assert!(matches!(done.state, TxState::Promoted { generation: 1, .. }));

        // Untrusted PR #43 forks from `trusted:main` -> throwaway clone, chunk lease pinned while running.
        let chunk_info = [ChunkInfo { digest: chunk_d.clone(), bytes: 4096, hot_rank: 0 }];
        let pr_tx = mgr.fork(key.clone(), main.clone(), pr43, CowPromotionPolicy::CasLww, false, &chunk_info, 2_000)?;
        assert!(pr_tx.tx.is_throwaway(), "PR reading trusted:main MUST get a throwaway clone");
        assert!(mgr.is_chunk_pinned(&chunk_d, 2_500), "active leg chunk lease must be pinned mid-run");
        assert_eq!(std::fs::read(pr_tx.work_dir.join("lib.rlib"))?, b"trusted-main-binary");

        // PR modifies working clone and exits 0 -> MUST discard and NEVER poison `trusted:main`.
        std::fs::write(pr_tx.work_dir.join("lib.rlib"), b"malicious-backdoor")?;
        std::fs::write(pr_tx.work_dir.join("evil.sh"), b"rm -rf /")?;
        let pr_dir = pr_tx.work_dir.clone();
        let pr_done = mgr.finish(pr_tx, LegExit::Exited(0), BTreeSet::new())?;
        assert!(matches!(pr_done.state, TxState::Discarded(DiscardReason::UntrustedLeg { .. })));
        assert!(!pr_dir.exists(), "throwaway clone must be deleted on exit");
        assert!(!mgr.is_chunk_pinned(&chunk_d, 2_600), "chunk lease must release on leg exit");
        assert_eq!(std::fs::read(done.live_dir.join("lib.rlib"))?, b"trusted-main-binary");
        assert!(!done.live_dir.join("evil.sh").exists());
        Ok(())
    }

    /// AD-2 Blocker #9: `CowVolumeManager` reloads persisted `state.json` across restarts (keeping
    /// monotonic generations and `AppendUnion` conflict detection), `recover_orphans()` NEVER
    /// deletes active legs' working dirs, and dropping an unsettled `DiskCowTx` aborts in `CowStore`.
    #[test]
    fn ad2_cow_recover_orphans_preserves_active_tx_and_reloads_state_across_restart() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let key = test_cow_key("restart-union")?;
        let main = TrustDomain::trusted("main").map_err(|e| anyhow::anyhow!(e))?;
        let chunk_d = crate::util::sha256_hex(b"pinned-restart-chunk");
        let chunk_info = [ChunkInfo { digest: chunk_d.clone(), bytes: 1024, hot_rank: 0 }];

        // Commit gen 1 and gen 2 before simulated runner restart.
        {
            let mgr = CowVolumeManager::new(dir.path(), PrefetchPolicy::default());
            let t1 = mgr.fork(key.clone(), main.clone(), main.clone(), CowPromotionPolicy::AppendUnion, false, &[], 1_000)?;
            std::fs::write(t1.work_dir.join("crate-a.bin"), b"immutable-a")?;
            let f1 = mgr.finish(t1, LegExit::Exited(0), BTreeSet::from([chunk_d.clone()]))?;
            assert!(matches!(f1.state, TxState::Promoted { generation: 1, .. }));

            let t2 = mgr.fork(key.clone(), main.clone(), main.clone(), CowPromotionPolicy::AppendUnion, false, &[], 2_000)?;
            std::fs::write(t2.work_dir.join("crate-b.bin"), b"immutable-b")?;
            let f2 = mgr.finish(t2, LegExit::Exited(0), BTreeSet::new())?;
            assert!(matches!(f2.state, TxState::Promoted { generation: 2, .. }));
        }

        // Restart: brand-new manager reloads `state.json` -> gen 2 head preserved!
        let mgr2 = CowVolumeManager::new(dir.path(), PrefetchPolicy::default());
        let reloaded = mgr2.head(&key, &main).ok_or_else(|| anyhow::anyhow!("state.json must reload on restart"))?;
        assert_eq!(reloaded.generation, 2, "reloaded generation must match persisted head");
        assert!(reloaded.entries.contains_key("crate-a.bin") && reloaded.entries.contains_key("crate-b.bin"));

        // Conflicting AppendUnion overwrite of pre-restart `crate-a.bin` MUST be rejected without mutating live/.
        let t_conflict = mgr2.fork(key.clone(), main.clone(), main.clone(), CowPromotionPolicy::AppendUnion, false, &[], 3_000)?;
        std::fs::write(t_conflict.work_dir.join("crate-a.bin"), b"tampered-a")?;
        let fc = mgr2.finish(t_conflict, LegExit::Exited(0), BTreeSet::new())?;
        assert!(matches!(fc.state, TxState::Discarded(DiscardReason::AppendConflict { .. })), "AppendUnion conflict must discard: {fc:?}");
        assert_eq!(std::fs::read(mgr2.live_dir(&key, &main).join("crate-a.bin"))?, b"immutable-a");

        // Next clean AppendUnion commit advances monotonically to generation 3.
        let t3 = mgr2.fork(key.clone(), main.clone(), main.clone(), CowPromotionPolicy::AppendUnion, false, &[], 4_000)?;
        std::fs::write(t3.work_dir.join("crate-c.bin"), b"immutable-c")?;
        let f3 = mgr2.finish(t3, LegExit::Exited(0), BTreeSet::new())?;
        assert!(matches!(f3.state, TxState::Promoted { generation: 3, .. }), "expected monotonic gen 3, got {:?}", f3.state);

        // Active tx MUST survive `recover_orphans()` while dead orphan dir IS swept.
        let active_tx = mgr2.fork(key.clone(), main.clone(), main.clone(), CowPromotionPolicy::CasLww, false, &chunk_info, 5_000)?;
        let active_dir = active_tx.work_dir.clone();
        assert!(mgr2.is_chunk_pinned(&chunk_d, 5_100));
        let dead_orphan = mgr2.volume_dir(&key, &main).join("tx/dead-orphan-crash");
        std::fs::create_dir_all(&dead_orphan)?;
        std::fs::write(dead_orphan.join("junk"), b"x")?;

        assert_eq!(mgr2.recover_orphans(), 1, "only dead orphan must be swept");
        assert!(!dead_orphan.exists(), "dead orphan must be removed");
        assert!(active_dir.is_dir(), "active leg tx working dir MUST NOT be deleted by recover_orphans");

        // Dropping unsettled `active_tx` aborts in `CowStore` and releases pinned chunk leases!
        drop(active_tx);
        assert!(!active_dir.exists(), "dropped unsettled tx work_dir removed");
        assert!(!mgr2.is_chunk_pinned(&chunk_d, 5_200), "Drop of unsettled DiskCowTx must release CowStore chunk leases");

        // Crash mid-CasLww rename (`live/` moved into `.trash/old-*`) -> fresh `CowVolumeManager::new()`
        // MUST recover `live/` BEFORE reading `state.json`, preserving gen 3 and all committed files!
        let vol = mgr2.volume_dir(&key, &main);
        let trash_dir = vol.join(".trash");
        std::fs::create_dir_all(&trash_dir)?;
        std::fs::rename(vol.join("live"), trash_dir.join("old-mid-rename"))?;
        assert!(!vol.join("live").exists());
        drop(mgr2);

        let mgr3 = CowVolumeManager::new(dir.path(), PrefetchPolicy::default());
        let recovered = mgr3.head(&key, &main).ok_or_else(|| anyhow::anyhow!("mid-rename crash must reload state.json"))?;
        assert_eq!(recovered.generation, 3, "recovered generation must remain 3");
        assert_eq!(std::fs::read(mgr3.live_dir(&key, &main).join("crate-c.bin"))?, b"immutable-c");
        Ok(())
    }

    /// P2 #6: Monotonic `.trash/old-{gen:016}-{id}` recovery, `state.json` atomic persistence +
    /// rollback before deleting `old_aside`, `merge_append_union` mid-tree rollback + `.kiln-union-*`
    /// sweep in `recover_orphans()`, and multi-process coherence across two live `CowVolumeManager`s.
    #[test]
    fn ad2_cow_p2_6_trash_recovery_state_rollback_union_rollback_and_multiprocess_coherence() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let main = TrustDomain::trusted("main").map_err(|e| anyhow::anyhow!(e))?;

        // 1. Monotonic `.trash` recovery: picks highest generation when no `state.json`, and
        //    prefers the entry matching `state.json` when present.
        {
            let vol = dir.path().join("trash-test-no-state");
            let trash = vol.join(".trash");
            std::fs::create_dir_all(trash.join("old-0000000000000001-zzz"))?;
            std::fs::write(trash.join("old-0000000000000001-zzz/v"), b"gen1")?;
            std::fs::create_dir_all(trash.join("old-0000000000000005-aaa"))?;
            std::fs::write(trash.join("old-0000000000000005-aaa/v"), b"gen5")?;
            recover_live_from_trash(&vol);
            assert_eq!(std::fs::read(vol.join("live/v"))?, b"gen5", "must pick highest monotonic generation");
        }
        {
            let vol = dir.path().join("trash-test-with-state");
            let trash = vol.join(".trash");
            std::fs::create_dir_all(trash.join("old-0000000000000002-match"))?;
            std::fs::write(trash.join("old-0000000000000002-match/v"), b"gen2")?;
            std::fs::create_dir_all(trash.join("old-0000000000000009-orphan"))?;
            std::fs::write(trash.join("old-0000000000000009-orphan/v"), b"gen9")?;
            let state = PersistedVolumeState {
                key: test_cow_key("trash-match")?,
                owner_domain: main.clone(),
                snapshot: CowSnapshot {
                    generation: 2,
                    digest: "sha256:gen2".into(),
                    entries: BTreeMap::new(),
                    chunks: BTreeSet::new(),
                },
            };
            write_state_atomic(&vol.join("state.json"), &state)?;
            recover_live_from_trash(&vol);
            assert_eq!(std::fs::read(vol.join("live/v"))?, b"gen2", "must match state.json generation when present");
        }

        // 2. `state.json` rename failure rolls back `old_aside -> live` and leaves head untouched.
        let key_rb = test_cow_key("state-rollback")?;
        let mgr_rb = CowVolumeManager::new(dir.path(), PrefetchPolicy::default());
        let t1 = mgr_rb.fork(key_rb.clone(), main.clone(), main.clone(), CowPromotionPolicy::CasLww, false, &[], 1_000)?;
        std::fs::write(t1.work_dir.join("data.txt"), b"v1-committed")?;
        let f1 = mgr_rb.finish(t1, LegExit::Exited(0), BTreeSet::new())?;
        assert!(matches!(f1.state, TxState::Promoted { generation: 1, .. }));

        // Sabotage `state.json` into a directory so `std::fs::rename(&tmp, &state_path)` fails atomically.
        let vol_rb = mgr_rb.volume_dir(&key_rb, &main);
        let saved_state_bytes = std::fs::read(vol_rb.join("state.json"))?;
        std::fs::remove_file(vol_rb.join("state.json"))?;
        std::fs::create_dir(vol_rb.join("state.json"))?;

        let t2 = mgr_rb.fork(key_rb.clone(), main.clone(), main.clone(), CowPromotionPolicy::CasLww, false, &[], 2_000)?;
        std::fs::write(t2.work_dir.join("data.txt"), b"v2-failed-state")?;
        let err = mgr_rb.finish(t2, LegExit::Exited(0), BTreeSet::new());
        assert!(err.is_err(), "finish must return Err when state.json persistence fails");
        assert_eq!(std::fs::read(vol_rb.join("live/data.txt"))?, b"v1-committed", "live/ must roll back from old_aside");
        assert_eq!(mgr_rb.head(&key_rb, &main).map(|h| h.generation), Some(1), "in-memory head must stay at gen 1");
        std::fs::remove_dir(vol_rb.join("state.json"))?;
        std::fs::write(vol_rb.join("state.json"), saved_state_bytes)?;

        // 3. `merge_append_union` mid-tree error rolls back newly written files/dirs AND
        //    `recover_orphans()` sweeps lingering `.kiln-union-*` temp files in `live/`.
        {
            let u_src = dir.path().join("union-src");
            let u_dst = dir.path().join("union-dst");
            std::fs::create_dir_all(u_src.join("aaa"))?;
            std::fs::write(u_src.join("aaa/new.txt"), b"must-rollback")?;
            std::fs::create_dir_all(u_src.join("zzz_conflict"))?;
            std::fs::write(u_src.join("zzz_conflict/inner.txt"), b"boom")?;
            std::fs::create_dir_all(&u_dst)?;
            std::fs::write(u_dst.join("zzz_conflict"), b"existing-file")?;

            let merge_res = merge_append_union(&u_src, &u_dst);
            assert!(merge_res.is_err(), "dir-over-file collision must error");
            assert!(!u_dst.join("aaa/new.txt").exists(), "newly merged file must be rolled back");
            assert!(!u_dst.join("aaa").exists(), "newly created empty subdir must be rolled back");
            assert_eq!(std::fs::read(u_dst.join("zzz_conflict"))?, b"existing-file");

            // Stray `.kiln-union-*` temp file inside `live/` is swept by `recover_orphans()`.
            let stray = vol_rb.join("live/.kiln-union-orphan");
            std::fs::write(&stray, b"partial")?;
            assert!(mgr_rb.recover_orphans() >= 1);
            assert!(!stray.exists(), "recover_orphans must sweep lingering .kiln-union-* files");
        }

        // 4. Multi-process coherence: two live `CowVolumeManager` instances sharing `work_dir`
        //    reload `state.json` under `.lock` on `fork()`/`finish()` with monotonic generations
        //    and cross-process `AppendUnion` conflict detection.
        let key_mp = test_cow_key("multiprocess")?;
        let mgr_a = CowVolumeManager::new(dir.path(), PrefetchPolicy::default());
        let mgr_b = CowVolumeManager::new(dir.path(), PrefetchPolicy::default());

        let a1 = mgr_a.fork(key_mp.clone(), main.clone(), main.clone(), CowPromotionPolicy::AppendUnion, false, &[], 1_000)?;
        std::fs::write(a1.work_dir.join("a.bin"), b"from-a-1")?;
        assert!(matches!(mgr_a.finish(a1, LegExit::Exited(0), BTreeSet::new())?.state, TxState::Promoted { generation: 1, .. }));

        let a2 = mgr_a.fork(key_mp.clone(), main.clone(), main.clone(), CowPromotionPolicy::AppendUnion, false, &[], 2_000)?;
        std::fs::write(a2.work_dir.join("b.bin"), b"from-a-2")?;
        assert!(matches!(mgr_a.finish(a2, LegExit::Exited(0), BTreeSet::new())?.state, TxState::Promoted { generation: 2, .. }));

        // `mgr_b` was cold before `mgr_a` ran; `fork()` reloads gen 2 and sees `a.bin` + `b.bin`.
        let b_conflict = mgr_b.fork(key_mp.clone(), main.clone(), main.clone(), CowPromotionPolicy::AppendUnion, false, &[], 3_000)?;
        assert_eq!(mgr_b.head(&key_mp, &main).map(|h| h.generation), Some(2));
        std::fs::write(b_conflict.work_dir.join("a.bin"), b"tampered-by-b")?;
        let bc_res = mgr_b.finish(b_conflict, LegExit::Exited(0), BTreeSet::new())?;
        assert!(matches!(bc_res.state, TxState::Discarded(DiscardReason::AppendConflict { .. })), "mgr_b must detect conflict against mgr_a's commit: {bc_res:?}");

        let b3 = mgr_b.fork(key_mp.clone(), main.clone(), main.clone(), CowPromotionPolicy::AppendUnion, false, &[], 4_000)?;
        std::fs::write(b3.work_dir.join("c.bin"), b"from-b-3")?;
        let b3_res = mgr_b.finish(b3, LegExit::Exited(0), BTreeSet::new())?;
        assert!(matches!(b3_res.state, TxState::Promoted { generation: 3, .. }), "mgr_b must advance monotonically to gen 3: {b3_res:?}");

        // `mgr_a` now reloads gen 3 on `fork()` and advances monotonically to gen 4!
        let a4 = mgr_a.fork(key_mp.clone(), main.clone(), main.clone(), CowPromotionPolicy::AppendUnion, false, &[], 5_000)?;
        assert_eq!(mgr_a.head(&key_mp, &main).map(|h| h.generation), Some(3));
        assert_eq!(std::fs::read(a4.work_dir.join("c.bin"))?, b"from-b-3");
        std::fs::write(a4.work_dir.join("d.bin"), b"from-a-4")?;
        let a4_res = mgr_a.finish(a4, LegExit::Exited(0), BTreeSet::new())?;
        assert!(matches!(a4_res.state, TxState::Promoted { generation: 4, .. }), "mgr_a must advance monotonically to gen 4: {a4_res:?}");
        Ok(())
    }
}
