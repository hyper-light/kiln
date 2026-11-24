use super::*;

/// A28: the key is kept for its user alone, with how the account signs in, and read back; a Google account before any.
#[test]
fn agy_t3code_a28_a_sign_in_is_kept_for_its_user_alone() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let (dir, before) = (home.path().join("state"), home.path().join("before"));
    anyhow::ensure!(kept_at(&dir, &before) == Kept::default());
    let key = Kept::new(Method::AgentPlatform, "not-a-real-key", "my-project", "us-central1");
    keep_at(&dir, &before, &key)?;
    anyhow::ensure!(kept_at(&dir, &before) == key);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |p: &Path| std::fs::metadata(p).map(|m| m.permissions().mode() & 0o777);
        anyhow::ensure!(mode(&dir)? == 0o700 && mode(&dir.join(KEPT))? == 0o600);
    }
    anyhow::ensure!(!format!("{key:?}").contains("not-a-real-key"));
    Ok(())
}

/// A Gemini API key a kiln before kept is used until the next sign-in or sign-out, which takes it away.
#[test]
fn agy_t3code_a28_a_key_kept_before_goes_with_the_next_sign_in() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let (dir, before) = (home.path().join("state"), home.path().join("before"));
    std::fs::create_dir_all(&before)?;
    std::fs::write(before.join("method"), "gemini-api-key\n")?;
    std::fs::write(before.join("gemini-api-key"), "not-a-real-key")?;
    anyhow::ensure!(kept_at(&dir, &before) == Kept::new(Method::GeminiApiKey, "not-a-real-key", "", ""));
    keep_at(&dir, &before, &Kept::default())?;
    anyhow::ensure!(kept_at(&dir, &before) == Kept::default() && !before.exists());
    std::fs::create_dir_all(&before)?;
    std::fs::write(before.join("method"), "agent-platform")?;
    anyhow::ensure!(kept_at(&home.path().join("none"), &before) == Kept::default(), "Google Cloud's own credentials are none of kiln's");
    Ok(())
}

/// A29 (ProviderRegistry.test.ts:2126-2177): whether it's signed in is in the account's own folder, for its user alone,
/// and the next kiln reads it back from there, for the method it signs in with and where agy is installed.
#[test]
fn agy_t3code_a29_the_signed_in_state_is_kept_for_the_next_kiln() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let dir = home.path().join("state");
    anyhow::ensure!(recorded_at(&dir, Method::OauthPersonal, true) == SignedIn::Unknown);
    for was in [SignedIn::Yes, SignedIn::No, SignedIn::Yes] {
        record_at(&dir, was, Method::OauthPersonal)?;
        anyhow::ensure!(recorded_at(&dir, Method::OauthPersonal, true) == was, "{was:?}");
    }
    anyhow::ensure!(recorded_at(&dir, Method::AgentPlatform, true) == SignedIn::Unknown);
    anyhow::ensure!(recorded_at(&dir, Method::OauthPersonal, false) == SignedIn::Unknown);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        anyhow::ensure!(std::fs::metadata(dir.join(RECORD))?.permissions().mode() & 0o777 == 0o600);
    }
    std::fs::write(dir.join(RECORD), "{\"signed_in\":")?;
    anyhow::ensure!(recorded_at(&dir, Method::OauthPersonal, true) == SignedIn::Unknown, "one cut short");
    Ok(())
}

