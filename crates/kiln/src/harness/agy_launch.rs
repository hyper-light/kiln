//! Antigravity's launch on this machine (agy-t3code A1-A9, A59, W1-W7, and `/screen`): its private
//! profile, a run folder for each process, the BROWSER helper and its preflight, as t3code's driver
//! makes them. What to do is `kiln_ci::agy::launch`'s; this is the disk and the processes.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use kiln_ci::agy::account::Kept;
use kiln_ci::agy::launch::{self as plan, At, Auth, Clear, CopyStep, LinkKind, LinkStep, Seen, Stop, Stopping};
use kiln_ci::agy::{ACCOUNT, Os, Profile};

pub use kiln_ci::agy::launch::BROWSER_ARG;

use super::agy_account::Running;
use super::agy_install::Held;
use super::session::Spec;

/// kiln's hidden subcommand that is agy's own interface on this machine's profile (`/screen`).
pub const SCREEN_ARG: &str = "agy-screen";

/// This machine's platform.
pub fn os() -> Os {
    if cfg!(windows) {
        Os::Windows
    } else if cfg!(target_os = "macos") {
        Os::Macos
    } else {
        Os::Linux
    }
}

/// This machine's one Antigravity account's folders, under kiln's per-machine state folder (A3):
/// `~/.local/state/kiln` on Linux and macOS, `%LOCALAPPDATA%\kiln` on Windows.
pub fn profile() -> Profile {
    Profile::of(os(), &crate::os::state_home().join("kiln").to_string_lossy(), ACCOUNT)
}

/// On-disk temp root for validation profiles and helper scratch directories, under kiln's state
/// folder rather than `/tmp` (a shared RAM disk on Linux where agy's PyInstaller unpacks ~1 GiB).
pub(super) fn tmp_root() -> PathBuf {
    crate::os::state_home().join("kiln").join("antigravity").join("tmp")
}

/// Last validated custom `Spec::program` passed to [`ready`], so account helpers (`sign-in`,
/// `sign-out`, model refresh) honor the same configured executable path when none is passed explicitly.
static LAST_PROGRAM: std::sync::LazyLock<parking_lot::Mutex<Option<String>>> = std::sync::LazyLock::new(parking_lot::Mutex::default);

fn record_last_program(program: Option<&str>) {
    if let Some(p) = program.map(str::trim).filter(|p| !p.is_empty()) {
        *LAST_PROGRAM.lock() = Some(p.to_owned());
    }
}

/// Blocking: validates path existence on disk; call only from `crate::rt::blocking`.
fn last_program() -> Option<String> {
    let p = LAST_PROGRAM.lock().clone()?;
    // Guard against a deleted per-session temp override while still allowing bare PATH names.
    if (p.contains('/') || p.contains('\\')) && !Path::new(&p).exists() {
        return None;
    }
    Some(p)
}

enum Program {
    Configured(Option<String>),
    ConfiguredOrLast(Option<String>),
}

/// Antigravity made ready to start on this machine (A1-A9): found, its profile laid out and its
/// BROWSER helper's preflight passed, with a run folder of its own.
pub struct Ready {
    exe: String,
    profile: Profile,
    base: Vec<(String, String)>,
    kept: Kept,
    browser: plan::Browser,
    ca_bundle: Option<String>,
    cwd: String,
    login: bool,
    run: RunDir,
}

impl Ready {
    fn launch(&self) -> plan::Launch<'_> {
        plan::Launch {
            os: os(),
            exe: &self.exe,
            profile: &self.profile,
            temp: &self.run.dir,
            cwd: &self.cwd,
            base: &self.base,
            auth: self.kept.auth(),
            browser: &self.browser.command,
            ca_bundle: self.ca_bundle.as_deref(),
            login: self.login,
        }
    }

    /// Its ACP server's process, or its Google sign-in's (A26), unspawned, with nothing inherited past its plan's
    /// environment, and the run folder that ends with it (A2-A6, W1, W2).
    pub fn process(self) -> (std::process::Command, RunDir) {
        let planned = plan::plan(&self.launch());
        let mut p = std::process::Command::new(&planned.program);
        args(&mut p, &planned);
        p.current_dir(&planned.cwd).env_clear().envs(planned.env);
        (p, self.run)
    }

    /// agy's own interface, `agy` with no arguments, with the environment and folder its ACP server gets (`/screen`).
    fn screen(self) -> (std::process::Command, RunDir) {
        let env = plan::env(&self.launch());
        let mut p = std::process::Command::new(&self.exe);
        p.current_dir(&self.cwd).env_clear().envs(env);
        (p, self.run)
    }
}

/// The plan's arguments: on Windows, cmd.exe's go into the command line as they are (W1).
fn args(p: &mut std::process::Command, planned: &plan::Plan) {
    #[cfg(windows)]
    if planned.verbatim {
        use std::os::windows::process::CommandExt as _;
        for a in &planned.args {
            p.raw_arg(a);
        }
        return;
    }
    p.args(&planned.args);
}

