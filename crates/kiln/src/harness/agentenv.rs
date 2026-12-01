//! A session's environment (docs/agents.md, "Environments"): a person's named set of variables,
//! as the server resolves it for a session's runner ([`Resolved`]), and what a machine's user has,
//! by name alone ([`MachineVar`]). Decided by the user (2026-11-18).
//!
//! The server keeps environments and opens their secrets; the runner reads `machine` variables from
//! its user's environment as the harness starts and layers the whole over the base
//! (`crate::harness::kinds::set_env`). A secret's value is in [`Resolved`] alone, which its
//! `Debug` never shows, and which the runner keeps in memory only (never in its record of sessions,
//! a move or the session's state).

use serde::{Deserialize, Serialize};

mod places;
#[cfg(windows)]
mod windows;

/// What a session's environment starts from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(rename = "AgentenvBase"))]
#[serde(rename_all = "snake_case")]
pub enum Base {
    /// The machine's user's environment (docs/agents.md, "Where a harness is found").
    #[default]
    User,
    /// Only what a harness needs to run (docs/agents.md, "What one is").
    Clean,
}

/// Where a variable's value comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(rename = "AgentenvFrom"))]
#[serde(rename_all = "snake_case")]
pub enum From {
    /// The machine's user's variable `of` (its own name when none), read on the machine.
    Machine,
    /// A value kept as it is, shown to its owner.
    Value,
    /// The owner's own secret (`secrets.mine`), by name.
    Secret,
    /// Taken away from what the base gives.
    Unset,
}

/// One variable of an environment as its owner wrote it: what the server keeps and the UI shows
/// (a secret by its name, never its value).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(rename = "AgentenvVar"))]
pub struct Var {
    pub name: String,
    pub from: From,
    /// `machine`: the machine's variable it takes, when not its own name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub of: Option<String>,
    /// `value`: its value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub value: Option<String>,
    /// `secret`: the owner's secret's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub secret: Option<String>,
}

/// One variable as a session's runner gets it: a secret's value opened.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Set {
    /// The machine's user's variable of this name.
    Machine(String),
    /// This value: a `value` variable's.
    Value(String),
    Unset,
    /// One of its owner's secrets, its value opened (a `secret` variable's): never in a microVM, where a secret is
    /// granted by name alone. Appended last.
    Secret(String),
    /// A broker-leased credential granted by reference to an isolated microVM (P0-2 / Shards D242):
    /// holds only the broker secret reference and allowed provider hostnames, NEVER a plaintext secret.
    /// Appended last (append-only wire format).
    Credential {
        reference: String,
        toward: Vec<String>,
    },
}

impl std::fmt::Debug for Set {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Machine(of) => f.debug_tuple("Machine").field(of).finish(),
            // A secret's value may be one: never written out.
            Self::Value(_) => f.write_str("Value(..)"),
            Self::Unset => f.write_str("Unset"),
            Self::Secret(_) => f.write_str("Secret(..)"),
            Self::Credential { reference, toward } => f.debug_struct("Credential").field("reference", reference).field("toward", toward).finish(),
        }
    }
}

/// A session's environment as its runner gets it (`Spec::agentenv`, `Command::Agentenv`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolved {
    pub id: String,
    pub name: String,
    pub version: u64,
    pub base: Base,
    /// In order: a later one of a name wins.
    pub vars: Vec<(String, Set)>,
}

/// Where a machine's user's variable is set (docs/agents.md, "What a machine's user has").
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(rename = "AgentenvSource"))]
#[serde(rename_all = "snake_case")]
pub enum Source {
    LoginShell,
    Launchd,
    SystemdUser,
    Pam,
    UserRegistry,
    SystemRegistry,
    Runner,
}

/// A variable a machine's user has, by name alone, and where it's set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(rename = "AgentenvMachineVar"))]
pub struct MachineVar {
    pub name: String,
    pub sources: Vec<Source>,
}

/// What the server asks a runner (`ServerMsg::UserEnv`): its user's variables.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ask {}

/// Its answer (`AgentMsg::Answer`): its user's variables, by name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(rename = "AgentenvMachine"))]
pub struct Answer {
    pub vars: Vec<MachineVar>,
}

