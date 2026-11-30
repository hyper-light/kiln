//! kiln's MCP server: `/api/mcp` (streamable HTTP, JSON answers) and `kiln mcp` (a stdio
//! bridge to it), docs/access.md and docs/cd.md.
//!
//! **Code mode** is the point. `code_search` runs a program over the operation registry;
//! `code_run` runs a program that calls operations (`await kiln.cd.apps.list({...})`) in a
//! bounded QuickJS sandbox inside kiln, and only what the program returns enters the agent's
//! context ([`code`]). The operations are also offered one by one, as tools named after them
//! (`cd_apps_list`), for clients without code mode. kiln's skills are served as resources and
//! through the skills extension ([`skills`]).
//!
//! Callers authenticate like the rest of the API, or with an MCP token kiln mints for an agent
//! (`kiln_mcp_<label>_<hmac>`), under which every call is audited as `agent:<label>`.

pub mod code;
pub mod rpc;
pub(crate) mod session_node;
pub mod skills;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use bytes::Bytes;
use http::{HeaderMap, StatusCode};
use serde_json::{Value, json};

use crate::authz::Caller;
use crate::http::server::{self as srv, Response};
use crate::hub::Hub;

/// What agents kiln starts on this machine are given: kiln's MCP server (as a Claude Code
/// `--mcp-config` file holding a token of their own) and kiln's skills (as a Claude Code plugin
/// directory).
pub struct Kit {
    /// The MCP config file every agent here could share (0600: it holds the token).
    pub claude_mcp_config: std::path::PathBuf,
    /// The plugin directory with kiln's skills.
    pub plugin_dir: std::path::PathBuf,
    /// Where this machine reaches the server's MCP endpoint.
    url: String,
    /// What its tokens are made with.
    key: String,
    /// Where each agent's own config is kept.
    dir: std::path::PathBuf,
}

impl Kit {
    /// Agent session `session`'s own MCP config (0600): a token that is that agent, so kiln knows
    /// which agent calls (`Caller::agent`) and whom it acts for. The shared one if it can't be
    /// written.
    pub fn config_for(&self, session: &str) -> std::path::PathBuf {
        match self.write_for(session) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(%session, error = %format!("{e:#}"), "an agent's own MCP config couldn't be written: it shares the machine's");
                self.claude_mcp_config.clone()
            }
        }
    }

    fn write_for(&self, session: &str) -> anyhow::Result<std::path::PathBuf> {
        let safe: String = session.chars().filter(char::is_ascii_alphanumeric).take(64).collect();
        anyhow::ensure!(!safe.is_empty(), "no session");
        std::fs::create_dir_all(&self.dir)?;
        let path = self.dir.join(format!("{safe}.json"));
        let body = json!({"mcpServers": {"kiln": {"type": "http", "url": format!("{}/api/mcp", self.url.trim_end_matches('/')),
            "headers": {"Authorization": format!("Bearer {}", session_token(&self.key, &safe))}}}});
        write_private(&path, &serde_json::to_vec_pretty(&body)?)?;
        Ok(path)
    }
}

/// `bytes` as `path`, readable by this user alone, whole or not at all.
fn write_private(path: &std::path::Path, bytes: &[u8]) -> anyhow::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// The label of an agent session's own MCP token.
const SESSION_LABEL: &str = "session-";

/// Agent session `session`'s own MCP token: calls with it are that agent's.
pub fn session_token(admin_token: &str, session: &str) -> String {
    token(admin_token, &format!("{SESSION_LABEL}{session}"))
}

static KIT: std::sync::OnceLock<Kit> = std::sync::OnceLock::new();

/// The kit, once the server has written it.
pub fn kit() -> Option<&'static Kit> {
    KIT.get()
}

/// Writes the kit under `<data>/agents` for the server at `local_url` (how this machine reaches
/// it), so every agent kiln starts here has kiln's MCP server and skills.
pub fn init_kit(hub: &Hub, local_url: &str) -> anyhow::Result<()> {
    let dir = hub.cfg.server.data_dir.join("agents");
    let plugin = dir.join("kiln-plugin");
    write_plugin(&plugin)?;
    let config = dir.join("kiln-mcp.json");
    let body = json!({"mcpServers": {"kiln": {"type": "http", "url": format!("{}/api/mcp", local_url.trim_end_matches('/')),
        "headers": {"Authorization": format!("Bearer {}", token(&hub.admin_token, "local-agents"))}}}});
    write_private(&config, &serde_json::to_vec_pretty(&body)?)?;
    let _ = KIT.set(Kit { claude_mcp_config: config, plugin_dir: plugin, url: local_url.to_owned(), key: hub.admin_token.clone(), dir: dir.join("mcp") });
    Ok(())
}

/// Where kiln keeps whom agent session `id` acts for (`owner` or `user:<id>`), from whoever
/// started it.
pub fn opener_key(id: &str) -> String {
    format!("agents/opener/{id}")
}

/// Where the person who opened agent session `id` is kept, whatever token they used.
pub fn opened_by_key(id: &str) -> String {
    format!("agents/opened-by/{id}")
}

/// Whose agent session `session` is (`owner` or `user:<id>`): the person who opened it, whatever
/// token they used (docs/agents.md, "Whose agents"), else whom it acts for ([`acts_for`]). One
/// opened with a token narrower than its person acts for no one, but is still theirs.
pub async fn whose(hub: &Hub, session: &str) -> Option<String> {
    match hub.store.kv_get(opened_by_key(session)).await.ok().flatten() {
        Some(p) => Some(p),
        None => acts_for(hub, session).await,
    }
}

/// Batched [`whose`] for a slice of sessions in one SQLite read query instead of 2N–3N individual
/// `kv_get` calls (critical at 10k sessions for non-owner callers).
pub async fn whose_many(hub: &Hub, sessions: &[&str]) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::with_capacity(sessions.len());
    if sessions.is_empty() {
        return out;
    }
    let has_users = crate::authz::gate::has_users(hub).await;
    let mut keys = Vec::with_capacity(sessions.len().saturating_mul(2));
    let mut shells: Vec<(&str, String)> = Vec::new();
    for &id in sessions {
        keys.push(opened_by_key(id));
        keys.push(opener_key(id));
        if let Some(shell) = hub.harness.info_shared(id).and_then(|i| i.shell.clone()) {
            keys.push(terminal_opener_key(&shell));
            shells.push((id, shell));
        }
    }
    let shell_by_id: std::collections::HashMap<&str, String> = shells.into_iter().collect();
    let json_keys = match serde_json::to_string(&keys) {
        Ok(j) => j,
        Err(_) => return out,
    };
    let found: std::collections::HashMap<String, String> = hub
        .store
        .read(move |c| {
            let mut q = c.prepare_cached("SELECT k, v FROM kv WHERE k IN (SELECT value FROM json_each(?1))")?;
            let rows = q.query_map([json_keys], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            let mut map = std::collections::HashMap::new();
            for row in rows {
                let (k, v) = row?;
                map.insert(k, v);
            }
            Ok(map)
        })
        .await
        .unwrap_or_default();
    for &id in sessions {
        let owner = found
            .get(&opened_by_key(id))
            .or_else(|| found.get(&opener_key(id)))
            .or_else(|| shell_by_id.get(id).and_then(|t| found.get(&terminal_opener_key(t))))
            .cloned()
            .or_else(|| (!has_users).then(|| "owner".to_owned()));
        if let Some(owner) = owner {
            out.insert(id.to_owned(), owner);
        }
    }
    out
}

/// Whom agent session `session` acts for (`owner` or `user:<id>`): whoever started it, or for one
/// started with `kiln spawn` in a kiln shell, whoever opened that shell; the owner on a kiln nobody
/// else signs in to. `None`: kiln doesn't know.
pub async fn acts_for(hub: &Hub, session: &str) -> Option<String> {
    let shell = hub.harness.info(session).and_then(|i| i.shell);
    let opener = match hub.store.kv_get(opener_key(session)).await.ok().flatten() {
        Some(o) => Some(o),
        None => match shell {
            Some(t) => hub.store.kv_get(terminal_opener_key(&t)).await.ok().flatten(),
            None => None,
        },
    };
    match opener {
        Some(o) => Some(o),
        None if !crate::authz::gate::has_users(hub).await => Some("owner".to_owned()),
        None => None,
    }
}

/// The caller agent session `session` is (one kiln runs, on `runner` or the server): it acts for
/// whoever started it (the owner on a kiln nobody else signs in to), audited as
/// `agent:<session>[@<runner>] for <them>`, and what it starts are its children. Its principal names
/// the session whole, as what it writes knows it by (`kiln_ci::sched::actor::identity`, the DB query
/// audit, 2026-11-06): its id's start alone, sessions begun within a minute of each other share. People
/// read it by that start (`kiln_ci::sched::actor::shown`).
pub async fn session_caller(hub: &Hub, session: &str, runner: Option<&str>) -> Result<Caller, String> {
    let Some(opener) = acts_for(hub, session).await else {
        return Err("kiln doesn't know who started this agent, so it can't act for them: start the agent from Agents".to_owned());
    };
    let name = runner.map_or_else(|| format!("agent:{session}"), |r| format!("agent:{session}@{r}"));
    let Some(mut caller) = crate::authz::gate::agent_for(hub, &name, &opener).await else {
        return Err("whoever started this agent can't sign in here any more".to_owned());
    };
    caller.agent = Some(session.to_owned());
    // The person whose chat turn it serves, if it serves one: what its acts on their other things wait on
    // (kiln plan 01a1dd2e8618733a87f2793aab1322a8 P5.6).
    let mut caller = caller.in_turn_of(crate::confirms::turn_of(hub, session).await);
    // An agent kiln started for an attachment does no more than its capabilities give it.
    if let Some(limit) = crate::ci::attach::limit_for(hub, session).await {
        caller = caller.limited_to(limit);
    }
    Ok(caller)
}

/// Where kiln keeps who opened kiln terminal `id` (`owner` or `user:<id>`).
pub fn terminal_opener_key(id: &str) -> String {
    format!("terminals/opener/{id}")
}

/// The person in kiln terminal `terminal` (one on `runner`, or on the server): whoever opened it
/// (the owner on a kiln nobody else signs in to), audited as `shell:<terminal>[@<runner>] for <them>`,
/// the terminal named whole as an agent session is ([`session_caller`]).
pub async fn terminal_caller(hub: &Hub, terminal: &str, runner: Option<&str>) -> Result<Caller, String> {
    let short: String = terminal.chars().take(8).collect();
    let t = hub.terminals.get(terminal).ok_or_else(|| format!("kiln has no terminal {short} open: run this in a terminal kiln opened"))?;
    let here = runner.map_or_else(|| "local".to_owned(), |r| format!("agent:{r}"));
    if t.target != here {
        return Err(format!("terminal {short} isn't on this machine"));
    }
    let opener = match hub.store.kv_get(terminal_opener_key(terminal)).await.ok().flatten() {
        Some(o) => o,
        None if !crate::authz::gate::has_users(hub).await => "owner".to_owned(),
        None => return Err("kiln doesn't know who opened this terminal, so it can't act for them: open a new one".to_owned()),
    };
    let name = runner.map_or_else(|| format!("shell:{terminal}"), |r| format!("shell:{terminal}@{r}"));
    crate::authz::gate::agent_for(hub, &name, &opener).await.ok_or_else(|| "whoever opened this terminal can't sign in here any more".to_owned())
}

/// The caller an MCP token of an agent session is (`session_token`), when `actor` is one: that
/// agent, if kiln still runs it. `None`: another kind of MCP token.
pub async fn token_caller(hub: &Hub, actor: &str) -> Option<Result<Caller, String>> {
    let session = actor.strip_prefix("agent:")?.strip_prefix(SESSION_LABEL)?;
    if hub.harness.info(session).is_none() {
        return Some(Err(format!("kiln doesn't run agent {} any more: its MCP token ended with it", session.chars().take(8).collect::<String>())));
    }
    Some(session_caller(hub, session, None).await)
}

/// The most an answer to a runner may be (it goes over the runner's control lane).
const RUNNER_ANSWER_MAX: usize = 4 << 20;

/// The plans operations an agent has as tools: keeping plans, running them and following their
/// runs (a plan's versions, and deleting one, are code mode's).
const PLAN_TOOLS: &[&str] = &["plans.list", "plans.get", "plans.create", "plans.update", "plans.ready", "plans.run", "plans.runs.list", "plans.runs.get", "plans.runs.stop", "plans.runs.retry"];

/// CI's operations an agent has as tools of its own: what it suggests its question's experiment
/// be measured by (docs/ci.md W20-R11).
const CI_TOOLS: &[&str] = &["experiments.suggest"];

/// kiln's operations an agent has as tools of its own (`agents_start`, `goals_plan`, `plans_run`,
/// …): `agents.*` but its credential, `goals.*` but a stack's settings, most of `plans.*`,
/// `research.*`, `agentfiles.*` and `agentdefs.*`, which reach the Agentfiles and agent definitions of
/// the person it acts for and no one else's (`crate::agentfiles::Who`, `crate::agentdefs::Who`). The server says which ([`runner_ask`]'s registry answer), so its
/// agents' MCP servers offer what it has, however old their runner: a deploy reaches the agents at work.
pub fn agent_ops() -> Vec<crate::ops::Op> {
    crate::harness::ops::list_ops()
        .into_iter()
        // Its credential is its git's, which its runner asks for: not a token to show in its conversation.
        .filter(|o| o.name != "agents.credential")
        // Whether a stack plans its big goals first is the person's to say, not its agent's.
        .chain(crate::goals::ops::list_ops().into_iter().filter(|o| o.name != "goals.settings"))
        .chain(crate::plans::ops::list_ops().into_iter().filter(|o| PLAN_TOOLS.contains(&o.name)))
        .chain(crate::research::ops::list_ops())
        .chain(crate::agentfiles::ops::list_ops())
        // Its person's own secrets' names, to name them in an Agentfile; never their values, and it sets none.
        .chain(crate::secrets::mine::list_ops().into_iter().filter(|o| o.name == "secrets.mine.list"))
        .chain(crate::agentdefs::ops::list_ops())
        .collect()
}

