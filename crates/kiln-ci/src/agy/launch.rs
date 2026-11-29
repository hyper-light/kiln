//! One agy process's launch and the private profile it runs on (A1-A9, A59, W1-W7), as t3code's
//! driver makes them: what to run and with what environment, the profile's settings, links and
//! copies, the BROWSER helper and its preflight, where agy is found, and how it is stopped. The
//! kiln crate does the disk and the processes; every fact it reads is passed in.

use std::time::Duration;

use super::{Method, Os, Profile};

/// agy's own folder in the profile: `--app-data-dir`, which agy joins beneath `--gemini-dir`
/// even when it is absolute (A2; AUTHSUP:560-562).
pub const APP_DATA: &str = "antigravity-acp";

/// The variables taken out of agy's environment, whatever their case (A4; AUTHSUP:62-82, 209-212).
pub const REMOVED: [&str; 18] = [
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_LOCATION",
    "GOOGLE_CLOUD_QUOTA_PROJECT",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "GCLOUD_PROJECT",
    "CLOUDSDK_CORE_PROJECT",
    "AGY_ACP_CCPA_PROJECT",
    "AGY_ACP_ENABLE_OAUTH",
    "GEMINI_HOME",
    "AGY_ACP_FORCE_FILE_STORAGE",
    "AGY_CLI_DISABLE_AUTO_UPDATE",
    "BROWSER",
    "PYTHONUNBUFFERED",
    "ELECTRON_RUN_AS_NODE",
    "CHROME_CRASHPAD_PIPE_NAME",
];

/// A Google account's `SSH_CONNECTION` when its base has none: agy 1.5 then keeps the sign-in in a
/// file in the profile, not in one keyring entry every profile shares (A5; AUTHSUP:230-234).
pub const LOOPBACK_SSH: &str = "127.0.0.1 0 127.0.0.1 0";

/// The CA bundles Linux takes the first of, after an absolute `NIX_SSL_CERT_FILE` (A5; AUTHSUP:448-454).
pub const CA_BUNDLES: [&str; 4] = ["/etc/ssl/certs/ca-bundle.crt", "/etc/ssl/certs/ca-certificates.crt", "/etc/pki/tls/certs/ca-bundle.crt", "/etc/ssl/cert.pem"];

/// How an account signs in, as agy's environment and `settings.json` take it (A5, A7). An empty
/// string is unset, as in upstream's configuration (AUTHSUP:94-99).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Auth<'a> {
    pub method: Method,
    /// `gemini-api-key`'s or `agent-platform`'s key. It reaches agy through its environment alone.
    pub key: &'a str,
    pub project: &'a str,
    pub location: &'a str,
}

impl Auth<'static> {
    /// Upstream's default: a Google account (AUTHSUP:101-106).
    pub const PERSONAL: Auth<'static> = Auth { method: Method::OauthPersonal, key: "", project: "", location: "" };
}

impl Auth<'_> {
    /// Why this sign-in can't start agy, checked before every launch (AUTHSUP:125-140; DRV:236-242).
    pub fn issue(&self) -> Option<&'static str> {
        let gcp = !self.project.is_empty() && !self.location.is_empty();
        match self.method {
            Method::OauthPersonal => None,
            Method::OauthBusiness => (!gcp).then_some("Gemini Enterprise needs a GCP project and location in kiln's Antigravity sign-in."),
            Method::GeminiApiKey => self.key.is_empty().then_some("Enter a Gemini API key in kiln's Antigravity sign-in."),
            Method::AgentPlatform => (self.key.is_empty() && !gcp).then_some("Agent Platform needs an API key, or a GCP project and location, in kiln's Antigravity sign-in."),
        }
    }
}

/// `<profile>/antigravity-acp/settings.json`, rewritten on every launch: the method, so a native
/// logout clears only its credentials, and the GCP pair where set. Never a key (A7; AUTHSUP:142-155).
pub fn settings(auth: &Auth<'_>) -> String {
    let gcp: Vec<String> = [("project", auth.project), ("location", auth.location)].into_iter().filter(|(_, v)| !v.is_empty()).map(|(k, v)| format!("\"{k}\":{}", json(v))).collect();
    let gcp = if gcp.is_empty() { String::new() } else { format!(",\"gcp\":{{{}}}", gcp.join(",")) };
    format!("{{\"auth\":{{\"type\":{}}}{gcp}}}\n", json(auth.method.id()))
}

/// A JSON string, escaped as `JSON.stringify` escapes one.
fn json(s: &str) -> String {
    serde_json::Value::String(s.to_owned()).to_string()
}