/// This machine's user's variables, by name, and where each is set ([`read`]; kiln's own, `KILN_*`,
/// left out): never a value.
pub async fn answer(_: Ask) -> Answer {
    let user = refresh_now().await;
    Answer { vars: user.sources.into_iter().map(|(name, sources)| MachineVar { name, sources }).collect() }
}

/// The machine's user's environment as it stands ([`read`]): what base `user` gives a session, and
/// what its `machine` variables are read from, with where each is set. Its values never leave the
/// machine, and nothing writes them out (it has no `Debug`).
#[derive(Clone, Default)]
pub struct UserEnv {
    pub vars: Vec<(String, String)>,
    pub sources: std::collections::BTreeMap<String, Vec<Source>>,
}

/// How long a command that says where variables are set (`launchctl`, `systemctl`) may take.
#[cfg(any(target_os = "macos", target_os = "linux"))]
const PLACE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The machine's user's environment now, as a terminal of theirs would start with it. A runner's
/// service (launchd's, systemd's, OpenRC's, a Windows task) keeps the environment it started with and
/// never reads its user's startup files, so this is read each time a session starts:
///
/// - on Unix, the runner's own, under what each place of this system holds now (Linux: PAM's
///   `pam_env` files where a PAM stack loads it, then the systemd user manager where one answers;
///   macOS: launchd's user domain), under what the login shell's startup files set
///   (`crate::reach::serve::login_env`, asked as `$SHELL -l -i`: bash, zsh, fish or sh alike);
/// - on Windows, the runner's own under the registry's as Windows composes them for a new process
///   (`places::compose_windows`), read now: a variable set in System Properties since the runner
///   started never reached it.
pub async fn read() -> UserEnv {
    let runner: Vec<(String, String)> = std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))).collect();
    #[cfg(windows)]
    let composed = match crate::rt::blocking(windows::registry).await.and_then(|r| r.map_err(anyhow::Error::from)) {
        Ok((system, user)) => places::compose_windows(&runner, &system, &user),
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "the registry's environment couldn't be read: sessions get the runner's");
            places::compose_windows(&runner, &[], &[])
        }
    };
    #[cfg(not(windows))]
    let composed = {
        let (login, unix) = futures::join!(crate::reach::serve::login_env(), unix_places());
        places::compose_unix(&runner, &unix, &login)
    };
    let mut sources = composed.sources;
    sources.retain(|name, _| !kilns(name));
    UserEnv { vars: composed.env.vars.into_iter().filter(|(k, _)| !kilns(k)).collect(), sources }
}

/// launchd's user domain: the variables `launchctl setenv` set for what launchd starts in this user's
/// session, parsed directly from a single `launchctl print` output (its GUI domain, falling back to
/// its user domain only if the GUI domain fails or has no environment block) with zero `launchctl getenv` forks.
#[cfg(target_os = "macos")]
async fn unix_places() -> Vec<(Source, Vec<(String, Option<String>)>)> {
    let uid = nix::unistd::getuid();
    let mut set = Vec::new();
    for domain in [format!("gui/{uid}"), format!("user/{uid}")] {
        let mut cmd = std::process::Command::new("/bin/launchctl");
        cmd.args(["print", &domain]);
        if let Ok(o) = crate::proc::output(cmd, PLACE_TIMEOUT).await
            && o.status.success()
        {
            set = places::launchd_environment(&String::from_utf8_lossy(&o.stdout));
            if !set.is_empty() {
                break;
            }
        }
    }
    vec![(Source::Launchd, set)]
}

