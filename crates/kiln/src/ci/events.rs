//! From what gitops sees to runs of the CI engine (docs/ci.md W03): a ref that moved (push, tag,
//! pull request) or a manual run becomes a GitHub-shaped event, with its changed files, commit
//! message and payload; each of the commit's workflows that runs (W02-R02) and matches it (W03-R03)
//! starts a run. A workflow with errors starts a run that fails at once, listing them, instead of
//! nothing happening (W02-AC09).

use std::sync::Arc;

use kiln_ci::trigger::context::{self, Commit, Person, PullRequest, Side};
use kiln_ci::trigger::{Event, Source, ZERO_SHA};
use rusqlite::OptionalExtension as _;

use super::dispatch::{Msg, Start};
use super::load;
use crate::gitops::{self, LS_REMOTE_TIMEOUT, Trigger};
use crate::hub::Hub;
use crate::store::{Repo, Run, Status};

/// Turn a gitops trigger into runs on the unified CI engine (Bugbash #1: returns the real
/// [`Run`] rows created so callers like `POST /api/repos/:id/trigger` report them accurately).
pub async fn on_trigger(hub: &Hub, repo: &Repo, t: &Trigger) -> anyhow::Result<Vec<Run>> {
    if !hub.ci.enabled() {
        return Ok(Vec::new());
    }
    // A host's pull request closed: its preview goes (W15-R07), whichever CI runs its workflows.
    if t.event == "pull_request"
        && let Some(p) = t.payload.as_deref().filter(|p| p.get("action").and_then(serde_json::Value::as_str) == Some("closed"))
        && let Some(n) = p.pointer("/pull_request/number").and_then(serde_json::Value::as_u64)
    {
        let merged = p.pointer("/pull_request/merged").and_then(serde_json::Value::as_bool).unwrap_or(false);
        super::previews::pull_request_closed(hub, repo, n, merged).await;
    }
    // A repository whose CI runs elsewhere (W23-R07): KilnCI stands aside.
    if !super::providers::kiln_runs(hub, repo).await {
        return Ok(Vec::new());
    }
    let commit = load::load(hub, repo, &t.sha).await?;
    // A push to the trunk (its commit here now): the tests it took into quarantine (W16-R05,
    // W11-R07).
    if t.event == "push"
        && let Some(before) = t.before.as_deref().filter(|b| *b != ZERO_SHA)
    {
        super::notify::trunk_moved(hub, repo, &t.branch, before, &t.sha).await;
    }
    // A manual run of one pipeline runs that one only.
    let wanted = |l: &load::Loaded| {
        t.pipeline.as_deref().is_none_or(|p| {
            l.path == p
                || l.path.rsplit('/').next() == Some(p)
                || l.workflow.as_ref().and_then(|w| w.name.as_deref()) == Some(p)
        })
    };
    let running: Vec<&load::Loaded> = commit.workflows.iter().filter(|l| l.runs && wanted(l)).collect();
    if running.is_empty() {
        return Ok(Vec::new());
    }
    let event = event(hub, repo, t).await;
    let (message, author) = gitops::commit_info(hub, repo, &t.sha).await;
    let allow_implicit_manual = t.event == "manual";
    let mut runs = Vec::new();
    for l in running {
        let (tx, rx) = crate::memory::queue::answer();
        let given = super::dispatch::Given { reply: Some(tx), ..super::dispatch::Given::default() };
        if start_given_opt(hub, repo, &event, l, (&message, &author), serde_json::Value::Null, given, allow_implicit_manual).await?
            && let Some(id) = crate::rt::timeout(std::time::Duration::from_secs(30), rx.recv()).await.ok().and_then(Result::ok)
            && let Some(run) = hub.store.run(id).await?
        {
            runs.push(run);
        }
    }
    Ok(runs)
}

/// [`on_trigger`] for the one workflow `t` names (its path or name), asked for by kiln itself
/// (`[updates] in_step`'s build of the server's commit): the run's id once it's made. None when
/// the commit has no such workflow the engine runs, or it doesn't take the event.
pub async fn start_one(hub: &Hub, repo: &Repo, t: &Trigger) -> anyhow::Result<Option<String>> {
    let Some(p) = t.pipeline.as_deref() else { anyhow::bail!("no workflow named") };
    if !hub.ci.enabled() || !super::providers::kiln_runs(hub, repo).await {
        return Ok(None);
    }
    let commit = load::load(hub, repo, &t.sha).await?;
    let Some(l) = commit.workflows.iter().find(|l| {
        l.runs
            && (l.path == p
                || l.path.rsplit('/').next() == Some(p)
                || l.workflow.as_ref().and_then(|w| w.name.as_deref()) == Some(p))
    }) else {
        return Ok(None);
    };
    let event = event(hub, repo, t).await;
    let (message, author) = gitops::commit_info(hub, repo, &t.sha).await;
    let (tx, rx) = crate::memory::queue::answer();
    let given = super::dispatch::Given { reply: Some(tx), ..super::dispatch::Given::default() };
    if !start_given_opt(hub, repo, &event, l, (&message, &author), serde_json::Value::Null, given, t.event == "manual").await? {
        return Ok(None);
    }
    Ok(crate::rt::timeout(std::time::Duration::from_secs(30), rx.recv()).await.ok().and_then(Result::ok))
}

/// Starts workflow `l` for `event` when it matches (W03-R03), with its remote actions pinned
/// now (W07-R02). A workflow with errors gets a run that fails at once, listing them (W02-AC09).
/// `inputs` are the run's typed inputs (`workflow_dispatch`), or null. Whether a run began.
pub async fn start(hub: &Hub, repo: &Repo, event: &Event, l: &load::Loaded, message: &str, author: &str, inputs: serde_json::Value) -> anyhow::Result<bool> {
    start_given(hub, repo, event, l, (message, author), inputs, super::dispatch::Given::default()).await
}

/// [`start`], with what a run of a working tree brings besides (W17-R06).
pub async fn start_given(hub: &Hub, repo: &Repo, event: &Event, l: &load::Loaded, (message, author): (&str, &str), inputs: serde_json::Value, given: super::dispatch::Given) -> anyhow::Result<bool> {
    start_given_opt(hub, repo, event, l, (message, author), inputs, given, false).await
}

/// [`start_given`], optionally allowing implicit manual dispatch (`workflow_dispatch`) for
/// non-Kiln workflows that only declare push/PR triggers (Bugbash #1 / #5).
#[allow(clippy::too_many_arguments)]
async fn start_given_opt(
    hub: &Hub,
    repo: &Repo,
    event: &Event,
    l: &load::Loaded,
    (message, author): (&str, &str),
    inputs: serde_json::Value,
    given: super::dispatch::Given,
    allow_implicit_manual: bool,
) -> anyhow::Result<bool> {
    // W29-R27: a code workflow's plan comes from its program, made for this event.
    let made = load::for_event(hub, repo, event, l).await?;
    let l = made.as_ref().unwrap_or(l);
    let (Some(w), false) = (&l.workflow, l.has_errors()) else {
        let id = startup_failure(hub, repo, event, l, message, author).await?;
        if let Some(r) = &given.reply {
            let _ = r.try_send(id);
        }
        return Ok(true);
    };
    // A draft runs only by its author's Run (docs/ci.md W29-R10, R14).
    if let Some(why) = kiln_ci::drafts::held_back(event, &l.path) {
        tracing::debug!(workflow = %l.path, %why, "workflow not run");
        return Ok(false);
    }
    if let Err(why) = kiln_ci::trigger::matcher::matches_manual(w, event, allow_implicit_manual) {
        tracing::debug!(workflow = %l.path, %why, "workflow not run");
        return Ok(false);
    }
    // W29-R23: dispatch preflights locks before any dependency metadata or policy check.
    // It keeps the accepted pins and callees together for this run and its recovery.
    hub.ci.send(Msg::Start(Box::new(Start {
        repo: repo.clone(), event: event.clone(), path: l.path.clone(), workflow: Arc::new(w.clone()),
        message: message.to_owned(), author: author.to_owned(), actions: Default::default(), inputs, given,
    })));
    Ok(true)
}

