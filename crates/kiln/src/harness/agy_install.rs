//! Installing agy from Google's manifest, and the managed runtime sessions find (agy-t3code A1, A12 to A18, A56).
//! `kiln_ci::agy::install` decides; this is its edge: the requests to Google, the files and their modes, the lock,
//! and the check of a new runtime. A machine's [`Installer`] lives in the process that runs the machine's sessions
//! (its runner, or the server for `local`), so a release a session holds is leased where pruning looks
//! (INST:712-732). INST is t3code f58085a1c2's `apps/server/src/provider/AntigravityInstallation.ts`.

use std::collections::HashMap;
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use futures::future::Either;
use http::{Method, StatusCode};
use kiln_ci::agy::http::{self as google, Request, Trace};
use kiln_ci::agy::install::{self as decide, Coding, Damage, Entry, Format, Layout, Record, Release, Work};
use kiln_ci::agy::{Arch, Os};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha512};

use crate::ops::{Cx, Input, Op, Out, path, text};

/// How long a checked runtime's agy has after SIGTERM before SIGKILL: A59's forced stop (RT:2590-2595). Windows
/// stops it at once (W7).
const STOP_AFTER: Duration = Duration::from_secs(1);

/// Maximum bytes accepted for Google's Antigravity release manifest JSON (raw or decompressed):
/// release manifests are a few kilobytes of JSON, capped at 1 MiB to prevent unbounded reads and
/// gzip/deflate decompression bombs.
const MAX_MANIFEST_BYTES: usize = 1024 * 1024;

/// Where a machine's managed install stands, as a person follows it (INST:221-231).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    /// The install under way, or the last one.
    pub operation: Option<String>,
    pub phase: Phase,
    pub downloaded_bytes: u64,
    /// The release Google offers, or the one being installed.
    pub version: Option<String>,
    /// The managed release sessions run.
    pub installed_version: Option<String>,
    /// What the install is doing, or why it failed.
    pub message: Option<String>,
}

/// An install's phase (INST:173-177).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    #[default]
    Idle,
    Downloading,
    Extracting,
    Verifying,
    Succeeded,
    Failed,
}

impl Phase {
    fn running(self) -> bool {
        matches!(self, Phase::Downloading | Phase::Extracting | Phase::Verifying)
    }
}

/// A machine's managed agy.
pub struct Installer {
    os: Os,
    arch: Arch,
    layout: Layout,
    state: Mutex<State>,
    /// The release Google offers, from the last manifest read that found one (INST:1245-1250).
    offer: Mutex<Option<Release>>,
    /// When Google's manifest was last read, in Unix milliseconds (INST:1222).
    last_check: Mutex<Option<u64>>,
    /// The releases running agy processes hold, by folder, and how many each (INST:219).
    leases: Mutex<HashMap<PathBuf, usize>>,
    /// One resolve, publication, activation or prune at a time in this process (INST:218); other processes wait on
    /// the lock.
    gate: Mutex<()>,
    opened: OnceLock<()>,
}

/// This machine's installer, or why there is none: Google publishes no agy for it (REL:21-24).
pub fn here() -> Result<&'static Installer, String> {
    static HERE: OnceLock<Result<Installer, String>> = OnceLock::new();
    HERE.get_or_init(|| {
        let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
        let (os, arch) = decide::host(os, arch).ok_or_else(|| decide::unpublished(os, arch))?;
        // kiln's per-user state folder, which holds A3's profiles too.
        let base = crate::os::state_home().join("kiln");
        Ok(Installer {
            os,
            arch,
            layout: Layout::of(os, arch, &base.to_string_lossy()),
            state: Mutex::default(),
            offer: Mutex::default(),
            last_check: Mutex::default(),
            leases: Mutex::default(),
            gate: Mutex::default(),
            opened: OnceLock::new(),
        })
    })
    .as_ref()
    .map_err(String::clone)
}

/// A managed release a session runs (A1): its executable, spawned as it is (INST:572-580), its version, and its
/// lease, which keeps pruning off the release until the session's agy has exited (INST:712-732).
pub struct Held {
    pub executable: PathBuf,
    pub version: String,
    _lease: Lease,
}

struct Lease {
    dir: PathBuf,
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Ok(i) = here() {
            let mut leases = i.leases.lock();
            match leases.get_mut(&self.dir) {
                Some(n) if *n > 1 => *n -= 1,
                _ => {
                    leases.remove(&self.dir);
                }
            }
        }
    }
}

/// The managed runtime, in the place A1 gives it: after a configured path and before `PATH` (INST:652-662). None
/// where no release is active or Google publishes no agy for this machine; why not, for the person, where the
/// active release is damaged or withdrawn, or the lock can't be had while one is active (INST:687-702). Blocking:
/// call it off the runtime's threads, as it may wait on another process's lock.
pub fn managed() -> Result<Option<Held>, String> {
    let Ok(i) = here() else { return Ok(None) };
    i.open();
    let _gate = i.gate.lock();
    Ok(i.locked(|| i.active())?.map(|found| i.lease(found)))
}

/// A configured or `PATH` agy whose real path is a release in the managed `versions/` (INST:550-581): that release,
/// checked under the lock as the active one is and leased, else none. Blocking, as [`managed`].
pub fn managed_at(real: &Path) -> Option<Result<Held, String>> {
    let versions = versions_real()?;
    let dir = real.parent()?;
    let id = dir.file_name()?.to_str()?.to_owned();
    if dir.parent()? != versions || !decide::is_release_id(&id) {
        return None;
    }
    Some(release(&id))
}

/// Whether a managed release is active here, by its pointer alone (`Kind::available`): no lock taken and nothing
/// checked, which a start does ([`managed`]).
pub fn installed() -> bool {
    here().is_ok_and(|i| Path::new(&i.layout.active).exists())
}

/// The realpath of the managed runtime's `versions/` folder, where it exists (A1, A15).
pub fn versions_real() -> Option<PathBuf> {
    std::fs::canonicalize(here().ok()?.versions()).ok()
}

/// Managed release `id`, reached through a configured or `PATH` agy whose real path is in `versions/` (A1;
/// INST:550-581): checked under the lock as the active one is, and leased. Blocking, as [`managed`].
pub fn release(id: &str) -> Result<Held, String> {
    let i = here()?;
    let _gate = i.gate.lock();
    let found = match Locked::take(&i.lock_path()) {
        Ok(_lock) => i.inspect(id).map_err(|d| d.message()),
        Err(refused) => Err(refused.message().to_owned()),
    };
    found.map(|f| i.lease(f))
}

/// A release whose record and executable check out.
struct Found {
    dir: PathBuf,
    executable: PathBuf,
    version: String,
}

impl Installer {
    fn managed(&self) -> PathBuf {
        PathBuf::from(&self.layout.managed)
    }

    fn versions(&self) -> PathBuf {
        PathBuf::from(&self.layout.versions)
    }

    fn pointer(&self) -> PathBuf {
        PathBuf::from(&self.layout.active)
    }

    fn lock_path(&self) -> PathBuf {
        PathBuf::from(&self.layout.lock)
    }

    fn release_dir(&self, id: &str) -> PathBuf {
        PathBuf::from(self.layout.release(self.os, id))
    }

    fn lease(&self, found: Found) -> Held {
        *self.leases.lock().entry(found.dir.clone()).or_default() += 1;
        Held { executable: found.executable, version: found.version, _lease: Lease { dir: found.dir } }
    }