/// PAM's files, where a PAM stack of this machine loads `pam_env` (Alpine's logins, without PAM,
/// don't), then the systemd user manager's environment, where one answers (none under OpenRC, in
/// most containers, or in WSL without systemd): `environment.d` and `systemctl --user
/// set-environment` are in it.
#[cfg(target_os = "linux")]
async fn unix_places() -> Vec<(Source, Vec<(String, Option<String>)>)> {
    let pam = crate::rt::blocking(pam_files).await.unwrap_or_default();
    let mut cmd = std::process::Command::new("systemctl");
    cmd.args(["--user", "show-environment"]);
    // A runner that's a system service (OpenRC's, or systemd's with `User=`) has no XDG_RUNTIME_DIR;
    // its user's manager, where one runs, listens in /run/user/<uid> (pam_systemd(8)).
    let runtime = std::path::PathBuf::from(format!("/run/user/{}", nix::unistd::getuid()));
    if std::env::var_os("XDG_RUNTIME_DIR").is_none() && runtime.is_dir() {
        cmd.env("XDG_RUNTIME_DIR", runtime);
    }
    let manager = match crate::proc::output(cmd, PLACE_TIMEOUT).await {
        Ok(o) if o.status.success() => places::systemd_environment(&String::from_utf8_lossy(&o.stdout)),
        _ => Vec::new(),
    };
    vec![(Source::Pam, pam), (Source::SystemdUser, manager)]
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
async fn unix_places() -> Vec<(Source, Vec<(String, Option<String>)>)> {
    Vec::new()
}

/// What pam_env sets, in its order (pam_env(8)): its configuration file, then `/etc/environment`,
/// then the user's `~/.pam_environment` where a stack turns `user_readenv` on; each from the
/// vendor directory where `/etc` has none (`/usr/etc`, openSUSE's). Nothing where no stack in
/// `/etc/pam.d` (or the vendor's `/usr/lib/pam.d`, `/usr/etc/pam.d`) loads it.
#[cfg(target_os = "linux")]
fn pam_files() -> Vec<(String, Option<String>)> {
    let stacks: Vec<String> = ["/etc/pam.d", "/usr/lib/pam.d", "/usr/etc/pam.d"]
        .iter()
        .flat_map(|d| std::fs::read_dir(d).into_iter().flatten().flatten())
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .collect();
    let (used, user_readenv) = places::pam_env_use(stacks.iter().map(String::as_str));
    if !used {
        return Vec::new();
    }
    let first = |paths: &[&str]| paths.iter().find_map(|p| std::fs::read_to_string(p).ok());
    let home = crate::os::home_dir().to_string_lossy().into_owned();
    let shell = nix::unistd::User::from_uid(nix::unistd::getuid()).ok().flatten().map(|u| u.shell.to_string_lossy().into_owned()).unwrap_or_default();
    let mut out: Vec<(String, Option<String>)> = Vec::new();
    if let Some(conf) = first(&["/etc/security/pam_env.conf", "/usr/etc/security/pam_env.conf"]) {
        out.extend(places::pam_conf(&conf, &[], &home, &shell));
    }
    if let Some(env) = first(&["/etc/environment", "/usr/etc/environment"]) {
        out.extend(places::pam_environment(&env));
    }
    if user_readenv && let Ok(own) = std::fs::read_to_string(std::path::Path::new(&home).join(".pam_environment")) {
        let set: Vec<(String, String)> = out.iter().filter_map(|(k, v)| Some((k.clone(), v.clone()?))).collect();
        out.extend(places::pam_conf(&own, &set, &home, &shell));
    }
    out
}

/// Soft freshness window for [`UserEnv`]: within this window, [`refresh`] returns immediately
/// without spawning subprocesses; past it (up to [`USER_ENV_MAX_STALE`]), [`refresh`] returns the
/// cached snapshot immediately and triggers a single-flight asynchronous background refresh.
const USER_ENV_TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// Hard staleness ceiling for [`UserEnv`]: if the cached snapshot is older than this ceiling (or
/// was explicitly invalidated via [`invalidate`]), [`refresh`] awaits a single-flight live refresh
/// rather than serving arbitrarily stale API keys or machine variables.
const USER_ENV_MAX_STALE: std::time::Duration = std::time::Duration::from_secs(300);

struct CachedUserEnv {
    env: UserEnv,
    at: std::time::Instant,
    epoch: u64,
}

/// The user's environment as last read ([`refresh`] / [`refresh_now`]), kept in memory alone.
static SAID: parking_lot::Mutex<Option<Vec<(String, String)>>> = parking_lot::const_mutex(None);
/// Cached [`UserEnv`] snapshot shared across session starts (same pattern as `LOGIN_ENV`).
static CACHE: parking_lot::Mutex<Option<CachedUserEnv>> = parking_lot::const_mutex(None);
static CACHE_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static REFRESHING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Single-flight gate serializing live environment probes so concurrent cold/stale starts share
/// one subprocess pass instead of thundering-herding `launchctl`/`systemctl`/login-shell forks.
static REFRESH_GATE: crate::turn::Gate = crate::turn::Gate::one();

fn store_cache(user: &UserEnv, expected_epoch: u64) {
    let mut cache = CACHE.lock();
    if CACHE_EPOCH.load(std::sync::atomic::Ordering::Acquire) != expected_epoch {
        return;
    }
    *SAID.lock() = Some(user.vars.clone());
    *cache = Some(CachedUserEnv { env: user.clone(), at: std::time::Instant::now(), epoch: expected_epoch });
}

fn spawn_background_refresh() {
    use std::sync::atomic::Ordering;
    if REFRESHING.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err() {
        return;
    }
    struct ResetFlag;
    impl Drop for ResetFlag {
        fn drop(&mut self) {
            REFRESHING.store(false, Ordering::Release);
        }
    }
    drop(crate::rt::spawn(async move {
        let _guard = ResetFlag;
        let _turn = REFRESH_GATE.turn().await;
        let epoch = CACHE_EPOCH.load(Ordering::Acquire);
        let user = read().await;
        store_cache(&user, epoch);
    }));
}

/// Drop the cached [`UserEnv`] snapshot so the next [`refresh`] performs a live read.
pub fn invalidate() {
    let mut cache = CACHE.lock();
    CACHE_EPOCH.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    *SAID.lock() = None;
    *cache = None;
}

/// Force a live [`read`], updating both the cache and [`said`]. Used by [`answer`] and explicit refreshes.
pub async fn refresh_now() -> UserEnv {
    let _turn = REFRESH_GATE.turn().await;
    let epoch = CACHE_EPOCH.load(std::sync::atomic::Ordering::Acquire);
    let user = read().await;
    store_cache(&user, epoch);
    user
}

/// [`read`], cached and refreshed asynchronously in the background after [`USER_ENV_TTL`] up to
/// [`USER_ENV_MAX_STALE`]: returns the cached snapshot in <0.1 ms on session start
/// (`crate::harness::session`), avoiding repeated `launchctl` / `systemctl` / PAM / registry /
/// login-shell probes on every conversation start while enforcing a hard staleness ceiling.
pub async fn refresh() -> UserEnv {
    let epoch = CACHE_EPOCH.load(std::sync::atomic::Ordering::Acquire);
    let hit = {
        let guard = CACHE.lock();
        guard.as_ref().filter(|c| c.epoch == epoch).and_then(|c| {
            let age = c.at.elapsed();
            (age < USER_ENV_MAX_STALE).then(|| (c.env.clone(), age >= USER_ENV_TTL))
        })
    };
    if let Some((env, stale)) = hit {
        if stale {
            spawn_background_refresh();
        }
        return env;
    }
    let _turn = REFRESH_GATE.turn().await;
    let epoch = CACHE_EPOCH.load(std::sync::atomic::Ordering::Acquire);
    {
        let guard = CACHE.lock();
        if let Some(c) = guard.as_ref()
            && c.epoch == epoch
            && c.at.elapsed() < USER_ENV_TTL
        {
            return c.env.clone();
        }
    }
    let user = read().await;
    store_cache(&user, epoch);
    user
}

/// The user's environment as [`refresh`] read it last, without reading it again: before it ever did,
/// what the login shell said, else the runner's own.
pub fn said() -> Vec<(String, String)> {
    SAID.lock().clone().or_else(crate::reach::serve::login_said).unwrap_or_else(|| std::env::vars().collect())
}

/// Whether `name` is one of kiln's own variables (`KILN_*`), which come from kiln alone (docs/agents.md,
/// "Where they apply"); on Windows whatever its case, as Windows reads names.
fn kilns(name: &str) -> bool {
    if cfg!(windows) { name.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("KILN_")) } else { name.starts_with("KILN_") }
}