/// What events need to know about a repository: how payloads describe it, its default branch
/// and its mirror.
pub struct Facts {
    pub repo: context::Repo,
    pub default_branch: String,
    pub mirror: String,
}

pub async fn facts(hub: &Hub, repo: &Repo) -> Facts {
    let dir = gitops::git_dir(hub, repo);
    let mirror = gitops::mirror_path(hub, &repo.name).to_string_lossy().to_string();
    let default_branch = if dir.join("HEAD").exists() {
        gitops::run_git(hub, &["-C", &dir.to_string_lossy(), "symbolic-ref", "--short", "HEAD"], LS_REMOTE_TIMEOUT)
            .await
            .ok()
            .map(|o| String::from_utf8_lossy(&o).trim().to_owned())
            .filter(|s| !s.is_empty())
    } else {
        None
    };
    let default_branch = match default_branch {
        Some(b) => b,
        None => hub
            .store
            .refs(repo.id.clone())
            .await
            .ok()
            .and_then(|rs| rs.into_iter().find(|(k, _)| k == "HEAD->").map(|(_, v)| v.trim_start_matches("refs/heads/").to_owned()))
            .filter(|s| !s.is_empty())
            .or_else(|| repo.default_branch.clone().filter(|s| !s.is_empty()))
            .unwrap_or_else(|| "main".into()),
    };
    let ctx_repo = context::Repo {
        full_name: repo.name.clone(),
        id: 0,
        owner_id: 0,
        default_branch: default_branch.clone(),
        private: false,
        server_url: if repo.clone_url.contains("github.com") { "https://github.com".into() } else { hub.cfg.server.public_url.trim_end_matches('/').to_owned() },
        created_at: repo.created_at,
    };
    Facts { repo: ctx_repo, default_branch, mirror }
}

/// The event a v1 trigger stands for. When a webhook delivered it, GitHub's payload is the
/// event's (W03-R07); the changed files are still kiln's own diff.
async fn event(hub: &Hub, repo: &Repo, t: &Trigger) -> Event {
    let made = synthesize(hub, repo, t).await;
    let Some(p) = &t.payload else { return made };
    let name = match t.event {
        "tag" => "push",
        "manual" => "workflow_dispatch",
        other => other,
    };
    let default_branch = facts(hub, repo).await.default_branch;
    match kiln_ci::trigger::github::event(name, p, &default_branch, &t.sha) {
        Some(mut e) => {
            e.changed = made.changed;
            e.started_by = made.started_by;
            if e.sha.is_empty() {
                e.sha = t.sha.clone();
            }
            if e.message.is_none() {
                e.message = made.message;
            }
            e
        }
        None => made,
    }
}

/// Who pushed `sha` to `git_ref` of a kiln-hosted repository, as its push handler kept it (W10-R02's
/// `secrets.use`): the branch's commit itself, or the tag's latest push (the poller sees an
/// annotated tag's commit, the push its tag). `None` for what nobody kiln holds to less pushed (a
/// host's repository, the owner). Unreadable, it may use nothing.
async fn pushed_by(hub: &Hub, repo: &str, git_ref: &str, sha: &str) -> Option<serde_json::Value> {
    let (r, g, s) = (repo.to_owned(), git_ref.to_owned(), sha.to_owned());
    let found = hub
        .store
        .call(move |c| {
            Ok(c.query_row(
                "SELECT started_by FROM ci_pushes WHERE repo_id = ?1 AND ref = ?2 AND (sha = ?3 OR ref LIKE 'refs/tags/%') ORDER BY ts DESC LIMIT 1",
                rusqlite::params![r, g, s],
                |x| x.get::<_, String>(0),
            )
            .optional()?)
        })
        .await;
    match found {
        Ok(by) => by.and_then(|t| serde_json::from_str(&t).ok()),
        Err(e) => {
            tracing::warn!(repo, git_ref, error = %format!("{e:#}"), "who pushed couldn't be read: the run's legs get no secrets");
            Some(serde_json::json!({ "name": "unknown", "user": null, "rights": [], "limit": null }))
        }
    }
}

/// The event kiln synthesizes for what it saw itself (polling, the UI).
async fn synthesize(hub: &Hub, repo: &Repo, t: &Trigger) -> Event {
    let Facts { repo: ctx_repo, default_branch, mirror } = facts(hub, repo).await;
    let (message, author) = gitops::commit_info(hub, repo, &t.sha).await;
    let mut e = Event { sha: t.sha.clone(), before: t.before.clone(), actor: author.clone(), trusted: true, source: Source::Poll, message: Some(message), ..Event::default() };
    match t.event {
        "push" => {
            e.name = "push".into();
            e.git_ref = format!("refs/heads/{}", t.branch);
            e.created = t.before.is_none();
            e.changed = match &t.before {
                Some(b) => gitops::changed_files(hub, repo, b, &t.sha).await,
                // A new branch: what it adds over the default branch (W03-R05).
                None => gitops::changed_files(hub, repo, &default_branch, &t.sha).await,
            };
            let commits = commits(hub, &mirror, t.before.as_deref(), &t.sha).await;
            e.payload = context::push(&e, &ctx_repo, &commits, &Person { name: author.clone(), email: String::new(), username: None }, false);
            e.started_by = pushed_by(hub, &repo.id, &e.git_ref, &t.sha).await;
        }
        "tag" => {
            e.name = "push".into();
            e.git_ref = format!("refs/tags/{}", t.branch);
            e.created = t.before.is_none();
            e.payload = context::push(&e, &ctx_repo, &[], &Person { name: author.clone(), email: String::new(), username: None }, false);
            e.started_by = pushed_by(hub, &repo.id, &e.git_ref, &t.sha).await;
        }
        "pull_request" => {
            // Polling sees `refs/pull/N/head` only: no title, labels or author (the payload says
            // `kiln.partial`); the base is taken to be the default branch.
            let number: u64 = t.branch.trim_start_matches("pr/").parse().unwrap_or(0);
            e.name = "pull_request".into();
            e.action = if t.before.is_none() { "opened".into() } else { "synchronize".into() };
            e.git_ref = format!("refs/pull/{number}/merge");
            e.base_ref = Some(default_branch.clone());
            e.head_ref = Some(format!("pr/{number}"));
            e.changed = gitops::changed_files(hub, repo, &default_branch, &t.sha).await;
            let base_sha = gitops::run_git(hub, &["-C", &mirror, "rev-parse", &default_branch], LS_REMOTE_TIMEOUT).await.map(|o| String::from_utf8_lossy(&o).trim().to_owned()).unwrap_or_default();
            let counts = gitops::pr_counts(hub, repo, &default_branch, &t.sha).await;
            let pr = PullRequest {
                number,
                state: "open".into(),
                head: Side { branch: format!("pr/{number}"), sha: t.sha.clone(), repo: ctx_repo.clone() },
                base: Side { branch: default_branch.clone(), sha: base_sha, repo: ctx_repo.clone() },
                counts,
                ..PullRequest::default()
            };
            e.payload = context::pull_request(&e, &ctx_repo, &pr);
            // Polling can't see where the head lives: one on none of the repository's branches
            // came from a fork, and is untrusted (W03-R08, W18-R05). Its author counts as a
            // contributor once the default branch has a commit of theirs, as GitHub counts.
            e.trusted = gitops::run_git(hub, &["-C", &mirror, "for-each-ref", "--count=1", "--contains", &t.sha, "--format=%(refname)", "refs/heads/"], LS_REMOTE_TIMEOUT).await.is_ok_and(|o| !o.trim_ascii().is_empty());
            if !e.trusted {
                let email = gitops::run_git(hub, &["-C", &mirror, "log", "-1", "--format=%ae", &t.sha], LS_REMOTE_TIMEOUT).await.map(|o| String::from_utf8_lossy(&o).trim().to_owned()).unwrap_or_default();
                let merged = !email.is_empty()
                    && gitops::run_git(hub, &["-C", &mirror, "log", "-1", "--format=%H", "--fixed-strings", &format!("--author=<{email}>"), &format!("refs/heads/{default_branch}")], LS_REMOTE_TIMEOUT).await.is_ok_and(|o| !o.trim_ascii().is_empty());
                if let Some(p) = e.payload.get_mut("pull_request").and_then(serde_json::Value::as_object_mut) {
                    p.insert("author_association".into(), serde_json::json!(if merged { "CONTRIBUTOR" } else { "FIRST_TIME_CONTRIBUTOR" }));
                }
            }
        }
        "manual" => {
            e.name = "workflow_dispatch".into();
            e.git_ref = format!("refs/heads/{}", t.branch);
            e.payload = context::workflow_dispatch(&e, &ctx_repo, "", &serde_json::json!({}));
            e.source = Source::Api;
        }
        other => {
            e.name = other.to_owned();
            e.git_ref = format!("refs/heads/{}", t.branch);
        }
    }
    e
}