/// What a runner asks for one of its agent sessions' MCP server (`kiln reach mcp`, whose code
/// mode runs on the runner, `crate::reach::mcp`): the operations (`registry`), one run (`call`), a
/// page it shows or streams (`page`, `stream`: `crate::harness::visuals::ask`,
/// `crate::harness::streams::ask`), an act it asks kiln to take before it does it (`act`), or word
/// of a message from its agent it couldn't read (`unread`, `runner_unread`). The session must be one
/// kiln knows on that runner, which mustn't be a job's; it acts for whoever started it (the owner on
/// a kiln nobody else signs in to), audited as `agent:<session>@<runner> for <them>`. The answer:
/// `{"registry", "skills"}`, `{"ok": <answer>}`, or `{"error", "status"?}`. An act (all but the
/// registry) counts only from the session's holder now, signed so once kiln has certified one
/// (`crate::custody::act_counts`, docs/ci.md W27-R08), checked over `raw`, the ask as it came; a copy
/// left behind is refused, and told to let go of the session, which went on elsewhere. The runner
/// relays the act: its record of passing it on, as the hub `placed` it on its stream, is checked
/// first, and kept with kiln's receipt, or the act is refused, the break recorded naming the runner
/// (`crate::relays::call`).
pub async fn runner_ask(hub: &Arc<Hub>, runner: &str, peer: crate::instances::PeerId, ask: &crate::reach::Question, raw: &Value, placed: Option<crate::relays::Placed>) -> Value {
    if hub.agents.load().get(runner).is_none_or(|a| a.ephemeral || a.outpost) {
        return json!({"error": "kiln's operations are for its agents' runners, not a job's"});
    }
    let mut carried = None;
    if let Some(placed) = placed {
        let session = raw.get("session").and_then(Value::as_str).unwrap_or("");
        let instance = hub.instances.load().get(peer).map_or_else(|| "legacy".to_owned(), crate::instances::Instance::label);
        match crate::relays::call(hub, runner, &instance, session, raw, placed, crate::util::now_unix()).await {
            Ok(Ok(c)) => carried = c.map(|c| hub.relays.carry(c)),
            Ok(Err(why)) => {
                tracing::info!(target: "kiln.custody", %session, %runner, %instance, %why, "a call refused: its runner's record of passing it on doesn't hold");
                return json!({"error": format!("refused: {why}"), "status": 403});
            }
            Err(e) => return json!({"error": format!("its runner's record of passing it on couldn't be checked: {e:#}"), "status": 503}),
        }
    }
    let answer = Box::pin(runner_ask_checked(hub, runner, peer, ask, raw)).await;
    if let Some(n) = carried {
        hub.relays.uncarry(n);
    }
    answer
}

/// Assembled `Question::Registry` payload and its serialized byte length, memoized per `cd_enabled`
/// with lock-free `OnceLock` and computed on `crate::rt::compute` off the shards so answering a
/// runner's MCP registry probe never triggers a shard stall.
fn registry_answer(cd_enabled: bool) -> (Value, usize) {
    static WITHOUT_CD: std::sync::OnceLock<(Value, usize)> = std::sync::OnceLock::new();
    static WITH_CD: std::sync::OnceLock<(Value, usize)> = std::sync::OnceLock::new();
    let slot = if cd_enabled { &WITH_CD } else { &WITHOUT_CD };
    slot.get_or_init(|| {
        let skills: Vec<Value> = skills::list().into_iter().map(|s| json!({"name": s.get("name"), "description": s.get("description")})).collect();
        let tools: Vec<&str> = agent_ops().iter().map(|o| o.name).chain(CI_TOOLS.iter().copied()).collect();
        let value = json!({"registry": code::registry_of(&crate::ops::listed(cd_enabled)), "skills": skills, "agent_tools": tools});
        let size = value.to_string().len();
        (value, size)
    })
    .clone()
}

/// [`runner_ask`], its runner's record of passing it on checked.
async fn runner_ask_checked(hub: &Arc<Hub>, runner: &str, peer: crate::instances::PeerId, ask: &crate::reach::Question, raw: &Value) -> Value {
    use crate::reach::Question;
    // News of a session's run (docs/reach.md §7), heard before where the session is or who holds it (T5).
    if let Question::Told { session, news } = ask {
        return crate::harness::told::heard(hub, runner, session, news).await;
    }
    // Placement's answer for a run the session asked of this runner, its owner (AUDIT O5): only
    // from where the session is (E8: no runner answers for another's agents).
    if let Question::Answer { session, news } = ask {
        if !hub.harness.located_on(session, runner) {
            return json!({"error": format!("agent session {session} isn't on {}: placement's answers for its runs come from where it is", hub.shown(runner)), "status": 403});
        }
        let Some(answer) = crate::harness::told::AnswerNews::of(news) else { return json!({"error": "placement answers queued, started or never", "status": 400}) };
        crate::harness::told::answer(hub, session, answer).await;
        return json!({"ok": {}});
    }
    let (session, terminal) = match ask {
        Question::Directory => return json!({ "runners": hub.directory().await }),
        // Noted whoever started the session (`runner_unread`).
        Question::Unread { session, what, code, why } => return runner_unread(hub, runner, session, what, *code, why).await,
        Question::Registry { session, terminal } | Question::Call { session, terminal, .. } => (session.as_str(), terminal.as_str()),
        Question::Page { session, .. } | Question::Stream { session, .. } | Question::Act { session, .. } | Question::Told { session, .. } | Question::Answer { session, .. } => (session.as_str(), ""),
        // The hub answers these itself (`Hub::on_read`).
        Question::SessionPlacement { .. } | Question::Keep { .. } | Question::Holds { .. } | Question::Holders { .. } | Question::Sizes { .. } | Question::Measured { .. } | Question::Custody { .. } | Question::Lessor { .. } | Question::SessionOwner { .. } => return json!({"error": "not a question for kiln's operations"}),
    };
    // The person in one of its kiln shells (`kiln spawn --on`, `kiln agents wait`), for a call.
    let caller = if session.is_empty() && !terminal.is_empty() && matches!(ask, Question::Call { .. }) {
        terminal_caller(hub, terminal, Some(runner)).await
    } else if session.is_empty() || !hub.harness.located_on(session, runner) {
        let why = format!("kiln knows no agent session {session:?} on {}: its operations are for the agents it runs", hub.shown(runner));
        // A copy left behind of a session that went on elsewhere: its act refused and recorded,
        // answered with why, and it's told to let go now, at its runner's first word since
        // (W27-R08).
        if !session.is_empty() && hub.harness.info(session).is_some() {
            let mut answer = json!({"error": why});
            if !matches!(ask, Question::Registry { .. }) {
                let instance = hub.instances.load().get(peer).map_or_else(|| "legacy".to_owned(), crate::instances::Instance::label);
                let left = format!("session {session} went on elsewhere: this is a copy left behind on {runner}");
                match crate::custody::refused_act(hub, runner, &instance, session, raw, &left, crate::util::now_unix()).await {
                    Ok(why) => answer = json!({"error": format!("refused: {why}"), "status": 403}),
                    Err(e) => tracing::warn!(target: "kiln.custody", %session, error = %format!("{e:#}"), "a refused act couldn't be recorded"),
                }
            }
            let_go(hub, runner, peer, session).await;
            return answer;
        }
        // A session kiln ended as the work it held went on to another (a plan's step tried again
        // with another agent), still running where kiln couldn't end it: what it says is refused
        // and recorded, and its runner told to close it (W27-R08).
        if !session.is_empty()
            && !matches!(ask, Question::Registry { .. })
            && let Ok(Some((transfer, work, to))) = crate::custody::work_taken_from(&hub.store, session).await
        {
            let instance = hub.instances.load().get(peer).map_or_else(|| "legacy".to_owned(), crate::instances::Instance::label);
            let left = format!("agent session {session} no longer holds {work}: kiln took it for this agent and handed it to {to} (transfer {transfer})");
            let answer = match crate::custody::refused_work_act(hub, runner, &instance, session, raw, &left, &transfer, crate::util::now_unix()).await {
                Ok(why) => json!({"error": format!("refused: {why}"), "status": 403}),
                Err(e) => {
                    tracing::warn!(target: "kiln.custody", %session, error = %format!("{e:#}"), "a refused act couldn't be recorded");
                    json!({"error": left, "status": 403})
                }
            };
            let _ = hub.command_peers(runner, vec![peer], &crate::proto::ServerMsg::HarnessClose { session: session.to_owned() }).await;
            return answer;
        }
        return json!({"error": why});
    } else {
        session_caller(hub, session, Some(runner)).await
    };
    if !session.is_empty() && !matches!(ask, Question::Registry { .. }) {
        let (instance, signs) = hub.instances.load().get(peer).map(|i| (i.label(), (u64::from(i.caps) | i.wide) & crate::proto::CAP_CUSTODY != 0)).unwrap_or_else(|| ("legacy".to_owned(), false));
        match crate::custody::act_counts(hub, runner, &instance, signs, session, raw, crate::util::now_unix()).await {
            Ok(Ok(())) => {}
            Ok(Err(why)) => {
                tracing::info!(target: "kiln.custody", %session, %runner, %instance, %why, "an agent session's act refused: not its holder's now");
                return json!({"error": format!("refused: {why}"), "status": 403});
            }
            Err(e) => return json!({"error": format!("whether the act counts couldn't be told: {e:#}"), "status": 503}),
        }
        // A plan step's goal said met by an agent that no longer holds the step (tried again with
        // another, or taken over by a person): refused and recorded (W27-R08).
        if let Question::Call { name, input, .. } = ask
            && name == "goals.done"
            && let Some((left, transfer)) = crate::plans::agents::step_left(hub, session, input).await
        {
            let why = crate::custody::refused_work_act(hub, runner, &instance, session, raw, &left, &transfer, crate::util::now_unix()).await.unwrap_or(left);
            tracing::info!(target: "kiln.custody", %session, %runner, %why, "a plan step's goal said met by an agent that no longer holds it: refused");
            return json!({"error": format!("refused: {why}"), "status": 403});
        }
    }
    let caller = match caller {
        Ok(c) => c,
        Err(e) => return json!({"error": e}),
    };
    let answer = match ask {
        Question::Registry { .. } => {
            let cd_enabled = hub.cfg.cd.enabled;
            let (value, size) = match crate::rt::compute(move || registry_answer(cd_enabled)).await {
                Ok(v) => v,
                Err(e) => return json!({"error": format!("couldn't assemble registry: {e:#}")}),
            };
            if size > RUNNER_ANSWER_MAX {
                return json!({"error": format!("the answer is {size} bytes, more than the {RUNNER_ANSWER_MAX} a runner is sent: filter or page on the server")});
            }
            return value;
        }
        Question::Call { name, input, .. } => match crate::ops::misfit(&caller, name, input) {
            // An input that doesn't fit the operation: refused saying where and why, and noted,
            // on the runner's page too.
            Some(m) => {
                let mut a = misfit(hub, crate::wire::unread::Wire::McpReach, &caller, &format!("tools/call {}", tool_name(name)), name, &m, Some(crate::wire::unread::Page::Runner(runner.to_owned()))).await;
                if let Some(o) = a.as_object_mut() {
                    o.insert("status".into(), json!(StatusCode::BAD_REQUEST.as_u16()));
                }
                a
            }
            None => match crate::ops::call(crate::ops::Cx { hub: Arc::clone(hub), caller }, name, input.clone()).await {
                Ok(v) => {
                    // Subagents started for a task the agent handed on signed: kiln passes it on
                    // to each, signed for as each takes it up (W27-R08).
                    if name == "agents.start"
                        && let Some(hand_on) = raw.get("hand_on").and_then(Value::as_str).and_then(|h| serde_json::from_str::<Value>(h).ok())
                    {
                        let children: Vec<String> = v.get("agents").and_then(Value::as_array).into_iter().flatten().filter_map(|a| a.get("id").and_then(Value::as_str).map(str::to_owned)).collect();
                        crate::custody::subagents_handed(hub, &format!("runner {runner}"), &hand_on, &children).await;
                    }
                    json!({"ok": v})
                }
                Err((status, msg)) => json!({"error": msg, "status": status.as_u16()}),
            },
        },
        // A page it shows in its conversation (`crate::harness::visuals`), or one it streams
        // live there (`crate::harness::streams`): its own session's, audited as the agent acting
        // for whoever started it.
        Question::Page { .. } | Question::Stream { .. } => {
            // What it asks, as its handler reads it: `{"op", "session", "do", ...}`.
            let page = matches!(ask, Question::Page { .. });
            let q = serde_json::to_value(ask).unwrap_or_default();
            let r = if page { crate::harness::visuals::ask(hub, session, &q).await } else { crate::harness::streams::ask(hub, session, &q).await };
            let what = format!("{}.{}", if page { "pages" } else { "streams" }, q.get("do").and_then(Value::as_str).unwrap_or("?"));
            if what != "pages.measured" {
                let (principal, on_behalf_of) = crate::audit::who(&caller);
                let entry = crate::audit::Entry {
                    principal,
                    on_behalf_of,
                    action: what,
                    target: Some(format!("agent session {session}")),
                    result: if r.is_ok() { "ok".to_owned() } else { "error".to_owned() },
                    detail: match &r {
                        Ok(v) => v.get("url").or_else(|| v.get("path")).and_then(Value::as_str).unwrap_or("").to_owned(),
                        Err(e) => format!("{e:#}"),
                    },
                    ..crate::audit::Entry::default()
                };
                crate::audit::write(&hub.store, entry).await;
            }
            match r {
                Ok(v) => json!({"ok": v}),
                Err(e) => json!({"error": format!("{e:#}")}),
            }
        }
        // An act its runner asks kiln to take before it does it (a run on another machine):
        // taken above, as the session's holder's now (W27-R08).
        Question::Act { .. } | Question::Told { .. } | Question::Answer { .. } => json!({"ok": {}}),
        Question::Directory => json!({ "runners": hub.directory().await }),
        Question::Unread { session, what, code, why } => runner_unread(hub, runner, session, what, *code, why).await,
        Question::SessionPlacement { .. } | Question::Keep { .. } | Question::Holds { .. } | Question::Holders { .. } | Question::Sizes { .. } | Question::Measured { .. } | Question::Custody { .. } | Question::Lessor { .. } | Question::SessionOwner { .. } => json!({"error": "not a question for kiln's operations"}),
    };
    let size = answer.to_string().len();
    if size > RUNNER_ANSWER_MAX {
        return json!({"error": format!("the answer is {size} bytes, more than the {RUNNER_ANSWER_MAX} a runner is sent: filter or page on the server")});
    }
    answer
}

/// Runner process `peer` of `runner` holds a copy of agent session `session`, which went on
/// elsewhere: it lets go of it (a runner from before letting go stops it), as it would on its
/// announcing it (W27-R08: at its runner's first word, whatever that is).
pub async fn let_go(hub: &Hub, runner: &str, peer: crate::instances::PeerId, session: &str) {
    let lets_go = hub.instances.load().get(peer).is_some_and(|i| i.caps & crate::proto::CAP_CONVO != 0);
    let msg = if lets_go { crate::proto::ServerMsg::HarnessRelease { session: session.to_owned() } } else { crate::proto::ServerMsg::HarnessClose { session: session.to_owned() } };
    tracing::info!(target: "kiln.custody", %runner, peer, %session, "a copy of an agent session that went on elsewhere: its runner is told to let go of it");
    let _ = hub.command_peers(runner, vec![peer], &msg).await;
}