/// A process's own temp folder (A6): `run-XXXXXX` under the account's runtime temp root, its user's
/// alone, deleted once the process has ended ([`RunDir::remove`]). One handed on with its process
/// (an upgrade) goes with it, unknown to its new owner: a later start of kiln deletes it once nothing
/// runs from it ([`retire_once`]).
pub struct RunDir {
    dir: String,
    /// The managed release's, where the process runs one (A15).
    lease: Option<Held>,
    /// The process's place among its account's, where a sign-in or a sign-out stops it (A26, A30).
    running: Option<Running>,
}

impl std::fmt::Debug for RunDir {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RunDir").field(&self.dir).finish()
    }
}

impl RunDir {
    /// `dir`, a stand-in's.
    #[cfg(test)]
    pub(super) fn of(dir: &Path) -> RunDir {
        RunDir { dir: dir.to_string_lossy().into_owned(), lease: None, running: None }
    }

    /// The process's place among its account's.
    pub fn running(&self) -> Option<Running> {
        self.running.clone()
    }

    /// The folder deleted, and the managed release's lease, if any, given back with it, the process's place too: the
    /// process that ran from the release has ended (A15).
    pub async fn remove(self) {
        let RunDir { dir, lease, running } = self;
        let _ = crate::rt::blocking(move || std::fs::remove_dir_all(dir)).await;
        drop((lease, running));
    }
}

/// [`Ready`] for a session of `spec`, whose environment kiln makes as for every harness: agy's base (A5). None starts
/// while its account signs in or out (A26, A30).
pub async fn ready(spec: &Spec) -> anyhow::Result<Ready> {
    let running = Running::enter().map_err(anyhow::Error::msg)?;
    let cwd = super::session::resolve_cwd(spec.cwd.as_deref());
    anyhow::ensure!(Path::new(&cwd).is_dir(), "{cwd} is not a directory on this machine");
    let base = super::kinds::base_env_over(spec, &super::agentenv::said(), &cwd);
    let kept = crate::rt::blocking(super::agy_account::kept).await?;
    let mut ready = prepare(Program::Configured(spec.program.clone()), base, cwd, kept, false).await?;
    record_last_program(spec.program.as_deref());
    ready.run.running = Some(running);
    Ok(ready)
}

/// [`Ready`] for one of the account's own processes (A26, A30, A46), which `running` is, signing in as `kept` says: a
/// helper, or its Google sign-in with `login`, in its temp folder `cwd`. It starts from a session's environment with
/// none of kiln's own variables (A5). Honors `configured` (`Spec::program`), falling back to the last session's
/// custom `Spec::program` when none is passed explicitly.
pub async fn own(configured: Option<String>, kept: Kept, login: bool, cwd: String, running: Running) -> anyhow::Result<Ready> {
    let user = super::agentenv::refresh().await;
    let base = super::kinds::agy_helper_env(&user.vars, &cwd);
    let mut ready = prepare(Program::ConfiguredOrLast(configured), base, cwd, kept, login).await?;
    ready.run.running = Some(running);
    Ok(ready)
}

/// What t3code's driver does before each launch (DRV:236-300): the sign-in checked, agy found, the
/// profile laid out once its preflight passed (AUTHSUP:393-544), leftovers of earlier kilns retired
/// once (A6), and a run folder made.
async fn prepare(program: Program, base: Vec<(String, String)>, cwd: String, kept: Kept, login: bool) -> anyhow::Result<Ready> {
    let os = os();
    if let Some(why) = kept.auth().issue() {
        anyhow::bail!(why);
    }
    let (exe, held, ca_bundle, base) = crate::rt::blocking(move || -> anyhow::Result<_> {
        let configured = match program {
            Program::Configured(p) => p,
            Program::ConfiguredOrLast(p) => p.filter(|s| !s.trim().is_empty()).or_else(last_program),
        };
        let (exe, held) = find(configured.as_deref(), &base)?;
        let ca_bundle = plan::ca_bundle(os, &base, |p| Path::new(p).exists());
        Ok((exe, held, ca_bundle, base))
    })
    .await??;
    let browser = plan::browser(os, &crate::os::this_kiln()?.to_string_lossy())?;
    let profile = profile();
    let env = plan::env(&plan::Launch {
        os,
        exe: &exe,
        profile: &profile,
        temp: &profile.tmp_root,
        cwd: &cwd,
        base: &base,
        auth: kept.auth(),
        browser: &browser.command,
        ca_bundle: ca_bundle.as_deref(),
        login: false,
    });
    preflight(&browser, env).await?;
    let (laid, settings) = (profile.clone(), plan::settings(&kept.auth()));
    let home = plan::home(os, &base, &crate::os::home_dir().to_string_lossy());
    let (run, retired) = crate::rt::blocking(move || -> anyhow::Result<_> {
        // Before its folders are made again: a retired temp root is made anew.
        let retired = retire_once(&laid);
        lay_out(&laid, &settings, &home)?;
        let run = temp_dir(Path::new(&laid.tmp_root), plan::RUN_PREFIX).map_err(|_| anyhow::anyhow!("Could not create an Antigravity runtime temp directory."))?;
        Ok((RunDir { dir: run.to_string_lossy().into_owned(), lease: held, running: None }, retired))
    })
    .await??;
    if !retired.is_empty() {
        drop(crate::rt::spawn(async move {
            let _ = crate::rt::blocking(move || {
                for dir in retired {
                    let _ = std::fs::remove_dir_all(dir);
                }
            })
            .await;
        }));
    }
    Ok(Ready { exe, profile, base, kept, browser, ca_bundle, cwd, login, run })
}