/// One agy process, as kiln starts it. Every input is passed in.
#[derive(Debug, Clone, Copy)]
pub struct Launch<'a> {
    pub os: Os,
    /// agy as found (A1), spawned by that path and never its realpath.
    pub exe: &'a str,
    pub profile: &'a Profile,
    /// Its temp folder: the process's own run folder (A6), or the runtime temp root for the preflight.
    pub temp: &'a str,
    /// The workspace for a conversation, a new temp folder for a helper (A2).
    pub cwd: &'a str,
    /// What its environment is made from: kiln's environment for the session, its own variables included (A5).
    pub base: &'a [(String, String)],
    pub auth: Auth<'a>,
    /// [`Browser::command`] (A9).
    pub browser: &'a str,
    /// [`ca_bundle`]'s choice (A5).
    pub ca_bundle: Option<&'a str>,
    /// A Google sign-in's `--login` process (A26).
    pub login: bool,
}

/// What to spawn for a [`Launch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub program: String,
    pub args: Vec<String>,
    /// The arguments go into the Windows command line as they are, as cmd.exe's do (W1).
    pub verbatim: bool,
    pub cwd: String,
    /// The whole environment: nothing else is inherited, as upstream's `extendEnv: false` (AUTHSUP:571).
    pub env: Vec<(String, String)>,
}

/// agy's environment: the base without A4's variables, then A5's, with W2's temp variables on
/// Windows (AUTHSUP:202-245). The base's own `SSL_CERT_*` and `SSH_CONNECTION` are read as upstream
/// reads them, by exact name, case-blind on Windows.
pub fn env(l: &Launch<'_>) -> Vec<(String, String)> {
    environment(l, Some(l.browser), Some(l.temp))
}