/// Word from an agent session's MCP server on `runner` (`crate::reach::mcp`) of a message its
/// agent sent that it couldn't read: noted against the session (wire `mcp_reach`), on the runner's
/// page too. Word of a session that doesn't run there is refused.
async fn runner_unread(hub: &Arc<Hub>, runner: &str, session: &str, what: &str, code: crate::wire::unread::Code, why: &str) -> Value {
    use crate::wire::unread::{Page, Sender, Unread, Wire};
    if session.is_empty() || !hub.harness.located_on(session, runner) {
        return json!({"error": format!("kiln knows no agent session {session:?} on {runner}: its operations are for the agents it runs")});
    }
    let u = Unread { wire: Wire::McpReach, from: Sender::Session { id: session.to_owned() }, what: what.to_owned(), code, why: why.to_owned() };
    let _ = hub.note_unread(u, Some(Page::Runner(runner.to_owned()))).await;
    json!({"ok": {}})
}

/// kiln's skills as a Claude Code plugin directory at `dir`.
fn write_plugin(dir: &std::path::Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir.join(".claude-plugin"))?;
    std::fs::write(
        dir.join(".claude-plugin").join("plugin.json"),
        serde_json::to_vec_pretty(&json!({"name": "kiln", "version": env!("CARGO_PKG_VERSION"),
            "description": "kiln's skills: running agents, deploying, diagnosing deployments and CI, defining apps, moving from Argo CD."}))?,
    )?;
    skills::install(&dir.join("skills"))?;
    Ok(())
}

/// kiln's skills for the agents a runner starts, where the server's kit isn't (another machine):
/// a plugin directory under this machine's kiln data, written once per process.
pub fn plugin_dir() -> Option<&'static std::path::Path> {
    static DIR: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        // Tests write a folder of their own: the machine's is what its real runner hands every
        // agent it starts, and a test build's skills (a branch's) mustn't reach them.
        let agents = if cfg!(test) { std::env::temp_dir().join(format!("kiln-test-agents-{}", std::process::id())) } else { crate::config::default_data_dir().join("agents") };
        let dir = agents.join("kiln-plugin");
        match write_plugin(&dir) {
            Ok(()) => Some(dir),
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "couldn't write kiln's skills for agents");
                None
            }
        }
    })
    .as_deref()
}

/// Protocol versions kiln speaks, newest first.
const VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
/// The skills extension's identifier (SEP-2640).
const SKILLS_EXTENSION: &str = "io.modelcontextprotocol/skills";

const INSTRUCTIONS: &str = "kiln builds, tests and deploys code, and runs coding agents. CI is under `kiln.ci`: runs, their legs and logs, \
workflows (validate and plan before proposing), reruns, approvals, and failed legs kept to look into (`ci.legs.exec` runs \
a command in one, `ci.legs.rerun_step` reruns a step there). Deployments (GitOps CD) are under `kiln.cd`: apps, their \
sync and health, resources and why they differ, diffs, history, syncs, clusters. Agents are under `kiln.agents`: start \
agents for parts of the work on any machine (`agents_start`: say what each needs, and kiln's load balancer places it), carry on while they work (kiln tells you when each is done; \
`agents_wait` when you can't go on without one) and read what they concluded \
(`agents_result`), and put an agent's work up for review (`agents_change`); what they ask a person stays a person's to answer. \
Goal stacks, plans and research are under `kiln.goals`, `kiln.plans` and `kiln.research`. Prefer code_run: one program can list, filter and act on a \
whole fleet and return only what matters. code_search shows the operations and their inputs. The skills (kiln-agents, \
kiln-plans, kiln-deploy, kiln-diagnose, kiln-apps, kiln-argocd-migration, and CI's kiln-ci-author, kiln-ci-diagnose, \
kiln-ci-runners, kiln-ci-review, kiln-ci-migrate, kiln-ci-secrets and kiln-ci-performance) say how to use them.";

/// What kiln's MCP servers (this one and the runners', `crate::reach::mcp`) tell an agent about
/// its own goal stack and plans.
pub const GOALS_AND_PLANS: &str = "kiln keeps a goal stack for you: `goals_add` lines goals up (leave out `agent`: they're \
yours), one condition or objective each, in order, and kiln gives you each in turn and holds you to it until it's met, then \
the next, so you carry on without a person. To pursue a document or a list as a goal stack, add one goal per item (every \
item asked for), each saying what done is, then end your turn: the first comes to you as soon as you're free. When you've \
met the goal under way, say so with `goals_done` and what shows it (`evidence`): the next comes at once (skipping a goal \
leaves it unmet). `goals_split` splits a goal into parts you pursue first (a plan step's goal into its acceptance criteria \
and tests); `goals_update` changes one goal by its id (its words, its place, or takes it out); `goals_control` pauses the \
stack (say `why`; `resume_in_s` resumes it by itself), resumes, skips or clears it; `goals_get` says where it stands. A plan \
is kept in kiln for the person to read, change and run again: `plans_create` keeps one (its top-level list items are its \
steps; a step's `needs` are the steps it waits for), and `plans_run` runs it on you (leave out `session` and `new`: as one \
message, a step a turn, or each step a goal on your goal stack, `split` making each a goal stack of its acceptance criteria \
and tests) or with an agent of its own for each step (mode `agents`: in your harness, on your machine and in your folder \
unless you say otherwise; steps that don't wait for each other run side by side; a step given to `main` goes on your own goal \
stack; `plans_runs_get` follows the run); `only` runs just some of its steps, by number. `goals_plan` turns a goal into a plan \
(do that first with a goal that takes several steps of work, rather than starting on it): research \
it first, inside (files on your machine and others, kiln's records: `conversations_search`) and outside (the web, docs, \
papers), recording each claim with its sources and the exact words quoted (`research_add`: kiln checks each quote where it's \
cited and grades each finding A to F), write its steps with the findings each rests on, then `plans_ready`: its steps become \
the goal's parts, and once they're all met so is the goal. Whenever you present research to a person, give every claim's \
sources and its grade and score as `research_get`'s markdown has them. The kiln-plans skill says how.";

/// Who an agent kiln runs is, as kiln's MCP servers tell it.
pub fn you_are(agent: &str) -> String {
    format!("You are kiln agent {agent}: that's your id wherever an operation asks for an agent's, and kiln's operations act for whoever started you.")
}

/// What this server tells `caller` it is for: an agent kiln runs also hears about its goal stack
/// and plans, and who it is.
fn instructions(caller: &Caller) -> String {
    match caller.agent.as_deref() {
        Some(me) => format!("{INSTRUCTIONS} {GOALS_AND_PLANS} {}", you_are(me)),
        None => INSTRUCTIONS.to_owned(),
    }
}

/// An MCP token for `label` (an agent session, an attachment): `kiln_mcp_<label>_<hmac>`.
pub fn token(admin_token: &str, label: &str) -> String {
    let label: String = label.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(64).collect();
    format!("kiln_mcp_{label}_{}", crate::util::hmac_hex(admin_token.as_bytes(), format!("mcp:{label}").as_bytes()))
}

/// The label an MCP token was minted for, if it is one of kiln's.
pub fn verify(admin_token: &str, presented: &str) -> Option<String> {
    let rest = presented.strip_prefix("kiln_mcp_")?;
    let (label, mac) = rest.rsplit_once('_')?;
    let want = crate::util::hmac_hex(admin_token.as_bytes(), format!("mcp:{label}").as_bytes());
    crate::util::ct_eq(want.as_bytes(), mac.as_bytes()).then(|| label.to_owned())
}

/// Who calls `/api/mcp` as the owner: `agent:<label>` for an MCP token, `admin` for the admin
/// token or the owner's session; `None` if neither (a user's session or token is the route
/// table's to judge).
pub fn caller(hub: &Hub, headers: &HeaderMap, authed: bool) -> Option<String> {
    let bearer = headers.get(http::header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer "));
    if let Some(label) = bearer.and_then(|t| verify(&hub.admin_token, t.trim())) {
        return Some(format!("agent:{label}"));
    }
    authed.then(|| "admin".to_owned())
}

/// `POST /api/mcp`: one JSON-RPC message or a batch, each operation as `caller` may (W20-R06).
pub async fn http(hub: &Arc<Hub>, caller: Caller, body: kiln_http::Incoming) -> Result<Response, (StatusCode, String)> {
    use http_body_util::BodyExt as _;
    // Its pieces as they came, joined where it's read ([`read_body`]).
    let read = http_body_util::Limited::new(body, rpc::BODY_MOST).collect().await.map(http_body_util::Collected::aggregate);
    Ok(respond(hub, caller, read).await)
}

/// What a body `caller` sent is answered: its messages' answers, or 202 when none has one. A body
/// it couldn't read whole is refused as JSON-RPC 2.0 has it, under a null id, and noted like any
/// message it can't read: one past [`rpc::BODY_MOST`] (413), or one cut short. The answers go as
/// they were written, in pieces, none joined or copied here ([`answers`], `srv::pieces`).
pub(crate) async fn respond<B: bytes::Buf + Send + 'static>(hub: &Arc<Hub>, caller: Caller, read: Result<B, Box<dyn std::error::Error + Send + Sync>>) -> Response {
    let body = match read {
        Ok(b) => b,
        Err(e) => {
            let (status, refused) = if e.downcast_ref::<http_body_util::LengthLimitError>().is_some() {
                (StatusCode::PAYLOAD_TOO_LARGE, rpc::too_large())
            } else {
                (StatusCode::BAD_REQUEST, rpc::Refused::new(Value::Null, rpc::PARSE_ERROR, "Parse error: the body was cut short"))
            };
            let server = Server { hub: hub.clone(), caller };
            return srv::json(status, &server.refused(Box::new(refused)).await);
        }
    };
    let body = read_body(&READING, body).await;
    match answers(hub, caller, body).await {
        Ok(Some(parts)) => srv::response(StatusCode::OK, "application/json", srv::pieces(parts)),
        Ok(None) => srv::status(StatusCode::ACCEPTED),
        Err(e) => srv::text(StatusCode::INTERNAL_SERVER_ERROR, &format!("serialize: {e}")),
    }
}

/// What `body`'s messages, as `caller` sent them, are answered: the answer's bytes in pieces, sent as they are
/// (`srv::pieces`), or none when every message was a notification. Each message is read into a request, or refused
/// as JSON-RPC 2.0 says (`rpc`) and noted against whoever sent it: the agent session its MCP token names, or the
/// person. Each request's result is written out with its answer where its length allows ([`written`]): a tool's,
/// whatever its length, on the compute pool, never on the shard (goal 10, plan 01a1a87b2dae step 5; goal 9, plan
/// 01a1a87b2cec step 3: `agents_list`'s result was written out as its text, and then again with that text as the
/// answer, each in one piece on its shard, which in rt9's profile took about as much of the shards' time as the
/// operation itself: `mcp::http` 1.2% of all samples, `ops::call` within it 0.6%).
async fn answers(hub: &Arc<Hub>, caller: Caller, body: rpc::Body) -> serde_json::Result<Option<Vec<Bytes>>> {
    let server = Server { hub: hub.clone(), caller };
    let mut each = Vec::new();
    for m in body.messages {
        let answer = match m {
            // A notification is never answered; one no client sends is noted all the same.
            Ok(req) if req.id.is_none() => {
                if let Some(r) = req.unknown_notification() {
                    server.note(&r).await;
                }
                continue;
            }
            Ok(mut req) => match server.handle(&mut req).await {
                Ok(made) => written(req.answer_id(), made).await?,
                Err(refused) => Written::value(&server.refused(refused).await)?,
            },
            Err(refused) => Written::value(&server.refused(refused).await)?,
        };
        each.push(answer);
    }
    Ok(joined(body.batch, each))
}

/// What `bytes` that `caller` sent (one JSON-RPC message or a batch) is answered, read back as
/// JSON; `None` for no answer (tests).
#[cfg(test)]
pub(crate) async fn answer(hub: &Arc<Hub>, caller: Caller, bytes: &[u8]) -> Option<Value> {
    let parts = answers(hub, caller, rpc::body(bytes)).await.ok()??;
    serde_json::from_slice(&parts.concat()).ok()
}

fn rpc_ok(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

/// What reading a body of `/api/mcp` is expected to take, by its length ([`read_body`]): moving averages of each
/// body's bytes and of how long reading it took where it ran, nanoseconds, a new sample weighing 1/8 (as RFC 6298
/// smooths a round trip, and `crate::wire::payload` the reading of a runner's frames). Its requests on every shard
/// teach it, each with a load and a store: a sample one loses to another at the same moment is no harm to an average.
struct Expect {
    bytes: AtomicU64,
    ns: AtomicU64,
}

impl Expect {
    /// An [`Expect`] with nothing learned.
    const fn nothing_yet() -> Self {
        Self { bytes: AtomicU64::new(0), ns: AtomicU64::new(0) }
    }

    /// Nanoseconds a body of `len` bytes is expected to take to read: it grows with its length at the rate the bodies
    /// so far were read (their fixed cost in it, so a long one is expected to take longer than it does, not shorter).
    /// Before one was read, longer than anything: the first is read off the shard, whatever its length, and teaches it
    /// (a server's first call may be a long one, from a client that was already talking to it before it started).
    fn expected(&self, len: u64) -> u64 {
        len.saturating_mul(self.ns.load(Ordering::Relaxed)).checked_div(self.bytes.load(Ordering::Relaxed)).unwrap_or(u64::MAX)
    }

    /// A body of `len` bytes took `took` nanoseconds to read, on a shard or off one.
    fn learn(&self, len: u64, took: u64) {
        // x ← x + (sample − x)/8, in whole bytes and nanoseconds.
        let smooth = |avg: u64, sample: u64| if avg == 0 { sample } else { (avg - avg / 8).saturating_add(sample / 8) };
        self.bytes.store(smooth(self.bytes.load(Ordering::Relaxed), len), Ordering::Relaxed);
        self.ns.store(smooth(self.ns.load(Ordering::Relaxed), took), Ordering::Relaxed);
    }
}

/// What reading `/api/mcp`'s bodies is expected to take.
static READING: Expect = Expect::nothing_yet();

/// `body` read as JSON-RPC messages ([`rpc::body`]), joined first where it came in pieces: on the shard where that's
/// expected (`expect`) to fit a turn and cost no more than the compute pool's round trip (`crate::rt::here`; consts-audit
/// B1: it was less than a slow poll, `hyper_rt::slow::SLOW_POLL_NS`, 100 µs), else on the compute pool, as the hub's loop
/// reads a runner's frames (`crate::wire::payload::read_frame`). A read is timed where it runs, so one
/// off the shard teaches it too. Goal 10, plan 01a1a87b2dae step 5: a body, up to [`rpc::BODY_MOST`] (a program up
/// to `code::Limits::program` in it), was joined and read on its shard whatever its length.
async fn read_body<B: bytes::Buf + Send + 'static>(expect: &Expect, mut body: B) -> rpc::Body {
    let len = body.remaining();
    let n = u64::try_from(len).unwrap_or(u64::MAX);
    let expected = expect.expected(n);
    let (read, took) = if !crate::rt::here(expected, expected) {
        match crate::rt::compute(move || timed(|| rpc::body(&body.copy_to_bytes(len)))).await {
            Ok(read) => read,
            // Its job lost (it panicked): the body unread, said so under a null id; not the sender's to be noted for.
            Err(e) => return rpc::Body { batch: false, messages: vec![Err(Box::new(rpc::Refused::new(Value::Null, rpc::INTERNAL_ERROR, format!("Internal error: the body couldn't be read: {e:#}"))))] },
        }
    } else {
        timed(|| rpc::body(&body.copy_to_bytes(len)))
    };
    expect.learn(n, took);
    read
}