/// Whether two names are one variable's: on Windows whatever their case.
fn same_name(a: &str, b: &str) -> bool {
    if cfg!(windows) { a.eq_ignore_ascii_case(b) } else { a == b }
}

/// `user`'s value of `name` (its last).
fn lookup<'a>(user: &'a [(String, String)], name: &str) -> Option<&'a str> {
    user.iter().rev().find(|(k, _)| same_name(k, name)).map(|(_, v)| v.as_str())
}

/// What `env`'s variables make of a session's environment, in order (a later one of a name wins): a
/// name set to a value, or taken away (`None`): an `unset` one, and a `machine` one whose variable
/// the machine's user (`user`, [`said`]) hasn't, which is left unset rather than given another
/// value of that name ([`missing`] says which). kiln's own (`KILN_*`) are never set from here.
pub fn layer(env: &Resolved, user: &[(String, String)]) -> Vec<(String, Option<String>)> {
    env.vars
        .iter()
        .filter(|(k, _)| !kilns(k))
        .map(|(k, set)| {
            let v = match set {
                Set::Value(v) | Set::Secret(v) => Some(v.clone()),
                Set::Machine(of) => lookup(user, of).map(str::to_owned),
                Set::Unset | Set::Credential { .. } => None,
            };
            (k.clone(), v)
        })
        .collect()
}

