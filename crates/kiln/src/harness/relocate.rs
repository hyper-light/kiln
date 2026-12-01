//! Moving an agent session to another runner, as the server sees to it (`docs/reach.md` §8).
//!
//! The server checks the runner it goes to (connected, the same harness installed, reach on both
//! ends), then sees to the folder: a session working in a git repository goes on in that
//! repository's copy on the other machine, kept in step by sync (one there already, or one made
//! now: a sync task copies the repository over, uncommitted work included, and keeps both copies
//! in step from then on). Then it tells the session's runner to move it there; that runner hands
//! the session over itself, over reach, once its turn is over (`super::session`, `super::moving`).
//!
//! What it does as it goes shows in the session's timeline.

use std::sync::Arc;
use std::time::{Duration, Instant};

use super::model::Command;
use super::registry::{Location, Sent};
use crate::hub::Hub;
use crate::sync::places::{Place, Row};
use crate::sync::tasks::{Ask, Kind as TaskKind, Source, Target};

/// How long copying a repository over may take.
const COPY_FOR: Duration = Duration::from_secs(30 * 60);

/// `cwd` is `root` or inside it.
pub(super) fn within(cwd: &str, root: &str) -> Option<String> {
    let root = root.trim_end_matches('/');
    if cwd == root {
        return Some(String::new());
    }
    cwd.strip_prefix(root).and_then(|r| r.strip_prefix('/')).map(str::to_owned)
}

/// `path` with `rel` under it.
fn join(path: &str, rel: &str) -> String {
    if rel.is_empty() { path.to_owned() } else { format!("{}/{rel}", path.trim_end_matches('/')) }
}

fn homed(path: &str, home: Option<&str>) -> String {
    match home.and_then(|h| within(path, h)) {
        Some(rel) if rel.is_empty() => "~".to_owned(),
        Some(rel) => format!("~/{rel}"),
        None => path.to_owned(),
    }
}

/// Start moving session `id` to runner `to`: Ok once it is under way (what it does next shows in
/// its timeline), or why it can't. `now`: the turn under way doesn't finish here; it is
/// interrupted once the other runner is ready, and picked up there. `kind`: it goes on there in
/// this other harness, its conversation carried over, with `model` (None: that one's default).
///
/// Its subagents (`Info::subagent`) on the machine it leaves go along, each in its own harness, so
/// they stay on their agent's machine (docs/goals.md, "A plan's steps side by side"); one that
/// can't says why in its timeline. A subagent doesn't move by itself while its agent is there.
pub async fn start(hub: &Arc<Hub>, id: &str, to: &str, now: bool, kind: Option<String>, model: Option<String>) -> Result<serde_json::Value, String> {
    let all = hub.harness.list();
    if let Some(p) = all.iter().find(|i| i.id == id).filter(|i| i.subagent).and_then(|i| i.parent.as_deref()).and_then(|p| all.iter().find(|a| a.id == p)) {
        return Err(format!("it's the subagent of {}, and it goes where its agent goes: move {} and it comes along", p.name, p.name));
    }
    let leaves = hub.harness.location(id);
    // Named as people see it (its label, docs/machines.md): the runner kiln knows by its machine id.
    let to = to.strip_prefix("agent:").unwrap_or(to);
    let to = &hub.machine_named(to).unwrap_or_else(|| to.to_owned());
    let moved = start_one(hub, id, to, now, kind, model).await?;
    // Gone on where it was (a stranded session taken up again by its own runner): its subagents are
    // there already.
    let stays = leaves.as_ref().is_some_and(|l| *l == Location::Machine(to.clone()));
    for c in all.iter().filter(|c| !stays && c.subagent && c.parent.as_deref() == Some(id) && c.status != super::model::Status::Exited && hub.harness.location(&c.id) == leaves) {
        if let Err(e) = start_one(hub, &c.id, to, now, None, None).await {
            say(hub, &c.id, &format!("Couldn't go along with its agent to {}: {e}", hub.shown(to))).await;
        }
    }
    Ok(moved)
}

/// A crashed session (`Status::Crashed`) resumed in place: a fresh harness process on its own
/// machine (or the server itself for `Location::Local`), under its own id, continuing its
/// conversation the way its harness does (`super::moving`: Claude Code its own transcript, Codex a
/// thread of its conversation's items, the rest its conversation in words), so its plans and goal
/// stack stay its own; then each of its subagents that crashed with it, still its children. One
/// that ended or errored stays so.
pub async fn resume(hub: &Arc<Hub>, id: &str) -> Result<serde_json::Value, String> {
    resume_in_batch(hub, id, None).await
}