/// [`env`], its BROWSER and temp folder where given.
fn environment(l: &Launch<'_>, browser: Option<&str>, temp: Option<&str>) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = l.base.iter().filter(|(k, _)| !REMOVED.contains(&k.to_uppercase().as_str())).cloned().collect();
    let os = l.os;
    let mut put = |k: &str, v: &str| set(os, &mut env, k, v);
    match l.auth.method {
        Method::GeminiApiKey if !l.auth.key.is_empty() => put("GEMINI_API_KEY", l.auth.key),
        Method::AgentPlatform if !l.auth.key.is_empty() => put("GOOGLE_API_KEY", l.auth.key),
        _ => {}
    }
    if let Some(ca) = l.ca_bundle
        && get(os, l.base, "SSL_CERT_FILE").is_none()
        && get(os, l.base, "SSL_CERT_DIR").is_none()
    {
        put("SSL_CERT_FILE", ca);
    }
    if l.auth.method == Method::OauthPersonal {
        put("SSH_CONNECTION", get(os, l.base, "SSH_CONNECTION").filter(|v| !v.is_empty()).unwrap_or(LOOPBACK_SSH));
    }
    put("GEMINI_HOME", &l.profile.dir);
    put("AGY_ACP_FORCE_FILE_STORAGE", "1");
    // agy's troubleshooting docs specify `"true"`; the interactive CLI keeps self-updating with `"1"`
    // (AUTHSUP:237-238).
    put("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
    if let Some(browser) = browser {
        put("BROWSER", browser);
    }
    put("PYTHONUNBUFFERED", "1");
    put("ELECTRON_RUN_AS_NODE", "1");
    match temp {
        Some(temp) if os == Os::Windows => {
            put("TEMP", temp);
            put("TMP", temp);
        }
        Some(temp) => put("TMPDIR", temp),
        None => {}
    }
    env
}

/// What agy in a microVM of its own gets of a launch (A19): its profile's flags past `agy acp`, and
/// A4's and A5's environment over `base`, without what needs this machine. No BROWSER, whose helper
/// is this machine's kiln and whose preflight runs here; no run folder, a microVM's `/tmp` being its
/// run's own scratch; no CA bundle, this machine seeing none of the microVM's files.
pub fn microvm(profile: &Profile, base: &[(String, String)], auth: Auth<'_>) -> (Vec<String>, Vec<(String, String)>) {
    let flags = ["--gemini-dir", profile.dir.as_str(), "--app-data-dir", APP_DATA].map(str::to_owned).to_vec();
    let launch = Launch { os: Os::Linux, exe: "", profile, temp: "", cwd: "", base, auth, browser: "", ca_bundle: None, login: false };
    (flags, environment(&launch, None, None))
}

/// What to spawn: `agy acp --gemini-dir <profile> --app-data-dir antigravity-acp` in the launch's
/// folder (A2; AUTHSUP:546-573). A Google sign-in appends `--login`, drops `DISPLAY` and
/// `WAYLAND_DISPLAY`, and runs with no shell (DRV:440-453). Otherwise an `agy.cmd` or `agy.bat`
/// runs through cmd.exe on one escaped line, as Node's `shell: true` runs it (W1; shell.ts:1201-1216).
pub fn plan(l: &Launch<'_>) -> Plan {
    let mut args: Vec<String> = ["acp", "--gemini-dir", l.profile.dir.as_str(), "--app-data-dir", APP_DATA].map(str::to_owned).to_vec();
    let mut env = env(l);
    let cwd = l.cwd.to_owned();
    if l.login {
        args.push("--login".to_owned());
        env.retain(|(k, _)| k != "DISPLAY" && k != "WAYLAND_DISPLAY");
        return Plan { program: l.exe.to_owned(), args, verbatim: false, cwd, env };
    }
    if l.os == Os::Windows && matches!(extension(l.exe).to_ascii_lowercase().as_str(), ".cmd" | ".bat") {
        let words: Vec<&str> = std::iter::once(l.exe).chain(args.iter().map(String::as_str)).collect();
        let line = cmd_line(&words);
        // Node's shell is its own `comspec` (`child_process` normalizeSpawnArguments).
        let shell = get(Os::Windows, l.base, "COMSPEC").filter(|s| !s.is_empty()).unwrap_or("cmd.exe");
        let base = shell.to_ascii_lowercase();
        let is_cmd = matches!(base.rsplit('\\').next(), Some("cmd" | "cmd.exe"));
        let (args, verbatim) = if is_cmd { (vec!["/d".to_owned(), "/s".to_owned(), "/c".to_owned(), format!("\"{line}\"")], true) } else { (vec!["-c".to_owned(), line], false) };
        return Plan { program: shell.to_owned(), args, verbatim, cwd, env };
    }
    Plan { program: l.exe.to_owned(), args, verbatim: false, cwd, env }
}

/// `words` as one cmd.exe line, each escaped for cmd.exe and for `CommandLineToArgvW`
/// (`escapeWindowsShellArg`, shell.ts:57-66).
pub fn cmd_line(words: &[&str]) -> String {
    words.iter().map(|w| cmd_word(w)).collect::<Vec<_>>().join(" ")
}

fn cmd_word(word: &str) -> String {
    let mut quoted = String::from("\"");
    let mut slashes = 0usize;
    for c in word.chars() {
        match c {
            '\\' => slashes += 1,
            '"' => {
                quoted.push_str(&"\\".repeat(slashes * 2));
                quoted.push_str("\\\"");
                slashes = 0;
            }
            _ => {
                quoted.push_str(&"\\".repeat(slashes));
                quoted.push(c);
                slashes = 0;
            }
        }
    }
    quoted.push_str(&"\\".repeat(slashes * 2));
    quoted.push('"');
    let mut out = String::with_capacity(quoted.len() * 2);
    for c in quoted.chars() {
        if "()][%!^\"`<>&|;, *?".contains(c) {
            out.push('^');
        }
        out.push(c);
    }
    out
}

/// The last value of `name` in `env`: case-blind on Windows, which reads names so (W6).
fn get<'e>(os: Os, env: &'e [(String, String)], name: &str) -> Option<&'e str> {
    env.iter().rev().find(|(k, _)| same_name(os, k, name)).map(|(_, v)| v.as_str())
}

fn same_name(os: Os, a: &str, b: &str) -> bool {
    if os == Os::Windows { a.eq_ignore_ascii_case(b) } else { a == b }
}

/// Sets `name` where its first spelling stood, or at the end, leaving no other spelling of it.
fn set(os: Os, env: &mut Vec<(String, String)>, name: &str, value: &str) {
    let at = env.iter().position(|(k, _)| same_name(os, k, name)).unwrap_or(env.len());
    env.retain(|(k, _)| !same_name(os, k, name));
    env.insert(at.min(env.len()), (name.to_owned(), value.to_owned()));
}

/// On Linux, the first CA bundle that exists of an absolute `NIX_SSL_CERT_FILE` and
/// [`CA_BUNDLES`]; [`env`] sets it unless the base names its own (A5; AUTHSUP:444-464).
pub fn ca_bundle(os: Os, base: &[(String, String)], exists: impl Fn(&str) -> bool) -> Option<String> {
    if os != Os::Linux {
        return None;
    }
    let nix = get(os, base, "NIX_SSL_CERT_FILE");
    nix.into_iter().chain(CA_BUNDLES).find(|c| c.starts_with('/') && exists(c)).map(str::to_owned)
}

// ------------------------------------------------------------------------------------- BROWSER

/// The line kiln's BROWSER helper writes to stderr before the URL's JSON (A9). Upstream's is
/// `__T3_ANTIGRAVITY_AUTH_URL__` (AUTHSUP:29).
pub const BROWSER_MARKER: &str = "__KILN_ANTIGRAVITY_AUTH_URL__";