/// agy as a helper on a profile of its own, for checking a new runtime (A18): `exe` on `dir`, laid out for a Google
/// account with its BROWSER helper checked as before every launch (A2-A9), from kiln's own environment as upstream's
/// helpers take the server's (AUTHSUP:202-245). The run folder is inside `dir`, which its caller deletes.
pub async fn helper_on(exe: &Path, dir: &Path) -> anyhow::Result<std::process::Command> {
    let os = os();
    let lossy = |s: std::ffi::OsString| s.to_string_lossy().into_owned();
    let base: Vec<(String, String)> = std::env::vars_os().map(|(k, v)| (lossy(k), lossy(v))).collect();
    let dir = dir.to_string_lossy().into_owned();
    // Use `dir` directly as `tmp_root` (matching INST:761 `tempDirectory: profileDirectory`): `dir`
    // lives under `<state>/kiln/antigravity/tmp` (off Linux `/tmp`) and avoids adding path depth on Windows.
    let profile = Profile { tmp_root: dir.clone(), dir: dir.clone() };
    let exe = exe.to_string_lossy().into_owned();
    let kept = Kept::default();
    let ca_bundle = plan::ca_bundle(os, &base, |p| Path::new(p).exists());
    let browser = plan::browser(os, &crate::os::this_kiln()?.to_string_lossy())?;
    let env = plan::env(&plan::Launch {
        os,
        exe: &exe,
        profile: &profile,
        temp: &profile.tmp_root,
        cwd: &dir,
        base: &base,
        auth: kept.auth(),
        browser: &browser.command,
        ca_bundle: ca_bundle.as_deref(),
        login: false,
    });
    preflight(&browser, env).await?;
    let (laid, settings) = (profile.clone(), plan::settings(&kept.auth()));
    let home = plan::home(os, &base, &crate::os::home_dir().to_string_lossy());
    let run = crate::rt::blocking(move || -> anyhow::Result<String> {
        lay_out(&laid, &settings, &home)?;
        let run = temp_dir(Path::new(&laid.tmp_root), plan::RUN_PREFIX).map_err(|_| anyhow::anyhow!("Could not create an Antigravity runtime temp directory."))?;
        Ok(run.to_string_lossy().into_owned())
    })
    .await??;
    let ready = Ready { exe, profile, base, kept, browser, ca_bundle, cwd: dir, login: false, run: RunDir { dir: run, lease: None, running: None } };
    Ok(ready.process().0)
}

/// The BROWSER helper run once before a launch, directly with agy's environment and no shell (A9;
/// AUTHSUP:474-512).
async fn preflight(browser: &plan::Browser, env: Vec<(String, String)>) -> anyhow::Result<()> {
    let mut helper = std::process::Command::new(&browser.helper);
    helper.args(plan::PREFLIGHT_ARGS).env_clear().envs(env);
    match crate::proc::output(helper, plan::PREFLIGHT_WITHIN).await {
        Ok(out) if plan::preflight_passed(out.status.code(), &out.stdout, &out.stderr) => Ok(()),
        // `output`'s own failures are its spawn's and its pipes'; its timeout is none of those.
        Err(e) if e.downcast_ref::<std::io::Error>().is_none() => anyhow::bail!("Antigravity browser suppression verification timed out."),
        _ => anyhow::bail!("Antigravity browser suppression could not be verified."),
    }
}

/// The profile's folders, private (0700) except on Windows, its settings, and its links and copies
/// (A3, A7, A8, W3, W4; AUTHSUP:514-542).
fn lay_out(profile: &Profile, settings: &str, home: &str) -> anyhow::Result<()> {
    let os = os();
    let acp = profile.app_data(os);
    for dir in [&profile.dir, &acp, &profile.tmp_root] {
        private_dirs(Path::new(dir))?;
    }
    std::fs::write(Path::new(&acp).join("settings.json"), settings).map_err(|_| anyhow::anyhow!("The Antigravity profile settings could not be written."))?;
    for link in plan::links(os, &profile.dir, home) {
        let step = plan::link_step(&link, Path::new(&link.to).exists(), &at(&link.at));
        if let Err(e) = carry_out(&link, step) {
            tracing::warn!(link = %link.at, target = %link.to, error = %e, "Antigravity's user configuration is not linked into its profile");
        }
    }
    copy_rules(os, profile, home);
    Ok(())
}