pub(crate) async fn resume_in_batch(
    hub: &Arc<Hub>,
    id: &str,
    mut timed_out_voters: Option<&mut std::collections::HashSet<Vec<u64>>>,
) -> Result<serde_json::Value, String> {
    if hub.harness.is_durably_closed_or_archived(hub, id).await {
        return Err("cannot restart or resume a closed or archived session".into());
    }
    let all = hub.harness.list();
    let info = all.iter().find(|i| i.id == id).ok_or_else(|| "no such agent".to_owned())?;
    if info.status != super::model::Status::Crashed {
        return Err(format!("only a crashed agent is resumed in place: this one is {}", super::wait::stand(info)));
    }
    match hub.harness.location(id) {
        Some(Location::Local) => {
            if info.isolation.is_some() && hub.harness.local.microvm().is_none() {
                return Err(crate::sandbox::NO_MICROVM.to_owned());
            }
            hub.harness.resume_local_with(hub, id, Some(info.cwd.clone()), timed_out_voters.as_deref_mut()).await?;
            let resumed = serde_json::json!({ "moving": "local", "from_store": true });
            say(hub, id, &resumed_how(&info.kind)).await;
            let mut children = Vec::new();
            for c in all.iter().filter(|c| c.parent.as_deref() == Some(id) && c.status == super::model::Status::Crashed) {
                match hub.harness.resume_local_with(hub, &c.id, Some(c.cwd.clone()), timed_out_voters.as_deref_mut()).await {
                    Ok(()) => children.push(c.id.clone()),
                    Err(e) => say(hub, &c.id, &format!("Couldn't resume with its agent: {e}")).await,
                }
            }
            Ok(serde_json::json!({ "resumed": resumed, "subagents": children }))
        }
        Some(Location::Machine(machine)) => {
            let resumed = start_one_with(hub, id, &machine, true, None, None, timed_out_voters.as_deref_mut()).await?;
            say(hub, id, &resumed_how(&info.kind)).await;
            let mut children = Vec::new();
            for c in all.iter().filter(|c| c.parent.as_deref() == Some(id) && c.status == super::model::Status::Crashed) {
                match start_one_with(hub, &c.id, &machine, true, None, None, timed_out_voters.as_deref_mut()).await {
                    Ok(_) => children.push(c.id.clone()),
                    Err(e) => say(hub, &c.id, &format!("Couldn't resume with its agent: {e}")).await,
                }
            }
            Ok(serde_json::json!({ "resumed": resumed, "subagents": children }))
        }
        None => Err("it runs on no machine".into()),
    }
}

/// Explicit manual recovery of a session whose harness is missing/disappeared or whose Raft
/// ownership is in limbo (`agents.restart` / `sessions.restart` fallback). Starts a fresh harness
/// in the exact matching host or microVM engine, preserving conversation history, workspace, and
/// monotonic epoch (`E -> E+1`), while refusing closed or archived sessions.
pub async fn resume_lost(hub: &Arc<Hub>, id: &str) -> Result<serde_json::Value, String> {
    if hub.harness.is_durably_closed_or_archived(hub, id).await {
        return Err("cannot restart or resume a closed or archived session".into());
    }
    let all = hub.harness.list();
    let info = all.iter().find(|i| i.id == id).ok_or_else(|| "no such agent".to_owned())?;
    match hub.harness.location(id) {
        Some(Location::Local) => {
            if info.isolation.is_some() && hub.harness.local.microvm().is_none() {
                return Err(crate::sandbox::NO_MICROVM.to_owned());
            }
            hub.harness.resume_local(hub, id, Some(info.cwd.clone())).await?;
            let resumed = serde_json::json!({ "moving": "local", "from_store": true });
            say(hub, id, &resumed_how(&info.kind)).await;
            let mut children = Vec::new();
            for c in all.iter().filter(|c| c.parent.as_deref() == Some(id) && c.status == super::model::Status::Crashed) {
                match hub.harness.resume_local(hub, &c.id, Some(c.cwd.clone())).await {
                    Ok(()) => children.push(c.id.clone()),
                    Err(e) => say(hub, &c.id, &format!("Couldn't resume with its agent: {e}")).await,
                }
            }
            Ok(serde_json::json!({ "resumed": resumed, "subagents": children }))
        }
        Some(Location::Machine(machine)) => {
            check_in_place_capable(hub, &machine, info)?;
            hub.harness.resume_on_lost(hub, id, &machine, Some(info.cwd.clone())).await?;
            let resumed = serde_json::json!({ "moving": machine, "from_store": true });
            say(hub, id, &resumed_how(&info.kind)).await;
            let mut children = Vec::new();
            for c in all.iter().filter(|c| c.parent.as_deref() == Some(id) && c.status == super::model::Status::Crashed) {
                match start_one(hub, &c.id, &machine, true, None, None).await {
                    Ok(_) => children.push(c.id.clone()),
                    Err(e) => say(hub, &c.id, &format!("Couldn't resume with its agent: {e}")).await,
                }
            }
            Ok(serde_json::json!({ "resumed": resumed, "subagents": children }))
        }
        None => Err("it runs on no machine".into()),
    }
}