/// Effective broker-leased credentials in `env` (`Set::Credential`), honoring variable ordering so a
/// later override (`Value`, `Machine`, `Unset`, or another `Credential`) wins. Never returns kiln's own vars.
pub fn credentials(env: &Resolved) -> Vec<(String, String, Vec<String>)> {
    let mut active: Vec<(String, String, Vec<String>)> = Vec::new();
    for (k, set) in &env.vars {
        if kilns(k) {
            continue;
        }
        active.retain(|(name, _, _)| !same_name(name, k));
        if let Set::Credential { reference, toward } = set {
            active.push((k.clone(), reference.clone(), toward.clone()));
        }
    }
    active
}

/// The refusal's code where a microVM's environment has a secret (docs/agents.md, "Operations").
pub const SECRET_IN_MICROVM: &str = "agentenv_secret_in_microvm";

/// `env`'s `secret` variables, by name: none goes into a microVM, where a secret is granted by name,
/// never by value (docs/agents.md, "Where they apply"). The server refuses them there first; its
/// runner refuses them again, as every check is made where a session is set up and where it runs.
pub fn secrets(env: &Resolved) -> Vec<&str> {
    env.vars.iter().filter(|(_, set)| matches!(set, Set::Secret(_))).map(|(k, _)| k.as_str()).collect()
}

/// `env`'s `machine` variables the machine's user (`user`) hasn't: each its name, and the machine's
/// variable it takes.
pub fn missing(env: &Resolved, user: &[(String, String)]) -> Vec<(String, String)> {
    env.vars.iter().filter_map(|(k, set)| match set {
        Set::Machine(of) if lookup(user, of).is_none() && !kilns(k) => Some((k.clone(), of.clone())),
        _ => None,
    }).collect()
}

