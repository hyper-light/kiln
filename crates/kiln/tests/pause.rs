//! W26-R22 (docs/ci.md): Pause freezes a running leg where it runs and Resume lets it go on, over
//! HTTP, on a server with a runner of its own (`local`, 2 slots, which says it can freeze a leg:
//! Unix). A `.kiln/` workflow's leg (`first`) and a GitHub workflow's leg (`slow`) each count ten
//! seconds, a tick a second, into a file. Paused, each reads paused, its step's processes are
//! frozen (their cgroup's `cgroup.freeze` says 1, or, with no cgroup to write, they're stopped)
//! and no tick comes; resumed, each runs on and finishes. `slow`'s step may take 15 s: paused
//! 12 s of its run, it passes after more than that all told, its time limit stopped while it was
//! paused. A third workflow's leg (`then`), queued while both slots are held and paused while it
//! waits, isn't dispatched once both slots free up, until it's resumed; one that has ended can't
//! be paused, and says so.

#![cfg(unix)]

mod common;

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use common::{Options, Server, http, start};
use serde_json::{Value, json};

fn git(dir: &Path, args: &[&str]) -> anyhow::Result<()> {
    let o = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "T")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "T")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .output()?;
    anyhow::ensure!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    Ok(())
}

fn get(s: &Server, path: &str) -> anyhow::Result<Value> {
    let (_, body) = http(s.port, "GET", path, &s.admin, None)?;
    Ok(serde_json::from_str(&body).unwrap_or_default())
}

fn post(s: &Server, path: &str, body: &Value) -> anyhow::Result<(u16, Value)> {
    let (st, body) = http(s.port, "POST", path, &s.admin, Some(body))?;
    Ok((st, serde_json::from_str(&body).unwrap_or_default()))
}

/// Waits until `f` has what's waited for, at most `secs`.
fn until<T>(s: &Server, secs: u64, what: &str, mut f: impl FnMut() -> anyhow::Result<Result<T, String>>) -> anyhow::Result<T> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        match f()? {
            Ok(v) => return Ok(v),
            Err(why) => anyhow::ensure!(Instant::now() < deadline, "waited {secs}s for {what}: {why}\n--- the server:\n{}", s.log()),
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn text<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or_default()
}

/// A run's legs (`jobs` or `legs`) by key.
fn by_key(list: Option<&Vec<Value>>) -> std::collections::HashMap<String, Value> {
    list.into_iter().flatten().map(|j| (text(j, "key").to_owned(), j.clone())).collect()
}

/// The answer's word for leg `id`, from `{ jobs: [{ job, <field>, why? }] }`.
fn said(v: &Value, id: &str, field: &str) -> (bool, String) {
    let one = v.get("jobs").and_then(Value::as_array).and_then(|a| a.iter().find(|j| text(j, "job") == id)).cloned().unwrap_or_default();
    (one.get(field).and_then(Value::as_bool).unwrap_or(false), text(&one, "why").to_owned())
}

fn ticks(marks: &Path, name: &str) -> usize {
    std::fs::read_to_string(marks.join(name)).map(|t| t.lines().filter(|l| l.starts_with("tick")).count()).unwrap_or(0)
}

/// How leg `id`'s step processes stand: on Linux, each one's cgroup freezer (`freeze=1`: frozen)
/// where it has a cgroup of its leg's, else its `/proc/<pid>/stat` (`state=T`: stopped), found by
/// `KILN_LEG={id}` in their environment; on macOS/BSD (where SIP blocks reading `/bin/sh` environ),
/// every process in the step's process group (recorded in `pid_file`) via `ps` (`state=T`).
#[cfg(target_os = "linux")]
fn frozen_state(id: &str, _pid_file: &Path) -> Vec<(u32, String)> {
    let mark = format!("KILN_LEG={id}");
    let mut out = Vec::new();
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else { continue };
        let Ok(env) = std::fs::read(format!("/proc/{pid}/environ")) else { continue };
        if !env.split(|b| *b == 0).any(|v| v == mark.as_bytes()) {
            continue;
        }
        let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap_or_default();
        let path = cgroup.lines().find_map(|l| l.strip_prefix("0::")).unwrap_or_default().trim().to_owned();
        let state = if path.contains("/kiln-jobs-") {
            format!("freeze={}", std::fs::read_to_string(format!("/sys/fs/cgroup{path}/cgroup.freeze")).unwrap_or_default().trim())
        } else {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
            format!("state={}", stat.rsplit_once(')').and_then(|(_, r)| r.split_whitespace().next()).unwrap_or("?"))
        };
        out.push((pid, state));
    }
    out
}