/// What a machine is asked reads back as it was asked, in the form docs/wire.md says.
#[test]
fn agy_t3code_a26_the_asks_are_as_the_wire_says() -> anyhow::Result<()> {
    for (ask, json) in [
        (Ask::Status, "\"status\""),
        (Ask::SignIn { method: "oauth-personal".into(), key: String::new(), project: String::new(), location: String::new() }, r#"{"sign_in":{"method":"oauth-personal","key":"","project":"","location":""}}"#),
        (Ask::Follow { flow: "f1".into(), seen: 3 }, r#"{"follow":{"flow":"f1","seen":3}}"#),
        (Ask::Answer { flow: "f1".into(), text: "4/0A".into() }, r#"{"answer":{"flow":"f1","text":"4/0A"}}"#),
        (Ask::Cancel { flow: "f1".into() }, r#"{"cancel":{"flow":"f1"}}"#),
        (Ask::SignOut, "\"sign_out\""),
        (Ask::Refresh, "\"refresh\""),
    ] {
        anyhow::ensure!(serde_json::to_string(&ask)? == json, "{json}");
        anyhow::ensure!(serde_json::to_string(&serde_json::from_str::<Ask>(json)?)? == json, "{json}");
    }
    anyhow::ensure!(matches!(serde_json::from_str::<Ask>(r#"{"sign_in":{"method":"oauth-personal"}}"#)?, Ask::SignIn { key, .. } if key.is_empty()));
    Ok(())
}

/// A27 (antigravityCallback.ts:64-113): the one request agy's listener reads, and what its answer makes of the sign-in.
#[test]
fn agy_t3code_a27_a_redirect_reaches_agys_listener_as_nodes_request_does() -> anyhow::Result<()> {
    use std::io::{Read as _, Write as _};
    for (answer, taken) in [("HTTP/1.0 200 OK\r\nContent-Type: text/html\r\n\r\nSigned in.", true), ("HTTP/1.1 500 Oops\r\nContent-Length: 0\r\n\r\n", false), ("", false)] {
        let agy = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        let port = agy.local_addr()?.port();
        let heard = std::thread::spawn(move || -> std::io::Result<String> {
            let (mut to, _) = agy.accept()?;
            let (mut said, mut chunk) = (Vec::new(), [0u8; 1024]);
            while !said.ends_with(b"\r\n\r\n") {
                match to.read(&mut chunk)? {
                    0 => break,
                    n => said.extend_from_slice(chunk.get(..n).unwrap_or_default()),
                }
            }
            to.write_all(answer.as_bytes())?;
            Ok(String::from_utf8_lossy(&said).into_owned())
        });
        let redirect = format!("http://127.0.0.1:{port}/");
        let pending = wire::link::Link { url: String::new(), redirect: redirect.clone(), state: "owned".into() };
        let callback = account::callback(&pending, &format!("{redirect}?state=owned&code=4/0A")).map_err(|e| anyhow::Error::msg(e.words()))?;
        anyhow::ensure!(forward(&callback).unwrap_or(false) == taken, "{answer:?}");
        let said = heard.join().map_err(|_| anyhow::anyhow!("the listener ended"))??;
        anyhow::ensure!(said == format!("GET /?state=owned&code=4/0A HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"), "{said:?}");
    }
    Ok(())
}

/// A35, A65 (AntigravitySessionFiles.test.ts:97-100): a helper's own session goes from agy 1.5's folders, read from its
/// database; another's stays.
#[test]
fn agy_t3code_a35_a_helpers_own_session_goes_and_anothers_stays() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let dir = std::fs::canonicalize(root.path())?;
    let os = agy_launch::os();
    let profile = Profile { dir: dir.join("profile").to_string_lossy().into_owned(), tmp_root: String::new() };
    let acp = PathBuf::from(profile.app_data(os));
    let cwd = dir.join("helper");
    std::fs::create_dir_all(&cwd)?;
    for folder in ["conversations", "brain", "annotations"] {
        std::fs::create_dir_all(acp.join(folder))?;
    }
    let (own, other) = ("11111111-1111-4111-8111-111111111111", "22222222-2222-4222-8222-222222222222");
    // A length-delimited protobuf field.
    let field = |number: u8, text: &str| -> anyhow::Result<Vec<u8>> {
        let n = text.len();
        let mut out = vec![(number << 3) | 2];
        out.extend(if n < 128 { vec![u8::try_from(n)?] } else { vec![u8::try_from(n % 128)? | 128, u8::try_from(n / 128)?] });
        out.extend_from_slice(text.as_bytes());
        Ok(out)
    };
    for (id, workspace) in [(own, &cwd), (other, &dir)] {
        let db = rusqlite::Connection::open(acp.join("conversations").join(format!("{id}.db")))?;
        db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE trajectory_metadata_blob (data BLOB)")?;
        let uri = format!("file://{}{}", if cfg!(windows) { "/" } else { "" }, workspace.to_string_lossy().trim_start_matches(r"\\?\").replace('\\', "/"));
        let blob = [field(6, id)?, field(7, &uri)?].concat();
        db.execute("INSERT INTO trajectory_metadata_blob VALUES (?1)", [blob])?;
        std::fs::create_dir_all(acp.join("brain").join(id))?;
        std::fs::write(acp.join("annotations").join(format!("{id}.pbtxt")), "")?;
    }
    for id in [own, other, "not-an-id"] {
        forget_session(&profile, id, &cwd.to_string_lossy());
    }
    let there = |id: &str| [acp.join("conversations").join(format!("{id}.db")), acp.join("brain").join(id), acp.join("annotations").join(format!("{id}.pbtxt"))].map(|p| p.exists());
    anyhow::ensure!(there(own) == [false; 3] && there(other) == [true; 3], "{:?} {:?}", there(own), there(other));
    Ok(())
}

fn message(id: &str, text: &str) -> QueueItem {
    QueueItem { id: id.into(), text: text.into(), at: 0, attachments: Vec::new(), overrides: None, reply_to: None }
}

fn refused(core: &Core) -> bool {
    core.effects.is_empty() && core.events().any(|e| matches!(&e.body, Body::Notice { text, .. } if text == account::ONLY_A_PERSON))
}

/// A30 (ProviderTurnStartService.test.ts:3341-3405; ProviderAuthService.ts:308-330): a person's own `/logout` signs out,
/// shown and never sent; one an agent, a goal, kiln or a skill sent is refused; anything more than `/logout` goes to agy.
#[test]
fn agy_t3code_a30_only_a_persons_own_logout_signs_out() {
    let mut core = Core::new();
    assert_eq!(takes_logout(&mut core, &message("m1", "  /logout\n"), false), Chat::SignsOut);
    assert_eq!(core.effects, [Effect::AgySignOut]);
    assert_eq!(core.state.delivery.get("m1"), Some(&Delivery::Cancelled));
    assert!(core.events().any(|e| e.id == "m1" && matches!(&e.body, Body::User { text, .. } if text.trim() == "/logout")));

    let others = [queued::from_agent("a1"), queued::made(queued::GOAL), queued::made(queued::NEWS), "kiln-plan-1".into(), "kiln-keep-1".into(), "opening".into()];
    for id in &others {
        let mut core = Core::new();
        core.agent_opening = Some("opening".into());
        assert!(matches!(takes_logout(&mut core, &message(id, "/logout"), false), Chat::Refused(_)), "{id}");
        assert!(refused(&core) && core.state.delivery.get(id) == Some(&Delivery::Cancelled), "{id}");
    }
    let mut core = Core::new();
    assert!(matches!(takes_logout(&mut core, &message("m1", "/logout"), true), Chat::Refused(_)));
    assert!(refused(&core), "a skill a person ran");

    for text in ["/logout now", "/login", "please /logout"] {
        let mut core = Core::new();
        assert_eq!(takes_logout(&mut core, &message("m1", text), false), Chat::ToAgy, "{text}");
        assert!(core.effects.is_empty() && core.state.delivery.is_empty());
    }
}

/// A30: whoever the session's inbox took a message down as from is whose it is, whatever id it came under: an agent's
/// broadcast or command has one like a person's.
#[test]
fn agy_t3code_a30_the_sender_the_inbox_took_down_decides() -> anyhow::Result<()> {
    use crate::harness::admission::{Input, Lease, PhysicalBudget, Stage};
    for (peer, signs_out) in [("admin", true), ("user:u1", true), ("owner", true), ("", true), ("agent:a1", false), ("server", false), ("job:leg1", false)] {
        let records = Arc::new(kiln_seams::records::SimRecords::new());
        let inbox = Arc::new(crate::harness::inbox::Inbox::new(records, crate::harness::inbox::Limits::default()));
        let input = Input::new(0, PhysicalBudget::new(1024), inbox);
        let lease = Lease { message: "m1".into(), peer: peer.into(), epoch: 0, bytes: 8, stage: Stage::Queued, token: None, handoff: None };
        input.controller.lock().restore(lease).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let mut core = Core::new();
        core.input = Some(input);
        let chat = takes_logout(&mut core, &message("m1", "/logout"), false);
        anyhow::ensure!((chat == Chat::SignsOut) == signs_out && refused(&core) != signs_out, "{peer}: {chat:?}");
    }
    Ok(())
}

#[cfg(unix)]
mod stand_in {
    use super::*;

    /// A stand-in agy: `script`, in its own folders.
    fn own(dir: &Path, script: &str) -> anyhow::Result<Own> {
        use std::os::unix::fs::PermissionsExt as _;
        let (cwd, run) = (dir.join("cwd"), dir.join("run"));
        for d in [&cwd, &run] {
            std::fs::create_dir_all(d)?;
        }
        let program = dir.join("agy");
        std::fs::write(&program, format!("#!/bin/sh\n{script}"))?;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700))?;
        let mut command = std::process::Command::new(program);
        command.current_dir(dir);
        Ok(Own { p: crate::proc::spawn_duplex(command)?, run: RunDir::of(&run), cwd, since: Since::default(), session: None, out: Vec::new(), scanned: 0, out_open: true, err_open: true, exit: None })
    }

    fn a_minute() -> Until {
        Until::within(Duration::from_secs(60), rt::Shutdown::new())
    }

    fn words(ended: Ended) -> String {
        match ended {
            Ended::Failed(Failure::Said(words)) => words,
            Ended::Failed(why) => format!("{why:?}"),
            Ended::Stopped => "stopped".to_owned(),
        }
    }

    const LINK: &str = "https://accounts.google.com/o/oauth2/auth?response_type=code&redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback&state=s";

    /// A26 (DRV:454-492): `--login`'s link is found in its trimmed stdout, its stderr passed over; the code is one line of
    /// its stdin, which then closes; and only exit 0 is a sign-in.
    #[test]
    fn agy_t3code_a26_login_takes_the_code_and_then_the_end_of_its_input() -> anyhow::Result<()> {
        rt::block_on(async {
            for (code, expected) in [("4/0Ab-code", None), ("wrong", Some(account::LOGIN_FAILED))] {
                let dir = tempfile::tempdir()?;
                let script = format!("echo noise >&2\necho 'Open this link in a browser:'\necho '  {LINK}  '\nread -r code\nif read -r more; then exit 9; fi\n[ \"$code\" = '4/0Ab-code' ]\n");
                let mut agy = own(dir.path(), &script)?;
                let (give, codes) = queue::unbounded::<String>(&crate::memory::owners::CHANNELS);
                let _ = give.try_send(code.to_owned());
                let kept = Kept::default();
                let done = code_login(&mut agy, &SignIn { id: "none under way", kept: &kept, codes: &codes }, &a_minute()).await;
                let said = done.err().map(words);
                anyhow::ensure!(said.as_deref() == expected, "{code}: {said:?}");
                agy.close(false).await;
                anyhow::ensure!(!dir.path().join("cwd").exists() && !dir.path().join("run").exists(), "its folders go with it");
            }
            Ok(())
        })
    }

    /// A30 (AUTH:611-620): a sign-out's helper waits for `initialize`'s answer, then sends `logout`, and nothing before.
    #[test]
    fn agy_t3code_a30_a_sign_out_waits_for_each_answer() -> anyhow::Result<()> {
        rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let script = concat!(
                "read -r first; printf '%s\\n' \"$first\" > asked\n",
                "printf '%s\\n' '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":1,\"agentInfo\":{\"name\":\"agy\",\"version\":\"1.5.14\"},\"agentCapabilities\":{\"auth\":{\"logout\":{}}}}}'\n",
                "read -r second; printf '%s\\n' \"$second\" >> asked\n",
                "printf '%s\\n' '{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{}}'\n",
                "read -r third\n",
            );
            let mut agy = own(dir.path(), script)?;
            let mut helper = Helper::new(Task::Logout, Method::OauthPersonal, VERSION, false);
            let (done, force) = drive(&mut agy, &mut helper, &a_minute(), None).await;
            agy.close(force).await;
            anyhow::ensure!(done.map_err(words) == Ok(Vec::new()) && !force);
            let asked = std::fs::read_to_string(dir.path().join("asked"))?;
            let methods: Vec<String> = asked.lines().map(|l| serde_json::from_str::<serde_json::Value>(l).ok().and_then(|v| Some(v.get("method")?.as_str()?.to_owned())).unwrap_or_default()).collect();
            anyhow::ensure!(methods == ["initialize", "logout"], "{methods:?}");
            anyhow::ensure!(asked.lines().nth(1) == Some(r#"{"jsonrpc":"2.0","method":"logout","params":{},"id":2}"#), "{asked}");
            Ok(())
        })
    }

    /// A process that ends before it answers, and one its operation is stopped over, each end it.
    #[test]
    fn agy_t3code_a30_an_operation_ends_with_its_process_and_with_its_stop() -> anyhow::Result<()> {
        rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let mut agy = own(dir.path(), "read -r first\nexit 3\n")?;
            let mut helper = Helper::new(Task::Logout, Method::OauthPersonal, VERSION, false);
            let (done, _) = drive(&mut agy, &mut helper, &a_minute(), None).await;
            agy.close(false).await;
            anyhow::ensure!(matches!(done, Err(Ended::Failed(Failure::Exited { code: Some(3), .. }))));

            let dir = tempfile::tempdir()?;
            let mut agy = own(dir.path(), "read -r first\nread -r second\n")?;
            let mut helper = Helper::new(Task::Logout, Method::OauthPersonal, VERSION, false);
            let until = a_minute();
            let stop = until.stop.clone();
            drop(rt::spawn(async move { stop.cancel() }));
            let (done, _) = drive(&mut agy, &mut helper, &until, None).await;
            anyhow::ensure!(matches!(done, Err(Ended::Stopped)));
            let pid = agy.p.pid;
            agy.close(false).await;
            anyhow::ensure!(!crate::os::pid_alive(pid), "it closes it");
            Ok(())
        })
    }

    /// A26, A30: a sign-in and a sign-out wait until no process of the account's is left.
    #[test]
    fn agy_t3code_a30_the_accounts_processes_are_stopped_and_waited_for() -> anyhow::Result<()> {
        rt::block_on(async {
            let session = Running::adopted();
            let held = session.clone();
            let ended = rt::spawn(async move {
                stopped(Some(&held)).await;
                true
            });
            let stopping = rt::spawn(stop_all());
            anyhow::ensure!(ended.await == Ok(true), "it was told to stop");
            anyhow::ensure!(!alive().is_empty(), "and is waited for");
            drop(session);
            anyhow::ensure!(stopping.await == Ok(()) && alive().is_empty());
            Ok(())
        })
    }
}