/// What base `clean` keeps of the user's environment (docs/agents.md, "What one is"): only what a
/// harness needs to run, from the user's own values.
///
/// - Everywhere, its locale and time zone: `LANG`, `LC_ALL` and each `LC_*` category, and `TZ`
///   (POSIX.1-2017, XBD §8.2, §8.3; glibc's further `LC_*` categories, locale(7)).
/// - On Unix, its home, user, shell, search path and temporary folder: `HOME`, `LOGNAME`, `PATH`,
///   `SHELL`, `TMPDIR` (XBD §8.3), and `USER`, which BSD's and Linux's logins set beside `LOGNAME`
///   (environ(7)). macOS's `TMPDIR` is the user's own folder, which launchd sets.
/// - On Windows, its home (`USERPROFILE`, `HOMEDRIVE`, `HOMEPATH`), user (`USERNAME`, `USERDOMAIN`),
///   shell (`ComSpec`), search path (`Path`, `PATHEXT`), temporary folder (`TMP`, `TEMP`, which
///   `GetTempPath2W` reads in that order), and what Windows' own libraries and programs look for:
///   `SystemRoot` (without which "a side-by-side assembly" won't run, Python's `subprocess.Popen`
///   docs), `SystemDrive`, `windir`, `APPDATA`, `LOCALAPPDATA`, `ProgramData` and `ProgramFiles`
///   (Microsoft Learn, "Recognized environment variables"). Windows keeps its locale and time zone as
///   settings, not variables.
#[cfg(not(windows))]
const CLEAN: &[&str] = &["HOME", "USER", "LOGNAME", "SHELL", "PATH", "TMPDIR", "TZ", "LANG"];
#[cfg(windows)]
const CLEAN: &[&str] = &[
    "USERPROFILE", "HOMEDRIVE", "HOMEPATH", "USERNAME", "USERDOMAIN", "ComSpec", "Path", "PATHEXT", "TMP", "TEMP", "SystemRoot", "SystemDrive", "windir", "APPDATA",
    "LOCALAPPDATA", "ProgramData", "ProgramFiles", "TZ", "LANG",
];

/// [`CLEAN`]'s variables of `user`.
pub fn clean(user: &[(String, String)]) -> Vec<(String, String)> {
    user.iter().filter(|(k, _)| k.starts_with("LC_") || CLEAN.iter().any(|c| same_name(c, k))).cloned().collect()
}

