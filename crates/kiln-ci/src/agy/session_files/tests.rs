use super::*;
use crate::agy::ACCOUNT;

const SESSION: &str = "047c62f6-607b-44db-bfbe-f83b67e9e8b1";
const OTHER: &str = "9b2b7a98-28db-4422-9f46-70e106319548";

fn profile(os: Os) -> Profile {
    Profile::of(os, if os == Os::Windows { r"C:\Users\ada\kiln" } else { "/s" }, ACCOUNT)
}

fn files(os: Os) -> SessionFiles {
    SessionFiles { os, acp: profile(os).app_data(os), id: SESSION.to_owned() }
}

// The encoder of AntigravitySessionFiles.test.ts:21-44.
fn varint_bytes(mut value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    while value >= 0x80 {
        out.push((value & 0x7f) as u8 | 0x80);
        value /= 0x80;
    }
    out.push(value as u8);
    out
}

fn proto_field(number: u64, value: &[u8]) -> Vec<u8> {
    [varint_bytes(number * 8 + 2), varint_bytes(value.len() as u64), value.to_vec()].concat()
}

fn trajectory(session: Option<&str>, uris: &[&str]) -> Vec<u8> {
    let mut out: Vec<u8> = uris.iter().flat_map(|u| proto_field(1, &proto_field(1, u.as_bytes()))).collect();
    out.extend(session.into_iter().flat_map(|s| proto_field(6, s.as_bytes())));
    out.extend(uris.iter().flat_map(|u| proto_field(7, u.as_bytes())));
    out
}

/// Realpaths of a machine whose `/var` is `/private/var` and whose `/link-temp` is `/real-temp`.
fn real(path: &str) -> Option<String> {
    let path = path.trim_end_matches('/');
    if let Some(rest) = path.strip_prefix("/var/") {
        return Some(format!("/private/var/{rest}"));
    }
    if path == "/link-temp" {
        return Some("/real-temp".to_owned());
    }
    (!path.starts_with("/gone")).then(|| path.to_owned())
}

fn owns(cwd: &str, blobs: &[Vec<u8>]) -> bool {
    files(Os::Linux).owned(cwd, &Read::Rows(blobs), real)
}

/// AntigravitySessionFiles.test.ts:98-149: the database names the helper's folder by its own path and its realpath,
/// or by the realpath of the link the helper ran through.
#[test]
fn agy_t3code_a35_a_helpers_session_is_its_own_by_the_folder_its_database_names() {
    let cwd = "/var/folders/t3-antigravity-setup-AbC123";
    assert!(owns(cwd, &[trajectory(Some(SESSION), &[&format!("file:///private{cwd}"), &format!("file://{cwd}")])]));
    assert!(owns("/link-temp", &[trajectory(Some(SESSION), &["file:///real-temp"])]));
    // Its id is checked only where the database names one (FILES:92).
    assert!(owns("/tmp/h", &[trajectory(None, &["file:///tmp/h"])]));
    assert!(owns("/tmp/a b", &[trajectory(Some(SESSION), &["file:///tmp/a%20b"])]));
}

/// AntigravitySessionFiles.test.ts:151-222: another workspace, an additional one, another session's id, or bytes that
/// aren't the metadata keep the files.
#[test]
fn agy_t3code_a35_another_workspace_or_corrupt_metadata_keeps_the_files() {
    let cwd = "/tmp/t3-agy-helper";
    assert!(!owns(cwd, &[trajectory(Some(SESSION), &["file:///tmp/t3-agy-project"])]));
    assert!(!owns(cwd, &[trajectory(Some(SESSION), &["file:///tmp/t3-agy-helper", "file:///tmp/t3-agy-attachments"])]));
    assert!(!owns(cwd, &[trajectory(Some(OTHER), &["file:///tmp/t3-agy-helper"])]));
    assert!(!owns(cwd, &[vec![0xff; 10]]));
}

/// FILES:57-104: exactly one row, at least one workspace, whole fields of known types, strict UTF-8, and URLs that
/// name a local path.
#[test]
fn agy_t3code_a35_only_one_whole_row_with_a_workspace_proves_it() {
    let cwd = "/tmp/h";
    let good = trajectory(Some(SESSION), &["file:///tmp/h"]);
    assert!(owns(cwd, std::slice::from_ref(&good)));
    assert!(!owns(cwd, &[]));
    assert!(!owns(cwd, &[good.clone(), good.clone()]));
    assert!(!owns(cwd, &[trajectory(Some(SESSION), &[])]));
    let mut cut = good.clone();
    cut.pop();
    assert!(!owns(cwd, &[cut]));
    // Wire types 0, 1 and 5 are passed over; 3 and 4 are corrupt (CHILD:100-108).
    let with = |extra: &[u8]| [good.as_slice(), extra].concat();
    let fixed64 = [vec![9 * 8 + 1], vec![0; 8]].concat();
    let fixed32 = [vec![9 * 8 + 5], vec![0; 4]].concat();
    for passed in [vec![9 * 8, 0x80, 1], fixed64, fixed32] {
        assert!(owns(cwd, &[with(&passed)]), "{passed:?}");
    }
    for corrupt in [vec![9 * 8 + 3], vec![9 * 8 + 1, 0], vec![9 * 8, 0x80]] {
        assert!(!owns(cwd, &[with(&corrupt)]), "{corrupt:?}");
    }
    assert!(!owns(cwd, &[with(&proto_field(7, &[0xff]))]), "not UTF-8");
    for url in ["https://tmp/h", "/tmp/h", "file://elsewhere/tmp/h", "file:///tmp%2Fh", "file:///tmp/%zz", "file:relative"] {
        assert!(!owns(cwd, &[trajectory(Some(SESSION), &[url])]), "{url}");
    }
    for url in ["FILE:///tmp/h", "file:/tmp/h", "file://localhost/tmp/h", "file:///tmp/x/../h", "file:///tmp/h?q#f"] {
        assert!(owns(cwd, &[trajectory(Some(SESSION), &[url])]), "{url}");
    }
    // Neither folder's realpath readable: compared as they are.
    assert!(owns("/gone/h/", &[trajectory(Some(SESSION), &["file:///gone/h"])]));
}

