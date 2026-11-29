use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};

use super::*;
use crate::agy::{ACCOUNT, Method, Os, Profile};

fn pairs(kv: &[(&str, &str)]) -> Vec<(String, String)> {
    kv.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
}

/// The environment as agy reads it, a name once.
fn map(env: &[(String, String)]) -> BTreeMap<&str, &str> {
    let m: BTreeMap<&str, &str> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    assert_eq!(m.len(), env.len(), "a name twice in {env:?}");
    m
}

/// upstream's test profile (antigravityAuthSupport.test.ts:50-57).
fn upstream_profile() -> Profile {
    Profile { dir: "/t3/userdata/providers/antigravity/profile".into(), tmp_root: "/t3/userdata/providers/antigravity/profile/antigravity-acp/tmp".into() }
}

fn launch<'a>(os: Os, profile: &'a Profile, base: &'a [(String, String)], auth: Auth<'a>) -> Launch<'a> {
    Launch { os, exe: "/usr/bin/agy", profile, temp: &profile.tmp_root, cwd: "/project", base, auth, browser: "managed-browser-helper", ca_bundle: None, login: false }
}

/// antigravityAuthSupport.test.ts:59-112, the same inputs.
#[test]
fn agy_t3code_a2_a4_a5_agy_runs_acp_on_its_profile_without_the_ambient_google_variables() {
    let profile = upstream_profile();
    let base = pairs(&[
        ("HOME", "/home/developer"),
        ("PATH", "/usr/bin"),
        ("GEMINI_API_KEY", "do-not-use-api-billing"),
        ("google_api_key", "case-insensitive-api-key"),
        ("GOOGLE_CLOUD_PROJECT", "do-not-use-project"),
        ("GOOGLE_CLOUD_LOCATION", "do-not-use-location"),
        ("GOOGLE_APPLICATION_CREDENTIALS", "/credentials.json"),
        ("GOOGLE_CLOUD_QUOTA_PROJECT", "do-not-use-quota-project"),
        ("GOOGLE_GENAI_USE_VERTEXAI", "true"),
        ("AGY_ACP_CCPA_PROJECT", "do-not-use-consumer-project"),
        ("AGY_ACP_ENABLE_OAUTH", "1"),
        ("GEMINI_HOME", "/shared-gemini-home"),
        ("gemini_home", "/alias-shared-home"),
        ("AGY_ACP_FORCE_FILE_STORAGE", "0"),
        ("agy_cli_disable_auto_update", "0"),
        ("BROWSER", "open-real-browser"),
        ("browser", "another-real-browser"),
        ("PYTHONUNBUFFERED", "0"),
        ("ELECTRON_RUN_AS_NODE", "0"),
        ("CHROME_CRASHPAD_PIPE_NAME", r"\\.\pipe\crashpad_50144_ZUJNJELFHHXPBIRT"),
        ("chrome_crashpad_pipe_name", r"\\.\pipe\crashpad_stale_alias"),
        ("CUSTOM_SETTING", "keep-this"),
    ]);
    let p = plan(&launch(Os::Linux, &profile, &base, Auth::PERSONAL));
    assert_eq!(p.program, "/usr/bin/agy");
    assert_eq!(p.args, ["acp", "--gemini-dir", "/t3/userdata/providers/antigravity/profile", "--app-data-dir", "antigravity-acp"]);
    assert_eq!((p.cwd.as_str(), p.verbatim), ("/project", false));
    assert_eq!(
        map(&p.env),
        BTreeMap::from([
            ("HOME", "/home/developer"),
            ("PATH", "/usr/bin"),
            ("CUSTOM_SETTING", "keep-this"),
            ("SSH_CONNECTION", "127.0.0.1 0 127.0.0.1 0"),
            ("GEMINI_HOME", "/t3/userdata/providers/antigravity/profile"),
            ("AGY_ACP_FORCE_FILE_STORAGE", "1"),
            ("AGY_CLI_DISABLE_AUTO_UPDATE", "true"),
            ("BROWSER", "managed-browser-helper"),
            ("PYTHONUNBUFFERED", "1"),
            ("ELECTRON_RUN_AS_NODE", "1"),
            ("TMPDIR", "/t3/userdata/providers/antigravity/profile/antigravity-acp/tmp"),
        ])
    );
}

/// antigravityAuthSupport.test.ts:114-159, the same inputs.
#[test]
fn agy_t3code_a5_only_the_configured_methods_credential_reaches_agy() {
    let profile = upstream_profile();
    let base = pairs(&[("PATH", "/usr/bin"), ("GOOGLE_API_KEY", "ambient-key")]);
    let env_for = |auth: Auth<'_>| env(&launch(Os::Linux, &profile, &base, auth)).into_iter().collect::<HashMap<_, _>>();
    let get = |env: &HashMap<String, String>, k: &str| env.get(k).cloned();

    let gemini = env_for(Auth { method: Method::GeminiApiKey, key: "gemini-secret", project: "proj", location: "us-central1" });
    assert_eq!(get(&gemini, "GEMINI_API_KEY").as_deref(), Some("gemini-secret"));
    assert_eq!((get(&gemini, "GOOGLE_API_KEY"), get(&gemini, "GOOGLE_CLOUD_PROJECT")), (None, None), "the GCP pair goes in settings.json alone");

    let vertex = env_for(Auth { method: Method::AgentPlatform, key: "vertex-secret", project: "", location: "" });
    assert_eq!(get(&vertex, "GOOGLE_API_KEY").as_deref(), Some("vertex-secret"));
    assert_eq!(get(&vertex, "GEMINI_API_KEY"), None);

    let business = env_for(Auth { method: Method::OauthBusiness, key: "ignored", project: "proj", location: "us-central1" });
    assert_eq!((get(&business, "GEMINI_API_KEY"), get(&business, "GOOGLE_API_KEY")), (None, None));

    for env in [&gemini, &vertex, &business] {
        assert_eq!(get(env, "SSH_CONNECTION"), None, "only a Google account signs in by `--login`, without the keyring");
    }
    assert_eq!(get(&env_for(Auth::PERSONAL), "SSH_CONNECTION").as_deref(), Some(LOOPBACK_SSH));

    let keyless = env_for(Auth { method: Method::AgentPlatform, key: "", project: "proj", location: "us-central1" });
    assert_eq!((get(&keyless, "GOOGLE_API_KEY"), get(&keyless, "GEMINI_API_KEY")), (None, None), "agent-platform without a key relies on settings.json's gcp");
}