/// What the preflight opens (A9). Upstream's is `https://example.invalid/t3-antigravity-browser-preflight` (AUTHSUP:60).
pub const PREFLIGHT_URL: &str = "https://example.invalid/kiln-antigravity-browser-preflight";

/// kiln's hidden subcommand that is agy's browser: `kiln agy-browser <url>`.
pub const BROWSER_ARG: &str = "agy-browser";

/// The preflight's arguments to the helper, run with agy's environment and no shell (AUTHSUP:476-482).
pub const PREFLIGHT_ARGS: [&str; 2] = [BROWSER_ARG, PREFLIGHT_URL];

/// The most the preflight reads of the helper's stdout and stderr each (AUTHSUP:485-486).
pub const PREFLIGHT_MAX: usize = 4_096;

/// How long the preflight waits for the helper (AUTHSUP:502-506).
pub const PREFLIGHT_WITHIN: Duration = Duration::from_secs(30);

/// agy's BROWSER: kiln's helper as one POSIX-quoted command line Python's `webbrowser` splits, and
/// the helper's path as both BROWSER and the preflight run it, with `/` for `\` on Windows (A9;
/// AUTHSUP:198-200, 425-428).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Browser {
    pub command: String,
    pub helper: String,
}

/// A helper path BROWSER can't carry: Python splits BROWSER on the path-list separator before it
/// reads quotes (AUTHSUP:55, 429-439).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refused;

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("kiln's path cannot be used to suppress Antigravity browser launches.")
    }
}

impl std::error::Error for Refused {}

/// [`Browser`] for kiln at `kiln`, or refused for a delimiter, CR, LF, NUL or `%s` (AUTHSUP:425-439).
pub fn browser(os: Os, kiln: &str) -> Result<Browser, Refused> {
    let helper = if os == Os::Windows { kiln.replace('\\', "/") } else { kiln.to_owned() };
    let command = [helper.as_str(), BROWSER_ARG, "%s"].iter().map(|w| format!("'{}'", w.replace('\'', "'\"'\"'"))).collect::<Vec<_>>().join(" ");
    if command.contains(os.list_sep()) || helper.contains(['\r', '\n', '\0']) || helper.contains("%s") {
        return Err(Refused);
    }
    Ok(Browser { command, helper })
}

/// What the helper writes to stderr for `url`: the marker, the URL as JSON, a newline (AUTHSUP:56-59).
pub fn marker_line(url: &str) -> String {
    format!("{BROWSER_MARKER}{}\n", json(url))
}

/// The preflight passed: exit 0, nothing on stdout, and exactly the marker line on stderr, each
/// within [`PREFLIGHT_MAX`] (AUTHSUP:491-499). `exit` is none for a signal.
pub fn preflight_passed(exit: Option<i32>, stdout: &[u8], stderr: &[u8]) -> bool {
    exit == Some(0) && stdout.is_empty() && stderr.len() <= PREFLIGHT_MAX && stderr == marker_line(PREFLIGHT_URL).as_bytes()
}

// ----------------------------------------------------------------------------- links and copies

/// The person's agy home: `HOME` on Linux and macOS, `USERPROFILE` then `HOMEDRIVE` plus `HOMEPATH`
/// on Windows, else the OS's home folder, as Python's `expanduser` reads it (W5; AntigravitySkills.ts:10-24).
pub fn home(os: Os, env: &[(String, String)], os_home: &str) -> String {
    let given = |name: &str| get(os, env, name).filter(|v| !v.is_empty());
    let home = match os {
        Os::Windows => given("USERPROFILE").map(str::to_owned).or_else(|| Some(format!("{}{}", given("HOMEDRIVE")?, given("HOMEPATH")?))),
        Os::Linux | Os::Macos => given("HOME").map(str::to_owned),
    };
    home.unwrap_or_else(|| os_home.to_owned())
}

/// The person's rule files under `~/.gemini`, linked into the profile, or copied on Windows (A8, W4).
const RULE_FILES: [&[&str]; 3] = [&["AGENTS.md"], &["GEMINI.md"], &["config", "skills.json"]];

/// The person's skill folders under `~/.gemini`, linked into the profile (A8; AntigravitySkills.ts:27-35).
const SKILL_DIRS: [&[&str]; 2] = [&["config", "skills"], &["antigravity-cli", "skills"]];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind {
    /// A directory symlink (Linux, macOS).
    Dir,
    /// A junction, which Windows makes without elevation (W3).
    Junction,
    File,
}