pub(super) fn private_dirs(dir: &Path) -> anyhow::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir).map_err(|_| anyhow::anyhow!("The Antigravity profile directory could not be created."))?;
    #[cfg(unix)]
    std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700)).map_err(|_| anyhow::anyhow!("The Antigravity profile directory permissions could not be set."))?;
    Ok(())
}

/// A new folder `<prefix>XXXXXX` in `parent`, its user's alone, as `mkdtemp` makes one: a taken name
/// is drawn again, as often as glibc's `mkdtemp` draws (`ATTEMPTS_MIN`, 62³: sysdeps/posix/tempname.c).
pub(super) fn temp_dir(parent: &Path, prefix: &str) -> std::io::Result<PathBuf> {
    for _ in 0..62 * 62 * 62 {
        let dir = parent.join(plan::temp_name(prefix, rand::random()));
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        match builder.create(&dir) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            made => return made.map(|()| dir),
        }
    }
    Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "every temp folder name tried was taken"))
}

/// Strips Windows verbatim/NT path prefixes (`\\?\UNC\`, `\\?\`, `\??\`) so `read_link` /
/// `canonicalize` results compare equal to normal Windows paths.
pub(super) fn strip_windows_verbatim(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\").or_else(|| path.strip_prefix(r"\??\")) {
        if let Some((prefix, share)) = rest.split_at_checked(4)
            && prefix.eq_ignore_ascii_case(r"UNC\")
        {
            return format!(r"\\{share}");
        }
        return rest.to_owned();
    }
    path.to_owned()
}

/// What is at a link's path, links not followed.
fn at(path: &str) -> At {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => At::Nothing,
        Err(_) => At::Other,
        Ok(m) if m.file_type().is_symlink() => match std::fs::read_link(path) {
            Ok(to) => {
                let raw = to.to_string_lossy();
                let normalized = strip_windows_verbatim(&raw);
                let resolved = Path::new(path).parent().map_or_else(|| PathBuf::from(&normalized), |dir| dir.join(&normalized));
                At::Link(strip_windows_verbatim(&resolved.to_string_lossy()))
            }
            Err(_) => At::Other,
        },
        Ok(m) if m.is_dir() => At::Dir,
        Ok(_) => At::Other,
    }
}

fn carry_out(link: &plan::Link, step: LinkStep) -> std::io::Result<()> {
    match step {
        LinkStep::Leave => Ok(()),
        LinkStep::Blocked => Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "the profile keeps a file or folder of its own there")),
        LinkStep::Unlink => unlink(&link.at),
        LinkStep::Make { clear } => {
            match clear {
                Some(Clear::Link) => unlink(&link.at)?,
                // rmdir: a folder with anything in it stays, and nothing is linked.
                Some(Clear::Dir) => std::fs::remove_dir(&link.at)?,
                None => {}
            }
            if let Some(dir) = Path::new(&link.at).parent() {
                std::fs::create_dir_all(dir)?;
            }
            make_link(&link.to, &link.at, link.kind)
        }
    }
}

/// A link taken away, not what it points to. Windows takes a directory link away as a folder.
fn unlink(at: &str) -> std::io::Result<()> {
    std::fs::remove_file(at).or_else(|e| if cfg!(windows) { std::fs::remove_dir(at) } else { Err(e) })
}

#[cfg(unix)]
fn make_link(to: &str, at: &str, _kind: LinkKind) -> std::io::Result<()> {
    std::os::unix::fs::symlink(to, at)
}

/// Windows: the skill folders as junctions, which need no privilege a symbolic link does (W3), made as
/// kiln places skills (`skills::place`), with `CREATE_NO_WINDOW` so no console window flashes.
#[cfg(windows)]
fn make_link(to: &str, at: &str, kind: LinkKind) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt as _;
    /// Win32 `CREATE_NO_WINDOW` process creation flag (WinBase.h).
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    match kind {
        LinkKind::Junction => {
            let out = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(at).arg(to).creation_flags(CREATE_NO_WINDOW).output()?;
            if out.status.success() { Ok(()) } else { Err(std::io::Error::other(String::from_utf8_lossy(&out.stderr).into_owned())) }
        }
        LinkKind::Dir => std::os::windows::fs::symlink_dir(to, at),
        LinkKind::File => std::os::windows::fs::symlink_file(to, at),
    }
}