/// AUTHSUP:233: an inherited `SSH_CONNECTION` stays a Google account's; an empty one is replaced.
#[test]
fn agy_t3code_a5_a_google_account_keeps_an_inherited_ssh_connection() {
    let profile = upstream_profile();
    let base = pairs(&[("SSH_CONNECTION", "10.0.0.2 50022 10.0.0.1 22")]);
    let e = env(&launch(Os::Linux, &profile, &base, Auth::PERSONAL));
    assert_eq!(map(&e).get("SSH_CONNECTION"), Some(&"10.0.0.2 50022 10.0.0.1 22"));
    let base = pairs(&[("SSH_CONNECTION", "")]);
    let e = env(&launch(Os::Linux, &profile, &base, Auth::PERSONAL));
    assert_eq!(map(&e).get("SSH_CONNECTION"), Some(&LOOPBACK_SSH));
}

/// antigravityAuthSupport.test.ts:161-185, the same inputs.
#[test]
fn agy_t3code_w2_temp_and_tmp_are_the_process_run_folder_on_windows() {
    let profile = Profile { dir: r"C:\state\providers\antigravity\profile".into(), tmp_root: r"C:\state\providers\antigravity\profile\antigravity-acp\tmp".into() };
    let base = pairs(&[("PATH", r"C:\Windows\system32"), ("TEMP", r"C:\Users\user\AppData\Local\Temp")]);
    let mut l = Launch { exe: r"C:\release\agy.exe", cwd: r"C:\project", ..launch(Os::Windows, &profile, &base, Auth::PERSONAL) };
    let shared = map(&env(&l)).into_iter().map(|(k, v)| (k.to_owned(), v.to_owned())).collect::<HashMap<_, _>>();
    assert_eq!((shared.get("TEMP").map(String::as_str), shared.get("TMP").map(String::as_str)), (Some(profile.tmp_root.as_str()), Some(profile.tmp_root.as_str())));
    assert_eq!(shared.get("TMPDIR"), None);
    let run = format!(r"{}\run-1", profile.tmp_root);
    l.temp = &run;
    let per_run = env(&l);
    assert_eq!((map(&per_run).get("TEMP"), map(&per_run).get("TMP")), (Some(&run.as_str()), Some(&run.as_str())));
    let p = plan(&l);
    assert_eq!((p.program.as_str(), p.verbatim), (r"C:\release\agy.exe", false), "an .exe runs directly");
}

/// Windows reads names case-blind, so a spelling of a removed or set name never survives (A4, W6).
#[test]
fn agy_t3code_a4_w6_windows_keeps_one_spelling_of_each_name_agy_reads() {
    let profile = Profile::of(Os::Windows, r"C:\Users\ada\AppData\Local\kiln", ACCOUNT);
    let base = pairs(&[("Path", r"C:\bin"), ("Temp", r"C:\old"), ("tmp", r"C:\old"), ("Browser", "edge"), ("ComSpec", r"C:\WINDOWS\system32\cmd.exe")]);
    let e = env(&launch(Os::Windows, &profile, &base, Auth::PERSONAL));
    let upper: Vec<String> = e.iter().map(|(k, _)| k.to_ascii_uppercase()).collect();
    for name in ["TEMP", "TMP", "BROWSER"] {
        assert_eq!(upper.iter().filter(|k| *k == name).count(), 1, "{name} once in {e:?}");
    }
    assert_eq!(map(&e).get("TEMP"), Some(&profile.tmp_root.as_str()));
    assert_eq!(map(&e).get("Path"), Some(&r"C:\bin"));
}

/// antigravityAuthSupport.test.ts:205-223, with kiln's own state folder on Windows (`%LOCALAPPDATA%\kiln`).
#[test]
fn agy_t3code_a3_a6_windows_unpacks_agy_under_max_path_for_long_user_names() {
    let deepest = r"google3\cloud\developer_experience\antigravity_extensions\acp_server\_private__agy_acp_server_bin.lazy_imports_info.json";
    let p = Profile::of(Os::Windows, r"C:\Users\a-twenty-char-person\AppData\Local\kiln", ACCOUNT);
    let extracted = |temp: &str| Os::Windows.join(temp, &["run-AbC123", "_MEI000012ab2", deepest]);
    assert!(extracted(&p.tmp_root).len() < 260, "{}", extracted(&p.tmp_root));
    assert!(extracted(&Os::Windows.join(&p.app_data(Os::Windows), &["tmp"])).len() >= 260, "the profile's own tmp would not fit");
}