    /// `read` under the managed lock where the managed folder exists (INST:687-702). With the lock refused, none
    /// where no release is active, so `PATH` is looked at next; the refusal where one is.
    fn locked<T>(&self, read: impl FnOnce() -> Result<Option<T>, String>) -> Result<Option<T>, String> {
        if !self.managed().exists() {
            return read();
        }
        match Locked::take(&self.lock_path()) {
            Ok(_lock) => read(),
            Err(refused) if self.pointer().exists() => Err(refused.message().to_owned()),
            Err(_) => Ok(None),
        }
    }

    /// The release `active.json` names (INST:652-662): none without `active.json`.
    fn active(&self) -> Result<Option<Found>, String> {
        if !self.pointer().exists() {
            return Ok(None);
        }
        self.real_root()?;
        let found = self.inspect(&self.active_id()?).map_err(|d| d.message())?;
        if decide::withdrawn(&found.version) {
            return Err(decide::withdrawn_installed(&found.version));
        }
        Ok(Some(found))
    }

    /// The release `active.json` names, read as upstream's `readRecord` reads it (INST:252-265).
    fn active_id(&self) -> Result<String, String> {
        let meta = std::fs::metadata(self.pointer()).map_err(|_| decide::READ_FAILED.to_owned())?;
        if !meta.is_file() || meta.len() > decide::RECORD_MAX_BYTES {
            return Err(Damage::Invalid.message());
        }
        let text = std::fs::read_to_string(self.pointer()).map_err(|_| decide::READ_FAILED.to_owned())?;
        decide::active_release(&text).ok_or_else(|| decide::READ_FAILED.to_owned())
    }

    /// Release `id` as it is on disk (INST:444-548).
    fn inspect(&self, id: &str) -> Result<Found, Damage> {
        let dir = self.release_dir(id);
        if self.linked_root() || is_link(&dir) || !dir.is_dir() {
            return Err(Damage::Incomplete);
        }
        let record = dir.join(decide::RECORD);
        if is_link(&record) {
            return Err(Damage::Incomplete);
        }
        let meta = std::fs::metadata(&record).map_err(|_| Damage::Incomplete)?;
        if !meta.is_file() || meta.len() > decide::RECORD_MAX_BYTES {
            return Err(Damage::Invalid);
        }
        let text = match std::fs::read_to_string(&record) {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => return Err(Damage::Incomplete),
            Err(_) => return Err(Damage::Invalid),
        };
        let r = decide::read_record(&text, id, self.os)?;
        let executable = dir.join(&r.executable);
        decide::check_executable(entry(&executable), &r, self.os)?;
        Ok(Found { dir, executable, version: r.version })
    }

    fn linked_root(&self) -> bool {
        is_link(&self.managed()) || is_link(&self.versions())
    }

    /// INST:304-313.
    fn real_root(&self) -> Result<(), String> {
        if self.linked_root() { Err(decide::LINKED_ROOT.to_owned()) } else { Ok(()) }
    }

    /// What upstream does as its installation service starts (INST:1459-1512), done at this process's first use:
    /// the active release's modes applied again and its version known, then the releases no longer active pruned.
    /// Blocking.
    fn open(&self) {
        self.opened.get_or_init(|| {
            if self.pointer().exists() {
                let _gate = self.gate.lock();
                match Locked::take(&self.lock_path()) {
                    // Another process holds it, and sees to it (INST:1494-1496).
                    Err(Refused::Held) => {}
                    Err(refused) => self.failed(refused.message().to_owned()),
                    Ok(_lock) => match self.opened_release() {
                        Ok(version) => self.state.lock().installed_version = version,
                        Err(why) => self.failed(why),
                    },
                }
            }
            if !self.state.lock().phase.running() {
                self.prune();
            }
        });
    }

    /// The active release's version, its modes locked again (INST:1466-1489).
    fn opened_release(&self) -> Result<Option<String>, String> {
        if !self.pointer().exists() {
            return Ok(None);
        }
        self.real_root()?;
        let found = self.inspect(&self.active_id()?).map_err(|d| d.message())?;
        self.lock_release(&found, false)?;
        Ok(Some(found.version))
    }

    fn failed(&self, why: String) {
        let mut s = self.state.lock();
        s.phase = Phase::Failed;
        s.message = Some(why);
    }

    /// The releases no longer active, removed (INST:821-839): skipped while the gate is busy, as a session resolving
    /// may be about to use one; the next start or install finishes it.
    fn prune(&self) {
        if !self.pointer().exists() {
            return;
        }
        let Some(_gate) = self.gate.try_lock() else { return };
        if let Ok(_lock) = Locked::take(&self.lock_path()) {
            self.prune_held();
        }
    }

    /// Pruning, with the gate and the lock held (INST:821-830).
    fn prune_held(&self) {
        if self.linked_root() {
            return;
        }
        let Ok(active) = self.active_id() else { return };
        let Ok(entries) = std::fs::read_dir(self.versions()) else { return };
        let names: Vec<String> = entries.filter_map(Result::ok).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        let gone: Vec<PathBuf> = {
            let leases = self.leases.lock();
            decide::prunable(&names, &active, |id| leases.contains_key(&self.release_dir(id))).into_iter().map(|id| self.release_dir(id)).collect()
        };
        for dir in gone {
            self.remove_release(&dir);
        }
    }