/// What a crashed session of harness `kind` is resumed as, in its timeline: in its own conversation
/// where its harness keeps one kiln can continue, else said plainly that it's given it in words.
fn resumed_how(kind: &str) -> String {
    use super::kinds::{Kind, Protocol};
    let named = Kind::get(kind).map_or(kind, |k| k.name);
    match Kind::get(kind).map(|k| k.protocol) {
        Some(Protocol::ClaudeStreamJson) => format!("It crashed and is resumed in place: a fresh {named} process going on in its own conversation (--resume)."),
        Some(Protocol::CodexAppServer) => format!("It crashed and is resumed in place: a fresh {named} process going on in its own thread (thread/resume)."),
        Some(Protocol::PiRpc) => format!("It crashed and is resumed in place: a fresh {named} process going on in its own session (--session-id)."),
        Some(Protocol::Acp(_)) => format!("It crashed and is resumed in place: a fresh {named} process loading its own session (session/load), or, if it can't load sessions, given the conversation in words, as it says."),
        Some(Protocol::Terminal) | None => format!("It crashed and can't be resumed in its own conversation: {named} keeps none kiln can continue."),
    }
}

/// Whether runner `to` can run a microVM session (checked via `lineage::isolation_on` and its Hex
/// node's `shards-image` class, matching `lineage::able`).
fn isolated_capable(hub: &Hub, to: &str) -> Result<(), String> {
    let target = format!("agent:{to}");
    super::lineage::isolation_on(hub, &target).map_err(|e| e.to_string())?;
    let facts = hub.agents.load().get(to).and_then(|a| a.facts.as_deref().cloned());
    if let Some(crate::harness::engine::NodeImages::NotListed { why }) = facts.as_ref().map(crate::harness::engine::node_images) {
        return Err(format!("{}'s Hex node lists no `shards-image` class: {why}", hub.shown(to)));
    }
    Ok(())
}

/// Check that runner `to` can run session `info` in place without downgrading microVM isolation.
fn check_in_place_capable(hub: &Hub, to: &str, info: &super::session::Info) -> Result<(), String> {
    let named = super::kinds::Kind::get(&info.kind).map_or_else(|| info.kind.clone(), |k| k.name.to_owned());
    if let Some(isolation) = info.isolation.as_ref() {
        isolated_capable(hub, to)?;
        let has_image = isolation.image.as_deref().is_some_and(|img| img.starts_with(crate::sandbox::isolated::KEPT))
            || crate::agentfiles::builtin::ALL.iter().any(|b| b.harness == info.kind);
        if !has_image {
            return Err(format!("kiln ships no Agentfile for {named}: choose one of yours"));
        }
    } else {
        let installed = hub.harness.kinds().get(&format!("agent:{to}")).is_some_and(|ks| ks.iter().any(|k| k.id == info.kind && k.available));
        if !installed {
            return Err(format!("{named} is not installed on {}", hub.shown(to)));
        }
    }
    Ok(())
}

/// [`start`], for session `id` alone.
async fn start_one(hub: &Arc<Hub>, id: &str, to: &str, now: bool, kind: Option<String>, model: Option<String>) -> Result<serde_json::Value, String> {
    start_one_with(hub, id, to, now, kind, model, None).await
}