/// Windows: the person's rule files copied in on each launch, a copy the profile changed kept, with
/// kiln's record of what it copied (W4; AUTHSUP:340-391).
fn copy_rules(os: Os, profile: &Profile, home: &str) {
    let copies = plan::copies(os, &profile.dir, home);
    if copies.is_empty() {
        return;
    }
    let record_at = Path::new(&profile.dir).join(plan::COPIES_RECORD);
    let mut record = plan::read_copies(std::fs::read_to_string(&record_at).ok().as_deref());
    for c in copies {
        let recorded = record.iter().find(|(k, _)| *k == c.key).map(|(_, v)| v.clone());
        let current = std::fs::read_to_string(&c.at).ok();
        let source = std::fs::read_to_string(&c.from).ok();
        let done = match plan::copy_step(recorded.as_deref(), current.as_deref(), source.as_deref()) {
            CopyStep::Own | CopyStep::Gone { remove: false } => Ok(None),
            CopyStep::Gone { remove: true } => std::fs::remove_file(&c.at).map(|()| None),
            CopyStep::Write => {
                let text = source.unwrap_or_default();
                Path::new(&c.at).parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| std::fs::write(&c.at, &text)).map(|()| Some(text))
            }
        };
        match done {
            Ok(copied) => {
                record.retain(|(k, _)| *k != c.key);
                record.extend(copied.map(|text| (c.key.clone(), text)));
            }
            Err(e) => tracing::warn!(file = %c.at, source = %c.from, error = %e, "Antigravity's user configuration is not copied into its profile"),
        }
    }
    if let Err(e) = std::fs::write(&record_at, plan::copies_text(&record)) {
        tracing::warn!(error = %e, "Antigravity's record of the rule files it copied could not be written");
    }
}

static RETIRED_ONCE: std::sync::Once = std::sync::Once::new();

/// Once a kiln process, before its first agy starts, the leftovers of earlier ones moved aside (A6;
/// DRV:201-210; FILES:174-201). kiln keeps agy running through its own upgrades and hands it between
/// its runners, so a run folder a live process still has as its temp folder stays. What was moved
/// aside, and older retirees, are returned, to be deleted off the start's path.
fn retire_once(profile: &Profile) -> Vec<PathBuf> {
    let mut old = Vec::new();
    RETIRED_ONCE.call_once(|| {
        let live = live_temps();
        for root in [PathBuf::from(&profile.tmp_root), Path::new(&profile.app_data(os())).join("tmp")] {
            old.extend(retire(&root, &live));
        }
    });
    old
}

fn retire(root: &Path, live: &[PathBuf]) -> Vec<PathBuf> {
    let (Some(parent), Some(name)) = (root.parent(), root.file_name().and_then(|n| n.to_str())) else { return Vec::new() };
    let prefix = format!("{name}{}", plan::RETIRED);
    if root.exists() {
        let runs: Vec<String> = std::fs::read_dir(root).map(|d| d.flatten().filter_map(|e| e.file_name().to_str().map(str::to_owned)).collect()).unwrap_or_default();
        let marked: Vec<(&str, bool)> = runs.iter().map(|r| (r.as_str(), live.iter().any(|l| l.starts_with(root.join(r))))).collect();
        match plan::retire(&marked) {
            plan::Retire::Root => match temp_dir(parent, &prefix) {
                Ok(aside) if std::fs::rename(root, aside.join("runtime")).is_ok() => {}
                _ => {
                    let _ = std::fs::remove_dir_all(root);
                }
            },
            plan::Retire::Runs(dead) if !dead.is_empty() => {
                if let Ok(aside) = temp_dir(parent, &prefix) {
                    for d in dead {
                        let _ = std::fs::rename(root.join(d), aside.join(d));
                    }
                }
            }
            plan::Retire::Runs(_) => {}
        }
    }
    std::fs::read_dir(parent).map(|d| d.flatten().filter(|e| e.file_name().to_str().is_some_and(|n| n.starts_with(&prefix))).map(|e| e.path()).collect()).unwrap_or_default()
}

/// The temp folders this user's live processes have (`TMPDIR`, or `TEMP` and `TMP` on Windows).
fn live_temps() -> Vec<PathBuf> {
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    let mut sys = System::new();
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing().with_environ(UpdateKind::Always));
    let names: &[&str] = if cfg!(windows) { &["TEMP", "TMP"] } else { &["TMPDIR"] };
    sys.processes()
        .values()
        .flat_map(|p| p.environ().iter())
        .filter_map(|kv| {
            let kv = kv.to_string_lossy();
            let (k, v) = kv.split_once('=')?;
            names.iter().any(|n| if cfg!(windows) { k.eq_ignore_ascii_case(n) } else { k == *n }).then(|| PathBuf::from(v))
        })
        .collect()
}