    /// A release's folder opened up and removed (INST:382-389).
    fn remove_release(&self, dir: &Path) {
        self.unlock_tree(dir);
        let _ = self.retrying(|| match std::fs::remove_dir_all(dir) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            done => done,
        });
    }

    /// A folder and the folders in it given back their owner's write (INST:355-380), links left alone and nothing
    /// outside the managed folder touched; nothing on Windows.
    fn unlock_tree(&self, dir: &Path) {
        if self.os == Os::Windows || self.linked_root() || is_link(dir) || !dir.is_dir() || !inside(dir, &self.managed()) {
            return;
        }
        let _ = crate::os::set_mode(dir, decide::mode::UNLOCKED);
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = e.path();
            if !is_link(&path) && path.is_dir() {
                self.unlock_tree(&path);
            }
        }
    }

    /// `op`, tried again while Windows keeps a fresh runtime's files open (INST:206-217): a retry backoff, on the
    /// blocking pool.
    fn retrying<T>(&self, mut op: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
        let mut left = if self.os == Os::Windows { decide::WINDOWS_RETRIES } else { 0 };
        loop {
            match op() {
                Err(e) if left > 0 && held_open(&e) => {
                    left -= 1;
                    std::thread::sleep(decide::WINDOWS_RETRY_EVERY);
                }
                done => return done,
            }
        }
    }

    /// A published release's executable, record and folder made read-only, so agy's own updater can't change it in
    /// place (INST:321-353); nothing on Windows. `strict`: a link in it, or a mode not set, fails it.
    fn lock_release(&self, found: &Found, strict: bool) -> Result<(), String> {
        if self.os == Os::Windows {
            return Ok(());
        }
        let record = found.dir.join(decide::RECORD);
        let linked = self.linked_root()
            || is_link(&found.dir)
            || is_link(&found.executable)
            || is_link(&record)
            || !inside(&found.dir, &self.versions())
            || !inside(&found.executable, &found.dir)
            || !inside(&record, &found.dir);
        let applied = if linked {
            Err(decide::LINKED_RELEASE.to_owned())
        } else {
            [(&found.executable, decide::mode::EXECUTABLE), (&record, decide::mode::RECORD), (&found.dir, decide::mode::RELEASE)]
                .into_iter()
                .try_for_each(|(path, mode)| crate::os::set_mode(path, mode))
                .map_err(|_| decide::ACTIVATE_FAILED.to_owned())
        };
        if strict { applied } else { Ok(()) }
    }

    /// `release` made the one sessions run (INST:861-891), with the gate and the lock held: checked whole at its
    /// version, its modes locked, and `active.json` written in `pointer` first, then renamed into place.
    fn write_and_activate(&self, release: &Release, pointer: &Path) -> Result<(), String> {
        self.real_root()?;
        if decide::withdrawn(&release.version) {
            return Err(decide::WITHDRAWN_RELEASE.to_owned());
        }
        let found = self.inspect(release.id()).ok().filter(|f| f.version == release.version).ok_or_else(|| decide::ACTIVATE_FAILED.to_owned())?;
        self.lock_release(&found, true)?;
        let written = pointer.join(decide::POINTER);
        write_new(&written, decide::active_json(release.id()).as_bytes(), decide::mode::WRITTEN)
            .and_then(|()| std::fs::rename(&written, self.pointer()))
            .map_err(|_| decide::ACTIVATE_FAILED.to_owned())?;
        self.prune_held();
        let mut s = self.state.lock();
        s.phase = Phase::Succeeded;
        s.installed_version = Some(release.version.clone());
        s.message = None;
        Ok(())
    }

    /// [`Self::write_and_activate`], its pointer folder made in the managed folder, under the gate and the lock
    /// (INST:892-912). Blocking.
    fn activate(&self, release: &Release) -> Result<(), String> {
        let pointer = tempfile::Builder::new().prefix(decide::POINTER_PREFIX).tempdir_in(self.managed()).map_err(|_| decide::ACTIVATE_FAILED.to_owned())?;
        let _gate = self.gate.lock();
        let _lock = Locked::take(&self.lock_path()).map_err(|r| r.message().to_owned())?;
        self.write_and_activate(release, pointer.path())
    }

    async fn activate_off(&'static self, release: Release) -> Result<(), String> {
        crate::rt::blocking(move || self.activate(&release)).await.map_err(|_| decide::ACTIVATE_FAILED.to_owned())?
    }

    /// The managed folders made, and a release already there under this one's id found (INST:856-931): checked again
    /// rather than fetched when it is whole, refused when it holds another version. Blocking.
    fn ready(&self, release: &Release) -> Result<Option<Found>, String> {
        self.real_root()?;
        std::fs::create_dir_all(self.versions()).map_err(|_| decide::INSTALL_FAILED.to_owned())?;
        self.real_root()?;
        let destination = self.release_dir(release.id());
        if !(destination.exists() || is_link(&destination)) {
            return Ok(None);
        }
        match self.inspect(release.id()) {
            Ok(found) if found.version != release.version => Err(decide::WRONG_VERSION.to_owned()),
            Ok(found) => Ok(Some(found)),
            Err(_) => Ok(None),
        }
    }

    /// `release` downloaded, checked and published, then made the one sessions run (INST:841-1220); a whole release
    /// already there at its version is checked again and made active instead. `trace` is the install's (A56).
    async fn install(&'static self, release: Release, trace: &Trace) -> Result<(), String> {
        if decide::withdrawn(&release.version) {
            return Err(decide::WITHDRAWN_RELEASE.to_owned());
        }
        let r = release.clone();
        let existing = crate::rt::blocking(move || self.ready(&r)).await.map_err(|_| decide::INSTALL_FAILED.to_owned())??;
        if let Some(found) = existing {
            self.report(Phase::Verifying, decide::CHECKING_INSTALLED);
            self.validate(&found.executable, &release.version).await?;
            return self.activate_off(release).await;
        }
        let versions = self.versions();
        decide::room(crate::observe::disk_free(&versions))?;
        let staging = crate::rt::blocking(move || tempfile::Builder::new().prefix(decide::STAGING_PREFIX).tempdir_in(&versions).map(tempfile::TempDir::keep))
            .await
            .map_err(|_| decide::INSTALL_FAILED.to_owned())?
            .map_err(|_| decide::INSTALL_FAILED.to_owned())?;
        let done = self.install_in(&release, &staging, trace).await;
        let _ = crate::rt::blocking(move || {
            self.unlock_tree(&staging);
            let _ = std::fs::remove_dir_all(&staging);
        })
        .await;
        done
    }

    /// The download, its extraction, its check and its publication, in `staging` (INST:947-1211).
    async fn install_in(&'static self, release: &Release, staging: &Path, trace: &Trace) -> Result<(), String> {
        let archive = staging.join(decide::DOWNLOAD);
        let runtime = staging.join(decide::STAGED_RELEASE);
        let made = runtime.clone();
        crate::rt::blocking(move || std::fs::create_dir(&made)).await.ok().and_then(Result::ok).ok_or_else(|| decide::INSTALL_FAILED.to_owned())?;
        self.download(release, &archive, trace).await?;
        self.report(Phase::Extracting, decide::EXTRACTING);
        let executable = runtime.join(decide::executable_name(self.os));
        self.extract(release, &archive, &executable).await?;
        self.report(Phase::Verifying, decide::CHECKING_DOWNLOADED);
        self.validate(&executable, &release.version).await?;
        let (r, s) = (release.clone(), staging.to_path_buf());
        let published = crate::rt::blocking(move || self.publish(&r, &s)).await.map_err(|_| decide::INSTALL_FAILED.to_owned())??;
        if let Some(found) = published {
            self.validate(&found.executable, &release.version).await?;
            self.activate_off(release.clone()).await?;
        }
        Ok(())
    }

    /// The release's asset streamed into `to`, counted and hashed as it comes, then held to its SHA-512
    /// (INST:955-1002).
    async fn download(&self, release: &Release, to: &Path, trace: &Trace) -> Result<(), String> {
        let fetched = crate::rt::timeout(decide::DOWNLOAD_TIMEOUT, async {
            let mut body = get(&release.url, &child(trace), self.os, self.arch, decide::MAX_DOWNLOAD_BYTES).await.map_err(|_| decide::DOWNLOAD_FAILED.to_owned())?;
            let mut sink = Sink::create(to, decide::mode::WRITTEN).await.map_err(|_| decide::INSTALL_FAILED.to_owned())?;
            let (mut hash, mut got, mut said) = (Sha512::new(), 0u64, Instant::now());
            while let Some(chunk) = body.next().await.map_err(|e| if e.downcast_ref::<TooLarge>().is_some() { decide::DOWNLOAD_TOO_LARGE.to_owned() } else { decide::DOWNLOAD_FAILED.to_owned() })? {
                got = got.saturating_add(chunk.len() as u64);
                if got > decide::MAX_DOWNLOAD_BYTES {
                    return Err(decide::DOWNLOAD_TOO_LARGE.to_owned());
                }
                hash.update(&chunk);
                sink.write(&chunk).await.map_err(|_| decide::INSTALL_FAILED.to_owned())?;
                if said.elapsed() >= decide::PROGRESS_EVERY {
                    said = Instant::now();
                    self.state.lock().downloaded_bytes = got;
                }
            }
            sink.finish().await.map_err(|_| decide::INSTALL_FAILED.to_owned())?;
            Ok::<String, String>(hex::encode(hash.finalize()))
        })
        .await;
        let digest = fetched.map_err(|_| decide::DOWNLOAD_FAILED.to_owned())??;
        if digest == release.sha512 { Ok(()) } else { Err(decide::CHECKSUM_FAILED.to_owned()) }
    }

    /// The executable taken out alone, into `executable`, then made 0755; Windows' asset is the executable, copied
    /// (A16; INST:1004-1051).
    async fn extract(&self, release: &Release, archive: &Path, executable: &Path) -> Result<(), String> {
        if release.format == Format::Executable {
            let (from, to) = (archive.to_path_buf(), executable.to_path_buf());
            crate::rt::blocking(move || std::fs::copy(&from, &to)).await.ok().and_then(Result::ok).ok_or_else(|| decide::INSTALL_FAILED.to_owned())?;
        } else {
            let name = decide::executable_name(self.os);
            let tar = |flags: &str| {
                let mut cmd = std::process::Command::new("tar");
                cmd.arg(flags).arg(archive);
                cmd
            };
            let (list, types) = (stdout_of(tar("-tzf")).await?, stdout_of(tar("-tvzf")).await?);
            if !decide::archive_holds_only(&list, &types, name) {
                return Err(decide::ARCHIVE_NOT_ONE.to_owned());
            }
            untar(archive, name, executable).await?;
        }
        let (archive, executable, os) = (archive.to_path_buf(), executable.to_path_buf(), self.os);
        crate::rt::blocking(move || {
            std::fs::remove_file(&archive)?;
            if os != Os::Windows {
                crate::os::set_mode(&executable, decide::mode::EXTRACTED)?;
            }
            Ok::<(), std::io::Error>(())
        })
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or_else(|| decide::INSTALL_FAILED.to_owned())
    }

    /// A new runtime checked as upstream checks it (A18; INST:744-817): started as a helper on a throwaway profile,
    /// sent `initialize` alone and stopped, within 90 s. Kept under `<state>/kiln/antigravity/tmp` (never `/tmp`,
    /// which on Linux is a shared RAM disk while agy's PyInstaller unpacks ~1 GiB).
    async fn validate(&'static self, executable: &Path, version: &str) -> Result<(), String> {
        let profile = crate::rt::blocking(|| -> std::io::Result<PathBuf> {
            let root = super::agy_launch::tmp_root();
            super::agy_launch::private_dirs(&root).map_err(std::io::Error::other)?;
            tempfile::Builder::new().prefix(decide::VALIDATE_PREFIX).tempdir_in(&root).map(tempfile::TempDir::keep)
        })
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or_else(|| decide::INSTALL_FAILED.to_owned())?;
        let checked = match super::kinds::agy_probe(executable, &profile).await {
            Ok(probe) => crate::rt::timeout(decide::VALIDATION_TIMEOUT, examine(probe, version)).await.unwrap_or_else(|_| Err(decide::VALIDATION_TIMED_OUT.to_owned())),
            Err(_) => Err(decide::start_failure("").to_owned()),
        };
        let _ = crate::rt::blocking(move || self.retrying(|| std::fs::remove_dir_all(&profile))).await;
        checked
    }

    /// The checked release in `staging` moved into `versions/` and made active, under the gate and the lock
    /// (INST:1062-1204): its record written first, and its files made read-only. Some where another process
    /// published the same release first: that one is to be checked, then made active. Blocking.
    fn publish(&self, release: &Release, staging: &Path) -> Result<Option<Found>, String> {
        let runtime = staging.join(decide::STAGED_RELEASE);
        self.record(release, &runtime).map_err(|_| decide::INSTALL_FAILED.to_owned())?;
        let pointer = tempfile::Builder::new().prefix(decide::POINTER_PREFIX).tempdir_in(self.managed()).map_err(|_| decide::PUBLISH_FAILED.to_owned())?;
        let _gate = self.gate.lock();
        let _lock = Locked::take(&self.lock_path()).map_err(|r| r.message().to_owned())?;
        self.real_root()?;
        let destination = self.release_dir(release.id());
        let there = |p: &Path| p.exists() || is_link(p);
        if !there(&destination) {
            match self.retrying(|| std::fs::rename(&runtime, &destination)) {
                Ok(()) => {
                    if let Err(why) = self.write_and_activate(release, pointer.path()) {
                        self.remove_release(&destination);
                        return Err(why);
                    }
                    return Ok(None);
                }
                Err(_) if !there(&destination) => return Err(decide::PUBLISH_FAILED.to_owned()),
                Err(_) => {}
            }
        }
        if let Ok(found) = self.inspect(release.id()) {
            return if found.version == release.version { Ok(Some(found)) } else { Err(decide::PUBLISHED_ELSEWHERE.to_owned()) };
        }
        if self.leases.lock().contains_key(&destination) {
            return Err(decide::RELEASE_HELD.to_owned());
        }
        // The damaged release moved aside into staging, where a failure can put it back.
        let displaced = staging.join(decide::DISPLACED);
        self.unlock_tree(&destination);
        self.retrying(|| std::fs::rename(&destination, &displaced)).map_err(|_| decide::REPLACE_FAILED.to_owned())?;
        if self.retrying(|| std::fs::rename(&runtime, &destination)).is_err() {
            let restored = self.retrying(|| std::fs::rename(&displaced, &destination)).is_ok();
            return Err(if restored { decide::REPLACE_RESTORED } else { decide::REPLACE_LOST }.to_owned());
        }
        if self.write_and_activate(release, pointer.path()).is_err() {
            self.remove_release(&destination);
            let restored = !there(&destination) && self.retrying(|| std::fs::rename(&displaced, &destination)).is_ok();
            return Err(if restored { decide::REPAIR_RESTORED } else { decide::REPAIR_LOST }.to_owned());
        }
        Ok(None)
    }

    /// The new release's record written beside its executable, and both made read-only (INST:1062-1080).
    fn record(&self, release: &Release, runtime: &Path) -> std::io::Result<()> {
        let name = decide::executable_name(self.os);
        let executable = runtime.join(name);
        let bytes = std::fs::metadata(&executable)?.len();
        let record = runtime.join(decide::RECORD);
        let text = Record { release: release.id().to_owned(), version: release.version.clone(), executable: name.to_owned(), bytes }.json();
        write_new(&record, text.as_bytes(), decide::mode::WRITTEN)?;
        if self.os != Os::Windows {
            crate::os::set_mode(&executable, decide::mode::EXECUTABLE)?;
            crate::os::set_mode(&record, decide::mode::RECORD)?;
        }
        Ok(())
    }

    fn report(&self, phase: Phase, message: &str) {
        let mut s = self.state.lock();
        s.phase = phase;
        s.message = Some(message.to_owned());
    }

    /// An install's failure, said where it is still the install the state shows (INST:1334-1352).
    fn fail(&self, operation: &str, why: String) {
        let mut s = self.state.lock();
        if s.operation.as_deref() == Some(operation) && s.phase != Phase::Succeeded {
            s.phase = Phase::Failed;
            s.message = Some(why);
        }
    }

    /// Google's manifest read, where A17 lets it be read (INST:1222-1266): the release it offers kept, or none where
    /// that release is withdrawn. Nothing else changes, and nothing is installed. `root` is the person's ask's trace.
    async fn check(&self, root: &Trace, install: bool) {
        let now = u64::try_from(crate::util::now_ms()).unwrap_or_default();
        {
            let mut last = self.last_check.lock();
            if !decide::check_due(*last, now, install) {
                return;
            }
            *last = Some(now);
        }
        let musl = self.os == Os::Linux && Path::new(decide::musl_loader(self.arch)).exists();
        let url = decide::manifest_url(self.os, self.arch, musl);
        let read = crate::rt::timeout(decide::MANIFEST_TIMEOUT, async {
            let mut body = get(&url, &child(&child(root)), self.os, self.arch, MAX_MANIFEST_BYTES as u64).await.ok()?;
            let mut bytes = Vec::new();
            while let Some(chunk) = body.next().await.ok()? {
                if bytes.len().saturating_add(chunk.len()) > MAX_MANIFEST_BYTES {
                    return None;
                }
                bytes.extend(chunk);
            }
            decide::json_body(&bytes)
        })
        .await
        .ok()
        .flatten();
        let Some(found) = read.and_then(|v| decide::release(&v, self.os, self.arch, musl)) else { return };
        let offered = {
            let mut offer = self.offer.lock();
            *offer = decide::offered(offer.take(), Some(found));
            offer.as_ref().map(|o| o.version.clone())
        };
        let Some(version) = offered else { return };
        let mut s = self.state.lock();
        if !s.phase.running() {
            s.version = Some(decide::shown_version(s.installed_version.as_deref(), &version));
        }
    }

    /// How its install stands, as a person opening it sees it (A17): Google's manifest read first where an hour has
    /// passed since the last read. Upstream reads it in the background and answers at once (PINST:198-215); here the
    /// read, 10 s at most, is awaited, so the answer holds the version it found.
    pub async fn status(&'static self) -> State {
        let _ = crate::rt::blocking(move || self.open()).await;
        self.check(&trace(), false).await;
        self.state.lock().clone()
    }

    /// An install or update started (INST:1268-1365): Google's manifest read first, then the release it offers
    /// downloaded, or the managed release checked again where it is newer. The state at once; the install goes on.
    pub async fn start(&'static self) -> Result<State, String> {
        let now = self.state.lock().clone();
        if now.phase.running() {
            return Ok(now);
        }
        let root = trace();
        self.check(&root, true).await;
        let begun = crate::rt::blocking(move || self.begin()).await.map_err(|_| decide::START_FAILED.to_owned())??;
        let Some((state, work)) = begun else { return Ok(self.state.lock().clone()) };
        let operation = state.operation.clone().unwrap_or_default();
        drop(crate::rt::spawn(async move {
            let done = match work {
                Work::Download(release) => self.install(release, &child(&root)).await,
                Work::Reverify(version) => self.reverify(&version).await,
            };
            match done {
                // Announce availability immediately (even while signed out, when refresh fails), then
                // read the account's models on the release sessions now run (A46; PINST:139-185).
                Ok(()) => {
                    super::kinds::notify_changed();
                    if let Err(why) = super::agy_account::refresh().await {
                        tracing::info!(%why, "Antigravity's models weren't read after its install");
                    }
                }
                Err(why) => self.fail(&operation, why),
            }
        }));
        Ok(state)
    }

    /// What starting does under the gate (INST:1272-1313): none where an install already runs.
    fn begin(&self) -> Result<Option<(State, Work)>, String> {
        self.open();
        let _gate = self.gate.lock();
        if self.state.lock().phase.running() {
            return Ok(None);
        }
        let installed = self.locked(|| self.active()).ok().flatten().map(|f| f.version);
        let offer = self.offer.lock().clone();
        let work = decide::choose(offer.as_ref(), installed.as_deref()).map_err(str::to_owned)?;
        let (phase, version, message) = match &work {
            Work::Download(r) => (Phase::Downloading, r.version.clone(), decide::DOWNLOADING),
            Work::Reverify(v) => (Phase::Verifying, v.clone(), decide::CHECKING_INSTALLED),
        };
        let mut s = self.state.lock();
        *s = State { operation: Some(crate::util::new_id()), phase, downloaded_bytes: 0, version: Some(version), installed_version: s.installed_version.clone(), message: Some(message.to_owned()) };
        Ok(Some((s.clone(), work)))
    }

    /// The managed release, newer than any offer, checked again and kept (INST:1317-1329).
    async fn reverify(&'static self, version: &str) -> Result<(), String> {
        let found = crate::rt::blocking(move || {
            let _gate = self.gate.lock();
            self.locked(|| self.active())
        })
        .await
        .map_err(|_| decide::VERIFY_FAILED.to_owned())??
        .ok_or_else(|| decide::VERIFY_FAILED.to_owned())?;
        self.validate(&found.executable, version).await?;
        if decide::withdrawn(version) {
            return Err(decide::WITHDRAWN_RELEASE.to_owned());
        }
        let mut s = self.state.lock();
        s.phase = Phase::Succeeded;
        s.installed_version = Some(version.to_owned());
        s.message = None;
        Ok(())
    }
}