async fn start_one_with(
    hub: &Arc<Hub>,
    id: &str,
    to: &str,
    now: bool,
    kind: Option<String>,
    model: Option<String>,
    timed_out_voters: Option<&mut std::collections::HashSet<Vec<u64>>>,
) -> Result<serde_json::Value, String> {
    if hub.harness.is_durably_closed_or_archived(hub, id).await {
        return Err("cannot restart or resume a closed or archived session".into());
    }
    let to = to.strip_prefix("agent:").unwrap_or(to).to_owned();
    let info = hub.harness.list().into_iter().find(|i| i.id == id).ok_or_else(|| "no such agent".to_owned())?;
    let location = hub.harness.location(id);
    let local = location == Some(Location::Local);
    let from = match location {
        Some(Location::Machine(m)) => m,
        Some(Location::Local) if hub.harness.never_started(id) => "the kiln server".to_owned(),
        _ => return Err("the kiln server keeps the agents it runs once they've started: only one whose harness never started there moves".into()),
    };
    // Crashed (its harness gone with the runner process that held it, its machine up: Amphora,
    // 2026-11-12 21:12:49Z): verify capability & isolation (NEVER downgrade microVM to host!), then
    // resume in place from the server's copy of its conversation.
    if from == to && info.status == super::model::Status::Crashed && kind.is_none() {
        check_in_place_capable(hub, &to, &info)?;
        hub.harness.resume_on_with_timeout_cache(hub, id, &to, Some(info.cwd.clone()), timed_out_voters).await?;
        return Ok(serde_json::json!({ "moving": to, "from_store": true }));
    }
    if from == to {
        return Err(format!("it runs on {} already", hub.shown(&to)));
    }
    // Its workspace volume goes with it by Slates' own move, inside kiln's Slates fleet (docs/agentic.md W7; kiln goal
    // 95101ef3, K4): planned here, moved by its runner once its turn is over, before the session is handed over.
    // Refused by kind, it stays where it is, running.
    let volume_move = match info.workspace.as_ref().and_then(|w| w.made.as_ref()) {
        Some(made) => Some(plan_volume_move(hub, &info.id, &from, &to, made).map_err(|refused| refused.reported())?),
        None => None,
    };
    let connected = hub.agents.load().get(&to).is_some_and(|a| a.connected && !a.ephemeral);
    if !connected {
        return Err(format!("{} is not connected", hub.shown(&to)));
    }
    // The harness it goes on in there: its own, or one its conversation can be carried into.
    let kind = kind.filter(|k| *k != info.kind);
    let goes_on_in = kind.clone().unwrap_or_else(|| info.kind.clone());
    let named = super::kinds::Kind::get(&goes_on_in).map_or_else(|| goes_on_in.clone(), |k| k.name.to_owned());
    if kind.is_some() {
        let carried = [info.kind.as_str(), goes_on_in.as_str()].iter().all(|k| super::kinds::Kind::get(k).is_some_and(super::kinds::Kind::switchable));
        if !carried {
            return Err(format!("a conversation can't be carried from {} to {named}", info.kind_name));
        }
    }
    if let Some(isolation) = info.isolation.as_ref() {
        isolated_capable(hub, &to)?;
        let has_image = (kind.is_none() && isolation.image.as_deref().is_some_and(|img| img.starts_with(crate::sandbox::isolated::KEPT)))
            || crate::agentfiles::builtin::ALL.iter().any(|b| b.harness == goes_on_in);
        if !has_image {
            return Err(format!("kiln ships no Agentfile for {named}: choose one of yours"));
        }
    } else {
        let installed = hub.harness.kinds().get(&format!("agent:{to}")).is_some_and(|ks| ks.iter().any(|k| k.id == goes_on_in && k.available));
        if !installed {
            return Err(format!("{named} is not installed on {}", hub.shown(&to)));
        }
    }
    // Its environment goes on with it, opened again there (docs/agents.md, "Where they apply"): never to a runner
    // that runs none, where it would go on without it.
    if crate::agentenvs::stacked(hub, id) && !crate::agentenvs::resolve::speaks(hub, &to) {
        return Err(format!("it runs with an environment, and {}'s kiln runs no session with one: upgrade it (System → Updates)", hub.shown(&to)));
    }
    if local {
        if kind.is_some() {
            return Err(format!("from the kiln server it goes on in {} alone", info.kind_name));
        }
        let there = homed(&info.cwd, Some(&crate::os::home_dir().to_string_lossy()));
        hub.harness.move_local(hub, id, &to, &there).await?;
        return Ok(serde_json::json!({ "moving": to, "from_server": true }));
    }
    // Its machine is away: it can't hand the session over, so it goes on from the server's copy of
    // its conversation (`docs/conversations.md`, "Resuming on another machine"). Not one whose workspace volume moves:
    // only the runner that holds it moves it.
    if !hub.agents.load().get(&from).is_some_and(|a| a.connected) {
        if volume_move.is_some() {
            return Err(crate::workspace::slates_move::MoveRefused::SourceAway { machine: hub.shown(&from) }.reported());
        }
        if kind.is_some() {
            return Err(format!("{} is away, so it can only go on in {} (from the server's copy of its conversation)", hub.shown(&from), info.kind_name));
        }
        let (there, _) = folder(hub, id, &from, &to, &info.cwd, true).await?;
        hub.harness.resume_on(hub, id, &to, Some(there)).await?;
        return Ok(serde_json::json!({ "moving": to, "from_store": true }));
    }
    for m in [&from, &to] {
        if hub.instances.load().newest_with(m, crate::proto::CAP_REACH).is_none() {
            return Err(format!("{}'s runner can't hand sessions over (an older runner: upgrade it)", hub.shown(m)));
        }
        if volume_move.is_some() && !moves_volumes(hub, m) {
            return Err(crate::workspace::slates_move::MoveRefused::OlderRunner { machine: hub.shown(m) }.reported());
        }
    }
    let (hub, id) = (Arc::clone(hub), id.to_owned());
    let to2 = to.clone();
    let isolation = info.isolation.clone();
    let goes_for_place = goes_on_in.clone();
    crate::rt::spawn(async move {
        if let Err(e) = prepare_and_go(&hub, &id, &from, &to2, &info.cwd, now, kind, model, volume_move, isolation, &goes_for_place).await {
            say(&hub, &id, &format!("Couldn't move to {}: {e}", hub.shown(&to2))).await;
        }
    });
    Ok(serde_json::json!({ "moving": to, "kind": goes_on_in }))
}