/// `f()`, and how long it took, nanoseconds.
fn timed<T>(f: impl FnOnce() -> T) -> (T, u64) {
    let began = std::time::Instant::now();
    let out = f();
    (out, u64::try_from(began.elapsed().as_nanos()).unwrap_or(u64::MAX))
}

/// A call (`what`: `tools/call goals_add`) of operation `name` whose input doesn't fit it
/// (`crate::ops::misfit`), as `caller` made it on `wire`: noted against whoever made it, and on
/// `on`'s page too; the answer to give it, saying where and why so the model can correct it.
pub(crate) async fn misfit(hub: &Hub, wire: crate::wire::unread::Wire, caller: &Caller, what: &str, name: &str, m: &crate::ops::Misfit, on: Option<crate::wire::unread::Page>) -> Value {
    let u = crate::wire::unread::Unread { wire, from: sender_of(caller), what: what.to_owned(), code: crate::wire::unread::Code::Malformed, why: m.noted() };
    let _ = hub.note_unread(u, on).await;
    m.answer(name)
}

/// What a message refused is noted from (`crate::wire::unread`): the agent session `caller` is,
/// shown on its page, or the person.
pub fn sender_of(caller: &Caller) -> crate::wire::unread::Sender {
    match caller.agent.as_deref() {
        Some(id) => crate::wire::unread::Sender::Session { id: id.to_owned() },
        None => crate::wire::unread::Sender::Person { user: caller.name.clone() },
    }
}

/// The most of a run's logs `kiln://runs/<id>/logs` gives at once.
const RUN_LOGS: usize = 4 << 20;

/// kiln's resources, as templates (docs/ci.md §4.4).
fn templates() -> Value {
    json!([
        {"uriTemplate": "kiln://runs/{run}/logs", "name": "run-logs", "title": "A run's logs", "description": "Every leg's steps' logs, in order.", "mimeType": "text/plain"},
        {"uriTemplate": "kiln://legs/{leg}/logs/{step}", "name": "step-log", "title": "A step's log", "description": "One step of a leg (its index in ci.legs.get).", "mimeType": "text/plain"},
        {"uriTemplate": "kiln://workflows/{owner}/{repo}/{path}", "name": "workflow", "title": "A workflow's file", "description": "As the repository's default branch has it.", "mimeType": "application/yaml"},
    ])
}

/// The MCP name of an operation: dots become underscores (tool names are `[a-zA-Z0-9_-]`).
pub fn tool_name(op: &str) -> String {
    op.replace('.', "_")
}

/// Whether `tool` is operation `op`'s MCP name ([`tool_name`]), compared without making it (goal 9, plan 01a1a87b2cec
/// step 5: each call made every operation's name until it found its own, twice).
fn is_tool(op: &str, tool: &str) -> bool {
    op.len() == tool.len() && op.bytes().zip(tool.bytes()).all(|(o, t)| (if o == b'.' { b'_' } else { o }) == t)
}

struct Server {
    hub: Arc<Hub>,
    caller: Caller,
}

impl Server {
    fn cx(&self) -> crate::ops::Cx {
        crate::ops::Cx { hub: self.hub.clone(), caller: self.caller.clone() }
    }

    /// `refused` noted against whoever sent it (`crate::wire::unread`, wire `mcp_http`), when it
    /// says a message couldn't be read.
    async fn note(&self, refused: &rpc::Refused) {
        if refused.unreadable() {
            let u = crate::wire::unread::Unread { wire: crate::wire::unread::Wire::McpHttp, from: sender_of(&self.caller), what: refused.what.clone(), code: refused.code(), why: refused.noted() };
            let _ = self.hub.note_unread(u, None).await;
        }
    }

    /// `refused`, noted ([`Server::note`]), as the answer to send.
    async fn refused(&self, refused: Box<rpc::Refused>) -> Value {
        self.note(&refused).await;
        refused.answer()
    }

    /// A request's result, or why it's refused. Its params are taken out of it as they're read
    /// ([`rpc::Request::take_params`] for a call's arguments, which may be long).
    async fn handle(&self, req: &mut rpc::Request) -> Result<Made, Box<rpc::Refused>> {
        Ok(match req.method.as_str() {
            "initialize" => {
                let p: rpc::Initialize = req.params()?;
                let asked = p.protocol_version.unwrap_or_default();
                let version = VERSIONS.iter().find(|v| **v == asked).copied().unwrap_or(VERSIONS.first().copied().unwrap_or("2025-11-25"));
                Made::Here(json!({
                    "protocolVersion": version,
                    "capabilities": {
                        "tools": {"listChanged": false},
                        "resources": {"listChanged": false},
                        "extensions": {SKILLS_EXTENSION: {}},
                    },
                    "serverInfo": {"name": "kiln", "title": "kiln", "version": env!("CARGO_PKG_VERSION")},
                    "instructions": instructions(&self.caller),
                }))
            }
            "ping" => Made::Here(json!({})),
            "tools/list" => {
                req.params::<rpc::Paginated>()?;
                match tools_written(self.hub.cfg.cd.enabled).await {
                    Ok(tools) => Made::Tools(tools),
                    Err(e) => return Err(Box::new(rpc::Refused::new(req.answer_id(), rpc::INTERNAL_ERROR, format!("Internal error: kiln's tools couldn't be listed: {e:#}")))),
                }
            }
            "tools/call" => {
                let p: rpc::ToolsCall = req.take_params()?;
                let args = Value::Object(p.arguments.unwrap_or_default());
                if matches!(p.name.as_str(), "code_search" | "code_run") {
                    return Ok(self.call_code(&p.name, args).await);
                }
                // A tool it doesn't have is a protocol error (MCP 2025-11-25), not the tool's. The operation is found
                // once, here, and called (goal 10, plan 01a1a87b2dae step 5: it was found again to be called).
                match crate::ops::find(&self.hub, |op| is_tool(op, &p.name)) {
                    Some(op) => self.call_op(&p.name, op, args).await,
                    None => return Err(Box::new(req.unknown_tool(&p.name))),
                }
            }
            "resources/list" => {
                req.params::<rpc::Paginated>()?;
                Made::Here(json!({"resources": skills::resources()}))
            }
            "resources/read" => {
                let p: rpc::ResourcesRead = req.params()?;
                let uri = p.uri;
                if uri.starts_with("kiln://") {
                    return match self.read_kiln(&uri).await {
                        Ok(parts) => Ok(Made::Contents { mime: if uri.starts_with("kiln://workflows/") { "application/yaml" } else { "text/plain" }, uri, parts }),
                        Err(e) => Err(Box::new(rpc::Refused::new(req.answer_id(), -32002, e))),
                    };
                }
                match skills::read(&uri) {
                    Some(c) => Made::Here(json!({"contents": [c]})),
                    None => return Err(Box::new(rpc::Refused::new(req.answer_id(), -32002, format!("no resource {uri}")))),
                }
            }
            "skills/list" => {
                skills::made().await;
                Made::Here(json!({"skills": skills::list()}))
            }
            "skills/get" => {
                let p: rpc::SkillsGet = req.params()?;
                let key = p.uri.or(p.name).unwrap_or_default();
                skills::made().await;
                match skills::get(&key) {
                    Some(s) => Made::Here(s),
                    None => return Err(Box::new(rpc::Refused::new(req.answer_id(), -32002, format!("no skill {key}")))),
                }
            }
            "resources/templates/list" => {
                req.params::<rpc::Paginated>()?;
                Made::Here(json!({"resourceTemplates": templates()}))
            }
            "prompts/list" => {
                req.params::<rpc::Paginated>()?;
                Made::Here(json!({"prompts": []}))
            }
            _ => return Err(Box::new(req.unknown_method())),
        })
    }

    /// One of kiln's resources (docs/ci.md §4.4), read through the operations, so the caller
    /// reads exactly what it may: a run's logs (every leg's steps', in order), a leg's step's
    /// log, a workflow's file. Its text in parts, each as its operation gave it (none copied), for
    /// its answer's writing to join off the shard ([`Made::Contents`]; goal 10, plan 01a1a87b2dae
    /// step 5: a run's logs, up to [`RUN_LOGS`], were copied three times over on the shard as they
    /// were put together, then written out with their answer there).
    async fn read_kiln(&self, uri: &str) -> Result<Vec<String>, String> {
        let call = |name: &'static str, input: Value| crate::ops::call(self.cx(), name, input);
        let said = |(_, m): crate::ops::Fail| m;
        let parts: Vec<&str> = uri.trim_start_matches("kiln://").split('/').collect();
        match parts.as_slice() {
            ["legs", leg, "logs", step] => {
                let step: i64 = step.parse().map_err(|_| format!("{uri}: a step is its index"))?;
                Ok(vec![taken(call("ci.legs.logs", json!({"leg": leg, "step": step})).await.map_err(said)?, "text")])
            }
            ["runs", run, "logs"] => {
                let detail = call("ci.runs.get", json!({"run": run})).await.map_err(said)?;
                let mut logs = RunLogs::default();
                for l in detail.get("legs").and_then(Value::as_array).cloned().unwrap_or_default() {
                    let Some(leg) = l.get("id").and_then(Value::as_str) else { continue };
                    let name = l.get("name").and_then(Value::as_str).or_else(|| l.get("key").and_then(Value::as_str)).unwrap_or(leg);
                    let steps = call("ci.legs.get", json!({"leg": leg})).await.map_err(said)?;
                    for st in steps.get("steps").and_then(Value::as_array).cloned().unwrap_or_default() {
                        let idx = st.get("idx").and_then(Value::as_i64).unwrap_or_default();
                        let log = taken(call("ci.legs.logs", json!({"leg": leg, "step": idx})).await.map_err(said)?, "text");
                        if logs.step(name, st.get("name").and_then(Value::as_str).unwrap_or_default(), log) {
                            return Ok(logs.parts);
                        }
                    }
                }
                Ok(logs.parts)
            }
            ["workflows", owner, name, path @ ..] if !path.is_empty() => {
                let v = call("ci.workflows.get", json!({"repo": format!("{owner}/{name}"), "path": path.join("/")})).await.map_err(said)?;
                Ok(vec![taken(v, "source")])
            }
            _ => Err(format!("no resource {uri}: kiln's are kiln://runs/<id>/logs, kiln://legs/<id>/logs/<step> and kiln://workflows/<owner>/<repo>/<path>")),
        }
    }

    /// Code mode's tool `tool` (`code_search`, `code_run`) called with `args`: read as the tool's
    /// type, and its program run, on a thread of its own, not the pool's, nor the shard's (goal 10,
    /// plan 01a1a87b2dae step 5: its arguments, a program up to `code::Limits::program` long among
    /// them, were read and copied on the shard). A program waits on its calls for up to its wall
    /// clock (a minute), and their operations need the pool themselves (programs holding every file
    /// place while their calls waited for one stalled the share). Arguments that don't fit the
    /// tool's type: a tool error saying where and why, noted, as an operation's are. A program left
    /// out is refused, not run empty.
    async fn call_code(&self, tool: &str, args: Value) -> Made {
        let (cx, search) = (self.cx(), tool == "code_search");
        let ran = crate::rt::on_thread("kiln-code", move || {
            if let Some(m) = code_input(if search { "code_search" } else { "code_run" }).and_then(|i| i.fits(&args).err()) {
                return Err(m);
            }
            // Taken out of the arguments, as they were read: a string, and any JSON.
            let (program, input) = match args {
                Value::Object(mut a) => (a.remove("program"), a.remove("input")),
                _ => (None, None),
            };
            let program = match program {
                Some(Value::String(p)) => p,
                _ => String::new(),
            };
            let mode = if search { code::Mode::Search } else { code::Mode::Run { input: input.unwrap_or(Value::Null) } };
            Ok(code::run(cx, mode, &program, code::Limits::default()))
        })
        .await;
        match ran {
            Ok(Err(m)) => Made::Tool { result: misfit(&self.hub, crate::wire::unread::Wire::McpHttp, &self.caller, &format!("tools/call {tool}"), tool, &m, None).await, error: true },
            Ok(Ok(Ok(out))) => Made::Tool { result: out, error: false },
            Ok(Ok(Err(e))) => Made::Tool { result: json!({"error": e.message, "code": e.code, "calls": e.calls}), error: true },
            Err(e) => Made::Here(tool_error(&format!("the sandbox could not run: {e:#}"))),
        }
    }

    /// Operation `op`'s tool `tool` called with `args`, as the caller may (`crate::ops::call`).
    async fn call_op(&self, tool: &str, op: crate::ops::Info, args: Value) -> Made {
        // An input that doesn't fit the operation: a tool error saying where and why, so the model
        // can correct it; noted.
        if let Some(m) = crate::ops::misfit(&self.caller, op.name, &args) {
            return Made::Tool { result: misfit(&self.hub, crate::wire::unread::Wire::McpHttp, &self.caller, &format!("tools/call {tool}"), op.name, &m, None).await, error: true };
        }
        match crate::ops::call(self.cx(), op.name, args).await {
            Ok(v) => Made::Tool { result: v, error: false },
            Err((_, e)) => Made::Here(tool_error(&e)),
        }
    }
}

/// A run's logs as `kiln://runs/<id>/logs` gives them (`Server::read_kiln`), in parts as they
/// came: each step's heading and log, and a newline after a log that ends without one, up to
/// [`RUN_LOGS`], then a word on the rest.
#[derive(Default)]
struct RunLogs {
    parts: Vec<String>,
    /// Their bytes.
    len: usize,
}

impl RunLogs {
    /// Step `step` of leg `leg`, its log `log`, after the others: whether that took them past
    /// [`RUN_LOGS`], the word on the rest after it.
    fn step(&mut self, leg: &str, step: &str, log: String) -> bool {
        let ends = log.is_empty() || log.ends_with('\n');
        self.put(format!("== {leg} · {step} ==\n"));
        self.put(log);
        if !ends {
            self.put("\n".to_owned());
        }
        if self.len > RUN_LOGS {
            self.put("… (the rest: read each leg's steps with ci.legs.logs)\n".to_owned());
            return true;
        }
        false
    }

