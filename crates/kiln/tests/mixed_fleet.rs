//! A mixed fleet (docs/ci.md W22-AC09): a server at this version, its own runner at this version,
//! and an older runner without `CAP_CI2` (either simulated over QUIC or built from `main` before
//! the CI work via `KILN_OLD_BIN`). Legacy CI v1 execution is retired: the server never emits
//! `ServerMsg::Assign`, `ServerMsg::Assign` (index 2) and `CAP_CI2` (bit 10) remain append-only
//! wire tombstones, a CI engine leg only the old runner could take waits with `capability`, naming
//! it, and one the new runner can take runs there without failing because of the mix.

#![cfg(unix)]

mod common;

use std::net::SocketAddr;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::{Options, machine, start};
use kiln::net::{Kind, NetEvent, Out, SERVER_PEER};
use kiln::proto::{self, AgentMsg, Assignment, PlannedJob, Resources, ServerMsg};
use serde_json::Value;

fn git(dir: &Path, args: &[&str]) -> anyhow::Result<()> {
    let o = Command::new("git").arg("-C").arg(dir).args(args).env("GIT_AUTHOR_NAME", "T").env("GIT_AUTHOR_EMAIL", "t@example.com").env("GIT_COMMITTER_NAME", "T").env("GIT_COMMITTER_EMAIL", "t@example.com").output()?;
    anyhow::ensure!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    Ok(())
}

/// The old runner, killed when the test ends.
struct Old(Child);

impl Drop for Old {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn get(port: u16, admin: &str, path: &str) -> anyhow::Result<Value> {
    let (_, body) = common::http(port, "GET", path, admin, None)?;
    Ok(serde_json::from_str(&body).unwrap_or_default())
}

/// Wire tombstones (`ServerMsg::Assign` at index 2, `CAP_CI2` at bit 10, `Hello.dedicated_job`)
/// and mixed-fleet `CAP_CI2` compatibility: a runner connecting without `CAP_CI2` never receives
/// legacy `ServerMsg::Assign`, and a leg only its labels match waits with `capability`, naming it.
#[test]
fn w22_ac09_cap_ci2_and_legacy_assign_tombstone() -> anyhow::Result<()> {
    // Append-only wire invariants: never renumber CAP_CI2 (bit 10) or ServerMsg::Assign (index 2).
    assert_eq!(proto::CAP_CI2, 1 << 10);
    let assign = ServerMsg::Assign(Box::new(Assignment {
        job_id: "legacy-1".into(),
        run_id: "run-1".into(),
        repo: "acme/legacy".into(),
        clone_url: String::new(),
        sha: "deadbeef".into(),
        branch: "main".into(),
        event: "push".into(),
        run_number: 1,
        attempt: 1,
        spec: PlannedJob {
            key: "build".into(),
            spec_id: "build".into(),
            display: "build".into(),
            needs: Vec::new(),
            labels: Vec::new(),
            image: None,
            toolchain: None,
            env: Default::default(),
            timeout_minutes: 30,
            retries: 0,
            exclusive: false,
            resources: Resources::default(),
            artifacts: Vec::new(),
            cache: Vec::new(),
            condition: None,
            requires: Vec::new(),
            steps: Vec::new(),
            without_requires: false,
        },
        secrets: Vec::new(),
        job_token: String::new(),
        server_url: "http://127.0.0.1:7170".into(),
    }));
    let wire = proto::encode(&assign)?;
    assert_eq!(wire.first().copied(), Some(2), "ServerMsg::Assign must remain postcard index 2");
    assert_eq!(proto::read_server(&wire).map_err(|e| anyhow::anyhow!("{e:?}"))?, assign);
    let hello = proto::Hello {
        protocol: proto::VERSION,
        name: "legacy-old".into(),
        labels: vec!["old".into()],
        slots: 1,
        hostname: "legacy-old".into(),
        os: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
        version: "0.0.0-old".into(),
        ephemeral: false,
        dedicated_job: Some("j-tombstone".into()),
        running: Vec::new(),
        terminal: false,
    };
    let hello_wire = proto::encode(&AgentMsg::Hello(hello.clone()))?;
    assert_eq!(proto::read_agent(&hello_wire).map_err(|e| anyhow::anyhow!("{e:?}"))?, AgentMsg::Hello(hello));
    let reject = AgentMsg::Reject { job: "legacy-1".into(), reason: "legacy CI v1 retired".into() };
    assert_eq!(proto::read_agent(&proto::encode(&reject)?).map_err(|e| anyhow::anyhow!("{e:?}"))?, reject);

    // Live mixed fleet against a real server: one modern runner (with CAP_CI2) + one peer without CAP_CI2.
    let dir = tempfile::tempdir()?;
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo)?;
    std::fs::write(repo.join("README.md"), "mixed\n")?;
    git(&repo, &["init", "-q", "-b", "main"])?;
    git(&repo, &["add", "."])?;
    git(&repo, &["commit", "-qm", "start"])?;
    let extra = format!("[[repos]]\nname = \"acme/mixed-wire\"\nclone_url = \"file://{}\"\nbranches = [\"main\"]\npoll_seconds = 1\n", repo.display());
    let s = start(dir.path(), &Options { agent: true, ci: "", extra: &extra })?;
    let (port, admin) = (s.port, s.admin.clone());

