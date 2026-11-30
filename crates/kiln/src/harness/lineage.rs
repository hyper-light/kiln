//! Agents that run agents (docs/agents.md, "Agents that run agents"): an agent an agent starts is
//! its child, and it gets no more than its parent has.
//!
//! - **Who the parent is** comes from how the caller reached kiln (its MCP token, its runner
//!   vouching for it, the machine's socket seeing its process: `Caller::agent`), never from what
//!   it asks. The child's spec carries it (`Spec::parent`), so it holds across restarts and moves.
//! - **No more than its parent.** Every harness's permission modes stand in one order: plan < ask
//!   < accept edits < auto < bypass ([`Level`]). A child's mode is at most its parent's (checked as
//!   it starts); bypass needs the parent's own `allow_bypass`; a parent whose commands run only on
//!   its own machine (`reach` off) has children that do too, on that machine.
//! - **Limits.** Chains go at most `[agents] max_depth` deep below the agent a person started, and
//!   one agent has at most as many subagents at work at once as its own Subagents setting says, one
//!   pool whatever each does ([`room`]); with no setting, no limit (unless kiln's config sets
//!   `[agents] max_children`).
//! - **Where.** `on` is what it needs (`linux/amd64`, `+gpu`, `cpus>=16`), or a machine's name:
//!   placed by the load balancer among the machines that suit and have the harness
//!   ([`place_agents`]); the directory's own pick ([`pick`]: the most room) only where no runner
//!   places sessions.

use http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::engine::Engine;
use super::kinds::{Kind, Protocol};
use super::model::Status;
use super::session::{Info, Isolation, Spec};
use crate::hub::Hub;

/// A refusal: an HTTP status and why, in words the caller can act on.
pub type Refused = (StatusCode, String);

fn refuse(msg: impl Into<String>) -> Refused {
    (StatusCode::FORBIDDEN, msg.into())
}

fn bad(msg: impl Into<String>) -> Refused {
    (StatusCode::BAD_REQUEST, msg.into())
}

/// How much a permission mode lets an agent do without asking a person, the same for every
/// harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    /// It reads and plans; it changes nothing.
    Plan,
    /// It asks before edits and commands.
    Ask,
    /// It edits files without asking; it asks before commands.
    AcceptEdits,
    /// It goes ahead with what's safe (a classifier, a sandbox) and asks about the rest.
    Auto,
    /// It skips every check.
    Bypass,
}

impl Level {
    pub fn words(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Ask => "ask",
            Self::AcceptEdits => "accept edits",
            Self::Auto => "auto",
            Self::Bypass => "bypass",
        }
    }
}

/// The mode a harness starts in when none is given.
pub(crate) fn default_mode(k: &Kind) -> &'static str {
    if k.id == "devin" {
        return "accept-edits";
    }
    if k.id == "cursor" {
        return super::kinds::CURSOR_DEFAULT_MODE;
    }
    // Antigravity's own default asks, as kiln's Ask would.
    if k.id == "antigravity" {
        return super::kinds::AGY_DEFAULT_MODE;
    }
    match k.protocol {
        Protocol::Acp(_) => super::acp::KILN_ASK,
        _ => k.modes().1,
    }
}

/// An ACP agent's own mode, placed by its words (each agent names its own: Gemini CLI's
/// `autoEdit` and `yolo`, opencode's `plan` and `build`, Goose's `approve` and `auto`).
pub(super) fn acp_level(mode: &str) -> Option<Level> {
    let m: String = mode.chars().filter(char::is_ascii_alphanumeric).collect::<String>().to_ascii_lowercase();
    let has = |w: &str| m.contains(w);
    Some(if has("yolo") || has("bypass") || has("danger") || has("fullaccess") || has("skip") {
        Level::Bypass
    } else if has("plan") || has("readonly") || has("read") || has("chat") {
        Level::Plan
    } else if has("edit") || has("accept") {
        Level::AcceptEdits
    } else if has("auto") || has("build") || has("smart") {
        Level::Auto
    } else if has("default") || has("ask") || has("approve") || has("manual") || has("normal") {
        Level::Ask
    } else {
        return None;
    })
}

/// Where mode `mode` of harness `kind` stands in [`Level`]'s order (an empty mode is the harness's
/// own default). `None`: a harness or mode kiln can't place.
pub fn level(kind: &str, mode: &str) -> Option<Level> {
    let k = Kind::get(kind)?;
    let mode = match mode.trim() {
        "" => default_mode(k),
        m => m,
    };
    match k.protocol {
        Protocol::ClaudeStreamJson => match mode {
            "plan" => Some(Level::Plan),
            // dontAsk never asks: it refuses whatever isn't already allowed.
            "default" | "dontAsk" => Some(Level::Ask),
            "acceptEdits" => Some(Level::AcceptEdits),
            "auto" => Some(Level::Auto),
            "bypassPermissions" => Some(Level::Bypass),
            _ => None,
        },
        Protocol::CodexAppServer => match mode {
            "read-only" => Some(Level::Plan),
            "untrusted" => Some(Level::Ask),
            // It edits and runs commands in its folder's sandbox without asking.
            "auto" => Some(Level::Auto),
            "full-access" => Some(Level::Bypass),
            _ => None,
        },
        // Its modes are the tools it starts with; it asks before none of them.
        Protocol::PiRpc => match mode {
            super::pi::READ_ONLY => Some(Level::Plan),
            super::pi::EDIT => Some(Level::AcceptEdits),
            super::pi::FULL => Some(Level::Bypass),
            _ => None,
        },
        // Cursor's Plan and Ask change nothing; its Agent has every tool and asks first for what its
        // own approval settings don't let go ahead, edits among them or not as those say: placed
        // with Accept edits, the most it may do unasked. kiln's Bypass answers every request yes.
        Protocol::Acp(_) if k.id == "cursor" => match mode {
            "plan" | "ask" => Some(Level::Plan),
            "agent" => Some(Level::AcceptEdits),
            super::acp::KILN_BYPASS => Some(Level::Bypass),
            _ => None,
        },
        Protocol::Acp(_) if k.id == "devin" => match mode {
            "plan" => Some(Level::Plan),
            "ask" => Some(Level::Ask),
            "accept-edits" => Some(Level::AcceptEdits),
            "smart" => Some(Level::Auto),
            "bypass" => Some(Level::Bypass),
            _ => None,
        },
        Protocol::Acp(_) => match mode {
            super::acp::KILN_ASK => Some(Level::Ask),
            super::acp::KILN_BYPASS => Some(Level::Bypass),
            other => acp_level(other),
        },
        Protocol::Terminal => None,
    }
}

/// Where an agent stands as a parent: the level it was granted ([`granted`]), so a child never starts above the mode
/// its parent's launcher gave it, whatever mode the parent works in now.
pub fn ceiling(parent: &Info) -> Level {
    granted(parent)
}

/// The level agent `info` was granted: the lower of the level its launcher started it at (`Info::launched`, kiln's own
/// record, never what its harness says; none recorded, as for a session an older kiln began, its harness's own
/// default's) and its mode now. Its harness reports its mode now, and it may move itself (an ACP agent switching its own
/// mode, a harness that says what it likes), so a mode higher than its launcher gave it grants nothing more: an agent
/// never raises its own permission (the person's rule, 2026-11-18; docs/agentic.md W6). A mode lowered since, by anyone,
/// holds. An unplaceable mode is taken as ask (it asks a person, as most modes do).
pub fn granted(info: &Info) -> Level {
    level(&info.kind, &info.mode).unwrap_or(Level::Ask).min(launched(info))
}

/// How much agent `info`'s launcher let it do unasked (`Info::launched`); none recorded (a session an older kiln began),
/// its harness's own default's, a mode kiln can't place asking.
pub fn launched(info: &Info) -> Level {
    info.launched.unwrap_or_else(|| level(&info.kind, "").unwrap_or(Level::Ask))
}

/// What a command asks of an agent's permissions, when it asks anything ([`may_command`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PermissionAsk<'a> {
    /// Its permission mode set (`set_mode`).
    Mode(&'a str),
    /// One of its harness's controls set, by id: a permission control or not, as its harness lists it.
    Control(&'a str),
}

/// What command `c` asks of an agent's permissions (a queue action's command too).
fn permission_ask(c: &super::model::Command) -> Option<PermissionAsk<'_>> {
    match c {
        super::model::Command::SetMode { mode } => Some(PermissionAsk::Mode(mode)),
        super::model::Command::Control { id, .. } => Some(PermissionAsk::Control(id)),
        super::model::Command::AtState { command, .. } => permission_ask(command),
        _ => None,
    }
}

/// Whether control `control` of an agent whose harness describes itself as `meta` sets its permissions: one its harness
/// lists under Permissions (Codex's approvals and sandbox, an ACP agent's mode options), or an ACP agent's option it
/// doesn't list as a control at all (its mode, model and thinking selectors, set by their own commands; a control kiln
/// can't see listed may be one of them).
pub fn permission_control(meta: Option<&Value>, control: &str) -> bool {
    let listed = meta.and_then(|m| m.get("controls")).and_then(Value::as_array).and_then(|cs| cs.iter().find(|c| c.get("id").and_then(Value::as_str) == Some(control)));
    match listed {
        Some(c) => c.get("group").and_then(Value::as_str) == Some("Permissions"),
        None => control.starts_with("acp:"),
    }
}

/// Whether `caller` may send agent `id` command `c`, as far as its permissions go (the person's rule, 2026-11-18: an
/// agent never raises its own permission; docs/agentic.md W6). A person sends any. An agent sets a mode, its own or that
/// of an agent it started, no higher than the level it was granted itself ([`granted`]), as a child starts no higher than
/// its parent ([`child_mode`]); and it sets no permission control ([`permission_control`]): a person does, and it lowers
/// its own mode with `set_mode`. Every way a command comes in from a caller asks this first (the REST command, the
/// console's socket, `agents.broadcast`, `agents.control`).
pub fn may_command(hub: &Hub, caller: &crate::authz::Caller, id: &str, c: &super::model::Command) -> Result<(), Refused> {
    let Some(ask) = permission_ask(c) else { return Ok(()) };
    if caller.agent.is_none() && caller.kind != crate::authz::gate::Kind::Agent {
        return Ok(());
    }
    let Some(asker) = caller.agent.as_deref().and_then(|me| hub.harness.info(me)) else {
        return Err(refuse("an agent kiln doesn't run has no mode kiln knows, so it changes no agent's permissions: a person does"));
    };
    // One kiln doesn't run: the send itself answers for it.
    let Some(target) = hub.harness.info(id) else { return Ok(()) };
    match ask {
        PermissionAsk::Mode(mode) => mode_within(&asker, &target, mode),
        PermissionAsk::Control(control) if permission_control(hub.harness.meta(id).as_ref(), control) => Err(refuse(format!(
            "{control} sets {}'s permissions, and an agent never raises its own or another's: a person sets it, and an agent lowers its own mode with set_mode",
            target.name
        ))),
        PermissionAsk::Control(_) => Ok(()),
    }
}

/// Whether agent `asker` may set agent `target`'s mode to `mode`: at most the level `asker` was granted ([`granted`]).
fn mode_within(asker: &Info, target: &Info, mode: &str) -> Result<(), Refused> {
    let most = granted(asker);
    match level(&target.kind, mode) {
        Some(wanted) if wanted <= most => Ok(()),
        Some(wanted) => Err(refuse(format!("an agent never raises a mode past its own: {mode} is {}, above the {} {} was given", wanted.words(), most.words(), asker.name))),
        None => Err(refuse(format!("kiln can't place the mode {mode:?}, so an agent can't set it: a person can"))),
    }
}

/// The modes of harness `k` kiln knows before it starts, with their levels, in its own order
/// (whether this machine could use bypass is its harness's to say as it starts).
fn modes_of(k: &Kind) -> Vec<(String, Level)> {
    let ids: Vec<String> = match k.protocol {
        Protocol::ClaudeStreamJson => super::claude::modes(true).into_iter().map(|m| m.id).collect(),
        Protocol::CodexAppServer => super::codex::modes(true).into_iter().map(|m| m.id).collect(),
        Protocol::PiRpc => super::pi::modes().into_iter().map(|m| m.id).collect(),
        Protocol::Acp(_) if k.id == "cursor" => super::kinds::cursor_modes().into_iter().map(|m| m.id).collect(),
        Protocol::Acp(_) if k.id == "antigravity" => super::kinds::agy_modes().into_iter().map(|m| m.id).collect(),
        Protocol::Acp(_) if k.id == "devin" => ["plan", "ask", "accept-edits", "smart", "bypass"].map(str::to_owned).to_vec(),
        Protocol::Acp(_) => vec![super::acp::KILN_ASK.to_owned(), super::acp::KILN_BYPASS.to_owned()],
        Protocol::Terminal => Vec::new(),
    };
    ids.into_iter().filter_map(|id| level(k.id, &id).map(|l| (id, l))).collect()
}

/// The mode a child in harness `kind` starts in under a parent at `ceiling`: the one `asked` for,
/// when it's within it; with none asked, its harness's default when that's within it, else the
/// most its harness offers that is. Always one, so the harness's own settings (Claude Code's
/// `defaultMode`) can't start it higher. `bypass_ok`: the parent may use bypass itself. ACP agents
/// other than Devin, Cursor and Antigravity (whose modes kiln knows before they run) asked for
/// nothing start in their own default mode (kiln learns their modes as they run).
pub fn child_mode(kind: &str, asked: Option<&str>, ceiling: Level, bypass_ok: bool) -> Result<Option<String>, String> {
    let k = Kind::get(kind).ok_or_else(|| format!("unknown harness {kind:?}"))?;
    let known = modes_of(k);
    let within: Vec<&(String, Level)> = known.iter().filter(|(_, l)| *l <= ceiling && (*l != Level::Bypass || bypass_ok)).collect();
    let list = |v: &[&(String, Level)]| v.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>().join(", ");
    match asked.map(str::trim).filter(|m| !m.is_empty()) {
        Some(mode) => {
            let Some(l) = level(kind, mode) else {
                return Err(format!("kiln can't tell where {}'s mode {mode:?} stands, so it can't hold it to its parent's (at most {}): pick one of {}", k.name, ceiling.words(), list(&within)));
            };
            let offered = matches!(k.protocol, Protocol::Acp(_)) || known.iter().any(|(id, _)| id == mode);
            if !offered {
                return Err(format!("{} has no mode {mode:?}: its modes are {}", k.name, known.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>().join(", ")));
            }
            if l > ceiling {
                return Err(format!(
                    "an agent can't start one with more than it has: {mode} is {}, above its own {}. Pick a mode at most {}{}",
                    l.words(),
                    ceiling.words(),
                    ceiling.words(),
                    if within.is_empty() { String::new() } else { format!(": {}", list(&within)) }
                ));
            }
            if l == Level::Bypass && !bypass_ok {
                return Err("bypass needs its parent's own permission to skip checks, and its parent was started without it".to_owned());
            }
            Ok(Some(mode.to_owned()))
        }
        None if matches!(k.protocol, Protocol::Acp(_)) && !matches!(k.id, "devin" | "cursor" | "antigravity") && ceiling >= Level::Ask => Ok(None),
        None => {
            let default = default_mode(k);
            if within.iter().any(|(id, _)| id == default) {
                return Ok(Some(default.to_owned()));
            }
            let top = within.iter().map(|(_, l)| *l).max().ok_or_else(|| format!("{} has no mode at most {}, its parent's: start a harness that has one (Claude Code and Codex can plan)", k.name, ceiling.words()))?;
            within.iter().find(|(_, l)| *l == top).map(|(id, _)| Some(id.clone())).ok_or_else(|| format!("{} has no mode at most {}", k.name, ceiling.words()))
        }
    }
}

/// Where kiln keeps which agent started agent `id` (beside its spec, for one whose machine forgot).
pub fn parent_key(id: &str) -> String {
    format!("agents/parent/{id}")
}

/// How deep agent `id` is: how many agents started it, one from the other (0: a person did).
pub async fn depth(hub: &Hub, id: &str) -> u32 {
    let mut n = 0u32;
    let mut at = id.to_owned();
    // A chain never loops (a parent exists before its child), but a bound costs nothing.
    for _ in 0..64 {
        let parent = match hub.harness.info(&at).and_then(|i| i.parent) {
            Some(p) => Some(p),
            None => hub.store.kv_get(parent_key(&at)).await.ok().flatten(),
        };
        match parent {
            Some(p) if !p.is_empty() => {
                n = n.saturating_add(1);
                at = p;
            }
            _ => break,
        }
    }
    n
}

/// How far a caller reaches one agent session (docs/agents.md, "Whose agents").
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Access {
    /// Not at all: kiln answers as if it ran no such agent.
    None,
    /// It may list it, read it and watch it (an agent that works for the same person).
    See,
    /// It may also send to it, steer it, change, interrupt or end it.
    Act,
}

/// Whom a person calling acts as, in the form a session's opener is kept in (`owner`,
/// `user:<id>`): the owner's tokens, narrowed or not, are the owner's. `None` for a job or a peer.
pub fn person_of(caller: &crate::authz::Caller) -> Option<String> {
    use crate::authz::gate::Kind;
    match caller.kind {
        Kind::Job | Kind::Peer => None,
        Kind::Owner => Some("owner".to_owned()),
        _ => Some(caller.user.as_deref().map_or_else(|| "owner".to_owned(), |u| format!("user:{u}"))),
    }
}

/// The rule, on what kiln knows of the caller and of session `id` (`all`, the sessions kiln runs;
/// `mine` and `theirs`, whom the calling agent and the session act for):
/// - an agent acts on itself and the agents it started (and theirs), and sees the other agents
///   that work for the same person;
/// - the owner, and a person with `agents.manage` (`manager`), act on every agent;
/// - any other person acts on the agents that act for them (their agents' children do too) and
///   reaches no other.
///
/// A session kiln can't say whom it acts for is reached only by the owner and managers (on a kiln
/// nobody else signs in to, every session acts for the owner: `crate::mcp::acts_for`).
pub fn access_of(caller: &crate::authz::Caller, manager: bool, all: &[Info], id: &str, mine: Option<&str>, theirs: Option<&str>) -> Access {
    if let Some(me) = caller.agent.as_deref() {
        if me == id || descends(all, id, me) {
            return Access::Act;
        }
        return match (mine, theirs) {
            (Some(m), Some(t)) if m == t => Access::See,
            _ => Access::None,
        };
    }
    if caller.is_owner() || manager {
        return Access::Act;
    }
    match (person_of(caller), theirs) {
        (Some(p), Some(t)) if p == t => Access::Act,
        _ => Access::None,
    }
}

fn manages(caller: &crate::authz::Caller) -> bool {
    caller.can("agents.manage", &crate::authz::Scope::Server)
}

/// How far `caller` reaches agent session `id`, as [`access_of`] has it.
pub async fn access(hub: &Hub, caller: &crate::authz::Caller, id: &str) -> Access {
    // Whoever sees every session acts on each, whoever's it is: the store isn't asked whose. Asked
    // before every read of an agent's page, its waits were those reads' tail (goal 10, plan
    // 01a1a87b2dae step 2: an agent's events, goals and info at p99 100 to 400 ms, its list 1 ms).
    if sees_all(caller) {
        return Access::Act;
    }
    let mine = match caller.agent.as_deref() {
        Some(me) => crate::mcp::acts_for(hub, me).await,
        None => None,
    };
    let theirs = crate::mcp::whose(hub, id).await;
    // Only an agent's reach reads the lineage (whether `id` descends from it), and only `id`'s
    // line of it: not a copy of every session, sorted, on every request.
    let line = if caller.agent.as_deref().is_some_and(|me| me != id) { hub.harness.lineage_of(id) } else { Vec::new() };
    access_of(caller, manages(caller), &line, id, mine.as_deref(), theirs.as_deref())
}

/// What a caller is told of an agent it doesn't reach: the same as of one kiln doesn't run.
pub fn unseen() -> Refused {
    (StatusCode::NOT_FOUND, "no such agent session".to_owned())
}

/// Whether `caller` sees agent `id`: lists it, reads it, watches it.
pub async fn may_see(hub: &Hub, caller: &crate::authz::Caller, id: &str) -> Result<(), Refused> {
    if access(hub, caller, id).await >= Access::See { Ok(()) } else { Err(unseen()) }
}

/// The sessions of `all` that `caller` sees, in their order.
pub async fn seen(hub: &Hub, caller: &crate::authz::Caller, all: Vec<Info>) -> Vec<Info> {
    reached(hub, caller, all, Access::See).await
}

/// Whether `caller` sees every session, whatever it is: a person who owns the server or manages its
/// agents (an agent sees by lineage).
pub fn sees_all(caller: &crate::authz::Caller) -> bool {
    caller.agent.is_none() && (caller.is_owner() || manages(caller))
}

/// The sessions of `all` that `caller` reaches at least as far as `least`, in their order.
pub async fn reached(hub: &Hub, caller: &crate::authz::Caller, all: Vec<Info>, least: Access) -> Vec<Info> {
    if sees_all(caller) {
        return all;
    }
    let manager = manages(caller);
    let mine = match caller.agent.as_deref() {
        Some(me) => crate::mcp::acts_for(hub, me).await,
        None => None,
    };
    let ids: Vec<&str> = all.iter().map(|i| i.id.as_str()).collect();
    let owners = crate::mcp::whose_many(hub, &ids).await;
    let parents: std::collections::HashMap<&str, Option<&str>> = all.iter().map(|i| (i.id.as_str(), i.parent.as_deref())).collect();
    let descends_fast = |id: &str, ancestor: &str| -> bool {
        let mut at = id;
        for _ in 0..LINE_MAX {
            let Some(Some(p)) = parents.get(at).copied() else { return false };
            if p == ancestor {
                return true;
            }
            at = p;
        }
        false
    };
    let mut out = Vec::with_capacity(all.len());
    for i in &all {
        let theirs = owners.get(&i.id).map(String::as_str);
        let acc = match caller.agent.as_deref() {
            Some(me) => {
                if me == i.id || descends_fast(&i.id, me) {
                    Access::Act
                } else if mine.is_some() && mine.as_deref() == theirs {
                    Access::See
                } else {
                    Access::None
                }
            }
            None => access_of(caller, manager, &[], &i.id, mine.as_deref(), theirs),
        };
        if acc >= least {
            out.push(i.clone());
        }
    }
    out
}

/// The scope machine `target` is in: `local`, the server's own; `agent:<name>`, that runner's.
pub fn machine_scope(target: &str) -> crate::authz::Scope {
    match target.strip_prefix("agent:") {
        Some(runner) => crate::authz::Scope::Runner { runner: runner.to_owned() },
        None => crate::authz::Scope::Server,
    }
}

/// Whether `caller` may run programs on machine `target` as its terminal does (`runners.terminal`
/// there; the server's own scope for `local`): open an agent there, see and take over the sessions
/// found running there, read its history (docs/agents.md, "Whose agents"). `what` says what the
/// caller was doing, for the refusal.
pub fn may_run_on(caller: &crate::authz::Caller, target: &str, what: &str) -> Result<(), Refused> {
    let scope = machine_scope(target);
    if caller.can("runners.terminal", &scope) {
        return Ok(());
    }
    Err((StatusCode::FORBIDDEN, format!("{} may not {what}: that needs runners.terminal on {}", caller.name, scope.text())))
}

/// Whether `caller` may steer agent `id`: send it messages, plans or goals, change or clear its
/// goals, interrupt or end it. An agent steers only itself and the agents it started (and theirs);
/// a person the agents that act for them, or every agent as the owner or with `agents.manage`.
pub async fn may_steer(hub: &Hub, caller: &crate::authz::Caller, id: &str) -> Result<(), Refused> {
    match (access(hub, caller, id).await, caller.agent.as_deref()) {
        (Access::Act, _) => Ok(()),
        (_, Some(me)) => Err((StatusCode::FORBIDDEN, format!("an agent steers and ends only the agents it started (and theirs): {} isn't one of {}'s", short(id), short(me)))),
        (_, None) => Err(unseen()),
    }
}

/// Whether `caller` may reset agent `id` (`agents.reset`; docs/agents.md, "Reset"): whoever may steer it, and an agent any
/// other agent that works for the same person (Ada, 2026-11-21: "agents can reset stuck agents", any of hers, no click).
pub async fn may_reset(hub: &Hub, caller: &crate::authz::Caller, id: &str) -> Result<(), Refused> {
    match (access(hub, caller, id).await, caller.agent.as_deref()) {
        (Access::Act, _) | (Access::See, Some(_)) => Ok(()),
        (_, Some(me)) => Err((StatusCode::FORBIDDEN, format!("an agent resets only agents that work for the same person it does: {} isn't one of {}'s person's", short(id), short(me)))),
        (_, None) => Err(unseen()),
    }
}

/// How an agent may send agent `id` a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    /// A person, the agent itself, or an agent it started (and theirs): in any mode, as its own.
    Own,
    /// Another agent that works for the same person: steered or queued, its receiver told who sent it.
    Peer,
}

/// Whether `caller` may send agent `id` a message (docs/agents.md, "Messages between agents"): a
/// person the agents they act on ([`access`]); an agent itself and the agents it started in any
/// mode, as [`may_steer`] has it, and any other agent that works for the same person, as a steered
/// or queued message from it. Agents that work for someone else, or for someone kiln can't name,
/// aren't sent to.
pub async fn may_message(hub: &Hub, caller: &crate::authz::Caller, id: &str) -> Result<Reach, Refused> {
    let Some(me) = caller.agent.as_deref() else {
        return if access(hub, caller, id).await == Access::Act { Ok(Reach::Own) } else { Err(unseen()) };
    };
    if me == id || descends(&hub.harness.lineage_of(id), id, me) {
        return Ok(Reach::Own);
    }
    match (crate::mcp::acts_for(hub, me).await, crate::mcp::acts_for(hub, id).await) {
        (Some(mine), Some(theirs)) if mine == theirs => Ok(Reach::Peer),
        _ => Err(refuse(format!("an agent messages the agents it started and those that work for the same person: {} works for someone else", short(id)))),
    }
}