    fn put(&mut self, part: String) {
        self.len = self.len.saturating_add(part.len());
        self.parts.push(part);
    }
}

/// Field `k` of `v`, a string, taken out of it (none copied); empty where it isn't one.
fn taken(v: Value, k: &str) -> String {
    match v {
        Value::Object(mut o) => match o.remove(k) {
            Some(Value::String(s)) => s,
            _ => String::new(),
        },
        _ => String::new(),
    }
}

/// A request's result, as [`Server::handle`] made it, for [`written`] to write out with its answer.
enum Made {
    /// Small and bounded (`initialize`'s, a ping's, a skill, a tool's error said in words): written
    /// with its answer on the shard.
    Here(Value),
    /// A tool's answer: its result, which may be long (every agent's brief, a program's answer up to
    /// 4 MiB), and whether it says an error (`isError`). Its text and its answer are written on the
    /// compute pool ([`tool_answer`]).
    Tool { result: Value, error: bool },
    /// `tools/list`'s: every tool, written once ([`tools_written`]).
    Tools(Bytes),
    /// A resource of kiln's own (`kiln://…`, a run's logs up to [`RUN_LOGS`]), its text in parts:
    /// joined and written with its answer on the compute pool.
    Contents { uri: String, mime: &'static str, parts: Vec<String> },
}

/// An answer written out: its bytes, in pieces sent in order as they are (`srv::pieces`).
struct Written(Vec<Bytes>);

impl Written {
    /// `answer` written here, on the shard: a small one (a refusal, a ping's, `initialize`'s).
    fn value(answer: &Value) -> serde_json::Result<Written> {
        crate::reads::trace::encoded();
        serde_json::to_vec(answer).map(|b| Written(vec![Bytes::from(b)]))
    }