/// antigravityAuthSupport.test.ts:538-574, the same bundles.
#[test]
fn agy_t3code_a5_linux_takes_the_first_ca_bundle_preferring_an_absolute_nix_one() {
    let system = ["/etc/pki/tls/certs/ca-bundle.crt", "/etc/ssl/cert.pem"];
    let nix = "/nix/store/nss-cacert/etc/ssl/certs/ca-bundle.crt";
    let pick = |there: &[&str], base: &[(&str, &str)]| ca_bundle(Os::Linux, &pairs(base), |p| there.contains(&p));
    assert_eq!(pick(&system, &[]).as_deref(), Some("/etc/pki/tls/certs/ca-bundle.crt"));
    assert_eq!(pick(&[nix, "/etc/pki/tls/certs/ca-bundle.crt", "/etc/ssl/cert.pem"], &[("NIX_SSL_CERT_FILE", nix)]).as_deref(), Some(nix));
    assert_eq!(pick(&system, &[("NIX_SSL_CERT_FILE", nix)]).as_deref(), Some("/etc/pki/tls/certs/ca-bundle.crt"));
    assert_eq!(pick(&["certs/local.pem", "/etc/pki/tls/certs/ca-bundle.crt"], &[("NIX_SSL_CERT_FILE", "certs/local.pem")]).as_deref(), Some("/etc/pki/tls/certs/ca-bundle.crt"));
    assert_eq!(pick(&[], &[]), None);
    assert_eq!(ca_bundle(Os::Macos, &[], |_| true), None, "Linux alone");

    let profile = upstream_profile();
    let with = |base: &[(String, String)], ca: &str| env(&Launch { ca_bundle: Some(ca), ..launch(Os::Linux, &profile, base, Auth::PERSONAL) }).into_iter().collect::<HashMap<_, _>>();
    let set = with(&[], "/etc/ssl/certs/ca-certificates.crt");
    assert_eq!(set.get("SSL_CERT_FILE").map(String::as_str), Some("/etc/ssl/certs/ca-certificates.crt"));
    let own = with(&pairs(&[("SSL_CERT_FILE", "/custom/ca.pem")]), "/etc/ssl/certs/ca-certificates.crt");
    assert_eq!(own.get("SSL_CERT_FILE").map(String::as_str), Some("/custom/ca.pem"));
    let dir = with(&pairs(&[("SSL_CERT_DIR", "/custom/certs")]), "/etc/ssl/certs/ca-certificates.crt");
    assert_eq!((dir.get("SSL_CERT_DIR").map(String::as_str), dir.get("SSL_CERT_FILE")), (Some("/custom/certs"), None));
    let empty = with(&pairs(&[("SSL_CERT_FILE", "")]), "/etc/ssl/certs/ca-certificates.crt");
    assert_eq!(empty.get("SSL_CERT_FILE").map(String::as_str), Some(""), "an empty value counts as set");
}

/// antigravityAuthSupport.test.ts:774-806: its bytes, the GCP pair rewritten each launch, never the key.
#[test]
fn agy_t3code_a7_settings_json_names_the_method_and_never_a_key() {
    let platform = settings(&Auth { method: Method::AgentPlatform, key: "vertex-secret", project: "proj", location: "us-central1" });
    assert_eq!(platform, "{\"auth\":{\"type\":\"agent-platform\"},\"gcp\":{\"project\":\"proj\",\"location\":\"us-central1\"}}\n");
    assert!(!platform.contains("vertex-secret"));
    assert_eq!(settings(&Auth::PERSONAL), "{\"auth\":{\"type\":\"oauth-personal\"}}\n");
    assert_eq!(settings(&Auth { method: Method::OauthBusiness, key: "", project: "", location: "europe-west4" }), "{\"auth\":{\"type\":\"oauth-business\"},\"gcp\":{\"location\":\"europe-west4\"}}\n");
    assert_eq!(settings(&Auth { method: Method::GeminiApiKey, key: "k", project: "a\"b", location: "" }), "{\"auth\":{\"type\":\"gemini-api-key\"},\"gcp\":{\"project\":\"a\\\"b\"}}\n");
}

/// antigravityAuthSupport.ts:125-140: what upstream refuses to start, by method.
#[test]
fn agy_t3code_a5_a_sign_in_missing_what_its_method_needs_starts_nothing() {
    let auth = |method, key, project, location| Auth { method, key, project, location };
    assert_eq!(Auth::PERSONAL.issue(), None);
    assert!(auth(Method::OauthBusiness, "", "proj", "").issue().is_some());
    assert_eq!(auth(Method::OauthBusiness, "", "proj", "us").issue(), None);
    assert!(auth(Method::GeminiApiKey, "", "proj", "us").issue().is_some());
    assert_eq!(auth(Method::GeminiApiKey, "k", "", "").issue(), None);
    assert!(auth(Method::AgentPlatform, "", "proj", "").issue().is_some());
    assert_eq!(auth(Method::AgentPlatform, "k", "", "").issue(), None);
    assert_eq!(auth(Method::AgentPlatform, "", "proj", "us").issue(), None);
}

/// Python's `shlex.split`, POSIX mode, for BROWSER's quoting: the argv `webbrowser` runs.
fn shlex(line: &str) -> Vec<String> {
    let (mut words, mut word, mut in_word) = (Vec::new(), String::new(), false);
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                for d in chars.by_ref() {
                    if d == '\'' {
                        break;
                    }
                    word.push(d);
                }
            }
            '"' => {
                in_word = true;
                while let Some(d) = chars.next() {
                    match d {
                        '"' => break,
                        '\\' => {
                            if let Some(e) = chars.next() {
                                if e != '"' && e != '\\' {
                                    word.push('\\');
                                }
                                word.push(e);
                            }
                        }
                        _ => word.push(d),
                    }
                }
            }
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            c => {
                in_word = true;
                word.push(c);
            }
        }
    }
    if in_word {
        words.push(word);
    }
    words
}