/// A link in the profile at `at` to the person's `to`, made only while `to` exists (A8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub at: String,
    pub to: String,
    pub kind: LinkKind,
}

/// The profile's links to `home`'s `.gemini`: the skill folders, and the rule files except on
/// Windows, where file links need elevation (A8, W3; AUTHSUP:256-288).
pub fn links(os: Os, profile: &str, home: &str) -> Vec<Link> {
    let user = os.join(home, &[".gemini"]);
    let dir = if os == Os::Windows { LinkKind::Junction } else { LinkKind::Dir };
    let skills = SKILL_DIRS.iter().map(|parts| Link { at: os.join(profile, parts), to: os.join(&user, parts), kind: dir });
    let rules = RULE_FILES.iter().filter(|_| os != Os::Windows).map(|parts| Link { at: os.join(profile, parts), to: os.join(&user, parts), kind: LinkKind::File });
    skills.chain(rules).collect()
}

/// What is at a link's path, links not followed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum At {
    Nothing,
    /// A link (or junction), and where it points, resolved against its folder.
    Link(String),
    /// A folder: an empty one is a harness's placeholder, and rmdir refuses a full one (AUTHSUP:299-313).
    Dir,
    /// Anything else, such as a file the profile keeps.
    Other,
}

/// What clears a link's path before the link is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Clear {
    /// A link that points elsewhere.
    Link,
    /// A folder, by rmdir: it goes only if empty, else nothing is linked.
    Dir,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkStep {
    /// Right already, or nothing to link.
    Leave,
    /// A file the profile keeps is in the way: left, and said (AUTHSUP:323-331).
    Blocked,
    /// What it pointed to is gone, so the link goes (AUTHSUP:290-298).
    Unlink,
    /// Made, its folder made first, after `clear` (AUTHSUP:314-322).
    Make { clear: Option<Clear> },
}

/// One link's step, given whether its target exists and what is at its path (A8; AUTHSUP:289-322).
pub fn link_step(link: &Link, target_exists: bool, at: &At) -> LinkStep {
    match (target_exists, at) {
        (false, At::Link(_)) => LinkStep::Unlink,
        (false, _) => LinkStep::Leave,
        (true, At::Link(to)) if *to == link.to => LinkStep::Leave,
        (true, At::Link(_)) => LinkStep::Make { clear: Some(Clear::Link) },
        (true, At::Dir) => LinkStep::Make { clear: Some(Clear::Dir) },
        (true, At::Nothing) => LinkStep::Make { clear: None },
        (true, At::Other) => LinkStep::Blocked,
    }
}

/// kiln's record of the rule files it copied into a Windows profile: each `/`-joined path to the
/// contents last copied. Upstream's is `.t3-rule-copies.json` (W4; AUTHSUP:347).
pub const COPIES_RECORD: &str = ".kiln-rule-copies.json";

/// A rule file copied on Windows from `from` to `at`, recorded under `key` (W4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Copy {
    pub key: String,
    pub at: String,
    pub from: String,
}

/// The rule files a Windows profile gets as copies, refreshed every launch; none elsewhere (W4; AUTHSUP:540-542).
pub fn copies(os: Os, profile: &str, home: &str) -> Vec<Copy> {
    if os != Os::Windows {
        return Vec::new();
    }
    let user = os.join(home, &[".gemini"]);
    RULE_FILES.iter().map(|parts| Copy { key: parts.join("/"), at: os.join(profile, parts), from: os.join(&user, parts) }).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyStep {
    /// The profile's own file, or one edited since it was copied: left, and dropped from the record.
    Own,
    /// Its source is gone: an unedited copy is removed where there is one, and dropped from the record.
    Gone { remove: bool },
    /// Copied again from its source, its folder made first, and recorded.
    Write,
}

/// One copy's step, given the record's contents, the profile's file and the source (W4; AUTHSUP:358-372).
pub fn copy_step(recorded: Option<&str>, current: Option<&str>, source: Option<&str>) -> CopyStep {
    match (current, source) {
        (Some(c), _) if Some(c) != recorded => CopyStep::Own,
        (current, None) => CopyStep::Gone { remove: current.is_some() },
        (_, Some(_)) => CopyStep::Write,
    }
}

/// The record's entries; anything but an object of strings is an empty record (AUTHSUP:335-353).
pub fn read_copies(text: Option<&str>) -> Vec<(String, String)> {
    let parsed = text.and_then(|t| serde_json::from_str::<serde_json::Value>(t).ok());
    let Some(serde_json::Value::Object(map)) = parsed else { return Vec::new() };
    map.into_iter().map(|(k, v)| v.as_str().map(|s| (k, s.to_owned()))).collect::<Option<Vec<_>>>().unwrap_or_default()
}

/// The record as upstream writes it, one JSON object (AUTHSUP:383-384).
pub fn copies_text(record: &[(String, String)]) -> String {
    format!("{{{}}}", record.iter().map(|(k, v)| format!("{}:{}", json(k), json(v))).collect::<Vec<_>>().join(","))
}

// --------------------------------------------------------------------------------- finding agy

/// The executable names agy goes by, `.exe`, `.cmd` and `.bat` included (A1, W1; INST:167-171).
fn agy_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let stem = [".exe", ".cmd", ".bat"].iter().find_map(|ext| lower.strip_suffix(ext)).unwrap_or(&lower);
    stem == "agy" || stem == "antigravity"
}