/// Whether `name` is a variable's name an environment may hold: a portable one
/// (`[A-Za-z_][A-Za-z0-9_]*`, POSIX.1-2017 XBD 8.1's portable set, which Windows takes too).
pub fn valid_name(name: &str) -> bool {
    let mut cs = name.chars();
    cs.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && cs.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_variables_name_is_a_portable_one() {
        for ok in ["ANTHROPIC_API_KEY", "_x", "a1"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in ["", "1A", "A-B", "A B", "A=B", "É"] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    fn user() -> Vec<(String, String)> {
        [("HOME", "/home/u"), ("WORK_KEY", "fake-work"), ("SHELL", "/bin/zsh"), ("LC_TIME", "C"), ("EDITOR", "vi"), ("PATH", "/usr/bin")].iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
    }

    fn env(vars: Vec<(&str, Set)>) -> Resolved {
        Resolved { id: "e".into(), name: "work".into(), version: 3, base: Base::User, vars: vars.into_iter().map(|(k, v)| (k.to_owned(), v)).collect() }
    }

    /// Its variables in order, a later one of a name winning: a value as it is, a `machine` one read
    /// from the user's, an `unset` one and a `machine` one the user hasn't taken away, kiln's own never.
    #[test]
    fn an_environments_variables_layer_in_order_from_the_users() {
        let e = env(vec![
            ("ANTHROPIC_API_KEY", Set::Machine("WORK_KEY".into())),
            ("EDITOR", Set::Unset),
            ("A", Set::Value("1".into())),
            ("A", Set::Value("2".into())),
            ("GONE", Set::Machine("NOT_ON_THIS_MACHINE".into())),
            ("KILN_DATA_DIR", Set::Value("/production".into())),
        ]);
        let got = layer(&e, &user());
        assert_eq!(
            got,
            vec![("ANTHROPIC_API_KEY".into(), Some("fake-work".into())), ("EDITOR".into(), None), ("A".into(), Some("1".into())), ("A".into(), Some("2".into())), ("GONE".into(), None)]
        );
        assert_eq!(missing(&e, &user()), vec![("GONE".to_owned(), "NOT_ON_THIS_MACHINE".to_owned())]);
    }

    /// Base `clean`: the user's home, shell, search path and locale, and nothing else of theirs.
    #[cfg(not(windows))]
    #[test]
    fn a_clean_base_keeps_only_what_a_harness_needs() {
        let kept: Vec<String> = clean(&user()).into_iter().map(|(k, _)| k).collect();
        assert_eq!(kept, ["HOME", "SHELL", "LC_TIME", "PATH"]);
    }

    #[test]
    fn a_resolved_values_debug_never_shows_it() {
        let r = Resolved { id: "e".into(), name: "n".into(), version: 1, base: Base::User, vars: vec![("K".into(), Set::Value("sk-ant-secret".into())), ("S".into(), Set::Secret("sk-ant-other".into())), ("M".into(), Set::Machine("HOME".into()))] };
        let shown = format!("{r:?}");
        assert!(!shown.contains("sk-ant-secret") && !shown.contains("sk-ant-other") && shown.contains("Secret(..)"), "{shown}");
        assert!(shown.contains("HOME"), "{shown}");
    }

    #[test]
    fn start_latency_user_env_cache_returns_immediately_and_honors_invalidation() -> anyhow::Result<()> {
        invalidate();
        let epoch = CACHE_EPOCH.load(std::sync::atomic::Ordering::Acquire);
        let seeded = UserEnv {
            vars: vec![("CACHED_KEY".into(), "cached-val".into())],
            sources: std::collections::BTreeMap::from([("CACHED_KEY".into(), vec![Source::Runner])]),
        };
        store_cache(&seeded, epoch);
        let (got, elapsed) = crate::rt::block_on(async {
            let started = std::time::Instant::now();
            let got = refresh().await;
            Ok((got, started.elapsed()))
        })?;
        assert_eq!(got.vars, seeded.vars);
        assert!(elapsed < std::time::Duration::from_millis(50), "cached refresh must not spawn subprocesses: {elapsed:?}");
        assert_eq!(said(), seeded.vars);
        invalidate();
        assert!(CACHE.lock().is_none());
        Ok(())
    }
}

/// Live, on the machine it runs on: a variable set where this system keeps its user's environment
/// is said by [`answer`] with where it's set, and reaches a session through a `machine` variable;
/// taken away, it's gone. Run by hand on each system (`--ignored`): it changes the user's
/// environment for a moment, under a name of its own, and puts it back however it ends.
#[cfg(test)]
mod live {
    use super::*;

    /// Where this system lets a test set a user variable, how, and how to take it away.
    struct Place {
        source: Source,
        set: Box<dyn Fn(&str, &str) -> anyhow::Result<()> + Send + Sync>,
        unset: Box<dyn Fn(&str) -> anyhow::Result<()> + Send + Sync>,
        /// What a session's variable reads, set to `value` there (Windows expands `%VAR%`).
        reads: Box<dyn Fn(&str) -> String + Send + Sync>,
    }

    fn run(program: &str, args: &[&str]) -> anyhow::Result<()> {
        let mut cmd = std::process::Command::new(program);
        cmd.args(args);
        // As `unix_places` reaches the user manager from a runner without XDG_RUNTIME_DIR.
        #[cfg(target_os = "linux")]
        if std::env::var_os("XDG_RUNTIME_DIR").is_none() {
            cmd.env("XDG_RUNTIME_DIR", format!("/run/user/{}", nix::unistd::getuid()));
        }
        let o = cmd.output()?;
        anyhow::ensure!(o.status.success(), "{program} {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn places() -> Vec<Place> {
        vec![Place {
            source: Source::Launchd,
            set: Box::new(|k, v| run("/bin/launchctl", &["setenv", k, v])),
            unset: Box::new(|k| run("/bin/launchctl", &["unsetenv", k])),
            reads: Box::new(str::to_owned),
        }]
    }

    #[cfg(target_os = "linux")]
    fn places() -> Vec<Place> {
        let mut out = Vec::new();
        // The systemd user manager, where one answers.
        if run("systemctl", &["--user", "show-environment"]).is_ok() {
            out.push(Place {
                source: Source::SystemdUser,
                set: Box::new(|k, v| run("systemctl", &["--user", "set-environment", &format!("{k}={v}")])),
                unset: Box::new(|k| run("systemctl", &["--user", "unset-environment", k])),
                reads: Box::new(str::to_owned),
            });
        }
        // PAM's /etc/environment, where a stack loads pam_env and this user may write it (root in a
        // distribution's container): a line added, then the file as it was.
        let stacks: Vec<String> = ["/etc/pam.d", "/usr/lib/pam.d", "/usr/etc/pam.d"].iter().flat_map(|d| std::fs::read_dir(d).into_iter().flatten().flatten()).filter_map(|e| std::fs::read_to_string(e.path()).ok()).collect();
        let writable = std::fs::OpenOptions::new().append(true).create(true).open("/etc/environment").is_ok();
        if places::pam_env_use(stacks.iter().map(String::as_str)).0 && writable {
            let was = std::fs::read_to_string("/etc/environment").unwrap_or_default();
            let back = was.clone();
            out.push(Place {
                source: Source::Pam,
                set: Box::new(move |k, v| Ok(std::fs::write("/etc/environment", format!("{was}{}{k}={v}\n", if was.is_empty() || was.ends_with('\n') { "" } else { "\n" }))?)),
                unset: Box::new(move |_| Ok(std::fs::write("/etc/environment", &back)?)),
                reads: Box::new(str::to_owned),
            });
        }
        out
    }

    #[cfg(windows)]
    fn places() -> Vec<Place> {
        vec![Place {
            source: Source::UserRegistry,
            set: Box::new(|k, v| run("reg", &["add", r"HKCU\Environment", "/v", k, "/t", "REG_EXPAND_SZ", "/d", v, "/f"])),
            unset: Box::new(|k| run("reg", &["delete", r"HKCU\Environment", "/v", k, "/f"])),
            reads: Box::new(|v| v.replace("%SystemRoot%", &std::env::var("SystemRoot").unwrap_or_default())),
        }]
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    fn places() -> Vec<Place> {
        Vec::new()
    }

    /// Takes the variable away however the test ends.
    struct Unset<'a>(&'a Place, &'a str);
    impl Drop for Unset<'_> {
        fn drop(&mut self) {
            let _ = (self.0.unset)(self.1);
        }
    }

    #[test]
    #[ignore = "changes this machine's user environment for a moment"]
    fn live_a_variable_set_where_the_system_keeps_it_reaches_a_session() -> anyhow::Result<()> {
        let places = places();
        crate::rt::block_on(async move {
            let said = answer(Ask {}).await;
            let sources: std::collections::BTreeSet<Source> = said.vars.iter().flat_map(|v| v.sources.iter().copied()).collect();
            println!("LIVE {} {}: {} variables, sources {sources:?}; places to set: {:?}", std::env::consts::OS, std::env::consts::ARCH, said.vars.len(), places.iter().map(|p| p.source).collect::<Vec<_>>());
            anyhow::ensure!(sources.contains(&Source::Runner), "the runner's own are always said");
            anyhow::ensure!(said.vars.iter().all(|v| !v.name.starts_with("KILN_")), "kiln's own are never said");
            for place in &places {
                let name = format!("AGENTENV_LIVE_{}", std::process::id());
                let value = if cfg!(windows) { r"%SystemRoot%\agentenv-live".to_owned() } else { "agentenv-live".to_owned() };
                (place.set)(&name, &value)?;
                let guard = Unset(place, &name);
                let said = answer(Ask {}).await;
                let found = said.vars.iter().find(|v| v.name == name).map(|v| v.sources.clone());
                anyhow::ensure!(found.as_ref().is_some_and(|s| s.contains(&place.source)), "{:?}: {name} said as {found:?}", place.source);
                let env = Resolved { id: "e".into(), name: "live".into(), version: 1, base: Base::User, vars: vec![("PROBE".into(), Set::Machine(name.clone()))] };
                let got = layer(&env, &said_now());
                anyhow::ensure!(got == vec![("PROBE".to_owned(), Some((place.reads)(&value)))], "{:?}: a session reads {got:?}", place.source);
                drop(guard);
                let after = answer(Ask {}).await;
                anyhow::ensure!(after.vars.iter().all(|v| v.name != name), "{:?}: {name} still said once taken away", place.source);
                println!("LIVE {:?}: set, said, resolved, taken away", place.source);
            }
            Ok(())
        })
    }

    /// What [`refresh`] read last ([`said`]).
    fn said_now() -> Vec<(String, String)> {
        said()
    }
}