/// agy on this machine (A1, W1, W6): the configured executable, the managed runtime, then `agy` on the
/// base's `PATH`, entry by entry.
fn find(configured: Option<&str>, base: &[(String, String)]) -> anyhow::Result<(String, Option<Held>)> {
    let home = crate::os::home_dir().to_string_lossy().into_owned();
    let cwd = std::env::current_dir().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default();
    let versions = super::agy_install::versions_real().map(|v| v.to_string_lossy().into_owned());
    let f = plan::Find { os: os(), configured, home: &home, env: base, cwd: &cwd, versions: versions.as_deref() };
    let mut held = None;
    let active = || match super::agy_install::managed() {
        Ok(Some(h)) => {
            let exe = h.executable.to_string_lossy().into_owned();
            held = Some(h);
            Some(Ok(exe))
        }
        Ok(None) => None,
        Err(why) => Some(Err(why)),
    };
    match plan::find(&f, active, seen)? {
        plan::Found::Exe(exe) => Ok((exe, held)),
        plan::Found::Release(id) => {
            let h = super::agy_install::release(&id).map_err(anyhow::Error::msg)?;
            Ok((h.executable.to_string_lossy().into_owned(), Some(h)))
        }
    }
}

/// What is at `path`, links followed (A1).
fn seen(path: &str) -> Option<Seen> {
    let meta = std::fs::metadata(path).ok()?;
    let real = std::fs::canonicalize(path).ok().map(|r| r.to_string_lossy().into_owned());
    #[cfg(unix)]
    let (runnable, exec_bits) = {
        use std::os::unix::fs::PermissionsExt as _;
        (rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok(), meta.permissions().mode() & 0o111 != 0)
    };
    #[cfg(not(unix))]
    let (runnable, exec_bits) = (true, true);
    Some(Seen { file: meta.is_file(), runnable, exec_bits, real })
}

/// Antigravity in a microVM of its own (A19): its profile in its person's volume, at the path its
/// image's home has there, laid out private with its chosen sign-in settings (preserving existing
/// enterprise/API-key auth rather than overwriting with personal OAuth), a POSIX browser-capture
/// helper script so OAuth URLs emit `__KILN_ANTIGRAVITY_AUTH_URL__` inside the guest across all
/// host platforms, and the flags and environment from `kiln_ci::agy::launch::microvm`.
pub async fn in_microvm(layout: &super::isolated::home::Layout, args: &mut Vec<String>, env: &mut Vec<(String, String)>) {
    let guest_state = format!("{}/.local/state", layout.guest_home().trim_end_matches('/'));
    let profile = Profile::of(Os::Linux, &format!("{guest_state}/kiln"), ACCOUNT);
    // Outside its volumes is its microVM's scratch, which kiln never makes.
    let in_volume = |guest: &str| layout.host_of(guest).filter(|at| layout.mounts().iter().any(|m| at.starts_with(&m.host)));
    // P1-10: read Antigravity sign-in auth strictly from THIS person's isolated volume state dir,
    // NEVER from the host machine's `agy_account::kept()` (prevents cross-user credential leakage).
    let person_state = in_volume(&guest_state);
    let kept = match person_state {
        Some(state_dir) => crate::rt::blocking(move || super::agy_account::kept_in_state(&state_dir)).await.ok(),
        None => None,
    };
    let kept_auth = kept.as_ref().map_or(Auth::PERSONAL, |k| k.auth());
    let (flags, mut agy_env) = plan::microvm(&profile, env, kept_auth);
    let app_data = profile.app_data(Os::Linux);
    let dirs: Vec<PathBuf> = [profile.dir.as_str(), app_data.as_str()].into_iter().filter_map(in_volume).collect();
    let settings = in_volume(&format!("{app_data}/settings.json"));
    let browser_guest = format!("{}/kiln-agy-browser.sh", profile.dir);
    let browser_host = in_volume(&browser_guest);
    let desired_settings = plan::settings(&kept_auth);
    let is_personal = kept_auth == Auth::PERSONAL;
    let laid = crate::rt::blocking(move || -> anyhow::Result<bool> {
        for dir in &dirs {
            private_dirs(dir)?;
        }
        if let Some(at) = settings {
            let keep_existing = std::fs::read_to_string(&at).ok().is_some_and(|existing| !existing.trim().is_empty() && is_personal);
            if !keep_existing {
                std::fs::write(&at, &desired_settings)?;
            }
        }
        let wrote_browser = if let Some(script) = browser_host {
            // POSIX sh browser helper inside the Linux guest: prints kiln's auth URL marker line
            // to stderr without invoking a real browser, matching `browser_main` across host OSes.
            let body = "#!/bin/sh\nurl=\"${1:-}\"\nesc=$(printf '%s' \"$url\" | sed 's/\\\\/\\\\\\\\/g; s/\"/\\\\\"/g')\nprintf '__KILN_ANTIGRAVITY_AUTH_URL__\"%s\"\\n' \"$esc\" >&2\nexit 0\n";
            std::fs::write(&script, body)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let _ = std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700));
            }
            true
        } else {
            false
        };
        Ok(wrote_browser)
    })
    .await;
    match laid.and_then(|r| r) {
        Ok(true) => {
            // P1-10: invoke via `/bin/sh` with POSIX shlex quoting (matching `kiln_ci::agy::launch::browser`)
            // so Windows hosts (which cannot set Unix +x mode bits on shared files) still execute the helper.
            let browser_cmd = ["/bin/sh", browser_guest.as_str(), "%s"]
                .iter()
                .map(|w| format!("'{}'", w.replace('\'', "'\"'\"'")))
                .collect::<Vec<_>>()
                .join(" ");
            agy_env.retain(|(k, _)| k != "BROWSER");
            agy_env.push(("BROWSER".to_owned(), browser_cmd));
        }
        Ok(false) => {}
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "Antigravity's profile in its person's volume couldn't be laid out");
        }
    }
    args.extend(flags);
    *env = agy_env;
}