/// Whether the invoked path or its realpath is named as agy is (A1; INST:167-171).
pub fn is_agy(invoked: &str, real: &str) -> bool {
    [invoked, real].iter().any(|p| agy_name(p.rsplit(['/', '\\']).next().unwrap_or(p)))
}

/// What the edge sees of a path, links followed (A1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seen {
    pub file: bool,
    /// This user may run it (`access(X_OK)`). True on Windows, where the extension decides.
    pub runnable: bool,
    /// It has an execute bit. True on Windows.
    pub exec_bits: bool,
    /// Its realpath, where it could be read.
    pub real: Option<String>,
}

/// Where kiln looks for agy (A1): everything it reads is passed in.
#[derive(Debug, Clone, Copy)]
pub struct Find<'a> {
    pub os: Os,
    /// The configured executable, if any: a path (`~` allowed), or a name looked up on `PATH`.
    pub configured: Option<&'a str>,
    /// The OS home folder, for `~`.
    pub home: &'a str,
    /// The environment `PATH` and `PATHEXT` are read from: agy's base (A5).
    pub env: &'a [(String, String)],
    /// The folder a relative result resolves from.
    pub cwd: &'a str,
    /// The realpath of the managed runtime's `versions` folder, where it exists (A15).
    pub versions: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// The executable to spawn.
    Exe(String),
    /// A release of the managed runtime, by its id, reached through another path (INST:562-581).
    Release(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotFound {
    /// The configured executable isn't agy, with no fall back (INST:641-651).
    Configured,
    /// An executable's realpath couldn't be read (INST:575, 706-708).
    Unreadable,
    /// The managed runtime's own error (A15).
    Managed(String),
    /// Nothing configured, managed or on `PATH` (INST:667-675).
    Missing,
}

impl std::fmt::Display for NotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NotFound::Configured => f.write_str("The custom Antigravity executable is missing or not executable, or it is not the agy CLI."),
            NotFound::Unreadable => f.write_str("Could not read the Antigravity installation. Reinstall it or set a custom executable path."),
            NotFound::Managed(why) => f.write_str(why),
            NotFound::Missing => f.write_str("Antigravity's ACP runtime (agy) is not installed on this machine. Install it or set a custom executable path. The Antigravity app, IDE, and CLI are separate installations."),
        }
    }
}

impl std::error::Error for NotFound {}

/// agy, from the first source that applies, whose failure is the answer (A1; INST:637-675): the
/// configured executable, then the managed runtime (`active`, read only when nothing is
/// configured: its executable, or why it can't run), then `agy` on `PATH`, entry by entry.
/// `probe` says what is at a path.
pub fn find(f: &Find<'_>, active: impl FnOnce() -> Option<Result<String, String>>, probe: impl Fn(&str) -> Option<Seen>) -> Result<Found, NotFound> {
    let configured = expand_home(f.os, f.configured.unwrap_or("").trim(), f.home);
    if !configured.is_empty() {
        for c in candidates(f, &configured, &probe) {
            if let Some(found) = external(f, &c, &probe)? {
                return Ok(found);
            }
        }
        return Err(NotFound::Configured);
    }
    if let Some(runtime) = active() {
        return runtime.map(Found::Exe).map_err(NotFound::Managed);
    }
    for c in candidates(f, "agy", &probe) {
        if let Some(found) = external(f, &c, &probe)? {
            return Ok(found);
        }
    }
    Err(NotFound::Missing)
}

/// `~` and `~/...` under `home` (`expandHomePath`, pathExpansion.ts:5-12).
fn expand_home(os: Os, value: &str, home: &str) -> String {
    if value == "~" {
        return home.to_owned();
    }
    match value.strip_prefix("~/").or_else(|| value.strip_prefix("~\\")) {
        Some(rest) => os.join(home, &[rest]),
        None => value.to_owned(),
    }
}