/// How far up an agent's line [`descends`] looks: the sessions it reads, `id` and its ancestors,
/// at most (a line that loops ends there).
pub const LINE_MAX: usize = 64;

/// Whether agent `id` descends from agent `ancestor` (a child of it, or of one of its children…).
pub fn descends(all: &[Info], id: &str, ancestor: &str) -> bool {
    let mut at = id;
    for _ in 0..LINE_MAX {
        let Some(p) = all.iter().find(|i| i.id == at).and_then(|i| i.parent.as_deref()) else { return false };
        if p == ancestor {
            return true;
        }
        at = p;
    }
    false
}

/// Every agent kiln still lists that agent `id` started, and theirs, nearest first.
pub fn descendants(all: &[Info], id: &str) -> Vec<Info> {
    let mut out: Vec<Info> = Vec::new();
    let mut frontier = vec![id.to_owned()];
    while let Some(p) = frontier.pop() {
        for c in all.iter().filter(|i| i.parent.as_deref() == Some(p.as_str())) {
            if out.iter().any(|o| o.id == c.id) || c.id == id {
                continue;
            }
            frontier.push(c.id.clone());
            out.push(c.clone());
        }
    }
    out
}

/// The subagents kiln started under agent `id` (`Info::subagent`, each in its parent's chat), and
/// theirs, nearest first, ended or not: what a person's pause of it holds too (`Command::Pause`).
pub fn subagents_under(all: &[Info], id: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut frontier = vec![id.to_owned()];
    while let Some(p) = frontier.pop() {
        for c in all.iter().filter(|i| i.subagent && i.parent.as_deref() == Some(p.as_str())) {
            if c.id == id || out.contains(&c.id) {
                continue;
            }
            frontier.push(c.id.clone());
            out.push(c.id.clone());
        }
    }
    out
}

/// What each session is sent when a person sets session `id`'s perms (`Command::Perms`): its own,
/// never more than its parent's; then each subagent kiln started under it, nearest first, its own
/// never more than its parent's new ones. Narrowing one narrows those under it; widening one
/// widens none (each was narrowed when it was set).
pub fn perms_down(all: &[Info], id: &str, perms: Option<&super::model::Perms>) -> Vec<(String, Option<super::model::Perms>)> {
    use super::model::Perms;
    let of = |x: &str| all.iter().find(|i| i.id == x);
    let parent = of(id).and_then(|i| i.parent.as_deref()).and_then(of).and_then(|p| p.perms.as_ref());
    let mut now: Vec<(String, Option<Perms>)> = vec![(id.to_owned(), Perms::within(perms, parent))];
    for sub in subagents_under(all, id) {
        let Some(info) = of(&sub) else { continue };
        let up = info.parent.as_deref().and_then(|p| now.iter().find(|(x, _)| x == p)).and_then(|(_, p)| p.as_ref());
        now.push((sub, Perms::within(info.perms.as_ref(), up)));
    }
    now
}

/// The agents still running that agent `id` started, and theirs, nearest first.
pub fn live_descendants(all: &[Info], id: &str) -> Vec<Info> {
    descendants(all, id).into_iter().filter(|c| c.status != Status::Exited).collect()
}

/// What an agent asks to start (`agents.start`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Ask {
    #[serde(skip)]
    pub start_request: Option<String>,
    #[serde(skip)]
    pub start_key: Option<String>,
    /// The harness (`claude`, `codex`, …).
    pub kind: String,
    /// Where: what it needs (`linux/amd64`, `+gpu`), placed by the load balancer, or a machine's
    /// name (`local` for the server). The caller's own machine when it's an agent, else the server
    /// or where the balancer places it.
    pub on: Option<String>,
    pub cwd: Option<String>,
    pub prompt: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub mode: Option<String>,
    pub name: Option<String>,
    pub count: Option<usize>,
    /// `folder` (the folder itself, what it works in when it names none) or `volume` (a Slates volume of its own over the
    /// folder, where `[workspaces]` is on: [`crate::config::Workspaces`]).
    pub workspace: Option<String>,
    /// `none`, a process on its machine (the default), or `microvm`, a microVM of its own (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d
    /// steps 17 and 32). An isolated agent's agents are isolated whatever it asks ([`isolation_for`]).
    pub isolation: Option<String>,
    /// The Agentfile its microVM is made from ([`image_for`]): kiln's for its harness
    /// (`harness-<harness>`), or one of its person's own (`agentfile:<id>`). Naming one isolates it
    /// (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 35).
    pub image: Option<String>,
    /// Its harness's own session to take up again, as `Spec::resume` (step 35).
    pub resume: Option<String>,
    /// The ids to start them under, one each, made by the caller (`crate::util::is_id`), so that
    /// its page can open an agent's own page before it has started (W21-R15): asked again under
    /// the same ids, a start is refused (409, `IdTaken`) rather than started twice. A start with
    /// ids of its own opens as asked, no experiment's variant drawn for it (P7.1).
    pub ids: Option<Vec<String>>,
    /// The speed to start at (`Spec::speed`: "" standard); none, its harness's own.
    pub speed: Option<String>,
    /// Its reach (`Spec::reach`): none, its tools for other runners; `off`, none; else where its
    /// commands go. A subagent's is its parent's ([`hold`]).
    pub reach: Option<String>,
    /// The terminal session it belongs to (`Spec::shell`): a person's start from a terminal.
    pub shell: Option<String>,
    /// The stack it starts with, top first (docs/agents.md, "Environments"): its person's own, by id
    /// ([`chosen_env`]); none, its parent's stack where an agent starts it, else none; `[]`, none. Its person's
    /// applied on their own whose scope matches it join under them (`agentenvs::autos`). kiln opens it into
    /// `Spec::agentenv`.
    pub agentenvs: Option<Vec<String>>,
    /// Its microVM's vCPUs and MiB, as a definition's experiment's variant sizes it (P7.1): never from what's
    /// asked.
    #[serde(skip)]
    pub size: Option<(u32, u64)>,
    /// A card's helper (`super::about`), when kiln starts one for a person (`agents.about`): never
    /// from what an agent asks (`agents.start` can't hide the agents it starts).
    #[serde(skip)]
    pub helper: Option<String>,
    /// Told the placer's words once a start waits in its queue for room ([`place_agents`]), so
    /// the caller answers then rather than past its own wait: never from what's asked.
    #[serde(skip)]
    pub queued: Queued,
    /// The agent definition it's started from, and its version (an `agentdefs.run`, a UI agent kiln
    /// starts from its person's own definition or its own: `crate::agentdefs::uses`), kept for each
    /// session it opens (`crate::agentdefs::sessions`): kiln's to say, never from what's asked.
    #[serde(skip)]
    pub definition: Option<crate::agentdefs::sessions::Definition>,
}

impl Ask {
    /// The ids it was asked to start under ([`Ask::ids`]): none where it named none.
    pub fn ids(&self) -> &[String] {
        self.ids.as_deref().unwrap_or_default()
    }
}

/// Where a start waiting for room says so, once ([`Ask::queued`]).
#[derive(Debug, Clone, Default)]
pub struct Queued(Option<std::sync::Arc<parking_lot::Mutex<Option<futures::channel::oneshot::Sender<String>>>>>);

impl Queued {
    /// A notice, and what hears it.
    pub fn new() -> (Self, futures::channel::oneshot::Receiver<String>) {
        let (tx, rx) = futures::channel::oneshot::channel();
        (Self(Some(std::sync::Arc::new(parking_lot::Mutex::new(Some(tx))))), rx)
    }

    fn say(&self, words: String) {
        if let Some(tx) = self.0.as_ref().and_then(|t| t.lock().take()) {
            let _ = tx.send(words);
        }
    }
}

/// Who starts agents: the agent that asks (none: a person), whom they act for, how the audit
/// trail names them, and the plan run they're for.
#[derive(Debug, Clone, Default)]
pub struct Starter {
    pub parent: Option<Info>,
    pub opener: Option<String>,
    pub actor: String,
    pub plan_run: Option<String>,
    /// Who asked, when a person or an agent did: it needs `runners.terminal` on the machine the
    /// agent is started on ([`may_run_on`]). None when kiln starts it (a plan's step, a goal's
    /// planner, an attachment).
    pub asker: Option<crate::authz::Caller>,
}

/// The server itself as a machine to pick (`local`), when it runs agents.
fn server_as_runner(hub: &Hub) -> Option<crate::reach::directory::RunnerInfo> {
    if !hub.cfg.terminal.enabled {
        return None;
    }
    let harnesses = hub.harness.kinds().get("local").map(|ks| ks.iter().filter(|k| k.available).map(|k| k.id.clone()).collect()).unwrap_or_default();
    Some(crate::reach::directory::RunnerInfo {
        name: "local".to_owned(),
        hostname: crate::os::hostname(),
        label: None,
        os: std::env::consts::OS.to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
        connected: true,
        reach: true,
        harnesses,
        ..crate::reach::directory::RunnerInfo::default()
    })
}

/// The machines that could run harness `kind` for `want`, the one with the most room first as the
/// directory measures it (for [`pick`], the fallback where no runner places sessions; [`may_start_on`]
/// takes them as a filter, in no order), and why each other one was passed over. The server counts
/// as `local`.
fn candidates(hub: &Hub, want: &crate::reach::directory::Want) -> (Vec<String>, Vec<String>) {
    let outposts: Vec<String> = hub.agents.load().values().filter(|a| a.outpost).map(|a| a.name.clone()).collect();
    let mut machines = hub.reach_directory();
    machines.retain(|r| !outposts.contains(&r.name));
    machines.extend(server_as_runner(hub));
    let mut ok: Vec<(f32, String)> = Vec::new();
    let mut passed: Vec<String> = Vec::new();
    for r in &machines {
        let local = r.name == "local";
        // The server is named `local` (or `server`) when asked for by name.
        let named = want.name.as_deref().is_some_and(|n| local && (n == "local" || n == "server" || n == r.hostname));
        let mut w = want.clone();
        if named {
            w.name = None;
        }
        let why_not = w.mismatch(r).or_else(|| (!r.connected).then(|| "offline".to_owned()));
        if let Some(why) = why_not {
            passed.push(format!("{}: {why}", r.shown()));
            continue;
        }
        // Its room as reach measures it (an overloaded machine only when none other suits); CI
        // slots aside, which agents don't take.
        let score = crate::reach::directory::room(r.strain(), 0, 0);
        ok.push((score, r.name.clone()));
    }
    ok.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    (ok.into_iter().map(|(_, n)| n).collect(), passed)
}

/// The target (`local`, `agent:<machine>`) agents of harness `kind` start on for `on`; none given,
/// `default` (the parent's machine), else the server, else the best runner that has the harness.
pub fn pick(hub: &Hub, on: Option<&str>, kind: &str, default: Option<&str>) -> Result<String, Refused> {
    let on = on.map(str::trim).filter(|o| !o.is_empty());
    let on = match (on, default) {
        (Some(o), _) => o.to_owned(),
        (None, Some(d)) => return Ok(d.to_owned()),
        (None, None) => String::new(),
    };
    // A runner kiln knows by its machine id is named by its label too (docs/machines.md).
    if let Some(m) = on.strip_prefix("agent:") {
        return Ok(format!("agent:{}", hub.machine_named(m).unwrap_or_else(|| m.to_owned())));
    }
    let mut want = crate::reach::directory::Want::parse(&on).map_err(|e| bad(format!("`on`: {e:#}")))?;
    // A machine named, and nothing else asked of it: that one (it says itself if it can't start
    // the harness), whatever its list of harnesses says yet.
    if let Some(name) = want.name.clone().filter(|_| want == crate::reach::directory::Want { name: want.name.clone(), ..Default::default() }) {
        if matches!(name.as_str(), "local" | "server") || (name == crate::os::hostname() && hub.machine_named(&name).is_none()) {
            return Ok("local".to_owned());
        }
        // A runner kiln knows by its machine id is named by its label too (docs/machines.md).
        let name = hub.machine_named(&name).unwrap_or(name);
        return match hub.agents.load().get(&name) {
            Some(a) if a.connected && !a.outpost && !a.ephemeral => Ok(format!("agent:{name}")),
            Some(a) => Err((StatusCode::CONFLICT, format!("{} isn't connected (or doesn't run agents): pick another machine", a.shown()))),
            None => Err((StatusCode::CONFLICT, format!("kiln has no machine named {name}"))),
        };
    }
    want.harness = Some(kind.to_owned());
    let (best, passed) = candidates(hub, &want);
    match best.into_iter().next() {
        Some(m) if m == "local" => Ok("local".to_owned()),
        Some(m) => Ok(format!("agent:{m}")),
        None => {
            let what = if on.is_empty() { format!("a machine with {kind}") } else { want.describe() };
            Err((StatusCode::CONFLICT, if passed.is_empty() { format!("no machine suits {what}: none is connected") } else { format!("no machine suits {what}: {}", passed.join("; ")) }))
        }
    }
}

/// The machine `on` names, as a target (`local`, `agent:<machine>`), when it names one and asks
/// nothing else of it; `None` when it asks for what a machine must be.
pub(crate) fn named(hub: &Hub, on: &str) -> Option<Result<String, Refused>> {
    let on = on.trim();
    if matches!(on, "local" | "server") {
        return Some(Ok("local".into()));
    }
    let selected = on
        .strip_prefix("agent:")
        .or_else(|| (!crate::frontdoor::replica::needs_placement(Some(on))).then_some(on))?;
    if let Ok(Some(manager)) = hub.harness.session_consensus()
        && let Some(node) = crate::frontdoor::replica::local_node().filter(|n| n.machine == manager.node_name())
    {
        if let Err(e) = node.selected_peer(selected) {
            return Some(Err((StatusCode::CONFLICT, e.to_string())));
        }
        if node.matches_target(selected) {
            return Some(Ok("local".into()));
        }
        if let Some(reach) = &node.reach {
            match reach.resolve_session_target(selected) {
                Ok(Some(id)) => return Some(Ok(format!("agent:{id}"))),
                Err(e) => return Some(Err((StatusCode::CONFLICT, e.to_string()))),
                Ok(None) => {}
            }
        }
    }
    if selected == crate::os::hostname() && hub.machine_named(selected).is_none() {
        return Some(Ok("local".into()));
    }
    let name = hub.machine_named(selected).unwrap_or_else(|| selected.into());
    Some(match hub.agents.load().get(&name) {
        Some(a) if !a.outpost && !a.ephemeral => Ok(format!("agent:{name}")),
        Some(a) => Err((StatusCode::CONFLICT, format!("{} does not run agents", a.shown()))),
        None => Err((StatusCode::NOT_FOUND, format!("unknown runner {selected}"))),
    })
}

/// The machines agents of harness `kind` may start on for `on` (`default`: its parent's machine,
/// when `on` says nothing), as targets: the one named or the parent's, else every connected one
/// that suits `on` and has the harness, in no order. An isolated agent's harness is its image's, in
/// its microVM, so the machine's own installs don't count for it: placement's `microvm` picks among
/// them (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 32). A filter, never a ranking (AUDIT M4):
/// where among them is placement's to choose.
fn may_start_on(hub: &Hub, on: Option<&str>, kind: &str, default: Option<&str>, isolated: bool) -> Result<Vec<String>, Refused> {
    let on = on.map(str::trim).filter(|o| !o.is_empty());
    match (on, default) {
        (None, Some(d)) => return Ok(vec![d.to_owned()]),
        (Some(o), _) => {
            if let Some(t) = named(hub, o) {
                return t.map(|t| vec![t]);
            }
        }
        (None, None) => {}
    }
    let mut want = match on {
        Some(o) => crate::reach::directory::Want::parse(o).map_err(|e| bad(format!("`on`: {e:#}")))?,
        None => crate::reach::directory::Want::default(),
    };
    want.harness = (!isolated).then(|| kind.to_owned());
    let (mut ok, passed) = candidates(hub, &want);
    if ok.is_empty() {
        let what = on.map_or_else(|| format!("a machine with {kind}"), |_| want.describe());
        return Err((StatusCode::CONFLICT, if passed.is_empty() { format!("no machine suits {what}: none is connected") } else { format!("no machine suits {what}: {}", passed.join("; ")) }));
    }
    ok.sort();
    Ok(ok.into_iter().map(|m| if m == "local" { m } else { format!("agent:{m}") }).collect())
}

/// Whether placement chooses an agent's machine by what it needs (`on` a need, or nothing said and
/// no parent's machine to take), rather than taking the machine named or its parent's.
fn by_needs(hub: &Hub, on: Option<&str>, default: Option<&str>) -> bool {
    match on.map(str::trim).filter(|o| !o.is_empty()) {
        Some(o) => named(hub, o).is_none(),
        None => default.is_none(),
    }
}

/// Of `targets`, those where harness `kind` can take a new agent as far as kiln knows
/// ([`not_ready`]); refused, saying why for each, when none can.
fn ready(hub: &Hub, targets: Vec<String>, kind: &str) -> Result<Vec<String>, Refused> {
    let sessions = hub.harness.list();
    let now = crate::util::now_ms();
    let (mut kept, mut why) = (Vec::new(), Vec::new());
    for t in targets {
        match not_ready(kind, &t, crate::accounts::known(&t, kind).as_ref(), &sessions, now) {
            Some(w) => why.push(format!("{}: {w}", hub.shown(t.strip_prefix("agent:").unwrap_or(&t)))),
            None => kept.push(t),
        }
    }
    if kept.is_empty() && !why.is_empty() {
        return Err((StatusCode::CONFLICT, format!("no machine that suits it can take {kind} now ({}): name one with `on` to start it there anyway", why.join("; "))));
    }
    Ok(kept)
}

/// Why harness `kind` on `target` can't take a new agent now, when kiln knows it can't: the last
/// check of its accounts there found it signed out, or the account it uses there is at its limit
/// by the usage its sessions report (the account that check named, else the one its newest session
/// there used). What isn't known is no reason.
fn not_ready(kind: &str, target: &str, known: Option<&crate::accounts::Account>, sessions: &[Info], now: i64) -> Option<String> {
    if known.is_some_and(|a| a.signed_in == Some(false)) {
        return Some(format!("{kind} isn't signed in there"));
    }
    let limits: Vec<&super::model::Limit> = match known.and_then(|a| a.email.as_deref()) {
        Some(who) => sessions.iter().filter(|o| o.account.as_deref().and_then(|a| super::model::account_is(a, kind, who)) == Some(true)).flat_map(|o| o.limits.iter()).collect(),
        None => {
            let account = sessions.iter().filter(|o| o.target == target && o.kind == kind).filter_map(|o| Some((o.created_at, o.account.as_deref()?))).max()?.1;
            sessions.iter().filter(|o| o.account.as_deref() == Some(account)).flat_map(|o| o.limits.iter()).collect()
        }
    };
    (super::elsewhere::fullest(&limits, now) >= 100.0).then(|| format!("the account {kind} uses there is at its limit"))
}

/// Whether one of `runners` is connected, its newest process having said it speaks named features
/// ([`crate::proto::CAP_FEATURES`]) and not yet which ([`crate::proto::AgentMsg::Features`], which follows its
/// connection: hub.rs): its word on whether it places agents is on its way. A runner from before named features is
/// never waited for.
fn features_coming(hub: &Hub, runners: &[String]) -> bool {
    let (agents, instances) = (hub.agents.load(), hub.instances.load());
    runners.iter().any(|n| {
        agents.get(n).is_some_and(|a| a.connected)
            && instances.newest(n).and_then(|p| instances.get(p)).is_some_and(|i| i.wide & crate::proto::CAP_FEATURES != 0 && i.features.is_empty())
    })
}

/// Where each of `count` agents of harness `kind` starts for `on`, with its claim there (AUDIT M4,
/// docs/needs.md E5): placed as a runner's owner places its runs, by the runners' own admission,
/// in the same ledger as CI legs and commands (G1). Among the machines that can run it
/// ([`may_start_on`]); its owner the parent's runner, else one of those machines, else any runner
/// that places sessions (no central choice: the owner probes, the runners admit). It waits for
/// the owner's word with no deadline, nothing polling: queued, it starts when there's room; a
/// lost owner ends the wait at once. The server itself (`local`) isn't a runner and holds no
/// claim: it's taken when it alone can run it. A fleet with no runner that places sessions yet is
/// picked from as before ([`pick`]).
///
/// An isolated agent (`isolation`, kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 32) asks its
/// microVM's own vCPUs and memory of runners that start microVMs ([`session_needs`]), and is placed
/// by the balancer or not at all: where none of the runners that place agents could place it, it's
/// refused, never picked as before, so every one holds a claim for its microVM's life. Its agent's
/// `volumes` (P6.2) are asked of a machine's disk for what they may still grow by there
/// ([`session_needs`], `agentdefs::volumes::held_on`). An agent on its machine's host goes to any of
/// them, whatever each can do (the person's decision of 2026-11-23: the engine is its session's).
/// Derives a non-zero CPU baseline for an un-sized host agent session from the candidate runners'
/// advertised cores and slots so concurrent starts deduct room in `lb::Owner` instead of herding
/// with `[0, 0, 0, 0]`: 1 core (`Cpus::whole(1)`), bounded above by the smallest candidate's
/// per-slot core share when reported.
fn host_session_baseline(hub: &Hub, runners: &[String]) -> kiln_ci::sched::state::Resources {
    let g = hub.agents.load();
    let per_slot_milli = runners
        .iter()
        .filter_map(|name| g.get(name))
        .filter_map(|a| {
            let cpus = a.facts.as_ref().map_or(0, |f| if f.cpu.threads > 0 { f.cpu.threads } else { f.cpu.cores });
            let slots = a.slots.max(1);
            (cpus > 0).then(|| (u64::from(cpus).saturating_mul(1_000) / u64::from(slots)).max(1))
        })
        .min();
    let cpu = match per_slot_milli {
        Some(m) if m < 1_000 => kiln_ci::sched::state::Cpus::of_f64(m as f64 / 1_000.0).unwrap_or_else(|| kiln_ci::sched::state::Cpus::whole(1)),
        _ => kiln_ci::sched::state::Cpus::whole(1),
    };
    kiln_ci::sched::state::Resources { cpu, ..kiln_ci::sched::state::Resources::default() }
}

/// If `target` (`agent:<runner>`) is under headroom pressure, selects a calmer same-OS + same-arch
/// peer strictly within the already-validated `among` candidate slice (preserving all caller `on`
/// constraints such as `+gpu`, `cpus`, `mem`, labels, tools, directories, `kind`, and `ready`) and
/// authorized for `asker` (`may_run_on`).
fn redirect_host_target(
    hub: &Hub,
    target: &str,
    among: &[String],
    needs: &kiln_ci::sched::state::Resources,
    asker: Option<&crate::authz::Caller>,
) -> Option<String> {
    if among.len() <= 1 {
        return None;
    }
    let runner = target.strip_prefix("agent:")?;
    let redirect = hub.redirect_same_platform_peer_among(runner, among, needs.cpu.get(), needs.mem)?;
    let peer_target = format!("agent:{}", redirect.peer);
    if let Some(caller) = asker
        && may_run_on(caller, &peer_target, "start an agent there").is_err()
    {
        return None;
    }
    tracing::info!(from = runner, to = %redirect.peer, why = %redirect.why, "redirecting pressured auto-placed host agent start to calmer same-platform eligible peer");
    Some(peer_target)
}

#[derive(Clone, Copy, Default)]
struct RedirectPolicy<'a> {
    allowed: bool,
    asker: Option<&'a crate::authz::Caller>,
}