#[cfg(not(target_os = "linux"))]
fn frozen_state(_id: &str, pid_file: &Path) -> Vec<(u32, String)> {
    let Ok(root) = std::fs::read_to_string(pid_file).ok().and_then(|s| s.trim().parse::<u32>().ok()).ok_or(()) else {
        return Vec::new();
    };
    let Ok(o) = Command::new("ps").args(["-x", "-o", "pid=,pgid=,ppid=,stat="]).output() else { return Vec::new() };
    let mut out = Vec::new();
    for line in String::from_utf8_lossy(&o.stdout).lines() {
        let mut cols = line.split_whitespace();
        let (Some(pid_s), Some(pgid_s), Some(ppid_s), Some(stat)) = (cols.next(), cols.next(), cols.next(), cols.next()) else {
            continue;
        };
        let (Ok(pid), Ok(pgid), Ok(ppid)) = (pid_s.parse::<u32>(), pgid_s.parse::<u32>(), ppid_s.parse::<u32>()) else {
            continue;
        };
        if pid != root && pgid != root && ppid != root {
            continue;
        }
        let state = if stat.contains('T') { "state=T".to_owned() } else { format!("state={stat}") };
        out.push((pid, state));
    }
    out
}

#[test]
fn w26_r22_a_running_job_paused_is_frozen_in_place_and_goes_on_when_resumed() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    let repo = dir.join("repo");
    let marks = dir.join("marks");
    std::fs::create_dir_all(&repo)?;
    std::fs::create_dir_all(&marks)?;
    // The first commit runs nothing: the workflows come with the second, so each runs once.
    std::fs::write(repo.join("README.md"), "pause\n")?;
    git(&repo, &["init", "-q", "-b", "main"])?;
    git(&repo, &["add", "."])?;
    git(&repo, &["commit", "-qm", "start"])?;
    std::fs::create_dir_all(repo.join(".kiln"))?;
    std::fs::create_dir_all(repo.join(".github/workflows"))?;
    let count = |name: &str| format!("echo $$ > {}; for i in 1 2 3 4 5 6 7 8 9 10; do echo tick $i >> {}; sleep 1; done", marks.join(format!("{name}.pid")).display(), marks.join(name).display());
    std::fs::write(
        repo.join(".kiln/pipeline.yaml"),
        format!(
            "name: kiln-wf\non:\n  push:\n    branches: [main]\njobs:\n  first:\n    runs-on: [self-hosted, local]\n    steps: [{{run: '{}'}}]\n",
            count("kiln")
        ),
    )?;
    std::fs::write(
        repo.join(".kiln/after.yaml"),
        format!(
            "name: after\non: workflow_dispatch\njobs:\n  then:\n    runs-on: [self-hosted, local]\n    steps: [{{run: 'echo then >> {}'}}]\n",
            marks.join("then").display()
        ),
    )?;
    std::fs::write(repo.join(".github/workflows/v2.yml"), format!("name: v2\non: push\njobs:\n  slow:\n    runs-on: [self-hosted, local]\n    steps:\n      - run: '{}'\n        timeout-minutes: 0.25\n", count("v2")))?;
    let extra = format!("[[repos]]\nname = \"acme/pause\"\nclone_url = \"file://{}\"\nbranches = [\"main\"]\npoll_seconds = 1\n", repo.display());
    let s = start(dir, &Options { agent: true, ci: "", extra: &extra })?;
    let repo_id = until(&s, 120, "the repository's first poll", || {
        let repos = get(&s, "/api/repos")?;
        let found = repos.as_array().into_iter().flatten().find(|r| text(r, "name") == "acme/pause" && r.get("last_polled_at").is_some_and(Value::is_i64));
        Ok(match found {
            Some(r) => Ok(text(r, "id").to_owned()),
            None => Err(repos.to_string()),
        })
    })?;
    git(&repo, &["add", "."])?;
    git(&repo, &["commit", "-qm", "go"])?;

    // Both counting: `.kiln/`'s `first` and `.github/workflows/`'s `slow` occupy both slots on `local`.
    let runs = |pipeline: &'static str| {
        let s = &s;
        move || -> anyhow::Result<Option<String>> {
            let runs = get(s, "/api/runs?repo=acme/pause")?;
            let list = runs.as_array().cloned().or_else(|| runs.get("runs").and_then(Value::as_array).cloned()).unwrap_or_default();
            Ok(list.iter().find(|r| text(r, "pipeline") == pipeline).map(|r| text(r, "id").to_owned()))
        }
    };
    let (kiln_run, v2_run) = until(&s, 180, "both runs counting", || {
        let (a, b) = (runs("kiln-wf")()?, runs("v2")()?);
        Ok(match (a, b) {
            (Some(a), Some(b)) if ticks(&marks, "kiln") >= 2 && ticks(&marks, "v2") >= 2 => Ok((a, b)),
            other => Err(format!("{other:?}, ticks {} and {}", ticks(&marks, "kiln"), ticks(&marks, "v2"))),
        })
    })?;
    let kiln_jobs = |s: &Server| -> anyhow::Result<std::collections::HashMap<String, Value>> { Ok(by_key(get(s, &format!("/api/runs/{kiln_run}"))?.get("jobs").and_then(Value::as_array))) };
    let v2 = |s: &Server| -> anyhow::Result<std::collections::HashMap<String, Value>> { Ok(by_key(get(s, &format!("/api/ci/runs/{v2_run}"))?.get("legs").and_then(Value::as_array))) };
    let first = kiln_jobs(&s)?.get("first").map(|j| text(j, "id").to_owned()).unwrap_or_default();
    let slow = v2(&s)?.get("slow").map(|j| text(j, "id").to_owned()).unwrap_or_default();
    anyhow::ensure!(!first.is_empty() && !slow.is_empty(), "first={first} slow={slow}");

    // Pause both running legs while they hold both of `local`'s slots.
    let (st, v) = post(&s, &format!("/api/runs/{kiln_run}/pause"), &json!({ "jobs": [first] }))?;
    anyhow::ensure!(st == 200 && said(&v, &first, "paused").0, "kiln pause: {st} {v}");
    let (st, v) = post(&s, &format!("/api/runs/{v2_run}/pause"), &json!({ "jobs": [slow] }))?;
    anyhow::ensure!(st == 200 && said(&v, &slow, "paused").0, "the engine's pause: {st} {v}");
    let paused_at = Instant::now();
    anyhow::ensure!(kiln_jobs(&s)?.get("first").is_some_and(|j| j.get("paused_at").is_some_and(Value::is_i64) && text(j, "status") == "running"), "first reads paused, running: {:?}", kiln_jobs(&s)?.get("first"));
    anyhow::ensure!(v2(&s)?.get("slow").is_some_and(|j| j.get("paused_at").is_some_and(Value::is_i64)), "slow reads paused: {:?}", v2(&s)?.get("slow"));

    // While both slots are occupied by paused `first` and `slow`, dispatch `after` so `then` queues
    // immediately, then pause `then` while it waits in the queue.
    let (st, triggered) = post(&s, &format!("/api/repos/{repo_id}/trigger"), &json!({ "pipeline": "after" }))?;
    anyhow::ensure!(st == 200, "trigger after: {st} {triggered}");
    let after_run = triggered.as_array().and_then(|a| a.first()).map(|r| text(r, "id").to_owned()).unwrap_or_default();
    anyhow::ensure!(!after_run.is_empty(), "trigger returned no run: {triggered}");
    let after_jobs = |s: &Server| -> anyhow::Result<std::collections::HashMap<String, Value>> { Ok(by_key(get(s, &format!("/api/runs/{after_run}"))?.get("jobs").and_then(Value::as_array))) };
    let then = until(&s, 60, "then queued behind occupied slots", || {
        let jobs = after_jobs(&s)?;
        Ok(match jobs.get("then") {
            Some(j) if text(j, "status") == "queued" => Ok(text(j, "id").to_owned()),
            other => Err(format!("{other:?}")),
        })
    })?;
    let (st, v) = post(&s, &format!("/api/runs/{after_run}/pause"), &json!({ "jobs": [then] }))?;
    anyhow::ensure!(st == 200 && said(&v, &then, "paused").0, "pause queued then: {st} {v}");

    // Frozen where they run: their processes' cgroups (or the processes themselves) say so, and no
    // tick comes while they are.
    for (id, name) in [(&first, "kiln"), (&slow, "v2")] {
        let state = frozen_state(id, &marks.join(format!("{name}.pid")));
        let ps = Command::new("ps").args(["-eo", "pid,stat,args"]).output().map(|o| String::from_utf8_lossy(&o.stdout).lines().filter(|l| l.contains(&*marks.to_string_lossy())).collect::<Vec<_>>().join("\n")).unwrap_or_default();
        anyhow::ensure!(!state.is_empty() && state.iter().all(|(_, s)| s == "freeze=1" || s == "state=T"), "job {id}'s processes frozen: {state:?}\n{ps}");
    }
    let (a, b) = (ticks(&marks, "kiln"), ticks(&marks, "v2"));
    std::thread::sleep(Duration::from_secs(4));
    anyhow::ensure!((ticks(&marks, "kiln"), ticks(&marks, "v2")) == (a, b), "no tick while paused: {a} and {b} became {} and {}", ticks(&marks, "kiln"), ticks(&marks, "v2"));
    // Paused again: nothing changes.
    let (_, v) = post(&s, &format!("/api/runs/{v2_run}/pause"), &json!({ "jobs": [slow] }))?;
    anyhow::ensure!(said(&v, &slow, "paused").0, "{v}");
    // 12 s paused in all, past what's left of slow's 15 s.
    std::thread::sleep(Duration::from_secs(12).saturating_sub(paused_at.elapsed()));

    let (st, v) = post(&s, &format!("/api/runs/{kiln_run}/resume"), &json!({ "jobs": [first] }))?;
    anyhow::ensure!(st == 200 && said(&v, &first, "resumed").0, "kiln resume: {st} {v}");
    let (st, v) = post(&s, &format!("/api/runs/{v2_run}/resume"), &json!({ "jobs": [slow] }))?;
    anyhow::ensure!(st == 200 && said(&v, &slow, "resumed").0, "the engine's resume: {st} {v}");
    anyhow::ensure!(kiln_jobs(&s)?.get("first").is_some_and(|j| j.get("paused_at").is_none()), "first no longer reads paused");
    // Both run on and finish: slow passes though its step took longer than 15 s all told.
    until(&s, 60, "first and slow to finish", || {
        let (f, sl) = (kiln_jobs(&s)?.get("first").cloned().unwrap_or_default(), v2(&s)?.get("slow").cloned().unwrap_or_default());
        let done = text(&f, "status") == "succeeded" && (text(&sl, "conclusion") == "success" || text(&sl, "status") == "succeeded");
        Ok(if done { Ok(()) } else { Err(format!("first {f}, slow {sl}")) })
    })?;
    anyhow::ensure!((ticks(&marks, "kiln"), ticks(&marks, "v2")) == (10, 10), "every tick came");
    anyhow::ensure!(paused_at.elapsed() + Duration::from_secs(2) > Duration::from_secs(15), "slow ran past its 15 s, paused");

    // `then`, paused while it waited in the queue, isn't dispatched though both slots are free;
    // resumed, it runs and succeeds.
    std::thread::sleep(Duration::from_secs(4));
    let t = after_jobs(&s)?.get("then").cloned().unwrap_or_default();
    anyhow::ensure!(text(&t, "status") == "queued" && t.get("paused_at").is_some_and(Value::is_i64) && !marks.join("then").exists(), "then waits, paused: {t}");
    let (st, v) = post(&s, &format!("/api/runs/{after_run}/resume"), &json!({ "jobs": [then] }))?;
    anyhow::ensure!(st == 200 && said(&v, &then, "resumed").0, "{st} {v}");
    until(&s, 60, "then to run once resumed", || {
        let t = after_jobs(&s)?.get("then").cloned().unwrap_or_default();
        Ok(if text(&t, "status") == "succeeded" && marks.join("then").exists() { Ok(()) } else { Err(t.to_string()) })
    })?;
    // A leg that has ended can't be paused, and says so.
    let (_, v) = post(&s, &format!("/api/runs/{kiln_run}/pause"), &json!({ "jobs": [first] }))?;
    anyhow::ensure!(!said(&v, &first, "paused").0 && said(&v, &first, "paused").1.contains("has ended"), "{v}");
    // Without jobs named: a bad request.
    let (st, _) = post(&s, &format!("/api/runs/{kiln_run}/pause"), &json!({}))?;
    anyhow::ensure!(st == 400, "pause with no jobs: {st}");
    Ok(())
}