/// An executable candidate as upstream accepts one: a regular file with an execute bit (except on
/// Windows), agy by name unless it is a managed release (INST:266-278, 562-581).
fn external(f: &Find<'_>, candidate: &str, probe: &impl Fn(&str) -> Option<Seen>) -> Result<Option<Found>, NotFound> {
    let Some(seen) = probe(candidate).filter(|s| s.file && (f.os == Os::Windows || s.exec_bits)) else { return Ok(None) };
    let real = seen.real.ok_or(NotFound::Unreadable)?;
    if let Some(id) = managed_release(f.os, f.versions, &real) {
        return Ok(Some(Found::Release(id)));
    }
    Ok(is_agy(candidate, &real).then(|| Found::Exe(candidate.to_owned())))
}

/// The release id when `real` is an executable directly in `<versions>/<64 hex>/` (INST:562-574).
fn managed_release(os: Os, versions: Option<&str>, real: &str) -> Option<String> {
    let dir = parent(os, real)?;
    let id = dir.rsplit(seps(os)).next()?;
    let hex = id.len() == 64 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    (hex && versions.is_some_and(|v| parent(os, dir) == Some(v))).then(|| id.to_owned())
}

fn seps(os: Os) -> &'static [char] {
    if os == Os::Windows { &['\\', '/'] } else { &['/'] }
}

fn parent(os: Os, path: &str) -> Option<&str> {
    path.rfind(seps(os)).and_then(|i| path.get(..i))
}

/// Where a command may be, in order (INST:615-635): a command with a separator names one file;
/// a bare name is looked for entry by entry on `PATH`, the first runnable form in each entry.
fn candidates(f: &Find<'_>, command: &str, probe: &impl Fn(&str) -> Option<Seen>) -> Vec<String> {
    let exts = path_exts(f.os, f.env);
    let forms = forms(f.os, command, &exts);
    let runnable = |p: &str| {
        probe(p).is_some_and(|s| {
            s.file
                && match f.os {
                    Os::Windows => {
                        let ext = extension(p).to_ascii_uppercase();
                        !ext.is_empty() && exts.contains(&ext)
                    }
                    Os::Linux | Os::Macos => s.runnable,
                }
        })
    };
    if command.contains(['/', '\\']) {
        return forms.iter().find(|p| runnable(p)).map(|p| absolute(f.os, f.cwd, p)).into_iter().collect();
    }
    path_dirs(f.os, f.env).iter().filter_map(|dir| forms.iter().map(|name| f.os.join(dir, &[name.as_str()])).find(|p| runnable(p)).map(|p| absolute(f.os, f.cwd, &p))).collect()
}

/// `path` made absolute against `cwd`.
fn absolute(os: Os, cwd: &str, path: &str) -> String {
    let rooted = match os {
        Os::Windows => path.starts_with(['\\', '/']) || path.get(1..2) == Some(":"),
        Os::Linux | Os::Macos => path.starts_with('/'),
    };
    if rooted { path.to_owned() } else { os.join(cwd, &[path]) }
}

/// `PATH`'s folders: on Windows its last spelling's, split on `;`, each trimmed and unquoted; elsewhere
/// `PATH`'s, split on `:`, each as it is; empty ones skipped (W6; INST:624-629; shell.ts:486-488).
pub fn path_dirs(os: Os, env: &[(String, String)]) -> Vec<String> {
    let value = get(os, env, "PATH").unwrap_or("");
    value
        .split(os.list_sep())
        .filter(|e| !e.is_empty())
        .map(|e| if os == Os::Windows { e.trim().trim_matches('"').to_owned() } else { e.to_owned() })
        .filter(|e| !e.is_empty())
        .collect()
}

/// Windows' runnable extensions, uppercase: `PATHEXT`'s, else `.COM;.EXE;.BAT;.CMD` (shell.ts:538-554).
fn path_exts(os: Os, env: &[(String, String)]) -> Vec<String> {
    if os != Os::Windows {
        return Vec::new();
    }
    let fallback = || [".COM", ".EXE", ".BAT", ".CMD"].map(str::to_owned).to_vec();
    let raw = env.iter().find(|(k, _)| k == "PATHEXT").or_else(|| env.iter().find(|(k, _)| k.eq_ignore_ascii_case("PATHEXT"))).map(|(_, v)| v.as_str()).unwrap_or("");
    let mut exts: Vec<String> = Vec::new();
    for e in raw.split(';').map(str::trim).filter(|e| !e.is_empty()) {
        let e = if e.starts_with('.') { e.to_ascii_uppercase() } else { format!(".{}", e.to_ascii_uppercase()) };
        if !exts.contains(&e) {
            exts.push(e);
        }
    }
    if exts.is_empty() { fallback() } else { exts }
}