/// Stops agy as t3code's spawner does (A59, W7): `kiln_ci::agy::launch::stopping` says how.
pub async fn stop(p: &mut crate::proc::Duplex, why: Stop, within: Duration) {
    if p.host_pid().is_none() {
        p.terminate(within);
        let _ = crate::rt::timeout(within, &mut p.exit).await;
        return;
    }
    match plan::stopping(os(), why) {
        Stopping::Group { kill_after: Some(after), .. } => p.terminate(after),
        Stopping::Group { kill_after: None, wait } => {
            if let Some(pid) = p.host_pid() {
                crate::proc::term_group(pid);
            }
            // Upstream waits for agy's exit, however long (A59). kiln's wait is bounded, so a close agy ignores
            // ends as any other stop that can't be waited for.
            if wait && crate::rt::timeout(within, &mut p.exit).await.is_err() {
                p.terminate(Duration::ZERO);
            }
        }
        Stopping::Tree { wait } => {
            p.terminate(Duration::ZERO);
            if wait {
                let _ = crate::rt::timeout(within, &mut p.exit).await;
            }
        }
        Stopping::Nothing => {}
    }
}

/// `kiln agy-browser <url>`, agy's BROWSER (A9): the marker line with the URL as JSON on stderr, and
/// exit 0 however that write goes, so agy's Python never falls back to a real browser (AUTHSUP:55-59).
pub fn browser_main(url: Option<std::ffi::OsString>) -> std::process::ExitCode {
    let url = url.map(|u| u.to_string_lossy().into_owned()).unwrap_or_default();
    let _ = std::io::stderr().write_all(plan::marker_line(&url).as_bytes());
    std::process::ExitCode::SUCCESS
}