async fn place_agents(
    hub: &Hub,
    parent: Option<&Info>,
    on: Option<&str>,
    kind: &str,
    count: usize,
    (isolation, volumes): (Option<&Isolation>, &[crate::agentdefs::volumes::Given]),
    (queued, redirect): (&Queued, RedirectPolicy<'_>),
) -> Result<Vec<(String, Option<crate::reach::place::Claim>)>, Refused> {
    use crate::reach::place::{SessionAsk, SessionWord};
    let default = parent.map(target_of);
    let targets = may_start_on(hub, on, kind, default.as_deref(), isolation.is_some())?;
    // One that asks for a microVM only where its runner can run microVMs now; refused, each runner's why said.
    let targets = able(hub, targets, isolation.is_some())?;
    // Explicitly pinned runner names (`on` naming a machine, including `reach = "off"` subagents)
    // NEVER get redirected away from their pinned machine.
    if isolation.is_none() && volumes.is_empty()
        && let [target] = targets.as_slice()
        && on.is_some_and(|s| named(hub, s).is_some())
    {
        return Ok(vec![(target.clone(), None); count]);
    }

    // Chosen by what it needs, not a machine named nor its parent's: only where its harness is signed
    // in and its account has room, as far as kiln knows (2026-11-13). An isolated agent's harness
    // and sign-in are its image's.
    let auto_placed = by_needs(hub, on, default.as_deref());
    let targets = if isolation.is_none() && auto_placed { ready(hub, targets, kind)? } else { targets };
    let unplaced = |why: &str| -> Refused { (StatusCode::CONFLICT, format!("an isolated agent is placed only by kiln's balancer, and {why} (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 32)")) };
    let runners: Vec<String> = targets.iter().filter_map(|t| t.strip_prefix("agent:")).map(str::to_owned).collect();
    if runners.is_empty() {
        if isolation.is_some() {
            return Err(unplaced("the server's kiln is no runner it places agents on: pick a runner that starts microVMs with `on` (`microvm`)"));
        }
        return Ok(vec![("local".to_owned(), None); count]);
    }
    let allow_redirect = isolation.is_none()
        && auto_placed
        && redirect.allowed
        && parent.is_none_or(|p| p.reach.as_deref() != Some("off"))
        && runners.len() > 1;
    let pick_fallback = || -> Result<String, Refused> {
        let picked = pick(hub, on, kind, default.as_deref())?;
        if allow_redirect {
            let mut req = requested(hub, on).request;
            if req.cpu.is_zero() {
                req.cpu = host_session_baseline(hub, &runners).cpu;
            }
            if let Some(peer) = redirect_host_target(hub, &picked, &runners, &req, redirect.asker) {
                return Ok(peer);
            }
        }
        Ok(picked)
    };
    let places = |n: &str| {
        let i = hub.instances.load();
        let speaking = i.speaking(crate::proto::feature::SESSIONS);
        i.of(n).iter().any(|p| speaking.contains(p))
    };
    let draw = |names: Vec<String>| names.get(usize::try_from(rand::random::<u64>().checked_rem(u64::try_from(names.len()).unwrap_or(0)).unwrap_or(0)).unwrap_or(0)).cloned();
    let owner_now = || {
        let connected: Vec<String> = hub.agents.load().values().filter(|a| a.connected && !a.outpost && !a.ephemeral).map(|a| a.name.clone()).collect();
        parent.and_then(|p| p.target.strip_prefix("agent:")).filter(|n| places(n)).map(str::to_owned).or_else(|| draw(runners.iter().filter(|n| places(n)).cloned().collect())).or_else(|| draw(connected.into_iter().filter(|n| places(n)).collect()))
    };
    // An isolated agent is placed by a runner's owner or not at all: where none places agents yet but one of its
    // runners is connected and its word on what it speaks is on its way, that word is waited for, as long as the
    // runner's connection lives (kiln goal 3cd82843, r708: a start asked between a Windows runner's connection and
    // its `AgentMsg::Features` was refused). Listened for before each look (`rt::Changed`): the word's coming, or
    // the runner's going, ends the wait.
    let owner = loop {
        let changed = hub.runners.listen();
        if let Some(owner) = owner_now() {
            break Some(owner);
        }
        if isolation.is_none() || !features_coming(hub, &runners) {
            break None;
        }
        changed.await;
    };
    let Some(owner) = owner else {
        if isolation.is_some() {
            return Err(unplaced("no runner that places agents is connected"));
        }
        if let [only] = runners.as_slice() {
            return Ok(vec![(format!("agent:{only}"), None); count]);
        }
        let t = pick_fallback()?;
        return Ok(vec![(t, None); count]);
    };
    // What it needs of a machine beyond where it may go, as `on` spells it (`cpus=4`, `+gpu`); an
    // isolated agent's, its microVM's own (step 32). Un-sized host sessions carry a derived non-zero
    // baseline CPU share so concurrent starts deduct room in `lb::Owner` rather than herding at 0.
    let held = match isolation {
        Some(_) => crate::agentdefs::volumes::held_on(hub, &runners, volumes).await,
        None => 0,
    };
    let mut needs = session_needs(requested(hub, on), isolation, held).map_err(bad)?;
    if isolation.is_none() && needs.request.cpu.is_zero() {
        needs.request.cpu = host_session_baseline(hub, &runners).cpu;
    }
    let actor = parent.map_or_else(|| "person".to_owned(), |p| p.id.clone());
    let mut out = Vec::new();
    for _ in 0..count {
        let ask = kiln_ci::place::Ask { run: format!("session-{}", crate::util::new_id()), needs: needs.clone(), class: kiln_ci::sched::state::Class::Interactive, actor: actor.clone(), among: runners.clone(), key: Some(format!("session:{kind}")), ..kiln_ci::place::Ask::default() };
        let json = serde_json::to_string(&SessionAsk::Ask { ask: Box::new(ask) }).map_err(|e| bad(e.to_string()))?;
        let Some((req, rx)) = hub.place_session(&owner, json).await else {
            if isolation.is_some() {
                let_go(hub, &out).await;
                return Err(unplaced(&format!("{} can't be asked to place it now", hub.shown(&owner))));
            }
            let t = pick_fallback()?;
            out.push((t, None));
            continue;
        };
        let placed = loop {
            let Ok(word) = rx.recv().await else {
                break Err((StatusCode::CONFLICT, format!("{}, which was placing it, went away before it was placed", hub.shown(&owner))));
            };
            match serde_json::from_str::<SessionWord>(&word) {
                Ok(SessionWord::Go { runner, claim }) => break Ok((format!("agent:{runner}"), Some(claim))),
                Ok(SessionWord::Answer { answer: a @ kiln_ci::place::Answer::Never { .. } }) => break Err((StatusCode::CONFLICT, a.words(crate::util::now_ms()))),
                Ok(SessionWord::Fallback { .. }) if isolation.is_some() => break Err(unplaced("only runners that don't place agents could start it")),
                Ok(SessionWord::Fallback { .. }) => break pick_fallback().map(|t| (t, None)),
                // Queued, its place and why: it waits there, and is told to go when there's room.
                // Who asked hears so now, not past its own wait (agents.start, 2026-11-11).
                Ok(SessionWord::Answer { answer }) => queued.say(answer.words(crate::util::now_ms())),
                Err(_) => {}
            }
        };
        hub.unplace_session(req);
        match placed {
            Ok(p) => out.push(p),
            Err(e) => {
                let_go(hub, &out).await;
                return Err(e);
            }
        }
    }
    Ok(out)
}

/// What a start's `on` asks of a machine beyond where it may go (`cpus=4`, `+gpu`): nothing where
/// it names a machine, or says nothing.
fn requested(hub: &Hub, on: Option<&str>) -> kiln_ci::sched::needs::Needs {
    on.filter(|o| named(hub, o).is_none()).and_then(|o| kiln_ci::sched::needs::parse(o).ok()).unwrap_or_default()
}

/// An isolated agent's microVM sized as its start asks (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d
/// step 32): `on`'s `cpus=` and `mem=` are its vCPUs and memory where it says them; else the size its
/// isolation has already (its parent's, kept with its image, or what a start's spec gave). Agentfiles
/// say no size of their own (Shards' grammar has no directive for one), so none comes from its image.
pub fn sized(mut isolation: Isolation, asked: &kiln_ci::sched::state::Resources) -> Isolation {
    if !asked.cpu.is_zero() {
        isolation.cpus = Some(asked.cpu);
    }
    if asked.mem > 0 {
        isolation.memory = Some(asked.mem);
    }
    isolation
}

/// What an agent's placement asks of a machine (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 32):
/// what its start asks (`asked`, as `on` spells it); for an isolated agent, its microVM's own vCPUs
/// and memory in place of any its start asked of the machine for a process, and a runner that starts
/// microVMs (`microvm`); and of its machine's disk, past any its start asked, what its agent's volumes
/// may still grow by (P6.2): their bounds together (`Isolation::disk`) less the bytes they hold
/// already on every machine it may go to (`held`, `agentdefs::volumes::held_on`), which a disk counts
/// as used, so none is asked twice (ROOT's decision on Hex's P6.2 question, 2026-11-16). Its claim
/// holds exactly that, from its start to its end: what its microVM uses past it is charged as it's
/// measured (`crate::reach::place::vm_group`). A microVM its start gave no size asks none, and is
/// charged what it's measured using alone.
pub fn session_needs(mut asked: kiln_ci::sched::needs::Needs, isolation: Option<&Isolation>, held: u64) -> Result<kiln_ci::sched::needs::Needs, String> {
    let Some(i) = isolation else { return Ok(asked) };
    asked.request.cpu = i.cpus.unwrap_or_default();
    asked.request.mem = i.memory.unwrap_or(0);
    let growth = i.disk.unwrap_or(0).saturating_sub(held);
    asked.request.disk = asked.request.disk.checked_add(growth).ok_or("its volumes and the disk its start asks for together pass 2^64 bytes")?;
    asked.add("microvm")?;
    Ok(asked)
}

/// Each of `count` isolated agents of `spec` placed on `target`, the runner its starter picked (kiln
/// plan 01a1cd8e862e7169a074db3d5fa33f3d step 32), as `agents.start` places one ([`place_agents`]):
/// its microVM's own needs asked of that runner alone, and its claim there, which holds its room from
/// its start to its end. However an isolated agent is started, the balancer places it.
pub async fn place_on(hub: &Hub, target: &str, spec: &Spec, count: usize, parent: Option<&Info>) -> Result<Vec<crate::reach::place::Claim>, Refused> {
    let want = named(hub, target).unwrap_or_else(|| Ok(target.to_owned()))?;
    let placed = place_agents(hub, parent, Some(target), &spec.kind, count, (spec.isolation.as_ref(), &spec.volumes), (&Queued::default(), RedirectPolicy::default())).await?;
    let mut claims = Vec::new();
    for (t, c) in &placed {
        match c {
            Some(c) if *t == want => claims.push(c.clone()),
            _ => {
                let_go(hub, &placed).await;
                return Err((StatusCode::CONFLICT, format!("an isolated agent asked of {target} was placed on {t}: it starts only where its claim is")));
            }
        }
    }
    Ok(claims)
}

/// [`place_agents`], for reach's doors tests to drive with their lab's runners (docs/ci.md W05-R03).
#[cfg(all(test, unix))]
pub(crate) async fn place_agents_for_tests(hub: &Hub, parent: Option<&Info>, on: Option<&str>, kind: &str, count: usize) -> Result<Vec<(String, Option<crate::reach::place::Claim>)>, Refused> {
    place_agents(hub, parent, on, kind, count, (None, &[]), (&Queued::default(), RedirectPolicy { allowed: true, asker: None })).await
}

/// An agent start's placement as [`start_as`] makes it (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d
/// step 32), for reach's doors tests: its isolation, inherited from `parent` and sized as `ask` says,
/// and where it was placed with its claims. Their asks name no Agentfile (step 35's `image`).
#[cfg(all(test, unix))]
pub(crate) async fn place_start_for_tests(hub: &Hub, parent: Option<&Info>, ask: &Ask) -> Result<(Option<Isolation>, Vec<(String, Option<crate::reach::place::Claim>)>), Refused> {
    let isolation = start_isolation(hub, parent, ask, None, ask.on.as_deref())?;
    let allow_redirect = ask.cwd.as_deref().map(str::trim).is_none_or(str::is_empty);
    let placed = place_agents(hub, parent, ask.on.as_deref(), &ask.kind, ask.count.unwrap_or(1), (isolation.as_ref(), &[]), (&Queued::default(), RedirectPolicy { allowed: allow_redirect, asker: None })).await?;
    Ok((isolation, placed))
}

/// The isolation an agent starts with, as [`start_as`] gives it (kiln plan
/// 01a1cd8e862e7169a074db3d5fa33f3d step 32): asked, made from the Agentfile it names (`image`,
/// step 35) or its parent's ([`isolation_for`]), its microVM sized as its start asks ([`sized`]).
fn start_isolation(hub: &Hub, parent: Option<&Info>, ask: &Ask, image: Option<String>, on: Option<&str>) -> Result<Option<Isolation>, Refused> {
    let isolation = isolation_for(ask.isolation.as_deref(), image, parent).map_err(bad)?;
    Ok(isolation.map(|i| sized(i, &requested(hub, on).request)))
}

/// The claims of agents placed that won't start (a check refused them): their owners let them go.
async fn let_go(hub: &Hub, placed: &[(String, Option<crate::reach::place::Claim>)]) {
    let claims: Vec<crate::reach::place::Claim> = placed.iter().filter_map(|(_, c)| c.clone()).collect();
    let_go_claims(hub, &claims).await;
}

/// [`let_go`], of the claims alone: an isolated agent's that won't start, however it was started.
pub async fn let_go_claims(hub: &Hub, claims: &[crate::reach::place::Claim]) {
    for c in claims {
        if let Ok(json) = serde_json::to_string(&crate::reach::place::SessionAsk::Cancel { run: c.run.clone() }) {
            hub.cancel_session(&c.owner, json).await;
        }
    }
}

async fn lacks(hub: &Hub, target: &str, kind: &'static Kind) -> bool {
    if !hub.harness.lacks(target, kind.id) {
        return false;
    }
    if target != "local" {
        return true;
    }
    crate::reach::serve::login_env().await;
    !crate::rt::blocking(move || kind.available()).await.unwrap_or(false)
}

fn harness(id: &str) -> Result<&'static Kind, Refused> {
    let kind = Kind::get(id).ok_or_else(|| bad(format!("unknown harness {id:?}: claude, codex, devin, gemini, opencode, goose, amp, antigravity, cursor or pi")))?;
    if !kind.structured() {
        return Err(bad(format!("{} has no structured mode", kind.name)));
    }
    Ok(kind)
}

pub async fn placed(hub: &Hub, parent: Option<&Info>, on: Option<&str>, kind: &str) -> Result<String, Refused> {
    let kind = harness(kind)?;
    let default_target = parent.map(|p| if p.target.is_empty() { "local".to_owned() } else { p.target.clone() });
    let target = pick(hub, on, kind.id, default_target.as_deref())?;
    if lacks(hub, &target, kind).await {
        return Err(not_installed(hub, &target, kind));
    }
    Ok(target)
}

fn not_installed(hub: &Hub, target: &str, kind: &Kind) -> Refused {
    let machine = target.strip_prefix("agent:").map_or_else(|| "the kiln server (`local`)".to_owned(), |m| hub.shown(m));
    let (with, _) = candidates(hub, &crate::reach::directory::Want { harness: Some(kind.id.to_owned()), ..Default::default() });
    // As people know them, as `on` takes them.
    let with: Vec<String> = with.iter().map(|m| hub.shown(m)).collect();
    let why = if with.is_empty() {
        format!("{} isn't installed on {machine}, nor on any other connected machine", kind.name)
    } else {
        format!("{} isn't installed on {machine}: pick a machine that has it with `on`: {}", kind.name, with.join(", "))
    };
    (StatusCode::CONFLICT, why)
}

/// The isolation an agent starts with (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d steps 17 and 32): what was asked
/// (`none`, a process on its machine; `microvm`, a microVM of its own), and an isolated parent's,
/// which its agents keep whatever they ask: one asked as a process under it is refused. `image`,
/// an Agentfile [`image_for`] let it name (step 35), makes it a microVM made from that one; else it
/// keeps its parent's.
pub fn isolation_for(asked: Option<&str>, image: Option<String>, parent: Option<&Info>) -> Result<Option<Isolation>, String> {
    let inherited = parent.and_then(|p| p.isolation.clone());
    let held = match asked.map(str::trim) {
        None | Some("") => inherited,
        Some("none") => match (inherited, &image) {
            (Some(_), _) => return Err("an isolated agent's agents are isolated too: it can't start one as a process on its machine".to_owned()),
            (None, Some(_)) => return Err("an Agentfile is what a microVM is made from: `image` can't go with `isolation` \"none\"".to_owned()),
            (None, None) => None,
        },
        Some(Isolation::MICROVM) => Some(inherited.unwrap_or_else(Isolation::microvm)),
        Some(crate::harness::engine::CONTAINER) => return Err(crate::harness::engine::NoContainer.to_string()),
        Some(other) => return Err(format!("`isolation` is \"none\" (a process on its machine) or \"microvm\" (a microVM of its own), not {other:?}")),
    };
    Ok(match image {
        Some(image) => Some(Isolation { image: Some(image), ..held.unwrap_or_else(Isolation::microvm) }),
        None => held,
    })
}

/// The Agentfile a start names for an isolated agent's microVM (`image`; kiln plan
/// 01a1cd8e862e7169a074db3d5fa33f3d step 35), as the console offers them (`views/agentfiles/choose.ts`):
/// kiln's own for its harness, by its name (`harness-<harness>`), or one of `who`'s own, by its id
/// (`agentfile:<id>`), which another's is as none to (`agentfiles::brief`). Else why not.
pub async fn image_for(hub: &Hub, who: &crate::agentfiles::Who, kind: &Kind, asked: &str) -> Result<String, Refused> {
    let name = asked.trim();
    if let Some(id) = name.strip_prefix(crate::sandbox::isolated::KEPT) {
        return match crate::agentfiles::brief(hub, who, id).await {
            Ok(_) => Ok(name.to_owned()),
            Err(crate::agentfiles::Error::Missing) => Err((StatusCode::NOT_FOUND, format!("{name} names no Agentfile of yours"))),
            Err(e) => Err((StatusCode::SERVICE_UNAVAILABLE, format!("couldn't read {name}: {e}"))),
        };
    }
    match crate::agentfiles::builtin::ALL.iter().find(|b| b.name == name) {
        Some(b) if b.harness == kind.id => Ok(name.to_owned()),
        Some(b) => Err(bad(format!("{name} is kiln's Agentfile for {}, not {}", b.harness, kind.name))),
        None => Err(bad(format!("`image` is kiln's Agentfile for its harness (`harness-<harness>`) or one of yours (`{}<id>`), not {name:?}", crate::sandbox::isolated::KEPT))),
    }
}

/// Whose Agentfiles a start may name: its asker's (an agent's, its person's), else the person kiln
/// starts it for.
fn whose_agentfiles(by: &Starter) -> Result<crate::agentfiles::Who, Refused> {
    match (&by.asker, &by.opener) {
        (Some(asker), _) => crate::agentfiles::Who::of(asker).map_err(|e| (StatusCode::FORBIDDEN, e.to_string())),
        (None, Some(person)) => Ok(crate::agentfiles::Who { person: person.clone(), all: false }),
        (None, None) => Err((StatusCode::FORBIDDEN, "a start kiln makes for no one names no Agentfile".to_owned())),
    }
}

/// Why a session that asks for a microVM is refused on a machine (the person's decision of 2026-11-23: the engine is
/// each session's choice, never its runner's): its runner can't run microVMs now, as its facts say
/// (`crate::harness::engine::capable`), in its own words where it gives them (`isolation.why_not`, kiln plan
/// 01a1cd8e862e7169a074db3d5fa33f3d step 17); its runner hasn't said yet; or it's the server's own kiln, which starts
/// none until it carries their runtime (step 16). Typed, so every surface refuses it alike (409), and never starts it on
/// the machine's host instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoMicrovm {
    /// The machine, as people know it (`Hub::shown`), or the server itself.
    pub machine: String,
    /// Why it can't, in its runner's words where it gives them.
    pub why: String,
}

impl std::fmt::Display for NoMicrovm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} can't run microVMs: {}", self.machine, self.why)
    }
}

impl std::error::Error for NoMicrovm {}

/// Whether a session on `target` (`local`, `agent:<machine>`) can run in a microVM of its own: its runner's facts say
/// it can run microVMs now (`crate::harness::engine::capable`, kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 32);
/// else why not ([`NoMicrovm`]).
pub fn isolation_on(hub: &Hub, target: &str) -> Result<(), NoMicrovm> {
    let Some(machine) = target.strip_prefix("agent:") else {
        return Err(NoMicrovm { machine: "the kiln server (`local`)".to_owned(), why: "its own kiln starts no microVM until it carries their runtime (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 16): pick a runner that can with `on` (`microvm`)".to_owned() });
    };
    let can = hub.agents.load().get(machine).and_then(|a| a.facts.as_deref().map(crate::harness::engine::capable));
    match can {
        Some(c) if c.usable => Ok(()),
        Some(c) => Err(NoMicrovm { machine: hub.shown(machine), why: c.why.unwrap_or_else(|| crate::sandbox::NO_MICROVM.to_owned()) }),
        None => Err(NoMicrovm { machine: hub.shown(machine), why: "it hasn't said yet whether it can: try again in a minute".to_owned() }),
    }
}

/// The harnesses a new agent can start with on each machine (`GET /api/harness/kinds`, the start form's): each as its
/// runner says it (`available`: installed on its host), and on a runner that can run microVMs, every one kiln ships an
/// Agentfile for besides (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d, "Every kiln harness in Shards microVMs"): a start
/// there that asks for a microVM runs in one made from it, whatever its host has installed (one naming no Agentfile takes
/// kiln's for its harness, `crate::sandbox::isolated::source_of`, and an isolated one is never refused for its host's);
/// one on its host is refused where its host lacks the harness. Listed as installed alone, a Mac holding microVMs offered
/// only Claude Code and Codex, the harnesses its host had.
pub fn startable_kinds(hub: &Hub) -> std::collections::HashMap<String, Vec<super::kinds::KindInfo>> {
    let mut all = hub.harness.kinds();
    for (target, kinds) in &mut all {
        if isolation_on(hub, target).is_err() {
            continue;
        }
        for k in kinds.iter_mut().filter(|k| crate::agentfiles::builtin::ALL.iter().any(|b| b.harness == k.id)) {
            k.available = true;
        }
    }
    all
}

/// What `isolation` asks for a session in a pod of its own (docs/agentic.md W10).
pub const POD: &str = "pod";

/// `n` sessions of `spec` in pods of their own, their workspaces held by runner `target` (their home): each under its
/// asked id (`ids`) or a new one, its pod started (`K8s::start_agent`), answered as it starts, its target its pod's runner.
async fn start_pods(hub: &Hub, target: &str, spec: &Spec, n: usize, ids: &[String]) -> anyhow::Result<Vec<Info>> {
    let home = target.strip_prefix("agent:").ok_or_else(|| anyhow::anyhow!("a pod's workspace is held by a runner, not the server itself"))?;
    let k8s = hub.k8s.get().and_then(Option::as_ref).ok_or_else(|| anyhow::anyhow!("the server runs no Kubernetes engine (`[kubernetes]`)"))?;
    let mut infos = Vec::with_capacity(n);
    for k in 0..n {
        let id = ids.get(k).cloned().unwrap_or_else(crate::util::new_id);
        let pod = k8s.start_agent(hub, &id, spec.clone(), home).await?;
        infos.push(pod_info(&id, &pod, spec));
    }
    Ok(infos)
}

/// A session in pod `pod` as it starts, before its runner has opened it: its id, harness, folder and target.
fn pod_info(id: &str, pod: &str, spec: &Spec) -> Info {
    Info {
        id: id.to_owned(),
        kind: spec.kind.clone(),
        name: spec.name.clone().unwrap_or_else(|| spec.kind.clone()),
        target: format!("agent:{pod}"),
        cwd: crate::harness::session::resolve_cwd(spec.cwd.as_deref()),
        status: crate::harness::model::Status::Starting,
        ..Info::default()
    }
}

/// What the facts the server has of `target`'s runner say of its Hex node's image class
/// (`crate::harness::engine::node_images`).
fn images_at(hub: &Hub, target: &str) -> crate::harness::engine::NodeImages {
    let facts = target.strip_prefix("agent:").and_then(|m| hub.agents.load().get(m).and_then(|a| a.facts.as_deref().cloned()));
    facts.as_ref().map_or(crate::harness::engine::NodeImages::Unknown, crate::harness::engine::node_images)
}

/// Of `targets`, those a session runs on (the person's decision of 2026-11-23): every one for a session on its machine's
/// host, the default, whatever each can do; for one that asks for a microVM (`isolated`), those that can run microVMs
/// now ([`isolation_on`]) whose Hex node lists the class image VMs run as, or doesn't say (P2.2). Refused where none
/// can (409): the one's [`NoMicrovm`] where there was one, else each one's why.
fn able(hub: &Hub, targets: Vec<String>, isolated: bool) -> Result<Vec<String>, Refused> {
    if !isolated {
        return Ok(targets);
    }
    let (mut kept, mut why) = (Vec::new(), Vec::new());
    for t in targets {
        match isolation_on(hub, &t) {
            Err(no) => why.push(no.to_string()),
            // Its Hex node must list image VMs' class too (P2.2): one whose node lists none is refused, in Hex's words; one
            // whose runner doesn't say goes by what it can do alone.
            Ok(()) => match images_at(hub, &t) {
                crate::harness::engine::NodeImages::NotListed { why: unlisted } => {
                    let shown = t.strip_prefix("agent:").map_or_else(|| "the kiln server (`local`)".to_owned(), |m| hub.shown(m));
                    why.push(format!("{shown}'s Hex node lists no `shards-image` class: {unlisted}"));
                }
                crate::harness::engine::NodeImages::Listed | crate::harness::engine::NodeImages::Unknown => kept.push(t),
            },
        }
    }
    match (kept.is_empty(), why.as_slice()) {
        (false, _) => Ok(kept),
        (true, [one]) => Err((StatusCode::CONFLICT, one.clone())),
        (true, all) => Err((StatusCode::CONFLICT, format!("a session that asks for a microVM runs only on a machine that can run them, and none that suits it can: {}", all.join("; ")))),
    }
}