    /// `tools/list`'s answer to request `id`, as `rpc_ok(id, {"tools": [...]})` writes it, around
    /// `tools`, which every answer shares as they were written once ([`tools_written`]).
    fn tools(id: &Value, tools: Bytes) -> serde_json::Result<Written> {
        let mut head = Vec::new();
        ok_head(&mut head, id)?;
        head.extend_from_slice(br#"{"tools":"#);
        Ok(Written(vec![Bytes::from(head), tools, Bytes::from_static(b"}}")]))
    }
}

/// `made`, the result of request `id`, written out with its answer (`rpc_ok`'s JSON): on the
/// shard where it's small, else on the compute pool, so no answer's writing holds its shard (goal
/// 10, plan 01a1a87b2dae step 5; goal 9, plan 01a1a87b2cec step 3). An answer that can't be
/// written at all is the HTTP error it was ([`respond`]); one whose job was lost (it panicked) is
/// answered saying so.
async fn written(id: Value, made: Made) -> serde_json::Result<Written> {
    match made {
        Made::Here(result) => Written::value(&rpc_ok(id, result)),
        Made::Tools(tools) => Written::tools(&id, tools),
        Made::Tool { result, error } => {
            let at = id.clone();
            match crate::rt::compute(move || tool_answer(&at, result, error)).await {
                Ok(answer) => answer.map(|b| Written(vec![Bytes::from(b)])),
                Err(e) => Written::value(&rpc_ok(id, tool_error(&format!("its answer couldn't be written: {e:#}")))),
            }
        }
        Made::Contents { uri, mime, parts } => {
            let at = id.clone();
            match crate::rt::compute(move || serde_json::to_vec(&rpc_ok(at, json!({"contents": [{"uri": uri, "mimeType": mime, "text": parts.concat()}]})))).await {
                Ok(answer) => answer.map(|b| Written(vec![Bytes::from(b)])),
                Err(e) => Written::value(&rpc::Refused::new(id, rpc::INTERNAL_ERROR, format!("Internal error: the resource couldn't be written: {e:#}")).answer()),
            }
        }
    }
}

/// What `rpc_ok(id, …)`'s JSON says before its result: `{"jsonrpc":"2.0","id":<id>,"result":`
/// (and `}` after it), as serde_json writes that object, its keys in the order they're put in
/// (its `preserve_order`, which kiln's build has through hyper-quic's qlog; a build that loses it
/// fails `g10_s5_…`'s tests).
fn ok_head(out: &mut Vec<u8>, id: &Value) -> serde_json::Result<()> {
    out.extend_from_slice(br#"{"jsonrpc":"2.0","id":"#);
    serde_json::to_writer(&mut *out, id)?;
    out.extend_from_slice(br#","result":"#);
    Ok(())
}

/// The answer to request `id` that a tool's `result` is, written whole: what `rpc_ok(id, r)`
/// writes, where `r` is the tool's answer `{"content": [{"type": "text", "text": <result's
/// JSON>}], "structuredContent": <result>, "isError": <error>}` (a result that isn't an object, and
/// isn't an error, structured as `{"result": <result>}`). The result is written out once: its
/// JSON is the text, and the structured content is that JSON again, so it's copied there rather
/// than written a second time (goal 10, plan 01a1a87b2dae step 5). For the compute pool.
fn tool_answer(id: &Value, result: Value, error: bool) -> serde_json::Result<Vec<u8>> {
    let text = serde_json::to_string(&result)?;
    // The result's JSON twice (as a string, and as the structured content): its escapes and the
    // answer around it are the rest.
    let mut out = Vec::with_capacity(text.len().saturating_mul(2));
    ok_head(&mut out, id)?;
    out.extend_from_slice(br#"{"content":[{"type":"text","text":"#);
    serde_json::to_writer(&mut out, &text)?;
    out.extend_from_slice(br#"}],"structuredContent":"#);
    if error || result.is_object() {
        out.extend_from_slice(text.as_bytes());
    } else {
        out.extend_from_slice(br#"{"result":"#);
        out.extend_from_slice(text.as_bytes());
        out.push(b'}');
    }
    out.extend_from_slice(if error { br#","isError":true}}"# } else { br#","isError":false}}"# });
    Ok(out)
}

/// The body that answers `each`, a body's answers in order: one alone, a batch's in an array
/// (`rpc::reply`'s, written out), or none at all where there's none (a notification has none).
fn joined(batch: bool, each: Vec<Written>) -> Option<Vec<Bytes>> {
    if !batch || each.is_empty() {
        return each.into_iter().next().map(|w| w.0);
    }
    let mut parts = Vec::new();
    for (i, w) in each.into_iter().enumerate() {
        parts.push(Bytes::from_static(if i == 0 { b"[" } else { b"," }));
        parts.extend(w.0);
    }
    parts.push(Bytes::from_static(b"]"));
    Some(parts)
}

/// `tools/list`'s tools ([`tools_of`] every operation), written out once a process for each way
/// its server may be (with deployments, `[cd] enabled`, and their operations, or without): each
/// operation's name, summary and input type's schema are the same every time. Made and written on
/// the compute pool the first time they're asked for, and shared after (goal 10, plan
/// 01a1a87b2dae step 5; goal 9, plan 01a1a87b2cec step 3): each `tools/list` made the schemas of
/// over 300 operations and wrote them out in one poll of its shard, and every MCP client asks for
/// it as it starts.
async fn tools_written(cd: bool) -> anyhow::Result<Bytes> {
    static WITH_CD: OnceLock<Bytes> = OnceLock::new();
    static WITHOUT_CD: OnceLock<Bytes> = OnceLock::new();
    let kept = if cd { &WITH_CD } else { &WITHOUT_CD };
    if let Some(tools) = kept.get() {
        return Ok(tools.clone());
    }
    let tools = crate::rt::compute(move || serde_json::to_vec(&tools_of(crate::ops::listed(cd)))).await??;
    Ok(kept.get_or_init(|| Bytes::from(tools)).clone())
}

fn tool_error(msg: &str) -> Value {
    json!({"content": [{"type": "text", "text": msg}], "isError": true})
}

/// Every tool: code mode's two, then each operation.
pub fn tools(hub: &Hub) -> Vec<Value> {
    tools_of(crate::ops::all(hub))
}

fn tools_of(ops: Vec<crate::ops::Info>) -> Vec<Value> {
    let schema = |tool: &str| code_input(tool).map_or(Value::Null, |i| i.schema());
    let mut out = vec![
        json!({
            "name": "code_search",
            "description": "Run a JavaScript program over kiln's operation registry and return what it returns. The program sees `registry` (every operation: {name, call, summary, read_only, destructive, input}) and `skills` ({name, description}). Example: `return registry.filter(o => o.name.startsWith(\"cd.apps\")).map(o => ({call: o.call, input: o.input}))`.",
            "inputSchema": schema("code_search"),
            "annotations": {"readOnlyHint": true, "openWorldHint": false},
        }),
        json!({
            "name": "code_run",
            "description": "Run a JavaScript program that calls kiln and return what it returns: only that enters your context. Operations are async functions on `kiln` (`await kiln.cd.apps.list({health: \"Degraded\"})`, `kiln.call(\"cd.apps.get\", {app})`); a refused call throws an Error with `result`. `input` is given as `input`. Bounded: 64 MiB, 60 s, 2,000 calls, a 4 MiB answer.",
            "inputSchema": schema("code_run"),
            "annotations": {"readOnlyHint": false, "destructiveHint": true, "openWorldHint": false},
        }),
    ];
    for o in ops {
        out.push(json!({
            "name": tool_name(o.name),
            "title": o.name,
            "description": o.summary,
            "inputSchema": o.input.schema(),
            "annotations": {"readOnlyHint": o.read_only, "destructiveHint": o.destructive, "openWorldHint": false},
        }));
    }
    out
}

/// What code mode's tool `tool` takes, as an operation takes its input: its schema is the tool's
/// `inputSchema`, and each call's arguments are read as it before the program runs.
fn code_input(tool: &str) -> Option<crate::ops::Input> {
    match tool {
        "code_search" => Some(crate::ops::Input::of::<input::CodeSearch>()),
        "code_run" => Some(crate::ops::Input::of::<input::CodeRun>()),
        _ => None,
    }
}

/// Code mode's tools' inputs (a runner's own server takes [`input::CodeSearch`] too,
/// `crate::reach::mcp`).
pub mod input {
    use schemars::JsonSchema;
    use serde::Deserialize;

    #[derive(Debug, Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub struct CodeSearch {
        /// The body of an async function; `return` its answer.
        pub program: String,
    }

    #[derive(Debug, Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    pub struct CodeRun {
        /// The body of an async function; `return` its answer.
        pub program: String,
        /// Any JSON, available as `input`.
        pub input: Option<serde_json::Value>,
    }
}

/// `kiln mcp`: MCP over stdio for local clients, each message forwarded to the server's
/// `/api/mcp` and each answer written back, one JSON message a line.
pub async fn stdio(url: String, token: String) -> anyhow::Result<()> {
    use std::io::Write as _;
    let client = crate::http::client::Client::public()?;
    let (tx, rx) = async_channel::bounded::<Vec<u8>>(64);
    // stdin is read on a thread of its own: it blocks. Each line goes as it came, so the server
    // refuses one that isn't UTF-8 as it refuses what isn't JSON.
    std::thread::Builder::new().name("kiln-mcp-stdin".into()).spawn(move || {
        for line in rpc::lines(std::io::stdin().lock()) {
            if tx.send_blocking(line).is_err() {
                break;
            }
        }
    })?;
    while let Ok(line) = rx.recv().await {
        let resp = client
            .request(crate::http::client::Method::Post, &format!("{}/api/mcp", url.trim_end_matches('/')))
            .bearer(&token)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            // `agents_wait` may wait up to 10 minutes.
            .timeout(std::time::Duration::from_secs(660))
            .body(line.clone())
            .send()
            .await;
        let answer = match resp {
            Ok(r) if r.status() == 202 => continue,
            Ok(r) => r.bytes(64 << 20).await.map(|b| String::from_utf8_lossy(&b).into_owned()),
            Err(e) => Err(e),
        };
        let out = match answer {
            Ok(text) => text,
            // Each request it held is answered that kiln is unreachable; a notification isn't.
            Err(e) => {
                let body = rpc::body(&line);
                let ids = body.messages.into_iter().filter_map(|m| match m {
                    Ok(req) => req.id,
                    Err(refused) => Some(refused.id),
                });
                let answers = ids.map(|id| rpc::Refused::new(id, rpc::INTERNAL_ERROR, format!("kiln is unreachable: {e:#}")).answer()).collect();
                match rpc::reply(body.batch, answers) {
                    Some(a) => a.to_string(),
                    None => continue,
                }
            }
        };
        let mut stdout = std::io::stdout().lock();
        writeln!(stdout, "{}", out.trim())?;
        stdout.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Goal 9, plan 01a1a87b2cec step 5: a tool is found by its name with no operation's name made: for every operation,
    /// the one `tool_name` finds; none for a name that differs in a character or in length.
    #[test]
    fn g9_s5_a_tool_is_found_without_making_every_name() {
        let ops = crate::ops::listed(true);
        for op in &ops {
            let tool = tool_name(op.name);
            assert!(is_tool(op.name, &tool), "{tool}");
            let found = ops.iter().find(|o| is_tool(o.name, &tool)).map(|o| o.name);
            assert_eq!(found, ops.iter().find(|o| tool_name(o.name) == tool).map(|o| o.name), "{tool}");
        }
        assert!(is_tool("agents.list", "agents_list"));
        for not in ["agents.list", "agents_lis", "agents_listx", "agents-list", ""] {
            assert!(!is_tool("agents.list", not), "{not}");
        }
    }

    /// The operations docs/ci.md §4.1 names, each once: a row's `.x` is the last full name's
    /// area's `x` (`ci.caches.list`, `.delete`).
    fn spec_operations(doc: &str) -> Vec<String> {
        let start = doc.find("### 4.1 Routes").unwrap_or(0);
        let end = doc.get(start..).and_then(|d| d.find("### 4.2")).map_or(doc.len(), |e| start + e);
        let mut out: Vec<String> = Vec::new();
        for line in doc.get(start..end).unwrap_or_default().lines().filter(|l| l.starts_with("| ") && !l.starts_with("| Method") && !l.starts_with("| ---")) {
            let cells: Vec<String> = line.replace("\\|", "\u{1}").split('|').map(|c| c.trim().to_owned()).collect();
            let Some(names) = cells.get(3) else { continue };
            let mut last = String::new();
            for tick in names.split('`').skip(1).step_by(2) {
                let name = match tick.strip_prefix('.') {
                    Some(rest) if !last.is_empty() => format!("{}.{rest}", last.rsplit_once('.').map_or(last.as_str(), |(area, _)| area)),
                    _ => tick.to_owned(),
                };
                let dotted = name.contains('.') && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._*".contains(c));
                if dotted && !name.starts_with('.') {
                    if !out.contains(&name) {
                        out.push(name.clone());
                    }
                    last = name;
                }
            }
        }
        out
    }

    /// What code mode's `kiln` is made of: its names, and nothing to call.
    struct Listed(Vec<String>);

    impl code::Host for Listed {
        fn names(&self) -> Vec<String> {
            self.0.clone()
        }

        fn registry(&self) -> Value {
            Value::Array(Vec::new())
        }

        fn call(&self, _: &str, _: Value) -> Result<Value, Value> {
            Err(json!({"error": "not here"}))
        }
    }

    /// What §4.1 names that isn't built yet: W24's work operations, and W29's switch (docs/ci.md
    /// W29-R15), specified before it's built.
    const LEFT: &[&str] = &[
        "ci.work.gc",
        "ci.work.reap.run",
        "ci.work.status",
        "ci.work.verify",
        "ci.work.warm",
        "ci.work.why",
        "ci.workflows.disable",
        "ci.workflows.enable",
    ];

    /// W20-AC01: every operation docs/ci.md §4.1 names is in the one registry (what isn't built
    /// yet, [`LEFT`], aside), and every operation of the registry is an MCP tool and a function of
    /// code mode's `kiln` by the same name. Each is its HTTP route too, and `kiln op` runs any of
    /// them: `ops::tests` and `ci::ops::tests` check those.
    #[test]
    fn w20_ac01_every_operation_on_every_surface() -> Result<(), String> {
        let doc = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/ci.md")).map_err(|e| e.to_string())?;
        let named = spec_operations(&doc);
        assert!(named.len() > 120, "§4.1 read: {named:?}");
        let ops = crate::ops::listed(true);
        let names: Vec<&str> = ops.iter().map(|o| o.name).collect();
        let mut missing: Vec<&str> = named
            .iter()
            .map(String::as_str)
            .filter(|n| match n.strip_suffix(".*") {
                Some(area) => !names.iter().any(|o| o.starts_with(&format!("{area}."))),
                None => !names.contains(n),
            })
            .collect();
        missing.sort_unstable();
        assert_eq!(missing, LEFT, "what §4.1 names and the registry lacks");
        // Each its tool, and no two the same.
        let tools: Vec<String> = tools_of(crate::ops::listed(true)).iter().filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_owned)).collect();
        for n in &names {
            assert!(tools.contains(&tool_name(n)), "{n} has no tool");
        }
        let mut unique = tools.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), tools.len(), "two tools share a name");
        assert_eq!(tools.len(), names.len() + 2, "code_search and code_run, then one each");
        // Each a function of code mode's `kiln`, by its name.
        let all: Vec<String> = names.iter().map(|n| (*n).to_owned()).collect();
        let program = "return input.filter(n => typeof n.split('.').reduce((o, k) => o && o[k], kiln) !== 'function')";
        let out = code::run_on(std::sync::Arc::new(Listed(all.clone())), code::Mode::Run { input: json!(all) }, program, code::Limits::default()).map_err(|e| e.message)?;
        assert_eq!(out.get("result").cloned().unwrap_or(out.clone()), json!([]), "not functions of `kiln`");
        Ok(())
    }

    #[test]
    fn mcp_tokens_verify_only_with_the_key_they_were_minted_with() {
        let t = token("admin-secret", "session-42");
        assert_eq!(verify("admin-secret", &t).as_deref(), Some("session-42"));
        assert_eq!(verify("other-secret", &t), None);
        assert_eq!(verify("admin-secret", "kiln_mcp_session-42_00"), None);
        assert_eq!(verify("admin-secret", "Bearer x"), None);
    }

    #[test]
    fn every_operation_is_a_tool_with_a_valid_name() {
        let tools = tools_of(crate::ops::listed(true));
        assert!(tools.iter().any(|t| t.get("name").and_then(Value::as_str) == Some("ci_legs_exec")), "CI's operations are tools (W20-R04)");
        assert!(tools.len() > 10);
        for t in &tools {
            let name = t.get("name").and_then(Value::as_str).unwrap_or("");
            assert!(!name.is_empty() && name.len() <= 64 && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'), "{name}");
            assert!(t.get("inputSchema").and_then(|s| s.get("type")).is_some(), "{name}");
        }
    }

    fn open(id: &str) -> crate::harness::core::Update {
        crate::harness::core::Update::Open { info: Box::new(crate::harness::session::Info { id: id.into(), kind: "claude".into(), ..Default::default() }), since: None }
    }

    /// A value of the wrong type for a property whose schema is `s`: a number for a string, a
    /// string for the rest; none for one of several kinds (`anyOf`).
    fn wrong_for(s: &Value) -> Option<Value> {
        let types: Vec<&str> = match s.get("type")? {
            Value::String(t) => vec![t.as_str()],
            Value::Array(ts) => ts.iter().filter_map(Value::as_str).collect(),
            _ => return None,
        };
        if types.contains(&"string") { Some(json!(1)) } else { Some(json!("x")) }
    }

    /// Every operation (kiln's own, CI's, releases' and deployments', with deployments on)
    /// publishes its input type's schema, as an MCP tool and in code mode's registry, and a call's
    /// input is read as that type. Called through `/api/mcp`, each refuses an argument it doesn't
    /// take (its schema says `additionalProperties: false`) and one of the wrong type, as a tool
    /// error saying which (`unknown_field`, `invalid_type`) and where. One that takes nothing, or
    /// only what may be of several kinds, is given arguments that aren't an object: -32602 there,
    /// and refused by its type too (`crate::ops::misfit`, as code mode reads a call).
    #[test]
    fn every_operation_is_typed() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub_with(|c| c.cd.enabled = true).await?;
            let ops = crate::ops::all(&hub);
            let tools = tools_of(crate::ops::all(&hub));
            let registry = code::registry_of(&ops);
            anyhow::ensure!(ops.len() > 300, "{} operations", ops.len());
            let caller = Caller::owner();
            let call = |tool: &str, arguments: Value| {
                let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": arguments}}).to_string();
                let (hub, caller) = (&hub, caller.clone());
                async move { answer(hub, caller, body.as_bytes()).await }
            };
            // A tool error saying `code` at `path`.
            let refused = |a: &Option<Value>, code: &str, path: &str| {
                let at = |p: &str| a.as_ref().and_then(|a| a.pointer(p)).cloned();
                at("/result/isError") == Some(json!(true)) && at("/result/structuredContent/code") == Some(json!(code)) && at("/result/structuredContent/path") == Some(json!(path))
            };
            let mut differ = Vec::new();
            for op in &ops {
                let schema = op.input.schema();
                let name = tool_name(op.name);
                let tool = tools.iter().find(|t| t.get("name").and_then(Value::as_str) == Some(name.as_str()));
                let listed = registry.as_array().and_then(|r| r.iter().find(|o| o.get("name").and_then(Value::as_str) == Some(op.name)));
                if tool.and_then(|t| t.get("inputSchema")) != Some(&schema) || listed.and_then(|o| o.get("input")) != Some(&schema) {
                    differ.push(op.name);
                }
                anyhow::ensure!(schema.get("additionalProperties") == Some(&json!(false)), "{}", op.name);
                let a = call(&name, json!({"zz_not_a_field": 1})).await;
                anyhow::ensure!(refused(&a, "unknown_field", "/zz_not_a_field"), "{}: {a:?}", op.name);
                let wrong = schema.get("properties").and_then(Value::as_object).and_then(|p| p.iter().find_map(|(k, v)| wrong_for(v).map(|w| (k.clone(), w))));
                if let Some((field, w)) = wrong {
                    let a = call(&name, json!({ field.clone(): w })).await;
                    anyhow::ensure!(refused(&a, "invalid_type", &format!("/{field}")), "{}: {a:?}", op.name);
                } else {
                    let a = call(&name, json!("x")).await;
                    anyhow::ensure!(a.as_ref().and_then(|a| a.pointer("/error/code")) == Some(&json!(rpc::INVALID_PARAMS)), "{}: {a:?}", op.name);
                    let m = crate::ops::misfit(&caller, op.name, &json!("x"));
                    anyhow::ensure!(m.as_ref().is_some_and(|m| m.path.is_empty() && m.code() == "invalid_type"), "{}: {m:?}", op.name);
                }
            }
            anyhow::ensure!(differ.is_empty(), "published schemas that aren't their input type's: {differ:?}");
            Ok(())
        })
    }

    /// Code mode's tools are typed as the operations are: each publishes its input type's schema,
    /// which says what the hand-written one did (but for spelling, `ops::as_written_by_hand`, and
    /// `additionalProperties: false`), and a call's arguments are read as it before the program
    /// runs. An argument it doesn't take, one of the wrong type, and a program left out or
    /// misspelled (it ran empty before) are tool errors saying which and where, each noted against
    /// the agent, on its page. `code_run`'s `input` is any JSON.
    #[test]
    fn code_mode_s_tools_are_typed() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            hub.harness.ingest(&crate::harness::registry::Location::Machine("box".into()), "s1", open("s1")).await;
            let mut agent = Caller::with(crate::authz::gate::Kind::Agent, "agent:s1", None, None);
            agent.agent = Some("s1".into());
            let call = |tool: &str, arguments: Value| {
                let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": arguments}}).to_string();
                let (hub, caller) = (&hub, agent.clone());
                async move { answer(hub, caller, body.as_bytes()).await }
            };
            // A tool error saying `code` at `path`.
            let refused = |a: &Option<Value>, code: &str, path: &str| {
                let at = |p: &str| a.as_ref().and_then(|a| a.pointer(p)).cloned();
                at("/result/isError") == Some(json!(true)) && at("/result/structuredContent/code") == Some(json!(code)) && at("/result/structuredContent/path") == Some(json!(path))
            };
            // What each published before it was typed, as it was written by hand.
            let before = [
                ("code_search", json!({"type": "object", "properties": {"program": {"type": "string", "description": "The body of an async function; `return` its answer."}}, "required": ["program"]})),
                (
                    "code_run",
                    json!({"type": "object", "properties": {
                        "program": {"type": "string", "description": "The body of an async function; `return` its answer."},
                        "input": {"description": "Any JSON, available as `input`."}
                    }, "required": ["program"]}),
                ),
            ];
            let tools = tools_of(Vec::new());
            for (name, was) in before {
                let schema = tools.iter().find(|t| t.get("name") == Some(&json!(name))).and_then(|t| t.get("inputSchema")).cloned().unwrap_or_default();
                anyhow::ensure!(Some(&schema) == code_input(name).map(|i| i.schema()).as_ref(), "{name} publishes its type's schema: {schema}");
                anyhow::ensure!(schema.get("additionalProperties") == Some(&json!(false)) && crate::ops::as_written_by_hand(&schema) == was, "{name}: {schema}");
                let a = call(name, json!({"zz_not_a_field": 1})).await;
                anyhow::ensure!(refused(&a, "unknown_field", "/zz_not_a_field"), "{name}: {a:?}");
                let a = call(name, json!({"program": 1})).await;
                anyhow::ensure!(refused(&a, "invalid_type", "/program"), "{name}: {a:?}");
                let a = call(name, json!({"programm": "return 1"})).await;
                anyhow::ensure!(refused(&a, "unknown_field", "/programm"), "{name}: {a:?}");
                let a = call(name, json!({})).await;
                anyhow::ensure!(refused(&a, "missing_field", ""), "{name}: {a:?}");
            }
            let a = call("code_search", json!({"program": "return 1", "input": 2})).await;
            anyhow::ensure!(refused(&a, "unknown_field", "/input"), "code_search takes no input: {a:?}");
            let a = call("code_run", json!({"program": "return input", "input": [1, {"a": null}]})).await;
            anyhow::ensure!(a.as_ref().and_then(|a| a.pointer("/result/structuredContent/result")) == Some(&json!([1, {"a": null}])), "{a:?}");
            // Each refusal noted against the agent, on its page.
            let kept = hub.harness.list().into_iter().find(|i| i.id == "s1").and_then(|i| i.refused);
            anyhow::ensure!(kept.as_ref().map(crate::wire::unread::Kept::total) == Some(9), "{kept:?}");
            Ok(())
        })
    }

    /// `/api/mcp` answers each message it can't read as JSON-RPC 2.0 and MCP say, and notes it
    /// against the agent its token names, on its page: what isn't JSON, what isn't a request
    /// (`{}`, each of `[1,2,3]`, one without a method), a method or a tool kiln doesn't have, a
    /// list's cursor that isn't one. An argument an operation doesn't take, or of the wrong type,
    /// is a tool error saying where and why, noted too. No notification is answered, and one no
    /// client sends is noted all the same.
    #[test]
    fn what_mcp_cant_read_is_answered_as_json_rpc_says_and_noted() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            hub.harness.ingest(&crate::harness::registry::Location::Machine("box".into()), "s1", open("s1")).await;
            let mut agent = Caller::with(crate::authz::gate::Kind::Agent, "agent:s1", None, None);
            agent.agent = Some("s1".into());
            let ask = |body: &'static str| answer(&hub, agent.clone(), body.as_bytes());
            let counted = |code: &str| crate::metrics::wire().refused.get(&["mcp_http", code]);
            let (unknown, malformed) = (counted("unknown"), counted("malformed"));
            let code = |v: Option<Value>| v.and_then(|v| v.pointer("/error/code").and_then(Value::as_i64));
            anyhow::ensure!(code(ask("{").await) == Some(rpc::PARSE_ERROR));
            anyhow::ensure!(code(ask("{}").await) == Some(rpc::INVALID_REQUEST));
            let three = ask("[1,2,3]").await;
            let each = |e: &Value| e.pointer("/error/code") == Some(&json!(rpc::INVALID_REQUEST)) && e.get("id") == Some(&Value::Null);
            anyhow::ensure!(three.as_ref().and_then(Value::as_array).is_some_and(|a| a.len() == 3 && a.iter().all(each)), "{three:?}");
            anyhow::ensure!(code(ask(r#"{"jsonrpc":"2.0","id":1}"#).await) == Some(rpc::INVALID_REQUEST), "no method");
            anyhow::ensure!(code(ask(r#"{"jsonrpc":"2.0","id":2,"method":"teleport"}"#).await) == Some(rpc::METHOD_NOT_FOUND));
            anyhow::ensure!(code(ask(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"teleport"}}"#).await) == Some(rpc::INVALID_PARAMS));
            let at = |v: &Option<Value>, p: &str| v.as_ref().and_then(|v| v.pointer(p)).cloned();
            let golas = ask(r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"goals_add","arguments":{"golas":["x"]}}}"#).await;
            anyhow::ensure!(at(&golas, "/result/isError") == Some(json!(true)) && at(&golas, "/result/structuredContent/code") == Some(json!("unknown_field")) && at(&golas, "/result/structuredContent/path") == Some(json!("/golas")), "{golas:?}");
            let typed = ask(r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"goals_add","arguments":{"goals":"x"}}}"#).await;
            anyhow::ensure!(at(&typed, "/result/structuredContent/code") == Some(json!("invalid_type")) && at(&typed, "/result/structuredContent/path") == Some(json!("/goals")), "{typed:?}");
            anyhow::ensure!(ask(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).await.is_none(), "a notification isn't answered");
            anyhow::ensure!(ask(r#"{"jsonrpc":"2.0","method":"notifications/teleport"}"#).await.is_none(), "nor is one no client sends");
            anyhow::ensure!(code(ask(r#"{"jsonrpc":"2.0","id":6,"method":"tools/list","params":{"cursor":5}}"#).await) == Some(rpc::INVALID_PARAMS), "a cursor is a string");
            // Each counted, noted against the agent, on its page, and audited naming it: the
            // method, the tool and the notification `unknown`, the other nine `malformed`.
            anyhow::ensure!(counted("unknown") >= unknown + 3 && counted("malformed") >= malformed + 9, "counted");
            let kept = hub.harness.list().into_iter().find(|i| i.id == "s1").and_then(|i| i.refused);
            anyhow::ensure!(kept.as_ref().map(crate::wire::unread::Kept::total) == Some(12), "{kept:?}");
            let principal: String = hub.store.call(|c| Ok(c.query_row("SELECT principal FROM audit2 WHERE action = 'security.wire_refused' AND target = 'mcp_http' LIMIT 1", [], |r| r.get(0))?)).await?;
            anyhow::ensure!(principal == "agent:s1", "{principal}");
            Ok(())
        })
    }

    /// A body `/api/mcp` can't read whole is answered as JSON-RPC 2.0 has it, under a null id,
    /// and noted against the agent: one past the most it reads (413), and one cut short (400).
    #[test]
    fn a_body_it_cant_read_whole_is_refused_and_noted() -> anyhow::Result<()> {
        use http_body_util::BodyExt as _;
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            hub.harness.ingest(&crate::harness::registry::Location::Machine("box".into()), "s1", open("s1")).await;
            let mut agent = Caller::with(crate::authz::gate::Kind::Agent, "agent:s1", None, None);
            agent.agent = Some("s1".into());
            let said = |r: Response| async move {
                let status = r.status();
                let body = r.into_body().collect().await.map(|b| b.to_bytes()).unwrap_or_default();
                (status, serde_json::from_slice::<Value>(&body).ok())
            };
            let code = |v: &Option<Value>| v.as_ref().and_then(|v| v.pointer("/error/code")).and_then(Value::as_i64);
            // What `http` reads of a body past the most: `Limited`'s own error.
            let past = http_body_util::Limited::new(http_body_util::Full::new(bytes::Bytes::from_static(b"[1,2,3]")), 4).collect().await.map(|b| b.to_bytes());
            let (status, v) = said(respond(&hub, agent.clone(), past).await).await;
            anyhow::ensure!(status == StatusCode::PAYLOAD_TOO_LARGE && code(&v) == Some(rpc::INVALID_REQUEST) && v.as_ref().and_then(|v| v.get("id")) == Some(&Value::Null), "{status} {v:?}");
            let (status, v) = said(respond(&hub, agent.clone(), Err::<bytes::Bytes, _>("connection reset".into())).await).await;
            anyhow::ensure!(status == StatusCode::BAD_REQUEST && code(&v) == Some(rpc::PARSE_ERROR), "{status} {v:?}");
            let kept = hub.harness.list().into_iter().find(|i| i.id == "s1").and_then(|i| i.refused);
            anyhow::ensure!(kept.as_ref().map(crate::wire::unread::Kept::total) == Some(2), "{kept:?}");
            Ok(())
        })
    }

    /// Through reach (`ReachAsk`): word from a session's MCP server on a runner of what it couldn't
    /// read is noted against the session, on its page and the runner's; a call whose input doesn't
    /// fit is answered saying where and why, and noted the same way. Word of a session that runs
    /// elsewhere is refused, and not noted.
    #[test]
    fn through_reach_what_couldnt_be_read_is_noted_against_its_session() -> anyhow::Result<()> {
        use crate::reach::Question;
        use crate::wire::unread::{Code, Kept};
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            for name in ["box", "mac"] {
                hub.put_agent(crate::hub::tests::live_runner(name, "linux", "x86_64"));
            }
            hub.harness.ingest(&crate::harness::registry::Location::Machine("box".into()), "s1", open("s1")).await;
            let unread = Question::Unread { session: "s1".into(), what: "tools/call teleport".into(), code: Code::Unknown, why: "Unknown tool: teleport".into() };
            let a = runner_ask(&hub, "box", 0, &unread, &serde_json::to_value(&unread)?, None).await;
            anyhow::ensure!(a.get("ok").is_some(), "{a}");
            let elsewhere = runner_ask(&hub, "mac", 0, &unread, &serde_json::to_value(&unread)?, None).await;
            anyhow::ensure!(elsewhere.get("error").is_some(), "{elsewhere}");
            let call = Question::Call { session: "s1".into(), terminal: String::new(), name: "goals.add".into(), input: json!({"golas": ["x"]}), act: None, hand_on: None };
            let a = runner_ask(&hub, "box", 0, &call, &serde_json::to_value(&call)?, None).await;
            anyhow::ensure!(a.get("code") == Some(&json!("unknown_field")) && a.get("path") == Some(&json!("/golas")) && a.get("status") == Some(&json!(400)), "{a}");
            let session = hub.harness.list().into_iter().find(|i| i.id == "s1").and_then(|i| i.refused);
            anyhow::ensure!(session.as_ref().map(Kept::total) == Some(2), "the session's page: {session:?}");
            let runner = hub.agent_list().await.into_iter().find(|r| r.name == "box").and_then(|r| r.refused);
            anyhow::ensure!(runner.as_ref().map(Kept::total) == Some(2), "the runner's page: {runner:?}");
            let principal: String = hub.store.call(|c| Ok(c.query_row("SELECT principal FROM audit2 WHERE action = 'security.wire_refused' AND target = 'mcp_reach' LIMIT 1", [], |r| r.get(0))?)).await?;
            anyhow::ensure!(principal == "agent:s1", "{principal}");
            Ok(())
        })
    }

    /// A hub with agent session `s1` on runner `box`, as reach finds them.
    async fn session_on_box() -> anyhow::Result<Arc<Hub>> {
        let hub = crate::hub::tests::scratch_hub().await?;
        hub.put_agent(crate::hub::tests::live_runner("box", "linux", "x86_64"));
        hub.harness.ingest(&crate::harness::registry::Location::Machine("box".into()), "s1", open("s1")).await;
        Ok(hub)
    }

    /// Operation `name` called with `input` by agent session `s1` on runner `box`, through reach.
    async fn s1_calls(hub: &Arc<Hub>, name: &str, input: Value) -> anyhow::Result<Value> {
        let q = crate::reach::Question::Call { session: "s1".into(), terminal: String::new(), name: name.into(), input, act: None, hand_on: None };
        let raw = serde_json::to_value(&q)?;
        Ok(runner_ask(hub, "box", 0, &q, &raw, None).await)
    }

    /// Kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 30: an agent on a runner has the Agentfile
    /// operations as tools of its own, every one of them named in the server's answer for its MCP
    /// server; `/api/mcp` lists them too, deleting one marked destructive for clients that ask first.
    #[test]
    fn step30_agents_on_runners_have_the_agentfiles_tools() -> anyhow::Result<()> {
        use crate::reach::Question;
        crate::rt::block_on(async {
            let hub = session_on_box().await?;
            let ask = Question::Registry { session: "s1".into(), terminal: String::new() };
            let a = runner_ask(&hub, "box", 0, &ask, &serde_json::to_value(&ask)?, None).await;
            let named: Vec<&str> = a.get("agent_tools").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
            let agentfiles: Vec<&str> = crate::agentfiles::ops::list_ops().iter().map(|o| o.name).collect();
            anyhow::ensure!(!agentfiles.is_empty());
            let missing: Vec<&&str> = agentfiles.iter().filter(|n| !named.contains(*n)).collect();
            anyhow::ensure!(missing.is_empty(), "not agents' tools: {missing:?} (named: {named:?})");
            let listed = answer(&hub, Caller::owner(), br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#).await;
            let tools = listed.as_ref().and_then(|l| l.pointer("/result/tools")).and_then(Value::as_array).cloned().unwrap_or_default();
            for n in &agentfiles {
                anyhow::ensure!(tools.iter().any(|t| t.get("name") == Some(&json!(tool_name(n)))), "/api/mcp has no tool for {n}");
            }
            let delete = tools.iter().find(|t| t.get("name") == Some(&json!("agentfiles_delete")));
            anyhow::ensure!(delete.and_then(|t| t.pointer("/annotations/destructiveHint")) == Some(&json!(true)), "{delete:?}");
            Ok(())
        })
    }

    /// Step 30: an agent on a runner keeps, reads, changes, restores and lists an Agentfile through
    /// reach (its delete, destructive, waits on its person's click: P5.6), each call answered as its operation answers it, the Agentfile its person's (the
    /// owner's, on a kiln nobody else signs in to). One Shards refuses is refused in Shards' words and
    /// kept nowhere, and checking it answers what Shards said. Whose an agent reaches is
    /// `agentfiles::tests`'.
    #[test]
    fn step30_an_agent_on_a_runner_round_trips_an_agentfile() -> anyhow::Result<()> {
        const V1: &str = "FROM ubuntu:24.04\nAGENT main FROM ./agent\nCMD [\"claude\"]\n";
        const V2: &str = "FROM ubuntu:24.04\nAGENT main FROM ./agent\nAGENT helper FROM ./helper\nCMD [\"claude\"]\n";
        const INVALID: &str = "FROM ubuntu:24.04\nFORM ubuntu\n";
        const SAID: &str = "dockerfile parse error on line 2: unknown instruction: FORM";
        crate::rt::block_on(async {
            let hub = session_on_box().await?;
            let at = |v: &Value, p: &str| v.pointer(p).cloned().unwrap_or(Value::Null);
            let made = s1_calls(&hub, "agentfiles.create", json!({"name": "claude", "text": V1})).await?;
            let id = at(&made, "/ok/agentfile/id").as_str().unwrap_or_default().to_owned();
            anyhow::ensure!(!id.is_empty() && at(&made, "/ok/agentfile/version") == json!(1) && at(&made, "/ok/agentfile/owner") == json!("owner"), "{made}");
            let refused = s1_calls(&hub, "agentfiles.create", json!({"name": "claude-invalid", "text": INVALID})).await?;
            let refusal = at(&refused, "/error");
            anyhow::ensure!(at(&refused, "/status") == json!(422) && refusal.as_str().is_some_and(|e| e.starts_with(&format!("Shards refuses this Agentfile: {SAID}"))), "{refused}");
            let checked = s1_calls(&hub, "agentfiles.check", json!({"text": INVALID})).await?;
            let said = at(&checked, "/ok/diagnostics/0/message");
            anyhow::ensure!(at(&checked, "/ok/checked") == json!(true) && at(&checked, "/ok/diagnostics/0/severity") == json!("error") && said.as_str().is_some_and(|m| m.starts_with(SAID)), "{checked}");
            let got = s1_calls(&hub, "agentfiles.get", json!({"id": id})).await?;
            anyhow::ensure!(at(&got, "/ok/text") == json!(V1) && at(&got, "/ok/version") == json!(1), "{got}");
            let v2 = s1_calls(&hub, "agentfiles.update", json!({"id": id, "text": V2})).await?;
            anyhow::ensure!(at(&v2, "/ok/agentfile/version") == json!(2), "{v2}");
            let vs = s1_calls(&hub, "agentfiles.versions", json!({"id": id})).await?;
            let listed: Vec<Value> = at(&vs, "/ok/versions").as_array().into_iter().flatten().map(|v| at(v, "/version")).collect();
            anyhow::ensure!(listed == [json!(2), json!(1)], "{vs}");
            let v3 = s1_calls(&hub, "agentfiles.restore", json!({"id": id, "version": 1})).await?;
            anyhow::ensure!(at(&v3, "/ok/agentfile/version") == json!(3) && at(&v3, "/ok/agentfile/text") == json!(V1), "{v3}");
            let list = s1_calls(&hub, "agentfiles.list", json!({})).await?;
            let ids: Vec<Value> = at(&list, "/ok/agentfiles").as_array().into_iter().flatten().map(|a| at(a, "/id")).collect();
            anyhow::ensure!(ids == [json!(id)], "{list}");
            // A delete is destructive: an agent's waits on its person's click, and one working on its own,
            // serving no person's turn, has no one to ask (kiln plan 01a1dd2e8618733a87f2793aab1322a8 P5.6).
            let gone = s1_calls(&hub, "agentfiles.delete", json!({"id": id})).await?;
            anyhow::ensure!(at(&gone, "/status") == json!(403) && at(&gone, "/error").as_str().is_some_and(|e| e.contains("needs its person's click")), "{gone}");
            let after = s1_calls(&hub, "agentfiles.get", json!({"id": id})).await?;
            anyhow::ensure!(at(&after, "/ok/version") == json!(3), "kept: {after}");
            Ok(())
        })
    }

    /// An agent kiln runs is told who it is and how its goal stack and plans work; anyone else
    /// hears what kiln is.
    #[test]
    fn an_agent_hears_who_it_is_and_of_its_goals_and_plans() {
        let mut agent = Caller::with(crate::authz::gate::Kind::Agent, "agent:01a14ab9", None, None);
        agent.agent = Some("01a14ab9693976deb6ff6825f7da1c42".into());
        let told = instructions(&agent);
        assert!(told.starts_with(INSTRUCTIONS) && told.contains("You are kiln agent 01a14ab9693976deb6ff6825f7da1c42") && told.contains("goals_add") && told.contains("plans_run"), "{told}");
        assert_eq!(instructions(&Caller::owner()), INSTRUCTIONS);
        assert!(skills::list().iter().any(|s| s.get("name").and_then(Value::as_str) == Some("kiln-plans")), "the skill the instructions name is there");
    }

    /// Goal 9, plan 01a1a87b2cec step 3: `agents_list` through `/api/mcp`, its briefs and its JSON made in turns of the
    /// shard's (goal 10's), answers whole: its text is its structured result's JSON, which lists every agent the caller
    /// sees, in the registry's order, each one's brief; and the answer is that, as JSON.
    #[test]
    fn g9_s3_agents_list_through_mcp_is_answered_whole() -> anyhow::Result<()> {
        use http_body_util::BodyExt as _;
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            for id in ["s1", "s2", "s3"] {
                hub.harness.ingest(&crate::harness::registry::Location::Machine("box".into()), id, open(id)).await;
            }
            let body = bytes::Bytes::from_static(br#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"agents_list","arguments":{}}}"#);
            let r = respond(&hub, Caller::owner(), Ok(body)).await;
            anyhow::ensure!(r.status() == StatusCode::OK && r.headers().get(http::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()) == Some("application/json"), "{:?}", r.headers());
            let answer: Value = serde_json::from_slice(&r.into_body().collect().await.map(|b| b.to_bytes()).unwrap_or_default())?;
            anyhow::ensure!(answer.get("id") == Some(&json!(7)) && answer.pointer("/result/isError") == Some(&json!(false)), "{answer}");
            let structured = answer.pointer("/result/structuredContent").cloned().unwrap_or_default();
            let text: Value = serde_json::from_str(answer.pointer("/result/content/0/text").and_then(Value::as_str).unwrap_or_default())?;
            anyhow::ensure!(text == structured, "its text is its result's JSON: {text} against {structured}");
            let want: Vec<Value> = hub.harness.list().iter().filter(|i| i.helper.is_none()).map(crate::harness::wait::brief).collect();
            anyhow::ensure!(structured.get("agents") == Some(&Value::Array(want)) && want_len(&structured) == 3, "{structured}");
            Ok(())
        })
    }

    fn want_len(v: &Value) -> usize {
        v.get("agents").and_then(Value::as_array).map_or(0, Vec::len)
    }

    /// A tool's answer as it was made before goal 10's step 5, the result written out as its text
    /// and kept as its structured content (`{"result": …}` for one that isn't an object): what
    /// [`tool_answer`] is held to.
    fn tool_ok_as_before(v: Value) -> Value {
        let text = serde_json::to_string(&v).unwrap_or_default();
        json!({"content": [{"type": "text", "text": text}], "structuredContent": if v.is_object() { v } else { json!({"result": v}) }, "isError": false})
    }

    /// A tool's error with a structured answer (a misfit's, a program's), as it was made before.
    fn tool_error_value_as_before(v: Value) -> Value {
        let text = serde_json::to_string(&v).unwrap_or_default();
        json!({"content": [{"type": "text", "text": text}], "structuredContent": v, "isError": true})
    }

    /// Goal 10, plan 01a1a87b2dae step 5: a tool's answer, its result written out once (on the
    /// compute pool), is the bytes its answer's JSON was when the result was written out as its
    /// text and then again, with that text, as the answer (on the shard): for results of every
    /// kind (an object whose keys aren't in order, strings that need escapes, numbers of each kind,
    /// arrays, null), an error and not, under ids of each kind.
    #[test]
    fn g10_s5_a_tool_s_answer_is_the_bytes_it_was() -> anyhow::Result<()> {
        let results = [
            json!({"agents": [{"id": "s1", "summary": "a \"quoted\" line\nthen a tab\t, a \\, a bell \u{7}, é and 😀 </script>", "cost_usd": 0.1, "files_changed": 3}], "z": null, "a": [true, false]}),
            json!({"result": {"nested": {"deep": [{"k": "v"}]}}, "calls": [{"name": "ci.runs.list", "ok": true}]}),
            json!({}),
            json!([]),
            json!([1, -2, 2.5, 1e300, -0.000_001, 12_345_678_901_234_567_890_u64, "x"]),
            json!("a string \"alone\"\r\n"),
            json!(42),
            json!(true),
            Value::Null,
        ];
        let ids = [json!(7), json!(-1), json!(1.5), json!("a1"), json!("q\"u\\o\nte"), Value::Null];
        for id in &ids {
            for r in &results {
                for error in [false, true] {
                    let before = if error { tool_error_value_as_before(r.clone()) } else { tool_ok_as_before(r.clone()) };
                    let want = serde_json::to_vec(&rpc_ok(id.clone(), before))?;
                    let got = tool_answer(id, r.clone(), error)?;
                    anyhow::ensure!(got == want, "{id} {r} {error}: {} against {}", String::from_utf8_lossy(&got), String::from_utf8_lossy(&want));
                }
            }
        }
        Ok(())
    }

    /// Goal 10, plan 01a1a87b2dae step 5 (goal 9, plan 01a1a87b2cec step 3): `tools/list`, its
    /// tools made and written once (on the compute pool) for each way a server may be, deployments
    /// on and off, and shared by every answer, answers the bytes it did when each call made and
    /// wrote them on its shard, under each kind of id; and nothing of it is encoded on the shard.
    #[test]
    fn g10_s5_tools_list_is_written_once_and_answers_as_it_did() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            for cd in [false, true] {
                let hub = crate::hub::tests::scratch_hub_with(move |c| c.cd.enabled = cd).await?;
                let mut shared: Option<Bytes> = None;
                for id in [json!(1), json!("t-2"), json!(3)] {
                    let body = json!({"jsonrpc": "2.0", "id": id, "method": "tools/list", "params": {}}).to_string();
                    let (parts, traced) = crate::reads::trace::traced(answers(&hub, Caller::owner(), rpc::body(body.as_bytes()))).await;
                    let parts = parts?.unwrap_or_default();
                    let want = serde_json::to_vec(&rpc_ok(id.clone(), json!({"tools": tools(&hub)})))?;
                    anyhow::ensure!(parts.concat() == want, "cd {cd}, id {id}: {}", String::from_utf8_lossy(&parts.concat()));
                    anyhow::ensure!(traced.encoded == 0, "cd {cd}, id {id}: encoded on the shard: {traced:?}");
                    // The tools, as every answer shares them: written once.
                    let list = parts.get(1).cloned().unwrap_or_default();
                    anyhow::ensure!(shared.as_ref().is_none_or(|s| s.as_ptr() == list.as_ptr() && s.len() == list.len()), "cd {cd}, id {id}: written again");
                    shared = Some(list);
                }
            }
            Ok(())
        })
    }

    /// Goal 10, plan 01a1a87b2dae step 5: `agents_list` through `/api/mcp`, its answer written on
    /// the compute pool, is the bytes its answer was when its result was written out as its text,
    /// and then again with it as the answer, on its shard, and none of it is encoded on the shard.
    /// So is a program's (`code_run`), and a batch's: a ping, `agents_list`, a message refused, a
    /// notification (no answer), `tools/list` and a call whose arguments don't fit (noted), in
    /// order.
    #[test]
    fn g10_s5_answers_written_off_the_shard_are_the_bytes_they_were() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let hub = crate::hub::tests::scratch_hub().await?;
            for id in ["s1", "s2", "s3"] {
                hub.harness.ingest(&crate::harness::registry::Location::Machine("box".into()), id, open(id)).await;
            }
            let listed = crate::ops::call(crate::ops::Cx { hub: Arc::clone(&hub), caller: Caller::owner() }, "agents.list", json!({})).await.map_err(|(s, m)| anyhow::anyhow!("{s} {m}"))?;
            anyhow::ensure!(want_len(&listed) == 3, "{listed}");
            let ask = |body: String| {
                let hub = &hub;
                async move { crate::reads::trace::traced(answers(hub, Caller::owner(), rpc::body(body.as_bytes()))).await }
            };
            let (parts, traced) = ask(r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"agents_list","arguments":{}}}"#.to_owned()).await;
            let want = serde_json::to_vec(&rpc_ok(json!(7), tool_ok_as_before(listed.clone())))?;
            let got = parts?.unwrap_or_default().concat();
            anyhow::ensure!(got == want, "agents_list: {} against {}", String::from_utf8_lossy(&got), String::from_utf8_lossy(&want));
            anyhow::ensure!(traced.encoded == 0, "agents_list's answer encoded on the shard: {traced:?}");
            // A program's answer.
            let program = json!({"jsonrpc": "2.0", "id": "p", "method": "tools/call", "params": {"name": "code_run", "arguments": {"program": "return input", "input": [1, {"a": "\"b\""}]}}});
            let (parts, _) = ask(program.to_string()).await;
            let want = serde_json::to_vec(&rpc_ok(json!("p"), tool_ok_as_before(json!({"result": [1, {"a": "\"b\""}], "calls": []}))))?;
            let got = parts?.unwrap_or_default().concat();
            anyhow::ensure!(got == want, "code_run: {} against {}", String::from_utf8_lossy(&got), String::from_utf8_lossy(&want));
            // A batch.
            let batch = r#"[{"jsonrpc":"2.0","id":1,"method":"ping"},{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"agents_list","arguments":{}}},{"jsonrpc":"2.0","id":3},{"jsonrpc":"2.0","method":"notifications/initialized"},{"jsonrpc":"2.0","id":4,"method":"tools/list"},{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"goals_add","arguments":{"golas":["x"]}}}]"#;
            let misfit = crate::ops::misfit(&Caller::owner(), "goals.add", &json!({"golas": ["x"]})).map(|m| m.answer("goals.add"));
            anyhow::ensure!(misfit.is_some(), "goals.add takes no `golas`");
            let want = serde_json::to_vec(&Value::Array(vec![
                rpc_ok(json!(1), json!({})),
                rpc_ok(json!(2), tool_ok_as_before(listed)),
                rpc::Refused::new(json!(3), rpc::INVALID_REQUEST, "Invalid Request: no method").answer(),
                rpc_ok(json!(4), json!({"tools": tools(&hub)})),
                rpc_ok(json!(5), tool_error_value_as_before(misfit.unwrap_or_default())),
            ]))?;
            let (parts, _) = ask(batch.to_owned()).await;
            let got = parts?.unwrap_or_default().concat();
            anyhow::ensure!(got == want, "the batch: {} against {}", String::from_utf8_lossy(&got), String::from_utf8_lossy(&want));
            // A batch of notifications alone has no answer.
            let (parts, _) = ask(r#"[{"jsonrpc":"2.0","method":"notifications/initialized"}]"#.to_owned()).await;
            anyhow::ensure!(parts?.is_none(), "a notification isn't answered");
            Ok(())
        })
    }

    /// Goal 10, plan 01a1a87b2dae step 5: a body is read as it was, whole or in pieces, on the
    /// compute pool (the first, and bodies learned slow to read) and on the shard (bodies learned
    /// quick to read); what reading one is expected to take grows with its length at the rate
    /// learned, a sample weighing an eighth, and is past any bound before one was read.
    #[test]
    fn g10_s5_a_body_is_read_alike_wherever_it_is_read() -> anyhow::Result<()> {
        let learned = Expect::nothing_yet();
        anyhow::ensure!(learned.expected(0) == u64::MAX && learned.expected(1) == u64::MAX, "the first is read off the shard: dearer than any round trip to the pool");
        learned.learn(1_000, 5_000);
        anyhow::ensure!(learned.expected(2_000) == 10_000, "{}", learned.expected(2_000));
        // Bytes 1,000 − 125 + 1,125; nanoseconds 5,000 − 625 + 625: 2.5 ns a byte.
        learned.learn(9_000, 5_000);
        anyhow::ensure!(learned.expected(2_000) == 5_000, "{}", learned.expected(2_000));
        crate::rt::block_on(async {
            let program = "x".repeat(4 << 10);
            let bodies = [
                json!([{"jsonrpc": "2.0", "id": 1, "method": "ping"}, {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "code_run", "arguments": {"program": program}}}, {"jsonrpc": "2.0", "method": "notifications/initialized"}, 7]).to_string(),
                r#"{"jsonrpc":"2.0","id":"a","method":"tools/list"}"#.to_owned(),
                "{ not json".to_owned(),
                "[]".to_owned(),
            ];
            for body in &bodies {
                let whole = rpc::body(body.as_bytes());
                let (a, b) = body.as_bytes().split_at_checked(body.len() / 2).unwrap_or_default();
                // Nothing learned: the first off the shard. A nanosecond a MiB: on the shard, whatever its length.
                // A second a byte: off it, whatever its length.
                let (first, quick, slow) = (Expect::nothing_yet(), Expect::nothing_yet(), Expect::nothing_yet());
                quick.learn(1 << 20, 1);
                slow.learn(1, 1_000_000_000);
                for (expect, at) in [(&first, "the first, on the compute pool"), (&quick, "on the shard"), (&slow, "on the compute pool")] {
                    let read = read_body(expect, bytes::Buf::chain(Bytes::copy_from_slice(a), Bytes::copy_from_slice(b))).await;
                    anyhow::ensure!(read.batch == whole.batch && read.messages == whole.messages, "{at}: {body}");
                    let read = read_body(expect, Bytes::copy_from_slice(body.as_bytes())).await;
                    anyhow::ensure!(read.batch == whole.batch && read.messages == whole.messages, "{at}, whole: {body}");
                }
                anyhow::ensure!(first.expected(1 << 30) < u64::MAX, "a read off the shard teaches it");
            }
            Ok(())
        })
    }

    /// Goal 10, plan 01a1a87b2dae step 5: a run's logs, put together in parts as they came and
    /// joined off the shard, are the text they were when each step was copied in on the shard:
    /// logs that end in a newline and that don't, empty ones, and logs past [`RUN_LOGS`], after
    /// which the rest is a word on it.
    #[test]
    fn g10_s5_a_run_s_logs_in_parts_are_the_text_they_were() {
        fn as_before(steps: &[(&str, &str, String)]) -> String {
            let mut out = String::new();
            for (leg, step, log) in steps {
                out.push_str(&format!("== {leg} · {step} ==\n{log}"));
                if !out.ends_with('\n') {
                    out.push('\n');
                }
                if out.len() > RUN_LOGS {
                    out.push_str("… (the rest: read each leg's steps with ci.legs.logs)\n");
                    return out;
                }
            }
            out
        }
        let long = "y".repeat(RUN_LOGS);
        let runs: [Vec<(&str, &str, String)>; 4] = [
            vec![],
            vec![("build", "checkout", "ok\n".to_owned()), ("build", "make", "no newline".to_owned()), ("test", "empty", String::new())],
            vec![("build", "make", long.clone()), ("test", "after", "never read".to_owned())],
            vec![("build", "a", "x\n".to_owned()), ("build", "b", long), ("build", "c", "z".to_owned())],
        ];
        for steps in &runs {
            let mut logs = RunLogs::default();
            for (leg, step, log) in steps {
                if logs.step(leg, step, log.clone()) {
                    break;
                }
            }
            assert_eq!(logs.parts.concat(), as_before(steps), "{} steps", steps.len());
            assert_eq!(logs.len, logs.parts.iter().map(String::len).sum::<usize>());
        }
    }

    #[test]
    fn start_latency_registry_answer_matches_direct_assembly_and_caches_size() {
        for cd in [false, true] {
            let (val, size) = registry_answer(cd);
            assert_eq!(size, val.to_string().len());
            assert_eq!(val.get("registry"), Some(&code::registry_of(&crate::ops::listed(cd))));
            let (again, again_size) = registry_answer(cd);
            assert_eq!(val, again);
            assert_eq!(size, again_size);
        }
    }
}