/// The commits a push brought, oldest first (at most GitHub's 20).
async fn commits(hub: &Hub, mirror: &str, before: Option<&str>, after: &str) -> Vec<Commit> {
    let range = match before {
        Some(b) if b != ZERO_SHA => format!("{b}..{after}"),
        _ => after.to_owned(),
    };
    let fmt = "--format=%H%x1f%T%x1f%aI%x1f%an%x1f%ae%x1f%cn%x1f%ce%x1f%B%x1e";
    let Ok(out) = gitops::run_git(hub, &["-C", mirror, "log", "-n", "20", "--reverse", fmt, &range], LS_REMOTE_TIMEOUT).await else { return Vec::new() };
    String::from_utf8_lossy(&out)
        .split('\x1e')
        .filter_map(|rec| {
            let f: Vec<&str> = rec.trim_start_matches('\n').splitn(8, '\x1f').collect();
            let get = |i: usize| f.get(i).copied().unwrap_or_default().to_owned();
            (!get(0).is_empty()).then(|| Commit {
                id: get(0),
                tree_id: get(1),
                timestamp: get(2),
                author: Person { name: get(3), email: get(4), username: None },
                committer: Person { name: get(5), email: get(6), username: None },
                message: get(7).trim_end().to_owned(),
            })
        })
        .collect()
}

/// A workflow that can't run: one failed run, its diagnostics as the error (W02-AC09).
async fn startup_failure(hub: &Hub, repo: &Repo, e: &Event, l: &load::Loaded, message: &str, author: &str) -> anyhow::Result<String> {
    let lines: Vec<String> = l.diagnostics.iter().filter(|d| d.severity == kiln_ci::wf::Severity::Error).map(|d| format!("{}:{}:{}: {} {}", l.path, d.range.start.line, d.range.start.col, d.code, d.message)).collect();
    let error = if lines.is_empty() { format!("{} could not be read", l.path) } else { lines.join("\n") };
    fail_run(hub, repo, e, l, message, author, error).await
}

/// A run that fails before any job, saying why. Its id.
async fn fail_run(hub: &Hub, repo: &Repo, e: &Event, l: &load::Loaded, message: &str, author: &str, error: String) -> anyhow::Result<String> {
    let id = crate::util::new_id();
    let n = super::runs::NewRun {
        id: id.clone(),
        workflow: l.path.clone(),
        name: l.workflow.as_ref().and_then(|w| w.name.clone()).unwrap_or_else(|| l.path.clone()),
        event: e.name.clone(),
        branch: e.ref_name().to_owned(),
        sha: e.sha.clone(),
        message: message.to_owned(),
        author: author.to_owned(),
        actor: e.actor.clone(),
        trigger: serde_json::json!({ "event": e.name, "ref": e.git_ref }),
        trusted: e.trusted,
        priority: 50,
        payload: e.payload.clone(),
        model: String::new(),
        input: String::new(),
    };
    super::runs::create(hub, repo, n).await?;
    super::runs::finish_run(hub, &id, Status::Failed, "startup_failure", Some(error), false).await?;
    hub.emit_run(&id).await;
    Ok(id)
}

/// Why a dispatch was refused: GitHub's status and message.
#[derive(Debug)]
pub struct Refused {
    pub status: http::StatusCode,
    pub message: String,
}

fn refused(status: http::StatusCode, message: impl Into<String>) -> Refused {
    Refused { status, message: message.into() }
}