/// The text of the Agentfile `isolation`'s image names where it's one of a person's own
/// (`agentfile:<id>`): read from `person`'s Agentfiles at its latest version, for its machine to
/// build its microVM from (`Spec::agentfile`, kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 17).
/// It's its owner's alone: another person's is as none, even to those who reach everyone's, and a
/// start that acts for no person names none. Kiln's own Agentfiles, and starts that aren't isolated,
/// read nothing. With its text, the secrets its build is given (`Spec::build_secrets`): each it names,
/// read from `person`'s own (decision 6, P4.7); one they hold none of refuses the start, naming it.
pub async fn kept_agentfile(hub: &Hub, isolation: Option<&Isolation>, person: Option<&str>) -> Result<Kept, String> {
    let Some(name) = isolation.and_then(|i| i.image.as_deref()).map(str::trim) else {
        return Ok(Kept::default());
    };
    let Some(id) = name.strip_prefix(crate::sandbox::isolated::KEPT) else {
        return Ok(Kept::default());
    };
    let person = person.ok_or_else(|| format!("{name} is a person's own Agentfile, and this start acts for no person"))?;
    let who = crate::agentfiles::Who { person: person.to_owned(), all: false };
    let text = match crate::agentfiles::get(hub, hub.blobs.blobs.as_ref(), &who, id).await {
        Ok(kept) => kept.text,
        Err(crate::agentfiles::Error::Missing) => return Err(format!("{name} names no Agentfile of yours")),
        Err(e) => return Err(format!("{name}: {e}")),
    };
    let secrets = crate::secrets::mine::for_build(hub, person, &text).await.map_err(|why| format!("{name}: {why}"))?;
    Ok(Kept { text: Some(text), secrets })
}

/// The environment `id` a start asks for (docs/agents.md, "Environments"): `person`'s own (an agent's start, the
/// person it acts for's).
async fn chosen_env(hub: &Hub, person: Option<&str>, id: &str) -> Result<crate::agentenvs::Agentenv, Refused> {
    use crate::agentenvs::Refusal;
    let person = person.ok_or_else(|| Refusal::Forbidden("this start acts for no person, and an environment is a person's".into()).fail())?;
    crate::agentenvs::get(hub, person, id).await.map_err(|r| r.fail())
}

/// What [`kept_agentfile`] read for a start: its person's own Agentfile's text, and the secrets its
/// build is given.
#[derive(Debug, Default)]
pub struct Kept {
    pub text: Option<String>,
    pub secrets: Vec<crate::secrets::mine::BuildSecret>,
}

impl Kept {
    /// Into `spec`, as kiln says them.
    pub fn into_spec(self, spec: &mut Spec) {
        spec.agentfile = self.text;
        spec.build_secrets = self.secrets;
    }
}

/// Why agents can't have workspaces of their own on a machine: what it lacks, typed, and the machine's own words for it,
/// or that Slates workspaces are off on this kiln ([`crate::config::WORKSPACES_OFF`]). A start that asks for a volume is
/// refused for it (docs/agentic.md W2), never run in its plain folder instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoWorkspace {
    /// What the machine lacks.
    pub missing: crate::workspace::slates::WorkspaceMissing,
    /// What it said of it.
    pub said: String,
}

impl std::fmt::Display for NoWorkspace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.said)
    }
}

impl std::error::Error for NoWorkspace {}

/// How a start's workspace of its own is used on its machine, which decides what the machine must have for it
/// (docs/agentic.md W2, W8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceUse {
    /// Mounted on the machine's host, where its agent works in the mount (W2, W3): it needs the host mount Slates makes
    /// there (FUSE on Linux, NFS on loopback on macOS, a WinFsp drive on Windows).
    Mounted,
    /// Served to its agent's microVM by Slates itself, over Slates' own virtio-fs device on the stream kiln hands Shards,
    /// and never mounted on the machine (W8: `crate::workspace::slates::make_unmounted`, `crate::sandbox::served`): it
    /// needs Slates and kiln's workspaces there, and no host mount, so a Windows host without WinFsp (a WHP host such
    /// as jupiter) or a Linux host without FUSE (a KVM host) gives an isolated agent one.
    Served,
}

impl WorkspaceUse {
    /// A start's: served where it runs isolated, in a microVM of its own; else mounted.
    pub fn of(isolated: bool) -> Self {
        if isolated { Self::Served } else { Self::Mounted }
    }
}

/// Whether agents on `target` can have workspaces of their own used as `used` ([`WorkspaceUse`]): refused, typed,
/// saying what that machine lacks ([`NoWorkspace`]), and everywhere while `[workspaces]` is off, saying how to turn them
/// on (the person's ruling, 2026-11-21: Slates is an option kiln's owner enables).
pub async fn workspaces_on(hub: &Hub, target: &str, used: WorkspaceUse) -> Result<(), NoWorkspace> {
    use crate::workspace::slates::WorkspaceMissing;
    if !hub.cfg.workspaces.enabled {
        return Err(NoWorkspace { missing: WorkspaceMissing::Workspaces, said: crate::config::WORKSPACES_OFF.to_owned() });
    }
    let facts = match target.strip_prefix("agent:") {
        None => crate::workspace::slates::facts().await,
        Some(machine) => {
            let caps = hub.instances.load().newest_with(machine, crate::proto::CAP_WORKSPACE).is_some();
            if !caps {
                return Err(NoWorkspace { missing: WorkspaceMissing::KilnUpgrade, said: format!("{}'s kiln is older than workspaces: upgrade it (System → Updates)", hub.shown(machine)) });
            }
            let said = hub.agents.load().get(machine).and_then(|a| a.facts.as_ref().and_then(|f| f.workspaces.clone()));
            match said {
                Some(f) => f,
                None => return Err(NoWorkspace { missing: WorkspaceMissing::Facts, said: format!("{} hasn't said yet whether it has Slates: try again in a minute", hub.shown(machine)) }),
            }
        }
    };
    judged(facts, used)
}

/// What a machine whose workspace facts are `facts` answers a workspace of its own used as `used`: given where it can
/// make one, which for a served one is wherever all it lacks is a host mount ([`only_a_host_mount`]); else refused,
/// typed, in its own words.
fn judged(facts: crate::workspace::slates::Facts, used: WorkspaceUse) -> Result<(), NoWorkspace> {
    let missing = facts.missing.unwrap_or(crate::workspace::slates::WorkspaceMissing::Unnamed);
    if facts.available || (used == WorkspaceUse::Served && only_a_host_mount(missing)) {
        return Ok(());
    }
    Err(NoWorkspace { missing, said: facts.why_not.unwrap_or_else(|| "Slates isn't installed there".to_owned()) })
}

/// Whether a machine lacking `missing` lacks only a host mount, which a volume served to a microVM never needs
/// ([`WorkspaceUse::Served`]). Its facts name such a lack only once Slates' library has answered and its kiln keeps
/// workspaces (`crate::workspace::slates::facts` says first that a kiln keeps none), so the rest a served volume needs is
/// there. Matched whole: a lack the facts add fails to build here until kiln says whether a served volume needs it.
fn only_a_host_mount(missing: crate::workspace::slates::WorkspaceMissing) -> bool {
    use crate::workspace::slates::WorkspaceMissing as Lacks;
    match missing {
        Lacks::Fusermount3 | Lacks::FuseDevice | Lacks::WinFsp | Lacks::MountNfs | Lacks::Mount => true,
        Lacks::Workspaces | Lacks::KilnUpgrade | Lacks::Facts | Lacks::Unnamed => false,
    }
}

/// Whether `target` names the machine `info` runs on.
fn same_machine(info: &Info, target: &str) -> bool {
    info.target == target || (target == "local" && info.target.is_empty())
}

/// How many subagents `parent` has at work, and the most it may have at once: one pool, whatever
/// each does (docs/agents.md, "Agents that run agents"; docs/agentic.md P2). At work: the agents it
/// started that work, wait on a person, or are held to a goal still to go on a goal stack that runs
/// (between turns too), and its harness's own still going; one idle with its work done (a met
/// step's agent kept for review), or ended, holds no place. The most: its own Subagents setting, or
/// `[agents] max_children` when kiln's config sets one lower; neither set, there's no most at all.
struct AtOnce {
    at_work: usize,
    max: Option<usize>,
    /// Its own setting, when that's the most.
    own: Option<usize>,
}

/// Whether `child`, an agent its parent started, holds a place in its parent's pool (`held`: the
/// agents held to a goal still to go on a goal stack that runs).
fn in_pool(child: &Info, held: &[String]) -> bool {
    child.status != Status::Exited && (matches!(super::wait::stand(child), "working" | "needs_you") || held.contains(&child.id))
}

/// How many of `parent`'s harness's own subagents are still going, as its Agent tool's hook counts
/// them (`Task::live`).
fn own_at_work(parent: &Info) -> usize {
    parent.subagents.iter().filter(|s| matches!(s.status.as_str(), "running" | "pending" | "paused")).count()
}

/// The most subagents at work at once that `own` (an agent's Subagents setting) and `kiln` (`[agents]
/// max_children`) let it have, and its own when that's the most. Neither set: no most at all.
fn most(own: Option<u32>, kiln: Option<u32>) -> (Option<usize>, Option<usize>) {
    let n = |m: Option<u32>| m.and_then(|m| usize::try_from(m).ok());
    match (n(own), n(kiln)) {
        (Some(o), Some(k)) if k < o => (Some(k), None),
        (Some(o), _) => (Some(o), Some(o)),
        (None, k) => (k, None),
    }
}

/// Of agents `ids`, those held to a goal still to go on a goal stack that runs (docs/goals.md): at
/// work between turns too, as their stacks keep them at it. A read, its goals sought by agent and
/// status (`goal_items_by_status`, migration 20261106-2105_dbq_agents), not walked one by one.
async fn on_goals(hub: &Hub, ids: Vec<String>) -> Vec<String> {
    if ids.is_empty() {
        return Vec::new();
    }
    let Ok(list) = serde_json::to_string(&ids) else { return Vec::new() };
    let held = hub
        .store
        .read(move |c| {
            let mut st = c.prepare_cached(
                "SELECT agent FROM goal_stacks s WHERE state = 'running' AND agent IN (SELECT value FROM json_each(?1))
                 AND EXISTS (SELECT 1 FROM goal_items i WHERE i.agent = s.agent AND i.status IN ('pending', 'active'))",
            )?;
            let v = st.query_map([list], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
            Ok(v)
        })
        .await;
    held.unwrap_or_else(|e| {
        tracing::warn!(error = %format!("{e:#}"), "agents held to goals: not read");
        Vec::new()
    })
}

/// How many of the agents `parent` started hold a place in its pool now (at work, as [`room`]
/// counts them), its harness's own aside: what its harness's own limit is to add to the subagents it
/// counts itself, so the two count one pool.
pub async fn started_at_work(hub: &Hub, parent: &Info) -> usize {
    let children: Vec<Info> = hub.harness.list().into_iter().filter(|i| i.parent.as_deref() == Some(parent.id.as_str()) && i.status != Status::Exited).collect();
    let held = on_goals(hub, children.iter().map(|c| c.id.clone()).collect()).await;
    children.iter().filter(|c| in_pool(c, &held)).count()
}

async fn at_once(hub: &Hub, parent: &Info) -> AtOnce {
    let started = started_at_work(hub, parent).await;
    let (max, own) = most(parent.max_subagents, hub.cfg.agents.max_children);
    AtOnce { at_work: started.saturating_add(own_at_work(parent)), max, own }
}

/// How many more agents `parent` may start now ([`hold`]'s count): the most it may have at work at
/// once, less those at work; with no most, no end to them (`usize::MAX`). A plan's steps side by
/// side wait for room (docs/agentic.md P2).
pub async fn room(hub: &Hub, parent: &Info) -> usize {
    let a = at_once(hub, parent).await;
    a.max.map_or(usize::MAX, |m| m.saturating_sub(a.at_work))
}

/// Whether `parent` has subagents at work now, as [`room`] counts them: the room it lacks comes
/// back as they finish.
pub async fn busy(hub: &Hub, parent: &Info) -> bool {
    at_once(hub, parent).await.at_work > 0
}

/// The room an agent has for subagents, for what hands it work to go side by side (docs/agentic.md
/// P2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Room {
    /// None, ever: it's as deep as agents may go (`[agents] max_depth`), or its limit is 0. It does
    /// its work itself.
    Never,
    /// No limit: neither its Subagents setting nor kiln's config sets one.
    Any,
    /// This many more may be at work now (0: until one of those at work finishes).
    Left(usize),
}

impl Room {
    /// As many more as may start now (`usize::MAX`: no end to them).
    pub fn more(self) -> usize {
        match self {
            Self::Never => 0,
            Self::Any => usize::MAX,
            Self::Left(n) => n,
        }
    }
}

/// [`Room`] for an agent with `at_work` subagents at work, at most `max` at once; `deep`: it's as
/// deep as agents may go.
fn room_in(deep: bool, max: Option<usize>, at_work: usize) -> Room {
    match max {
        _ if deep => Room::Never,
        Some(0) => Room::Never,
        Some(m) => Room::Left(m.saturating_sub(at_work)),
        None => Room::Any,
    }
}

/// The room `parent` has for subagents now ([`Room`]), counted as [`room`] counts it.
pub async fn room_of(hub: &Hub, parent: &Info) -> Room {
    let deep = depth(hub, &parent.id).await >= hub.cfg.agents.max_depth;
    let a = at_once(hub, parent).await;
    room_in(deep, a.max, a.at_work)
}

/// The limit `parent` starts agents within, in words: its own Subagents setting when that's the
/// most, else kiln's `[agents] max_children`; neither set, none.
pub async fn limit_words(hub: &Hub, parent: &Info) -> String {
    match at_once(hub, parent).await {
        AtOnce { own: Some(n), .. } => format!("its Subagents setting: {n} at once"),
        AtOnce { max: Some(n), .. } => format!("[agents] max_children: {n} at once"),
        AtOnce { max: None, .. } => "no limit".to_owned(),
    }
}

/// What a parent's children may be, checked before any starts: its depth, how many it runs, its
/// mode and its reach. Returns the child's mode and reach.
pub async fn hold(hub: &Hub, parent: &Info, ask: &Ask, target: &str, count: usize) -> Result<(Option<String>, Option<String>), Refused> {
    let limits = &hub.cfg.agents;
    let d = depth(hub, &parent.id).await;
    if d >= limits.max_depth {
        return Err(refuse(format!(
            "{} is {} agents deep below the one a person started, the most there may be ([agents] max_depth = {}): it can't start more",
            parent.name, d, limits.max_depth
        )));
    }
    let AtOnce { at_work, max, own } = at_once(hub, parent).await;
    if let Some(max) = max
        && at_work.saturating_add(count) > max
    {
        let s = if at_work == 1 { "" } else { "s" };
        return Err(refuse(match own {
            Some(_) => format!("{} has {at_work} subagent{s} at work, and its settings let it have at most {max} at once: wait for one to finish, or raise that in its Agent settings", parent.name),
            None => format!("{} has {at_work} subagent{s} at work, and one agent has at most {max} at once ([agents] max_children): wait for one to finish", parent.name),
        }));
    }
    let mode = child_mode(&ask.kind, ask.mode.as_deref(), ceiling(parent), !parent.no_bypass).map_err(refuse)?;
    // Its commands run only on its own machine: so do its children's, there.
    let reach = parent.reach.clone();
    if reach.as_deref() == Some("off") && !same_machine(parent, target) {
        return Err(refuse(format!("{}'s commands run only on its own machine (its reach is off), so the agents it starts run there too", parent.name)));
    }
    Ok((mode, reach))
}

/// Start agents for `by`: checked against its parent when it's an agent, on the machine picked,
/// each recorded with whom it acts for and who started it.
pub(crate) async fn place_raw(hub: &Hub, by: &Starter, raw: crate::api::HarnessOpen) -> Result<Vec<Info>, Refused> {
    let spec = raw.spec;
    let on = match raw.target.trim() {
        "" => None,
        "server" => Some("local".into()),
        s => Some(s.to_owned()),
    };
    let ask = Ask {
        kind: spec.kind.clone(),
        on,
        count: raw.count,
        ids: Some(raw.ids),
        start_request: spec.start_request.clone(),
        start_key: spec.start_key.clone(),
        cwd: spec.cwd.clone(),
        prompt: spec.prompt.clone(),
        resume: spec.resume.clone(),
        model: spec.model.clone(),
        mode: spec.mode.clone(),
        name: spec.name.clone(),
        effort: spec.effort.clone(),
        speed: spec.speed.clone(),
        shell: spec.shell.clone(),
        reach: spec.reach.clone(),
        isolation: spec.isolation.as_ref().map(|_| "microvm".into()),
        image: spec.isolation.as_ref().and_then(|i| i.image.clone()),
        workspace: spec.workspace.as_ref().map(|w| w.kind.clone()),
        ..Default::default()
    };
    // Validation, parent limits, fleet selection, claims, access, audit and inbox admission
    // are the same operation as agents.start. Preserve the raw HTTP launch options here.
    start_as(hub, by, ask, move |placed| {
        placed.program = spec.program;
        placed.env = spec.env;
        placed.resume_at = spec.resume_at;
        placed.fork = spec.fork;
        placed.takeover_pid = spec.takeover_pid;
        placed.max_subagents = spec.max_subagents;
        if spec.container.is_some() {
            placed.container = spec.container;
        }
    })
    .await
}

pub async fn start(hub: &Hub, by: &Starter, ask: Ask) -> Result<Vec<Info>, Refused> {
    // A definition's live experiment (kiln plan 01a1dd2ea7a777a28970a43fc5f766d0 P7.1,
    // `crate::agentdefs::experiments`): each new session of one of its person's own definitions that has one is one
    // of its variants, drawn as it starts. A card's helper, and a conversation taken up again, start as they were.
    let person = by.asker.as_ref().and_then(person_of).or_else(|| by.opener.clone());
    let fresh = ask.helper.is_none() && ask.resume.as_deref().is_none_or(|r| r.trim().is_empty()) && ask.ids().is_empty();
    let (Some(person), Some(definition)) = (person.filter(|_| fresh), ask.definition.clone()) else {
        return Box::pin(start_as(hub, by, ask, |_| {})).await;
    };
    let count = ask.count.unwrap_or(1);
    if count==0 {return Err(bad("count must be positive"));}
    let room = match &by.parent {Some(parent)=>room(hub,parent).await,None=>hub.cfg.agents.max_children.map_or(usize::MAX,|n|n as usize)};
    if count>room {return Err((StatusCode::CONFLICT,format!("the caller has {room} remaining starts under max_children")));}
    let mut infos = Vec::new();
    let mut refused = None;
    for k in 0..count {
        let Some(draw) = crate::agentdefs::experiments::assign(hub, &definition.id, &person).await else {
            let rest = Ask { count: Some(count - k), ..ask.clone() };
            infos.extend(start_as(hub, by, rest, |_| {}).await?);
            return Ok(infos);
        };
        let one = as_deployment(Ask { count: Some(1), ..ask.clone() }, &draw);
        let assigned = draw.assigned();
        let got = start_as(hub, by, one, move |spec| spec.experiment = Some(assigned)).await;
        let came = match &got {
            Ok(i) => i.first().map(|x| x.id.clone()).ok_or_else(|| "no session started".to_owned()),
            Err((_, why)) => Err(why.clone()),
        };
        crate::agentdefs::experiments::started(hub, &draw, came).await;
        // A variant that can't start is its failure, kept as its draw's: the rest are drawn still.
        match got {
            Ok(i) => infos.extend(i),
            Err(e) => {
                tracing::warn!(error = %e.1, "an experiment's variant didn't start");
                refused = Some(e);
            }
        }
    }
    match refused {
        Some(e) if infos.is_empty() => Err(e),
        _ => Ok(infos),
    }
}

/// `ask` as a definition's experiment's variant `d` starts it (P7.1): on the host engine a process of its machine's,
/// else in a microVM of its Agentfile and size; its own model where it has one. It's still its definition's session,
/// at the version it's at.
fn as_deployment(mut ask: Ask, d: &crate::agentdefs::experiments::Draw) -> Ask {
    if d.engine == Engine::Host {
        (ask.isolation, ask.image, ask.size) = (Some("none".into()), None, None);
    } else {
        (ask.isolation, ask.image, ask.size) = (Some(Isolation::MICROVM.into()), d.agentfile.clone(), d.size());
    }
    if let Some(m) = &d.model {
        ask.model = Some(m.clone());
    }
    ask
}

/// The machine `parent` runs on, as a target (`local`, `agent:<machine>`).
fn target_of(parent: &Info) -> String {
    if parent.target.is_empty() { "local".to_owned() } else { parent.target.clone() }
}

/// What a subagent of `parent`'s is asked for where its own ask says nothing (`state`: its parent's
/// live state, as the server last had it): its parent's harness and, in that harness, its model,
/// effort and mode (a mode kiln can't place, or one above what its parent was granted, is left to
/// the harness, within its parent's grant: [`granted`]); its parent's machine; one of it. With the
/// speed (in its parent's harness) and the Subagents setting it starts with, which only its spec
/// takes.
fn as_its_parent(mut ask: Ask, parent: &Info, state: Option<&super::model::State>) -> (Ask, Option<String>, Option<u32>) {
    let some = |s: &str| Some(s.trim().to_owned()).filter(|s| !s.is_empty());
    let unset = |o: &Option<String>| o.as_deref().is_none_or(|s| s.trim().is_empty());
    if ask.kind.trim().is_empty() {
        ask.kind.clone_from(&parent.kind);
    }
    let same = ask.kind == parent.kind;
    let mut speed = None;
    if same {
        if unset(&ask.model) {
            ask.model = state.and_then(|s| some(&s.model)).or_else(|| some(&parent.model));
        }
        if unset(&ask.effort) {
            ask.effort = state.and_then(|s| some(&s.effort));
        }
        if unset(&ask.mode) {
            ask.mode = state.and_then(|s| some(&s.mode)).or_else(|| some(&parent.mode)).filter(|m| level(&ask.kind, m).is_some_and(|l| l <= granted(parent)));
        }
        // Its speed, standard ("") too: the harness's own default may not be its parent's.
        speed = state.map(|s| s.speed.clone());
    }
    if unset(&ask.on) {
        ask.on = Some(target_of(parent));
    }
    ask.count = Some(1);
    (ask, speed, parent.max_subagents.or_else(|| state.and_then(|s| s.max_subagents)))
}

/// Starts a subagent of `by.parent`'s for one of its goals or plan steps (docs/goals.md, "A plan's
/// steps side by side"): its child, and its subagent besides (`Spec::subagent`), which shows in its
/// chat and on its row rather than as an agent of its own. It works where and as its parent does:
/// on its parent's machine (a plan run may place a step elsewhere: `ask.on`), never on one kiln
/// picks; in its folder there; in its harness and, there, with its model, effort, speed and mode
/// (at most its own, as every child's) unless `ask` says otherwise; with its Subagents setting, its
/// pause point and its way of ending a pause; and, opened beside it, with its environment and
/// program (`super::host::Host::open`), so it has its parent's account and configuration. It
/// doesn't go on elsewhere at a usage limit by itself: it stays with its parent.
pub async fn start_subagent(hub: &Hub, by: &Starter, ask: Ask) -> Result<Info, Refused> {
    let parent = by.parent.clone().ok_or_else(|| bad("a subagent is an agent's: kiln starts one only for an agent"))?;
    let state = hub.harness.state(&parent.id);
    let (ask, speed, most) = as_its_parent(ask, &parent, state.as_ref());
    let infos = start_as(hub, by, ask, |spec| {
        spec.subagent = true;
        spec.speed = speed;
        spec.max_subagents = most;
    })
    .await?;
    let info = infos.into_iter().next().ok_or_else(|| (StatusCode::CONFLICT, "the subagent didn't start".to_owned()))?;
    // Settings only its live state holds: given to it as a person would, at once (each holds from
    // its first turn, whether it has started yet or not).
    if let Some(s) = &state {
        if s.pause_at.is_some() {
            let _ = hub.harness.command(hub, &info.id, super::model::Command::PauseAt { percent: s.pause_at }).await;
        }
        if s.manual_resume {
            let _ = hub.harness.command(hub, &info.id, super::model::Command::AutoResume { on: false }).await;
        }
        // Its harness's other settings (its controls), once its harness lists them ([`settle_settings`]).
        let controls = settings_of(hub.harness.meta(&parent.id).as_ref(), s);
        if info.kind == parent.kind && !controls.is_empty() {
            let pending = json!({"controls": controls, "at": crate::util::now_ms()});
            let _ = hub.store.kv_set(format!("{LIKE}{}", info.id), pending.to_string()).await;
            // Given at the goal driver's next look, once its harness lists them.
            crate::goals::stir();
        }
    }
    Ok(info)
}

/// Where kiln keeps the settings a subagent is still to be given, by the subagent (`kv`).
const LIKE: &str = "agents/like/";
/// How long a subagent's harness has to list the settings it's to be given.
const LIKE_FOR_MS: i64 = 10 * 60_000;
/// Controls that are kiln's own, or another way of saying what a subagent is given already.
const NOT_SETTINGS: &[&str] = &["rename", "reach", "keep_going", "account", "reload_config"];

/// The settings among an agent's controls (`meta`'s; their values `state`'s): those that hold for
/// its session (a select, a toggle or words), not actions nor kiln's own, with the value it has now.
fn settings_of(meta: Option<&Value>, state: &super::model::State) -> serde_json::Map<String, Value> {
    let listed = meta.and_then(|m| m.get("controls")).and_then(Value::as_array).cloned().unwrap_or_default();
    let setting = |id: &str| {
        listed.iter().any(|c| {
            let is = |k: &str, v: &str| c.get(k).and_then(Value::as_str) == Some(v);
            is("id", id) && !is("kind", "action") && !is("scope", "turn")
        })
    };
    state.control_values.iter().filter(|(id, v)| !v.is_null() && !NOT_SETTINGS.contains(&id.as_str()) && setting(id)).map(|(id, v)| (id.clone(), v.clone())).collect()
}