/// Recover every agent of machine `from`, which is gone (not connected): each goes on on another
/// machine from the server's copy of its conversation ([`start`]), on `to` when it's given, else on
/// the machine that suits it best (connected, not a job's, its harness installed there; one of
/// `from`'s platform first, then the one running the fewest agents). Agents that ended stay where
/// they were, and so do agents its caller may not act on (`among`: the ids of those it may). What became of each:
/// `{id, name, to?, error?}`.
pub async fn recover(hub: &Arc<Hub>, from: &str, to: Option<&str>, among: &std::collections::HashSet<String>) -> Result<Vec<serde_json::Value>, String> {
    use std::collections::HashMap;
    let from = from.strip_prefix("agent:").unwrap_or(from);
    let from = hub.machine_named(from).unwrap_or_else(|| from.to_owned());
    let (connected, os) = {
        let g = hub.agents.load();
        let a = g.get(&from);
        (a.is_some_and(|a| a.connected), a.map(|a| a.os.clone()).unwrap_or_default())
    };
    if connected {
        return Err(format!("{} is connected: its agents move one at a time (Move to…), its runner handing each over", hub.shown(&from)));
    }
    let to = to.map(|t| t.strip_prefix("agent:").unwrap_or(t).trim()).filter(|t| !t.is_empty()).map(|t| hub.machine_named(t).unwrap_or_else(|| t.to_owned()));
    let all = hub.harness.list();
    let on = |id: &str| match hub.harness.location(id) {
        Some(Location::Machine(m)) => Some(m),
        _ => None,
    };
    // A subagent whose agent is there goes along with it ([`start`]).
    let theirs = |i: &super::session::Info| i.subagent && i.parent.as_deref().is_some_and(|p| all.iter().any(|a| a.id == p));
    let agents: Vec<_> = all.iter().filter(|i| on(&i.id).as_deref() == Some(from.as_str()) && i.status != super::model::Status::Exited && !theirs(i) && among.contains(&i.id)).cloned().collect();
    let kinds = hub.harness.kinds();
    let runners: Vec<(String, String)> = hub.agents.load().values().filter(|a| a.connected && !a.ephemeral && !a.outpost && a.name != from).map(|a| (a.name.clone(), a.os.clone())).collect();
    let mut load: HashMap<String, usize> = HashMap::new();
    for i in &all {
        if let Some(m) = on(&i.id) {
            *load.entry(m).or_default() += 1;
        }
    }
    let mut out = Vec::new();
    for a in agents {
        let fits = |m: &str| {
            if a.isolation.is_some() {
                isolated_capable(hub, m).is_ok()
            } else {
                kinds.get(&format!("agent:{m}")).is_some_and(|ks| ks.iter().any(|k| k.id == a.kind && k.available))
            }
        };
        let pick = match &to {
            Some(t) => Some(t.clone()),
            None => runners.iter().filter(|(m, _)| fits(m)).min_by_key(|(m, mos)| (*mos != os, load.get(m).copied().unwrap_or(0), m.clone())).map(|(m, _)| m.clone()),
        };
        let Some(t) = pick else {
            out.push(serde_json::json!({"id": a.id, "name": a.name, "error": format!("no connected machine has {} installed", a.kind_name)}));
            continue;
        };
        match start(hub, &a.id, &t, false, None, None).await {
            Ok(_) => {
                *load.entry(t.clone()).or_default() += 1;
                out.push(serde_json::json!({"id": a.id, "name": a.name, "to": t}));
            }
            Err(e) => out.push(serde_json::json!({"id": a.id, "name": a.name, "to": t, "error": e})),
        }
    }
    Ok(out)
}