// ------------------------------------------------------------------------------------------------- the lock

/// Why the lock wasn't had.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refused {
    /// Another process holds it.
    Held,
    /// It couldn't be made or read.
    Failed,
}

impl Refused {
    fn message(self) -> &'static str {
        match self {
            Refused::Held => decide::LOCK_HELD,
            Refused::Failed => decide::LOCK_FAILED,
        }
    }
}

/// proper-lockfile's lock on the managed folder (INST:391-421): the folder `<managed>.lock`, made to take it and
/// removed to let it go, refreshed while held, and taken over once its holder has left it 30 s without a refresh.
struct Locked {
    path: PathBuf,
    beat: Option<(std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>)>,
}

impl Locked {
    /// Taken, tried again as upstream tries (INST:405): a retry backoff. Blocking.
    fn take(path: &Path) -> Result<Locked, Refused> {
        let mut waits = decide::lock_waits();
        loop {
            match try_lock(path) {
                Ok(()) => return Ok(Locked::held(path.to_path_buf())),
                Err(refused) => match waits.next() {
                    Some(wait) => std::thread::sleep(wait),
                    None => return Err(refused),
                },
            }
        }
    }

    /// Refreshed every 10 s while it's held (INST:404), so no other process takes it over: a (d) heartbeat, on a
    /// thread of its own that ends when the lock is let go.
    fn held(path: PathBuf) -> Locked {
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let at = path.clone();
        let beat = std::thread::Builder::new()
            .name("kiln-agy-lock".into())
            .spawn(move || {
                while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(decide::LOCK_UPDATE) {
                    refresh(&at);
                }
            })
            .ok();
        Locked { path, beat: beat.map(|beat| (stop, beat)) }
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        if let Some((stop, beat)) = self.beat.take() {
            drop(stop);
            let _ = beat.join();
        }
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// One try at the lock (proper-lockfile's `acquireLock`): made, or found stale and made again.
fn try_lock(path: &Path) -> Result<(), Refused> {
    match std::fs::create_dir(path) {
        Ok(()) => return Ok(()),
        Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(Refused::Failed),
        Err(_) => {}
    }
    match std::fs::metadata(path).and_then(|m| m.modified()) {
        // Gone meanwhile: made again with no look at staleness, as proper-lockfile does.
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(_) => return Err(Refused::Failed),
        Ok(at) if !decide::lock_stale(at.elapsed().unwrap_or_default()) => return Err(Refused::Held),
        Ok(_) => match std::fs::remove_dir_all(path) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(Refused::Failed),
            _ => {}
        },
    }
    match std::fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Err(Refused::Held),
        Err(_) => Err(Refused::Failed),
    }
}