/// When the soonest of the settings subagents are still to be given is let go ([`LIKE_FOR_MS`] after
/// it was kept; G9 step 3: what wakes the goal driver for [`settle_settings`]). A subagent's harness
/// listing its controls comes with its start, its own news.
pub async fn settings_due(hub: &Hub) -> Option<i64> {
    let pending = hub.store.kv_prefix(LIKE.to_owned()).await.ok()?;
    pending
        .iter()
        .filter_map(|(_, v)| serde_json::from_str::<Value>(v).ok()?.get("at").and_then(Value::as_i64))
        .map(|at| at.saturating_add(LIKE_FOR_MS).saturating_add(1))
        .min()
}

/// Gives each subagent kiln started the settings of its parent's it's still to be given (its
/// harness's controls), each once its harness lists that control, as a person changing it would;
/// what isn't listed within [`LIKE_FOR_MS`], or a subagent gone, is let go. Each tick of the goal
/// driver.
pub async fn settle_settings(hub: &Hub) {
    let Ok(pending) = hub.store.kv_prefix(LIKE.to_owned()).await else { return };
    let now = crate::util::now_ms();
    for (key, value) in pending {
        let Some(child) = key.strip_prefix(LIKE) else { continue };
        let mut v: Value = serde_json::from_str(&value).unwrap_or(Value::Null);
        let at = v.get("at").and_then(Value::as_i64).unwrap_or(0);
        let listed: Vec<String> = hub.harness.meta(child).as_ref().and_then(|m| m.get("controls")).and_then(Value::as_array).into_iter().flatten().filter_map(|c| c.get("id").and_then(Value::as_str).map(str::to_owned)).collect();
        let mut left = serde_json::Map::new();
        let mut sent = false;
        if hub.harness.info(child).is_some() {
            for (id, value) in v.get_mut("controls").and_then(Value::as_object_mut).map(std::mem::take).unwrap_or_default() {
                if listed.contains(&id) {
                    let _ = hub.harness.command(hub, child, super::model::Command::Control { id, value: Some(value) }).await;
                    sent = true;
                } else {
                    left.insert(id, value);
                }
            }
        }
        if left.is_empty() || now.saturating_sub(at) > LIKE_FOR_MS {
            let _ = hub.store.kv_delete(key).await;
        } else if sent {
            let _ = hub.store.kv_set(key, json!({"controls": left, "at": at}).to_string()).await;
        }
    }
}

/// An isolated agent's isolation as it starts (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 18):
/// its person, whose volume its harness's configuration is on, is `person`, who asked, else its
/// parent's ([`isolation_for`] inherits it); never what was asked.
fn with_person(isolation: Option<Isolation>, person: Option<&str>) -> Option<Isolation> {
    isolation.map(|mut i| {
        i.person = person.map(str::to_owned).or(i.person.take());
        i
    })
}

/// [`start`], the spec made for the ask then tuned by `tune` before anything starts.
async fn start_as(hub: &Hub, by: &Starter, ask: Ask, tune: impl FnOnce(&mut Spec) + Send) -> Result<Vec<Info>, Refused> {
    let kind = harness(&ask.kind)?;
    // What it asked to work in: nothing or its folder (its folder itself), or a volume, which needs `[workspaces]` on
    // and its machine able to make one (the person's ruling, 2026-11-21).
    let workspace = match ask.workspace.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(asked @ ("folder" | "volume")) => Some(crate::workspace::Workspace { kind: asked.to_owned(), ..Default::default() }),
        Some(w) => return Err(bad(format!("`workspace` is \"folder\" (its folder itself) or \"volume\" (a Slates volume of its own over the folder, where Slates workspaces are on: `[workspaces] enabled`), not {w:?}"))),
    };
    let volume = workspace.as_ref().is_some_and(|w| w.kind == "volume");
    let count = ask.count.unwrap_or(1);
    if count == 0 { return Err(bad("count must be positive")); }
    let remaining = match &by.parent {
        Some(parent) => room(hub,parent).await,
        None => hub.cfg.agents.max_children.map_or(usize::MAX,|n|n as usize),
    };
    let new_ids=ask.ids().iter().filter(|id|hub.harness.info(id).is_none()).count();
    let new_slots=if ask.ids().is_empty(){count}else{new_ids};
    if new_slots>remaining { return Err((StatusCode::CONFLICT,format!("the caller has {remaining} remaining starts under max_children"))); }
    let resume = ask.resume.as_deref().map(str::trim).filter(|r| !r.is_empty()).map(str::to_owned);
    if resume.is_some() && count > 1 {
        return Err(bad("one conversation is taken up by one agent: `resume` starts one (`count` 1)"));
    }
    let asked_ids = ask.ids();
    if !asked_ids.is_empty() {
        if asked_ids.len() != count {
            return Err(bad(format!("`ids` names one id for each agent it starts: {count}, not {}", asked_ids.len())));
        }
        if let Some(wrong) = asked_ids.iter().find(|id| !crate::util::is_id(id)) {
            return Err(bad(format!("{wrong:?} isn't an id: an id is 32 lowercase hex digits")));
        }
        let mut seen = std::collections::HashSet::new();
        if !asked_ids.iter().all(|id| seen.insert(id.as_str())) {
            return Err(bad("`ids` names each agent's id once"));
        }
    }
    // A parent's reach off holds its children to its machine.
    let on = by.parent.as_ref().filter(|p| p.reach.as_deref() == Some("off")).map(target_of).or_else(|| ask.on.clone());
    // In a pod of its own on kiln's Kubernetes engine (docs/agentic.md W10): its workspace held by its home, the runner
    // whose machine holds its folder, which `on` names; placed there as a session that asks for no engine is.
    let pod = ask.isolation.as_deref().map(str::trim) == Some(POD);
    let ask = if pod {
        if on.is_none() {
            return Err(bad("a session in a pod names its home with `on`: the runner whose machine holds its folder, which holds its workspace"));
        }
        if hub.k8s.get().and_then(Option::as_ref).is_none() {
            return Err((StatusCode::CONFLICT, "the server runs no Kubernetes engine (`[kubernetes]`): no agent runs in a pod".to_owned()));
        }
        // A pod's agent works in the Slates volume its home holds for it (W10).
        if !hub.cfg.workspaces.enabled {
            return Err((StatusCode::CONFLICT, format!("an agent in a pod works in a Slates volume its home holds: {}", crate::config::WORKSPACES_OFF)));
        }
        Ask { isolation: None, ..ask.clone() }
    } else {
        ask.clone()
    };
    // The Agentfile it names is checked before anything is placed for it.
    let image = match ask.image.as_deref().map(str::trim).filter(|i| !i.is_empty()) {
        Some(asked) => Some(image_for(hub, &whose_agentfiles(by)?, kind, asked).await?),
        None => None,
    };
    // Isolated as asked, as its Agentfile makes it or as its parent is, its microVM sized as `on`
    // asks: what its placement asks and its spec carries to the machine that starts it alike (kiln
    // plan 01a1cd8e862e7169a074db3d5fa33f3d step 32).
    let isolation = start_isolation(hub, by.parent.as_ref(), &ask, image, on.as_deref())?;
    // A split's variant sizes its microVM itself (P7.1): what its placement asks and its microVM boots alike.
    let isolation = match (isolation, ask.size) {
        (Some(mut i), Some((cpus, mib))) => {
            if cpus > 0 {
                i.cpus = Some(kiln_ci::sched::state::Cpus::whole(u64::from(cpus)));
            }
            if let Some(bytes) = mib.checked_mul(1 << 20).filter(|b| *b > 0) {
                i.memory = Some(bytes);
            }
            Some(i)
        }
        (i, _) => i,
    };
    // Whose they are: the person who asked, whatever token they used; kiln's own starts are the
    // person they act for's. A person's own Agentfile is read as theirs before anything is placed.
    let person = by.asker.as_ref().and_then(person_of).or_else(|| by.opener.clone());
    let kept = kept_agentfile(hub, isolation.as_ref(), person.as_deref()).await.map_err(bad)?;
    // The stack it starts with given by name, its person's own, or its parent's where it names none (those its parent
    // was given by name: the ones applied on their own are matched again for it, below), read before anything is
    // placed; its secrets are opened once each machine it goes to is known to run it (below).
    let named: Vec<crate::agentenvs::Agentenv> = match &ask.agentenvs {
        Some(ids) => {
            let mut envs: Vec<crate::agentenvs::Agentenv> = Vec::with_capacity(ids.len());
            for id in ids.iter().map(|i| i.trim()) {
                if envs.iter().any(|e| e.id == id) {
                    return Err(crate::agentenvs::Refusal::BadVar(format!("`agentenvs` names {id} twice: a stack holds each once")).fail());
                }
                envs.push(chosen_env(hub, person.as_deref(), id).await?);
            }
            envs
        }
        None => match &by.parent {
            Some(p) => crate::agentenvs::of_session(hub, &p.id).await.map_err(|r| r.fail())?.into_iter().filter(|(_, auto)| !auto).map(|(e, _)| e).collect(),
            None => Vec::new(),
        },
    };
    // Its agent's volumes (P6.2), as the definition it starts from had them at its version then: the disk its
    // placement asks for them, and each given to its microVM as its harness starts ([`Spec::volumes`]).
    let volumes = match &ask.definition {
        Some(d) => crate::agentdefs::volumes::of(hub, d).await.map_err(|e| (StatusCode::CONFLICT, format!("its agent definition's volumes couldn't be read: {e}")))?,
        None => Vec::new(),
    };
    let disk = match crate::agentdefs::volumes::bytes(&volumes) {
        Some(0) => None,
        Some(bytes) => Some(bytes),
        None => return Err(bad("its agent's volumes' bounds together pass 2^64 bytes")),
    };
    // Its person's own on each machine, by their names there: what its placement finds of them on the machines it may
    // go to, and what its microVM is given.
    let given = ask.definition.as_ref().map(|d| crate::agentdefs::volumes::given(person.as_deref().unwrap_or_default(), &d.id, &volumes)).unwrap_or_default();
    // Its boundary is its own (the person's decision of 2026-11-23): a microVM where it asks for one, from its Agentfile
    // or as its parent is held, else its machine's host, wherever it's placed.
    let isolation = isolation.map(|i| Isolation { disk, ..i });
    let isolated = isolation.is_some();
    let redirect = RedirectPolicy {
        allowed: ask.cwd.as_deref().map(str::trim).is_none_or(str::is_empty),
        asker: by.asker.as_ref(),
    };
    let placed = place_agents(hub, by.parent.as_ref(), on.as_deref(), kind.id, count, (isolation.as_ref(), &given), (&ask.queued, redirect)).await?;
    static PARENT_STARTS:std::sync::LazyLock<crate::turn::Keyed<String,crate::turn::Gate>>=std::sync::LazyLock::new(crate::turn::Keyed::new);
    let admission=by.parent.as_ref().map(|p|PARENT_STARTS.of(&p.id));
    let _parent_turn=match &admission {Some(g)=>Some(g.turn().await),None=>None};
    let checked = async {
        let mut targets: Vec<&str> = placed.iter().map(|(t, _)| t.as_str()).collect();
        targets.dedup();
        for target in &targets {
            if let Some(asker) = &by.asker {
                may_run_on(asker, target, "start an agent there")?;
            }
            // An isolated agent's harness is its image's, in its microVM: what the machine has
            // installed isn't its (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 32).
            // Its environments given by name run there: its runner names feature `agentenv`, and a microVM takes no
            // `secret` variable.
            for e in &named {
                crate::agentenvs::resolve::runs_there(hub, e, target, isolated).map_err(|r| r.fail())?;
            }
            // Its agent's volumes are kept in a machine's microVM store alone (P6.2): never given to a harness on
            // its machine's host.
            if !isolated && !volumes.is_empty() {
                return Err((StatusCode::CONFLICT, format!("its agent's volumes are kept only for its sessions in microVMs, and on {target} it would run on the machine's host: start it isolated (`isolation`: `microvm`)")));
            }
            if !isolated && lacks(hub, target, kind).await {
                return Err(not_installed(hub, target, kind));
            }
            // An isolated agent's volume is served to its microVM, never mounted on the machine (W8): no host mount needed.
            if volume {
                workspaces_on(hub, target, WorkspaceUse::of(isolated)).await.map_err(|no| (StatusCode::CONFLICT, format!("an agent can't have a workspace of its own there: {no}")))?;
            }
            // Before anything starts, so its claims are let go: a fallback's pick is checked too.
            if isolated {
                isolation_on(hub, target).map_err(|no| (StatusCode::CONFLICT, no.to_string()))?;
            }
            if *target == "local" && !hub.cfg.terminal.enabled {
                return Err(refuse("terminals (and so agents) are off on the server: pick a runner with `on`"));
            }
        }
        match &by.parent {
            Some(p) => {
                let mut held = (None, None);
                for target in &targets {
                    held = hold(hub, p, &ask, target, new_slots).await?;
                }
                Ok::<_, Refused>((held.0, held.1, !p.no_bypass))
            }
            None => Ok((ask.mode.clone().filter(|m| !m.trim().is_empty()), ask.reach.clone().filter(|r| !r.trim().is_empty()), true)),
        }
    };
    let (mode, reach, allow_bypass) = match checked.await {
        Ok(c) => c,
        Err(e) => {
            let_go(hub, &placed).await;
            return Err(e);
        }
    };
    let target = placed.first().map_or_else(|| "local".to_owned(), |(t, _)| t.clone());
    // Whose they are: the person who asked, whatever token they used; kiln's own starts are the
    // person they act for's.
    let person = by.asker.as_ref().and_then(person_of).or_else(|| by.opener.clone());
    // Its stack on each machine it goes to (docs/agents.md, "Scopes, stacks, and applied on its own"): those given by
    // name, then its person's applied on their own whose scope matches what it is there (none on a runner that runs no
    // environment, none with a secret in a microVM), opened as one: each secret read from its person's own, marked used
    // and audited by name, for these sessions alone.
    let stacks = {
        let mut stacks: Vec<(String, Vec<crate::agentenvs::Link>, Option<super::agentenv::Resolved>)> = Vec::new();
        let definition = ask.definition.as_ref().map(|d| d.id.clone());
        for (t, _) in &placed {
            if stacks.iter().any(|(u, _, _)| u == t) {
                continue;
            }
            let given: Vec<String> = named.iter().map(|e| e.id.clone()).collect();
            let speaks = t.strip_prefix("agent:").is_none_or(|m| crate::agentenvs::resolve::speaks(hub, m));
            let autos = match person.as_deref().filter(|_| speaks) {
                Some(p) => {
                    let facts = crate::agentenvs::scope::at_start(hub, t, kind.id, definition.as_deref(), ask.model.as_deref(), mode.as_deref(), ask.effort.as_deref());
                    match crate::agentenvs::autos(hub, p, &facts, isolated, &given).await {
                        Ok(a) => a,
                        Err(r) => {
                            let_go(hub, &placed).await;
                            return Err(r.fail());
                        }
                    }
                }
                None => Vec::new(),
            };
            let links: Vec<crate::agentenvs::Link> = named.iter().map(|e| crate::agentenvs::Link::named(&e.id)).chain(autos.iter().map(|e| crate::agentenvs::Link { id: e.id.clone(), auto: true })).collect();
            let envs: Vec<crate::agentenvs::Agentenv> = named.iter().cloned().chain(autos).collect();
            match crate::agentenvs::resolve::open_stack(hub, &envs, isolated, &by.actor, "an agent's start").await {
                Ok(r) => stacks.push((t.clone(), links, r)),
                Err(r) => {
                    let_go(hub, &placed).await;
                    return Err(r.fail());
                }
            }
        }
        stacks
    };
    let stack_on = |t: &str| stacks.iter().find(|(u, _, _)| u == t);
    // Its folder: the one asked for, else its parent's where they share a machine, else home.
    let cwd = ask.cwd.clone().filter(|c| !c.trim().is_empty()).or_else(|| by.parent.as_ref().filter(|p| placed.iter().all(|(t, _)| same_machine(p, t))).map(|p| p.cwd.clone()).filter(|c| !c.is_empty()));
    let mut spec = Spec {
        start_request: ask.start_request.clone(),
        start_key: ask.start_key.clone(),
        kind: kind.id.to_owned(),
        cwd,
        model: ask.model.clone().filter(|m| !m.trim().is_empty()),
        mode,
        prompt: ask.prompt.clone().filter(|p| !p.trim().is_empty()),
        name: ask.name.clone().filter(|n| !n.trim().is_empty()),
        effort: ask.effort.clone().filter(|e| !e.trim().is_empty()),
        speed: ask.speed.clone(),
        shell: ask.shell.clone().filter(|s| !s.trim().is_empty()),
        allow_bypass,
        reach,
        parent: by.parent.as_ref().map(|p| p.id.clone()),
        plan_run: by.plan_run.clone(),
        helper: ask.helper.clone(),
        workspace,
        isolation: with_person(isolation.clone(), person.as_deref()),
        resume: resume.clone(),
        agentfile: kept.text,
        build_secrets: kept.secrets,
        // Its agent's volumes, its person's own on each machine (P6.2).
        volumes: given.clone(),
        // Whose its opening prompt is: its input admits it as theirs (step 35).
        opener: person.clone(),
        ..Spec::default()
    };
    tune(&mut spec);
    let what = if spec.subagent { format!("{} subagent", kind.name) } else { kind.name.to_owned() };
    // Each where it was placed, with its claim there (AUDIT M4); those placed alike open together.
    let mut infos = Vec::new();
    // Where each was placed, by its id: its stack is that machine's.
    let mut placed_on: Vec<(String, String)> = Vec::new();
    let mut failure = None;
    let mut at = 0;
    while let Some((t, claim)) = placed.get(at) {
        let n = if claim.is_none() { placed.iter().skip(at).take_while(|(u, c)| u == t && c.is_none()).count() } else { 1 };
        let agentenv = stack_on(t).and_then(|(_, _, r)| r.clone());
        let spec = Spec { claim: claim.clone(), agentenv, ..spec.clone() };
        // Under the caller's own ids where it named them, each placed batch its own in order.
        let ids = asked_ids.get(at..at.saturating_add(n)).unwrap_or_default();
        // In a pod: each its pod, its workspace held by the runner it was placed on; it opens there as its pod's runner
        // comes (`crate::k8s::agent::on_features`), so what's answered now is the session as it starts.
        if pod {
            match start_pods(hub, t, &spec, n, ids).await {
                Ok(i) => infos.extend(i),
                Err(e) => {
                    let_go(hub, placed.get(at..).unwrap_or_default()).await;
                    if infos.is_empty() {
                        return Err((StatusCode::CONFLICT, format!("{e:#}")));
                    }
                    failure = Some((StatusCode::CONFLICT, format!("{e:#}")));
                    break;
                }
            }
            at += n;
            continue;
        }
        match Box::pin(hub.harness.open_as(hub, t, spec, n, ids)).await {
            Ok(i) => {
                placed_on.extend(i.iter().map(|i| (i.id.clone(), t.clone())));
                infos.extend(i);
            }
            Err(e) => {
                if let Some(batch)=e.downcast_ref::<super::registry::StartSlots>() {
                    let mut slots=crate::api::started_slots(hub, &infos);
                    slots.extend(batch.0.iter().cloned());
                    for slot in &batch.0 {
                        if matches!(slot.get("outcome").and_then(|s|s.as_str()),Some("started"|"forwarded")) && let Ok(info)=serde_json::from_value::<Info>(slot.clone()) {
                            placed_on.push((info.id.clone(),t.clone())); infos.push(info);
                        }
                    }
                    at+=n;
                    slots.extend(asked_ids.iter().skip(at).map(|id|json!({"id":id,"outcome":"refused","why":"an earlier placement was incomplete"})));
                    let_go(hub,placed.get(at..).unwrap_or_default()).await;
                    let result=super::registry::StartSlots(slots);
                    failure=Some((result.status(),result.to_string()));
                    break;
                }
                let unknown = e.is::<super::registry::StartUnconfirmed>();
                let first_unused = if unknown { at + n } else { at };
                let_go(hub, placed.get(first_unused..).unwrap_or_default()).await;
                let status = if unknown { StatusCode::SERVICE_UNAVAILABLE } else { StatusCode::CONFLICT };
                if infos.is_empty() { return Err((status, format!("{e:#}"))); }
                failure = Some((status, format!("{e:#}")));
                break;
            }
        }
        at += n;
    }
    let stack_links: Vec<(String, Vec<crate::agentenvs::Link>)> = infos
        .iter()
        .filter_map(|i| {
            let links = placed_on.iter().find(|(s, _)| *s == i.id).and_then(|(_, t)| stack_on(t)).map(|(_, l, _)| l.as_slice()).unwrap_or_default();
            (!links.is_empty()).then(|| (i.id.clone(), links.to_vec()))
        })
        .collect();
    record_started_batch(hub, by, &ask, &infos, &stack_links, person.as_deref(), &what, &target).await;
    if let Some((status, why)) = failure {
        if why.starts_with("{\"slots\":"){return Err((status,why));}
        let confirmed = infos.iter().map(|i| i.id.as_str()).collect::<Vec<_>>().join(", ");
        return Err((status, format!("Already confirmed sessions {confirmed}. {why}")));
    }
    Ok(infos)
}