async fn say(hub: &Arc<Hub>, id: &str, text: &str) {
    let _ = hub.harness.command(hub, id, Command::Moving { text: text.to_owned() }).await;
}

/// The plan for moving agent `id`'s workspace volume `made` with it from `from` to `to` (K4,
/// `workspace::slates_move::plan`): the fleet the server's `[slates_fleet]` declares, the target's node as its runner
/// last said it, and no other live agent working in the volume.
fn plan_volume_move(hub: &Hub, id: &str, from: &str, to: &str, made: &crate::workspace::slates::Made) -> Result<crate::workspace::slates_move::VolumeMove, crate::workspace::slates_move::MoveRefused> {
    let sharers: Vec<String> = hub
        .harness
        .list()
        .into_iter()
        .filter(|i| i.id != id && i.status != super::model::Status::Exited && i.workspace.as_ref().and_then(|w| w.made.as_ref()).is_some_and(|m| m.volume == made.volume))
        .map(|i| i.name)
        .collect();
    crate::workspace::slates_move::plan(&hub.cfg.slates_fleet, &hub.slates_fleet.members(|_| true), from, to, made, &sharers)
}

/// Whether machine `m`'s newest runner process names [`crate::proto::feature::SLATES_MOVE`]: it moves a workspace
/// volume with its agent, and mounts one that arrived.
fn moves_volumes(hub: &Hub, m: &str) -> bool {
    let inst = hub.instances.load();
    inst.newest(m).and_then(|p| inst.get(p)).is_some_and(|i| crate::proto::feature::speaks(&i.features, crate::proto::feature::SLATES_MOVE))
}

#[allow(clippy::too_many_arguments)]
async fn prepare_and_go(
    hub: &Arc<Hub>,
    id: &str,
    from: &str,
    to: &str,
    cwd: &str,
    now: bool,
    kind: Option<String>,
    model: Option<String>,
    volume_move: Option<crate::workspace::slates_move::VolumeMove>,
    isolation: Option<super::session::Isolation>,
    goes_on_in: &str,
) -> Result<(), String> {
    // A workspace volume goes by Slates' own move, and the runner it goes to places it under its own place for
    // workspaces: no repository of its folder is copied over.
    let (there, note) = match &volume_move {
        Some(_) => (cwd.to_owned(), Some("Its workspace volume moves with it, by Slates' own move.".to_owned())),
        None => folder(hub, id, from, to, cwd, false).await?,
    };
    if let Some(iso) = isolation.as_ref() {
        let mut target_iso = iso.clone();
        if kind.is_some() {
            // Switching harness drops the old harness's custom Agentfile (`session::hand_over`).
            target_iso.image = None;
        }
        let person = target_iso.person.clone().or(crate::mcp::whose(hub, id).await);
        // Validate the target Agentfile & secrets exist upfront, without ever routing `build_secrets`
        // or custom Agentfile text through the source runner `from` (P0-1): the server delivers them
        // directly to `to` when `to` opens the adopted session.
        let _ = super::lineage::kept_agentfile(hub, Some(&target_iso), person.as_deref()).await?;
        let place_spec = super::session::Spec { kind: goes_on_in.to_owned(), isolation: Some(target_iso.clone()), ..super::session::Spec::default() };
        let claims = super::lineage::place_on(hub, &format!("agent:{to}"), &place_spec, 1, None).await.map_err(|(_, why)| why)?;
        let claim = claims.into_iter().next();
        let egress_ceiling = hub.cfg.agents.egress_ceiling.clone();
        hub.harness
            .track_move_claim(hub, id, super::registry::PendingMove { to: to.to_owned(), claim: claim.clone(), target_iso, person, egress_ceiling: egress_ceiling.clone() })
            .await;
        if !matches!(hub.harness.send_move_isolation(hub, id, claim, None, Vec::new(), egress_ceiling).await, Sent::Ok | Sent::Taken) {
            hub.harness.release_move_claim(hub, id).await;
            return Err(format!("{} didn't take its isolation move preparation", hub.shown(from)));
        }
    }
    let sent = hub.harness.command(hub, id, Command::MoveTo { to: to.to_owned(), cwd: there, note, now, kind, model, local: false, native: false, slates: volume_move }).await;
    match sent {
        Sent::Ok | Sent::Taken => Ok(()),
        other => {
            hub.harness.release_move_claim(hub, id).await;
            match other {
                Sent::Unreachable => Err(format!("{} is not connected", hub.shown(from))),
                s => Err(s.failure().map_or_else(|| format!("{} didn't take it", hub.shown(from)), |(_, why)| why)),
            }
        }
    }
}