/// FILES:133-139: agy before 1.5 wrote a `.meta` beside its conversation, whose `cwd` has to be the helper's as it is.
#[test]
fn agy_t3code_a35_a_meta_sidecar_owns_by_its_exact_cwd() {
    let owned = |text: &str| files(Os::Linux).owned("/tmp/h", &Read::Meta(text), real);
    assert!(owned(r#"{"cwd":"/tmp/h","other":1}"#));
    for kept in [r#"{"cwd":"/tmp/h/"}"#, r#"{"cwd":"/private/tmp/h"}"#, r#"{"cwd":1}"#, "{}", "not json", ""] {
        assert!(!owned(kept), "{kept}");
    }
}

/// FILES:116-154: Windows compares folders whatever their case, as drive letters come in either.
#[test]
fn agy_t3code_a35_windows_folders_compare_in_any_case() {
    let cwd = r"C:\Users\Ada\AppData\Local\Temp\kiln-antigravity-setup-x";
    let on = |url: &str| files(Os::Windows).owned(cwd, &Read::Rows(&[trajectory(Some(SESSION), &[url])]), |_| None);
    assert!(on("file:///c:/users/ada/AppData/Local/Temp/kiln-antigravity-setup-x"));
    for other in ["file:///D:/Users/Ada/AppData/Local/Temp/kiln-antigravity-setup-x", "file:///Users/Ada", "file:///C:/Users%5CAda", "file://server/share"] {
        assert!(!on(other), "{other}");
    }
    assert_eq!(file_url_path(Os::Windows, "file://server/share/a").as_deref(), Some(r"\\server\share\a"));
}

/// FILES:13, 125-127, 156-167: what is deleted, and that only a UUID v4 names any of it.
#[test]
fn agy_t3code_a35_the_files_that_go_are_the_sessions_own() {
    let removed = |os: Os| -> Vec<(String, bool)> { files(os).removals().into_iter().map(|r| (r.path, r.folder)).collect() };
    let acp = profile(Os::Linux).app_data(Os::Linux);
    let file = |p: String| (p, false);
    assert_eq!(
        removed(Os::Linux),
        [
            file(format!("{acp}/conversations/{SESSION}.db")),
            file(format!("{acp}/conversations/{SESSION}.db-wal")),
            file(format!("{acp}/conversations/{SESSION}.db-shm")),
            file(format!("{acp}/conversations/{SESSION}.db-journal")),
            file(format!("{acp}/conversations/{SESSION}.meta")),
            (format!("{acp}/brain/{SESSION}"), true),
            file(format!("{acp}/annotations/{SESSION}.pbtxt")),
        ]
    );
    assert_eq!(removed(Os::Windows).first().map(|(p, _)| p.clone()), Some(format!(r"{}\conversations\{SESSION}.db", profile(Os::Windows).app_data(Os::Windows))));
    assert_eq!(files(Os::Linux).meta(), format!("{acp}/conversations/{SESSION}.meta"));
    let of = |id: &str| SessionFiles::of(Os::Linux, &profile(Os::Linux), id).is_some();
    assert!(of(SESSION) && of(&SESSION.to_uppercase()));
    for id in ["", "..", "../../x", "session-1", "047c62f6-607b-14db-bfbe-f83b67e9e8b1", "047c62f6-607b-44db-cfbe-f83b67e9e8b1", "047c62f6-607b-44db-bfbe-f83b67e9e8b1 ", "047c62f6607b44dbbfbef83b67e9e8b1"] {
        assert!(!of(id), "{id}");
    }
}

/// PATHS:6-37: the database is read only at its literal path below the profile's realpath, no part a link.
#[test]
fn agy_t3code_a65_a_database_is_read_only_at_its_proven_path() {
    let parts = files(Os::Linux).database();
    let db = format!("/real/p/antigravity-acp/conversations/{SESSION}.db");
    let plain = |p: &str| if p == db { Entry::File } else { Entry::Folder };
    let same = |p: &str| Some(p.to_owned());
    assert_eq!(proven(Os::Linux, "/real/p", &parts, plain, same), Some(db.clone()));
    assert_eq!(proven(Os::Linux, "/real/p", &parts, |p| if p.ends_with("conversations") { Entry::Link } else { plain(p) }, same), None);
    assert_eq!(proven(Os::Linux, "/real/p", &parts, |p| if p == db { Entry::Link } else { plain(p) }, same), None);
    assert_eq!(proven(Os::Linux, "/real/p", &parts, |p| if p == db { Entry::Folder } else { plain(p) }, same), None);
    assert_eq!(proven(Os::Linux, "/real/p", &parts, |_| Entry::Missing, same), None);
    assert_eq!(proven(Os::Linux, "/real/p", &parts, plain, |_| Some("/real/p/another.db".to_owned())), None);
    assert_eq!(proven(Os::Linux, "/real/p", &parts, plain, |_| None), None);
}