/// The lock's time made now: an entry made and removed in it, which every platform's file system counts as a change
/// to the folder.
fn refresh(lock: &Path) {
    let beat = lock.join("beat");
    if std::fs::write(&beat, b"").is_ok() {
        let _ = std::fs::remove_file(&beat);
    }
}

// --------------------------------------------------------------------------------------------- files

fn is_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

/// Whether `path` is `root` or in it, each read through its links (INST:287-298).
fn inside(path: &Path, root: &Path) -> bool {
    match (std::fs::canonicalize(path), std::fs::canonicalize(root)) {
        (Ok(path), Ok(root)) => path.starts_with(&root),
        _ => false,
    }
}

/// A file as it is, its link not followed (INST:423-442).
fn entry(path: &Path) -> Option<Entry> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() {
        return Some(Entry { link: true, file: false, mode: 0, size: 0 });
    }
    Some(Entry { link: false, file: meta.is_file(), mode: mode_of(&meta), size: meta.len() })
}

#[cfg(unix)]
fn mode_of(meta: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    meta.permissions().mode()
}

#[cfg(not(unix))]
fn mode_of(_: &std::fs::Metadata) -> u32 {
    0
}

/// Whether an error is Windows holding a file open: denied, busy, or another process sharing it (INST:212-215).
fn held_open(e: &std::io::Error) -> bool {
    // 32 is Windows' ERROR_SHARING_VIOLATION.
    matches!(e.kind(), ErrorKind::PermissionDenied | ErrorKind::ResourceBusy) || e.raw_os_error() == Some(32)
}