/// Atomically persist post-start lineage, definition, attention, confirm-turn, and audit metadata
/// for `infos` in ONE SQLite transaction (collapsing 6+ sequential commits), and avoid running
/// global `skills::sync` synchronously on the HTTP start path unless an enabled `Scope::Mine`
/// package applies to `by.opener` (since `Update::Open` already triggers async `skills::sync` for
/// `Scope::Repo` and `Scope::Agent`).
#[allow(clippy::too_many_arguments)]
async fn record_started_batch(
    hub: &Hub,
    by: &Starter,
    ask: &Ask,
    infos: &[Info],
    stack_links: &[(String, Vec<crate::agentenvs::Link>)],
    person: Option<&str>,
    what: &str,
    target: &str,
) {
    let has_prompt = ask.prompt.as_deref().is_some_and(|p| !p.trim().is_empty());
    for i in infos {
        // The stack it runs with, kept by its id: opened again whenever its harness starts again.
        if let Some((_, links)) = stack_links.iter().find(|(s, _)| *s == i.id)
            && !links.is_empty()
        {
            if let Err(r) = crate::agentenvs::set_stack(hub, &i.id, links, &by.actor).await {
                tracing::warn!(target: "kiln.agentenvs", session = %i.id, error = %r, "the environments an agent started with couldn't be kept: its harness starts again with its machine's user's");
            }
            crate::agentenvs::resolve::given(hub, &i.id, &i.target);
        }
        if has_prompt {
            super::wait::sent(&i.id, None);
        }
    }

    let now_ms = crate::util::now_ms();
    let now_unix = crate::util::now_unix();
    let attention_kind = if has_prompt { "message" } else { "command" };
    // A person's own start marks their attention on each (a message where it was told a task, a
    // command where not), computed once for the whole batch instead of per-session registry clones.
    let attention_batch: Option<(String, String, Vec<(String, String, String, String)>)> = if by.parent.is_none()
        && let Some(asker) = &by.asker
        && let Some(who) = super::attention::person(asker)
        && !infos.is_empty()
    {
        let visible = seen(hub, asker, hub.harness.list()).await;
        let visible_ids: std::collections::HashSet<&str> = visible.iter().map(|i| i.id.as_str()).collect();
        let candidates: Vec<String> = visible
            .iter()
            .filter(|i| i.helper.is_none() && !(i.subagent && i.parent.as_deref().is_some_and(|p| visible_ids.contains(p))))
            .map(|i| i.id.clone())
            .collect();
        let cand_set: std::collections::HashSet<&str> = candidates.iter().map(String::as_str).collect();
        let candidates_json = serde_json::to_string(&candidates).unwrap_or_else(|_| "[]".to_owned());
        let rows: Vec<(String, String, String, String)> = infos
            .iter()
            .map(|i| {
                let mut row = i.id.clone();
                let mut visited = std::collections::HashSet::new();
                while visited.insert(row.clone()) {
                    let Some(cur) = visible.iter().find(|v| v.id == row) else { break };
                    if !cur.subagent {
                        break;
                    }
                    let Some(p) = cur.parent.as_deref() else { break };
                    if !visible_ids.contains(p) {
                        break;
                    }
                    row = p.to_owned();
                }
                let key = if i.id == row { i.id.clone() } else { crate::util::derive_id(&["row-use", &i.id, attention_kind, &i.id]) };
                let choice_key = if cand_set.contains(row.as_str()) {
                    crate::util::derive_id(&["attention-choice", &who, &row, attention_kind, &key])
                } else {
                    String::new()
                };
                (i.id.clone(), row, key, choice_key)
            })
            .collect();
        Some((who, candidates_json, rows))
    } else {
        None
    };

    let parent_label = by.parent.as_ref().map_or_else(String::new, |p| format!(" for {} ({})", p.name, short(&p.id)));
    let audit_detail = format!("{} {what} on {target}{parent_label}", infos.len());
    let audit_row: Option<(String, Option<String>, String)> = if crate::audit::note(&by.actor, "agent.open", &audit_detail) {
        None
    } else {
        let (principal, on_behalf_of) = match by.actor.split_once(" for ").or_else(|| by.actor.split_once(" of ")) {
            Some((p, b)) => (p.to_owned(), Some(b.to_owned())),
            None => (by.actor.clone(), None),
        };
        Some((principal, on_behalf_of, audit_detail))
    };

    let session_targets: Vec<(String, String)> = infos.iter().map(|i| (i.id.clone(), i.target.clone())).collect();
    let opener = by.opener.clone();
    let effective_opener = match &opener {
        Some(o) => Some(o.clone()),
        None if !crate::authz::gate::has_users(hub).await => Some("owner".to_owned()),
        None => None,
    };
    let skill_sessions: Vec<crate::skills::At> = infos
        .iter()
        .map(|i| crate::skills::At {
            id: i.id.clone(),
            machine: super::wait::machine(&i.target).to_owned(),
            root: i.tree.clone().filter(|t| !t.is_empty()).unwrap_or_else(|| i.cwd.clone()),
            opener: effective_opener.clone(),
        })
        .collect();
    let person_owned = person.map(str::to_owned);
    let parent_id = by.parent.as_ref().map(|p| p.id.clone());
    let definition = ask.definition.as_ref().map(|d| (d.id.clone(), d.version));
    let has_def = definition.is_some();

    let batch_result = hub
        .store
        .call(move |c| {
            let tx = c.savepoint()?;
            let mut attention_inserted = false;
            {
                let mut kv = tx.prepare_cached("INSERT INTO kv (k, v) VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET v = excluded.v")?;
                let mut def_stmt = if definition.is_some() {
                    Some(tx.prepare_cached(
                        "INSERT INTO agent_def_sessions (session_id, agent_def_id, version, person, target, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
                         ON CONFLICT (session_id) DO UPDATE SET agent_def_id = excluded.agent_def_id, version = excluded.version, person = excluded.person, target = excluded.target, at = excluded.at",
                    )?)
                } else {
                    None
                };
                for (sid, starget) in &session_targets {
                    if let Some(o) = &opener {
                        kv.execute(rusqlite::params![crate::mcp::opener_key(sid), o])?;
                    }
                    if let Some(p) = &person_owned {
                        kv.execute(rusqlite::params![crate::mcp::opened_by_key(sid), p])?;
                    }
                    if let Some(p) = &parent_id {
                        kv.execute(rusqlite::params![parent_key(sid), p])?;
                    }
                    if let (Some(stmt), Some((def_id, def_ver))) = (def_stmt.as_mut(), &definition) {
                        stmt.execute(rusqlite::params![sid, def_id, def_ver, person_owned.as_deref().unwrap_or_default(), starget, now_ms])?;
                    }
                }
                if let Some((who, candidates_json, rows)) = &attention_batch {
                    let mut drop_confirms = if attention_kind == "message" {
                        Some(tx.prepare_cached("UPDATE confirms SET state = 'dropped', answered_at = ?3 WHERE agent = ?1 AND person = ?2 AND state IN ('asked', 'confirmed')")?)
                    } else {
                        None
                    };
                    let mut use_stmt = tx.prepare_cached("INSERT OR IGNORE INTO attention_uses(principal,agent,kind,key,at,edge) VALUES(?1,?2,?3,?4,?5,NULL)")?;
                    let mut choice_stmt = tx.prepare_cached("INSERT OR IGNORE INTO attention_choices(principal,key,at,chosen,candidates,source) VALUES(?1,?2,?3,?4,?5,'command')")?;
                    let turn_val = if attention_kind == "message" { Some(json!({"person": who, "at": now_ms}).to_string()) } else { None };
                    for (sid, row, key, choice_key) in rows {
                        if let (Some(tv), Some(dc)) = (&turn_val, drop_confirms.as_mut()) {
                            kv.execute(rusqlite::params![format!("chat/turn/{sid}"), tv])?;
                            dc.execute(rusqlite::params![sid, who, now_ms])?;
                        }
                        let inserted = use_stmt.execute(rusqlite::params![who, row, attention_kind, key, now_ms])? > 0;
                        if inserted {
                            attention_inserted = true;
                            if !choice_key.is_empty() {
                                choice_stmt.execute(rusqlite::params![who, choice_key, now_ms, row, candidates_json])?;
                            }
                        }
                    }
                }
            }
            if let Some((principal, on_behalf_of, detail)) = audit_row {
                tx.execute(
                    "INSERT INTO audit2 (ts, principal, on_behalf_of, token, scope, action, target, result, ip, detail) VALUES (?1, ?2, ?3, NULL, NULL, 'agent.open', NULL, 'ok', NULL, ?4)",
                    rusqlite::params![now_unix, principal, on_behalf_of, detail],
                )?;
            }
            let mut needs_skills_sync = false;
            if !skill_sessions.is_empty() {
                let mut q = tx.prepare_cached("SELECT body FROM skill_packages")?;
                let bodies = q.query_map([], |r| r.get::<_, String>(0))?;
                for body in bodies.flatten() {
                    if let Ok(pkg) = serde_json::from_str::<crate::skills::Installed>(&body)
                        && pkg.on
                        && skill_sessions.iter().any(|s| pkg.scope.applies(s))
                    {
                        needs_skills_sync = true;
                        break;
                    }
                }
            }
            tx.commit()?;
            Ok((needs_skills_sync, attention_inserted))
        })
        .await;

    let needs_skills_sync = match batch_result {
        Ok((needs, attention_inserted)) => {
            if attention_inserted {
                super::attention::notify_recorded();
            }
            if has_def {
                for i in infos {
                    hub.harness.limits.tell(&i.id);
                }
            }
            needs
        }
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "post-start metadata batch write failed");
            false
        }
    };
    // Skip global `skills::sync` on the synchronous HTTP start path when zero enabled skill
    // packages apply to any started session (including single-user `"owner"` Scope::Mine and
    // Scope::Repo). When any skill DOES apply (e.g. Antigravity `standing(&folder)` or Claude
    // `--plugin-dir`), run `skills::sync` cleanly so initial boot never misses applicable skills.
    if needs_skills_sync {
        crate::api::boxed(|| crate::skills::sync(hub)).await;
    }
}

/// An agent's id as lists shorten it.
pub fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