/// The full canonical ref (`refs/...`) and commit `r` names: a branch, a tag, `HEAD`, or a
/// `refs/…` name.
///
/// Bugbash #1: validates `r` before invoking git (`--end-of-options`), checks tracked `store.refs`
/// first, then falls back to the local mirror / native git directory and `git ls-remote` so newly
/// registered repositories can be triggered before their first poll completes — always returning a
/// canonical `refs/...` ref name (never a DWIM short name).
pub(crate) async fn named_ref(hub: &Hub, repo: &Repo, r: &str) -> Result<(String, String), Refused> {
    if r != "HEAD" && !super::load::ref_ok(r) {
        return Err(refused(http::StatusCode::UNPROCESSABLE_ENTITY, format!("Invalid ref: {r}")));
    }
    let candidates: Vec<String> = if r == "HEAD" {
        Vec::new()
    } else if r.starts_with("refs/") {
        vec![r.to_owned()]
    } else {
        vec![format!("refs/heads/{r}"), format!("refs/tags/{r}")]
    };
    let refs: std::collections::HashMap<String, String> = hub.store.refs(repo.id.clone()).await.map_err(|e| refused(http::StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?.into_iter().collect();
    if r == "HEAD"
        && let Some(head) = refs.get("HEAD->")
        && let Some(sha) = refs.get(head)
    {
        return Ok((head.clone(), sha.clone()));
    }
    for full in &candidates {
        if let Some(sha) = refs.get(full) {
            return Ok((full.clone(), sha.clone()));
        }
    }
    let dir = gitops::git_dir(hub, repo);
    if dir.join("HEAD").exists() {
        let dir_s = dir.to_string_lossy();
        let local_candidates: Vec<String> = if r == "HEAD" {
            let sym = gitops::run_git(hub, &["-C", &dir_s, "symbolic-ref", "--quiet", "HEAD"], LS_REMOTE_TIMEOUT)
                .await
                .ok()
                .map(|h| String::from_utf8_lossy(&h).trim().to_owned())
                .filter(|h| h.starts_with("refs/"));
            match sym {
                Some(h) => vec![h],
                None => vec!["HEAD".to_owned()],
            }
        } else {
            candidates.clone()
        };
        for full in &local_candidates {
            let spec = format!("{full}^{{commit}}");
            if let Ok(o) = gitops::run_git(hub, &["-C", &dir_s, "rev-parse", "--verify", "--quiet", "--end-of-options", &spec], LS_REMOTE_TIMEOUT).await {
                let sha = String::from_utf8_lossy(&o).trim().to_owned();
                if matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Ok((full.clone(), sha));
                }
            }
        }
    }
    if !repo.clone_url.trim().is_empty()
        && let Ok(Ok(remote)) = crate::rt::timeout(std::time::Duration::from_secs(10), gitops::ls_remote(hub, &repo.clone_url)).await
    {
        if r == "HEAD"
            && let Some(head) = remote.get("HEAD->")
            && let Some(sha) = remote.get(head)
        {
            return Ok((head.clone(), sha.clone()));
        }
        for full in &candidates {
            if let Some(sha) = remote.get(full) {
                return Ok((full.clone(), sha.clone()));
            }
        }
    }
    Err(refused(http::StatusCode::UNPROCESSABLE_ENTITY, format!("No ref found for: {r}")))
}

/// The ref and commit a plan preview (W04-R29) is for: `git_ref` (a branch, a tag, a `refs/…`
/// name; the default branch when empty), at `sha` when given.
pub async fn preview_ref(hub: &Hub, repo: &Repo, git_ref: &str, sha: Option<&str>) -> Result<(String, String), Refused> {
    let r = if git_ref.is_empty() { facts(hub, repo).await.default_branch } else { git_ref.to_owned() };
    match (named_ref(hub, repo, &r).await, sha) {
        (Ok((full, _)), Some(sha)) => Ok((full, sha.to_owned())),
        (Ok(found), None) => Ok(found),
        (Err(_), Some(sha)) => Ok((if r.starts_with("refs/") { r } else { format!("refs/heads/{r}") }, sha.to_owned())),
        (Err(e), None) => Err(e),
    }
}

/// The event a plan preview stands for: `name` at `full_ref` and `sha` as kiln would see it. A
/// push brings what its commit changed; a pull request targets the default branch. A `payload`
/// (a webhook's, say) is taken as GitHub's. `workflow_dispatch` inputs are checked against what
/// the workflow declares; the typed inputs come back with the event.
#[allow(clippy::too_many_arguments)]
pub async fn preview_event(hub: &Hub, repo: &Repo, name: &str, full_ref: &str, sha: &str, payload: Option<&serde_json::Value>, given: &serde_json::Map<String, serde_json::Value>, declared: Option<&[kiln_ci::wf::ir::Input]>, path: &str) -> Result<(Event, serde_json::Value), Refused> {
    let f = facts(hub, repo).await;
    if let Some(p) = payload {
        let mut e = kiln_ci::trigger::github::event(name, p, &f.default_branch, sha).ok_or_else(|| refused(http::StatusCode::UNPROCESSABLE_ENTITY, format!("The payload isn't a {name} event's")))?;
        if e.sha.is_empty() {
            e.sha = sha.to_owned();
        }
        return Ok((e, serde_json::Value::Null));
    }
    let short = full_ref.strip_prefix("refs/heads/").or_else(|| full_ref.strip_prefix("refs/tags/")).unwrap_or(full_ref).to_owned();
    match name {
        "push" => {
            let parent = gitops::run_git(hub, &["-C", &f.mirror, "rev-parse", "--verify", "--quiet", &format!("{sha}^")], LS_REMOTE_TIMEOUT).await.ok().map(|o| String::from_utf8_lossy(&o).trim().to_owned()).filter(|s| !s.is_empty());
            let event = if full_ref.starts_with("refs/tags/") { "tag" } else { "push" };
            Ok((synthesize(hub, repo, &Trigger { event, branch: short, sha: sha.to_owned(), before: parent, pipeline: None, payload: None }).await, serde_json::Value::Null))
        }
        "pull_request" | "pull_request_target" => {
            let mut e = synthesize(hub, repo, &Trigger { event: "pull_request", branch: "pr/0".into(), sha: sha.to_owned(), before: None, pipeline: None, payload: None }).await;
            e.name = name.to_owned();
            Ok((e, serde_json::Value::Null))
        }
        "workflow_dispatch" => {
            let declared = declared.ok_or_else(|| refused(http::StatusCode::UNPROCESSABLE_ENTITY, "Workflow does not have 'workflow_dispatch' trigger"))?;
            let (typed, strings) = kiln_ci::trigger::dispatch::inputs(declared, given).map_err(|m| refused(http::StatusCode::UNPROCESSABLE_ENTITY, m))?;
            let mut e = Event { name: name.to_owned(), repo: repo.name.clone(), git_ref: full_ref.to_owned(), sha: sha.to_owned(), actor: "kiln".into(), trusted: true, source: Source::Api, ..Event::default() };
            e.payload = context::workflow_dispatch(&e, &f.repo, path, &strings);
            Ok((e, typed))
        }
        // kiln's diff and land (W03-R09) as a person's diff onto the default branch makes them, not
        // a draft: what Pipelines' "plan for:" asks of a trigger filtered by its trunks (W29-R07).
        "diff" | "land" => {
            let mut e = Event { name: name.to_owned(), repo: repo.name.clone(), git_ref: full_ref.to_owned(), sha: sha.to_owned(), base_ref: Some(f.default_branch.clone()), actor: "kiln".into(), trusted: true, source: Source::Api, ..Event::default() };
            if name == "diff" {
                e.payload = serde_json::json!({ "kiln": { "diff": { "author_kind": "human", "draft": false } } });
            }
            Ok((e, serde_json::Value::Null))
        }
        other => {
            let mut e = Event { name: other.to_owned(), repo: repo.name.clone(), git_ref: full_ref.to_owned(), sha: sha.to_owned(), actor: "kiln".into(), trusted: true, source: Source::Api, ..Event::default() };
            if other == "schedule" {
                e.payload = context::schedule("", &f.repo);
            }
            Ok((e, serde_json::Value::Null))
        }
    }
}

/// `workflow_dispatch` (W03-R11): runs workflow `which` (its path, or its file name as GitHub's
/// API takes it) at `git_ref` with `inputs`, checked against what it declares, for `asker`: its
/// actor, who asked ([`crate::authz::Caller::started_by`], whose `secrets.use` its legs are held
/// to), and the agent session it is.
pub async fn workflow_dispatch(hub: &Hub, repo: &Repo, git_ref: &str, which: &str, given: &serde_json::Map<String, serde_json::Value>, asker: Asker<'_>) -> Result<(), Refused> {
    dispatch(hub, repo, git_ref, which, given, asker, false).await.map(|_| ())
}

/// Like [`workflow_dispatch`], returning the created KilnCI run id when a run starts.
pub async fn workflow_dispatch_run(hub: &Hub, repo: &Repo, git_ref: &str, which: &str, given: &serde_json::Map<String, serde_json::Value>, asker: Asker<'_>) -> Result<Option<String>, Refused> {
    dispatch(hub, repo, git_ref, which, given, asker, false).await
}

/// [`workflow_dispatch`] for kiln's own reasons (a release's check, docs/deploy-api.md §9.1): of
/// what's `offered`, the workflow is given the inputs it declares, and the run's id comes back.
pub async fn dispatch_run(hub: &Hub, repo: &Repo, git_ref: &str, which: &str, offered: &serde_json::Map<String, serde_json::Value>, actor: &str) -> Result<String, Refused> {
    dispatch(hub, repo, git_ref, which, offered, (actor, None, None), true).await?.ok_or_else(|| refused(http::StatusCode::INTERNAL_SERVER_ERROR, format!("{which} didn't start")))
}

/// [`dispatch_run`] at commit `sha` (a release's, docs/cd-targets.md §2.2): the workflow as that
/// commit has it, run with the default branch as its ref; with `job`, that job of it and the jobs
/// it needs.
pub async fn dispatch_at(hub: &Hub, repo: &Repo, sha: &str, which: &str, job: Option<&str>, offered: &serde_json::Map<String, serde_json::Value>, actor: &str) -> Result<String, Refused> {
    let full_ref = format!("refs/heads/{}", facts(hub, repo).await.default_branch);
    let jobs: Vec<String> = job.map(str::to_owned).into_iter().collect();
    dispatch_with(hub, repo, (full_ref, sha.to_owned()), (which, &jobs), offered, (actor, None, None), true).await?.ok_or_else(|| refused(http::StatusCode::INTERNAL_SERVER_ERROR, format!("{which} didn't start")))
}

/// A workflow kiln wrote itself (a CD provider's jobs on its runners, docs/cd-targets.md §2.2),
/// started in `repo` at commit `sha` as CD's own, at `path`: the run's id. One that doesn't read
/// is refused before anything runs.
pub async fn start_written(hub: &Hub, repo: &Repo, sha: &str, path: &str, yaml: &str, actor: &str) -> Result<String, Refused> {
    if !hub.ci.enabled() {
        return Err(refused(http::StatusCode::NOT_FOUND, "The CI engine is off ([ci] enabled)."));
    }
    let (p, text) = (path.to_owned(), yaml.to_owned());
    let (workflow, diags) = crate::rt::blocking(move || kiln_ci::wf::parse_workflow(&p, &text, kiln_ci::expr::Dialect::Kiln)).await.map_err(|e| refused(http::StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
    let l = load::Loaded { path: path.to_owned(), dialect: kiln_ci::expr::Dialect::Kiln, runs: true, workflow, diagnostics: load::stored(&diags), program: None };
    if l.has_errors() {
        let first = l.diagnostics.iter().find(|d| d.severity == kiln_ci::wf::Severity::Error).map(|d| format!("{}: {}", d.path, d.message)).unwrap_or_else(|| "it isn't a workflow".into());
        return Err(refused(http::StatusCode::UNPROCESSABLE_ENTITY, format!("the workflow kiln wrote for {path} doesn't read: {first}")));
    }
    let f = facts(hub, repo).await;
    let full_ref = format!("refs/heads/{}", f.default_branch);
    let (message, _) = gitops::commit_info(hub, repo, sha).await;
    let mut e = Event { name: "workflow_dispatch".into(), repo: repo.name.clone(), git_ref: full_ref, sha: sha.to_owned(), actor: actor.to_owned(), trusted: true, source: Source::Cd, message: Some(message.clone()), ..Event::default() };
    e.payload = context::workflow_dispatch(&e, &f.repo, path, &serde_json::Value::Object(serde_json::Map::new()));
    let (tx, rx) = crate::memory::queue::answer();
    let given = super::dispatch::Given { reply: Some(tx), ..super::dispatch::Given::default() };
    start_given(hub, repo, &e, &l, (&message, actor), serde_json::Value::Null, given).await.map_err(|err| refused(http::StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}")))?;
    crate::rt::timeout(std::time::Duration::from_secs(30), rx.recv()).await.ok().and_then(Result::ok).ok_or_else(|| refused(http::StatusCode::INTERNAL_SERVER_ERROR, format!("{path} didn't start")))
}

/// With `offered`, the inputs are what's offered, of which the workflow takes those it declares,
/// and the run's id comes back once it's made.
#[allow(clippy::too_many_arguments)]
/// Who asks for a dispatch: its actor, the principal its legs' secrets are held to, and the agent
/// session it is (its whole id), when it's one.
pub(crate) type Asker<'a> = (&'a str, Option<serde_json::Value>, Option<&'a str>);

async fn dispatch(hub: &Hub, repo: &Repo, git_ref: &str, which: &str, given: &serde_json::Map<String, serde_json::Value>, asker: Asker<'_>, offered: bool) -> Result<Option<String>, Refused> {
    if !hub.ci.enabled() {
        return Err(refused(http::StatusCode::NOT_FOUND, "The CI engine is off ([ci] enabled)."));
    }
    let at = named_ref(hub, repo, git_ref).await?;
    dispatch_with(hub, repo, at, (which, &[]), given, asker, offered).await
}

/// Run by hand (docs/ci.md W29-R14; `ci.runs.trigger`, as `caller`, who needs `runs.trigger`). A
/// published workflow (`workflow`, its path or file name) runs as `workflow_dispatch`: at `ref`
/// (the default branch when left out), or at commit `sha` standing for it, and with `jobs` only
/// those and what they need. With `draft`, the caller's draft of the workflow's file runs
/// instead, as its author's test for `event` (`push` unless said): a run of a commit of its own,
/// marked the draft's ([`super::uploads::draft_run`]).
pub async fn by_hand(hub: &Arc<Hub>, caller: &crate::authz::Caller, repo: &Repo, ask: &serde_json::Value) -> Result<serde_json::Value, super::Fail> {
    use serde_json::Value;
    let text = |k: &str| ask.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    let which = text("workflow").or_else(|| text("path")).ok_or_else(|| (http::StatusCode::BAD_REQUEST, "`workflow` names the workflow to run".to_owned()))?;
    if !caller.can("runs.trigger", &crate::authz::Scope::Repo { repo: repo.name.clone() }) {
        return Err((http::StatusCode::FORBIDDEN, format!("running {which} by hand needs `runs.trigger` on {}", repo.name)));
    }
    let jobs: Vec<String> = ask.get("jobs").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default();
    let inputs = ask.get("inputs").and_then(Value::as_object).cloned().unwrap_or_default();
    if ask.get("draft").and_then(Value::as_bool) == Some(true) {
        let (author, _) = super::diffs::author_of(&caller.name, Some(caller.kind));
        let d = super::pipeline_drafts::open_for(hub, &repo.name, &which, &author)
            .await
            .map_err(|e| (http::StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?
            .ok_or_else(|| (http::StatusCode::NOT_FOUND, format!("you have no draft of {which} in {}: a draft runs only by its author's hand", repo.name)))?;
        return super::uploads::draft_run(hub, repo, &d, caller, &text("event").unwrap_or_else(|| "push".into()), &jobs, inputs).await;
    }
    if let Some(e) = text("event").filter(|e| e != "workflow_dispatch" && e != "manual") {
        return Err((http::StatusCode::BAD_REQUEST, format!("a published workflow runs by hand as workflow_dispatch, not as `{e}`: a draft runs as the event you pick (W29-R14)")));
    }
    let mut git_ref = match text("ref") {
        Some(r) if !r.eq_ignore_ascii_case("HEAD") => r,
        _ => {
            let def = facts(hub, repo).await.default_branch;
            if def.trim().is_empty() || def.trim().eq_ignore_ascii_case("HEAD") { "main".to_owned() } else { def }
        }
    };
    let explicit_sha = if let Some(s) = text("sha") {
        if s.len() != 40 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err((http::StatusCode::BAD_REQUEST, "`sha` is a commit's 40 hex digits".to_owned()));
        }
        Some(s)
    } else {
        None
    };
    let target_provider = text("provider");
    let selected = super::providers::chosen(hub, repo).await;
    let targets = super::providers::select_dispatch_targets(&repo.name, &selected, target_provider.as_deref())?;
    // Pre-validate local ref before calling external providers so invalid refs never trigger GHA.
    let resolved_kiln = if targets.iter().any(|p| p == super::providers::KILN) {
        let (full_ref, mut sha) = named_ref(hub, repo, &git_ref).await.map_err(|r| (r.status, r.message))?;
        let resolved = full_ref.strip_prefix("refs/heads/").unwrap_or(&full_ref);
        if !resolved.is_empty() && !resolved.eq_ignore_ascii_case("HEAD") {
            git_ref = resolved.to_owned();
        }
        if let Some(s) = explicit_sha.as_ref() {
            sha = s.clone();
        }
        Some((full_ref, sha))
    } else {
        None
    };
    let dispatched = super::providers::dispatch_all(hub, repo, &which, &git_ref, &Value::Object(inputs.clone()), target_provider.as_deref()).await?;
    let ext_json: Vec<Value> = dispatched.external_runs.iter().map(|(p, rid)| serde_json::json!({ "provider": p, "run_id": rid })).collect();
    if !dispatched.run_kiln {
        let mut out = serde_json::json!({ "dispatched": true, "ref": git_ref, "external_runs": ext_json });
        if let Some((p, rid)) = dispatched.external_runs.first()
            && let Some(o) = out.as_object_mut()
        {
            o.insert("provider".into(), Value::String(p.clone()));
            if let Some(id) = rid {
                o.insert("run_id".into(), Value::String(id.clone()));
            }
        }
        return Ok(out);
    }
    let (full_ref, sha) = match resolved_kiln {
        Some(pair) => pair,
        None => {
            let (full_ref, mut sha) = named_ref(hub, repo, &git_ref).await.map_err(|r| (r.status, r.message))?;
            if let Some(s) = explicit_sha {
                sha = s;
            }
            (full_ref, sha)
        }
    };
    let kiln_run_id = dispatch_with(hub, repo, (full_ref, sha.clone()), (&which, &jobs), &inputs, (&caller.name, caller.started_by(), caller.agent.as_deref()), false)
        .await
        .map_err(|r| (r.status, r.message))?;
    let mut out = serde_json::json!({ "dispatched": true, "ref": git_ref, "sha": sha });
    if let Some(run_id) = kiln_run_id.or_else(|| dispatched.external_runs.iter().find_map(|(_, rid)| rid.clone()))
        && let Some(o) = out.as_object_mut()
    {
        o.insert("run_id".into(), Value::String(run_id));
    }
    if !ext_json.is_empty()
        && let Some(o) = out.as_object_mut()
    {
        o.insert("external_runs".into(), Value::Array(ext_json));
    }
    Ok(out)
}

/// [`dispatch`] at a ref and commit resolved already: workflow `which`, or one job of it and the
/// jobs that job needs.
async fn dispatch_with(
    hub: &Hub,
    repo: &Repo,
    (full_ref, sha): (String, String),
    (which, jobs): (&str, &[String]),
    given: &serde_json::Map<String, serde_json::Value>,
    (actor, started_by, session): Asker<'_>,
    offered: bool,
) -> Result<Option<String>, Refused> {
    if !hub.ci.enabled() {
        return Err(refused(http::StatusCode::NOT_FOUND, "The CI engine is off ([ci] enabled)."));
    }
    let commit = load::load(hub, repo, &sha).await.map_err(|e| refused(http::StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
    let Some(l) = commit.workflows.iter().find(|l| l.path == which || l.path.rsplit('/').next() == Some(which)) else {
        return Err(refused(http::StatusCode::NOT_FOUND, format!("Workflow {which} not found at {full_ref}")));
    };
    let only;
    let l = if jobs.is_empty() {
        l
    } else {
        let w = l.workflow.as_ref().and_then(|w| super::uploads::only_jobs(w, jobs)).ok_or_else(|| refused(http::StatusCode::NOT_FOUND, format!("{} has no job {}", l.path, jobs.iter().map(|j| format!("`{j}`")).collect::<Vec<_>>().join(", "))))?;
        only = load::Loaded { workflow: Some(w), ..l.clone() };
        &only
    };
    // Bugbash #5: wire `matches_manual(w, &probe, true)` for `by_hand`, `on_trigger("manual")`,
    // and explicit `workflow_dispatch` (NOT gated on `offered == true`), allowing push-only GHA
    // workflows to be manually dispatched while still refusing `workflow_call`-only, empty-job,
    // and Kiln `on: { manual: false }` workflows.
    let probe = Event { name: "workflow_dispatch".into(), repo: repo.name.clone(), git_ref: full_ref.clone(), sha: sha.clone(), actor: actor.to_owned(), trusted: true, source: Source::Api, ..Event::default() };
    let declared = match l.workflow.as_ref() {
        Some(w) => {
            if let Err(why) = kiln_ci::trigger::matcher::matches_manual(w, &probe, true) {
                return Err(refused(http::StatusCode::UNPROCESSABLE_ENTITY, why));
            }
            w.on.iter().find(|t| t.event == "workflow_dispatch").map(|t| t.inputs.clone()).unwrap_or_default()
        }
        None if l.program.is_some() => Vec::new(),
        None => return Err(refused(http::StatusCode::UNPROCESSABLE_ENTITY, "Workflow does not have 'workflow_dispatch' trigger")),
    };
    let taken: serde_json::Map<String, serde_json::Value>;
    let given = if offered {
        taken = given.iter().filter(|(k, _)| declared.iter().any(|i| i.name.eq_ignore_ascii_case(k))).map(|(k, v)| (k.clone(), v.clone())).collect();
        &taken
    } else {
        given
    };
    let (typed, strings) = kiln_ci::trigger::dispatch::inputs(&declared, given).map_err(|m| refused(http::StatusCode::UNPROCESSABLE_ENTITY, m))?;
    let f = facts(hub, repo).await;
    let (message, _) = gitops::commit_info(hub, repo, &sha).await;
    let mut e = Event { name: "workflow_dispatch".into(), repo: repo.name.clone(), git_ref: full_ref, sha, actor: actor.to_owned(), trusted: true, source: Source::Api, message: Some(message.clone()), started_by, ..Event::default() };
    e.payload = context::workflow_dispatch(&e, &f.repo, &l.path, &strings);
    // W29-R27: a code workflow made for this dispatch, then held to the jobs asked for.
    let made;
    let l = match load::for_event(hub, repo, &e, l).await.map_err(|err| refused(http::StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}")))? {
        Some(mut m) => {
            if !jobs.is_empty() {
                let w = m.workflow.as_ref().and_then(|w| super::uploads::only_jobs(w, jobs)).ok_or_else(|| refused(http::StatusCode::NOT_FOUND, format!("{} has no job {}", m.path, jobs.iter().map(|j| format!("`{j}`")).collect::<Vec<_>>().join(", "))))?;
                m.workflow = Some(w);
            }
            made = m;
            &made
        }
        None => l,
    };
    let (tx, rx) = crate::memory::queue::answer();
    let reply = super::dispatch::Given { reply: Some(tx), agent: session.map(str::to_owned), ..super::dispatch::Given::default() };
    let started = start_given_opt(hub, repo, &e, l, (&message, actor), typed, reply, true).await.map_err(|err| refused(http::StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}")))?;
    if !started {
        return Ok(None);
    }
    Ok(crate::rt::timeout(std::time::Duration::from_secs(30), rx.recv()).await.ok().and_then(Result::ok))
}

/// kiln's `agent` event (W03-R09, W20): agent `agent` asks for a run of workflow `which` at
/// `git_ref`, one that takes it (`on: { agent: { agents, inputs } }`, its `agents` naming it or
/// `*`), with `inputs` typed and checked as `workflow_dispatch`'s are. The agent (its principal) is
/// the run's actor; `session`, the agent session it is (its whole id), when it's one.
pub async fn agent(hub: &Hub, repo: &Repo, git_ref: &str, which: &str, given: &serde_json::Map<String, serde_json::Value>, (agent, started_by, session): Asker<'_>) -> Result<(), Refused> {
    if !hub.ci.enabled() {
        return Err(refused(http::StatusCode::NOT_FOUND, "The CI engine is off ([ci] enabled)."));
    }
    let (full_ref, sha) = named_ref(hub, repo, git_ref).await?;
    let commit = load::load(hub, repo, &sha).await.map_err(|e| refused(http::StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
    let Some(l) = commit.workflows.iter().find(|l| l.path == which || l.path.rsplit('/').next() == Some(which)) else {
        return Err(refused(http::StatusCode::NOT_FOUND, format!("Workflow {which} not found at {git_ref}")));
    };
    let Some(declared) = l.workflow.as_ref().and_then(|w| w.on.iter().find(|t| t.event == "agent")).map(|t| t.inputs.clone()) else {
        return Err(refused(http::StatusCode::UNPROCESSABLE_ENTITY, format!("{} doesn't take kiln's `agent` event (`on: agent`)", l.path)));
    };
    let (typed, strings) = kiln_ci::trigger::dispatch::inputs(&declared, given).map_err(|m| refused(http::StatusCode::UNPROCESSABLE_ENTITY, m))?;
    let f = facts(hub, repo).await;
    let (message, _) = gitops::commit_info(hub, repo, &sha).await;
    let mut e = Event { name: "agent".into(), repo: repo.name.clone(), git_ref: full_ref, sha, actor: agent.to_owned(), trusted: true, source: Source::Agent, message: Some(message.clone()), started_by, ..Event::default() };
    e.payload = context::workflow_dispatch(&e, &f.repo, &l.path, &strings);
    if let Some(p) = e.payload.as_object_mut() {
        p.insert("sender".into(), serde_json::json!({ "login": agent, "type": "Bot" }));
        p.insert("kiln".into(), serde_json::json!({ "agent": agent }));
    }
    let asked = super::dispatch::Given { agent: session.map(str::to_owned), ..super::dispatch::Given::default() };
    match start_given(hub, repo, &e, l, (&message, agent), typed, asked).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(refused(http::StatusCode::FORBIDDEN, format!("{} doesn't take a run asked for by {agent} (its `agents`)", l.path))),
        Err(err) => Err(refused(http::StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}"))),
    }
}

/// `repository_dispatch` (W03-R11): runs the default branch's workflows that listen for
/// `event_type`, with `client_payload` in the event; held to `started_by` as `workflow_dispatch` is.
pub async fn repository_dispatch(hub: &Hub, repo: &Repo, event_type: &str, client_payload: &serde_json::Value, actor: &str, started_by: Option<serde_json::Value>) -> Result<usize, Refused> {
    if !hub.ci.enabled() {
        return Err(refused(http::StatusCode::NOT_FOUND, "The CI engine is off ([ci] enabled)."));
    }
    if event_type.is_empty() || event_type.chars().count() > 100 {
        return Err(refused(http::StatusCode::UNPROCESSABLE_ENTITY, "event_type must be 1 to 100 characters"));
    }
    if client_payload.as_object().is_some_and(|o| o.len() > 10) {
        return Err(refused(http::StatusCode::UNPROCESSABLE_ENTITY, "client_payload can have at most 10 top-level properties"));
    }
    let f = facts(hub, repo).await;
    let (full_ref, sha) = named_ref(hub, repo, &f.default_branch).await?;
    let commit = load::load(hub, repo, &sha).await.map_err(|e| refused(http::StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
    let (message, _) = gitops::commit_info(hub, repo, &sha).await;
    let mut e = Event { name: "repository_dispatch".into(), action: event_type.to_owned(), repo: repo.name.clone(), git_ref: full_ref, sha, actor: actor.to_owned(), trusted: true, source: Source::Api, message: Some(message.clone()), started_by, ..Event::default() };
    e.payload = context::repository_dispatch(&e, &f.repo, client_payload);
    let mut started = 0;
    for l in commit.workflows.iter().filter(|l| l.runs && !l.has_errors()) {
        if start(hub, repo, &e, l, &message, actor, serde_json::Value::Null).await.map_err(|err| refused(http::StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}")))? {
            started += 1;
        }
    }
    Ok(started)
}

/// `registry_package` (W12-R07): a package (an image tag) was published or updated in kiln's
/// registry under the repository's name; the default branch's workflows that listen for it run,
/// with the package in `github.event.registry_package`.
pub async fn registry_package(hub: &Hub, repo: &Repo, action: &str, package: &serde_json::Value, actor: &str) -> Result<usize, Refused> {
    if !hub.ci.enabled() {
        return Err(refused(http::StatusCode::NOT_FOUND, "The CI engine is off ([ci] enabled)."));
    }
    let f = facts(hub, repo).await;
    let (full_ref, sha) = named_ref(hub, repo, &f.default_branch).await?;
    let commit = load::load(hub, repo, &sha).await.map_err(|e| refused(http::StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
    let listening: Vec<&load::Loaded> = commit.workflows.iter().filter(|l| l.runs && !l.has_errors() && l.workflow.as_ref().is_some_and(|w| w.on.iter().any(|t| t.event == "registry_package"))).collect();
    if listening.is_empty() {
        return Ok(0);
    }
    let (message, _) = gitops::commit_info(hub, repo, &sha).await;
    let mut e = Event { name: "registry_package".into(), action: action.to_owned(), repo: repo.name.clone(), git_ref: full_ref, sha, actor: actor.to_owned(), trusted: true, source: Source::Api, message: Some(message.clone()), ..Event::default() };
    e.payload = serde_json::json!({ "action": action, "registry_package": package, "repository": f.repo.payload(), "sender": { "login": actor, "type": "User" } });
    let mut started = 0;
    for l in listening {
        if start(hub, repo, &e, l, &message, actor, serde_json::Value::Null).await.map_err(|err| refused(http::StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}")))? {
            started += 1;
        }
    }
    Ok(started)
}

/// A run's chain of `workflow_run` triggers is at most this deep (W03-R13, GitHub-exact).
pub const MAX_WORKFLOW_RUN_DEPTH: u64 = 3;
/// How deep a kiln workflow may say it takes part in a chain (`kiln: { chain-depth }`).
pub const MAX_CHAIN_DEPTH: u64 = 10;

/// `workflow_run` (W03-R02, W03-R13): a run was requested or completed. The default branch's
/// workflows that listen for it run there, with the run in `github.event.workflow_run`; kiln's
/// `pipeline` too, once it completed. Chains stop at three levels, or as deep as a listening
/// workflow's `kiln: { chain-depth }` says (ten at most).
pub async fn workflow_run(hub: &Hub, repo: &Repo, action: &str, run: &context::RunSummary, depth: u64) {
    if depth >= MAX_CHAIN_DEPTH {
        tracing::debug!(repo = %repo.name, run = run.id, depth, "workflow_run chain at its limit");
        return;
    }
    let f = facts(hub, repo).await;
    let Ok((full_ref, sha)) = named_ref(hub, repo, &f.default_branch).await else { return };
    let commit = match load::load(hub, repo, &sha).await {
        Ok(c) => c,
        Err(e) => return tracing::warn!(repo = %repo.name, error = %format!("{e:#}"), "workflow_run: the default branch's workflows could not be read"),
    };
    let takes = |w: &kiln_ci::wf::ir::Workflow, event: &str| w.on.iter().any(|t| t.event == event) && depth < w.chain_depth.map_or(MAX_WORKFLOW_RUN_DEPTH, |d| u64::from(d).min(MAX_CHAIN_DEPTH));
    let completed = action == "completed";
    let listening: Vec<&load::Loaded> = commit.workflows.iter().filter(|l| l.runs && !l.has_errors() && l.workflow.as_ref().is_some_and(|w| takes(w, "workflow_run") || (completed && takes(w, "pipeline")))).collect();
    if listening.is_empty() {
        return;
    }
    let (message, _) = gitops::commit_info(hub, repo, &sha).await;
    let mut payload = context::workflow_run(action, run, &f.repo);
    if let Some(o) = payload.as_object_mut() {
        o.insert("kiln".into(), serde_json::json!({ "depth": depth + 1 }));
    }
    let e = Event {
        name: "workflow_run".into(),
        action: action.to_owned(),
        repo: repo.name.clone(),
        git_ref: full_ref,
        sha,
        actor: run.actor.clone(),
        trusted: true,
        source: Source::WorkflowRun,
        payload,
        message: Some(message.clone()),
        workflow: Some(run.name.clone()),
        workflow_path: Some(run.path.clone()),
        conclusion: run.conclusion.clone(),
        workflow_branch: Some(run.head_branch.clone()),
        ..Event::default()
    };
    // kiln's: another workflow's run finished (by its kiln name or path).
    let pipeline = Event { name: "pipeline".into(), ..e.clone() };
    for l in listening {
        let Some(w) = l.workflow.as_ref() else { continue };
        for ev in [takes(w, "workflow_run").then_some(&e), (completed && takes(w, "pipeline")).then_some(&pipeline)].into_iter().flatten() {
            if let Err(err) = start(hub, repo, ev, l, &message, &run.actor, serde_json::Value::Null).await {
                tracing::warn!(repo = %repo.name, workflow = %l.path, event = %ev.name, error = %format!("{err:#}"), "workflow_run");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bugbash #1: `named_ref` always returns canonical `refs/heads/...` / `refs/tags/...`
    /// names (never DWIM short names) from local mirrors AND `ls_remote`, and rejects flag
    /// injections and revspec suffixes like `-flag`, `main~1`, and `HEAD^`.
    #[test]
    fn bugbash_01_named_ref_returns_canonical_refs_and_rejects_unvalidated_revspecs() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            let dir = tempfile::tempdir()?;
            let (origin, work) = (dir.path().join("origin.git"), dir.path().join("work"));
            let o = origin.to_string_lossy().into_owned();
            let w = work.to_string_lossy().into_owned();
            gitops::run_git(&hub, &["init", "-q", "--bare", "-b", "main", &o], LS_REMOTE_TIMEOUT).await?;
            gitops::run_git(&hub, &["init", "-q", "-b", "main", &w], LS_REMOTE_TIMEOUT).await?;
            std::fs::write(work.join("a.txt"), "one\n")?;
            gitops::run_git(&hub, &["-C", &w, "-c", "user.name=T", "-c", "user.email=t@x", "-c", "commit.gpgsign=false", "add", "."], LS_REMOTE_TIMEOUT).await?;
            gitops::run_git(&hub, &["-C", &w, "-c", "user.name=T", "-c", "user.email=t@x", "-c", "commit.gpgsign=false", "commit", "-qm", "c1"], LS_REMOTE_TIMEOUT).await?;
            std::fs::write(work.join("a.txt"), "two\n")?;
            gitops::run_git(&hub, &["-C", &w, "-c", "user.name=T", "-c", "user.email=t@x", "-c", "commit.gpgsign=false", "add", "."], LS_REMOTE_TIMEOUT).await?;
            gitops::run_git(&hub, &["-C", &w, "-c", "user.name=T", "-c", "user.email=t@x", "-c", "commit.gpgsign=false", "commit", "-qm", "c2"], LS_REMOTE_TIMEOUT).await?;
            gitops::run_git(&hub, &["-C", &w, "-c", "user.name=T", "-c", "user.email=t@x", "-c", "commit.gpgsign=false", "tag", "-a", "v1.0", "-m", "release"], LS_REMOTE_TIMEOUT).await?;
            gitops::run_git(&hub, &["-C", &w, "push", "-q", &o, "main", "v1.0"], LS_REMOTE_TIMEOUT).await?;
            let head = String::from_utf8_lossy(&gitops::run_git(&hub, &["-C", &w, "rev-parse", "HEAD"], LS_REMOTE_TIMEOUT).await?).trim().to_owned();

            let repo = hub
                .store
                .upsert_repo(Repo {
                    id: crate::util::new_id(),
                    name: "acme/named-ref".into(),
                    clone_url: o.clone(),
                    branches: Vec::new(),
                    poll_seconds: 60,
                    enabled: true,
                    created_at: crate::util::now_unix(),
                    last_polled_at: None,
                    last_error: None,
                    mode: "upstream".into(),
                    default_branch: None,
                    mirror: None,
                })
                .await?;

            // Tier 3 (`ls_remote` fallback before mirror exists): canonical refs for branch, annotated tag, and HEAD.
            assert_eq!(named_ref(&hub, &repo, "main").await.map_err(|e| anyhow::anyhow!("{e:?}"))?, ("refs/heads/main".into(), head.clone()));
            assert_eq!(named_ref(&hub, &repo, "v1.0").await.map_err(|e| anyhow::anyhow!("{e:?}"))?, ("refs/tags/v1.0".into(), head.clone()));
            assert_eq!(named_ref(&hub, &repo, "HEAD").await.map_err(|e| anyhow::anyhow!("{e:?}"))?, ("refs/heads/main".into(), head.clone()));

            // Tier 2 (local mirror fallback, with empty `store.refs`): MUST still return canonical `refs/...` (never DWIM `"main"` / `"v1.0"`).
            gitops::sync_mirror(&hub, &repo).await?;
            assert!(hub.store.refs(repo.id.clone()).await?.is_empty());
            assert_eq!(named_ref(&hub, &repo, "main").await.map_err(|e| anyhow::anyhow!("{e:?}"))?, ("refs/heads/main".into(), head.clone()));
            assert_eq!(named_ref(&hub, &repo, "v1.0").await.map_err(|e| anyhow::anyhow!("{e:?}"))?, ("refs/tags/v1.0".into(), head.clone()));
            assert_eq!(named_ref(&hub, &repo, "refs/heads/main").await.map_err(|e| anyhow::anyhow!("{e:?}"))?, ("refs/heads/main".into(), head.clone()));
            assert_eq!(named_ref(&hub, &repo, "HEAD").await.map_err(|e| anyhow::anyhow!("{e:?}"))?, ("refs/heads/main".into(), head));

            // Invalid flag / revspec inputs are rejected with 422 before hitting git.
            for bad in ["-flag", "--verify", "main~1", "HEAD^", "main..HEAD", ""] {
                let err = named_ref(&hub, &repo, bad).await.err().ok_or_else(|| anyhow::anyhow!("expected error for `{bad}`"))?;
                assert_eq!(err.status, http::StatusCode::UNPROCESSABLE_ENTITY, "bad ref `{bad}`: {err:?}");
            }
            Ok(())
        })
    }

    /// Bugbash #5: `workflow_dispatch` and `by_hand` run push-only `.github/workflows/*.yml`
    /// workflows via `matches_manual(..., true)` (not gated on `offered == true`), while still
    /// refusing `workflow_call`-only and Kiln `on: { manual: false }` workflows with 422.
    #[test]
    fn bugbash_05_manual_dispatch_and_by_hand_run_push_only_gha_workflow() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub_with(|cfg| cfg.ci.enabled = true).await?;
            crate::ci::dispatch::spawn(Arc::clone(&hub));
            struct Stop(Arc<Hub>);
            impl Drop for Stop {
                fn drop(&mut self) {
                    self.0.shutdown.cancel();
                }
            }
            let _stop = Stop(Arc::clone(&hub));
            let dir = tempfile::tempdir()?;
            let (origin, work) = (dir.path().join("origin.git"), dir.path().join("work"));
            let o = origin.to_string_lossy().into_owned();
            let w = work.to_string_lossy().into_owned();
            gitops::run_git(&hub, &["init", "-q", "--bare", "-b", "main", &o], LS_REMOTE_TIMEOUT).await?;
            gitops::run_git(&hub, &["init", "-q", "-b", "main", &w], LS_REMOTE_TIMEOUT).await?;
            std::fs::create_dir_all(work.join(".github/workflows"))?;
            std::fs::create_dir_all(work.join(".kiln"))?;
            std::fs::write(
                work.join(".github/workflows/push-only.yml"),
                "name: PushOnly\non: [push]\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n",
            )?;
            std::fs::write(
                work.join(".github/workflows/reusable.yml"),
                "name: Reusable\non:\n  workflow_call: {}\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: echo ok\n",
            )?;
            std::fs::write(
                work.join(".kiln/no-manual.yaml"),
                "name: NoManual\non:\n  manual: false\n  push: {}\njobs:\n  build:\n    runs-on: linux\n    steps:\n      - run: echo ok\n",
            )?;
            gitops::run_git(&hub, &["-C", &w, "-c", "user.name=T", "-c", "user.email=t@x", "-c", "commit.gpgsign=false", "add", "."], LS_REMOTE_TIMEOUT).await?;
            gitops::run_git(&hub, &["-C", &w, "-c", "user.name=T", "-c", "user.email=t@x", "-c", "commit.gpgsign=false", "commit", "-qm", "init"], LS_REMOTE_TIMEOUT).await?;
            gitops::run_git(&hub, &["-C", &w, "push", "-q", &o, "main"], LS_REMOTE_TIMEOUT).await?;

            let repo = hub
                .store
                .upsert_repo(Repo {
                    id: crate::util::new_id(),
                    name: "acme/bb5".into(),
                    clone_url: o,
                    branches: Vec::new(),
                    poll_seconds: 60,
                    enabled: true,
                    created_at: crate::util::now_unix(),
                    last_polled_at: None,
                    last_error: None,
                    mode: "upstream".into(),
                    default_branch: Some("main".into()),
                    mirror: None,
                })
                .await?;
            gitops::sync_mirror(&hub, &repo).await?;

            // Explicit `workflow_dispatch` on a push-only GHA workflow succeeds (not gated on offered).
            workflow_dispatch(&hub, &repo, "main", ".github/workflows/push-only.yml", &serde_json::Map::new(), ("ada", None, None))
                .await
                .map_err(|e| anyhow::anyhow!("push-only workflow_dispatch failed: {e:?}"))?;

            // `by_hand` on the same push-only GHA workflow also succeeds!
            let owner = crate::authz::Caller::owner();
            let ans = by_hand(&hub, &owner, &repo, &serde_json::json!({ "workflow": ".github/workflows/push-only.yml", "ref": "main" }))
                .await
                .map_err(|e| anyhow::anyhow!("by_hand failed: {e:?}"))?;
            assert_eq!(ans.get("dispatched"), Some(&serde_json::json!(true)));

            // Reusable-only (`workflow_call`) workflow is STILL refused with 422.
            let reusable_err = workflow_dispatch(&hub, &repo, "main", ".github/workflows/reusable.yml", &serde_json::Map::new(), ("ada", None, None))
                .await
                .err()
                .ok_or_else(|| anyhow::anyhow!("reusable-only workflow should be refused"))?;
            assert_eq!(reusable_err.status, http::StatusCode::UNPROCESSABLE_ENTITY);

            // Kiln dialect workflow without `workflow_dispatch` / `manual` is STILL refused with 422.
            let kiln_err = workflow_dispatch(&hub, &repo, "main", ".kiln/no-manual.yaml", &serde_json::Map::new(), ("ada", None, None))
                .await
                .err()
                .ok_or_else(|| anyhow::anyhow!("kiln push-only workflow should be refused"))?;
            assert_eq!(kiln_err.status, http::StatusCode::UNPROCESSABLE_ENTITY);

            Ok(())
        })
    }
}