/// `bytes` written to a new file (flag `wx`) with `mode`.
fn write_new(path: &Path, bytes: &[u8], mode: u32) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    crate::os::with_mode(&mut options, mode).open(path)?.write_all(bytes)
}

/// A new file written a megabyte at a time off the runtime's threads, as the preview browser's download is
/// (`crate::browser::install`).
struct Sink {
    file: Option<std::fs::File>,
    pending: Vec<u8>,
}

impl Sink {
    const AT: usize = 1 << 20;

    /// A new file at `path` (flag `wx`) with `mode`.
    async fn create(path: &Path, mode: u32) -> std::io::Result<Sink> {
        let path = path.to_path_buf();
        let file = crate::rt::blocking(move || {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            crate::os::with_mode(&mut options, mode).open(path)
        })
        .await
        .map_err(std::io::Error::other)??;
        Ok(Sink { file: Some(file), pending: Vec::new() })
    }

    async fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.pending.extend_from_slice(bytes);
        if self.pending.len() >= Self::AT {
            self.flush().await?;
        }
        Ok(())
    }

    async fn flush(&mut self) -> std::io::Result<()> {
        let (Some(mut file), out) = (self.file.take(), std::mem::take(&mut self.pending)) else {
            return Err(std::io::Error::other("the file was closed"));
        };
        self.file = Some(crate::rt::blocking(move || file.write_all(&out).map(|()| file)).await.map_err(std::io::Error::other)??);
        Ok(())
    }

    async fn finish(mut self) -> std::io::Result<()> {
        self.flush().await
    }
}

// --------------------------------------------------------------------------------------------- processes

/// What checking a new runtime starts (A18): agy launched as a helper on a throwaway profile, as every helper is
/// (A2 to A9), and the line of the `initialize` request a helper sends (A20), under its id. The launch makes it
/// (`kinds::agy_probe`), from the launch plan and the wire's helper `initialize`.
pub struct Probe {
    pub command: std::process::Command,
    pub initialize: Vec<u8>,
    pub id: u64,
}

/// The helper started, sent its `initialize`, and read until it answers or ends (INST:787-817).
async fn examine(probe: Probe, version: &str) -> Result<(), String> {
    let d = crate::proc::spawn_duplex_in_pool(probe.command, None).await.map_err(|_| decide::start_failure("").to_owned())?;
    let pid = i32::try_from(d.pid).unwrap_or(0);
    let _ = d.stdin.send(probe.initialize).await;
    let outcome = {
        let reading = std::pin::pin!(answer_to(&d.stdout, probe.id));
        let collecting = std::pin::pin!(drain(&d.stderr));
        match futures::future::select(reading, collecting).await {
            Either::Left((Some(answer), _)) => Ok(answer),
            Either::Left((None, collecting)) => Err(collecting.await),
            Either::Right((stderr, reading)) => reading.await.ok_or(stderr),
        }
    };
    crate::proc::terminate_tree(pid, STOP_AFTER).await;
    match outcome {
        Ok(answer) => match answer.get("result") {
            Some(result) if decide::identifies(result, version) => Ok(()),
            Some(_) => Err(decide::NOT_IDENTIFIED.to_owned()),
            None => Err(decide::start_failure("").to_owned()),
        },
        Err(stderr) => Err(decide::start_failure(&String::from_utf8_lossy(&stderr)).to_owned()),
    }
}

/// The answer to request `id` among agy's stdout lines (NDJSON, A60): none once stdout ends without it, or at a line
/// that isn't JSON.
async fn answer_to(stdout: &crate::memory::queue::Receiver<Vec<u8>>, id: u64) -> Option<Value> {
    let mut line: Vec<u8> = Vec::new();
    while let Ok(chunk) = stdout.recv().await {
        line.extend(chunk);
        while let Some(at) = line.iter().position(|b| *b == b'\n') {
            let rest = line.split_off(at + 1);
            let text = std::mem::replace(&mut line, rest);
            let text = String::from_utf8_lossy(&text);
            if text.trim().is_empty() {
                continue;
            }
            let message: Value = serde_json::from_str(text.trim()).ok()?;
            if message.get("id").and_then(Value::as_u64) == Some(id) && message.get("method").is_none() {
                return Some(message);
            }
        }
    }
    None
}

async fn drain(from: &crate::memory::queue::Receiver<Vec<u8>>) -> Vec<u8> {
    let mut out = Vec::new();
    while let Ok(chunk) = from.recv().await {
        out.extend(chunk);
    }
    out
}

/// A command's stdout as text once it has ended, its exit not looked at, as `ChildProcessSpawner.string` reads it
/// (INST:1010-1011).
async fn stdout_of(cmd: std::process::Command) -> Result<String, String> {
    let d = crate::proc::spawn_duplex_in_pool(cmd, None).await.map_err(|_| decide::INSTALL_FAILED.to_owned())?;
    drop(d.stdin);
    let (out, _) = futures::join!(drain(&d.stdout), drain(&d.stderr));
    let _ = d.exit.await;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// `tar -xOzf <archive> <name>` streamed into `executable` (flag `wx`, 0700), at most 512 MiB (INST:1022-1048).
async fn untar(archive: &Path, name: &str, executable: &Path) -> Result<(), String> {
    let mut cmd = std::process::Command::new("tar");
    cmd.arg("-xOzf").arg(archive).arg(name);
    let d = crate::proc::spawn_duplex_in_pool(cmd, None).await.map_err(|_| decide::INSTALL_FAILED.to_owned())?;
    drop(d.stdin);
    let mut sink = Sink::create(executable, decide::mode::EXTRACTING).await.map_err(|_| decide::INSTALL_FAILED.to_owned())?;
    let copying = async {
        let mut got = 0u64;
        while let Ok(chunk) = d.stdout.recv().await {
            got = got.saturating_add(chunk.len() as u64);
            if got > decide::MAX_EXECUTABLE_BYTES {
                return Err(decide::EXECUTABLE_TOO_LARGE.to_owned());
            }
            sink.write(&chunk).await.map_err(|_| decide::INSTALL_FAILED.to_owned())?;
        }
        Ok::<u64, String>(got)
    };
    let (copied, _) = futures::join!(copying, drain(&d.stderr));
    let got = copied?;
    sink.finish().await.map_err(|_| decide::INSTALL_FAILED.to_owned())?;
    if d.exit.await.ok().flatten() != Some(0) || got == 0 {
        return Err(decide::EXTRACT_FAILED.to_owned());
    }
    Ok(())
}

// ------------------------------------------------------------------------------------- requests to Google (A56)

/// The trace a person's ask runs in: a new trace id, and its span.
fn trace() -> Trace {
    Trace { trace: hex(16), parent: hex(8), span: hex(8) }
}

/// A span in `of`'s: the same trace, its parent the span it runs in (A56).
fn child(of: &Trace) -> Trace {
    Trace { trace: of.trace.clone(), parent: of.span.clone(), span: hex(8) }
}

fn hex(bytes: usize) -> String {
    (0..bytes).map(|_| format!("{:02x}", rand::random::<u8>())).collect()
}

/// The TLS kiln's requests to Google go over: the public roots.
fn tls() -> anyhow::Result<&'static crate::http::tls::ClientTls> {
    static TLS: OnceLock<Option<crate::http::tls::ClientTls>> = OnceLock::new();
    TLS.get_or_init(|| crate::http::tls::ClientTls::new(crate::http::client::Roots::WebPki, None).ok()).as_ref().ok_or_else(|| anyhow::anyhow!("kiln's TLS client couldn't be made"))
}