/// The names a command is tried as: on Windows with each runnable extension, upper and lower case,
/// unless it carries one already (shell.ts:556-584).
fn forms(os: Os, command: &str, exts: &[String]) -> Vec<String> {
    if os != Os::Windows {
        return vec![command.to_owned()];
    }
    let ext = extension(command);
    let mut out: Vec<String> = Vec::new();
    let mut add = |s: String| {
        if !out.contains(&s) {
            out.push(s);
        }
    };
    if !ext.is_empty() && exts.contains(&ext.to_ascii_uppercase()) {
        let stem = command.strip_suffix(ext).unwrap_or(command);
        add(command.to_owned());
        add(format!("{stem}{}", ext.to_ascii_uppercase()));
        add(format!("{stem}{}", ext.to_ascii_lowercase()));
        return out;
    }
    for e in exts {
        add(format!("{command}{e}"));
        add(format!("{command}{}", e.to_ascii_lowercase()));
    }
    out
}

/// A path's extension, from the last `.` of its last part not at that part's start (`path.win32.extname`).
fn extension(path: &str) -> &str {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    match name.rfind('.') {
        Some(i) if i > 0 => name.get(i..).unwrap_or(""),
        _ => "",
    }
}

// --------------------------------------------------------------------------- temp and stopping

/// Each process's temp folder under the runtime temp root: `run-XXXXXX`, made 0700 (A6; DRV:277-280).
pub const RUN_PREFIX: &str = "run-";

/// What a temp root is moved aside as, beside itself, to be deleted later: `<name>.old-XXXXXX` (A6; FILES:180-183).
pub const RETIRED: &str = ".old-";

/// A temp folder's name: `prefix` and six letters or digits from `random`, as `mkdtemp` makes them.
pub fn temp_name(prefix: &str, random: [u8; 6]) -> String {
    const ALNUM: &[u8; 62] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut out = prefix.to_owned();
    out.extend(random.iter().filter_map(|b| ALNUM.get(usize::from(*b) % ALNUM.len()).map(|c| char::from(*c))));
    out
}

/// What a start does with a temp root's leftovers (A6; FILES:174-201).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Retire<'a> {
    /// The whole root moved aside, as upstream moves it: no process runs from it.
    Root,
    /// Only these run folders moved aside: agy from another start of kiln still runs from the rest.
    Runs(Vec<&'a str>),
}

/// Given each run folder under a temp root and whether a live process still has it as its temp
/// folder. kiln keeps agy running across its own upgrades, so a start never takes a live one.
pub fn retire<'a>(runs: &[(&'a str, bool)]) -> Retire<'a> {
    if runs.iter().all(|(_, live)| !live) {
        return Retire::Root;
    }
    Retire::Runs(runs.iter().filter(|(_, live)| !live).map(|(name, _)| *name).collect())
}

/// A forced stop's wait between SIGTERM and SIGKILL (A59; RT:1730, 2594: `forceKillAfter: "1 second"`).
pub const FORCE_KILL_AFTER: Duration = Duration::from_secs(1);

/// Why kiln stops agy (A59, W7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// A stop that can't wait: after a stderr failure or a cancel's timeout (RT:1730, 2590-2595).
    Forced,
    /// The session closing (SPAWN:601-604, 677-695).
    Close,
    /// agy ended by itself: what it left in its group ends with it (SPAWN:681-688, 711-719).
    Exited,
}

/// What a stop does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stopping {
    /// agy leads its own process group (Linux, macOS; SPAWNOPT:9-15): SIGTERM to the group, then
    /// SIGKILL after `kill_after` if a member lives, and agy's exit waited for when `wait`.
    Group { kill_after: Option<Duration>, wait: bool },
    /// `taskkill /pid <pid> /T /F`, its window hidden: every Windows stop (W7; SPAWN:152-166, 503-518),
    /// and agy's exit waited for when `wait`.
    Tree { wait: bool },
    /// Nothing: a Windows agy that exited leaves no tree to end (SPAWN:153-156).
    Nothing,
}

pub fn stopping(os: Os, stop: Stop) -> Stopping {
    match (os, stop) {
        (Os::Windows, Stop::Exited) => Stopping::Nothing,
        (Os::Windows, Stop::Forced) => Stopping::Tree { wait: false },
        (Os::Windows, Stop::Close) => Stopping::Tree { wait: true },
        (Os::Linux | Os::Macos, Stop::Forced) => Stopping::Group { kill_after: Some(FORCE_KILL_AFTER), wait: false },
        (Os::Linux | Os::Macos, Stop::Close) => Stopping::Group { kill_after: None, wait: true },
        (Os::Linux | Os::Macos, Stop::Exited) => Stopping::Group { kill_after: None, wait: false },
    }
}

#[cfg(test)]
mod tests;