/// antigravityAuthSupport.ts:198-200, 425-439 and its test at :890-906.
#[test]
fn agy_t3code_a9_browser_is_kilns_quoted_helper_and_refuses_a_path_python_would_split() {
    let b = browser(Os::Linux, "/home/o'brien/.local/bin/kiln").map_err(|e| e.to_string());
    assert_eq!(b.as_ref().map(|b| b.command.as_str()), Ok(r#"'/home/o'"'"'brien/.local/bin/kiln' 'agy-browser' '%s'"#));
    assert_eq!(b.as_ref().map(|b| shlex(&b.command)), Ok(vec!["/home/o'brien/.local/bin/kiln".to_owned(), "agy-browser".to_owned(), "%s".to_owned()]));
    let w = browser(Os::Windows, r"C:\Users\ada\.local\bin\kiln.exe").map_err(|e| e.to_string());
    assert_eq!(w.as_ref().map(|b| (b.command.as_str(), b.helper.as_str())), Ok(("'C:/Users/ada/.local/bin/kiln.exe' 'agy-browser' '%s'", "C:/Users/ada/.local/bin/kiln.exe")));
    assert_eq!(browser(Os::Linux, "/bad:path/kiln"), Err(Refused));
    assert_eq!(browser(Os::Windows, r"C:\bad;path\kiln.exe"), Err(Refused));
    for bad in ["/k\riln", "/k\niln", "/k\0iln", "/k%siln"] {
        assert_eq!(browser(Os::Linux, bad), Err(Refused), "{bad:?}");
    }
}

/// antigravityAuthSupport.ts:474-512, and the helper's line its test fakes (:836-838).
#[test]
fn agy_t3code_a9_the_preflight_passes_only_on_the_helpers_marker_line() {
    let line = marker_line(PREFLIGHT_URL);
    assert_eq!(line, "__KILN_ANTIGRAVITY_AUTH_URL__\"https://example.invalid/kiln-antigravity-browser-preflight\"\n");
    assert_eq!(PREFLIGHT_ARGS, ["agy-browser", "https://example.invalid/kiln-antigravity-browser-preflight"]);
    assert!(preflight_passed(Some(0), b"", line.as_bytes()));
    assert!(!preflight_passed(Some(1), b"", line.as_bytes()));
    assert!(!preflight_passed(None, b"", line.as_bytes()), "ended by a signal");
    assert!(!preflight_passed(Some(0), b"x", line.as_bytes()));
    assert!(!preflight_passed(Some(0), b"", format!("{line}more\n").as_bytes()));
    assert!(!preflight_passed(Some(0), b"", b""));
    assert!(!preflight_passed(Some(0), b"", "x".repeat(PREFLIGHT_MAX + 1).as_bytes()));
    assert_eq!(marker_line("https://a/?q=\"x\"\n"), "__KILN_ANTIGRAVITY_AUTH_URL__\"https://a/?q=\\\"x\\\"\\n\"\n", "the URL as JSON.stringify writes it");
}

/// AntigravitySkills.ts:10-24: Python's `expanduser`.
#[test]
fn agy_t3code_w5_the_persons_home_is_the_one_agys_python_reads() {
    assert_eq!(home(Os::Linux, &pairs(&[("HOME", "/home/ada")]), "/os"), "/home/ada");
    assert_eq!(home(Os::Macos, &pairs(&[("HOME", "")]), "/Users/os"), "/Users/os");
    let w = |env: &[(&str, &str)]| home(Os::Windows, &pairs(env), r"C:\os");
    assert_eq!(w(&[("USERPROFILE", r"C:\Users\ada"), ("HOMEDRIVE", "D:"), ("HOMEPATH", r"\ada")]), r"C:\Users\ada");
    assert_eq!(w(&[("HOMEDRIVE", "D:"), ("HOMEPATH", r"\ada")]), r"D:\ada");
    assert_eq!(w(&[("HOMEDRIVE", "D:")]), r"C:\os");
    assert_eq!(w(&[("HOME", r"C:\cyg")]), r"C:\os", "HOME isn't Windows' home");
}

/// A file system for the links' steps: folders, files and links, as the edge sees them.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Node {
    Dir,
    File(String),
    Link(String),
}

#[derive(Default)]
struct Disk(BTreeMap<String, Node>);

impl Disk {
    fn mkdir(&mut self, path: &str) {
        let mut at = String::new();
        for part in path.split('/').filter(|p| !p.is_empty()) {
            at = format!("{at}/{part}");
            self.0.entry(at.clone()).or_insert(Node::Dir);
        }
    }
    fn write(&mut self, path: &str, text: &str) {
        if let Some((dir, _)) = path.rsplit_once('/') {
            self.mkdir(dir);
        }
        self.0.insert(path.to_owned(), Node::File(text.to_owned()));
    }
    fn remove(&mut self, path: &str) {
        let inside = format!("{path}/");
        self.0.retain(|p, _| p != path && !p.starts_with(&inside));
    }
    fn exists(&self, path: &str) -> bool {
        match self.0.get(path) {
            Some(Node::Link(to)) => self.exists(to),
            other => other.is_some(),
        }
    }
    fn at(&self, path: &str) -> At {
        match self.0.get(path) {
            None => At::Nothing,
            Some(Node::Link(to)) => At::Link(to.clone()),
            Some(Node::Dir) => At::Dir,
            Some(Node::File(_)) => At::Other,
        }
    }
    /// One launch's links, carried out as the edge carries out each step.
    fn link(&mut self, profile: &str, home: &str) {
        for l in links(Os::Linux, profile, home) {
            match link_step(&l, self.exists(&l.to), &self.at(&l.at)) {
                LinkStep::Leave | LinkStep::Blocked => {}
                LinkStep::Unlink => self.remove(&l.at),
                LinkStep::Make { clear } => {
                    let inside = format!("{}/", l.at);
                    if clear == Some(Clear::Dir) && self.0.keys().any(|p| p.starts_with(&inside)) {
                        continue;
                    }
                    if clear.is_some() {
                        self.remove(&l.at);
                    }
                    if let Some((dir, _)) = l.at.rsplit_once('/') {
                        self.mkdir(dir);
                    }
                    self.0.insert(l.at.clone(), Node::Link(l.to.clone()));
                }
            }
        }
    }
}

/// antigravityAuthSupport.test.ts:633-689, the same steps.
#[test]
fn agy_t3code_a8_links_only_the_persons_existing_skill_folders_and_never_their_content() {
    let (home, profile) = ("/t/home", "/t/profile");
    let (config_skills, cli_skills) = ("/t/home/.gemini/config/skills", "/t/home/.gemini/antigravity-cli/skills");
    let (config_link, cli_link) = ("/t/profile/config/skills", "/t/profile/antigravity-cli/skills");
    let mut disk = Disk::default();
    disk.mkdir(&format!("{config_skills}/review"));

    disk.link(profile, home);
    assert_eq!(disk.at(config_link), At::Link(config_skills.to_owned()));
    assert_eq!(disk.at(cli_link), At::Nothing);

    disk.mkdir(cli_link);
    disk.link(profile, home);
    assert_eq!(disk.at(cli_link), At::Dir, "the harness's empty placeholder stays while there's nothing to link");

    disk.mkdir(cli_skills);
    disk.remove(config_link);
    disk.mkdir(&format!("{config_link}/own-skill"));
    disk.link(profile, home);
    assert_eq!(disk.at(cli_link), At::Link(cli_skills.to_owned()), "an empty placeholder is replaced by the link");
    assert_eq!(disk.at(&format!("{config_link}/own-skill")), At::Dir, "a full folder is never touched");
    assert_eq!(disk.at(config_link), At::Dir);

    disk.remove(cli_link);
    disk.0.insert(cli_link.to_owned(), Node::Link("/t/elsewhere".to_owned()));
    disk.link(profile, home);
    assert_eq!(disk.at(cli_link), At::Link(cli_skills.to_owned()), "a link elsewhere is pointed back");

    disk.remove(cli_skills);
    disk.link(profile, home);
    assert_eq!(disk.at(cli_link), At::Nothing, "a link to nothing goes");
}

/// antigravityAuthSupport.test.ts:691-732, the same steps.
#[test]
fn agy_t3code_a8_links_the_persons_rule_files_and_never_replaces_the_profiles_own() {
    let (home, profile) = ("/t/home", "/t/profile");
    let mut disk = Disk::default();
    disk.write("/t/home/.gemini/AGENTS.md", "global agents rule");
    disk.write("/t/home/.gemini/GEMINI.md", "global gemini rule");
    disk.write("/t/home/.gemini/config/skills.json", "{\"entries\":[{\"path\":\"/tmp/shared-skills\"}]}");

    disk.link(profile, home);
    assert_eq!(disk.at("/t/profile/AGENTS.md"), At::Link("/t/home/.gemini/AGENTS.md".to_owned()));
    assert_eq!(disk.at("/t/profile/GEMINI.md"), At::Link("/t/home/.gemini/GEMINI.md".to_owned()));
    assert_eq!(disk.at("/t/profile/config/skills.json"), At::Link("/t/home/.gemini/config/skills.json".to_owned()));

    disk.remove("/t/home/.gemini/AGENTS.md");
    disk.remove("/t/home/.gemini/config/skills.json");
    disk.remove("/t/profile/GEMINI.md");
    disk.write("/t/profile/GEMINI.md", "profile's own rule");
    disk.link(profile, home);
    assert!(!disk.exists("/t/profile/AGENTS.md") && !disk.exists("/t/profile/config/skills.json"));
    assert_eq!(disk.0.get("/t/profile/GEMINI.md"), Some(&Node::File("profile's own rule".to_owned())));
}

/// What a launch links and copies where (A8, W3, W4; AUTHSUP:273-287, 540-542).
#[test]
fn agy_t3code_a8_w3_w4_windows_gets_junctions_and_copies_where_others_get_links() {
    let kinds = |os: Os, profile: &str, home: &str| links(os, profile, home).into_iter().map(|l| (l.at, l.to, l.kind)).collect::<Vec<_>>();
    assert_eq!(
        kinds(Os::Windows, r"C:\p", r"C:\Users\ada"),
        [
            (r"C:\p\config\skills".to_owned(), r"C:\Users\ada\.gemini\config\skills".to_owned(), LinkKind::Junction),
            (r"C:\p\antigravity-cli\skills".to_owned(), r"C:\Users\ada\.gemini\antigravity-cli\skills".to_owned(), LinkKind::Junction),
        ]
    );
    let unix = kinds(Os::Macos, "/p", "/Users/ada");
    assert_eq!(unix.iter().map(|(_, _, k)| *k).collect::<Vec<_>>(), [LinkKind::Dir, LinkKind::Dir, LinkKind::File, LinkKind::File, LinkKind::File]);
    assert_eq!(unix.iter().map(|(at, _, _)| at.as_str()).collect::<Vec<_>>(), ["/p/config/skills", "/p/antigravity-cli/skills", "/p/AGENTS.md", "/p/GEMINI.md", "/p/config/skills.json"]);
    assert!(copies(Os::Linux, "/p", "/h").is_empty());
    assert_eq!(
        copies(Os::Windows, r"C:\p", r"C:\h").into_iter().map(|c| (c.key, c.at, c.from)).collect::<Vec<_>>(),
        [
            ("AGENTS.md".to_owned(), r"C:\p\AGENTS.md".to_owned(), r"C:\h\.gemini\AGENTS.md".to_owned()),
            ("GEMINI.md".to_owned(), r"C:\p\GEMINI.md".to_owned(), r"C:\h\.gemini\GEMINI.md".to_owned()),
            ("config/skills.json".to_owned(), r"C:\p\config\skills.json".to_owned(), r"C:\h\.gemini\config\skills.json".to_owned()),
        ]
    );
}

/// One Windows launch's copies, carried out as the edge carries out each step, the record kept in its file.
fn copy_all(files: &mut HashMap<String, String>, profile: &str, home: &str) {
    let mut record = read_copies(files.get(&format!("{profile}\\{COPIES_RECORD}")).map(String::as_str));
    for c in copies(Os::Windows, profile, home) {
        let recorded = record.iter().find(|(k, _)| *k == c.key).map(|(_, v)| v.clone());
        let source = files.get(&c.from).cloned();
        match copy_step(recorded.as_deref(), files.get(&c.at).map(String::as_str), source.as_deref()) {
            CopyStep::Own => record.retain(|(k, _)| *k != c.key),
            CopyStep::Gone { remove } => {
                if remove {
                    files.remove(&c.at);
                }
                record.retain(|(k, _)| *k != c.key);
            }
            CopyStep::Write => {
                let text = source.unwrap_or_default();
                files.insert(c.at.clone(), text.clone());
                match record.iter_mut().find(|(k, _)| *k == c.key) {
                    Some(slot) => slot.1 = text,
                    None => record.push((c.key.clone(), text)),
                }
            }
        }
    }
    files.insert(format!("{profile}\\{COPIES_RECORD}"), copies_text(&record));
}

/// antigravityAuthSupport.test.ts:734-772, the same steps.
#[test]
fn agy_t3code_w4_windows_copies_the_persons_rule_files_and_keeps_the_profiles_own() {
    let (home, profile) = (r"C:\t\home", r"C:\t\profile");
    let user = |name: &str| format!(r"C:\t\home\.gemini\{name}");
    let own = |name: &str| format!(r"C:\t\profile\{name}");
    let mut files: HashMap<String, String> = HashMap::new();
    files.insert(user("AGENTS.md"), "global agents rule".into());
    files.insert(user("GEMINI.md"), "global gemini rule".into());
    files.insert(user(r"config\skills.json"), "{\"entries\":[]}".into());

    copy_all(&mut files, profile, home);
    assert_eq!(files.get(&own("AGENTS.md")).map(String::as_str), Some("global agents rule"));
    assert_eq!(files.get(&own("GEMINI.md")).map(String::as_str), Some("global gemini rule"));
    assert_eq!(files.get(&own(r"config\skills.json")).map(String::as_str), Some("{\"entries\":[]}"));

    files.insert(user("AGENTS.md"), "edited agents rule".into());
    files.remove(&user("GEMINI.md"));
    files.insert(user(r"config\skills.json"), "{\"entries\":[{\"path\":\"/skills\"}]}".into());
    copy_all(&mut files, profile, home);
    assert_eq!(files.get(&own("AGENTS.md")).map(String::as_str), Some("edited agents rule"));
    assert_eq!(files.get(&own("GEMINI.md")), None);
    assert_eq!(files.get(&own(r"config\skills.json")).map(String::as_str), Some("{\"entries\":[{\"path\":\"/skills\"}]}"));

    files.insert(own("GEMINI.md"), "profile's own rule".into());
    files.insert(user("GEMINI.md"), "global gemini rule".into());
    files.remove(&user(r"config\skills.json"));
    copy_all(&mut files, profile, home);
    assert_eq!(files.get(&own("GEMINI.md")).map(String::as_str), Some("profile's own rule"));
    assert_eq!(files.get(&own(r"config\skills.json")), None);
    assert_eq!(read_copies(files.get(&own(COPIES_RECORD)).map(String::as_str)), [("AGENTS.md".to_owned(), "edited agents rule".to_owned())]);
}

/// AUTHSUP:335-337: an unreadable record is an empty one.
#[test]
fn agy_t3code_w4_a_record_that_isnt_an_object_of_strings_records_nothing() {
    assert_eq!(read_copies(None), []);
    assert_eq!(read_copies(Some("not json")), []);
    assert_eq!(read_copies(Some("{\"a\":1}")), []);
    assert_eq!(read_copies(Some(&copies_text(&pairs(&[("GEMINI.md", "r\"ule\n")])))), pairs(&[("GEMINI.md", "r\"ule\n")]));
}

/// What a probe of the disk says of a file.
fn exe(real: &str) -> Seen {
    Seen { file: true, runnable: true, exec_bits: true, real: Some(real.to_owned()) }
}

fn finder<'a>(os: Os, configured: Option<&'a str>, env: &'a [(String, String)]) -> Find<'a> {
    Find { os, configured, home: "/b", env, cwd: "/cwd", versions: None }
}

/// AntigravityInstallation.test.ts:962-1023, the same files: only agy by name, the invoked path spawned.
#[test]
fn agy_t3code_a1_accepts_only_the_agy_cli_as_a_custom_or_path_executable() {
    let cli_dir = "/b/cli\" ";
    let (cli, alias, other) = ("/b/cli\" /antigravity", "/b/cli\" /agy", "/b/cli\" /custom-acp");
    let disk: HashMap<&str, Seen> = HashMap::from([
        ("/b/cli\"/agy", exe("/b/cli\"/agy")),
        (cli, exe(cli)),
        (alias, exe(cli)),
        (other, exe(other)),
        ("/b/shims/agy", exe("/b/mise")),
    ]);
    let probe = |p: &str| disk.get(p).cloned();
    let none = || None;
    let on_path = pairs(&[("PATH", cli_dir)]);
    let find_in = |configured: Option<&str>, env: &[(String, String)]| find(&finder(Os::Linux, configured, env), none, probe);

    assert_eq!(find_in(Some(cli), &[]), Ok(Found::Exe(cli.to_owned())));
    assert_eq!(find_in(Some(alias), &[]), Ok(Found::Exe(alias.to_owned())), "the link is spawned, not its target");
    assert_eq!(find_in(Some("agy"), &on_path), Ok(Found::Exe(alias.to_owned())), "a POSIX entry's quote and space are its own");
    assert_eq!(find_in(None, &on_path), Ok(Found::Exe(alias.to_owned())));
    assert_eq!(find_in(Some(other), &[]), Err(NotFound::Configured));
    assert_eq!(find_in(Some("agy"), &pairs(&[("PATH", "/b/shims")])), Ok(Found::Exe("/b/shims/agy".to_owned())), "a shim runs by its invoked name");

    for name in ["agy.EXE", "agy.cmd"] {
        let dir = format!("/b/windows-{name}");
        let file = Os::Windows.join(&dir, &[name]);
        let disk: HashMap<String, Seen> = HashMap::from([(file.clone(), Seen { file: true, runnable: true, exec_bits: false, real: Some(file.clone()) })]);
        let env = pairs(&[("PATH", format!("\"{dir}\"").as_str())]);
        let found = find(&finder(Os::Windows, Some("agy"), &env), none, |p: &str| disk.get(p).cloned());
        assert_eq!(found, Ok(Found::Exe(file)), "a quoted Windows entry");
    }
}

/// AntigravityInstallation.test.ts:1026-1085: a configured path never falls back; the managed runtime comes before `PATH`.
#[test]
fn agy_t3code_a1_honors_explicit_paths_and_reports_a_bad_one_without_falling_back() {
    let external = "/b/external/agy";
    let disk: HashMap<&str, Seen> = HashMap::from([(external, exe(external))]);
    let probe = |p: &str| disk.get(p).cloned();
    let on_path = pairs(&[("PATH", "/b/external")]);
    let managed = "/b/tools/antigravity-acp/linux-x64/versions/aa/antigravity";
    let asked = Cell::new(0);
    let active = || {
        asked.set(asked.get() + 1);
        Some(Ok(managed.to_owned()))
    };

    assert_eq!(find(&finder(Os::Linux, None, &on_path), active, probe), Ok(Found::Exe(managed.to_owned())), "managed before PATH");
    assert_eq!(find(&finder(Os::Linux, Some(external), &on_path), active, probe), Ok(Found::Exe(external.to_owned())));
    assert_eq!(find(&finder(Os::Linux, Some("agy"), &on_path), active, probe), Ok(Found::Exe(external.to_owned())));
    assert_eq!(find(&finder(Os::Linux, Some(" ~/external/agy "), &[]), active, probe), Ok(Found::Exe(external.to_owned())));
    assert_eq!(find(&finder(Os::Linux, Some("/b/missing"), &on_path), active, probe), Err(NotFound::Configured));
    assert_eq!(asked.get(), 1, "a configured path never reads the managed runtime");

    let none = || None;
    assert_eq!(find(&finder(Os::Linux, None, &on_path), none, probe), Ok(Found::Exe(external.to_owned())));
    assert_eq!(find(&finder(Os::Linux, None, &[]), none, probe), Err(NotFound::Missing));
    let broken = || Some(Err("Antigravity 1.4.0 no longer works with this kiln.".to_owned()));
    assert_eq!(find(&finder(Os::Linux, None, &on_path), broken, probe), Err(NotFound::Managed("Antigravity 1.4.0 no longer works with this kiln.".to_owned())));
}

/// INST:266-278, 562-581: what counts as agy on disk.
#[test]
fn agy_t3code_a1_an_executable_file_named_agy_or_a_managed_release() {
    let id = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let versions = "/b/tools/antigravity-acp/linux-x64/versions";
    let release = format!("{versions}/{id}/antigravity");
    let disk: HashMap<String, Seen> = HashMap::from([
        ("/bin/agy".to_owned(), exe(&release)),
        ("/x/agy".to_owned(), Seen { exec_bits: false, ..exe("/x/agy") }),
        ("/y/agy".to_owned(), Seen { real: None, ..exe("/y/agy") }),
        ("/z/agy".to_owned(), Seen { file: false, ..exe("/z/agy") }),
        ("/w/agy".to_owned(), Seen { runnable: false, ..exe("/w/agy") }),
    ]);
    let probe = |p: &str| disk.get(p).cloned();
    let none = || None;
    let at = |configured: &str| find(&Find { versions: Some(versions), ..finder(Os::Linux, Some(configured), &[]) }, none, probe);
    assert_eq!(at("/bin/agy"), Ok(Found::Release(id.to_owned())), "a link into versions/ is that managed release");
    assert_eq!(at("/x/agy"), Err(NotFound::Configured), "no execute bit");
    assert_eq!(at("/y/agy"), Err(NotFound::Unreadable));
    assert_eq!(at("/z/agy"), Err(NotFound::Configured), "a folder");
    assert_eq!(at("/w/agy"), Err(NotFound::Configured), "this user can't run it");
    assert!(is_agy("/a/AGY.Exe", "/a/x") && is_agy(r"C:\a\Antigravity.BAT", "x") && is_agy("/a/x", "/r/agy"));
    assert!(!is_agy("/a/agy.com", "/a/agy.sh") && !is_agy("/a/agy-cli", "/a/agyy"));
}

/// INST:624-629 and shell.ts:486-488: `PATH` per platform.
#[test]
fn agy_t3code_w6_path_splits_per_platform_and_its_last_windows_spelling_wins() {
    assert_eq!(path_dirs(Os::Linux, &pairs(&[("PATH", "/a::/b:")])), ["/a", "/b"]);
    assert_eq!(path_dirs(Os::Linux, &pairs(&[("PATH", " /a ")])), [" /a "], "POSIX entries are literal");
    assert_eq!(path_dirs(Os::Linux, &pairs(&[("Path", "/a")])), Vec::<String>::new(), "POSIX names are exact");
    assert_eq!(path_dirs(Os::Windows, &pairs(&[("PATH", r"C:\old"), ("Path", r" C:\a ; ;C:\b;"), ("path2", r"C:\no")])), [r"C:\a", r"C:\b"]);
    assert_eq!(path_dirs(Os::Windows, &pairs(&[("Path", r#""C:\Program Files\agy""#)])), [r"C:\Program Files\agy"]);
}

/// W1: PATHEXT's forms, first match in an entry, and the managed `agy.exe`'s own extension.
#[test]
fn agy_t3code_w1_windows_finds_agy_by_pathext_in_its_order() {
    let dir = r"C:\tools";
    let disk: HashMap<String, Seen> = [r"C:\tools\agy.bat", r"C:\tools\agy.cmd", r"C:\tools\agy.com", r"C:\other\antigravity.exe"]
        .into_iter()
        .map(|p| (p.to_owned(), Seen { file: true, runnable: true, exec_bits: false, real: Some(p.to_owned()) }))
        .collect();
    let probe = |p: &str| disk.get(p).cloned();
    let none = || None;
    let env = pairs(&[("PATH", dir), ("PATHEXT", ".BAT;.CMD")]);
    assert_eq!(find(&finder(Os::Windows, None, &env), none, probe), Ok(Found::Exe(r"C:\tools\agy.bat".to_owned())));
    let env = pairs(&[("PATH", format!(r"{dir};C:\next").as_str())]);
    assert_eq!(find(&finder(Os::Windows, None, &env), none, probe), Err(NotFound::Missing), "the default PATHEXT tries .COM first, and agy.com isn't agy");
    assert_eq!(find(&finder(Os::Windows, Some(r"C:\other\antigravity"), &[]), none, probe), Ok(Found::Exe(r"C:\other\antigravity.exe".to_owned())));
    assert_eq!(find(&finder(Os::Windows, Some(r"C:\tools\agy.cmd"), &[]), none, probe), Ok(Found::Exe(r"C:\tools\agy.cmd".to_owned())));
}

/// shell.test.ts:1434-1472, the same words: one escaped cmd.exe line.
#[test]
fn agy_t3code_w1_cmd_exe_gets_one_line_escaped_as_upstream_escapes_it() {
    let words = [r"C:\Program Files\npm & tools\vp.cmd", "run", "value & calc", "%PATH%", "quote\"value", r"C:\dir with space\", "slash\\\"quote", "x|y<z>^"];
    assert_eq!(
        cmd_line(&words),
        [
            r#"^"C:\Program^ Files\npm^ ^&^ tools\vp.cmd^""#,
            r#"^"run^""#,
            r#"^"value^ ^&^ calc^""#,
            r#"^"^%PATH^%^""#,
            r#"^"quote\^"value^""#,
            r#"^"C:\dir^ with^ space\\^""#,
            r#"^"slash\\\^"quote^""#,
            r#"^"x^|y^<z^>^^^""#,
        ]
        .join(" ")
    );
}

/// W1 (RT:1454-1460; shell.ts:1201-1216): an `agy.cmd` runs through cmd.exe, an `agy.exe` doesn't,
/// and the `--login` process never takes a shell (DRV:445-453).
#[test]
fn agy_t3code_w1_a_cmd_agy_runs_through_cmd_exe_and_its_sign_in_without_a_shell() {
    let profile = Profile { dir: r"C:\s\p".into(), tmp_root: r"C:\s\t".into() };
    let base = pairs(&[("ComSpec", r"C:\WINDOWS\system32\cmd.exe")]);
    let l = Launch { exe: r"C:\npm\agy.cmd", ..launch(Os::Windows, &profile, &base, Auth::PERSONAL) };
    let p = plan(&l);
    assert_eq!(p.program, r"C:\WINDOWS\system32\cmd.exe");
    assert!(p.verbatim);
    let line = r#"^"C:\npm\agy.cmd^" ^"acp^" ^"--gemini-dir^" ^"C:\s\p^" ^"--app-data-dir^" ^"antigravity-acp^""#;
    assert_eq!(p.args, ["/d".to_owned(), "/s".to_owned(), "/c".to_owned(), format!("\"{line}\"")]);
    assert_eq!(plan(&Launch { base: &[], ..l }).program, "cmd.exe");
    let login = plan(&Launch { login: true, ..l });
    assert_eq!((login.program.as_str(), login.verbatim, login.args.last().map(String::as_str)), (r"C:\npm\agy.cmd", false, Some("--login")));
    let bat = plan(&Launch { exe: r"C:\npm\AGY.BAT", ..l });
    assert_eq!(bat.program, r"C:\WINDOWS\system32\cmd.exe");
    assert_eq!(plan(&Launch { exe: r"C:\npm\agy.cmd", ..launch(Os::Linux, &profile, &base, Auth::PERSONAL) }).program, r"C:\npm\agy.cmd", "Windows alone");
}

/// DRV:424-454: a Google sign-in's process.
#[test]
fn agy_t3code_a26_a_google_sign_in_appends_login_with_no_display() {
    let profile = upstream_profile();
    let base = pairs(&[("DISPLAY", ":0"), ("WAYLAND_DISPLAY", "wayland-0"), ("XAUTHORITY", "/x")]);
    let p = plan(&Launch { login: true, ..launch(Os::Linux, &profile, &base, Auth::PERSONAL) });
    assert_eq!(p.args, ["acp", "--gemini-dir", "/t3/userdata/providers/antigravity/profile", "--app-data-dir", "antigravity-acp", "--login"]);
    let env = map(&p.env);
    assert_eq!((env.get("DISPLAY"), env.get("WAYLAND_DISPLAY"), env.get("XAUTHORITY")), (None, None, Some(&"/x")));
}

/// A6 (DRV:277-280; FILES:174-201): run folders named as `mkdtemp` names them, and what a start retires.
#[test]
fn agy_t3code_a6_run_folders_and_what_a_start_retires() {
    assert_eq!(temp_name(RUN_PREFIX, [0, 1, 61, 62, 255, 26]), "run-AB9AHa");
    assert_eq!(temp_name(&format!("ac0a3dfd6ddd{RETIRED}"), [25; 6]), "ac0a3dfd6ddd.old-ZZZZZZ");
    assert_eq!(retire(&[("run-a", false), ("run-b", false)]), Retire::Root);
    assert_eq!(retire(&[]), Retire::Root);
    assert_eq!(retire(&[("run-a", false), ("run-b", true), ("run-c", false)]), Retire::Runs(vec!["run-a", "run-c"]), "a live agy's folder stays");
}

/// A59 and W7: what each stop does on each platform.
#[test]
fn agy_t3code_a59_w7_each_stop_signals_agys_group_or_ends_its_windows_tree() {
    for os in [Os::Linux, Os::Macos] {
        assert_eq!(stopping(os, Stop::Forced), Stopping::Group { kill_after: Some(Duration::from_secs(1)), wait: false });
        assert_eq!(stopping(os, Stop::Close), Stopping::Group { kill_after: None, wait: true }, "SIGTERM, then agy's exit, never SIGKILL");
        assert_eq!(stopping(os, Stop::Exited), Stopping::Group { kill_after: None, wait: false });
    }
    assert_eq!([Stop::Forced, Stop::Close, Stop::Exited].map(|s| stopping(Os::Windows, s)), [Stopping::Tree { wait: false }, Stopping::Tree { wait: true }, Stopping::Nothing]);
}

/// A19: a microVM's agy runs on its profile with A4's and A5's environment, past its image's `agy acp`.
#[test]
fn agy_t3code_a19_a_microvms_agy_gets_its_profile_and_environment_without_this_machines_parts() {
    let profile = Profile::of(Os::Linux, "/home/antigravity/.local/state/kiln", ACCOUNT);
    let base = pairs(&[("LANG", "C.UTF-8"), ("GEMINI_API_KEY", "from-an-environment"), ("TMPDIR", "/tmp/own"), ("KILN_AGENT", "s1")]);
    let (flags, env) = microvm(&profile, &base, Auth::PERSONAL);
    assert_eq!(flags, ["--gemini-dir", profile.dir.as_str(), "--app-data-dir", "antigravity-acp"]);
    assert_eq!(
        map(&env),
        BTreeMap::from([
            ("LANG", "C.UTF-8"),
            ("TMPDIR", "/tmp/own"),
            ("KILN_AGENT", "s1"),
            ("SSH_CONNECTION", LOOPBACK_SSH),
            ("GEMINI_HOME", profile.dir.as_str()),
            ("AGY_ACP_FORCE_FILE_STORAGE", "1"),
            ("AGY_CLI_DISABLE_AUTO_UPDATE", "true"),
            ("PYTHONUNBUFFERED", "1"),
            ("ELECTRON_RUN_AS_NODE", "1"),
        ])
    );
}