/// `kiln agy-screen`: agy's own interface (`agy`, no arguments) in this terminal, on this machine's
/// Antigravity profile, with the environment a session's agy gets and a run folder of its own
/// (Decisions, `/screen`). Its exit code is agy's.
pub fn screen_main() -> std::process::ExitCode {
    crate::rt::configure(crate::rt::Profile::tool());
    match crate::rt::block_on(screen()) {
        Ok(code) => code,
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "kiln: {e:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn screen() -> anyhow::Result<std::process::ExitCode> {
    let lossy = |s: std::ffi::OsString| s.to_string_lossy().into_owned();
    let base: Vec<(String, String)> = std::env::vars_os().map(|(k, v)| (lossy(k), lossy(v))).collect();
    let cwd = lossy(std::env::current_dir()?.into_os_string());
    let kept = crate::rt::blocking(super::agy_account::kept).await?;
    let (mut agy, run) = prepare(Program::Configured(None), base, cwd, kept, false).await?.screen();
    let status = crate::rt::blocking(move || agy.status()).await;
    run.remove().await;
    let code = status??.code().and_then(|c| u8::try_from(c).ok()).unwrap_or(1);
    Ok(std::process::ExitCode::from(code))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A3, A7: a launch lays the profile out private, its settings rewritten every time, and a run
    /// folder of its own; the link to a person's skills is made only while they have them.
    #[cfg(unix)]
    #[test]
    fn agy_t3code_a3_a7_a8_a_launch_lays_out_a_private_profile() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir()?;
        let state = dir.path().join("state");
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".gemini/config/skills"))?;
        let profile = Profile::of(Os::Linux, &state.to_string_lossy(), ACCOUNT);
        lay_out(&profile, &plan::settings(&Auth::PERSONAL), &home.to_string_lossy())?;
        for d in [&profile.dir, &profile.app_data(Os::Linux), &profile.tmp_root] {
            anyhow::ensure!(std::fs::metadata(d)?.permissions().mode() & 0o777 == 0o700, "{d} isn't its user's alone");
        }
        let settings = Path::new(&profile.app_data(Os::Linux)).join("settings.json");
        anyhow::ensure!(std::fs::read_to_string(&settings)? == "{\"auth\":{\"type\":\"oauth-personal\"}}\n");
        let skills = Path::new(&profile.dir).join("config/skills");
        anyhow::ensure!(std::fs::read_link(&skills)? == home.join(".gemini/config/skills"));
        anyhow::ensure!(std::fs::symlink_metadata(Path::new(&profile.dir).join("AGENTS.md")).is_err(), "a rule file the person hasn't is never linked");
        let run = temp_dir(Path::new(&profile.tmp_root), plan::RUN_PREFIX)?;
        anyhow::ensure!(run.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.len() == 10 && n.starts_with("run-")));
        anyhow::ensure!(std::fs::metadata(&run)?.permissions().mode() & 0o777 == 0o700);
        Ok(())
    }

    /// A6: a start moves aside what no live process runs from, and keeps what one does.
    #[test]
    fn agy_t3code_a6_a_start_retires_only_what_nothing_runs_from() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("ac0a3dfd6ddd");
        std::fs::create_dir_all(root.join("run-live00"))?;
        std::fs::create_dir_all(root.join("run-dead00"))?;
        let old = retire(&root, &[root.join("run-live00")]);
        anyhow::ensure!(root.join("run-live00").is_dir(), "a live agy's folder was moved");
        anyhow::ensure!(!root.join("run-dead00").exists());
        anyhow::ensure!(old.len() == 1 && old.iter().all(|o| o.join("run-dead00").is_dir()), "{old:?}");
        let old = retire(&root, &[]);
        anyhow::ensure!(!root.exists() && old.len() == 2 && old.iter().any(|o| o.join("runtime/run-live00").is_dir()), "{old:?}");
        Ok(())
    }

    #[test]
    fn windows_verbatim_prefixes_are_stripped_and_tmp_root_avoids_slash_tmp() {
        assert_eq!(strip_windows_verbatim(r"\\?\C:\Users\ada\.gemini\config\skills"), r"C:\Users\ada\.gemini\config\skills");
        assert_eq!(strip_windows_verbatim(r"\??\C:\Users\ada\.gemini\config\skills"), r"C:\Users\ada\.gemini\config\skills");
        assert_eq!(strip_windows_verbatim(r"\\?\UNC\server\share\skills"), r"\\server\share\skills");
        assert_eq!(strip_windows_verbatim(r"\\?\unc\server\share"), r"\\server\share");
        assert_eq!(strip_windows_verbatim(r"\??\Unc\server\share\skills"), r"\\server\share\skills");
        assert_eq!(strip_windows_verbatim(r"\\?\é"), "é");
        assert_eq!(strip_windows_verbatim("/home/ada/.gemini/config/skills"), "/home/ada/.gemini/config/skills");
        let root = tmp_root();
        assert!(root.ends_with(Path::new("antigravity").join("tmp")), "{root:?}");
    }

    #[test]
    fn last_program_keeps_valid_custom_path_across_none_and_drops_deleted_paths() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let bin = dir.path().join("agy-custom");
        std::fs::write(&bin, b"")?;
        let path = bin.to_string_lossy().into_owned();
        let prev = LAST_PROGRAM.lock().take();
        record_last_program(Some(&path));
        assert_eq!(last_program().as_deref(), Some(path.as_str()));
        // A later session with `Spec::program == None` or blank must not wipe the recorded custom path.
        record_last_program(None);
        record_last_program(Some("   "));
        assert_eq!(last_program().as_deref(), Some(path.as_str()));
        // Deleting a per-session temp path causes `last_program` to fall back to None.
        std::fs::remove_file(&bin)?;
        assert_eq!(last_program(), None);
        // Bare PATH names remain accepted without a local filesystem existence check.
        record_last_program(Some("agy-alt"));
        assert_eq!(last_program().as_deref(), Some("agy-alt"));
        *LAST_PROGRAM.lock() = prev;
        Ok(())
    }

    /// P1-10: `in_microvm` reads Antigravity auth strictly from the person's isolated volume state
    /// directory (never leaking host auth) and invokes the browser helper via `/bin/sh` so Windows
    /// hosts without Unix `+x` bits still run it inside the Linux guest.
    #[test]
    fn p1_10_microvm_uses_per_person_auth_and_sh_browser_wrapper() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let homes = dir.path().join("homes");
            let layout = crate::harness::isolated::home::Layout::new(
                &homes,
                "user:u-ada",
                "antigravity",
                &["/home/agy".to_owned()],
                &[("HOME".to_owned(), "/home/agy".to_owned())],
            )
            .map_err(anyhow::Error::msg)?;
            let _ = layout.prepare()?;
            let mut args = Vec::new();
            let mut env = Vec::new();
            in_microvm(&layout, &mut args, &mut env).await;
            let browser = env.iter().find(|(k, _)| k == "BROWSER").map(|(_, v)| v.as_str()).unwrap_or_default();
            assert!(browser.starts_with("'/bin/sh' '") && browser.contains("kiln-agy-browser.sh") && browser.ends_with("'%s'"), "{browser}");
            // Must not have injected any host GEMINI_API_KEY for a fresh isolated person volume.
            assert!(!env.iter().any(|(k, _)| k == "GEMINI_API_KEY"), "fresh isolated person must not inherit host API key: {env:?}");
            Ok(())
        })
    }
}