/// Typed error returned when an HTTP response body (raw or decompressed) exceeds its configured cap.
#[derive(Debug)]
struct TooLarge;

impl std::fmt::Display for TooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("response body exceeded maximum allowed bytes")
    }
}

impl std::error::Error for TooLarge {}

/// A GET to Google as upstream's `fetch` makes it (A56): A56's headers in Node's order with kiln's User-Agent, sent
/// as they are (kiln's client would put its own `user-agent` first), over HTTP/1.1, redirects followed as `fetch`
/// follows them, and any answer but a 2xx refused (INST:961, 1239). `trace` is the request's span.
async fn get(url: &str, trace: &Trace, os: Os, arch: Arch, max_bytes: u64) -> anyhow::Result<Fetched> {
    let user_agent = google::user_agent(env!("CARGO_PKG_VERSION"), os, arch);
    let mut at = url.to_owned();
    for _ in 0..=decide::MAX_REDIRECTS {
        let uri: http::Uri = at.parse()?;
        let https = match uri.scheme_str() {
            Some("https") => true,
            Some("http") => false,
            other => anyhow::bail!("{at}: {other:?} isn't a scheme fetch takes"),
        };
        let host = uri.host().ok_or_else(|| anyhow::anyhow!("{at} names no host"))?.to_owned();
        let default = if https { 443 } else { 80 };
        let port = uri.port_u16().unwrap_or(default);
        let named = if port == default { host.clone() } else { format!("{host}:{port}") };
        let mut req = http::Request::builder().method(Method::GET).uri(uri.path_and_query().map_or("/", http::uri::PathAndQuery::as_str));
        for (name, value) in google::headers(Request::Download, &named, &user_agent, trace) {
            req = req.header(name, value);
        }
        let resp = crate::http::io::send(tls()?, &host, port, https, req.body(crate::http::server::empty())?).await?;
        let location = resp.headers().get(http::header::LOCATION).and_then(|v| v.to_str().ok());
        if let Some(next) = decide::redirect(resp.status().as_u16(), &at, location) {
            at = next;
            continue;
        }
        anyhow::ensure!(resp.status().is_success(), "{at} answered {}", resp.status());
        let codings = decide::codings(resp.headers().get(http::header::CONTENT_ENCODING).and_then(|v| v.to_str().ok())).map_err(anyhow::Error::msg)?;
        return Ok(Fetched { body: resp.into_body(), decoders: codings.into_iter().map(|c| Decoder::of(c, max_bytes)).collect(), max_bytes, emitted: 0, ended: false });
    }
    anyhow::bail!("{url} redirected more than {} times", decide::MAX_REDIRECTS)
}

/// A response body as `fetch` hands it over: the codings `content-encoding` names taken off (A56),
/// bounded to at most `max_bytes` raw or decompressed output bytes.
struct Fetched {
    body: kiln_http::Incoming,
    decoders: Vec<Decoder>,
    max_bytes: u64,
    emitted: u64,
    ended: bool,
}

impl Fetched {
    fn account(&mut self, len: usize) -> anyhow::Result<()> {
        let next = self.emitted.saturating_add(u64::try_from(len).unwrap_or(u64::MAX));
        if next > self.max_bytes {
            return Err(anyhow::Error::new(TooLarge));
        }
        self.emitted = next;
        Ok(())
    }

    /// Its next bytes; none at its end.
    async fn next(&mut self) -> anyhow::Result<Option<Vec<u8>>> {
        loop {
            if self.ended {
                return Ok(None);
            }
            match crate::http::server::next_chunk(&mut self.body).await? {
                Some(chunk) => {
                    let out = self.decoders.iter_mut().try_fold(chunk.to_vec(), |bytes, d| d.push(&bytes))?;
                    if !out.is_empty() {
                        self.account(out.len())?;
                        return Ok(Some(out));
                    }
                }
                None => {
                    self.ended = true;
                    let mut tail = Vec::new();
                    for mut d in std::mem::take(&mut self.decoders) {
                        let mut out = d.push(&tail)?;
                        out.extend(d.finish()?);
                        tail = out;
                    }
                    if !tail.is_empty() {
                        self.account(tail.len())?;
                        return Ok(Some(tail));
                    }
                    return Ok(None);
                }
            }
        }
    }
}

/// Sink for streaming decompression that refuses any write past `remaining` bytes.
struct BoundedBuf {
    buf: Vec<u8>,
    remaining: u64,
}

impl BoundedBuf {
    fn new(max_bytes: u64) -> Self {
        Self { buf: Vec::new(), remaining: max_bytes }
    }
}

impl std::io::Write for BoundedBuf {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let n = u64::try_from(data.len()).unwrap_or(u64::MAX);
        if n > self.remaining {
            return Err(std::io::Error::new(ErrorKind::InvalidData, TooLarge));
        }
        self.remaining -= n;
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn map_decode_err(err: std::io::Error) -> anyhow::Error {
    if err.get_ref().is_some_and(|inner| inner.is::<TooLarge>()) {
        anyhow::Error::new(TooLarge)
    } else {
        err.into()
    }
}

/// One content coding taken off as the body streams, bounded to `max_bytes` decompressed bytes.
enum Decoder {
    Gzip(flate2::write::MultiGzDecoder<BoundedBuf>),
    Zlib(flate2::write::ZlibDecoder<BoundedBuf>),
    Raw(flate2::write::DeflateDecoder<BoundedBuf>),
    /// `deflate`, until its first byte says which.
    Deflate(u64),
}

impl Decoder {
    fn of(coding: Coding, max_bytes: u64) -> Decoder {
        match coding {
            Coding::Gzip => Decoder::Gzip(flate2::write::MultiGzDecoder::new(BoundedBuf::new(max_bytes))),
            Coding::Deflate => Decoder::Deflate(max_bytes),
        }
    }

    fn push(&mut self, input: &[u8]) -> anyhow::Result<Vec<u8>> {
        if let Decoder::Deflate(max_bytes) = *self
            && let Some(first) = input.first()
        {
            // undici's InflateStream: zlib's wrapping where the first byte's low bits name deflate, else raw.
            *self = if (first & 0x0F) == 0x08 {
                Decoder::Zlib(flate2::write::ZlibDecoder::new(BoundedBuf::new(max_bytes)))
            } else {
                Decoder::Raw(flate2::write::DeflateDecoder::new(BoundedBuf::new(max_bytes)))
            };
        }
        let res = match self {
            Decoder::Gzip(d) => d.write_all(input).map(|()| std::mem::take(&mut d.get_mut().buf)),
            Decoder::Zlib(d) => d.write_all(input).map(|()| std::mem::take(&mut d.get_mut().buf)),
            Decoder::Raw(d) => d.write_all(input).map(|()| std::mem::take(&mut d.get_mut().buf)),
            Decoder::Deflate(_) => Ok(Vec::new()),
        };
        res.map_err(map_decode_err)
    }