/// Where the session goes on on `to`, and what of its folder came along (in words). `away`: `from`
/// is away, so nothing is copied from it.
#[allow(clippy::disallowed_methods)] // (e) a picked settle before it looks again
async fn folder(hub: &Arc<Hub>, id: &str, from: &str, to: &str, cwd: &str, away: bool) -> Result<(String, Option<String>), String> {
    let view = crate::sync::places::now(hub).await.map_err(|e| format!("{e:#}"))?;
    // The machines as what's said of them names them.
    let (from_shown, to_shown) = (hub.shown(from), hub.shown(to));
    let home = hub.places.of(from).map(|h| h.home).filter(|h| !h.is_empty());
    // `~/…` for a path under `from`'s home: the same place under `to`'s.
    let mapped = |path: &str| homed(path, home.as_deref());
    let found: Option<(&Row, &Place)> = view.repos.iter().find_map(|r| r.places.iter().find(|p| p.machine == from && within(cwd, &p.path).is_some()).map(|p| (r, p)));
    let Some((row, place)) = found else {
        return Ok((mapped(cwd), Some(format!("Its folder isn't a git repository kiln knows, so its files stay on {from_shown}."))));
    };
    let rel = within(cwd, &place.path).unwrap_or_default();
    // A copy kept in step with this one already there: on in it.
    let group = place.copy.as_ref().map(|c| c.repo.clone());
    if let Some(there) = row.places.iter().find(|p| p.machine == to && p.copy.as_ref().map(|c| c.repo.clone()).is_some_and(|g| Some(g) == group)) {
        return Ok((join(&there.path, &rel), Some(format!("Its repository is kept in step between {from_shown} and {to_shown}."))));
    }
    // Else a copy is made there and kept in step from now on: beside a folder of it already
    // there (never over it). Not from a machine that's away: its files stay there.
    if away {
        return Ok((mapped(cwd), Some(format!("{from_shown} is away, so its repository's files stay there."))));
    }
    let mut target = mapped(&place.path);
    let taken = |t: &str| {
        let whole = hub.places.resolve(to, t);
        row.places.iter().any(|p| p.machine == to && Some(&p.path) == whole.as_ref())
    };
    if taken(&target) {
        target = format!("{target}-{from}");
    }
    say(hub, id, &format!("Moving to {to_shown}: copying {} there, kept in step with {from_shown}…", row.name)).await;
    let ask = Ask {
        kind: TaskKind::Sync,
        key: row.key.clone(),
        from: Some(Source::Machine { machine: from.to_owned(), path: place.path.clone() }),
        branch: None,
        to: vec![Target { machine: to.to_owned(), path: target.clone() }],
        delete: false,
        mode: crate::sync::Mode::Files,
    };
    let tasks = crate::sync::tasks::start(hub, ask).await?;
    let task = tasks.into_iter().next().ok_or_else(|| "the copy was not started".to_owned())?;
    let started = Instant::now();
    let mut said = String::new();
    loop {
        crate::rt::sleep(Duration::from_secs(2)).await;
        let Some(t) = hub.tasks.get(&task.id) else { return Err("the copy's task went away".into()) };
        match t.state.as_str() {
            "done" => break,
            "failed" => return Err(t.error.unwrap_or_else(|| "copying the repository failed".into())),
            _ => {
                let now = if t.detail.is_empty() { t.state.clone() } else { t.detail.clone() };
                if now != said {
                    say(hub, id, &format!("Moving to {to_shown}: copying {} there — {now}", row.name)).await;
                    said = now;
                }
            }
        }
        if started.elapsed() > COPY_FOR {
            return Err(format!("copying {} took more than {} minutes", row.name, COPY_FOR.as_secs() / 60));
        }
    }
    let there = hub.places.resolve(to, &target).unwrap_or(target);
    Ok((join(&there, &rel), Some(format!("Its repository came along, uncommitted work and all, and is kept in step between {from_shown} and {to_shown}."))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_inside_a_repository_maps_to_the_same_place_in_its_copy() {
        assert_eq!(within("/Users/ada/Projects/kiln/crates/kiln", "/Users/ada/Projects/kiln").as_deref(), Some("crates/kiln"));
        assert_eq!(within("/Users/ada/Projects/kiln", "/Users/ada/Projects/kiln/").as_deref(), Some(""));
        assert_eq!(within("/Users/ada/Projects/kiln-old", "/Users/ada/Projects/kiln"), None);
        assert_eq!(join("/home/ada/Projects/kiln", "crates/kiln"), "/home/ada/Projects/kiln/crates/kiln");
        assert_eq!(join("~/Projects/kiln", ""), "~/Projects/kiln");
        assert_eq!(homed("/home/kiln/work/app", Some("/home/kiln")), "~/work/app");
        assert_eq!(homed("/tmp", Some("/tmp")), "~");
        assert_eq!(homed("/srv/app", Some("/home/kiln")), "/srv/app");
        assert_eq!(homed("/srv/app", None), "/srv/app");
    }

    /// Ada, 2026-11-12: a crashed session of every harness kiln supports says how it's resumed in
    /// place: in its own conversation where its harness keeps one kiln continues (Claude Code), a
    /// thread of it (Codex), else plainly that it's given it in words, never pretending.
    #[test]
    fn resume_in_place_says_how_every_harness_goes_on() {
        use super::super::kinds::{Kind, Protocol};
        for k in Kind::all() {
            let said = resumed_how(k.id);
            assert!(said.contains(k.name), "{}: {said}", k.id);
            match k.protocol {
                Protocol::ClaudeStreamJson => assert!(said.contains("--resume"), "{said}"),
                Protocol::CodexAppServer => assert!(said.contains("thread/resume"), "{said}"),
                Protocol::PiRpc => assert!(said.contains("--session-id"), "{said}"),
                Protocol::Acp(_) => assert!(said.contains("session/load") && said.contains("in words"), "{said}"),
                Protocol::Terminal => assert!(said.contains("can't be resumed"), "{said}"),
            }
        }
        assert!(resumed_how("no-such-harness").contains("can't be resumed"));
    }

    /// Kiln goal 95101ef3, K4: an agent whose workspace is a Slates volume moves with it only inside kiln's Slates fleet:
    /// with no `[slates_fleet]` declared, its move is refused by kind (`not_in_fleet`, naming its machine) before anything
    /// of it stops. Before K4 any such move was refused whole, saying the workspace couldn't move yet.
    #[test]
    fn k4_a_volume_agent_moves_only_inside_kilns_slates_fleet() -> anyhow::Result<()> {
        use super::super::core::Update;
        use super::super::model::Status;
        use super::super::session::Info;
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            hub.put_agent(crate::hub::tests::live_runner("elsewhere", "linux", "x86_64"));
            let made = crate::workspace::slates::Made { volume: "00017f80ff10abcdef123456789abcde".into(), name: "kiln-ws".into(), mount: "/state/workspaces/kiln-ws".into(), ..Default::default() };
            let workspace = crate::workspace::Workspace { kind: "volume".into(), made: Some(made), ..crate::workspace::Workspace::default() };
            let held = Info { id: "ws".into(), kind: "codex".into(), status: Status::Idle, workspace: Some(workspace), ..Info::default() };
            hub.harness.ingest(&Location::Machine("box".into()), "ws", Update::Open { info: Box::new(held), since: None }).await;
            let moved = start(&hub, "ws", "elsewhere", false, None, None).await;
            anyhow::ensure!(moved.as_ref().is_err_and(|e| e.contains("[kind: not_in_fleet]") && e.contains("box")), "{moved:?}");
            Ok(())
        })
    }

    /// MicroVM parity: moving an isolated agent validates target runner microVM capability via
    /// `lineage::isolation_on` (rather than refusing unconditionally with `MoveRefused::Isolated` or
    /// requiring a host-installed CLI).
    #[test]
    fn s35_an_isolated_agent_validates_target_microvm_capability_on_move() -> anyhow::Result<()> {
        use super::super::core::Update;
        use super::super::model::Status;
        use super::super::session::{Info, Isolation};
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            hub.put_agent(crate::hub::tests::live_runner("elsewhere", "linux", "x86_64"));
            let held = Info { id: "vm".into(), kind: "codex".into(), status: Status::Idle, isolation: Some(Isolation::microvm()), ..Info::default() };
            hub.harness.ingest(&Location::Machine("box".into()), "vm", Update::Open { info: Box::new(held), since: None }).await;
            let moved = start(&hub, "vm", "elsewhere", false, None, None).await;
            anyhow::ensure!(moved.as_ref().is_err_and(|e| e.contains("can't run microVMs")), "{moved:?}");
            Ok(())
        })
    }
}