/// What a parent's live children are, for ending it (`agents.stop` with `children`, and the
/// console's End).
pub fn children_brief(hub: &Hub, id: &str) -> Value {
    let all = hub.harness.list();
    json!(live_descendants(&all, id).iter().filter(|i| i.helper.is_none()).map(|i| json!({"id": i.id, "name": i.name, "kind": i.kind, "status": i.status, "parent": i.parent})).collect::<Vec<_>>())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-11-13 (after t3code): an agent placed by what it needs skips a machine where kiln knows
    /// its harness is signed out, or the account it uses there is at its limit (the usage counted
    /// wherever that account's sessions run); a machine kiln knows nothing of stays.
    #[test]
    fn an_agent_isnt_placed_where_its_harness_is_signed_out_or_its_account_is_at_its_limit() {
        use super::super::model::Limit;
        use crate::accounts::Account;
        let now = 1_000;
        let at_limit = Limit { id: "five_hour".into(), status: Some("rejected".into()), ..Limit::default() };
        let half = Limit { id: "five_hour".into(), used_percent: Some(50.0), ..Limit::default() };
        let session = |target: &str, account: &str, limit: &Limit, created_at: i64| Info { kind: "claude".into(), target: target.into(), account: Some(account.into()), limits: vec![limit.clone()], created_at, ..Info::default() };
        assert_eq!(not_ready("claude", "agent:a", None, &[], now), None, "nothing known: no reason");
        let out = Account { kind: "claude".into(), signed_in: Some(false), ..Account::default() };
        assert!(not_ready("claude", "agent:a", Some(&out), &[], now).is_some_and(|w| w.contains("isn't signed in")));
        // Its newest session there uses an account now at its limit, as a session elsewhere says.
        let full = [session("agent:a", "claude:max:h1", &half, 1), session("agent:b", "claude:max:h1", &at_limit, 2)];
        assert!(not_ready("claude", "agent:a", None, &full, now).is_some_and(|w| w.contains("at its limit")));
        assert_eq!(not_ready("codex", "agent:a", None, &full, now), None, "another harness's sessions say nothing of its account");
        let roomy = [session("agent:a", "claude:max:h2", &half, 1)];
        assert_eq!(not_ready("claude", "agent:a", None, &roomy, now), None, "an account with room");
    }

    /// Step 18: an isolated agent's person is whoever asked for it, else its parent's; an agent that
    /// isn't isolated gets no isolation.
    #[test]
    fn step18_an_isolated_agents_person_is_its_askers_else_its_parents() {
        let parents = Isolation { person: Some("user:u1".into()), ..Isolation::microvm() };
        assert_eq!(with_person(Some(parents.clone()), Some("user:u2")).and_then(|i| i.person).as_deref(), Some("user:u2"));
        assert_eq!(with_person(Some(parents), None).and_then(|i| i.person).as_deref(), Some("user:u1"));
        assert_eq!(with_person(Some(Isolation::microvm()), None).map(|i| i.person), Some(None));
        assert_eq!(with_person(None, Some("user:u2")), None);
    }

    /// kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 32: an agent is isolated as asked, an isolated agent's agents are
    /// isolated whatever they ask (its own image with them), and one asked as a process under it is refused.
    #[test]
    fn step32_an_isolated_agents_agents_are_isolated() -> Result<(), String> {
        let host = Info { id: "host-1".into(), ..Info::default() };
        let imaged = Isolation { image: Some("harness-claude".into()), ..Isolation::microvm() };
        let vm = Info { id: "vm-1".into(), isolation: Some(imaged.clone()), ..Info::default() };
        assert_eq!(isolation_for(None, None, None)?, None);
        assert_eq!(isolation_for(Some("none"), None, Some(&host))?, None);
        assert_eq!(isolation_for(Some("microvm"), None, None)?, Some(Isolation::microvm()));
        assert_eq!(isolation_for(None, None, Some(&vm))?, Some(imaged.clone()));
        assert_eq!(isolation_for(Some(" microvm "), None, Some(&vm))?, Some(imaged));
        assert!(isolation_for(Some("none"), None, Some(&vm)).is_err(), "a process under an isolated agent is refused");
        assert!(isolation_for(Some("pod-of-my-own"), None, None).is_err(), "an isolation kiln doesn't know is refused");
        assert_eq!(isolation_for(Some("container"), None, None), Err("there is no container engine".to_owned()), "a container, typed (the person's decision of 2026-11-23)");
        Ok(())
    }

    /// kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 35: an Agentfile named makes a microVM made from
    /// it, asked as one or not; an isolated agent's agent takes its parent's unless it names its own;
    /// naming one with `isolation` "none" is refused. Dropping the image (`held` alone) fails the first
    /// two; letting `none` through with an image fails the last.
    #[test]
    fn step35_an_agentfile_named_makes_its_microvm() -> Result<(), String> {
        let mine = || Some("agentfile:0123456789abcdef0123456789abcdef".to_owned());
        let made = |image: &str| Some(Isolation { image: Some(image.to_owned()), ..Isolation::microvm() });
        assert_eq!(isolation_for(None, mine(), None)?, made("agentfile:0123456789abcdef0123456789abcdef"), "naming one isolates it");
        assert_eq!(isolation_for(Some("microvm"), Some("harness-codex".into()), None)?, made("harness-codex"));
        let vm = Info { id: "vm-1".into(), isolation: made("harness-claude"), ..Info::default() };
        assert_eq!(isolation_for(None, None, Some(&vm))?, made("harness-claude"), "its parent's, unnamed");
        assert_eq!(isolation_for(None, mine(), Some(&vm))?, made("agentfile:0123456789abcdef0123456789abcdef"), "its own, named");
        assert!(isolation_for(Some("none"), mine(), None).is_err_and(|e| e.contains("`image` can't go with")), "a process from an Agentfile is refused");
        Ok(())
    }

    /// Step 17: a person's own Agentfile is read for an isolated start as theirs alone: its text at its
    /// latest version for its owner; refused to another person, to the server's owner (who reaches
    /// everyone's Agentfiles, but starts no agent from another's) and to a start that acts for no
    /// person. Kiln's own, and starts that aren't isolated, read nothing.
    #[test]
    fn s17_a_persons_agentfile_is_read_for_its_owner_alone() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            const V1: &str = "FROM ubuntu:24.04\nAGENT main FROM ./agent\nCMD [\"claude\"]\n";
            const V2: &str = "FROM ubuntu:24.04\nAGENT main FROM ./agent\nAGENT helper FROM ./helper\nCMD [\"claude\"]\n";
            let hub = crate::hub::tests::scratch_hub().await?;
            let blobs = hub.blobs.blobs.as_ref();
            let ada = crate::agentfiles::Who { person: "user:u-ada".into(), all: false };
            let kept = crate::agentfiles::create(&hub, blobs, &ada, "mine", V1, "user:u-ada").await?;
            let id = kept.agentfile.id;
            crate::agentfiles::update(&hub, blobs, &ada, &id, crate::agentfiles::Patch { name: None, text: Some(V2.into()) }, None, "user:u-ada").await?;
            let named = Isolation { image: Some(format!(" agentfile:{id} ")), ..Isolation::microvm() };
            assert_eq!(kept_agentfile(&hub, Some(&named), Some("user:u-ada")).await.map(|k| k.text), Ok(Some(V2.to_owned())), "its latest version");
            for other in ["user:u-bo", "owner"] {
                let refused = kept_agentfile(&hub, Some(&named), Some(other)).await.err().unwrap_or_default();
                assert_eq!(refused, format!("agentfile:{id} names no Agentfile of yours"), "{other}");
            }
            assert!(kept_agentfile(&hub, Some(&named), None).await.is_err(), "a start that acts for no person");
            let gone = Isolation { image: Some(format!("agentfile:{}", crate::util::new_id())), ..Isolation::microvm() };
            assert!(kept_agentfile(&hub, Some(&gone), Some("user:u-ada")).await.is_err(), "one there isn't");
            let kilns = Isolation { image: Some("harness-claude".into()), ..Isolation::microvm() };
            for isolation in [Some(&kilns), Some(&Isolation::microvm()), None] {
                assert_eq!(kept_agentfile(&hub, isolation, Some("user:u-ada")).await.map(|k| (k.text, k.secrets)), Ok((None, Vec::new())));
            }
            Ok(())
        })
    }

    /// The person's decision of 2026-11-23 (sessions choose their engine; step 32's placement): a session that asks for a
    /// microVM goes only to a runner whose facts say it can run microVMs now, and one on its machine's host goes to any.
    /// Do place one of each among a runner that can, one that can't and says why, one from before isolation facts, one
    /// that hasn't said, one kiln doesn't know, and the server itself; then the microVM one on each of the others alone,
    /// and on two of them. Expect the microVM one kept to the runner that can and the host one kept to all of them; each
    /// other refusing the microVM one alone, typed (409, `<runner> can't run microVMs: <why>`, in its own words where it
    /// gives them, a [`NoMicrovm`]), and two that can't each saying its own.
    #[test]
    fn a_microvm_session_goes_only_where_its_runner_can_run_microvms_and_a_host_one_anywhere() -> anyhow::Result<()> {
        use kiln_ci::facts::{Isolation as Facts, RunnerFacts};
        crate::rt::block_on(async move {
            let hub = crate::hub::tests::scratch_hub().await?;
            let why = "cannot open /dev/kvm: permission denied";
            let said = |name: &str, isolation: Option<Facts>| crate::hub::AgentLive { facts: Some(Box::new(RunnerFacts { isolation, ..RunnerFacts::default() })), ..crate::hub::tests::live_runner(name, "linux", "x86_64") };
            hub.put_agent(said("vm-box", Some(Facts { available: true, hypervisor: Some("KVM".into()), ..Facts::default() })));
            hub.put_agent(said("plain", Some(Facts { available: false, why_not: Some(why.into()), ..Facts::default() })));
            hub.put_agent(said("older", None));
            hub.put_agent(crate::hub::tests::live_runner("quiet", "linux", "x86_64"));
            let all = || ["agent:nowhere", "agent:older", "agent:plain", "agent:quiet", "agent:vm-box", "local"].map(str::to_owned).to_vec();
            assert_eq!(able(&hub, all(), true).map_err(|e| e.1), Ok(vec!["agent:vm-box".to_owned()]), "a microVM's only where its runner can run them");
            assert_eq!(able(&hub, all(), false).map_err(|e| e.1), Ok(all()), "one on its host anywhere, whatever each can do");
            assert_eq!(isolation_on(&hub, "agent:vm-box"), Ok(()));
            let alone = |target: &str| able(&hub, vec![target.to_owned()], true).err();
            assert_eq!(alone("agent:plain"), Some((StatusCode::CONFLICT, format!("plain can't run microVMs: {why}"))), "in its own words");
            assert_eq!(isolation_on(&hub, "agent:plain"), Err(NoMicrovm { machine: "plain".into(), why: why.into() }), "typed");
            assert_eq!(alone("agent:older"), Some((StatusCode::CONFLICT, format!("older can't run microVMs: {}", crate::harness::engine::NOT_SAID))));
            for target in ["agent:quiet", "agent:nowhere", "local"] {
                let refused = alone(target);
                anyhow::ensure!(refused.as_ref().is_some_and(|(code, w)| *code == StatusCode::CONFLICT && w.contains(" can't run microVMs: ")), "{target}: {refused:?}");
            }
            let both = able(&hub, vec!["agent:plain".to_owned(), "agent:older".to_owned()], true).err().map(|e| e.1).unwrap_or_default();
            anyhow::ensure!(both.contains(&format!("plain can't run microVMs: {why}")) && both.contains("older can't run microVMs"), "each one's why: {both}");
            Ok(())
        })
    }

    /// The person's decision of 2026-11-23, by each way a session starts: one that asks for a microVM, on a runner that
    /// can't run them, is refused before anything is placed or starts, typed: by `agents.start` naming the runner (409, in
    /// its words) and by a start naming its machine (the console's, `POST /api/harness/sessions`: a [`NoMicrovm`], which
    /// it answers 409). Nothing starts.
    #[test]
    fn a_microvm_session_is_refused_typed_by_every_start_on_a_runner_that_cant_run_microvms() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let hub = crate::hub::tests::scratch_hub_with(|c| c.terminal.enabled = true).await?;
            let why = "this runner has no hypervisor it can use";
            let facts = kiln_ci::facts::RunnerFacts { isolation: Some(kiln_ci::facts::Isolation { available: false, why_not: Some(why.into()), ..Default::default() }), ..Default::default() };
            hub.put_agent(crate::hub::AgentLive { facts: Some(Box::new(facts)), ..crate::hub::tests::live_runner("plain", "linux", "x86_64") });
            let kinds = super::super::kinds::offered()
                .into_iter()
                .map(|mut k| {
                    k.available = k.id == "claude";
                    k
                })
                .collect::<Vec<_>>();
            hub.harness.set_kinds("agent:plain", kinds);
            let person = Starter { actor: "admin".into(), ..Starter::default() };
            let ask = Ask { kind: "claude".into(), on: Some("plain".into()), isolation: Some("microvm".into()), ..Ask::default() };
            assert_eq!(start(&hub, &person, ask).await.err(), Some((StatusCode::CONFLICT, format!("plain can't run microVMs: {why}"))), "agents.start");
            let spec = Spec { kind: "claude".into(), isolation: Some(Isolation::microvm()), ..Spec::default() };
            let e = hub.harness.open_as(&hub, "agent:plain", spec, 1, &[]).await.err().ok_or_else(|| anyhow::anyhow!("a microVM's start went where none runs"))?;
            anyhow::ensure!(e.downcast_ref::<NoMicrovm>() == Some(&NoMicrovm { machine: "plain".into(), why: why.into() }), "a start naming its machine: {e:#}");
            anyhow::ensure!(hub.harness.list().is_empty(), "nothing started");
            Ok(())
        })
    }

    /// UI goal 88, kiln goal part 01a1f1249c5e75b5bc82c9eb011550f4 (docs/agentic.md W8 on Linux KVM and Windows WHP): an
    /// isolated agent's volume is served to its microVM by Slates and never mounted on its machine, so a runner that lacks
    /// only a host mount gives an isolated agent a volume of its own: a Windows WHP host without WinFsp (as jupiter is), a
    /// Linux KVM host without `fusermount3` or `/dev/fuse`, and each other host mount's lack alike; an agent on that
    /// runner's host is refused one there, naming what it lacks. Do ask on a scratch hub, of runners lacking each host
    /// mount, keeping no workspaces, naming no lack, older than workspaces, silent, and lacking nothing, for a workspace
    /// served to a microVM and one mounted on the host; then decide a start's use as `harness_open` does, by the boundary
    /// the registry will give it (`Registry::isolation_for`), on a runner that can run microVMs, without WinFsp. Expect a
    /// served one given wherever all a runner lacks is a host mount, and every other answer as before: a mounted one
    /// refused there, typed, in the runner's own words; both refused, typed, where a runner keeps no workspaces, names no
    /// lack, is older than workspaces or hasn't said; both given where it lacks nothing. A start there that names a
    /// microVM is served its volume; one that asks nothing of its boundary, and a conversation taken up, run on its host
    /// (the person's decision of 2026-11-23: the engine is each session's), and are refused one for want of WinFsp.
    #[test]
    fn w8_an_isolated_agents_volume_needs_no_host_mount_so_a_runner_without_winfsp_or_fuse_serves_one() -> anyhow::Result<()> {
        use crate::workspace::slates::WorkspaceMissing as Lacks;
        use kiln_ci::facts::{RunnerFacts, Workspaces};
        crate::rt::block_on(async move {
            let hub = crate::hub::tests::scratch_hub_with(|c| c.workspaces.enabled = true).await?;
            // Runner `name` on `os`, as process `peer`: new enough for workspaces where `capable`, its facts `facts`.
            let join = |peer: crate::instances::PeerId, name: &str, os: &str, capable: bool, facts: Option<RunnerFacts>| {
                let hello = crate::proto::Hello { protocol: crate::proto::VERSION, name: name.into(), labels: vec![], slots: 1, hostname: name.into(), os: os.into(), arch: "x86_64".into(), version: "test".into(), ephemeral: false, dedicated_job: None, running: vec![], terminal: true };
                hub.instances.update(|i| {
                    i.join(peer, name, hello.clone(), 1);
                    i.set_build(peer, "test".into(), if capable { crate::proto::CAP_WORKSPACE } else { 0 });
                });
                hub.put_agent(crate::hub::AgentLive { facts: facts.map(Box::new), ..crate::hub::tests::live_runner(name, os, "x86_64") });
            };
            let lacking = |missing: Option<Lacks>, why: &str| RunnerFacts { workspaces: Some(Workspaces { available: false, slates: Some("slates ce9b6905e".into()), why_not: Some(why.into()), missing, ..Workspaces::default() }), ..RunnerFacts::default() };
            // Each host mount's lack, as kiln types what Slates' library says it lacks (`workspace::slates::missing_of`).
            let host_mounts = [
                (1, "whp", "windows", Lacks::WinFsp, "WinFsp isn't installed (winfsp.dev)"),
                (2, "kvm", "linux", Lacks::Fusermount3, "fusermount3 isn't on the PATH (the OS's fuse3 package ships it)"),
                (3, "kvm-dev", "linux", Lacks::FuseDevice, "/dev/fuse isn't this user's to read and write"),
                (4, "bsd", "freebsd", Lacks::MountNfs, "mount_nfs isn't on the PATH"),
                (5, "drives", "windows", Lacks::Mount, "WinFsp's driver may not make a drive on this machine"),
            ];
            for (peer, name, os, lacks, why) in host_mounts {
                join(peer, name, os, true, Some(lacking(Some(lacks), why)));
                let target = format!("agent:{name}");
                assert_eq!(workspaces_on(&hub, &target, WorkspaceUse::Served).await, Ok(()), "{name}: a volume served to a microVM needs no host mount");
                assert_eq!(workspaces_on(&hub, &target, WorkspaceUse::Mounted).await, Err(NoWorkspace { missing: lacks, said: why.into() }), "{name}: one mounted on its host does");
            }
            // What a served volume needs besides is refused as before, both ways.
            join(10, "keeps-none", "linux", true, Some(lacking(Some(Lacks::Workspaces), "this kiln keeps no workspaces")));
            join(11, "unnamed", "linux", true, Some(lacking(None, "Slates isn't installed on this machine")));
            join(12, "older", "windows", false, Some(lacking(Some(Lacks::WinFsp), "WinFsp isn't installed (winfsp.dev)")));
            join(13, "silent", "linux", true, None);
            for (name, lacks) in [("keeps-none", Lacks::Workspaces), ("unnamed", Lacks::Unnamed), ("older", Lacks::KilnUpgrade), ("silent", Lacks::Facts)] {
                for used in [WorkspaceUse::Served, WorkspaceUse::Mounted] {
                    let refused = workspaces_on(&hub, &format!("agent:{name}"), used).await;
                    anyhow::ensure!(refused.as_ref().is_err_and(|no| no.missing == lacks), "{name}, {used:?}: {refused:?}");
                }
            }
            let whole = RunnerFacts { workspaces: Some(Workspaces { available: true, slates: Some("slates ce9b6905e".into()), mount: Some("nfs".into()), ..Workspaces::default() }), ..RunnerFacts::default() };
            join(14, "mac", "macos", true, Some(whole));
            for used in [WorkspaceUse::Served, WorkspaceUse::Mounted] {
                assert_eq!(workspaces_on(&hub, "agent:mac", used).await, Ok(()), "{used:?}: a runner lacking nothing gives both");
            }
            // A runner that can run microVMs, without WinFsp (a WHP host, as jupiter is): a start's use decided as
            // `harness_open` decides it, by the boundary the registry will give it, which is the start's own (the person's
            // decision of 2026-11-23).
            let isolation = kiln_ci::facts::Isolation { available: true, hypervisor: Some("WHP".into()), ..kiln_ci::facts::Isolation::default() };
            let whp = RunnerFacts { isolation: Some(isolation), virt: kiln_ci::facts::Virt { microvm: true, ..kiln_ci::facts::Virt::default() }, ..lacking(Some(Lacks::WinFsp), "WinFsp isn't installed (winfsp.dev)") };
            join(20, "jupiter", "windows", true, Some(whp));
            let used = |spec: &Spec| WorkspaceUse::of(hub.harness.isolation_for(spec).is_some());
            let asked_nothing = Spec { kind: "claude".into(), ..Spec::default() };
            let named = Spec { isolation: Some(Isolation::microvm()), ..asked_nothing.clone() };
            let taken_up = Spec { resume: Some("0e5c9a3b-2c1d-4e8f-9a7b-6c5d4e3f2a1b".into()), ..asked_nothing.clone() };
            assert_eq!(used(&named), WorkspaceUse::Served, "a start naming a microVM runs in a microVM of its own there");
            assert_eq!(workspaces_on(&hub, "agent:jupiter", used(&named)).await, Ok(()), "a start naming a microVM is served its volume");
            for (what, spec) in [("asking nothing of its boundary", &asked_nothing), ("taking a conversation up", &taken_up)] {
                assert_eq!(used(spec), WorkspaceUse::Mounted, "a start {what} runs on its host");
                let refused = workspaces_on(&hub, "agent:jupiter", used(spec)).await;
                anyhow::ensure!(refused.as_ref().is_err_and(|no| no.missing == Lacks::WinFsp), "a start {what} there: {refused:?}");
            }
            Ok(())
        })
    }

    /// The person's ruling, 2026-11-21: Slates workspaces are an option kiln's owner enables (`[workspaces] enabled`, off
    /// by default). Do ask, on a scratch hub with them off, of a runner lacking nothing and of the server itself, for a
    /// workspace mounted on the host and one served to a microVM. Expect each refused, typed as a kiln keeping no
    /// workspaces, saying how to turn them on.
    #[test]
    fn w2_with_workspaces_off_no_machine_gives_a_volume_and_says_how_to_turn_them_on() -> anyhow::Result<()> {
        use kiln_ci::facts::{RunnerFacts, Workspaces};
        crate::rt::block_on(async move {
            let hub = crate::hub::tests::scratch_hub().await?;
            anyhow::ensure!(!hub.cfg.workspaces.enabled, "off by default");
            let whole = RunnerFacts { workspaces: Some(Workspaces { available: true, slates: Some("slates ce9b6905e".into()), mount: Some("fuse".into()), ..Workspaces::default() }), ..RunnerFacts::default() };
            hub.put_agent(crate::hub::AgentLive { facts: Some(Box::new(whole)), ..crate::hub::tests::live_runner("linux", "linux", "x86_64") });
            for target in ["agent:linux", "local"] {
                for used in [WorkspaceUse::Mounted, WorkspaceUse::Served] {
                    let refused = workspaces_on(&hub, target, used).await;
                    anyhow::ensure!(
                        refused.as_ref().is_err_and(|no| no.missing == crate::workspace::slates::WorkspaceMissing::Workspaces && no.said.contains("`[workspaces] enabled = true`")),
                        "{target} {used:?}: {refused:?}"
                    );
                }
            }
            Ok(())
        })
    }

    /// kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 32: an isolated agent's placement asks its
    /// microVM's own vCPUs and memory (as `on` sizes it, else as its isolation, its parent's, has
    /// it) of runners that start microVMs, in place of what it would ask for a process, its other
    /// needs kept; a host agent's asks what its start asks, as before. Unsized, it asks no room, and
    /// is charged what it's measured using.
    #[test]
    fn step32_an_isolated_agents_placement_asks_its_microvms_own_size() -> Result<(), String> {
        use kiln_ci::sched::needs::{Needs, parse};
        use kiln_ci::sched::state::Cpus;
        const GIB: u64 = 1 << 30;
        let vm = Isolation { image: Some("harness-claude".into()), cpus: Some(Cpus::whole(2)), memory: Some(4 * GIB), ..Isolation::microvm() };
        assert_eq!(sized(vm.clone(), &parse("cpus=1,mem=2g")?.request), Isolation { cpus: Some(Cpus::whole(1)), memory: Some(2 * GIB), ..vm.clone() });
        assert_eq!(sized(vm.clone(), &parse("linux/amd64,+gpu")?.request), vm, "nothing asked of its size: as it was");
        assert_eq!(sized(Isolation::microvm(), &parse("mem=8g")?.request), Isolation { memory: Some(8 * GIB), ..Isolation::microvm() });
        let host = session_needs(parse("cpus=8,+gpu")?, None, 0)?;
        assert_eq!((host.request.cpu, host.requires.clone()), (Cpus::whole(8), vec!["label gpu".to_owned()]), "a process's: as asked");
        let isolated = session_needs(parse("cpus=8,mem=32g,linux/amd64")?, Some(&vm), 0)?;
        assert_eq!((isolated.request.cpu, isolated.request.mem), (Cpus::whole(2), 4 * GIB), "its microVM's, never a process's");
        assert_eq!(isolated.requires, ["os == linux", "arch == x86_64", "virt.microvm"], "its other needs kept, and a runner that starts microVMs");
        let bare = session_needs(Needs::default(), Some(&Isolation::microvm()), 0)?;
        assert_eq!((bare.request.cpu, bare.request.mem, bare.requires), (Cpus::ZERO, 0, vec!["virt.microvm".to_owned()]));
        Ok(())
    }

    /// P6.2: an agent's volumes are asked of its machine's disk, past what its start asks of it, so
    /// it's placed only where the disk has room for them; an agent with none asks none. What they hold
    /// already on every machine it may go to is asked no more (ROOT's decision on Hex's P6.2 question):
    /// the disk counts it as used, so only what they may still grow by is asked, and none of it where
    /// they hold their bounds whole.
    #[test]
    fn p6_2_an_agents_volumes_are_asked_of_its_machines_disk() -> Result<(), String> {
        use kiln_ci::sched::needs::Needs;
        const GIB: u64 = 1 << 30;
        let vm = Isolation { disk: Some(10 * GIB), ..Isolation::microvm() };
        assert_eq!(session_needs(Needs::default(), Some(&vm), 0)?.request.disk, 10 * GIB, "its volumes' bounds");
        let mut asked = Needs::default();
        asked.request.disk = 5 * GIB;
        assert_eq!(session_needs(asked.clone(), Some(&vm), 0)?.request.disk, 15 * GIB, "past the disk its start asks");
        assert_eq!(session_needs(Needs::default(), Some(&vm), 4 * GIB)?.request.disk, 6 * GIB, "less what they hold already");
        assert_eq!(session_needs(asked.clone(), Some(&vm), 4 * GIB)?.request.disk, 11 * GIB, "past the disk its start asks, less what they hold");
        assert_eq!(session_needs(Needs::default(), Some(&vm), 10 * GIB)?.request.disk, 0, "holding their bounds whole, they grow no more");
        assert_eq!(session_needs(Needs::default(), Some(&Isolation::microvm()), 0)?.request.disk, 0, "no volumes, no disk");
        assert!(session_needs(asked, Some(&Isolation { disk: Some(u64::MAX), ..Isolation::microvm() }), 0).is_err(), "never wrapped");
        Ok(())
    }

    /// Step 32: an isolated agent is placed by kiln's balancer or not at all. Where none of the
    /// runners that could hold it places agents (none here does), it's refused, never picked as a
    /// process's start would be: by `agents.start`, and by a start that names its machine (the
    /// console's, `POST /api/harness/sessions`), alike. Nothing starts.
    #[test]
    fn step32_an_isolated_agent_is_placed_by_the_balancer_or_not_at_all() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let hub = crate::hub::tests::scratch_hub_with(|c| c.terminal.enabled = true).await?;
            // It can run microVMs.
            let facts = kiln_ci::facts::RunnerFacts { isolation: Some(kiln_ci::facts::Isolation { available: true, ..Default::default() }), virt: kiln_ci::facts::Virt { microvm: true, ..Default::default() }, ..Default::default() };
            hub.put_agent(crate::hub::AgentLive { facts: Some(Box::new(facts)), ..crate::hub::tests::live_runner("vm-box", "linux", "x86_64") });
            let kinds = super::super::kinds::offered()
                .into_iter()
                .map(|mut k| {
                    k.available = k.id == "claude";
                    k
                })
                .collect::<Vec<_>>();
            hub.harness.set_kinds("agent:vm-box", kinds);
            let person = Starter { actor: "admin".into(), ..Starter::default() };
            let ask = Ask { kind: "claude".into(), on: Some("vm-box".into()), isolation: Some("microvm".into()), ..Ask::default() };
            let why = start(&hub, &person, ask).await.err().map(|(_, w)| w).unwrap_or_default();
            anyhow::ensure!(why.contains("placed only by kiln's balancer"), "agents.start: {why}");
            let spec = Spec { kind: "claude".into(), isolation: Some(Isolation::microvm()), ..Spec::default() };
            let why = hub.harness.open_as(&hub, "agent:vm-box", spec, 1, &[]).await.err().map(|e| format!("{e:#}")).unwrap_or_default();
            anyhow::ensure!(why.contains("placed only by kiln's balancer"), "a start naming its machine: {why}");
            anyhow::ensure!(hub.harness.list().is_empty(), "nothing started");
            Ok(())
        })
    }

    /// W10: a session in a pod is answered as it starts, before its pod's runner opens it: under its id, its harness and
    /// folder, its target its pod's runner, starting.
    #[test]
    fn w10_a_session_in_a_pod_is_answered_as_it_starts_its_target_its_pods_runner() {
        let spec = Spec { kind: "claude".into(), cwd: Some("/src/kiln".into()), ..Spec::default() };
        let i = pod_info("01a1f7", "kiln-agent-01a1f7", &spec);
        assert_eq!((i.id.as_str(), i.kind.as_str(), i.name.as_str(), i.target.as_str(), i.cwd.as_str()), ("01a1f7", "claude", "claude", "agent:kiln-agent-01a1f7", "/src/kiln"));
        assert_eq!(i.status, crate::harness::model::Status::Starting);
    }

    /// Kiln plan 01a1dd2e…, P2.4 (on Hex's P2.2): a session that asks for a microVM is kept to runners that can run them
    /// whose Hex node lists the class its image VMs run as, as each runner said of its node. Do place one among a runner
    /// whose node lists it, one whose node lists none (Shards' check of its host said no), and one that says nothing of
    /// its node; then on the second alone. Expect the first and the last kept; the second alone refused, named, in Hex's
    /// words. Written, not run (the person's rule of 2026-11-16).
    #[test]
    fn p2_4_a_microvm_start_is_kept_to_runners_whose_hex_node_lists_the_image_class() -> anyhow::Result<()> {
        use kiln_ci::facts::NodeImageClass;
        crate::rt::block_on(async move {
            let hub = crate::hub::tests::scratch_hub().await?;
            let runner = |name: &str, class: Option<NodeImageClass>| {
                let facts = kiln_ci::facts::RunnerFacts { isolation: Some(kiln_ci::facts::Isolation { available: true, image_class: class, ..Default::default() }), virt: kiln_ci::facts::Virt { microvm: true, ..Default::default() }, ..Default::default() };
                crate::hub::AgentLive { facts: Some(Box::new(facts)), ..crate::hub::tests::live_runner(name, "linux", "x86_64") }
            };
            let why = "Shards image VMs on linux: cannot open /dev/kvm: permission denied";
            hub.put_agent(runner("listed", Some(NodeImageClass::Listed)));
            hub.put_agent(runner("unlisted", Some(NodeImageClass::Unlisted { why: why.to_owned() })));
            hub.put_agent(runner("unsaid", None));
            let all = ["agent:listed", "agent:unlisted", "agent:unsaid"].map(str::to_owned).to_vec();
            assert_eq!(able(&hub, all, true).map_err(|e| e.1), Ok(vec!["agent:listed".to_owned(), "agent:unsaid".to_owned()]));
            let refused = able(&hub, vec!["agent:unlisted".to_owned()], true).err();
            anyhow::ensure!(refused.as_ref().is_some_and(|(code, w)| *code == StatusCode::CONFLICT && w.contains("unlisted's Hex node lists no `shards-image` class") && w.contains(why)), "{refused:?}");
            Ok(())
        })
    }

    /// How far `caller` reached `id` before goal 10 (plan 01a1a87b2dae step 2) gave the callers who
    /// see every session their answer without asking the store: what `access` must still answer.
    async fn access_before(hub: &Hub, caller: &crate::authz::Caller, id: &str) -> Access {
        let mine = match caller.agent.as_deref() {
            Some(me) => crate::mcp::acts_for(hub, me).await,
            None => None,
        };
        let theirs = crate::mcp::whose(hub, id).await;
        let line = if caller.agent.as_deref().is_some_and(|me| me != id) { hub.harness.lineage_of(id) } else { Vec::new() };
        access_of(caller, manages(caller), &line, id, mine.as_deref(), theirs.as_deref())
    }

    /// Goal 10, plan 01a1a87b2dae step 2: on every (caller, session), `access` decides as it did
    /// before; it asks the store nothing for a caller who sees every session (the owner, a manager)
    /// and still does for every other: an agent on its own line, its child's, another's, one unknown;
    /// people on theirs and another's; a manager denied it, a manager's token narrower than its role,
    /// an owner's token with a grant of its own.
    #[test]
    fn g10_s2_access_decides_as_before_and_asks_the_store_only_where_it_must() -> anyhow::Result<()> {
        use crate::authz::gate::{Caller, Kind as By, Rights};
        use crate::authz::{Grant, Scope};
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            let there = super::super::registry::Location::Machine("box".into());
            // a and its child c are u1's; b is the owner's; zz is no session at all.
            for (id, parent) in [("a", None), ("c", Some("a")), ("b", None)] {
                let info = Info { id: id.into(), kind: "claude".into(), parent: parent.map(str::to_owned), ..Info::default() };
                hub.harness.ingest(&there, id, super::super::core::Update::Open { info: Box::new(info), since: None }).await;
            }
            for (id, whose) in [("a", "user:u1"), ("c", "user:u1"), ("b", "owner")] {
                hub.store.kv_set(crate::mcp::opener_key(id), whose.into()).await?;
            }
            let grant = |what: &str, deny: bool| Grant { what: what.into(), scope: Scope::Server, deny };
            let rights = |grants: Vec<Grant>| Some(Rights { grants, custom: std::collections::HashMap::new() });
            let person = |name: &str, user: &str| {
                let mut c = Caller::with(By::User, name, rights(vec![grant("runs.read", false)]), None);
                c.user = Some(user.into());
                c
            };
            let agent = |me: &str| {
                let mut c = Caller::with(By::Agent, &format!("agent:{me}"), None, None);
                c.agent = Some(me.into());
                c.user = Some("u1".into());
                c
            };
            let callers = [
                ("the owner", Caller::owner(), true),
                ("a manager", Caller::with(By::User, "user:m", rights(vec![grant("agents.manage", false)]), None), true),
                ("a manager denied it", Caller::with(By::User, "user:m", rights(vec![grant("agents.manage", false), grant("agents.manage", true)]), None), false),
                ("a manager's narrower token", Caller::with(By::Pat, "pat:m", rights(vec![grant("agents.manage", false)]), rights(vec![grant("runs.read", false)])), false),
                ("an owner's token with a grant of its own", Caller::with(By::Pat, "pat:o", None, rights(vec![grant("runs.read", false)])), false),
                ("u1", person("user:u1", "u1"), false),
                ("u2", person("user:u2", "u2"), false),
                ("agent a", agent("a"), false),
                ("agent c", agent("c"), false),
                ("agent b", agent("b"), false),
            ];
            for (who, caller, sees_every) in &callers {
                assert_eq!(sees_all(caller), *sees_every, "{who}");
                for id in ["a", "c", "b", "zz"] {
                    let asked = hub.store.asked();
                    let now = access(&hub, caller, id).await;
                    let asked_it = hub.store.asked() > asked;
                    assert_eq!(now, access_before(&hub, caller, id).await, "{who} on {id}");
                    if *sees_every {
                        assert!(!asked_it, "{who} on {id}: the store asked");
                        assert_eq!(now, Access::Act, "{who} on {id}");
                    }
                }
            }
            // An agent acts on its own line, and not on another's or on none.
            assert_eq!(access(&hub, &agent("a"), "c").await, Access::Act, "its child");
            assert!(access(&hub, &agent("c"), "zz").await < Access::Act, "no session");
            Ok(())
        })
    }

    #[test]
    fn every_harness_s_modes_stand_in_one_order() {
        assert!(Level::Plan < Level::Ask && Level::Ask < Level::AcceptEdits && Level::AcceptEdits < Level::Auto && Level::Auto < Level::Bypass);
        assert_eq!(level("claude", "plan"), Some(Level::Plan));
        assert_eq!(level("claude", "default"), Some(Level::Ask));
        assert_eq!(level("claude", ""), Some(Level::Ask), "Claude Code's own default asks");
        assert_eq!(level("claude", "dontAsk"), Some(Level::Ask));
        assert_eq!(level("claude", "acceptEdits"), Some(Level::AcceptEdits));
        assert_eq!(level("claude", "auto"), Some(Level::Auto));
        assert_eq!(level("claude", "bypassPermissions"), Some(Level::Bypass));
        assert_eq!(level("codex", "read-only"), Some(Level::Plan));
        assert_eq!(level("codex", "untrusted"), Some(Level::Ask));
        assert_eq!(level("codex", ""), Some(Level::Auto), "Codex's own default works in its sandbox unasked");
        assert_eq!(level("codex", "full-access"), Some(Level::Bypass));
        assert_eq!(level("antigravity", "plan"), Some(Level::Plan));
        assert_eq!(level("antigravity", "default"), Some(Level::Ask));
        assert_eq!(level("antigravity", "accept-edits"), Some(Level::AcceptEdits));
        assert_eq!(level("antigravity", ""), Some(Level::Ask), "Antigravity's own default asks");
        assert_eq!(level("antigravity", "kiln-bypass"), Some(Level::Bypass));
        assert_eq!(level("antigravity", "auto"), Some(Level::Auto), "the Auto mode agy acp offers where agy has it");
        assert_eq!(level("gemini", "kiln-ask"), Some(Level::Ask));
        assert_eq!(level("gemini", "kiln-bypass"), Some(Level::Bypass));
        assert_eq!(level("gemini", "yolo"), Some(Level::Bypass));
        assert_eq!(level("gemini", "autoEdit"), Some(Level::AcceptEdits));
        assert_eq!(level("opencode", "plan"), Some(Level::Plan));
        assert_eq!(level("opencode", "build"), Some(Level::Auto));
        assert_eq!(level("claude", "turbo"), None);
        assert_eq!(level("nonsense", "plan"), None);
    }

    #[test]
    fn a_child_gets_no_more_than_its_parent() {
        // Asked for bypass under a parent that asks: refused, saying what it may have.
        let e = child_mode("claude", Some("bypassPermissions"), Level::Ask, true).err().unwrap_or_default();
        assert!(e.contains("bypassPermissions is bypass, above its own ask") && e.contains("default"), "{e}");
        assert!(child_mode("codex", Some("full-access"), Level::Ask, true).is_err());
        assert!(child_mode("codex", Some("auto"), Level::AcceptEdits, true).is_err(), "Codex's auto is above accept edits");
        // Within it: as asked.
        assert_eq!(child_mode("claude", Some("plan"), Level::Ask, true), Ok(Some("plan".to_owned())));
        assert_eq!(child_mode("claude", Some("acceptEdits"), Level::Auto, true), Ok(Some("acceptEdits".to_owned())));
        // Bypass under bypass needs the parent's own allow_bypass.
        assert_eq!(child_mode("claude", Some("bypassPermissions"), Level::Bypass, true), Ok(Some("bypassPermissions".to_owned())));
        assert!(child_mode("claude", Some("bypassPermissions"), Level::Bypass, false).is_err());
        // Nothing asked: the harness's default when it's within, else the most that is.
        assert_eq!(child_mode("claude", None, Level::Ask, true), Ok(Some("default".to_owned())));
        assert_eq!(child_mode("claude", None, Level::Plan, true), Ok(Some("plan".to_owned())));
        assert_eq!(child_mode("codex", None, Level::Ask, true), Ok(Some("untrusted".to_owned())));
        assert_eq!(child_mode("codex", None, Level::Plan, true), Ok(Some("read-only".to_owned())));
        assert_eq!(child_mode("codex", None, Level::Bypass, true), Ok(Some("auto".to_owned())), "its default, not the most it could have");
        assert_eq!(child_mode("antigravity", None, Level::Ask, true), Ok(Some("default".to_owned())));
        assert_eq!(child_mode("antigravity", None, Level::Plan, true), Ok(Some("plan".to_owned())), "its modes are known before it starts, as Devin's and Cursor's are");
        // An ACP agent below ask has nothing kiln knows to start it in.
        assert!(child_mode("gemini", None, Level::Plan, true).is_err());
        assert_eq!(child_mode("gemini", None, Level::Ask, true), Ok(None));
        // Unknown modes and modes a harness doesn't have are refused, never let through.
        assert!(child_mode("claude", Some("turbo"), Level::Bypass, true).is_err());
        assert!(child_mode("codex", Some("acceptEdits"), Level::Bypass, true).is_err(), "Codex has no acceptEdits");
    }

    #[test]
    fn devin_children_keep_native_modes_within_their_parents_permissions() {
        assert_eq!(level("devin", ""), Some(Level::AcceptEdits));
        for (mode, l) in [("plan", Level::Plan), ("ask", Level::Ask), ("accept-edits", Level::AcceptEdits), ("smart", Level::Auto), ("bypass", Level::Bypass)] {
            assert_eq!(level("devin", mode), Some(l));
            assert_eq!(child_mode("devin", Some(mode), l, true), Ok(Some(mode.to_owned())));
        }
        assert_eq!(child_mode("devin", None, Level::Plan, false), Ok(Some("plan".into())));
        assert_eq!(child_mode("devin", None, Level::Ask, false), Ok(Some("ask".into())));
        assert_eq!(child_mode("devin", None, Level::AcceptEdits, false), Ok(Some("accept-edits".into())));
        assert_eq!(child_mode("devin", None, Level::Bypass, true), Ok(Some("accept-edits".into())));
        assert!(child_mode("devin", Some("accept-edits"), Level::Ask, true).is_err());
        assert!(child_mode("devin", Some("smart"), Level::AcceptEdits, true).is_err());
        assert!(child_mode("devin", Some("bypass"), Level::Auto, true).is_err());
        assert!(child_mode("devin", Some("bypass"), Level::Bypass, false).is_err());
        for unknown in ["kiln-ask", "kiln-bypass", "auto", "code", "readonly"] {
            assert_eq!(level("devin", unknown), None);
            assert!(child_mode("devin", Some(unknown), Level::Bypass, true).is_err());
        }
    }

    fn info(id: &str, parent: Option<&str>, status: Status) -> Info {
        Info { id: id.into(), parent: parent.map(str::to_owned), status, ..Info::default() }
    }

    /// A goal's or plan step's subagent goes where and as its agent does (its harness, machine,
    /// model, effort, speed, mode and Subagents setting), whatever kiln could pick: an agent at max
    /// effort and fast hands its steps to subagents at max effort and fast, on its own machine. What
    /// a plan run says for a step stays (another machine, another harness, another model); in
    /// another harness its parent's model, effort, mode and speed aren't its; a mode kiln can't place
    /// is left to the harness (within its parent's).
    #[test]
    fn a_subagent_goes_where_and_as_its_agent_does() {
        let parent = Info { kind: "devin".into(), target: "agent:studio".into(), model: "opus-medium".into(), mode: "bypass".into(), launched: Some(Level::Bypass), max_subagents: Some(3), ..info("main", None, Status::Running) };
        let state = super::super::model::State { model: "opus-medium".into(), mode: "bypass".into(), effort: "max".into(), speed: "fast".into(), ..Default::default() };
        let (ask, speed, most) = as_its_parent(Ask { name: Some("Step 2: API".into()), ..Ask::default() }, &parent, Some(&state));
        assert_eq!((ask.kind.as_str(), ask.on.as_deref(), ask.model.as_deref(), ask.effort.as_deref(), ask.mode.as_deref(), ask.count), ("devin", Some("agent:studio"), Some("opus-medium"), Some("max"), Some("bypass"), Some(1)));
        assert_eq!((speed.as_deref(), most, ask.name.as_deref()), (Some("fast"), Some(3), Some("Step 2: API")));
        // Standard speed is its parent's too, and the Subagents setting its live state holds.
        let standard = super::super::model::State { speed: String::new(), max_subagents: Some(2), ..state.clone() };
        let (_, speed, most) = as_its_parent(Ask::default(), &Info { max_subagents: None, ..parent.clone() }, Some(&standard));
        assert_eq!((speed.as_deref(), most), (Some(""), Some(2)));
        // What the run says for a step stays.
        let asked = Ask { kind: "devin".into(), on: Some("linux/amd64".into()), model: Some("swe-1".into()), effort: Some("low".into()), mode: Some("ask".into()), ..Ask::default() };
        let (ask, ..) = as_its_parent(asked, &parent, Some(&state));
        assert_eq!((ask.on.as_deref(), ask.model.as_deref(), ask.effort.as_deref(), ask.mode.as_deref()), (Some("linux/amd64"), Some("swe-1"), Some("low"), Some("ask")));
        // Another harness: its parent's machine, nothing of its parent's harness.
        let (ask, speed, _) = as_its_parent(Ask { kind: "claude".into(), ..Ask::default() }, &parent, Some(&state));
        assert_eq!((ask.on.as_deref(), ask.model, ask.effort, ask.mode, speed), (Some("agent:studio"), None, None, None, None));
        // On the server itself; its live state not read yet: its info's model and mode.
        let (ask, speed, _) = as_its_parent(Ask::default(), &Info { target: String::new(), ..parent.clone() }, None);
        assert_eq!((ask.on.as_deref(), ask.model.as_deref(), ask.mode.as_deref(), ask.effort, speed), (Some("local"), Some("opus-medium"), Some("bypass"), None, None));
        // A mode kiln can't place isn't handed on: its harness's default within its parent's.
        let odd = Info { mode: "turbo".into(), ..parent.clone() };
        let (ask, ..) = as_its_parent(Ask::default(), &odd, Some(&super::super::model::State { mode: "turbo".into(), ..state.clone() }));
        assert_eq!(ask.mode, None);
        // Nor one above what its launcher let it do, though it works in it now (the person's rule, 2026-11-18: an agent
        // never raises its own permission, nor through its subagents): its harness's default within its grant.
        let raised = Info { launched: Some(Level::AcceptEdits), ..parent.clone() };
        let (ask, ..) = as_its_parent(Ask::default(), &raised, Some(&state));
        assert_eq!(ask.mode, None, "a parent granted accept edits, working in bypass, hands on no bypass");
        let (ask, ..) = as_its_parent(Ask::default(), &raised, Some(&super::super::model::State { mode: "accept-edits".into(), ..state }));
        assert_eq!(ask.mode.as_deref(), Some("accept-edits"), "its granted mode it hands on");
    }

    /// What a subagent is given of its agent's controls: its session settings (a select, a toggle,
    /// words) as they are now; not actions, not a prompt's, not kiln's own, not one left unset.
    #[test]
    fn a_subagent_is_given_its_agent_s_session_settings_alone() {
        let meta = json!({"controls": [
            {"id": "approval_policy", "kind": "select"}, {"id": "web_search", "kind": "toggle"}, {"id": "notes", "kind": "text"},
            {"id": "compact", "kind": "action"}, {"id": "rewind", "kind": "select", "scope": "turn"}, {"id": "rename", "kind": "text"}, {"id": "unset", "kind": "toggle"},
        ]});
        let mut state = super::super::model::State::default();
        for (id, v) in [("approval_policy", json!("on-request")), ("web_search", json!(true)), ("notes", json!("terse")), ("compact", json!("x")), ("rewind", json!("e1")), ("rename", json!("Main")), ("unset", Value::Null), ("unlisted", json!(1))] {
            state.control_values.insert(id.to_owned(), v);
        }
        let got = settings_of(Some(&meta), &state);
        assert_eq!(Value::Object(got), json!({"approval_policy": "on-request", "web_search": true, "notes": "terse"}));
        assert!(settings_of(None, &state).is_empty(), "with no controls listed, nothing");
    }

    #[test]
    fn descendants_are_followed_down_the_chain() {
        let all = vec![info("a", None, Status::Idle), info("b", Some("a"), Status::Running), info("c", Some("b"), Status::Idle), info("d", Some("a"), Status::Exited), info("e", Some("d"), Status::Running), info("x", None, Status::Idle)];
        assert!(descends(&all, "c", "a") && descends(&all, "b", "a") && descends(&all, "e", "a"));
        assert!(!descends(&all, "a", "a") && !descends(&all, "x", "a") && !descends(&all, "a", "c"));
        let live: Vec<String> = live_descendants(&all, "a").into_iter().map(|i| i.id).collect();
        assert!(live.contains(&"b".to_owned()) && live.contains(&"c".to_owned()) && live.contains(&"e".to_owned()));
        assert!(!live.contains(&"d".to_owned()), "an ended child isn't live (its own children are)");
        assert!(live_descendants(&all, "x").is_empty());
        assert_eq!(descendants(&all, "a").len(), 4, "ended ones too, for ending them with their parent");
    }

    #[test]
    fn a_pause_holds_the_subagents_kiln_started_under_it_and_theirs_not_agents_it_started_beside_it() {
        let sub = |id: &str, parent: &str, status: Status| Info { subagent: true, ..info(id, Some(parent), status) };
        let all = vec![info("lead", None, Status::Idle), sub("s1", "lead", Status::Running), sub("s1a", "s1", Status::Running), sub("s2", "lead", Status::Exited), info("own", Some("lead"), Status::Running), sub("under-own", "own", Status::Running)];
        let mut under = subagents_under(&all, "lead");
        under.sort();
        assert_eq!(under, ["s1", "s1a", "s2"], "an agent it started as one of its own (not a subagent) isn't under its pause, nor what that started");
        assert_eq!(subagents_under(&all, "s1"), ["s1a"]);
        assert!(subagents_under(&all, "s1a").is_empty());
    }

    #[test]
    fn a_session_s_perms_are_its_parent_s_at_most_and_narrow_the_subagents_under_it() {
        use super::super::model::{Grant, Perms};
        let sub = |id: &str, parent: &str, perms: Option<Perms>| Info { subagent: true, perms, ..info(id, Some(parent), Status::Running) };
        let lead = Info { perms: Some(Perms { run: Grant::Ask, ..Perms::default() }), ..info("lead", None, Status::Idle) };
        let all = vec![lead, sub("s1", "lead", None), sub("s1a", "s1", Some(Perms { web: Grant::Off, ..Perms::default() })), sub("s2", "lead", None)];
        let sent = perms_down(&all, "s1", Some(&Perms { edit: Grant::Off, ..Perms::default() }));
        let by = |id: &str| sent.iter().find(|(x, _)| x == id).and_then(|(_, p)| p.clone());
        // Its own, held to its parent's Ask on run.
        assert_eq!(by("s1"), Some(Perms { edit: Grant::Off, run: Grant::Ask, ..Perms::default() }));
        // Under it: its own Off on web kept, and its new parent's narrowing on top.
        assert_eq!(by("s1a"), Some(Perms { edit: Grant::Off, run: Grant::Ask, web: Grant::Off, ..Perms::default() }));
        assert!(by("s2").is_none() && sent.len() == 2, "a sibling isn't touched");
        // Cleared, it's its parent's.
        assert_eq!(perms_down(&all, "s1", None).first().and_then(|(_, p)| p.clone()), Some(Perms { run: Grant::Ask, ..Perms::default() }));
    }

    /// docs/agentic.md P2 (Ada's decisions 4 and 6, 2026-10-24): one pool of subagents at work per
    /// agent, whatever each does. An agent it started holds a place while it works, waits on a
    /// person, or is held to a goal still to go (between turns too); idle with its work done (a met
    /// step's agent kept for review), or ended, it holds none. Its harness's own hold one while they
    /// go. The most is its own Subagents setting; with none there's no most at all, unless kiln's
    /// config sets `[agents] max_children`, which holds it when lower.
    #[test]
    fn p2_one_pool_of_subagents_at_work_and_no_setting_is_no_limit() {
        let held = ["pool-between".to_owned()];
        let child = |id: &str, status: Status| info(id, Some("p"), status);
        for (id, status) in [("pool-working", Status::Running), ("pool-starting", Status::Starting), ("pool-asks", Status::Waiting), ("pool-between", Status::Idle)] {
            assert!(in_pool(&child(id, status), &held), "{id}");
        }
        assert!(!in_pool(&child("pool-done", Status::Idle), &held), "idle, its work done");
        assert!(!in_pool(&child("pool-between", Status::Exited), &held), "ended, though its stack still holds the goal");
        let sub = |status: &str| super::super::session::SubagentBrief { id: status.into(), tool_id: None, description: String::new(), status: status.into(), parent_task: None, started: 0, ended: None, last_tool: None, pausable: false, paused_at: None, perms: None };
        let parent = Info { subagents: ["running", "pending", "paused", "completed", "failed"].into_iter().map(sub).collect(), ..info("p", None, Status::Running) };
        assert_eq!(own_at_work(&parent), 3, "its harness's own still going");
        assert_eq!(most(None, None), (None, None), "no setting: no limit at all");
        assert_eq!(most(Some(3), None), (Some(3), Some(3)));
        assert_eq!(most(Some(3), Some(24)), (Some(3), Some(3)));
        assert_eq!(most(Some(30), Some(24)), (Some(24), None), "kiln's config, set lower, holds it");
        assert_eq!(most(None, Some(24)), (Some(24), None));
        // What hands work out side by side: none ever as deep as agents may go, or at a limit of 0
        // (its work its own), else the room left, which comes back as those at work finish.
        assert_eq!(room_in(false, None, 7), Room::Any);
        assert_eq!(room_in(false, Some(3), 1), Room::Left(2));
        assert_eq!(room_in(false, Some(3), 5), Room::Left(0), "full: until one finishes");
        assert_eq!(room_in(false, Some(0), 0), Room::Never);
        assert_eq!(room_in(true, None, 0), Room::Never);
        assert_eq!((Room::Never.more(), Room::Any.more(), Room::Left(2).more()), (0, usize::MAX, 2));
    }

    /// The agents held to a goal still to go on a goal stack that runs, as the store has them: not
    /// one whose stack is paused, one whose goals are all over, nor one with no stack.
    #[test]
    fn p2_agents_held_to_goals_are_read_from_their_stacks() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            hub.store
                .call(|c| {
                    for (agent, state, status) in [("on", "running", "active"), ("next", "running", "pending"), ("held", "paused", "pending"), ("over", "running", "met")] {
                        c.execute("INSERT INTO goal_stacks (agent, state, created_at, updated_at) VALUES (?1, ?2, 0, 0)", rusqlite::params![agent, state])?;
                        c.execute("INSERT INTO goal_items (id, agent, pos, text, status) VALUES (?1, ?1, 0, 'a goal', ?2)", rusqlite::params![agent, status])?;
                    }
                    Ok(())
                })
                .await?;
            let mut held = on_goals(&hub, ["on", "next", "held", "over", "none"].map(str::to_owned).to_vec()).await;
            held.sort();
            anyhow::ensure!(held == ["next", "on"], "{held:?}");
            anyhow::ensure!(on_goals(&hub, Vec::new()).await.is_empty());
            Ok(())
        })
    }

    #[test]
    fn an_agent_never_starts_on_a_machine_kiln_knows_lacks_its_harness() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub_with(|c| c.terminal.enabled = true).await?;
            let offering = |ids: &[&str]| {
                super::super::kinds::offered()
                    .into_iter()
                    .map(|mut k| {
                        k.available = ids.contains(&k.id.as_str());
                        k
                    })
                    .collect::<Vec<_>>()
            };
            for (name, os, arch) in [("box", "linux", "x86_64"), ("studio", "macos", "aarch64"), ("new", "linux", "x86_64")] {
                hub.put_agent(crate::hub::tests::live_runner(name, os, arch));
            }
            hub.harness.set_kinds("local", offering(&["claude"]));
            hub.harness.set_kinds("agent:box", offering(&["claude", "devin"]));
            hub.harness.set_kinds("agent:studio", offering(&["claude"]));
            let person = Starter { actor: "admin".into(), ..Starter::default() };
            let ask = |kind: &str, on: Option<&str>| Ask { kind: kind.into(), on: on.map(str::to_owned), ..Ask::default() };
            for on in ["studio", "agent:studio"] {
                let (code, why) = start(&hub, &person, ask("devin", Some(on))).await.err().ok_or_else(|| anyhow::anyhow!("started on {on}"))?;
                anyhow::ensure!(code == StatusCode::CONFLICT && why == "Devin isn't installed on studio: pick a machine that has it with `on`: box", "{on}: {why}");
            }
            let parent = Info { id: "p".into(), kind: "claude".into(), target: "agent:studio".into(), mode: "bypassPermissions".into(), ..Info::default() };
            let child = Starter { parent: Some(parent), actor: "agent:p".into(), ..Starter::default() };
            let why = start(&hub, &child, ask("devin", None)).await.err().map(|(_, w)| w).unwrap_or_default();
            anyhow::ensure!(why == "Devin isn't installed on studio: pick a machine that has it with `on`: box", "{why}");
            for on in ["local", "server"] {
                let why = start(&hub, &person, ask("amp", Some(on))).await.err().map(|(_, w)| w).unwrap_or_default();
                anyhow::ensure!(why == "Amp isn't installed on the kiln server (`local`), nor on any other connected machine", "{on}: {why}");
            }
            anyhow::ensure!(!hub.harness.lacks("agent:new", "devin") && !hub.harness.lacks("agent:box", "devin") && hub.harness.lacks("agent:box", "codex"));
            hub.harness.set_test_program("/nonexistent/kiln-test-no-harness");
            anyhow::ensure!(!hub.harness.lacks("agent:studio", "devin"), "tests' sessions run no harness, whatever the machine has");
            Ok(())
        })
    }

    /// Kiln plan 01a1cd8e862e7169a074db3d5fa33f3d ("Every kiln harness in Shards microVMs"), as Macs holding microVMs ran it
    /// on 2026-11-20: the start form offers, on a runner that can run microVMs, every harness kiln ships an Agentfile for,
    /// installed on its host or not (a start there may ask for a microVM made from it), and on a runner that can't, or
    /// one that hasn't said, only what its host has.
    #[test]
    fn a_runner_holding_microvms_offers_every_harness_kiln_ships_an_agentfile_for() -> anyhow::Result<()> {
        use kiln_ci::facts::RunnerFacts;
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            let installed = ["claude", "codex"];
            let offering = || {
                super::super::kinds::offered()
                    .into_iter()
                    .map(|mut k| {
                        k.available = installed.contains(&k.id.as_str());
                        k
                    })
                    .collect::<Vec<_>>()
            };
            let facts = |can: bool| RunnerFacts {
                isolation: Some(kiln_ci::facts::Isolation { available: can, hypervisor: Some("Hypervisor.framework".into()), why_not: (!can).then(|| "no hypervisor".to_owned()), ..kiln_ci::facts::Isolation::default() }),
                virt: kiln_ci::facts::Virt { microvm: can, ..kiln_ci::facts::Virt::default() },
                ..RunnerFacts::default()
            };
            for (name, facts) in [("mbp", Some(facts(true))), ("studio", Some(facts(false))), ("silent", None)] {
                hub.put_agent(crate::hub::AgentLive { facts: facts.map(Box::new), ..crate::hub::tests::live_runner(name, "macos", "aarch64") });
                hub.harness.set_kinds(&format!("agent:{name}"), offering());
            }
            hub.harness.set_kinds("local", offering());
            let all = startable_kinds(&hub);
            let offered = |target: &str| -> Vec<String> { all.get(target).into_iter().flatten().filter(|k| k.available).map(|k| k.id.clone()).collect() };
            let shipped: Vec<&str> = crate::agentfiles::builtin::ALL.iter().map(|b| b.harness).collect();
            for harness in ["codex", "antigravity", "pi", "devin", "cursor"] {
                anyhow::ensure!(shipped.contains(&harness), "kiln ships no Agentfile for {harness}");
            }
            let microvm = offered("agent:mbp");
            for harness in &shipped {
                anyhow::ensure!(microvm.iter().any(|k| k == harness), "a runner holding microVMs didn't offer {harness}: {microvm:?}");
            }
            for target in ["agent:studio", "agent:silent", "local"] {
                anyhow::ensure!(offered(target) == installed, "{target} offered {:?}, not what its host has", offered(target));
            }
            anyhow::ensure!(hub.harness.kinds().get("agent:mbp").is_some_and(|ks| ks.iter().filter(|k| k.available).count() == installed.len()), "what the runner said it has installed changed");
            Ok(())
        })
    }

    /// docs/machines.md: a runner kiln knows by its machine id is picked by its label as by its id.
    #[test]
    fn a_runner_known_by_its_machine_id_is_picked_by_the_name_people_see() -> anyhow::Result<()> {
        crate::rt::block_on(async move {
            let hub = crate::hub::tests::scratch_hub_with(|c| c.terminal.enabled = true).await?;
            let id = "5f2a9c3e0b1d4e6f8a7c9b0d1e2f3a4b";
            let mut laptop = crate::hub::tests::live_runner(id, "macos", "aarch64");
            laptop.label = Some("adas-macbook-pro-3.local".into());
            hub.put_agent(laptop);
            let there = format!("agent:{id}");
            for on in ["adas-macbook-pro-3.local", id] {
                anyhow::ensure!(pick(&hub, Some(on), "claude", None).ok().as_ref() == Some(&there), "{on}");
            }
            anyhow::ensure!(pick(&hub, Some("adas-macbook-pro.local"), "claude", None).is_err(), "another machine's name");
            Ok(())
        })
    }

    /// docs/agents.md, "Whose agents": who sees and who acts on which agent session.
    #[test]
    fn whose_agents_a_caller_reaches() {
        use crate::authz::Caller;
        use crate::authz::gate::{Kind, Rights};
        let info = |id: &str, parent: Option<&str>| Info { id: id.into(), parent: parent.map(str::to_owned), ..Default::default() };
        // `a` was opened by user u1; `a1` is its child; `b` was opened by user u2.
        let all = vec![info("a", None), info("a1", Some("a")), info("b", None)];
        let person = |user: &str| {
            let mut c = Caller::with(Kind::User, &format!("user:{user}"), Some(Rights::default()), None);
            c.user = Some(user.to_owned());
            c
        };
        let agent = |session: &str, user: &str| {
            let mut c = person(user);
            c.kind = Kind::Agent;
            c.agent = Some(session.to_owned());
            c
        };
        let (u1, u2) = (Some("user:u1"), Some("user:u2"));

        // The owner, and a person with agents.manage, act on every agent.
        assert_eq!(access_of(&Caller::owner(), false, &all, "b", None, u2), Access::Act);
        assert_eq!(access_of(&person("u3"), true, &all, "b", None, u2), Access::Act);
        // A person acts on the agents that act for them, their children included, and no other.
        assert_eq!(access_of(&person("u1"), false, &all, "a", None, u1), Access::Act);
        assert_eq!(access_of(&person("u1"), false, &all, "a1", None, u1), Access::Act);
        assert_eq!(access_of(&person("u1"), false, &all, "b", None, u2), Access::None);
        // A session kiln can't say whom it acts for: the owner and managers only.
        assert_eq!(access_of(&person("u1"), false, &all, "b", None, None), Access::None);
        assert_eq!(access_of(&Caller::owner(), false, &all, "b", None, None), Access::Act);
        assert_eq!(access_of(&person("u1"), true, &all, "b", None, None), Access::Act);
        // The owner's own tokens are the owner's, narrowed or not.
        let narrowed = Caller::with(Kind::Pat, "pat:t1", None, Some(Rights::default()));
        assert_eq!(access_of(&narrowed, false, &all, "a", None, Some("owner")), Access::Act);
        assert_eq!(access_of(&narrowed, false, &all, "b", None, u2), Access::None);
        // A job reaches no agent.
        let job = Caller::with(Kind::Job, "job:leg", Some(Rights::default()), None);
        assert_eq!(access_of(&job, false, &all, "a", None, Some("owner")), Access::None);
        // An agent acts on itself and its descendants, sees the other agents of its person, and
        // reaches no one else's, whatever its person may do.
        assert_eq!(access_of(&agent("a", "u1"), false, &all, "a", u1, u1), Access::Act);
        assert_eq!(access_of(&agent("a", "u1"), false, &all, "a1", u1, u1), Access::Act);
        assert_eq!(access_of(&agent("a1", "u1"), false, &all, "a", u1, u1), Access::See, "a child doesn't steer its parent");
        assert_eq!(access_of(&agent("a", "u1"), true, &all, "b", u1, u2), Access::None, "a manager's agent reaches only its own and its person's");
        assert_eq!(access_of(&agent("a", "u1"), false, &all, "b", u1, None), Access::None);
    }

    /// RT-Fix-2 (#7): headroom redirection MUST respect all caller `on` constraints (`+gpu`, etc.)
    /// and never redirect outside the validated `runners` candidate set.
    #[test]
    fn rt2_redirect_host_target_respects_on_gpu_constraint_and_only_redirects_within_eligible_candidates() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            let claude_only = || {
                super::super::kinds::offered()
                    .into_iter()
                    .map(|mut k| {
                        k.available = k.id == "claude";
                        k
                    })
                    .collect::<Vec<_>>()
            };
            let gpu = || kiln_ci::facts::Gpu {
                vendor: "nvidia".into(),
                model: "H100".into(),
                memory: 80 << 30,
                memory_used: Some(0),
                busy_per_mille: Some(0),
                ..Default::default()
            };

            // 1. Two Linux/x86_64 runners: `r1` has GPU + is headroom-alarmed; `r2` is calm with NO GPU.
            crate::hub::tests::join_runner(&hub, 1, "r1", crate::proto::CAP_HEADROOM);
            crate::hub::tests::join_runner(&hub, 2, "r2", crate::proto::CAP_HEADROOM);
            let mut r1 = crate::hub::tests::live_runner("r1", "linux", "x86_64");
            r1.facts = Some(Box::new(kiln_ci::facts::RunnerFacts {
                os: "linux".into(),
                arch: "x86_64".into(),
                cpu: kiln_ci::facts::Cpu { cores: 16, threads: 16, ..Default::default() },
                mem: kiln_ci::facts::Mem { total: 64 << 30, ..Default::default() },
                gpus: vec![gpu()],
                ..Default::default()
            }));
            let mut r2 = crate::hub::tests::live_runner("r2", "linux", "x86_64");
            r2.facts = Some(Box::new(kiln_ci::facts::RunnerFacts {
                os: "linux".into(),
                arch: "x86_64".into(),
                cpu: kiln_ci::facts::Cpu { cores: 8, threads: 8, ..Default::default() },
                mem: kiln_ci::facts::Mem { total: 64 << 30, ..Default::default() },
                gpus: Vec::new(),
                ..Default::default()
            }));
            hub.put_agent(r1);
            hub.put_agent(r2);
            hub.harness.set_kinds("agent:r1", claude_only());
            hub.harness.set_kinds("agent:r2", claude_only());
            crate::headroom::control::on_status(&hub, 1, "r1", r#"{"active_alarmed":true,"cpu_budget":1.0,"wanted_cpu":8.0}"#.into());

            // `on: "gpus=1"` has `r1` as its SOLE eligible candidate: MUST stay on `agent:r1`!
            let placed = place_agents(
                &hub,
                None,
                Some("gpus=1"),
                "claude",
                1,
                (None, &[]),
                (&Queued::default(), RedirectPolicy { allowed: true, asker: None }),
            )
            .await
            .map_err(|(_, why)| anyhow::anyhow!("placement failed: {why}"))?;
            assert_eq!(placed.first().map(|(t, _)| t.as_str()), Some("agent:r1"), "on=gpus=1 must stay on sole GPU runner r1, never redirect to GPU-less r2");

            // 2. Once `r2` ALSO has a GPU, `r2` is an eligible calm same-platform peer -> redirects from pressured `r1` to calm `r2`!
            hub.agents.update(|m| {
                if let Some(a) = m.get_mut("r2") {
                    let live = std::sync::Arc::make_mut(a);
                    if let Some(f) = live.facts.as_mut() {
                        f.gpus = vec![gpu()];
                    }
                }
            });
            let placed2 = place_agents(
                &hub,
                None,
                Some("gpus=1"),
                "claude",
                1,
                (None, &[]),
                (&Queued::default(), RedirectPolicy { allowed: true, asker: None }),
            )
            .await
            .map_err(|(_, why)| anyhow::anyhow!("placement failed: {why}"))?;
            assert_eq!(placed2.first().map(|(t, _)| t.as_str()), Some("agent:r2"), "when r2 also satisfies +gpu, pressured r1 redirects cleanly to calm r2");
            Ok(())
        })
    }

    #[test]
    fn start_latency_record_started_batch_persists_all_metadata_atomically() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            let info = Info { id: "batch-s1".into(), target: "local".into(), status: Status::Idle, ..Info::default() };
            hub.harness.ingest(&super::super::registry::Location::Local, &info.id, super::super::core::Update::Open { info: Box::new(info.clone()), since: None }).await;
            let by = Starter {
                actor: "owner".into(),
                opener: Some("owner".into()),
                parent: None,
                plan_run: None,
                asker: Some(crate::authz::Caller::owner()),
            };
            let ask = Ask {
                prompt: Some("hello".into()),
                definition: Some(crate::agentdefs::sessions::Definition { id: "def-1".into(), version: 2 }),
                ..Ask::default()
            };
            record_started_batch(&hub, &by, &ask, std::slice::from_ref(&info), &[], Some("owner"), "claude", "local").await;

            assert_eq!(hub.store.kv_get(crate::mcp::opener_key(&info.id)).await?.as_deref(), Some("owner"));
            assert_eq!(hub.store.kv_get(crate::mcp::opened_by_key(&info.id)).await?.as_deref(), Some("owner"));
            assert!(hub.store.kv_get(format!("chat/turn/{}", info.id)).await?.is_some(), "prompt start must record confirm turn owner");
            let (defs, uses, choices, audits): (i64, i64, i64, i64) = hub
                .store
                .read(|c| {
                    let d: i64 = c.query_row("SELECT COUNT(*) FROM agent_def_sessions WHERE session_id = 'batch-s1' AND agent_def_id = 'def-1' AND version = 2", [], |r| r.get(0))?;
                    let u: i64 = c.query_row("SELECT COUNT(*) FROM attention_uses WHERE principal = 'owner' AND agent = 'batch-s1' AND kind = 'message'", [], |r| r.get(0))?;
                    let ch: i64 = c.query_row("SELECT COUNT(*) FROM attention_choices WHERE principal = 'owner' AND chosen = 'batch-s1'", [], |r| r.get(0))?;
                    let a: i64 = c.query_row("SELECT COUNT(*) FROM audit2 WHERE action = 'agent.open' AND principal = 'owner'", [], |r| r.get(0))?;
                    Ok((d, u, ch, a))
                })
                .await?;
            assert_eq!((defs, uses, choices, audits), (1, 1, 1, 1));
            Ok(())
        })
    }
}