    // Wait for first poll on the workflow-less initial commit.
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let (_, body) = common::http(port, "GET", "/api/repos", &admin, None)?;
        if body.contains("acme/mixed-wire") && !body.contains("\"last_polled_at\":null") {
            break;
        }
        anyhow::ensure!(Instant::now() < deadline, "never polled: {body}\n{}", s.log());
        std::thread::sleep(Duration::from_millis(200));
    }

    // Connect a peer that advertises labels=["old"] and caps=0 (no CAP_CI2).
    let pki = kiln::pki::Pki::open(&dir.path().join("data/pki"))?;
    let leaf = pki.issue_local("old-wire-runner")?;
    let (fan, loops) = kiln::wire::fan::Fan::with(kiln::wire::fan::InOrder, 1, kiln::net::EVENTS_BYTES);
    let net = kiln::net::start_with(
        kiln::net::Spec { bind: "127.0.0.1:0".parse()?, ca_der: pki.ca_der.clone(), leaf, server: false, dial_deadline: kiln::net::DIAL_DEADLINE, revoked_keys: Vec::new(), revoked_serials: Vec::new() },
        kiln::net::OUT_BYTES,
        Box::new(fan),
    )?;
    let events = loops.queues.into_iter().next().ok_or_else(|| anyhow::anyhow!("no fan loop"))?;
    let addr: SocketAddr = format!("127.0.0.1:{}", s.quic).parse()?;
    let dial = net.clone();
    kiln::rt::block_on(async move {
        dial.command(Out::Connect { addr }).await;
        Ok(())
    })?;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match events.try_recv().map(|r| r.ev) {
            Ok(NetEvent::Connected { .. }) => break,
            Ok(_) => {}
            Err(_) => {
                anyhow::ensure!(Instant::now() < deadline, "old-wire-runner never connected");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
    let old_hello = proto::Hello {
        protocol: proto::VERSION,
        name: "old-wire-runner".into(),
        labels: vec!["old".into()],
        slots: 1,
        hostname: "old-wire-runner".into(),
        os: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
        version: "0.0.0-old".into(),
        ephemeral: false,
        dedicated_job: None,
        running: Vec::new(),
        terminal: false,
    };
    anyhow::ensure!(net.try_send(SERVER_PEER, proto::LANE_CONTROL, Kind::Control, proto::encode(&AgentMsg::Hello(old_hello))?));
    anyhow::ensure!(net.try_send(SERVER_PEER, proto::LANE_CONTROL, Kind::Control, proto::encode(&AgentMsg::Caps { caps: 0 })?));
    let mut saw_welcome = false;
    let mut saw_legacy_assign = false;
    let deadline = Instant::now() + Duration::from_secs(60);
    while !saw_welcome {
        while let Ok(r) = events.try_recv() {
            if let NetEvent::Frame { data, .. } = r.ev
                && let Ok(m) = proto::read_server(&data)
            {
                if matches!(m, ServerMsg::Welcome { .. }) {
                    saw_welcome = true;
                }
                if matches!(m, ServerMsg::Assign(_)) {
                    saw_legacy_assign = true;
                }
            }
        }
        anyhow::ensure!(Instant::now() < deadline, "old-wire-runner never welcomed");
        std::thread::sleep(Duration::from_millis(20));
    }

    // Push a workflow: one leg for the modern local runner, one leg only matching the old runner's label.
    std::fs::create_dir_all(repo.join(".github/workflows"))?;
    std::fs::write(
        repo.join(".github/workflows/v2.yml"),
        "name: v2\non: push\njobs:\n  on-new:\n    runs-on: [self-hosted, local]\n    steps:\n      - run: echo \"v2 ran here\"\n  old-only:\n    runs-on: [self-hosted, old]\n    steps:\n      - run: echo never\n",
    )?;
    git(&repo, &["add", "."])?;
    git(&repo, &["commit", "-qm", "workflow"])?;

    let deadline = Instant::now() + Duration::from_secs(180);
    let (on_new, old_only) = loop {
        while let Ok(r) = events.try_recv() {
            if let NetEvent::Frame { data, .. } = r.ev
                && matches!(proto::read_server(&data), Ok(ServerMsg::Assign(_)))
            {
                saw_legacy_assign = true;
            }
        }
        let runs = get(port, &admin, "/api/ci/runs?repo=acme/mixed-wire&limit=5")?;
        if let Some(id) = runs.get("runs").and_then(Value::as_array).and_then(|r| r.first()).and_then(|r| r.get("id")).and_then(Value::as_str) {
            let detail = get(port, &admin, &format!("/api/ci/runs/{id}"))?;
            let legs = detail.get("legs").and_then(Value::as_array).cloned().unwrap_or_default();
            let leg = |k: &str| legs.iter().find(|l| l.get("key").and_then(Value::as_str) == Some(k)).cloned();
            if let (Some(a), Some(b)) = (leg("on-new"), leg("old-only"))
                && a.get("conclusion").and_then(Value::as_str).is_some()
                && b.get("wait_reason").is_some_and(|w| !w.is_null())
            {
                break (a, b);
            }
        }
        anyhow::ensure!(Instant::now() < deadline, "the engine's legs didn't settle: {runs}\n{}", s.log());
        std::thread::sleep(Duration::from_millis(300));
    };
    assert!(!saw_legacy_assign, "server must never emit retired legacy ServerMsg::Assign");
    assert_eq!(on_new.get("conclusion").and_then(Value::as_str), Some("success"), "{on_new}");
    assert_ne!(on_new.get("runner").and_then(Value::as_str), Some("old-wire-runner"), "{on_new}");
    let why = old_only.get("wait_reason").cloned().unwrap_or_default();
    assert_eq!(why.get("reason").and_then(Value::as_str), Some("capability"), "{old_only}");
    assert!(why.get("runners").and_then(Value::as_array).is_some_and(|r| r.iter().any(|n| n.as_str() == Some("old-wire-runner"))), "it names the old runner: {why}");
    assert!(old_only.get("conclusion").is_none_or(Value::is_null), "it waits, never fails: {old_only}");
    Ok(())
}

#[test]
fn w22_ac09_mixed_fleet() -> anyhow::Result<()> {
    let Some(old) = std::env::var_os("KILN_OLD_BIN") else {
        eprintln!("w22_ac09_mixed_fleet: set KILN_OLD_BIN to a kiln built from main before the CI work (edc9ae8)");
        return Ok(());
    };
    let dir = tempfile::tempdir()?;
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo)?;
    std::fs::write(repo.join("README.md"), "start\n")?;
    git(&repo, &["init", "-q", "-b", "main"])?;
    git(&repo, &["add", "."])?;
    git(&repo, &["commit", "-qm", "start"])?;
    let extra = format!("[[repos]]\nname = \"acme/mixed\"\nclone_url = \"file://{}\"\nbranches = [\"main\"]\npoll_seconds = 1\n", repo.display());
    let s = start(dir.path(), &Options { agent: true, ci: "", extra: &extra })?;
    let (port, admin) = (s.port, s.admin.clone());
    let join = std::fs::read_to_string(dir.path().join("data/join.token"))?.trim().to_owned();
    // The old runner joins as runners did then (no CAP_CI2).
    let home = dir.path().join("old-home");
    std::fs::create_dir_all(&home)?;
    let log = std::fs::File::create(dir.path().join("old-agent.log"))?;
    let child = Command::new(&old)
        .args(["agent", "--server", &format!("http://127.0.0.1:{port}"), "--token", &join, "--name", "old-runner", "--labels", "old", "--no-terminal"])
        .env("KILN_MACHINE_ID", "old-runner")
        .arg("--work-dir")
        .arg(dir.path().join("old-work"))
        .arg("--state-dir")
        .arg(dir.path().join("old-state"))
        .env("HOME", &home)
        .env("NO_COLOR", "1")
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log))
        .spawn()?;
    let _old = Old(child);
    let old_log = || std::fs::read_to_string(dir.path().join("old-agent.log")).unwrap_or_default();
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let agents = get(port, &admin, "/api/agents")?;
        let list = agents.as_array().cloned().or_else(|| agents.get("agents").and_then(Value::as_array).cloned()).unwrap_or_default();
        if list.iter().any(|a| a.get("name").and_then(Value::as_str) == Some(machine("old-runner").as_str()) && a.get("connected").and_then(Value::as_bool).unwrap_or(true)) {
            break;
        }
        anyhow::ensure!(Instant::now() < deadline, "the old runner never connected: {agents}\n{}\n{}", old_log(), s.log());
        std::thread::sleep(Duration::from_millis(500));
    }
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let (_, body) = common::http(port, "GET", "/api/repos", &admin, None)?;
        if body.contains("acme/mixed") && !body.contains("\"last_polled_at\":null") {
            break;
        }
        anyhow::ensure!(Instant::now() < deadline, "never polled: {body}");
        std::thread::sleep(Duration::from_millis(300));
    }
    std::fs::create_dir_all(repo.join(".github/workflows"))?;
    std::fs::write(
        repo.join(".github/workflows/v2.yml"),
        "name: v2\non: push\njobs:\n  on-new:\n    runs-on: [self-hosted, local]\n    steps:\n      - run: echo \"v2 ran here\"\n  old-only:\n    runs-on: [self-hosted, old]\n    steps:\n      - run: echo never\n",
    )?;
    git(&repo, &["add", "."])?;
    git(&repo, &["commit", "-qm", "go"])?;
    // The engine: on-new ran on the new runner; old-only waits for a newer kiln on the old one.
    let deadline = Instant::now() + Duration::from_secs(300);
    let (on_new, old_only) = loop {
        let runs = get(port, &admin, "/api/ci/runs?repo=acme/mixed&limit=5")?;
        if let Some(id) = runs.get("runs").and_then(Value::as_array).and_then(|r| r.first()).and_then(|r| r.get("id")).and_then(Value::as_str) {
            let detail = get(port, &admin, &format!("/api/ci/runs/{id}"))?;
            let legs = detail.get("legs").and_then(Value::as_array).cloned().unwrap_or_default();
            let leg = |k: &str| legs.iter().find(|l| l.get("key").and_then(Value::as_str) == Some(k)).cloned();
            if let (Some(a), Some(b)) = (leg("on-new"), leg("old-only"))
                && a.get("conclusion").and_then(Value::as_str).is_some()
                && b.get("wait_reason").is_some_and(|w| !w.is_null())
            {
                break (a, b);
            }
        }
        anyhow::ensure!(Instant::now() < deadline, "the engine's legs didn't settle: {runs}\n{}", s.log());
        std::thread::sleep(Duration::from_millis(500));
    };
    assert_eq!(on_new.get("conclusion").and_then(Value::as_str), Some("success"), "{on_new}");
    assert_ne!(on_new.get("runner").and_then(Value::as_str), Some(machine("old-runner").as_str()), "{on_new}");
    let why = old_only.get("wait_reason").cloned().unwrap_or_default();
    assert_eq!(why.get("reason").and_then(Value::as_str), Some("capability"), "{old_only}");
    assert!(why.get("runners").and_then(Value::as_array).is_some_and(|r| r.iter().any(|n| n.as_str() == Some(machine("old-runner").as_str()))), "it names the old runner: {why}");
    assert!(old_only.get("conclusion").is_none_or(Value::is_null), "it waits, never fails: {old_only}");
    Ok(())
}