    fn finish(self) -> anyhow::Result<Vec<u8>> {
        let res = match self {
            Decoder::Gzip(d) => d.finish().map(|b| b.buf),
            Decoder::Zlib(d) => d.finish().map(|b| b.buf),
            Decoder::Raw(d) => d.finish().map(|b| b.buf),
            Decoder::Deflate(_) => Ok(Vec::new()),
        };
        res.map_err(map_decode_err)
    }
}

// -------------------------------------------------------------------------------- asked, and the operations

/// What a machine is asked (`ServerMsg::HarnessInstall`, JSON): how its managed install of `harness` stands, or to
/// start one.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ask {
    pub harness: String,
    #[serde(default)]
    pub start: bool,
}

/// Its answer (`AgentMsg::Answer`'s JSON): the install's state, or why not.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Answer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<State>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A machine's answer to `ask`, in the process that runs its sessions.
pub async fn answer(ask: Ask) -> Answer {
    let installer = match (ask.harness.as_str(), here()) {
        ("antigravity", Ok(i)) => i,
        ("antigravity", Err(why)) => return Answer { state: None, error: Some(why) },
        (other, _) => return Answer { state: None, error: Some(format!("kiln installs no {other} itself: only antigravity")) },
    };
    if !ask.start {
        return Answer { state: Some(installer.status().await), error: None };
    }
    match installer.start().await {
        Ok(state) => Answer { state: Some(state), error: None },
        Err(why) => Answer { state: None, error: Some(why) },
    }
}

/// `ask` of machine `target` (`local`, or a runner's name), for a caller who may run programs there.
async fn ask_machine(cx: &Cx, target: &str, ask: Ask, what: &str) -> Out {
    let target = match target.strip_prefix("agent:").unwrap_or(target) {
        "local" => "local".to_owned(),
        m => format!("agent:{}", cx.hub.machine_named(m).unwrap_or_else(|| m.to_owned())),
    };
    crate::harness::lineage::may_run_on(&cx.caller, &target, what)?;
    let answered = match target.strip_prefix("agent:") {
        None => answer(ask).await,
        Some(machine) => {
            let json = serde_json::to_string(&ask).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            match cx.hub.ask_speaking::<Answer>(machine, crate::proto::feature::HARNESS_INSTALL, crate::hub::COMMAND_WITHIN, move |req| crate::proto::ServerMsg::HarnessInstall { req, json }).await {
                Ok(Some(Some(a))) => a,
                Ok(Some(None)) => return Err((StatusCode::BAD_GATEWAY, format!("{} answered nothing", cx.hub.shown(machine)))),
                Ok(None) => return Err((StatusCode::CONFLICT, format!("{}'s kiln doesn't install harnesses itself: upgrade it (System → Updates)", cx.hub.shown(machine)))),
                Err(e) => return Err((StatusCode::BAD_GATEWAY, format!("{e:#}"))),
            }
        }
    };
    match answered {
        Answer { error: Some(why), .. } => Err((StatusCode::CONFLICT, why)),
        Answer { state, .. } => serde_json::to_value(state.unwrap_or_default()).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
    }
}

/// A machine's managed installs of the harnesses kiln installs itself, read or started.
pub fn list_ops() -> Vec<Op> {
    vec![
        Op {
            name: "harnesses.installation",
            summary: "Where a machine's managed install of a harness stands: `harness` (antigravity, Google's agy CLI, which kiln installs itself from Google's manifest), `target` (a machine's name, or local for the server). Says the version Google offers, the one installed, and the last install's phase (idle, downloading, extracting, verifying, succeeded, failed) and message. Looking reads Google's manifest at most hourly; it never installs.",
            read_only: true,
            destructive: false,
            input: Input::of::<input::Installation>(),
            route: |v| Ok((Method::GET, path(&["api", "harness", "installs", &text(v, "harness")?]))),
            run: |cx, v| Box::pin(async move { ask_machine(&cx, &text(&v, "target")?, Ask { harness: text(&v, "harness")?, start: false }, "read its harnesses' installs").await }),
        },
        Op {
            name: "harnesses.installation.start",
            summary: "Install or update a harness kiln installs itself, on a machine: `harness` (antigravity: Google's agy CLI, downloaded from Google's own manifest, held to its SHA-512, checked by starting it, then kept read-only beside the releases before it), `target` (a machine's name, or local for the server). Answers at once with where it stands; follow it with harnesses.installation. Sessions started once it has succeeded run the new release; running ones keep theirs.",
            read_only: false,
            destructive: false,
            input: Input::of::<input::Installation>(),
            route: |v| Ok((Method::POST, path(&["api", "harness", "installs", &text(v, "harness")?]))),
            run: |cx, v| {
                Box::pin(async move {
                    let (harness, target) = (text(&v, "harness")?, text(&v, "target")?);
                    cx.hub.store.audit(cx.caller.name.clone(), "harness.install".into(), format!("{harness} on {target}")).await;
                    ask_machine(&cx, &target, Ask { harness, start: true }, "install harnesses there").await
                })
            },
        },
    ]
}

pub mod input {
    use schemars::JsonSchema;
    use serde::Deserialize;

    #[derive(Debug, Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub struct Installation {
        /// The harness kiln installs itself: `antigravity` (Google's agy CLI).
        pub harness: String,
        /// The machine: its name (`local` for the server).
        pub target: String,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rt3_manifest_decoder_rejects_gzip_and_deflate_bombs_at_max_manifest_bytes() -> anyhow::Result<()> {
        let small = br#"{"version":"1.5.14"}"#;
        let mut gz_ok = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz_ok.write_all(small)?;
        let mut dec = Decoder::of(Coding::Gzip, MAX_MANIFEST_BYTES as u64);
        let mut out = dec.push(&gz_ok.finish()?)?;
        out.extend(dec.finish()?);
        assert_eq!(out.as_slice(), small);

        // Compress MAX_MANIFEST_BYTES + 1 zero bytes: streaming decoder must abort with TooLarge.
        let bomb_raw = vec![0u8; MAX_MANIFEST_BYTES + 1];
        let mut gz_bomb = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz_bomb.write_all(&bomb_raw)?;
        let mut dec = Decoder::of(Coding::Gzip, MAX_MANIFEST_BYTES as u64);
        let err = dec.push(&gz_bomb.finish()?).and_then(|_| dec.finish()).err().ok_or_else(|| anyhow::anyhow!("gzip bomb must be rejected"))?;
        assert!(err.downcast_ref::<TooLarge>().is_some(), "expected TooLarge, got {err:#}");

        let mut zlib_bomb = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        zlib_bomb.write_all(&bomb_raw)?;
        let mut dec = Decoder::of(Coding::Deflate, MAX_MANIFEST_BYTES as u64);
        let err = dec.push(&zlib_bomb.finish()?).and_then(|_| dec.finish()).err().ok_or_else(|| anyhow::anyhow!("deflate bomb must be rejected"))?;
        assert!(err.downcast_ref::<TooLarge>().is_some(), "expected TooLarge, got {err:#}");
        Ok(())
    }
}
