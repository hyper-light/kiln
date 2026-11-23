//! Harnesses that speak the Agent Client Protocol (ACP: JSON-RPC 2.0 over stdio, as Zed and
//! other editors drive agents): Gemini CLI (`gemini --acp`), opencode (`opencode acp`), Goose
//! (`goose acp`), Amp through its ACP adapter, and any other ACP agent. kiln is the client: it
//! opens (or loads) a session, sends prompts, streams the agent's messages, thoughts, tool calls
//! (with diffs) and plan, answers its permission requests, switches modes and cancels turns.
//!
//! kiln advertises no file-system or terminal capabilities, so agents use their own tools.
//! Steering waits for the turn unless Devin advertises its mid-turn prompt extension.
//! Antigravity's ACP server takes a message into its turn too: it answers the prompt the message
//! joined at once, and gives the whole turn's usage with the last (agy 1.5.14,
//! docs/research/agy-acp/steer-1.5.14-macos-arm64.log).
//!
//! Devin CLI (`devin acp`) uses this adapter too, including ACP's session config options.
//!
//! So does Cursor's CLI (`agent acp`, cursor.com/docs/cli/acp): its questions
//! (`cursor/ask_question`) and plans to approve (`cursor/create_plan`), requests of its own that it
//! waits on, are a person's to answer, and its to-dos (`cursor/update_todos`) are the session's.
//!
//! And the Antigravity CLI's own ACP server (`agy acp`, agy 1.5 or newer): it signs in with the ACP
//! method kiln keeps for it on its machine (`sign_in`) before its session opens, and starts again
//! on a sign-in from kiln, as agy reads its credentials as it starts.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::core::{Baseline, Core, Effect};
use super::model::{
    AlwaysOption, Approval, Body, ChoiceAnswer, Command, Control, ControlKind, ControlOption, Decision, Delivery, ExitInfo, FileDiff, Level, ModeOption, ModelOption, Question, QuestionOption,
    QueueItem, SendMode, Inventory, Known, SlashCommand, Status, StatusItem, Task, Todo, ToolCall, ToolKind, ToolStatus, OUTPUT_MAX, choices_of, clip_json, clip_middle, sort_catalog,
};

/// What a session of it can do, said when it starts (and again after an in-place upgrade).
pub(super) const FEATURES: &[&str] = &["send_now", "queue", "interrupt", "set_mode", "resume", "attachments", "switch_harness", "own_edits", "remove_task", "limits", "limits_asked"];
/// What it turns on or off once it runs, as the agent says what it takes (steering; its model,
/// effort and speed options): kept as they were across an in-place upgrade.
pub(super) const LEARNED: &[&str] = &["steer", "queue_steer", "set_model", "set_effort", "set_speed"];

mod catalog;

#[cfg(not(test))]
pub(super) fn warm_models() {
    catalog::warm_models();
}

#[cfg(test)]
mod config_tests;
#[cfg(test)]
mod live_tests;

/// kiln's own commands for an ACP agent.
fn acp_extras(account: bool) -> Vec<SlashCommand> {
    let mut commands = vec![
        SlashCommand::control("export", "The conversation as Markdown", "", "Session", json!({"type": "control", "id": "export", "value": {"client": "{client}"}})),
        SlashCommand::view("status", "The agent and what it can do", "Session", "status"),
        SlashCommand::view("model", "The model and mode", "Model & mode", "model"),
        SlashCommand::view("diff", "What this agent changed", "Context", "changes"),
        SlashCommand::control("restart", "Start the agent again", "", "Kiln", json!({"type": "restart"})),
        SlashCommand::view("new", "Start another agent", "Kiln", "new_agent"),
        SlashCommand::view("terminal", "A shell in this agent's folder, on its machine", "Kiln", "terminal").aka(&["shell"]),
        SlashCommand::view("screen", "The agent's own terminal interface, in its folder", "Kiln", "screen"),
        SlashCommand::view("goals", "Goals one after another: each sent once the one before is done", "Kiln", "goals"),
    ];
    if account {
        commands.push(SlashCommand::view("login", "Sign in to the harness on this machine", "Session", "login"));
        commands.push(SlashCommand::view("logout", "Sign out of the harness on this machine", "Session", "logout"));
    }
    commands
}

/// `known`, the models a session knows, with what `catalog` says of each (a default where `known` has none, its efforts
/// where `known` has none for it), and those it alone has.
fn with_catalog(known: &mut Vec<ModelOption>, catalog: Vec<ModelOption>) {
    let keep_default = known.iter().any(|m| m.default);
    for mut model in catalog {
        if keep_default {
            model.default = false;
        }
        match known.iter_mut().find(|m| m.id == model.id) {
            Some(kept) => {
                kept.default |= model.default;
                if kept.efforts.is_empty() {
                    kept.efforts = model.efforts;
                }
            }
            None => known.push(model),
        }
    }
}

/// What an ACP agent cannot do from kiln.
const UNSUPPORTED: &str = "This agent's protocol (ACP) has no way to manage its MCP servers or skills from kiln.";

/// The agent's own status, from what initialize says: who it is, its protocol and what it can do.
fn status_rows(init: &Value) -> Vec<StatusItem> {
    let mut rows = Vec::new();
    let mut push = |group: &str, label: &str, value: String| {
        if !value.is_empty() {
            rows.push(StatusItem { group: group.to_owned(), label: label.to_owned(), value, tone: None });
        }
    };
    let s = |p: &str| init.pointer(p).and_then(Value::as_str).unwrap_or("").to_owned();
    let yes = |p: &str| if init.pointer(p).and_then(Value::as_bool) == Some(true) { "yes".to_owned() } else { "no".to_owned() };
    push("Agent", "Name", if s("/agentInfo/title").is_empty() { s("/agentInfo/name") } else { s("/agentInfo/title") });
    push("Agent", "Version", s("/agentInfo/version"));
    push("Agent", "Protocol", init.get("protocolVersion").map(|v| format!("ACP {v}")).unwrap_or_default());
    push("Capabilities", "Resume sessions", yes("/agentCapabilities/loadSession"));
    push("Capabilities", "Images", yes("/agentCapabilities/promptCapabilities/image"));
    push("Capabilities", "Audio", yes("/agentCapabilities/promptCapabilities/audio"));
    push("Capabilities", "MCP over HTTP", yes("/agentCapabilities/mcpCapabilities/http"));
    let auth: Vec<String> = init.get("authMethods").and_then(Value::as_array).into_iter().flatten().filter_map(|m| m.get("name").or_else(|| m.get("id")).and_then(Value::as_str).map(str::to_owned)).collect();
    push("Account", "Sign-in methods", auth.join(", "));
    rows
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum Pending {
    Initialize,
    Capabilities,
    Session,
    Refresh,
    RefreshNew,
    Prompt(String),
    SetMode(String),
    SetModel(String),
    SetConfig(Option<String>, bool),
    /// Cursor's `authenticate` with the sign-in it has on its machine, after a sign-in in kiln.
    Authenticate,
    /// Antigravity's `authenticate` with the sign-in method kiln keeps for it, before its session
    /// opens.
    SignIn,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Ask {
    rpc: Value,
    /// (option id, kind) as the agent offered them.
    options: Vec<(String, String)>,
    /// A request of Cursor's own it waits on, rather than one to go ahead.
    #[serde(default)]
    cursor: Option<CursorAsk>,
}

/// Cursor's requests that wait on a person (cursor.com/docs/cli/acp, "Cursor extension methods").
#[derive(Debug, Clone, Serialize, Deserialize)]
enum CursorAsk {
    /// `cursor/ask_question`: each question's id and words, and its options (id, label).
    Questions(Vec<(String, String, Vec<(String, String)>)>),
    /// `cursor/create_plan`.
    Plan,
}

/// Cursor's ACP extension methods: its blocking requests and its to-dos.
const CURSOR_ASK_QUESTION: &str = "cursor/ask_question";
const CURSOR_CREATE_PLAN: &str = "cursor/create_plan";
const CURSOR_UPDATE_TODOS: &str = "cursor/update_todos";
/// The sign-in Cursor's ACP server offers: the one its CLI has on its machine (`agent login`).
const CURSOR_LOGIN: &str = "cursor_login";

/// Its whole state is plain data, written out when this process re-executes itself (an in-place
/// upgrade) and read back by the next image, which goes on with the same process.
#[derive(Serialize, Deserialize)]
pub struct Acp {
    next_id: u64,
    pending: HashMap<u64, Pending>,
    asks: HashMap<String, Ask>,
    session: Option<String>,
    resume: Option<String>,
    /// The prompt in flight (its client id).
    prompting: Option<String>,
    /// Devin's injected prompts share the original turn's result and usage.
    #[serde(default)]
    prompt_result: Option<Value>,
    /// CP-T3.2: a cancel notification ends only when every prompt in that turn has answered.
    #[serde(default)]
    cancelling: bool,
    #[serde(default)]
    steering: Option<bool>,
    /// Legacy buffered messages, adopted into kiln's durable queue before doing more work
    /// (CP-T3.2). New messages wait in `Core::state.queue`, never only in this adapter.
    waiting: Vec<QueueItem>,
    can_load: bool,
    /// The folders a person gave the session past its own (`harness::overrides`), as it sees them: each session it
    /// opens names them where it says it takes them ([`Self::dirs_capable`]).
    #[serde(default)]
    dirs: Vec<String>,
    /// It says it takes more folders as a session opens: ACP's `sessionCapabilities.additionalDirectories`, on
    /// `session/new`, `session/load` and `session/resume` alone (agentclientprotocol.com, Session Setup).
    #[serde(default)]
    dirs_capable: bool,
    /// The agent takes images in prompts.
    images: bool,
    /// The event being streamed into, per kind of chunk.
    cur_agent: Option<String>,
    cur_thought: Option<String>,
    cur_user: Option<String>,
    /// This run's tag, in the ids of the events it makes ([`super::core::run_tag`]).
    #[serde(default = "super::core::run_tag")]
    run: String,
    seq: u64,
    notice_seq: u64,
    /// The files each tool call changes, with their text before it (from its diff content).
    befores: HashMap<String, Vec<(String, Option<String>)>>,
    /// kiln's Bypass: every request to go ahead is answered yes by kiln, at once.
    bypass: bool,
    /// The MCP servers its session is given (kiln's own, `crate::reach::mcp`).
    #[serde(default)]
    mcp: Vec<Value>,
    /// The conversation so far, in words, given with the first message it sends (a session that
    /// went on here from another machine, `super::moving`, or from another harness).
    #[serde(default)]
    context: Option<String>,
    /// Config options replace the older model and mode setters when the agent offers them.
    #[serde(default)]
    config: Vec<Value>,
    #[serde(default)]
    has_config: bool,
    /// Requested settings, applied one by one before the first prompt (model before effort).
    #[serde(default)]
    settings: Vec<(String, String)>,
    /// Later startup setters can reset the mode; no prompt may escape its requested permission.
    #[serde(default)]
    startup_mode: Option<String>,
    /// Settings received together wait for each reply, since one can change the next's choices.
    #[serde(default)]
    changes: Vec<(String, Value)>,
    #[serde(default)]
    configuring: Option<u64>,
    /// A rejected startup value is retried after signing in, when its choices can change.
    #[serde(default)]
    applying: Option<(String, String)>,
    #[serde(default)]
    failed_setting: Option<String>,
    /// Older images handed over sessions that were already open.
    #[serde(default = "ready")]
    ready: bool,
    /// A startup request refused while the process still lives; a sign-in can retry it, while
    /// Restart replaces the process. None once it exits (CP-T3.2).
    #[serde(default)]
    startup_refusal: Option<Pending>,
    #[serde(default)]
    replaying: bool,
    /// Its account can be managed through kiln's existing account card.
    #[serde(default)]
    account: bool,
    /// A sign-in reloads credentials once the current turn and its requests have finished.
    #[serde(default)]
    refresh: bool,
    /// Only a new conversation with no prompt or history may be replaced after signing in.
    #[serde(default)]
    empty: bool,
    /// The speed the session had (`Spec::speed`: a restart, a move), set once it's ready where
    /// the model in use has a `speed` option.
    #[serde(default)]
    speed_start: Option<String>,
    /// A `/compact` it was sent: its turn is a compaction (Devin says nothing else of one).
    #[serde(default)]
    compact_prompt: Option<String>,
    /// The compaction it says is under way (`compaction_update`), by its id.
    #[serde(default)]
    compaction: Option<String>,
    /// Requests to go ahead from a subagent a person paused (the request's id and its params),
    /// unanswered until they resume it (`hold::paused`), then asked again as they came.
    #[serde(default)]
    held_asks: Vec<(Value, Value)>,
    /// Its harness (`Spec::kind`): Devin's own extensions are Devin's alone. Empty in an older
    /// image's state, where `account` meant Devin.
    #[serde(default)]
    kind: String,
    /// The sign-ins it offers (`initialize`'s `authMethods`, by id).
    #[serde(default)]
    auth: Vec<String>,
    /// Cursor's to-dos' ids, in `state.todos`' order (`cursor/update_todos` merges by them).
    #[serde(default)]
    todo_ids: Vec<String>,
    /// Where it sees its project, in a microVM that sees it elsewhere than this machine
    /// (`sandbox::isolated::Seen`): its session opens there.
    #[serde(default)]
    seen: Option<crate::sandbox::isolated::Seen>,
    /// The ACP sign-in method it authenticates with before its session opens, where it offers that
    /// one: the one kiln keeps for it on its machine (Antigravity's, `super::kinds::agy_sign_in`).
    /// None: its own.
    #[serde(default)]
    sign_in: Option<String>,
    /// It runs on this machine, in no microVM or container: its account's profile, where its usage
    /// limits are read from, is this machine's (agy-t3code A55).
    #[serde(default)]
    local: bool,
    /// The usage an answer of the turn under way gave before its own prompt's answer came
    /// (Antigravity gives a steered turn's with its last answer): the turn's, where its own has none.
    #[serde(default)]
    turn_usage: Option<Value>,
}

fn ready() -> bool {
    true
}

/// kiln's own permission modes, for agents whose own all keep their checks: kiln asks you, or
/// kiln answers every request to go ahead itself.
pub const KILN_ASK: &str = "kiln-ask";

/// opencode reports its subagents (child sessions) to a client that asks for them in its
/// capabilities' `_meta`, each by this notification (an ACP extension's, so `_` first).
const OPENCODE_CHILDREN: &str = "opencode/child-session-updates";
const OPENCODE_CHILD_UPDATE: &str = "opencode/session/child_update";
pub const KILN_BYPASS: &str = "kiln-bypass";

/// The config option an agent offers its speeds as (Devin's Standard and Fast, on the models that
/// go faster): kiln's speed (`Meta::speeds`), not a control of its own.
const SPEED: &str = "speed";

fn kiln_ask() -> ModeOption {
    ModeOption { id: KILN_ASK.into(), label: "Ask".into(), description: "Ask before anything the agent asks to do".into(), dangerous: false }
}

fn kiln_bypass() -> ModeOption {
    ModeOption { id: KILN_BYPASS.into(), label: "Bypass".into(), description: "kiln approves everything the agent asks to do".into(), dangerous: true }
}

/// The modes kiln can start an agent in before the agent says its own: kiln's (it asks you, or
/// approves everything itself), which every ACP agent takes.
pub(super) fn kiln_modes() -> Vec<ModeOption> {
    vec![kiln_ask(), kiln_bypass()]
}

impl Acp {
    pub(crate) fn retained_input_ids(&self) -> Vec<super::admission::LegacyFlight> { self.pending.iter().filter_map(|(request, pending)| match pending { Pending::Prompt(id) => Some(super::admission::LegacyFlight { id: id.clone(), protocol: super::admission::FlightProtocol::Acp, request: Some(*request) }), _ => None }).collect() }
    pub fn new(resume: Option<String>) -> Self {
        let empty = resume.is_none();
        Self {
            next_id: 0,
            pending: HashMap::new(),
            asks: HashMap::new(),
            session: None,
            resume,
            prompting: None,
            prompt_result: None,
            cancelling: false,
            steering: None,
            waiting: Vec::new(),
            can_load: false,
            dirs: Vec::new(),
            dirs_capable: false,
            images: false,
            cur_agent: None,
            cur_thought: None,
            cur_user: None,
            run: super::core::run_tag(),
            seq: 0,
            notice_seq: 0,
            befores: HashMap::new(),
            bypass: false,
            mcp: Vec::new(),
            context: None,
            config: Vec::new(),
            has_config: false,
            settings: Vec::new(),
            startup_mode: None,
            changes: Vec::new(),
            configuring: None,
            applying: None,
            failed_setting: None,
            ready: false,
            startup_refusal: None,
            replaying: false,
            account: false,
            refresh: false,
            empty,
            speed_start: None,
            compact_prompt: None,
            compaction: None,
            held_asks: Vec::new(),
            kind: String::new(),
            auth: Vec::new(),
            todo_ids: Vec::new(),
            seen: None,
            sign_in: None,
            local: false,
            turn_usage: None,
        }
    }

    /// Devin, whose catalog of models and mid-turn prompts are its own.
    fn devin(&self) -> bool {
        self.kind == "devin" || (self.kind.is_empty() && self.account)
    }

    /// The Antigravity CLI (`agy acp`), which reads its credentials as it starts.
    fn agy(&self) -> bool {
        self.kind == "antigravity"
    }

    pub fn from_spec(spec: &super::session::Spec) -> Self {
        let mut a = Self::new(spec.resume.clone()).with_mode(spec.mode.as_deref());
        // Signed in and out through kiln's account card (`crate::accounts`).
        a.account = matches!(spec.kind.as_str(), "devin" | "cursor" | "antigravity");
        a.kind.clone_from(&spec.kind);
        for (category, value) in [("model", &spec.model), ("thought_level", &spec.effort)] {
            if let Some(v) = value.as_ref().filter(|v| !v.is_empty()) {
                a.settings.push((category.into(), v.clone()));
            }
        }
        a.speed_start.clone_from(&spec.speed);
        a.seen = crate::sandbox::isolated::Seen::of(spec);
        a.dirs = spec.dirs.iter().map(|d| d.at.clone()).collect();
        a.local = spec.isolation.is_none() && spec.container.is_none();
        a
    }

    /// The sign-in its account's usage limits are read with: Antigravity's, on this machine, the
    /// method it authenticates with (agy-t3code A52, A55; Google's own where kiln keeps none).
    fn quota(&self) -> Option<kiln_ci::agy::Method> {
        if !self.agy() || !self.local {
            return None;
        }
        kiln_ci::agy::Method::parse(self.sign_in.as_deref().unwrap_or(kiln_ci::agy::Method::OauthPersonal.id()))
    }

    /// Signs in with this ACP sign-in method before it opens its session, where it offers that one.
    pub fn with_sign_in(mut self, method: Option<String>) -> Self {
        self.sign_in = method;
        self
    }

    /// `params` of a session it opens, with the session's folders past its own where it takes them (each must be
    /// absolute, and the whole list is sent each time: agentclientprotocol.com, Session Setup).
    fn opening(&self, mut params: Value) -> Value {
        if self.dirs_capable && !self.dirs.is_empty()
            && let Some(o) = params.as_object_mut()
        {
            o.insert("additionalDirectories".into(), json!(self.dirs));
        }
        params
    }

    /// The folders a person gave the session changed (`harness::overrides`): kept for the sessions it opens, and how
    /// it takes them, in its own words.
    pub fn dirs_changed(&mut self, dirs: &[super::overrides::Dir]) -> super::overrides::Taking {
        use super::overrides::Taking;
        self.dirs = dirs.iter().map(|d| d.at.clone()).collect();
        let name = super::kinds::Kind::get(&self.kind).map_or(self.kind.as_str(), |k| k.name);
        if self.dirs_capable {
            Taking::NextStart(format!("{name} takes more folders as its session opens (ACP's additionalDirectories, on session/new, load and resume alone): it opens its session again with them, its conversation going on"))
        } else if self.kind == "gemini" {
            Taking::NextStart("Gemini CLI takes more folders as it starts (--include-directories)".to_owned())
        } else {
            Taking::Nothing(format!("{name} takes no more folders over ACP (its initialize lists no sessionCapabilities.additionalDirectories) and keeps its tools to none kiln sets: kiln's scope holds the calls it asks about"))
        }
    }

    /// The folder it works in, as it sees it ([`Self::seen`]).
    fn cwd(&self, core: &Core) -> String {
        crate::sandbox::isolated::said(self.seen.as_ref(), &core.state.cwd)
    }

    /// The conversation so far, in words, to give with the first message it sends.
    pub fn offer_context(&mut self, text: Option<String>) {
        self.context = text.filter(|t| !t.is_empty());
    }

    /// The conversation it was offered went with a message (or it was offered none).
    pub fn seeded(&self) -> bool {
        self.context.is_none()
    }

    /// Its session gets these MCP servers (ACP's `mcpServers`, stdio).
    pub fn offer_mcp(&mut self, servers: Vec<Value>) {
        self.mcp = servers;
    }

    /// Starts in this mode: kiln's Bypass goes on at once (the agent's own modes it is told of).
    pub fn with_mode(mut self, mode: Option<&str>) -> Self {
        self.bypass = mode == Some(KILN_BYPASS);
        if let Some(m) = mode.filter(|m| !m.is_empty() && *m != KILN_BYPASS && *m != KILN_ASK) {
            self.startup_mode = Some(m.into());
            self.settings.push(("mode".into(), m.into()));
        }
        self
    }

    fn request(&mut self, core: &mut Core, kind: Pending, method: &str, params: Value) {
        self.next_id += 1;
        self.pending.insert(self.next_id, kind);
        core.write(&json!({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params}));
    }

    fn notify(core: &mut Core, method: &str, params: Value) {
        core.write(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    fn notice(&mut self, core: &mut Core, level: Level, text: impl Into<String>) {
        self.notice_seq += 1;
        core.upsert(&format!("notice-{}-{}", self.run, self.notice_seq), None, Body::Notice { level, text: text.into() });
    }

    fn busy(&self, core: &Core) -> bool {
        self.prompting.is_some() || self.pending.values().any(|p| matches!(p, Pending::Initialize | Pending::Session | Pending::Refresh | Pending::RefreshNew | Pending::SetMode(_) | Pending::SetModel(_) | Pending::SetConfig(_, _) | Pending::Authenticate | Pending::SignIn)) || !core.state.approvals.is_empty()
    }

    fn settle(&self, core: &mut Core) {
        core.settle_status(self.prompting.is_some());
    }

    /// CP-T3.2: adopt an older image's startup/cancel buffer once. The durable queue's copy may
    /// have been edited; a message already sent or taken back must never be brought back.
    fn restore_waiting(&mut self, core: &mut Core) -> bool {
        if self.waiting.is_empty() {
            return false;
        }
        for m in std::mem::take(&mut self.waiting).into_iter().rev() {
            if core.state.delivery.get(&m.id).is_some_and(|d| matches!(d, Delivery::Sent | Delivery::Started | Delivery::Completed | Delivery::Cancelled) || (*d == Delivery::Queued && core.get(&m.id).is_none())) {
                core.state.queue.retain(|q| q.id != m.id);
                continue;
            }
            let m = match core.state.queue.iter().position(|q| q.id == m.id) {
                Some(pos) => core.state.queue.remove(pos),
                None => m,
            };
            core.state.queue.retain(|q| q.id != m.id);
            self.show(core, &m, Delivery::Queued);
            core.state.queue.insert(0, m);
        }
        core.touch_state();
        true
    }

    /// Waiting input is durable, and is shown queued until the harness actually gets it.
    fn queue(&mut self, core: &mut Core, m: QueueItem, first: bool) {
        self.show(core, &m, Delivery::Queued);
        if first {
            core.state.queue.insert(0, m);
        } else {
            core.state.queue.push(m);
        }
        core.touch_state();
    }

    /// CP-T3.2: startup can fail while the ACP process stays alive. Leave its durable input
    /// queued and expose the same restartable state as a process that could not start.
    fn startup_failed(&mut self, core: &mut Core, request: Pending, text: String) {
        self.ready = false;
        self.startup_refusal = Some(request);
        self.replaying = false;
        self.notice(core, Level::Error, text.clone());
        core.state.exit = Some(ExitInfo::now(None, Some(text)));
        core.state.doing = None;
        core.set_status(Status::Exited);
        core.touch_state();
    }

    /// The streamed message or thought stops growing (a tool call or the turn's end came).
    fn close_streams(&mut self, core: &mut Core) {
        for id in [self.cur_agent.take(), self.cur_thought.take(), self.cur_user.take()].into_iter().flatten() {
            if let Some(e) = core.get_mut(&id) {
                match &mut e.body {
                    Body::Assistant { streaming, .. } | Body::Thinking { streaming, .. } => *streaming = false,
                    _ => {}
                }
            }
        }
    }

    pub fn start(&mut self, core: &mut Core) {
        self.restore_waiting(core);
        self.replaying = self.resume.is_some() && core.events().any(|e| matches!(e.body, Body::User { .. } | Body::Assistant { .. }));
        core.meta.features = FEATURES.iter().map(|s| (*s).to_owned()).collect();
        core.touch_meta();
        // kiln's commands until the agent lists its own.
        if core.meta.commands.is_empty() {
            core.meta.commands = sort_catalog(acp_extras(self.account));
        }
        // ACP has no way to report MCP servers, skills, plugins or plan limits: Antigravity's are read
        // from Google (agy-t3code A55).
        let limits = if super::agy_quota::ask(core, self.quota(), false) { Known::Loading } else { Known::Unsupported };
        core.state.inventory = Inventory { mcp: Known::Unsupported, skills: Known::Unsupported, plugins: Known::Unsupported, limits };
        core.touch_state();
        self.initialize(core, Pending::Initialize);
    }

    fn initialize(&mut self, core: &mut Core, kind: Pending) {
        self.request(
            core,
            kind,
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false, "session": {"configOptions": {"boolean": {}}, "compaction": {}}, "_meta": {OPENCODE_CHILDREN: true}},
                "clientInfo": {"name": "kiln", "version": env!("CARGO_PKG_VERSION")},
            }),
        );
    }

    fn capabilities(&mut self, core: &mut Core, result: &Value) {
        // Antigravity's takes a message into its turn whatever it advertises (agy 1.5.14).
        let steering = (self.devin() && result.pointer("/agentCapabilities/_meta/cognition.ai~1midTurnPrompts").and_then(Value::as_bool) == Some(true)) || self.agy();
        self.steering = Some(steering);
        core.meta.features.retain(|f| f != "steer" && f != "queue_steer");
        if steering {
            core.meta.features.extend(["steer".into(), "queue_steer".into()]);
        }
        core.touch_meta();
    }

    pub fn tick(&mut self, core: &mut Core) {
        if self.restore_waiting(core) {
            self.next(core);
        }
        if self.devin() && self.steering.is_none() && self.session.is_some() && !self.pending.values().any(|p| matches!(p, Pending::Initialize)) && core.state.status != Status::Exited {
            // Older images did not retain this capability; initialize leaves Devin's session intact.
            self.steering = Some(false);
            self.initialize(core, Pending::Capabilities);
        }
    }

    pub fn exited(&mut self, core: &mut Core, code: Option<i32>, error: Option<String>) {
        self.restore_waiting(core);
        self.close_streams(core);
        self.prompting = None;
        self.prompt_result = None;
        self.cancelling = false;
        self.startup_refusal = None;
        self.pending.clear();
        self.asks.clear();
        self.held_asks.clear();
        self.compact_prompt = None;
        self.compaction = None;
        self.turn_usage = None;
        core.state.approvals.clear();
        core.state.exit = Some(ExitInfo::now(code, error));
        core.state.doing = None;
        core.state.turn_started = None;
        core.set_status(Status::Exited);
        core.touch_state();
    }

    // ------------------------------------------------------------------ commands

    pub fn command(&mut self, core: &mut Core, cmd: Command) {
        self.restore_waiting(core);
        core.shown_queued(&cmd);
        match cmd {
            Command::Admit { token, epoch, .. } | Command::MailAck { token, epoch, .. } => core.refuse_owner_mail(Some(token), epoch),
            Command::MailPeers { epoch, .. } => core.refuse_owner_mail(None, epoch),
            Command::MailHandoff { client, .. } => { let epoch = core.state.epoch; core.refuse_owner_mail(None, epoch); core.reply(client, serde_json::json!({"error":{"code":super::state_view::Error::Unreadable}})); },
            Command::Send { id, text, mode, attachments, overrides, reply_to, .. } => {
                // Its go-back is kiln's (`harness::goback`): a checkpoint anchors the prompt's
                // moment so "restore files to here" reaches back to it.
                core.effects.push(Effect::Checkpoint { at: Core::now() });
                self.send(core, QueueItem { id, text, at: Core::now(), attachments, overrides, reply_to }, mode);
            }
            Command::QueueEdit { id, text, attachments } => {
                if let Some(q) = core.state.queue.iter_mut().find(|q| q.id == id) {
                    q.text = text;
                    if let Some(a) = attachments { q.attachments = a; }
                    core.touch_state();
                }
            }
            Command::QueueRemove { id } => {
                core.state.queue.retain(|q| q.id != id);
                core.touch_state();
            }
            Command::QueueMove { id, index } => {
                if let Some(pos) = core.state.queue.iter().position(|q| q.id == id) {
                    let item = core.state.queue.remove(pos);
                    let index = index.min(core.state.queue.len());
                    core.state.queue.insert(index, item);
                    core.touch_state();
                }
            }
            Command::QueueSendNow { id } => {
                if let Some(pos) = core.state.queue.iter().position(|q| q.id == id) {
                    let item = core.state.queue.remove(pos);
                    core.touch_state();
                    self.send(core, item, SendMode::Now);
                }
            }
            Command::QueueSteer { id } => {
                if self.steering == Some(true)
                    && let Some(pos) = core.state.queue.iter().position(|q| q.id == id)
                {
                    let item = core.state.queue.remove(pos);
                    core.touch_state();
                    self.send(core, item, SendMode::Steer);
                }
            }
            Command::Approve { id, decision, message, always, answers, choices } => self.answer(core, &id, decision, message, always, choices_of(answers, choices)),
            Command::Interrupt => self.cancel(core),
            Command::SetMode { mode } => self.change(core, "mode".into(), json!(mode)),
            Command::SetModel { model, .. } => self.change(core, "model".into(), json!(model)),
            Command::SetEffort { effort } => self.change(core, "thought_level".into(), json!(effort)),
            Command::SetSpeed { speed } => self.set_speed(core, &speed),
            Command::Suggest { client, .. } => core.reply(client, json!({"suggestions": []})),
            // kiln exports the conversation from its timeline.
            Command::Control { id, value } if id == "export" => {
                let client = value.as_ref().and_then(|v| v.get("client")).and_then(Value::as_str).unwrap_or("").to_owned();
                core.reply(client, json!({"title": "Conversation", "text": core.export(), "format": "markdown", "filename": "conversation.md"}));
            }
            Command::Control { id, .. } if id == "account" && self.account => {
                if self.quota().is_some() {
                    super::agy_quota::interrupt(&super::agy_quota::profile());
                }
                if core.state.status != Status::Exited || self.startup_refusal.is_some() {
                    self.refresh = true;
                    self.next(core);
                }
            }
            // Its go-back is kiln's where its own ends (`harness::goback`).
            Command::Control { id, value } if super::goback::control(core, &id, value.as_ref()) => {}
            Command::Control { id, value } => {
                if id.starts_with("acp:")
                    && let Some(value) = value
                {
                    self.change(core, id, value);
                }
            }
            Command::StopTask { .. } | Command::StopTasks | Command::Restart | Command::ForceStop | Command::Snapshot | Command::MoveTo { .. } | Command::Moving { .. } | Command::HandedOver { .. } | Command::OwnEdits { .. } | Command::RemoveTask { .. } | Command::Override { .. } | Command::Agentenv { .. } | Command::Reset { .. } => {}
            // A pause's commands are the session's (`harness::pause`).
            Command::Resume | Command::AutoResume { .. } | Command::PauseAt { .. } | Command::MaxSubagents { .. } | Command::MoveOnLimit { .. } | Command::LimitHold { .. } | Command::Pause { task: None, .. } | Command::Perms { task: None, .. } | Command::Branch { .. } => {}
            Command::Pause { on, task: Some(task) } => self.pause_subagent(core, &task, on),
            Command::Perms { perms, task: Some(task) } => {
                if !super::hold::set_perms(core, &task, perms) {
                    self.notice(core, Level::Warn, "Not limited: it has no such subagent.");
                }
            }
            // An ACP agent reports no MCP servers or skills of its own (its client hands it MCP
            // servers when the session opens); its commands run as "/name args" messages.
            Command::SkillRun { name, args, id, mode } => {
                let name = name.trim().trim_start_matches('/').to_owned();
                if name.is_empty() {
                    return;
                }
                let text = match args.as_deref().map(str::trim).filter(|a| !a.is_empty()) {
                    Some(a) => format!("/{name} {a}"),
                    None => format!("/{name}"),
                };
                self.send(core, QueueItem { id: id.unwrap_or_else(crate::util::new_id), text, at: Core::now(), attachments: Vec::new(), overrides: None, reply_to: None }, mode);
            }
            Command::SkillView { client, .. } | Command::McpAuth { client, .. } => core.reply(client, json!({"error": UNSUPPORTED})),
            Command::StateRead { client, .. } => core.reply(client, json!({"error": {"code": super::state_view::Error::Unreadable}})),
            Command::AtState { client, .. } => core.reply(client, json!({"error": {"code": super::state_view::Error::Unreadable}})),
            Command::McpAdd { client, .. } | Command::McpRemove { client, .. } => match client.filter(|c| !c.is_empty()) {
                Some(c) => core.reply(c, json!({"ok": false, "error": UNSUPPORTED})),
                None => self.notice(core, Level::Warn, UNSUPPORTED),
            },
            Command::McpEnable { .. } | Command::McpReconnect { .. } => self.notice(core, Level::Warn, UNSUPPORTED),
            Command::McpRefresh => {}
            Command::SkillsReload => core.skills_changed(),
        }
    }

    /// What runs beside an ACP agent: the read of Antigravity's usage limits (agy-t3code A55).
    pub fn run_done(&mut self, core: &mut Core, job: &str, _code: Option<i32>, output: &str) {
        let Some(method) = self.quota().filter(|_| job == super::agy_quota::JOB) else { return };
        super::agy_quota::landed(core, method, output);
        if let Some(p) = super::pause::checked(core, Core::now()) {
            self.go_on(core, p);
        }
    }

    /// A pause's limit should have reset: Antigravity's usage limits are read anew (agy-t3code A55;
    /// the answer goes to `pause::checked`). False where it has none to read.
    pub fn check_limits(&mut self, core: &mut Core) -> bool {
        super::agy_quota::ask(core, self.quota(), true)
    }

    fn account_refresh(&mut self, core: &mut Core) -> bool {
        if !self.refresh {
            return false;
        }
        if self.busy(core) || (core.state.status == Status::Exited && self.startup_refusal.is_none()) {
            return true;
        }
        self.refresh = false;
        // Antigravity reads its credentials (and the sign-in method kiln keeps for it) as it starts.
        if self.agy() {
            core.effects.push(Effect::Restart { resume_at: None });
            return true;
        }
        if let Some(refused) = self.startup_refusal.take() {
            core.state.exit = None;
            core.set_status(Status::Starting);
            core.touch_state();
            if matches!(refused, Pending::Initialize) {
                self.initialize(core, Pending::Initialize);
                return true;
            }
        }
        // Cursor takes a sign-in made since it started only through `authenticate`, which finds it
        // on its machine (with none there it opens no browser: `Kind::launch` says so).
        if self.auth.iter().any(|a| a == CURSOR_LOGIN) {
            self.request(core, Pending::Authenticate, "authenticate", json!({"methodId": CURSOR_LOGIN}));
            return true;
        }
        self.reopen(core);
        true
    }

    /// Opens its session once it's initialized (and signed in): the one it resumes where it can load
    /// one, else a new one.
    fn open_session(&mut self, core: &mut Core) {
        let cwd = self.cwd(core);
        match self.resume.clone().filter(|_| self.can_load) {
            Some(sid) => {
                // Its own session, loaded: the conversation in words (a crashed session's
                // resume carries them for an agent that can't load) would say it twice.
                self.context = None;
                self.session = Some(sid.clone());
                core.state.harness_session = Some(sid.clone());
                let params = self.opening(json!({"sessionId": sid, "cwd": cwd, "mcpServers": self.mcp}));
                self.request(core, Pending::Session, "session/load", params);
            }
            None => {
                if self.resume.is_some() {
                    let how = if self.context.is_some() { "starting a new one, given the conversation in words" } else { "starting a new one" };
                    self.notice(core, Level::Warn, format!("This agent cannot load earlier sessions; {how}."));
                }
                let params = self.opening(json!({"cwd": cwd, "mcpServers": self.mcp}));
                self.request(core, Pending::Session, "session/new", params);
            }
        }
    }

    /// Its session opened again after a sign-in, as it is now: loaded where it can be, else anew.
    fn reopen(&mut self, core: &mut Core) {
        if self.ready && self.startup_mode.is_none() && !core.state.mode.is_empty() && core.state.mode != KILN_ASK && core.state.mode != KILN_BYPASS {
            self.startup_mode = Some(core.state.mode.clone());
        }
        self.ready = false;
        self.replaying = core.events().any(|e| matches!(e.body, Body::User { .. } | Body::Assistant { .. }));
        let cwd = self.cwd(core);
        match self.session.clone() {
            Some(s) if self.can_load => {
                let params = self.opening(json!({"sessionId": s, "cwd": cwd, "mcpServers": self.mcp}));
                self.request(core, Pending::Refresh, "session/load", params);
            }
            Some(_) => self.notice(core, Level::Error, "This agent cannot reload its account in an open session."),
            None => {
                let params = self.opening(json!({"cwd": cwd, "mcpServers": self.mcp}));
                self.request(core, Pending::RefreshNew, "session/new", params);
            }
        }
    }

    fn change(&mut self, core: &mut Core, id: String, value: Value) {
        if !self.ready && let Some(category) = self.failed_setting.as_deref()
            && (id == category || id.strip_prefix("acp:").is_some_and(|id| self.config_id(category).as_deref() == Some(id)))
            && let Some(value) = value.as_str()
        {
            self.applying = Some((category.into(), value.into()));
            if category == "mode" {
                self.startup_mode = Some(value.into());
            }
        }
        self.changes.push((id, value));
        self.next_change(core);
    }

    fn next_change(&mut self, core: &mut Core) -> bool {
        if self.changes.is_empty() {
            return false;
        }
        if self.refresh || self.session.is_none() || (!self.ready && self.failed_setting.is_none()) || self.pending.values().any(|p| matches!(p, Pending::Initialize | Pending::Session | Pending::Refresh | Pending::RefreshNew | Pending::SetMode(_) | Pending::SetModel(_) | Pending::SetConfig(_, _) | Pending::Authenticate | Pending::SignIn)) {
            return true;
        }
        while !self.changes.is_empty() {
            let (id, value) = self.changes.remove(0);
            if let Some(config) = id.strip_prefix("acp:") {
                if self.set_option(core, config, value) {
                    return true;
                }
                continue;
            }
            let Some(value) = value.as_str() else { continue };
            if id == "mode" {
                if self.local_mode(core, value) {
                    if !self.ready && self.failed_setting.as_deref() == Some("mode") && self.startup_mode.as_deref() == Some(value) {
                        self.failed_setting = None;
                        self.applying = None;
                        self.configured(core);
                        return true;
                    }
                    continue;
                }
                self.bypass = false;
            }
            if self.config_id(&id).is_some() {
                if self.set_config(core, &id, value) {
                    return true;
                }
            } else if !self.has_config && let Some(s) = self.session.clone() {
                match id.as_str() {
                    "mode" => self.request(core, Pending::SetMode(value.into()), "session/set_mode", json!({"sessionId": s, "modeId": value})),
                    "model" => self.request(core, Pending::SetModel(value.into()), "session/set_model", json!({"sessionId": s, "modelId": value})),
                    _ => continue,
                }
                return true;
            }
        }
        false
    }

    fn local_mode(&mut self, core: &mut Core, mode: &str) -> bool {
        if mode != KILN_BYPASS && mode != KILN_ASK {
            return false;
        }
        // kiln's own: the agent's mode stays as it is.
        self.bypass = mode == KILN_BYPASS;
        core.state.mode = mode.into();
        core.touch_state();
        if self.bypass {
            core.effects.push(Effect::AllowBypass);
            // Requests to go ahead; what Cursor asks a person (a question, a plan) stays theirs.
            let waiting: Vec<String> = self.asks.iter().filter(|(_, a)| a.cursor.is_none()).map(|(id, _)| id.clone()).collect();
            for id in waiting {
                self.answer(core, &id, Decision::Allow, None, None, None);
            }
        }
        true
    }

    fn config_id(&self, category: &str) -> Option<String> {
        self.config.iter().filter(|c| c.get("category").and_then(Value::as_str) == Some(category) && c.get("type").and_then(Value::as_str) == Some("select") && c.get("currentValue").and_then(Value::as_str).is_some()).find_map(|c| c.get("id").and_then(Value::as_str).map(str::to_owned))
    }

    /// The category picks the prominent selector; every other option remains a regular control.
    fn config_options(&mut self, core: &mut Core, options: &[Value]) {
        self.has_config = true;
        self.config = options.to_vec();
        let mut known = std::mem::take(&mut core.meta.models);
        // The catalog kiln knows of its models (Devin's; Antigravity's, `catalog::agy_catalog`): each one's efforts,
        // which its session says for the one in use alone.
        let catalog = if self.devin() { Some("devin") } else if self.agy() { Some("antigravity") } else { None };
        if let Some(catalog) = catalog {
            with_catalog(&mut known, super::kinds::models_of(catalog));
        }
        core.meta.modes.clear();
        core.meta.efforts.clear();
        core.meta.controls.retain(|c| !c.id.starts_with("acp:"));
        core.state.control_values.retain(|id, _| !id.starts_with("acp:"));
        core.meta.features.retain(|f| f != "set_model" && f != "set_effort" && f != "set_speed");
        // Its speeds are kiln's own selector (the head's bolt), not a control.
        let speed = self.speed_option();
        match &speed {
            Some((standard, faster)) => {
                let current = self.config.iter().find(|c| c.get("id").and_then(Value::as_str) == Some(SPEED)).and_then(|c| c.get("currentValue")).and_then(Value::as_str).unwrap_or_default();
                core.state.speed = if current == standard { String::new() } else { current.to_owned() };
                core.meta.speeds.clone_from(faster);
                core.meta.features.push("set_speed".into());
            }
            None => {
                core.state.speed.clear();
                core.meta.speeds.clear();
            }
        }
        let mut primary = std::collections::HashSet::new();
        for c in options {
            let Some(id) = c.get("id").and_then(Value::as_str) else { continue };
            if id == SPEED && speed.is_some() {
                continue;
            }
            let category = c.get("category").and_then(Value::as_str).unwrap_or("");
            let current = c.get("currentValue").cloned().unwrap_or(Value::Null);
            let kind = match c.get("type").and_then(Value::as_str) {
                Some("select") if current.is_string() => ControlKind::Select,
                Some("boolean") if current.is_boolean() => ControlKind::Toggle,
                _ => continue,
            };
            let choices = config_choices(c);
            let prominent = kind == ControlKind::Select && matches!(category, "model" | "mode" | "thought_level") && primary.insert(category);
            if prominent {
                match category {
                    "model" => {
                        core.meta.models = choices.iter().map(|o| ModelOption { id: o.id.clone(), label: o.label.clone(), description: o.description.clone(), efforts: known.iter().find(|m| m.id == o.id).map(|m| m.efforts.clone()).unwrap_or_default(), default: known.iter().find(|m| m.id == o.id).is_some_and(|m| m.default), speeds: known.iter().find(|m| m.id == o.id).map(|m| m.speeds.clone()).unwrap_or_default() }).collect();
                        core.state.model = current.as_str().unwrap_or_default().to_owned();
                        core.meta.features.push("set_model".into());
                    }
                    "mode" => {
                        core.meta.modes = choices.iter().map(|o| ModeOption { id: o.id.clone(), label: o.label.clone(), description: o.description.clone(), dangerous: o.dangerous }).collect();
                        if !self.bypass {
                            core.state.mode = current.as_str().unwrap_or_default().to_owned();
                        }
                    }
                    "thought_level" => {
                        core.meta.efforts = choices;
                        core.state.effort = current.as_str().unwrap_or_default().to_owned();
                        core.meta.features.push("set_effort".into());
                    }
                    _ => {}
                }
                continue;
            }
            let key = format!("acp:{id}");
            core.state.control_values.insert(key.clone(), current.clone());
            core.meta.controls.push(Control {
                id: key,
                group: match category { "mode" => "Permissions", "thought_level" => "Thinking", "model" | "model_config" => "Model", _ => "Session" }.into(),
                label: c.get("name").and_then(Value::as_str).unwrap_or(id).into(),
                description: c.get("description").and_then(Value::as_str).unwrap_or_default().into(),
                kind,
                options: choices,
                value: Some(current),
                dangerous: false,
                per_turn: false,
                requires: None,
                scope: Default::default(),
                input: None,
            });
        }
        if !primary.contains("model") {
            core.state.model.clear();
        }
        if !primary.contains("thought_level") {
            core.state.effort.clear();
        }
        if let Some(model) = core.meta.models.iter_mut().find(|m| m.id == core.state.model) {
            model.efforts = core.meta.efforts.iter().map(|e| e.id.clone()).collect();
        }
        if !primary.contains("mode") {
            core.meta.modes.push(kiln_ask());
            core.state.mode = KILN_ASK.into();
        }
        if !core.meta.modes.iter().any(|m| m.dangerous) {
            core.meta.modes.push(kiln_bypass());
        }
        if self.bypass {
            core.state.mode = KILN_BYPASS.into();
        }
        // Its go-back (rewind, restore files, branch, fork) is kiln's own (`harness::goback`).
        super::goback::declare(core);
        core.touch_meta();
        core.touch_state();
    }

    fn set_option(&mut self, core: &mut Core, id: &str, value: Value) -> bool {
        let Some(s) = self.session.clone() else { return false };
        let Some(c) = self.config.iter().find(|c| c.get("id").and_then(Value::as_str) == Some(id)) else { return false };
        let boolean = match c.get("type").and_then(Value::as_str) {
            Some("boolean") if c.get("currentValue").is_some_and(Value::is_boolean) => true,
            Some("select") if c.get("currentValue").is_some_and(Value::is_string) => false,
            _ => return false,
        };
        let valid = if boolean { value.is_boolean() } else { value.as_str().is_some_and(|v| config_choices(c).iter().any(|o| o.id == v)) };
        if !valid {
            self.notice(core, Level::Warn, format!("The agent does not offer that value for {id}."));
            return false;
        }
        let params = if boolean {
            json!({"sessionId": s, "configId": id, "type": "boolean", "value": value})
        } else {
            json!({"sessionId": s, "configId": id, "value": value})
        };
        let category = c.get("category").and_then(Value::as_str).filter(|category| self.config_id(category).as_deref() == Some(id)).map(str::to_owned);
        let bypass = category.as_deref() == Some("mode") && value.as_str().is_some_and(|mode| super::lineage::acp_level(mode) == Some(super::lineage::Level::Bypass));
        self.request(core, Pending::SetConfig(category, bypass), "session/set_config_option", params);
        true
    }

    fn set_config(&mut self, core: &mut Core, category: &str, value: &str) -> bool {
        let Some(id) = self.config_id(category) else { return false };
        self.set_option(core, &id, json!(value))
    }

    fn configured(&mut self, core: &mut Core) {
        self.configuring = None;
        while !self.settings.is_empty() {
            let (category, value) = self.settings.remove(0);
            self.applying = Some((category.clone(), value.clone()));
            if category == "mode" && self.local_mode(core, &value) {
                self.applying = None;
                continue;
            }
            if self.config_id(&category).is_some() {
                if self.set_config(core, &category, &value) {
                    self.configuring = Some(self.next_id);
                }
            } else if !self.has_config {
                let Some(s) = self.session.clone() else { return };
                match category.as_str() {
                    "mode" => self.request(core, Pending::SetMode(value.clone()), "session/set_mode", json!({"sessionId": s, "modeId": value})),
                    "model" => self.request(core, Pending::SetModel(value.clone()), "session/set_model", json!({"sessionId": s, "modelId": value})),
                    _ => {
                        self.applying = None;
                        continue;
                    }
                }
                self.configuring = Some(self.next_id);
            }
            if self.configuring.is_none() {
                self.failed_setting = Some(category.clone());
                self.notice(core, Level::Error, format!("The agent could not apply the requested {category}; no prompt was sent."));
                self.next(core);
            }
            return;
        }
        if let Some(mode) = &self.startup_mode && core.state.mode != *mode {
            self.failed_setting = Some("mode".into());
            self.applying = Some(("mode".into(), mode.clone()));
            self.notice(core, Level::Error, format!("The agent did not keep the requested mode {mode}; no prompt was sent. Choose a mode to continue."));
            self.next(core);
            return;
        }
        self.startup_mode = None;
        self.ready = true;
        core.set_status(Status::Idle);
        // The speed it had, where the model in use has one: a speed it can't take holds no prompt.
        if let Some(speed) = self.speed_start.take() {
            self.set_speed(core, &speed);
        }
        self.next(core);
    }

    /// The agent's `speed` option (Devin's, on the models that go faster), as kiln says it: its
    /// standard value ("standard", else its first), and the faster ones in its order.
    fn speed_option(&self) -> Option<(String, Vec<ControlOption>)> {
        let c = self.config.iter().find(|c| c.get("id").and_then(Value::as_str) == Some(SPEED) && c.get("type").and_then(Value::as_str) == Some("select") && c.get("currentValue").is_some_and(Value::is_string))?;
        let choices = config_choices(c);
        let standard = choices.iter().find(|o| o.id == "standard").or_else(|| choices.first())?.id.clone();
        let faster: Vec<ControlOption> = choices.into_iter().filter(|o| o.id != standard).collect();
        (!faster.is_empty()).then_some((standard, faster))
    }

    /// The speed it runs at ("" standard), set as its `speed` option, where the model in use has one.
    fn set_speed(&mut self, core: &mut Core, speed: &str) {
        let Some((standard, _)) = self.speed_option() else { return };
        let value = if speed.is_empty() { standard } else { speed.to_owned() };
        self.change(core, format!("acp:{SPEED}"), json!(value));
    }

    fn setting_done(&mut self, core: &mut Core, id: &Value, category: Option<&str>) {
        let corrected = !self.ready && self.configuring.is_none() && category.is_some() && category == self.failed_setting.as_deref();
        if (self.configuring.is_some() && id.as_u64() == self.configuring) || corrected {
            self.failed_setting = None;
            self.applying = None;
            self.configured(core);
        } else {
            self.next(core);
        }
    }

    fn setting_failed(&mut self, core: &mut Core, id: &Value, category: Option<&str>, message: &str) {
        if self.configuring.is_some() && id.as_u64() == self.configuring {
            self.configuring = None;
            self.failed_setting = category.map(str::to_owned);
            self.notice(core, Level::Error, format!("The agent could not apply the requested settings: {message}. No prompt was sent."));
            self.next(core);
        } else {
            self.notice(core, Level::Warn, message);
            self.next(core);
        }
    }

    fn cancel(&mut self, core: &mut Core) {
        let Some(s) = self.session.clone() else { return };
        if self.prompting.is_none() {
            return;
        }
        self.cancelling = true;
        Self::notify(core, "session/cancel", json!({"sessionId": s}));
        // Pending permission requests are answered "cancelled", as the protocol asks.
        for (id, ask) in std::mem::take(&mut self.asks) {
            core.write(&json!({"jsonrpc": "2.0", "id": ask.rpc, "result": {"outcome": {"outcome": "cancelled"}}}));
            core.take_approval(&id);
        }
        for (rpc, _) in std::mem::take(&mut self.held_asks) {
            core.write(&json!({"jsonrpc": "2.0", "id": rpc, "result": {"outcome": {"outcome": "cancelled"}}}));
        }
    }

    fn send(&mut self, core: &mut Core, mut m: QueueItem, mode: SendMode) {
        m.text = m.text.trim_end().to_owned();
        if m.text.is_empty() && m.attachments.is_empty() {
            return;
        }
        if core.state.goal.is_empty() {
            core.state.goal = clip_middle(&m.text, 600).0;
        }
        if !self.ready || self.session.is_none() {
            self.queue(core, m, false);
            return;
        }
        if self.busy(core) {
            if mode == SendMode::Steer && self.steering == Some(true) && self.prompting.is_some() && self.prompt_result.is_none() && !self.cancelling {
                self.prompt(core, m);
            } else if mode == SendMode::Now {
                self.queue(core, m, true);
                self.cancel(core);
            } else if self.cancelling {
                // CP-T3.2: injecting into the turn being cancelled could lose this message.
                self.queue(core, m, false);
            } else {
                core.state.queue.push(m);
                core.touch_state();
            }
            return;
        }
        if mode == SendMode::Queue && !core.state.queue.is_empty() {
            core.state.queue.push(m);
            core.touch_state();
            self.next(core);
            return;
        }
        // Apply pending control/mode/model/effort changes or account refreshes BEFORE launching
        // an immediate prompt so system state changes are never starved behind messages.
        if self.account_refresh(core) || self.next_change(core) {
            core.state.queue.insert(0, m);
            core.touch_state();
            return;
        }
        self.prompt(core, m);
    }

    fn prompt(&mut self, core: &mut Core, m: QueueItem) {
        let Some(s) = self.session.clone() else { return };
        self.empty = false;
        self.close_streams(core);
        // Images inline where the agent takes them; everything else as a link to the file. The
        // conversation so far comes first, once, when it went on here from another machine or
        // another harness.
        let mut blocks = Vec::new();
        if let Some(c) = self.context.take() {
            blocks.push(json!({"type": "text", "text": c}));
        }
        if !m.text.is_empty() {
            blocks.push(json!({"type": "text", "text": m.text}));
        }
        for a in &m.attachments {
            if a.is_image() && self.images && !a.data_base64.is_empty() {
                blocks.push(json!({"type": "image", "mimeType": a.mime, "data": a.data_base64}));
            } else if let Some(p) = &a.path {
                blocks.push(json!({"type": "resource_link", "uri": format!("file://{p}"), "name": a.name, "mimeType": a.mime}));
            }
        }
        self.request(core, Pending::Prompt(m.id.clone()), "session/prompt", json!({"sessionId": s, "prompt": blocks}));
        if self.prompting.is_none() {
            self.prompting = Some(m.id.clone());
            core.state.turn_started = Some(Core::now());
            core.state.doing = Some("Thinking".to_owned());
        }
        // Its own `/compact`: the prompt's turn is the compaction, which it may say nothing else of.
        let t = m.text.trim();
        if (t == "/compact" || t.starts_with("/compact ")) && core.meta.commands.iter().any(|c| c.name == "compact") {
            self.compact_prompt = Some(m.id.clone());
            core.compacting(None);
        }
        self.show(core, &m, Delivery::Started);
        self.settle(core);
    }

    fn show(&mut self, core: &mut Core, m: &QueueItem, d: Delivery) {
        core.state.delivery.insert(m.id.clone(), d);
        let (images, names) = super::model::attachment_summary(&m.attachments);
        if d != Delivery::Queued {
            core.note_sent(&m.id, &m.text);
        }
        core.upsert(&m.id, None, Body::User { text: m.text.clone(), images, client_id: Some(m.id.clone()), origin: Some(core.origin_of(&m.id).into()), attachments: names, reply_to: m.reply_to.clone() });
        core.touch_state();
    }

    pub(crate) fn next(&mut self, core: &mut Core) {
        self.restore_waiting(core);
        if self.account_refresh(core) {
            return;
        }
        if self.next_change(core) {
            return;
        }
        if self.busy(core) || !self.ready || self.session.is_none() || core.state.status == Status::Exited {
            return;
        }
        // A pause (or a switch) holds what waits, and the stop point may start one here.
        if !core.state.queue.is_empty() && !super::pause::open(core) {
            return;
        }
        if !core.state.queue.is_empty() {
            let item = core.state.queue.remove(0);
            core.touch_state();
            let id = item.id.clone();
            self.prompt(core, item);
            super::pause::sent_from_queue(core, &id);
        }
    }

    /// There may be room on its machine for it to go to work: what waits goes, as between turns.
    pub fn room(&mut self, core: &mut Core) {
        self.next(core);
    }

    /// It holds messages till its session can take them.
    pub fn holds(&self) -> bool {
        !self.waiting.is_empty()
    }

    /// What it holds till its harness is ready, in order.
    pub fn held(&self) -> &[QueueItem] {
        &self.waiting
    }

    /// What it held for its session, in order, out of its hands: the agent never got any of it,
    /// and its process is gone (`Adapter::let_go`).
    pub fn take_held(&mut self) -> Vec<QueueItem> {
        std::mem::take(&mut self.waiting)
    }

    /// A pause ended: the turn it cut off goes on first, then kiln's queue.
    pub fn go_on(&mut self, core: &mut Core, p: super::model::Pause) {
        if p.cut.is_some() && !self.busy(core) && core.state.status != Status::Exited {
            let id = crate::util::new_id();
            self.send(core, QueueItem { id: id.clone(), text: super::pause::CONTINUE.to_owned(), at: Core::now(), attachments: Vec::new(), overrides: None, reply_to: None }, SendMode::Queue);
            super::pause::from_kiln(core, &id);
            return;
        }
        if p.cut.is_some() {
            super::pause::continue_later(core, super::pause::CONTINUE);
        }
        self.next(core);
    }

    fn answer(&mut self, core: &mut Core, id: &str, decision: Decision, message: Option<String>, always: Option<usize>, choices: Option<Vec<ChoiceAnswer>>) {
        let Some(approval) = core.take_approval(id) else { return };
        let Some(ask) = self.asks.remove(id) else { return };
        if let Some(c) = &ask.cursor {
            self.answer_cursor(core, &approval, &ask.rpc, c, decision, message, choices.as_deref().unwrap_or_default());
            return;
        }
        let pick = |kinds: &[&str]| ask.options.iter().find(|(_, k)| kinds.contains(&k.as_str())).map(|(o, _)| o.clone());
        let option = match decision {
            Decision::Allow => pick(&["allow_once"]).or_else(|| pick(&["allow_always"])),
            Decision::Always => always.and_then(|i| approval.always.get(i)).and_then(|o| o.value.as_str().map(str::to_owned)).or_else(|| pick(&["allow_always"])).or_else(|| pick(&["allow_once"])),
            Decision::Deny => pick(&["reject_once"]).or_else(|| pick(&["reject_always"])),
        };
        let outcome = match option {
            Some(o) => json!({"outcome": "selected", "optionId": o}),
            None => json!({"outcome": "cancelled"}),
        };
        core.write(&json!({"jsonrpc": "2.0", "id": ask.rpc, "result": {"outcome": outcome}}));
        if let Some(tid) = approval.tool_id.as_deref()
            && let Some(e) = core.get_mut(tid)
            && let Body::Tool(t) = &mut e.body
        {
            t.status = if decision == Decision::Deny { ToolStatus::Denied } else { ToolStatus::Running };
        }
        // ACP carries no words with a refusal: the feedback becomes the next prompt.
        if decision == Decision::Deny
            && let Some(f) = message.filter(|m| !m.trim().is_empty())
        {
            let m = QueueItem { id: crate::util::new_id(), text: f, at: Core::now(), attachments: Vec::new(), overrides: None, reply_to: None };
            self.queue(core, m, true);
        }
        self.settle(core);
        if self.refresh {
            self.next(core);
        }
    }

    /// A person pauses subagent `task` (`on`), or resumes it: what it asked meanwhile is asked
    /// again, as it came, and goes on as its perms say.
    fn pause_subagent(&mut self, core: &mut Core, task: &str, on: bool) {
        if !super::hold::pause(core, task, on) {
            self.notice(core, Level::Warn, "Not paused: it has no such subagent.");
            return;
        }
        if !on {
            for (rpc, p) in std::mem::take(&mut self.held_asks) {
                self.agent_request(core, "session/request_permission", rpc, p);
            }
            self.settle(core);
        }
    }

    /// A request of Cursor's own that waits on a person: questions to answer (`cursor/ask_question`)
    /// or a plan to approve (`cursor/create_plan`). Neither is a request to go ahead, so kiln's
    /// Bypass answers neither.
    fn cursor_request(&mut self, core: &mut Core, method: &str, rpc: Value, p: &Value) {
        let id = match &rpc {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let s = |k: &str| p.get(k).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty()).map(str::to_owned);
        let tool_id = s("toolCallId");
        let (ask, tool, title, detail, questions, plan) = if method == CURSOR_CREATE_PLAN {
            let plan = s("plan").unwrap_or_default();
            (CursorAsk::Plan, ToolKind::Plan, s("name").unwrap_or_else(|| "Plan ready for review".to_owned()), s("overview"), Vec::new(), Some(plan))
        } else {
            let mut asked = Vec::new();
            let mut questions = Vec::new();
            for q in p.get("questions").and_then(Value::as_array).into_iter().flatten() {
                let Some(qid) = q.get("id").and_then(Value::as_str) else { continue };
                let words = q.get("prompt").and_then(Value::as_str).unwrap_or("").to_owned();
                let options: Vec<(String, String)> = q.get("options").and_then(Value::as_array).into_iter().flatten().filter_map(|o| Some((o.get("id")?.as_str()?.to_owned(), o.get("label")?.as_str()?.to_owned()))).collect();
                questions.push(Question {
                    id: qid.to_owned(),
                    question: words.clone(),
                    multi: q.get("allowMultiple").and_then(Value::as_bool).unwrap_or(false),
                    options: options.iter().map(|(_, label)| QuestionOption { label: label.clone(), ..QuestionOption::default() }).collect(),
                    ..Question::default()
                });
                asked.push((qid.to_owned(), words, options));
            }
            let title = s("title").or_else(|| questions.first().map(|q| q.question.clone())).unwrap_or_else(|| "Question".to_owned());
            (CursorAsk::Questions(asked), ToolKind::Question, title, None, questions, None)
        };
        let approval = Approval {
            id: id.clone(),
            tool_id,
            tool_name: method.to_owned(),
            tool,
            title,
            detail,
            input: clip_json(p, 64 * 1024),
            command: None,
            cwd: core.state.cwd.clone(),
            diffs: Vec::new(),
            reason: None,
            always: Vec::new(),
            default_to_no: false,
            questions,
            plan,
            agent: None,
            at: Core::now(),
        };
        core.state.doing = Some(if tool == ToolKind::Plan { "Waiting for you to review a plan" } else { "Waiting for your answer" }.to_owned());
        self.asks.insert(id, Ask { rpc, options: Vec::new(), cursor: Some(ask) });
        core.add_approval(approval);
    }

    /// A person's answer to one of Cursor's own requests, in its form: the options chosen (by their
    /// ids), skipped, or the plan accepted or rejected with their words.
    #[allow(clippy::too_many_arguments)]
    fn answer_cursor(&mut self, core: &mut Core, approval: &Approval, rpc: &Value, ask: &CursorAsk, decision: Decision, message: Option<String>, choices: &[ChoiceAnswer]) {
        let words = message.filter(|m| !m.trim().is_empty());
        let outcome = match (ask, decision) {
            (CursorAsk::Plan, Decision::Deny) => json!({"outcome": "rejected", "reason": words.unwrap_or_else(|| "The person rejected the plan.".to_owned())}),
            (CursorAsk::Plan, _) => json!({"outcome": "accepted"}),
            (CursorAsk::Questions(_), Decision::Deny) => json!({"outcome": "skipped", "reason": words.unwrap_or_else(|| "The person skipped the questions.".to_owned())}),
            (CursorAsk::Questions(asked), _) => {
                let answers: Vec<Value> = asked
                    .iter()
                    .filter_map(|(qid, text, options)| {
                        let c = choices.iter().find(|c| c.id.as_deref() == Some(qid.as_str())).or_else(|| choices.iter().find(|c| c.question == *text))?;
                        let ids: Vec<&str> = c.selected.iter().filter_map(|label| options.iter().find(|(_, l)| l == label).map(|(oid, _)| oid.as_str())).collect();
                        (!ids.is_empty()).then(|| json!({"questionId": qid, "selectedOptionIds": ids}))
                    })
                    .collect();
                if answers.is_empty() { json!({"outcome": "skipped", "reason": "The person chose no option."}) } else { json!({"outcome": "answered", "answers": answers}) }
            }
        };
        core.write(&json!({"jsonrpc": "2.0", "id": rpc, "result": {"outcome": outcome}}));
        if let Some(tid) = approval.tool_id.as_deref()
            && let Some(e) = core.get_mut(tid)
            && let Body::Tool(t) = &mut e.body
        {
            t.status = if decision == Decision::Deny { ToolStatus::Denied } else { ToolStatus::Running };
        }
        self.settle(core);
    }

    /// Cursor's to-dos (`cursor/update_todos`): the list as it is now, or merged into it by id.
    fn cursor_todos(&mut self, core: &mut Core, p: &Value) {
        let todos: Vec<(String, Todo)> = p
            .get("todos")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|t| Some((t.get("id")?.as_str()?.to_owned(), Todo { text: t.get("content")?.as_str()?.to_owned(), status: t.get("status").and_then(Value::as_str).unwrap_or("pending").to_owned() })))
            .collect();
        let merge = p.get("merge").and_then(Value::as_bool).unwrap_or(false) && self.todo_ids.len() == core.state.todos.len();
        if !merge {
            core.state.todos.clear();
            self.todo_ids.clear();
        }
        for (id, todo) in todos {
            match self.todo_ids.iter().position(|t| *t == id) {
                Some(i) => {
                    if let Some(slot) = core.state.todos.get_mut(i) {
                        *slot = todo;
                    }
                }
                None => {
                    self.todo_ids.push(id);
                    core.state.todos.push(todo);
                }
            }
        }
        core.touch_state();
    }

    /// One of opencode's subagents (a child session) started, went on or ended
    /// (`opencode/session/child_update`): a subagent of the session, its tool calls under it.
    fn child_update(&mut self, core: &mut Core, p: &Value) {
        let Some(id) = p.get("childSessionId").and_then(Value::as_str).map(str::to_owned) else { return };
        let title = p.get("title").and_then(Value::as_str).unwrap_or("").trim().to_owned();
        if !core.state.tasks.iter().any(|t| t.id == id) {
            // Under another of its subagents, or the agent's own.
            let up = p.get("parentSessionId").and_then(Value::as_str).filter(|up| core.state.tasks.iter().any(|t| t.id == *up)).map(str::to_owned);
            core.state.tasks.push(Task {
                id: id.clone(),
                tool_id: Some(id.clone()),
                description: if title.is_empty() { "Subagent".to_owned() } else { title.clone() },
                kind: "opencode".into(),
                status: "running".into(),
                depth: p.get("depth").and_then(Value::as_u64).and_then(|d| u32::try_from(d).ok()).unwrap_or(1),
                parent_task: up,
                started: Core::now(),
                class: Some("agent".into()),
                ..Task::default()
            });
        }
        match p.get("type").and_then(Value::as_str) {
            Some("status") => {
                let status = match p.get("status").and_then(Value::as_str) {
                    Some("completed") => "completed",
                    Some("failed") => "failed",
                    Some("interrupted") => "stopped",
                    _ => "running",
                };
                if let Some(t) = core.state.tasks.iter_mut().find(|t| t.id == id) {
                    t.status = status.to_owned();
                    t.ended = (status != "running").then(|| t.ended.unwrap_or_else(Core::now));
                    if !title.is_empty() {
                        t.description = title;
                    }
                }
            }
            Some("update") => {
                let u = p.get("update").unwrap_or(&Value::Null);
                match u.get("sessionUpdate").and_then(Value::as_str) {
                    Some("tool_call" | "tool_call_update") => {
                        let Some(tid) = u.get("toolCallId").and_then(Value::as_str) else { return };
                        let known = core.get(tid).and_then(|e| match &e.body {
                            Body::Tool(t) => Some(t.as_ref().clone()),
                            _ => None,
                        });
                        let first = known.is_none();
                        let call = merge(known, u, &self.cwd(core));
                        if let Some(t) = core.state.tasks.iter_mut().find(|t| t.id == id) {
                            t.tool_uses += u64::from(first);
                            t.last_tool = Some(call.title.clone());
                        }
                        core.upsert(tid, Some(id.clone()), Body::Tool(Box::new(call)));
                    }
                    Some("agent_message_chunk") => {
                        let text = content_text(u.get("content"));
                        if let Some(t) = core.state.tasks.iter_mut().find(|t| t.id == id) {
                            let mut now = t.summary.take().unwrap_or_default();
                            now.push_str(&text);
                            t.summary = Some(clip_middle(now.trim_start(), 600).0);
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        core.touch_state();
    }

    /// How a person's message reaches its subagent `t`: opencode takes none from kiln for one,
    /// but its own subagent tool sends a follow-up to one by its session id, running or ended, so
    /// the agent passes it on, once its turn is free.
    pub fn takes(&self, core: &Core, t: &Task) -> (Vec<SendMode>, Option<&'static str>) {
        if t.kind != "opencode" || matches!(core.state.status, Status::Exited | Status::Starting) {
            return (Vec::new(), None);
        }
        (vec![SendMode::Queue], Some(super::subagent::PARENT))
    }

    /// A person's message to subagent `t`: it waits in its queue while the agent's turn runs,
    /// else the agent is asked to pass it on.
    pub fn send_task(&mut self, core: &mut Core, t: &Task, m: QueueItem) {
        if self.busy(core) || !self.ready || self.session.is_none() {
            super::subagent::hold(core, &t.id, m);
            return;
        }
        let how = format!("Send it with your subagent tool, its sessionID \"{}\".", t.id);
        let words = super::subagent::relay_words(t, &m, &how);
        super::subagent::show(core, &t.id, &m, Delivery::Sent);
        let id = super::subagent::relay_id(&m);
        self.send(core, QueueItem { id: id.clone(), text: words, at: Core::now(), attachments: Vec::new(), overrides: None, reply_to: None }, SendMode::Queue);
        super::pause::from_kiln(core, &id);
    }

    /// What waits for its subagents goes, one at a time, once the agent's turn is free.
    pub fn drain_subagents(&mut self, core: &mut Core) {
        for task in super::subagent::waiting(core) {
            if self.busy(core) {
                return;
            }
            let Some(t) = core.state.tasks.iter().find(|t| t.id == task).cloned() else { continue };
            if let Some(m) = super::subagent::next(core, &task) {
                self.send_task(core, &t, m);
            }
        }
    }

    // ------------------------------------------------------------------ stdout

    pub fn line(&mut self, core: &mut Core, line: &str) {
        self.restore_waiting(core);
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            self.notice(core, Level::Warn, clip_middle(line, 2000).0);
            return;
        };
        let method = v.get("method").and_then(Value::as_str).map(str::to_owned);
        let params = v.get("params").cloned().unwrap_or(Value::Null);
        match (method, v.get("id").cloned()) {
            (Some(m), Some(id)) => self.agent_request(core, &m, id, params),
            (Some(m), None) => {
                if m == "session/update" {
                    self.update(core, params.get("update").unwrap_or(&Value::Null));
                } else if m.strip_prefix('_').unwrap_or(&m) == OPENCODE_CHILD_UPDATE {
                    self.child_update(core, &params);
                } else if m == CURSOR_UPDATE_TODOS {
                    self.cursor_todos(core, &params);
                }
            }
            (None, Some(id)) => self.response(core, &id, &v),
            (None, None) => {}
        }
        self.settle(core);
    }

    fn response(&mut self, core: &mut Core, id: &Value, v: &Value) {
        let Some(kind) = id.as_u64().and_then(|n| self.pending.remove(&n)) else { return };
        let response;
        let v = if let Pending::Prompt(client) = &kind {
            let cancelled = v.get("error").is_some() || v.pointer("/result/stopReason").and_then(Value::as_str) == Some("cancelled");
            let refused = v.get("error").is_some() || v.pointer("/result/stopReason").and_then(Value::as_str) == Some("refusal");
            if !cancelled && v.pointer("/result/stopReason").and_then(Value::as_str) == Some("end_turn") { core.input_consumed(client, super::admission::Consumption::ProviderCompleted); }
            if !refused || !core.input_retained(client) { core.state.delivery.insert(client.clone(), if cancelled { Delivery::Cancelled } else { Delivery::Completed }); }
            core.touch_state();
            // Its `/compact` is over: its words say how it went (one it reports ends as it says).
            if self.compact_prompt.as_deref() == Some(client.as_str()) {
                self.compact_prompt = None;
                if self.compaction.is_none() {
                    core.compacting_over(None);
                }
            }
            // The turn's usage is whichever of its answers gives one: Devin gives each prompt of a turn the
            // turn's own, Antigravity answers the prompt a message steered into at once, with none, and gives
            // the whole turn's with the last.
            let usage = v.pointer("/result/usage").cloned();
            if self.prompting.as_deref() == Some(client.as_str()) {
                let mut own = v.clone();
                if own.pointer("/result/usage").is_none()
                    && let (Some(u), Some(r)) = (self.turn_usage.take(), own.get_mut("result").and_then(Value::as_object_mut))
                {
                    r.insert("usage".into(), u);
                }
                self.prompt_result = Some(own);
            } else {
                if let Some(err) = v.get("error") {
                    self.notice(core, Level::Error, err.get("message").and_then(Value::as_str).unwrap_or("request failed"));
                }
                if let Some(u) = usage {
                    match self.prompt_result.as_mut().and_then(|r| r.get_mut("result")).and_then(Value::as_object_mut) {
                        Some(r) => {
                            r.entry("usage").or_insert(u);
                        }
                        None => self.turn_usage = Some(u),
                    }
                }
            }
            if self.pending.values().any(|p| matches!(p, Pending::Prompt(_))) {
                return;
            }
            self.cancelling = false;
            self.turn_usage = None;
            response = self.prompt_result.take().unwrap_or_else(|| v.clone());
            &response
        } else {
            v
        };
        let refreshed = matches!(&kind, Pending::Refresh | Pending::RefreshNew);
        let new_session = matches!(&kind, Pending::RefreshNew) || (matches!(&kind, Pending::Session) && self.resume.is_none());
        let result = v.get("result").cloned().unwrap_or(Value::Null);
        if let Some(err) = v.get("error") {
            let msg = err.get("message").and_then(Value::as_str).unwrap_or("request failed").to_owned();
            match kind {
                Pending::Prompt(_) => {
                    self.prompting = None;
                    if super::pause::says_limit(&msg) {
                        // The account's usage limit: pause until it resets (the agent can't say
                        // when; kiln checks back now and then).
                        let hit = super::pause::Hit::from_limits(&core.state.limits, msg.clone(), None, Core::now());
                        let cut = super::pause::cut_now(core);
                        super::pause::hold(core, super::pause::LIMIT, "harness", hit, Some(cut));
                    } else {
                        self.notice(core, Level::Error, msg);
                    }
                    core.state.turn_started = None;
                    core.state.doing = None;
                    core.touch_state();
                    self.next(core);
                }
                Pending::Session => {
                    let hint = match msg.to_lowercase().contains("auth") {
                        // Cursor's sign-in is kiln's account card's; it goes on once signed in.
                        true if self.kind == "cursor" => " (sign in with /login: it goes on once you're signed in)",
                        // Antigravity's too; a sign-in from kiln starts it again.
                        true if self.agy() => " (sign in with /login: it starts again once you're signed in)",
                        true => " (sign in to it in a terminal on this machine first)",
                        false => "",
                    };
                    self.startup_failed(core, Pending::Session, format!("The agent could not open a session: {msg}{hint}"));
                }
                Pending::Refresh if self.empty && err.get("code").and_then(Value::as_i64) == Some(-32016) => {
                    self.session = None;
                    core.state.harness_session = None;
                    self.replaying = false;
                    core.touch_state();
                    let cwd = self.cwd(core);
                    let params = self.opening(json!({"cwd": cwd, "mcpServers": self.mcp}));
                    self.request(core, Pending::RefreshNew, "session/new", params);
                }
                Pending::Refresh | Pending::RefreshNew => {
                    self.replaying = false;
                    self.notice(core, Level::Error, format!("The agent could not reload its account: {msg}. Sign in again to retry."));
                    core.set_status(Status::Idle);
                }
                Pending::Initialize => self.startup_failed(core, Pending::Initialize, format!("The agent did not start: {msg}")),
                Pending::Authenticate => {
                    let why = err.pointer("/data/message").and_then(Value::as_str).unwrap_or(&msg).to_owned();
                    self.startup_failed(core, Pending::Authenticate, format!("Cursor isn't signed in on this machine ({why}): sign in with /login, and it goes on"));
                }
                Pending::SignIn => {
                    let why = err.pointer("/data/message").and_then(Value::as_str).unwrap_or(&msg).to_owned();
                    let method = self.sign_in.clone().unwrap_or_default();
                    self.startup_failed(core, Pending::SignIn, format!("The agent couldn't sign in with {method} ({why}): sign in with /login, and it starts again"));
                }
                Pending::Capabilities => {}
                Pending::SetMode(_) => self.setting_failed(core, id, Some("mode"), &msg),
                Pending::SetModel(_) => self.setting_failed(core, id, Some("model"), &msg),
                Pending::SetConfig(category, _) => self.setting_failed(core, id, category.as_deref(), &msg),
            }
            return;
        }
        match kind {
            Pending::Initialize => {
                self.ready = false;
                self.capabilities(core, &result);
                self.can_load = result.pointer("/agentCapabilities/loadSession").and_then(Value::as_bool).unwrap_or(false);
                self.dirs_capable = result.pointer("/agentCapabilities/sessionCapabilities/additionalDirectories").is_some_and(|c| !c.is_null() && *c != Value::Bool(false));
                self.images = result.pointer("/agentCapabilities/promptCapabilities/image").and_then(Value::as_bool).unwrap_or(false);
                if let Some(info) = result.get("agentInfo") {
                    core.meta.version = info.get("version").and_then(Value::as_str).unwrap_or("").to_owned();
                    core.touch_meta();
                }
                core.state.harness_status = status_rows(&result);
                self.auth = result.get("authMethods").and_then(Value::as_array).into_iter().flatten().filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_owned)).collect();
                core.touch_state();
                // The sign-in kiln keeps for it, where it offers that one, before its session opens.
                match self.sign_in.clone().filter(|m| self.auth.contains(m)) {
                    Some(method) => self.request(core, Pending::SignIn, "authenticate", json!({"methodId": method})),
                    None => self.open_session(core),
                }
            }
            Pending::Capabilities => self.capabilities(core, &result),
            // Signed in: its session opens again with it.
            Pending::Authenticate => self.reopen(core),
            // Signed in as kiln keeps it: its session opens.
            Pending::SignIn => self.open_session(core),
            Pending::Session | Pending::Refresh | Pending::RefreshNew => {
                if new_session { core.skills_provider_ready(); }
                self.close_streams(core);
                self.replaying = false;
                if let Some(s) = result.get("sessionId").and_then(Value::as_str) {
                    self.session = Some(s.to_owned());
                    core.state.harness_session = Some(s.to_owned());
                }
                if let Some(modes) = result.get("modes") {
                    core.meta.modes = modes
                        .get("availableModes")
                        .and_then(Value::as_array)
                        .map(|ms| {
                            ms.iter()
                                .filter_map(|m| {
                                    let id = m.get("id")?.as_str()?.to_owned();
                                    let dangerous = id.to_lowercase().contains("yolo") || id.to_lowercase().contains("bypass");
                                    Some(ModeOption {
                                        label: m.get("name").and_then(Value::as_str).unwrap_or(&id).to_owned(),
                                        description: m.get("description").and_then(Value::as_str).unwrap_or("").to_owned(),
                                        id,
                                        dangerous,
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    if let Some(c) = modes.get("currentModeId").and_then(Value::as_str) {
                        core.state.mode = c.to_owned();
                    }
                    // Its modes all keep its checks: kiln's own Bypass joins them.
                    if !core.meta.modes.iter().any(|m| m.dangerous) {
                        core.meta.modes.push(kiln_bypass());
                    }
                    core.touch_meta();
                } else {
                    // No modes of its own: kiln asks you, or approves everything itself.
                    core.meta.modes = vec![kiln_ask(), kiln_bypass()];
                    core.state.mode = KILN_ASK.to_owned();
                    core.touch_meta();
                }
                if self.bypass {
                    core.state.mode = KILN_BYPASS.to_owned();
                    core.touch_state();
                }
                if let Some(models) = result.get("models") {
                    core.meta.models = models
                        .get("availableModels")
                        .and_then(Value::as_array)
                        .map(|ms| {
                            ms.iter()
                                .filter_map(|m| {
                                    let id = m.get("modelId")?.as_str()?.to_owned();
                                    Some(ModelOption { label: m.get("name").and_then(Value::as_str).unwrap_or(&id).to_owned(), description: m.get("description").and_then(Value::as_str).unwrap_or("").to_owned(), id, ..ModelOption::default() })
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    if let Some(c) = models.get("currentModelId").and_then(Value::as_str) {
                        core.state.model = c.to_owned();
                    }
                    core.touch_meta();
                    if !core.meta.features.iter().any(|f| f == "set_model") {
                        core.meta.features.push("set_model".into());
                    }
                }
                if let Some(options) = result.get("configOptions").and_then(Value::as_array) {
                    self.config_options(core, options);
                } else if self.has_config {
                    self.config_options(core, &self.config.clone());
                }
                if new_session {
                    for model in &mut core.meta.models {
                        model.default = model.id == core.state.model;
                    }
                }
                core.touch_state();
                if refreshed {
                    if self.applying.as_ref().is_some_and(|(category, _)| Some(category) == self.failed_setting.as_ref()) && let Some(setting) = self.applying.take() {
                        self.settings.insert(0, setting);
                        self.failed_setting = None;
                    }
                    if let Some(mode) = &self.startup_mode {
                        if core.state.mode != *mode && !self.settings.iter().any(|(category, _)| category == "mode") {
                            self.settings.insert(0, ("mode".into(), mode.clone()));
                        }
                        if self.failed_setting.as_deref() == Some("mode") {
                            self.failed_setting = None;
                        }
                    }
                    if self.failed_setting.is_some() {
                        self.next(core);
                        return;
                    }
                }
                self.configured(core);
            }
            Pending::Prompt(_) => {
                self.close_streams(core);
                self.prompting = None;
                let stop = result.get("stopReason").and_then(Value::as_str).unwrap_or("end_turn");
                match stop {
                    "cancelled" => self.notice(core, Level::Info, "Interrupted"),
                    "refusal" => self.notice(core, Level::Warn, "The agent refused to continue."),
                    "max_tokens" => self.notice(core, Level::Warn, "Stopped: the output limit was reached."),
                    "max_turn_requests" => self.notice(core, Level::Warn, "Stopped: the turn limit was reached."),
                    _ => {}
                }
                // Calls the turn left open were cut off with it.
                let open: Vec<String> = core
                    .events()
                    .filter(|e| matches!(&e.body, Body::Tool(t) if matches!(t.status, ToolStatus::Running | ToolStatus::Pending)))
                    .map(|e| e.id.clone())
                    .collect();
                for tid in open {
                    if let Some(e) = core.get_mut(&tid)
                        && let Body::Tool(t) = &mut e.body
                    {
                        t.status = ToolStatus::Cancelled;
                    }
                }
                core.state.usage.turns += 1;
                if let Some(usage) = result.get("usage") {
                    core.state.usage.input_tokens += usage.get("inputTokens").and_then(Value::as_u64).unwrap_or(0);
                    core.state.usage.output_tokens += usage.get("outputTokens").and_then(Value::as_u64).unwrap_or(0);
                    core.state.usage.cache_read_tokens += usage.get("cachedReadTokens").and_then(Value::as_u64).unwrap_or(0);
                }
                // How it ended, for kiln's keep-going.
                let how = match stop {
                    "end_turn" => "done",
                    "cancelled" => "stopped",
                    "refusal" => "refused",
                    "max_turn_requests" => "limit",
                    _ => "cut",
                };
                core.end_turn(core.state.turn_started, how, Some(stop));
                core.state.turn_started = None;
                core.state.doing = None;
                core.touch_state();
                self.next(core);
            }
            Pending::SetMode(m) => {
                let bypass = super::lineage::acp_level(&m) == Some(super::lineage::Level::Bypass);
                if !self.has_config {
                    core.state.mode = m;
                    core.touch_state();
                }
                if bypass && super::lineage::acp_level(&core.state.mode) == Some(super::lineage::Level::Bypass) {
                    core.effects.push(Effect::AllowBypass);
                }
                self.setting_done(core, id, Some("mode"));
            }
            Pending::SetModel(m) => {
                if !self.has_config {
                    core.state.model = m;
                    core.touch_state();
                }
                self.setting_done(core, id, Some("model"));
            }
            Pending::SetConfig(category, bypass) => {
                if let Some(options) = result.get("configOptions").and_then(Value::as_array) {
                    self.config_options(core, options);
                    if bypass && super::lineage::acp_level(&core.state.mode) == Some(super::lineage::Level::Bypass) {
                        core.effects.push(Effect::AllowBypass);
                    }
                    self.setting_done(core, id, category.as_deref());
                } else {
                    self.setting_failed(core, id, category.as_deref(), "The agent returned no configuration after changing a setting");
                }
            }
        }
    }

    fn agent_request(&mut self, core: &mut Core, method: &str, rpc: Value, p: Value) {
        if method == CURSOR_ASK_QUESTION || method == CURSOR_CREATE_PLAN {
            self.cursor_request(core, method, rpc, &p);
            return;
        }
        if method != "session/request_permission" {
            // kiln offered no file system or terminal: the agent should not ask for them.
            core.write(&json!({"jsonrpc": "2.0", "id": rpc, "error": {"code": -32601, "message": format!("kiln does not provide {method}")}}));
            return;
        }
        let id = match &rpc {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let tc = p.get("toolCall").cloned().unwrap_or(Value::Null);
        let tool_id = tc.get("toolCallId").and_then(Value::as_str).map(str::to_owned);
        // What the call is: from the request, else from the call already on the timeline.
        let known = tool_id.as_deref().and_then(|t| core.get(t)).and_then(|e| match &e.body {
            Body::Tool(t) => Some(t.as_ref().clone()),
            _ => None,
        });
        let call = merge(known, &tc, &self.cwd(core));
        let options: Vec<(String, String)> = p
            .get("options")
            .and_then(Value::as_array)
            .map(|o| o.iter().filter_map(|x| Some((x.get("optionId")?.as_str()?.to_owned(), x.get("kind")?.as_str()?.to_owned()))).collect())
            .unwrap_or_default();
        // What a person holds it to (docs/agents.md, "Pausing" and "What each may do"), at each
        // call it asks about: a paused subagent's request waits, unanswered and unshown, until
        // they resume it; what its perms refuse is refused at once; what they say a person sees,
        // a person sees, whatever kiln's mode.
        let task = asker(&p);
        if let Some(t) = task.as_deref()
            && super::hold::paused(core, t)
        {
            if let Some(tid) = &tool_id {
                let mut held = call;
                held.status = ToolStatus::Pending;
                core.upsert(tid, Some(t.to_owned()), Body::Tool(Box::new(held)));
            }
            self.held_asks.push((rpc, p));
            return;
        }
        let paths: Vec<&str> = tc.get("locations").and_then(Value::as_array).into_iter().flatten().filter_map(|l| l.get("path").and_then(Value::as_str)).collect();
        let reason = match super::hold::verdict(core, task.as_deref(), call.tool, &paths) {
            Some(("deny", why)) => {
                let pick = |kind: &str| options.iter().find(|(_, k)| k == kind).map(|(o, _)| o.clone());
                let outcome = pick("reject_once").or_else(|| pick("reject_always")).map_or_else(|| json!({"outcome": "cancelled"}), |o| json!({"outcome": "selected", "optionId": o}));
                core.write(&json!({"jsonrpc": "2.0", "id": rpc, "result": {"outcome": outcome}}));
                if let Some(t) = &tool_id {
                    let mut refused = call;
                    refused.status = ToolStatus::Denied;
                    refused.output = Some(why);
                    core.upsert(t, task.clone(), Body::Tool(Box::new(refused)));
                }
                return;
            }
            Some((_, why)) => Some(why),
            None => None,
        };
        // kiln's Bypass: yes, at once (once, so the agent's own rules stay as they are).
        if self.bypass && reason.is_none() {
            let pick = |kind: &str| options.iter().find(|(_, k)| k == kind).map(|(o, _)| o.clone());
            if let Some(o) = pick("allow_once").or_else(|| pick("allow_always")) {
                core.write(&json!({"jsonrpc": "2.0", "id": rpc, "result": {"outcome": {"outcome": "selected", "optionId": o}}}));
                if let Some(t) = &tool_id {
                    let mut running = call;
                    running.status = ToolStatus::Running;
                    core.upsert(t, task, Body::Tool(Box::new(running)));
                }
                return;
            }
        }
        let always: Vec<AlwaysOption> = p
            .get("options")
            .and_then(Value::as_array)
            .map(|o| {
                o.iter()
                    .filter(|x| x.get("kind").and_then(Value::as_str) == Some("allow_always"))
                    .filter_map(|x| {
                        Some(AlwaysOption {
                            label: x.get("name").and_then(Value::as_str).unwrap_or("Always allow").to_owned(),
                            scope: "the agent's rules".into(),
                            value: x.get("optionId")?.clone(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let approval = Approval {
            id: id.clone(),
            tool_id: tool_id.clone(),
            tool_name: call.name.clone(),
            tool: call.tool,
            title: call.title.clone(),
            detail: call.detail.clone(),
            input: call.input.clone(),
            command: (call.tool == ToolKind::Shell).then(|| call.title.clone()),
            cwd: self.cwd(core),
            diffs: call.diffs.clone(),
            reason,
            always,
            default_to_no: false,
            questions: Vec::new(),
            plan: None,
            agent: task.as_deref().map(|id| core.state.tasks.iter().find(|t| t.id == id).map_or_else(|| id.to_owned(), |t| t.description.clone())),
            at: Core::now(),
        };
        if let Some(t) = &tool_id {
            let mut pending = call;
            pending.status = ToolStatus::Pending;
            core.upsert(t, task, Body::Tool(Box::new(pending)));
        }
        core.state.doing = Some("Waiting for your approval".to_owned());
        self.asks.insert(id, Ask { rpc, options, cursor: None });
        core.add_approval(approval);
    }

    fn update(&mut self, core: &mut Core, u: &Value) {
        let history = matches!(
            u.get("sessionUpdate").and_then(Value::as_str),
            Some("user_message_chunk" | "agent_message_chunk" | "agent_thought_chunk" | "tool_call" | "tool_call_update" | "compaction_update" | "compaction_summary_chunk")
        );
        if history {
            self.empty = false;
        }
        if self.replaying && history {
            return;
        }
        match u.get("sessionUpdate").and_then(Value::as_str).unwrap_or("") {
            "agent_message_chunk" | "agent_thought_chunk" | "user_message_chunk" => {
                let kind = u.get("sessionUpdate").and_then(Value::as_str).unwrap_or("");
                if (kind == "user_message_chunk" && (self.cur_agent.is_some() || self.cur_thought.is_some())) || (kind != "user_message_chunk" && self.cur_user.is_some()) {
                    self.close_streams(core);
                }
                let text = content_text(u.get("content"));
                if text.is_empty() {
                    return;
                }
                let slot = match kind {
                    "agent_message_chunk" => &mut self.cur_agent,
                    "agent_thought_chunk" => &mut self.cur_thought,
                    _ => &mut self.cur_user,
                };
                match slot.clone() {
                    Some(id) => core.append(&id, &text),
                    None => {
                        self.seq += 1;
                        let id = format!("acp-{kind}-{}-{}", self.run, self.seq);
                        let body = match kind {
                            "agent_message_chunk" => Body::Assistant { text: text.clone(), streaming: true },
                            "agent_thought_chunk" => Body::Thinking { text: text.clone(), streaming: true, redacted: false },
                            _ => Body::User { text: text.clone(), images: 0, client_id: None, origin: Some("human".into()), attachments: Vec::new(), reply_to: None },
                        };
                        core.upsert(&id, None, body);
                        match kind {
                            "agent_message_chunk" => self.cur_agent = Some(id),
                            "agent_thought_chunk" => self.cur_thought = Some(id),
                            _ => self.cur_user = Some(id),
                        }
                    }
                }
                if kind == "agent_message_chunk" {
                    // The agent's latest words.
                    if let Some(Body::Assistant { text, .. }) = self.cur_agent.as_deref().and_then(|i| core.get(i)).map(|e| &e.body) {
                        core.state.summary = clip_middle(text.trim(), 600).0;
                    }
                    core.state.doing = Some("Writing".to_owned());
                    core.touch_state();
                } else if kind == "agent_thought_chunk" && core.state.doing.as_deref() != Some("Thinking") {
                    core.state.doing = Some("Thinking".to_owned());
                    core.touch_state();
                }
            }
            "tool_call" | "tool_call_update" => {
                self.close_streams(core);
                let Some(tid) = u.get("toolCallId").and_then(Value::as_str).map(str::to_owned) else { return };
                let known = core.get(&tid).and_then(|e| match &e.body {
                    Body::Tool(t) => Some(t.as_ref().clone()),
                    _ => None,
                });
                let mut call = merge(known, u, &self.cwd(core));
                if call.name == "mcp__kiln__agents_wait" && call.status == ToolStatus::Done && let Some(result) = u.get("rawOutput") { core.observe_handoff_result(&tid, result); }
                // opencode's subagent tool names the subagent it started (or followed up) by its
                // session id, as its child sessions are known (`child_update`).
                if let Some(sid) = u.pointer("/rawOutput/sessionID").or_else(|| u.pointer("/rawInput/sessionID")).and_then(Value::as_str).filter(|sid| core.state.tasks.iter().any(|t| t.id == *sid)) {
                    call.task = Some(sid.to_owned());
                }
                let entries = diff_entries(u);
                if !entries.is_empty() {
                    self.befores.insert(tid.clone(), entries);
                }
                if call.status == ToolStatus::Done {
                    let seen_cwd = self.cwd(core);
                    for (path, old) in self.befores.remove(&tid).unwrap_or_default() {
                        let abs = crate::sandbox::isolated::host_file(self.seen.as_ref(), &seen_cwd, &path);
                        let rel = super::claude::rel(&path, &seen_cwd);
                        core.note_baseline(&abs, old.map_or(Baseline::Absent, Baseline::Text));
                        core.want_change(&abs, &rel, super::model::BY_AGENT);
                    }
                }
                if matches!(call.status, ToolStatus::Running | ToolStatus::Pending) {
                    core.state.doing = Some(super::claude::doing(&call));
                    core.touch_state();
                }
                core.upsert(&tid, None, Body::Tool(Box::new(call)));
            }
            "plan" => {
                core.state.todos = u
                    .get("entries")
                    .and_then(Value::as_array)
                    .map(|es| {
                        es.iter()
                            .filter_map(|e| Some(Todo { text: e.get("content")?.as_str()?.to_owned(), status: e.get("status").and_then(Value::as_str).unwrap_or("pending").to_owned() }))
                            .collect()
                    })
                    .unwrap_or_default();
                // The list is the plan's now: Cursor's ids for the one before no longer name it.
                self.todo_ids.clear();
                core.touch_state();
            }
            "available_commands_update" => {
                let mut cmds: Vec<SlashCommand> = u
                    .get("availableCommands")
                    .and_then(Value::as_array)
                    .map(|cs| {
                        cs.iter()
                            .filter_map(|c| {
                                let name = c.get("name")?.as_str()?;
                                let hint = c.pointer("/input/hint").and_then(Value::as_str).map(|h| format!("[{h}]")).unwrap_or_default();
                                Some(SlashCommand::prompt(name, c.get("description").and_then(Value::as_str).unwrap_or(""), &hint, "Session"))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if self.account {
                    cmds.retain(|c| c.name != "login" && c.name != "logout");
                }
                cmds.extend(acp_extras(self.account));
                core.meta.commands = sort_catalog(cmds);
                core.touch_meta();
            }
            "current_mode_update" => {
                if !self.has_config && !self.bypass && let Some(m) = u.get("currentModeId").and_then(Value::as_str) {
                    core.state.mode = m.to_owned();
                    core.touch_state();
                }
            }
            "config_option_update" => {
                if let Some(options) = u.get("configOptions").and_then(Value::as_array) {
                    self.config_options(core, options);
                }
            }
            "usage_update" => {
                core.state.usage.context_tokens = u.get("used").and_then(Value::as_u64);
                core.state.usage.context_window = u.get("size").and_then(Value::as_u64);
                if let Some(cost) = u.get("cost").filter(|c| c.get("currency").and_then(Value::as_str) == Some("USD")).and_then(|c| c.get("amount")).and_then(Value::as_f64) {
                    core.state.usage.cost_usd = cost;
                }
                core.touch_state();
            }
            "compaction_update" => self.compaction_update(core, u),
            // A compaction's summary (`compaction_summary_chunk`) isn't shown.
            _ => {}
        }
    }

    /// A compaction it reports (ACP's `session.compaction`, which kiln offers): one by its id,
    /// under way until it says how it ended, with what claude-agent-acp adds of it
    /// (`_meta.contextCompaction`).
    fn compaction_update(&mut self, core: &mut Core, u: &Value) {
        let Some(id) = u.get("compactionId").and_then(Value::as_str) else { return };
        let key = format!("{}-{id}", self.run);
        let meta = u.pointer("/_meta/contextCompaction");
        let n = |k: &str| meta.and_then(|m| m.get(k)).and_then(Value::as_u64);
        match u.get("status").and_then(Value::as_str) {
            Some("in_progress") => {
                self.compaction = Some(id.to_owned());
                core.compacting(None);
            }
            Some(status @ ("completed" | "failed" | "cancelled")) => {
                self.compaction = None;
                let c = core.compacting_of(None).cloned();
                let ms = n("durationMs").and_then(|d| i64::try_from(d).ok()).or_else(|| c.as_ref().map(|c| Core::now() - c.since));
                match status {
                    "completed" => core.compacted(&key, None, Level::Info, super::core::compacted_words(n("preTokens").or(c.and_then(|c| c.tokens)), n("postTokens"), ms)),
                    "failed" => {
                        let why = u.get("error").or_else(|| meta.and_then(|m| m.get("error"))).and_then(Value::as_str);
                        core.compacted(&key, None, Level::Warn, super::core::compaction_failed_words(why));
                    }
                    _ if c.is_some() => core.compaction_stopped(None),
                    _ => core.compacted(&key, None, Level::Warn, "Compaction stopped".to_owned()),
                }
            }
            // Statuses ACP adds later: nothing is read into them.
            _ => {}
        }
    }
}

/// ACP selects are flat or grouped; kiln's existing selectors keep each group's name in its labels.
/// The subagent a request to go ahead comes from, where its agent says (opencode's child sessions,
/// `_meta["opencode/child-session"]`): none, the agent's own.
fn asker(p: &Value) -> Option<String> {
    let meta = |v: Option<&Value>| v.and_then(|v| v.pointer("/_meta/opencode~1child-session/id")).and_then(Value::as_str).map(str::to_owned);
    meta(p.get("toolCall")).or_else(|| meta(Some(p)))
}

fn config_choices(c: &Value) -> Vec<ControlOption> {
    let mut choices = Vec::new();
    for option in c.get("options").and_then(Value::as_array).into_iter().flatten() {
        let (group, values) = match option.get("options").and_then(Value::as_array) {
            Some(values) => (option.get("name").and_then(Value::as_str), values.as_slice()),
            None => (None, std::slice::from_ref(option)),
        };
        for value in values {
            let Some(id) = value.get("value").and_then(Value::as_str) else { continue };
            let name = value.get("name").and_then(Value::as_str).unwrap_or(id);
            choices.push(ControlOption {
                id: id.into(),
                label: group.map_or_else(|| name.to_owned(), |g| format!("{g} · {name}")),
                description: value.get("description").and_then(Value::as_str).unwrap_or_default().into(),
                dangerous: super::lineage::acp_level(id) == Some(super::lineage::Level::Bypass),
            });
        }
    }
    choices
}

fn content_text(c: Option<&Value>) -> String {
    match c {
        Some(Value::Object(o)) if o.get("type").and_then(Value::as_str) == Some("text") => o.get("text").and_then(Value::as_str).unwrap_or("").to_owned(),
        Some(Value::Object(o)) if o.get("type").and_then(Value::as_str) == Some("resource_link") => o.get("uri").and_then(Value::as_str).map(|u| format!("[{u}]")).unwrap_or_default(),
        Some(Value::Object(o)) if o.get("type").and_then(Value::as_str) == Some("resource") => o.get("resource").and_then(|r| r.get("text")).and_then(Value::as_str).unwrap_or_default().to_owned(),
        Some(Value::Array(a)) => a.iter().map(|x| content_text(Some(x))).collect::<Vec<_>>().join(""),
        _ => String::new(),
    }
}

/// (path, text before) of each diff a tool call carries.
fn diff_entries(u: &Value) -> Vec<(String, Option<String>)> {
    u.get("content")
        .and_then(Value::as_array)
        .map(|c| {
            c.iter()
                .filter(|x| x.get("type").and_then(Value::as_str) == Some("diff"))
                .filter_map(|x| Some((x.get("path")?.as_str()?.to_owned(), x.get("oldText").and_then(Value::as_str).map(str::to_owned))))
                .collect()
        })
        .unwrap_or_default()
}

/// A tool call (or an update to one) merged onto what is known of it.
fn merge(known: Option<ToolCall>, u: &Value, cwd: &str) -> ToolCall {
    let tid = u.get("toolCallId").and_then(Value::as_str).unwrap_or("").to_owned();
    let mut t = known.unwrap_or_else(|| ToolCall {
        tool_id: tid.clone(),
        name: "tool".into(),
        tool: ToolKind::Other,
        title: String::new(),
        detail: None,
        input: Value::Null,
        status: ToolStatus::Pending,
        output: None,
        truncated: false,
        diffs: Vec::new(),
        todos: Vec::new(),
        task: None,
        exit_code: None,
        started: Core::now(),
        ended: None,
        server: None,
        tool_short: None,
        skill: None,
        runner: None,
    });
    if let Some(k) = u.get("kind").and_then(Value::as_str) {
        t.name = k.to_owned();
        t.tool = match k {
            "read" => ToolKind::Read,
            "edit" | "delete" | "move" => ToolKind::Edit,
            "search" => ToolKind::Search,
            "execute" => ToolKind::Shell,
            "fetch" => ToolKind::Web,
            "switch_mode" => ToolKind::Plan,
            _ => ToolKind::Other,
        };
    }
    if let Some(title) = u.get("title").and_then(Value::as_str) {
        t.title = title.to_owned();
    }
    if let Some(raw) = u.get("rawInput") {
        t.input = clip_json(raw, 16 * 1024);
        // A command, where the agent gives one, reads better than its title.
        if t.tool == ToolKind::Shell
            && let Some(cmd) = raw.get("command").and_then(Value::as_str).or_else(|| raw.get("cmd").and_then(Value::as_str))
        {
            t.title = cmd.to_owned();
        }
    }
    if let Some(locs) = u.get("locations").and_then(Value::as_array)
        && let Some(path) = locs.first().and_then(|l| l.get("path")).and_then(Value::as_str)
    {
        let shown = super::claude::rel(path, cwd);
        if t.title.is_empty() {
            t.title = shown;
        } else if t.tool != ToolKind::Shell {
            t.detail = Some(shown);
        }
    }
    if let Some(s) = u.get("status").and_then(Value::as_str) {
        t.status = match s {
            "in_progress" => ToolStatus::Running,
            "completed" => ToolStatus::Done,
            "failed" if t.status == ToolStatus::Denied => ToolStatus::Denied,
            "failed" => ToolStatus::Error,
            _ => ToolStatus::Pending,
        };
        if matches!(t.status, ToolStatus::Done | ToolStatus::Error | ToolStatus::Denied) {
            t.ended = Some(Core::now());
        }
    }
    let mut content_output = false;
    if let Some(content) = u.get("content").and_then(Value::as_array) {
        let mut diffs: Vec<FileDiff> = Vec::new();
        let mut text = String::new();
        for c in content {
            match c.get("type").and_then(Value::as_str) {
                Some("diff") => {
                    let path = c.get("path").and_then(Value::as_str).unwrap_or("");
                    let shown = super::claude::rel(path, cwd);
                    let new = c.get("newText").and_then(Value::as_str).unwrap_or("");
                    match c.get("oldText").and_then(Value::as_str) {
                        None => diffs.push(super::diff::created(&shown, new)),
                        Some(old) => diffs.push(FileDiff { path: shown, created: false, hunks: super::diff::hunks(old, new, super::diff::CONTEXT) }),
                    }
                }
                Some("content") => text.push_str(&content_text(c.get("content"))),
                _ => {}
            }
        }
        if !diffs.is_empty() {
            t.diffs = diffs;
        }
        if !text.is_empty() {
            content_output = true;
            let (o, cut) = clip_middle(&text, OUTPUT_MAX);
            t.output = Some(o);
            t.truncated = cut;
        }
    }
    if !content_output
        && let Some(raw) = u.get("rawOutput").filter(|v| !v.is_null())
    {
        let text = raw.get("output").or_else(|| raw.get("stdout")).and_then(Value::as_str).map_or_else(|| raw.to_string(), str::to_owned);
        let (output, truncated) = clip_middle(&text, OUTPUT_MAX);
        t.output = Some(output);
        t.truncated = truncated;
    }
    if t.title.is_empty() {
        t.title = t.name.clone();
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::config_tests::TestCore;
    use super::super::model::{Grant, Perms};

    fn written(core: &mut Core) -> Vec<Value> {
        core.take_writes().iter().filter_map(|w| serde_json::from_str(w).ok()).collect()
    }

    fn feed(a: &mut Acp, core: &mut Core, msgs: &[Value]) {
        for m in msgs {
            a.line(core, &m.to_string());
        }
    }

    /// kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 17 part 7: an isolated ACP agent's session is
    /// opened, new or loaded, in its project as its microVM has it (`sandbox::isolated::guest_path`): a
    /// Windows machine's folder at its path as WSL names it (`/mnt/c/…`, Shards' D235), a Unix one at its
    /// own path; an agent on its machine opens it in the machine's.
    #[test]
    fn s17_an_isolated_acp_session_opens_in_its_guest_folder() {
        use super::super::session::{Isolation, Spec};
        for (host, told, isolation) in [(r"C:\src\app", "/mnt/c/src/app", Some(Isolation::microvm())), ("/Users/ada/src/app", "/Users/ada/src/app", Some(Isolation::microvm())), (r"C:\src\app", r"C:\src\app", None)] {
            for (resume, method) in [(None, "session/new"), (Some("s0".to_owned()), "session/load")] {
                let spec = Spec { kind: "gemini".into(), cwd: Some(host.into()), isolation: isolation.clone(), resume, ..Spec::default() };
                let mut core = TestCore::new();
                core.state.cwd = host.into();
                let mut a = Acp::from_spec(&spec);
                a.start(&mut core);
                feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 1, "agentCapabilities": {"loadSession": true}}})]);
                let w = written(&mut core);
                let opened = w.iter().find(|v| v.get("method").and_then(Value::as_str) == Some(method)).and_then(|v| v.pointer("/params/cwd")).cloned();
                assert_eq!(opened, Some(json!(told)), "{host}: {method}");
            }
        }
    }

    /// Step 17 part 7: an isolated ACP agent on a Windows machine names its files at its microVM's
    /// `/mnt/c/…`: its calls show them by their place in its project, and its edit joins the changeset as
    /// the machine's file, where kiln reads it.
    #[test]
    fn s17_an_isolated_acp_agents_files_are_shown_in_its_folder_and_read_as_the_machines() {
        use super::super::session::{Isolation, Spec};
        let spec = Spec { kind: "gemini".into(), cwd: Some(r"C:\src\app".into()), isolation: Some(Isolation::microvm()), ..Spec::default() };
        let mut core = TestCore::new();
        core.state.cwd = r"C:\src\app".into();
        let mut a = Acp::from_spec(&spec);
        a.start(&mut core);
        a.command(&mut core, Command::Send { id: "m1".into(), text: "edit it".into(), mode: SendMode::Queue, attachments: vec![], overrides: None, reply_to: None, task: None });
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 1, "agentCapabilities": {}}})]);
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 2, "result": {"sessionId": "s1"}})]);
        feed(
            &mut a,
            &mut core,
            &[
                json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1", "update": {"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Edit", "kind": "edit", "status": "pending", "locations": [{"path": "/mnt/c/src/app/src/main.rs"}], "content": [{"type": "diff", "path": "/mnt/c/src/app/src/main.rs", "oldText": "fn a() {}\n", "newText": "fn b() {}\n"}]}}}),
                json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1", "update": {"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed"}}}),
            ],
        );
        let t = core.events().find_map(|e| match &e.body {
            Body::Tool(t) if t.tool_id == "t1" => Some(t.as_ref().clone()),
            _ => None,
        });
        assert_eq!(t.as_ref().map(|t| (t.detail.as_deref(), t.diffs.first().map(|d| d.path.as_str()))), Some((Some("src/main.rs"), Some("src/main.rs"))));
        let jobs: Vec<(String, String)> = core.take_change_jobs().into_iter().map(|j| (j.abs, j.rel)).collect();
        assert_eq!(jobs, [(r"C:\src\app\src\main.rs".to_owned(), "src/main.rs".to_owned())]);
    }

    fn acp_kinds() -> impl Iterator<Item = &'static str> {
        super::super::kinds::Kind::all().iter().filter(|k| matches!(k.protocol, super::super::kinds::Protocol::Acp(_))).map(|k| k.id)
    }

    fn request(core: &mut Core, method: &str) -> anyhow::Result<Value> {
        let mut requests = written(core).into_iter().filter(|v| v.get("method").and_then(Value::as_str) == Some(method));
        let request = requests.next().ok_or_else(|| anyhow::anyhow!("no {method} request"))?;
        anyhow::ensure!(requests.next().is_none(), "more than one {method} request");
        Ok(request)
    }

    /// Kiln plan 01a1dd2e…, P6b.4 AC3: an ACP agent that says it takes more folders as a session opens
    /// (`sessionCapabilities.additionalDirectories`, agentclientprotocol.com Session Setup) is given the folders a
    /// person gave the session on its session/new, and takes a change as it opens its session again; one that doesn't
    /// say so is given none and says it has nothing of its own to change. Gemini CLI takes them as its own flag as it
    /// starts (`--include-directories`).
    #[test]
    fn p6b_4_an_acp_agent_takes_a_sessions_folders_where_it_says_it_does() -> anyhow::Result<()> {
        use super::super::overrides::{Dir, Taking};
        let dirs = vec![Dir { at: "/data".into(), writable: true }];
        for (capable, init) in [(true, json!({"agentCapabilities": {"sessionCapabilities": {"additionalDirectories": {}}}})), (false, json!({"agentCapabilities": {}}))] {
            let spec = super::super::session::Spec { kind: "opencode".into(), dirs: dirs.clone(), ..Default::default() };
            let mut a = Acp::from_spec(&spec);
            let mut core = Core::new();
            a.start(&mut core);
            let init_id = request(&mut core, "initialize")?.get("id").cloned();
            feed(&mut a, &mut core, &[json!({"id": init_id, "result": init})]);
            let new = request(&mut core, "session/new")?;
            assert_eq!(new.pointer("/params/additionalDirectories").cloned(), capable.then(|| json!(["/data"])), "capable {capable}: {new}");
            let taking = a.dirs_changed(&dirs);
            assert_eq!(matches!(taking, Taking::NextStart(_)), capable, "{taking:?}");
            assert_eq!(matches!(taking, Taking::Nothing(_)), !capable, "{taking:?}");
        }
        let gemini = super::super::kinds::Kind::get("gemini").ok_or_else(|| anyhow::anyhow!("no gemini"))?;
        let run = gemini.elsewhere(&super::super::session::Spec { kind: "gemini".into(), dirs, ..Default::default() })?;
        assert!(run.args.windows(2).any(|w| w == ["--include-directories", "/data"]), "{:?}", run.args);
        Ok(())
    }

    /// CP-T3.2: every ACP profile (Devin included) keeps accepted startup input in the state
    /// saved by the runner. Queue edits survive a crash, and each message is handed over once.
    #[test]
    fn cp_t3_2_startup_input_is_durable_for_every_acp_harness() -> anyhow::Result<()> {
        for kind in acp_kinds() {
            let spec = super::super::session::Spec { kind: kind.into(), ..Default::default() };
            let mut core = Core::new();
            let mut a = Acp::from_spec(&spec);
            a.start(&mut core);
            let attachments = vec![super::super::model::Attachment { name: "notes.txt".into(), mime: "text/plain".into(), data_base64: String::new(), file_id: None, path: Some("/work/notes.txt".into()) }];
            let overrides = Some(super::super::model::Overrides { model: Some("chosen".into()), effort: Some("high".into()) });
            a.command(&mut core, Command::Send { id: "news-first".into(), text: "original".into(), mode: SendMode::Queue, attachments: attachments.clone(), overrides: overrides.clone(), reply_to: Some("earlier".into()), task: None });
            message(&mut a, &mut core, "removed", SendMode::Queue);
            message(&mut a, &mut core, "second", SendMode::Steer);
            a.command(&mut core, Command::QueueEdit { id: "news-first".into(), text: "edited".into(), attachments: None });
            a.command(&mut core, Command::QueueRemove { id: "removed".into() });
            assert!(a.waiting.is_empty(), "{kind} still holds input only in its adapter");
            assert_eq!(core.state.queue.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["news-first", "second"], "{kind}");
            assert_eq!(core.state.delivery.get("removed"), Some(&Delivery::Cancelled), "{kind}");
            assert!(core.state.given.is_empty(), "{kind} marked unsent startup input given");
            // A sudden runner loss saves state, without first calling the adapter's exit hook.
            let state = serde_json::from_value(serde_json::to_value(&core.state)?)?;
            let mut restored = Core::new();
            restored.restore(core.events().cloned().collect(), state);
            let first = restored.state.queue.first().ok_or_else(|| anyhow::anyhow!("{kind} lost startup input"))?;
            assert_eq!((&first.attachments, &first.overrides, first.reply_to.as_deref()), (&attachments, &overrides, Some("earlier")), "{kind}");
            let mut a = Acp::from_spec(&spec);
            a.start(&mut restored);
            feed(&mut a, &mut restored, &[json!({"id": 1, "result": {}}), json!({"id": 2, "result": {"sessionId": "s1"}})]);
            let prompt = request(&mut restored, "session/prompt")?;
            assert_eq!(prompt.pointer("/params/prompt/0/text"), Some(&json!("edited")), "{kind}");
            assert_eq!(prompt.pointer("/params/prompt/1/uri"), Some(&json!("file:///work/notes.txt")), "{kind}");
            assert_eq!(restored.state.given.iter().filter(|m| m.id == "news-first").count(), 1, "{kind}");
            assert_eq!(restored.state.queue.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["second"], "{kind}");
            feed(&mut a, &mut restored, &[json!({"id": prompt.get("id"), "result": {"stopReason": "end_turn"}})]);
            let second = request(&mut restored, "session/prompt")?;
            assert_eq!(second.pointer("/params/prompt/0/text"), Some(&json!("second")), "{kind}");
            feed(&mut a, &mut restored, &[json!({"id": second.get("id"), "result": {"stopReason": "end_turn"}})]);
            a.room(&mut restored);
            a.tick(&mut restored);
            assert!(!written(&mut restored).iter().any(|v| v.get("method") == Some(&json!("session/prompt"))), "{kind} sent an extra copy");
            assert!(restored.state.queue.is_empty(), "{kind}");
            for id in ["news-first", "second"] {
                assert_eq!(restored.state.delivery.get(id), Some(&Delivery::Completed), "{kind}: {id}");
                assert_eq!(restored.events().filter(|e| matches!(&e.body, Body::User { client_id: Some(client), .. } if client == id)).count(), 1, "{kind}: {id}");
            }
        }
        Ok(())
    }

    /// CP-T3.2: an in-place upgrade takes an older adapter's private buffer into the durable
    /// queue once. Its edited copy wins, removals work immediately, and sent input never returns.
    #[test]
    fn cp_t3_2_legacy_startup_buffers_honor_queue_edits_and_removals_once() -> anyhow::Result<()> {
        for kind in acp_kinds() {
            let mut a = Acp::from_spec(&super::super::session::Spec { kind: kind.into(), ..Default::default() });
            let mut core = Core::new();
            a.start(&mut core);
            let item = |id: &str| QueueItem { id: id.into(), text: id.into(), at: 1, attachments: vec![], overrides: None, reply_to: None };
            let legacy = vec![item("first"), item("removed"), item("cancelled"), item("already-sent")];
            for m in &legacy {
                a.show(&mut core, m, Delivery::Queued);
            }
            core.state.delivery.insert("cancelled".into(), Delivery::Cancelled);
            core.state.delivery.insert("already-sent".into(), Delivery::Started);
            core.state.queue.push(QueueItem { text: "durable edit".into(), reply_to: Some("earlier".into()), ..item("first") });
            core.state.queue.push(item("cancelled"));
            core.state.queue.push(item("already-sent"));
            core.state.queue.push(item("later"));
            let mut frozen = serde_json::to_value(&a)?;
            let state = frozen.as_object_mut().ok_or_else(|| anyhow::anyhow!("{kind} adapter is not an object"))?;
            state.insert("waiting".into(), serde_json::to_value(legacy)?);
            let mut a: Acp = serde_json::from_value(frozen)?;
            a.command(&mut core, Command::QueueRemove { id: "removed".into() });
            a.command(&mut core, Command::QueueEdit { id: "first".into(), text: "latest edit".into(), attachments: None });
            assert!(a.waiting.is_empty(), "{kind}");
            assert_eq!(core.state.queue.iter().map(|m| (m.id.as_str(), m.text.as_str())).collect::<Vec<_>>(), [("first", "latest edit"), ("later", "later")], "{kind}");
            assert_eq!(core.state.queue.first().and_then(|m| m.reply_to.as_deref()), Some("earlier"), "{kind}");
            assert_eq!(core.state.delivery.get("removed"), Some(&Delivery::Cancelled), "{kind}");
            a.tick(&mut core);
            feed(&mut a, &mut core, &[json!({"id": 1, "result": {}}), json!({"id": 2, "result": {"sessionId": "s1"}})]);
            let first = request(&mut core, "session/prompt")?;
            assert_eq!(first.pointer("/params/prompt/0/text"), Some(&json!("latest edit")), "{kind}");
            a.tick(&mut core);
            a.room(&mut core);
            assert!(!written(&mut core).iter().any(|v| v.get("method") == Some(&json!("session/prompt"))), "{kind} duplicated adopted input");
            feed(&mut a, &mut core, &[json!({"id": first.get("id"), "result": {"stopReason": "end_turn"}})]);
            assert_eq!(request(&mut core, "session/prompt")?.pointer("/params/prompt/0/text"), Some(&json!("later")), "{kind}");
        }
        Ok(())
    }

    /// CP-T3.2: initialize, new-session and resumed-session refusals leave all accepted input
    /// durable and put the live process in a restartable state, across every ACP profile.
    #[test]
    fn cp_t3_2_startup_refusals_keep_every_acp_harness_restartable() -> anyhow::Result<()> {
        for kind in acp_kinds() {
            for stage in ["initialize", "session/new", "session/load"] {
                let spec = super::super::session::Spec { kind: kind.into(), resume: (stage == "session/load").then(|| "saved".into()), ..Default::default() };
                let mut a = Acp::from_spec(&spec);
                let mut core = Core::new();
                a.start(&mut core);
                message(&mut a, &mut core, "first", SendMode::Queue);
                message(&mut a, &mut core, "second", SendMode::Steer);
                let init = request(&mut core, "initialize")?;
                let failed = if stage == "initialize" {
                    init
                } else {
                    feed(&mut a, &mut core, &[json!({"id": init.get("id"), "result": {"agentCapabilities": {"loadSession": true}}})]);
                    request(&mut core, stage)?
                };
                feed(&mut a, &mut core, &[json!({"id": failed.get("id"), "error": {"code": -32000, "message": "startup refused"}})]);
                assert_eq!(core.state.status, Status::Exited, "{kind}: {stage}");
                assert!(core.state.exit.as_ref().and_then(|e| e.error.as_deref()).is_some_and(|e| e.contains("startup refused")), "{kind}: {stage}");
                assert_eq!(core.state.queue.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["first", "second"], "{kind}: {stage}");
                a.room(&mut core);
                a.tick(&mut core);
                assert!(!written(&mut core).iter().any(|v| v.get("method") == Some(&json!("session/prompt"))), "{kind}: {stage}");
                a.exited(&mut core, None, None);
                core.state.exit = None;
                core.set_status(Status::Starting);
                let mut a = Acp::from_spec(&spec);
                a.start(&mut core);
                feed(&mut a, &mut core, &[json!({"id": 1, "result": {"agentCapabilities": {"loadSession": true}}}), json!({"id": 2, "result": {"sessionId": "s1"}})]);
                assert_eq!(request(&mut core, "session/prompt")?.pointer("/params/prompt/0/text"), Some(&json!("first")), "{kind}: {stage}");
                assert_eq!(core.state.queue.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["second"], "{kind}: {stage}");
            }
        }
        Ok(())
    }

    /// CP-T3.2: making a live startup refusal restartable must keep Devin's existing sign-in
    /// retry working too. A rejected initialize is repeated before opening the session.
    #[test]
    fn cp_t3_2_devin_sign_in_retries_a_live_initialize_refusal_with_its_original_input() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&super::super::session::Spec { kind: "devin".into(), ..Default::default() });
        let mut core = Core::new();
        a.start(&mut core);
        message(&mut a, &mut core, "first", SendMode::Queue);
        let init = request(&mut core, "initialize")?;
        feed(&mut a, &mut core, &[json!({"id": init.get("id"), "error": {"message": "authentication required"}})]);
        assert_eq!(core.state.status, Status::Exited);
        a.command(&mut core, Command::Control { id: "account".into(), value: None });
        let init = request(&mut core, "initialize")?;
        assert!(core.state.exit.is_none());
        feed(&mut a, &mut core, &[json!({"id": init.get("id"), "result": {}})]);
        let session = request(&mut core, "session/new")?;
        feed(&mut a, &mut core, &[json!({"id": session.get("id"), "result": {"sessionId": "s1"}})]);
        assert_eq!(request(&mut core, "session/prompt")?.pointer("/params/prompt/0/text"), Some(&json!("first")));
        assert!(core.state.queue.is_empty() && a.startup_refusal.is_none());
        a.exited(&mut core, Some(1), None);
        a.command(&mut core, Command::Control { id: "account".into(), value: None });
        assert!(written(&mut core).is_empty(), "a dead process cannot reload its account");
        Ok(())
    }

    /// CP-T3.2: a Send Now held while cancellation is outstanding survives the old process
    /// ending; the next process receives it first, followed by ordinary queued input once.
    #[test]
    fn cp_t3_2_cancelled_turn_holds_are_durable_for_every_acp_harness() -> anyhow::Result<()> {
        for kind in acp_kinds() {
            let spec = super::super::session::Spec { kind: kind.into(), ..Default::default() };
            let mut a = Acp::from_spec(&spec);
            let mut core = Core::new();
            a.start(&mut core);
            feed(&mut a, &mut core, &[json!({"id": 1, "result": {}}), json!({"id": 2, "result": {"sessionId": "s1"}})]);
            message(&mut a, &mut core, "main", SendMode::Queue);
            core.take_writes();
            message(&mut a, &mut core, "later", SendMode::Queue);
            message(&mut a, &mut core, "now", SendMode::Now);
            assert_eq!(core.state.queue.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["now", "later"], "{kind}");
            assert!(a.waiting.is_empty(), "{kind}");
            assert!(written(&mut core).iter().any(|v| v.get("method") == Some(&json!("session/cancel"))), "{kind}");
            let mut adapter = super::super::kinds::Adapter::Acp(Box::new(a));
            adapter.exited(&mut core, Some(1), None);
            assert_eq!(core.state.delivery.get("main"), Some(&Delivery::Cancelled), "{kind}");
            let state = serde_json::from_value(serde_json::to_value(&core.state)?)?;
            let mut restored = Core::new();
            restored.restore(core.events().cloned().collect(), state);
            restored.state.exit = None;
            restored.set_status(Status::Starting);
            let mut a = Acp::from_spec(&spec);
            a.start(&mut restored);
            feed(&mut a, &mut restored, &[json!({"id": 1, "result": {}}), json!({"id": 2, "result": {"sessionId": "s2"}})]);
            let now = request(&mut restored, "session/prompt")?;
            assert_eq!(now.pointer("/params/prompt/0/text"), Some(&json!("now")), "{kind}");
            feed(&mut a, &mut restored, &[json!({"id": now.get("id"), "result": {"stopReason": "end_turn"}})]);
            let later = request(&mut restored, "session/prompt")?;
            assert_eq!(later.pointer("/params/prompt/0/text"), Some(&json!("later")), "{kind}");
            feed(&mut a, &mut restored, &[json!({"id": later.get("id"), "result": {"stopReason": "end_turn"}})]);
            a.room(&mut restored);
            assert!(!written(&mut restored).iter().any(|v| v.get("method") == Some(&json!("session/prompt"))), "{kind}");
        }
        Ok(())
    }

    /// kiln offers ACP's session compaction: a compaction the agent reports is under way until it
    /// says how it ended (claude-agent-acp's `_meta.contextCompaction` saying more); Devin's own
    /// `/compact`, which it says nothing else of, for its turn.
    #[test]
    fn compactions_it_reports_and_its_own_compact() {
        let mut core = TestCore::new();
        core.state.cwd = "/w".into();
        let mut a = Acp::new(None);
        a.start(&mut core);
        let w = written(&mut core);
        assert_eq!(w.first().and_then(|v| v.pointer("/params/clientCapabilities/session/compaction")), Some(&json!({})));
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 1, "agentCapabilities": {}}})]);
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 2, "result": {"sessionId": "s1"}})]);
        let update = |u: Value| json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1", "update": u}});
        let marker = |core: &Core, id: &str| {
            core.events().find(|e| e.id.starts_with(super::super::core::COMPACTION) && e.id.ends_with(id)).and_then(|e| match &e.body {
                Body::Notice { level, text } => Some((*level, text.clone())),
                _ => None,
            })
        };
        feed(&mut a, &mut core, &[update(json!({"sessionUpdate": "compaction_update", "compactionId": "cmp_1", "status": "in_progress"}))]);
        assert!(core.state.compacting.is_some());
        feed(
            &mut a,
            &mut core,
            &[
                update(json!({"sessionUpdate": "compaction_summary_chunk", "compactionId": "cmp_1", "content": {"type": "text", "text": "## Retained"}})),
                update(json!({"sessionUpdate": "compaction_update", "compactionId": "cmp_1", "status": "completed", "_meta": {"contextCompaction": {"version": 1, "trigger": "automatic", "preTokens": 180_000, "postTokens": 22_000, "durationMs": 41_000}}})),
            ],
        );
        assert!(core.state.compacting.is_none());
        assert_eq!(marker(&core, "cmp_1"), Some((Level::Info, "Compacted · 180k → 22k tokens · 41s".to_owned())));
        feed(&mut a, &mut core, &[update(json!({"sessionUpdate": "compaction_update", "compactionId": "cmp_2", "status": "failed", "error": "No model"}))]);
        assert_eq!(marker(&core, "cmp_2"), Some((Level::Warn, "Couldn't compact: No model".to_owned())));
        feed(&mut a, &mut core, &[update(json!({"sessionUpdate": "available_commands_update", "availableCommands": [{"name": "compact", "description": "Force conversation compaction"}]}))]);
        a.command(&mut core, Command::Send { id: "m1".into(), text: "/compact".into(), mode: SendMode::Queue, attachments: vec![], overrides: None, reply_to: None, task: None });
        assert_eq!(core.state.doing.as_deref(), Some(super::super::core::COMPACTING));
        let pid = written(&mut core).iter().find(|v| v.get("method").and_then(Value::as_str) == Some("session/prompt")).and_then(|p| p.get("id").cloned()).unwrap_or_default();
        feed(&mut a, &mut core, &[update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Context compacted"}})), json!({"jsonrpc": "2.0", "id": pid, "result": {"stopReason": "end_turn"}})]);
        assert!(core.state.compacting.is_none());
        assert_eq!(core.state.doing, None);
    }

    #[test]
    fn the_agents_commands_and_kilns_in_one_catalog() -> anyhow::Result<()> {
        use super::super::model::Route;
        let mut core = TestCore::new();
        let mut a = Acp::new(None);
        a.start(&mut core);
        assert!(core.meta.commands.iter().any(|c| c.name == "export"));
        feed(
            &mut a,
            &mut core,
            &[json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1", "update": {"sessionUpdate": "available_commands_update", "availableCommands": [
                {"name": "init", "description": "Write AGENTS.md", "input": null},
                {"name": "review", "description": "Review changes", "input": {"hint": "what to review"}},
                {"name": "export", "description": "The agent's own export"}
            ]}}})],
        );
        let get = |n: &str| core.meta.commands.iter().find(|c| c.name == n).cloned();
        // The agent's commands are sent as text; its own wins over kiln's of the same name.
        assert!(matches!(get("review"), Some(c) if c.hint == "[what to review]" && c.args == "optional" && matches!(c.route, Route::Prompt { text: None, skill: false })));
        assert!(matches!(get("export").map(|c| c.route), Some(Route::Prompt { .. })));
        assert!(matches!(get("diff").map(|c| c.route), Some(Route::View { view }) if view == "changes"));
        // kiln's export from the timeline.
        a.command(&mut core, Command::Control { id: "export".into(), value: Some(json!({"client": "k1"})) });
        let reply = core.take_out().into_iter().find_map(|u| match u {
            super::super::core::Update::Reply { client, value } => Some((client, value)),
            _ => None,
        });
        assert!(matches!(reply, Some((c, v)) if c == "k1" && v.get("format") == Some(&json!("markdown"))));
        Ok(())
    }

    #[test]
    fn kiln_bypass_answers_every_request_itself() -> anyhow::Result<()> {
        let mut core = TestCore::new();
        core.state.cwd = "/w".into();
        let mut a = Acp::new(None);
        a.start(&mut core);
        let _ = written(&mut core);
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 1, "agentCapabilities": {}}})]);
        let _ = written(&mut core);
        // Its modes all keep their checks: kiln's own Bypass joins them.
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 2, "result": {"sessionId": "s1", "modes": {"currentModeId": "build", "availableModes": [{"id": "build", "name": "Build"}, {"id": "plan", "name": "Plan"}]}}})]);
        assert!(core.meta.modes.iter().any(|m| m.id == KILN_BYPASS && m.dangerous));
        // Asked while it asks you: it waits for you. Turning Bypass on lets it go ahead.
        let ask = |id: u64, tool: &str| json!({"jsonrpc": "2.0", "id": id, "method": "session/request_permission", "params": {"sessionId": "s1", "toolCall": {"toolCallId": tool, "kind": "execute", "title": "Run", "rawInput": {"command": "ls"}}, "options": [{"optionId": "y", "name": "Allow", "kind": "allow_once"}, {"optionId": "n", "name": "Reject", "kind": "reject_once"}]}});
        feed(&mut a, &mut core, &[ask(7, "t1")]);
        assert_eq!(core.state.approvals.len(), 1);
        let _ = written(&mut core);
        a.command(&mut core, Command::SetMode { mode: KILN_BYPASS.into() });
        assert_eq!(core.state.mode, KILN_BYPASS);
        let w = written(&mut core);
        assert!(!w.iter().any(|v| v.get("method").and_then(Value::as_str) == Some("session/set_mode")));
        assert_eq!(w.first().and_then(|v| v.pointer("/result/outcome/optionId")).and_then(Value::as_str), Some("y"));
        assert!(core.state.approvals.is_empty());
        // From then on kiln answers at once.
        feed(&mut a, &mut core, &[ask(8, "t2")]);
        assert!(core.state.approvals.is_empty());
        assert_eq!(written(&mut core).first().and_then(|v| v.pointer("/result/outcome/optionId")).and_then(Value::as_str), Some("y"));
        // One of the agent's own modes: it asks again.
        a.command(&mut core, Command::SetMode { mode: "build".into() });
        assert!(written(&mut core).iter().any(|v| v.get("method").and_then(Value::as_str) == Some("session/set_mode")));
        feed(&mut a, &mut core, &[ask(9, "t3")]);
        assert_eq!(core.state.approvals.len(), 1);
        // An agent with no modes of its own: Ask, or kiln's Bypass.
        let mut core = TestCore::new();
        core.state.cwd = "/w".into();
        let mut a = Acp::new(None).with_mode(Some(KILN_BYPASS));
        a.start(&mut core);
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 1, "agentCapabilities": {}}})]);
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 2, "result": {"sessionId": "s2"}})]);
        assert_eq!(core.meta.modes.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), [KILN_ASK, KILN_BYPASS]);
        assert_eq!(core.state.mode, KILN_BYPASS);
        Ok(())
    }

    /// Ada, 2026-11-13: an ACP agent's crashed session resumed in place loads its own session
    /// (`session/load` with the stored id) when the agent can, and the words it was given go with
    /// none of its messages; one that can't load starts a new session, given the words, and says so.
    #[test]
    fn resume_in_place_an_acp_agent_loads_its_own_session_by_its_id_else_takes_the_words() -> anyhow::Result<()> {
        for loads in [true, false] {
            let mut core = TestCore::new();
            core.state.cwd = "/w".into();
            let mut a = Acp::new(Some("acp-own".into()));
            a.offer_context(Some("<kiln_handoff>earlier</kiln_handoff>".into()));
            a.start(&mut core);
            let _ = written(&mut core);
            feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 1, "agentCapabilities": {"loadSession": loads}}})]);
            let w = written(&mut core);
            let asked = w.iter().find(|v| matches!(v.get("method").and_then(Value::as_str), Some("session/load" | "session/new"))).cloned().unwrap_or_default();
            if loads {
                assert_eq!(asked.get("method").and_then(Value::as_str), Some("session/load"));
                assert_eq!(asked.pointer("/params/sessionId").and_then(Value::as_str), Some("acp-own"), "its own id");
                assert!(a.seeded(), "loaded: the words go with nothing");
            } else {
                assert_eq!(asked.get("method").and_then(Value::as_str), Some("session/new"));
                assert!(!a.seeded(), "the words wait for its first message");
                assert!(core.events().any(|e| matches!(&e.body, Body::Notice { text, .. } if text.contains("in words"))), "it says so");
            }
        }
        Ok(())
    }

    #[test]
    fn a_session_that_went_on_here_gives_its_conversation_with_its_first_message_once() -> anyhow::Result<()> {
        let mut core = TestCore::new();
        core.state.cwd = "/w".into();
        let mut a = Acp::new(None);
        a.offer_context(Some("<kiln_handoff>earlier</kiln_handoff>".into()));
        // Through a re-execution (an in-place upgrade) it still has it.
        let mut a: Acp = serde_json::from_str(&serde_json::to_string(&a)?)?;
        a.start(&mut core);
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 1, "agentCapabilities": {}}})]);
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 2, "result": {"sessionId": "s1"}})]);
        let _ = written(&mut core);
        // Not given yet: started again now, it would be given it then.
        assert!(!a.seeded());
        a.command(&mut core, Command::Send { id: "m1".into(), text: "go on".into(), mode: SendMode::Queue, attachments: vec![], overrides: None, reply_to: None, task: None});
        let w = written(&mut core);
        let prompt = w.iter().find(|v| v.get("method").and_then(Value::as_str) == Some("session/prompt")).cloned().unwrap_or_default();
        assert_eq!(prompt.pointer("/params/prompt/0/text").and_then(Value::as_str), Some("<kiln_handoff>earlier</kiln_handoff>"));
        assert_eq!(prompt.pointer("/params/prompt/1/text").and_then(Value::as_str), Some("go on"));
        assert!(a.seeded(), "its own session has it now");
        // The timeline shows what the person said, not the conversation it went with.
        assert!(core.events().any(|e| matches!(&e.body, Body::User { text, .. } if text == "go on")));
        let pid = prompt.get("id").cloned().unwrap_or_default();
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": pid, "result": {"stopReason": "end_turn"}})]);
        a.command(&mut core, Command::Send { id: "m2".into(), text: "and then".into(), mode: SendMode::Queue, attachments: vec![], overrides: None, reply_to: None, task: None});
        let w = written(&mut core);
        let prompt = w.iter().find(|v| v.get("method").and_then(Value::as_str) == Some("session/prompt")).cloned().unwrap_or_default();
        assert_eq!(prompt.pointer("/params/prompt/0/text").and_then(Value::as_str), Some("and then"), "only the first message carries it");
        Ok(())
    }

    /// The harness started again (after a crash, or on another machine after a move) says new
    /// things under new ids: what it said before stays in the timeline, rather than its first
    /// answers there taking the ids of the first ones here.
    #[test]
    fn a_harness_started_again_keeps_what_was_said_before() -> anyhow::Result<()> {
        let mut core = TestCore::new();
        core.state.cwd = "/w".into();
        for (n, answer) in [(1, "the first answer"), (2, "the second answer")] {
            let mut a = Acp::new(None);
            a.start(&mut core);
            feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 1, "agentCapabilities": {}}})]);
            feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 2, "result": {"sessionId": format!("s{n}")}})]);
            let _ = written(&mut core);
            a.command(&mut core, Command::Send { id: format!("m{n}"), text: format!("question {n}"), mode: SendMode::Queue, attachments: vec![], overrides: None, reply_to: None, task: None});
            let w = written(&mut core);
            let pid = w.iter().find(|v| v.get("method").and_then(Value::as_str) == Some("session/prompt")).and_then(|p| p.get("id").cloned()).unwrap_or_default();
            feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": format!("s{n}"), "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": answer}}}})]);
            feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": pid, "result": {"stopReason": "end_turn"}})]);
            a.notice(&mut core, Level::Info, format!("run {n}"));
        }
        let answers: Vec<&str> = core.events().filter_map(|e| if let Body::Assistant { text, .. } = &e.body { Some(text.as_str()) } else { None }).collect();
        assert_eq!(answers, ["the first answer", "the second answer"]);
        let notices: Vec<&str> = core.events().filter_map(|e| if let Body::Notice { text, .. } = &e.body { Some(text.as_str()) } else { None }).filter(|t| t.starts_with("run ")).collect();
        assert_eq!(notices, ["run 1", "run 2"]);
        Ok(())
    }

    #[test]
    fn a_session_a_prompt_a_permission_and_the_turn_end() -> anyhow::Result<()> {
        let mut core = TestCore::new();
        core.state.cwd = "/w".into();
        let mut a = Acp::new(None);
        a.start(&mut core);
        let w = written(&mut core);
        assert_eq!(w.first().and_then(|v| v.pointer("/params/protocolVersion")).and_then(Value::as_u64), Some(1));
        a.command(&mut core, Command::Send { id: "m1".into(), text: "refactor".into(), mode: SendMode::Queue, attachments: vec![], overrides: None, reply_to: None, task: None});
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 1, "agentCapabilities": {"loadSession": true}}})]);
        let w = written(&mut core);
        assert_eq!(w.first().and_then(|v| v.get("method")).and_then(Value::as_str), Some("session/new"));
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 2, "result": {"sessionId": "s1", "modes": {"currentModeId": "default", "availableModes": [{"id": "default", "name": "Default"}, {"id": "yolo", "name": "YOLO"}]}}})]);
        assert!(core.meta.modes.iter().any(|m| m.id == "yolo" && m.dangerous));
        let w = written(&mut core);
        let prompt = w.iter().find(|v| v.get("method").and_then(Value::as_str) == Some("session/prompt")).cloned().unwrap_or_default();
        assert_eq!(prompt.pointer("/params/prompt/0/text").and_then(Value::as_str), Some("refactor"));
        let pid = prompt.get("id").cloned().unwrap_or_default();
        feed(
            &mut a,
            &mut core,
            &[
                json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1", "update": {"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "Let me look."}}}}),
                json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1", "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Editing "}}}}),
                json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1", "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "main.rs."}}}}),
                json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1", "update": {"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Edit main.rs", "kind": "edit", "status": "pending", "locations": [{"path": "/w/main.rs"}], "content": [{"type": "diff", "path": "/w/main.rs", "oldText": "fn a() {}\n", "newText": "fn b() {}\n"}]}}}),
                json!({"jsonrpc": "2.0", "id": 7, "method": "session/request_permission", "params": {"sessionId": "s1", "toolCall": {"toolCallId": "t1"}, "options": [{"optionId": "once", "name": "Allow", "kind": "allow_once"}, {"optionId": "ever", "name": "Always allow edits", "kind": "allow_always"}, {"optionId": "no", "name": "Reject", "kind": "reject_once"}]}}),
            ],
        );
        assert!(matches!(core.events().find(|e| e.id.starts_with("acp-agent_message")).map(|e| e.body.clone()), Some(Body::Assistant { text, streaming: false }) if text == "Editing main.rs."));
        let ap = core.state.approvals.first().cloned().ok_or_else(|| anyhow::anyhow!("no approval"))?;
        assert_eq!((ap.tool, ap.always.len()), (ToolKind::Edit, 1));
        assert_eq!(ap.diffs.first().and_then(|d| d.hunks.first()).map(|h| h.lines.clone()), Some(vec!["-fn a() {}".to_owned(), "+fn b() {}".to_owned()]));
        assert_eq!(core.state.status, Status::Waiting);
        // Always: the allow_always option.
        a.command(&mut core, Command::Approve { id: "7".into(), decision: Decision::Always, message: None, always: Some(0), answers: None, choices: None });
        let w = written(&mut core);
        assert_eq!(w.first().and_then(|v| v.pointer("/result/outcome/optionId")).and_then(Value::as_str), Some("ever"));
        // A second message waits (no steering in ACP).
        a.command(&mut core, Command::Send { id: "m2".into(), text: "then tests".into(), mode: SendMode::Steer, attachments: vec![], overrides: None, reply_to: None, task: None});
        assert_eq!(core.state.queue.len(), 1);
        feed(
            &mut a,
            &mut core,
            &[
                json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1", "update": {"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed"}}}),
                json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1", "update": {"sessionUpdate": "plan", "entries": [{"content": "edit", "priority": "high", "status": "completed"}, {"content": "test", "priority": "medium", "status": "pending"}]}}}),
                json!({"jsonrpc": "2.0", "id": pid, "result": {"stopReason": "end_turn"}}),
            ],
        );
        assert_eq!(core.state.todos.len(), 2);
        // How the turn ended, for kiln's keep-going.
        assert_eq!(core.state.last_turn.as_ref().map(|t| (t.how.as_str(), t.why.as_deref())), Some(("done", Some("end_turn"))));
        assert!(core.change_jobs.iter().any(|j| j.rel == "main.rs"));
        assert_eq!(core.state.delivery.get("m1"), Some(&Delivery::Completed));
        // The queued message went out as the next prompt.
        let w = written(&mut core);
        assert!(w.iter().any(|v| v.pointer("/params/prompt/0/text").and_then(Value::as_str) == Some("then tests")));
        Ok(())
    }

    #[test]
    fn resumed_turns_stay_separate_and_a_kept_replay_is_not_appended_again() {
        let mut core = TestCore::new();
        let replay = [
            json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "first question"}}),
            json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "first answer"}}),
            json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "second question"}}),
            json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "second answer"}}),
        ];
        for _ in 0..2 {
            let mut a = Acp::new(Some("saved".into()));
            a.start(&mut core);
            feed(&mut a, &mut core, &[json!({"id": 1, "result": {"agentCapabilities": {"loadSession": true}}})]);
            for update in &replay {
                a.update(&mut core, update);
            }
            feed(&mut a, &mut core, &[json!({"id": 2, "result": null})]);
            let messages: Vec<&str> = core.events().filter_map(|e| match &e.body { Body::User { text, .. } | Body::Assistant { text, .. } => Some(text.as_str()), _ => None }).collect();
            assert_eq!(messages, ["first question", "first answer", "second question", "second answer"]);
            assert!(a.ready);
        }
    }

    #[test]
    fn context_updates_replace_occupancy_and_prompt_usage_is_counted_once() {
        let mut core = TestCore::new();
        let mut a = Acp::new(None);
        a.start(&mut core);
        feed(&mut a, &mut core, &[json!({"id": 1, "result": {}}), json!({"id": 2, "result": {"sessionId": "s1"}})]);
        a.command(&mut core, Command::Send { id: "m1".into(), text: "hello".into(), mode: SendMode::Queue, attachments: vec![], overrides: None, reply_to: None, task: None});
        for _ in 0..2 {
            a.update(&mut core, &json!({"sessionUpdate": "usage_update", "used": 120, "size": 2000, "cost": {"amount": 2.5, "currency": "USD"}, "_meta": {"cognition.ai/inputTokens": 100}}));
        }
        assert_eq!(core.state.usage.context_tokens, Some(120));
        assert_eq!(core.state.usage.input_tokens, 0);
        let response = json!({"id": 3, "result": {"stopReason": "end_turn", "usage": {"inputTokens": 100, "outputTokens": 20, "cachedReadTokens": 10}}});
        feed(&mut a, &mut core, &[response.clone(), response]);
        assert_eq!((core.state.usage.input_tokens, core.state.usage.output_tokens, core.state.usage.cache_read_tokens, core.state.usage.turns), (100, 20, 10, 1));
        a.update(&mut core, &json!({"sessionUpdate": "usage_update", "used": 80, "size": 2000, "cost": {"amount": 999, "currency": "credits"}}));
        assert_eq!(core.state.usage.context_tokens, Some(80));
        assert_eq!(core.state.usage.cost_usd, 2.5);
    }

    #[test]
    fn rejected_calls_keep_their_denial_and_embedded_previews_are_readable() {
        let mut call = merge(None, &json!({"toolCallId": "t1", "kind": "execute", "title": "Run", "content": [{"type": "content", "content": {"type": "resource", "resource": {"uri": "tool://preview", "mimeType": "text/x-shellscript", "text": "printf hello"}}}]}), "/w");
        assert_eq!(call.output.as_deref(), Some("printf hello"));
        call.status = ToolStatus::Denied;
        let call = merge(Some(call), &json!({"toolCallId": "t1", "status": "failed"}), "/w");
        assert_eq!(call.status, ToolStatus::Denied);
        assert!(call.ended.is_some());
        let call = merge(Some(call), &json!({"toolCallId": "t1", "rawOutput": {"stdout": "the actual result"}}), "/w");
        assert_eq!(call.output.as_deref(), Some("the actual result"));
    }

    #[test]
    fn cancel_answers_pending_permissions_and_send_now_goes_next() {
        let mut core = TestCore::new();
        let mut a = Acp::new(Some("old".into()));
        a.start(&mut core);
        core.take_writes();
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 1, "result": {"agentCapabilities": {"loadSession": true}}})]);
        let w = written(&mut core);
        assert_eq!(w.first().and_then(|v| v.get("method")).and_then(Value::as_str), Some("session/load"));
        // History replays as updates, then the load answers.
        feed(
            &mut a,
            &mut core,
            &[
                json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "old", "update": {"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "earlier"}}}}),
                json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "old", "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "earlier reply"}}}}),
                json!({"jsonrpc": "2.0", "id": 2, "result": null}),
            ],
        );
        assert_eq!(core.state.harness_session.as_deref(), Some("old"));
        assert!(core.events().any(|e| matches!(&e.body, Body::User { text, .. } if text == "earlier")));
        a.command(&mut core, Command::Send { id: "m1".into(), text: "long task".into(), mode: SendMode::Queue, attachments: vec![], overrides: None, reply_to: None, task: None});
        core.take_writes();
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 9, "method": "session/request_permission", "params": {"sessionId": "old", "toolCall": {"toolCallId": "t9", "kind": "execute", "title": "Run", "rawInput": {"command": "rm -rf x"}}, "options": [{"optionId": "y", "name": "Allow", "kind": "allow_once"}]}})]);
        assert_eq!(core.state.approvals.first().and_then(|a| a.command.clone()).as_deref(), Some("rm -rf x"));
        a.command(&mut core, Command::Send { id: "m2".into(), text: "stop, do this".into(), mode: SendMode::Now, attachments: vec![], overrides: None, reply_to: None, task: None});
        let w = written(&mut core);
        assert!(w.iter().any(|v| v.get("method").and_then(Value::as_str) == Some("session/cancel")));
        assert!(w.iter().any(|v| v.pointer("/result/outcome/outcome").and_then(Value::as_str) == Some("cancelled")));
        assert!(core.state.approvals.is_empty());
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 3, "result": {"stopReason": "cancelled"}})]);
        assert_eq!(core.state.last_turn.as_ref().map(|t| t.how.as_str()), Some("stopped"), "you stopped it");
        let w = written(&mut core);
        assert!(w.iter().any(|v| v.pointer("/params/prompt/0/text").and_then(Value::as_str) == Some("stop, do this")));
        assert_eq!(core.state.delivery.get("m1"), Some(&Delivery::Cancelled));
    }

    fn steering_session(capability: Option<Value>, devin: bool) -> (Acp, TestCore) {
        let mut core = TestCore::new();
        core.state.cwd = "/w".into();
        let mut a = Acp::from_spec(&super::super::session::Spec { kind: if devin { "devin" } else { "gemini" }.into(), ..Default::default() });
        a.start(&mut core);
        let mut capabilities = serde_json::Map::new();
        if let Some(value) = capability {
            capabilities.insert("_meta".into(), json!({"cognition.ai/midTurnPrompts": value}));
        }
        feed(&mut a, &mut core, &[json!({"id": 1, "result": {"agentCapabilities": capabilities}}), json!({"id": 2, "result": {"sessionId": "s1"}})]);
        core.take_writes();
        (a, core)
    }

    fn message(a: &mut Acp, core: &mut Core, id: &str, mode: SendMode) {
        a.command(core, Command::Send { id: id.into(), text: id.into(), mode, attachments: vec![], overrides: None, reply_to: None, task: None});
    }

    #[test]
    fn steering_requires_devins_explicit_mid_turn_capability() {
        for (capability, devin) in [(None, true), (Some(json!(false)), true), (Some(json!("true")), true), (Some(json!(true)), false)] {
            let (mut a, mut core) = steering_session(capability, devin);
            assert!(!core.meta.features.iter().any(|f| matches!(f.as_str(), "steer" | "queue_steer")));
            message(&mut a, &mut core, "main", SendMode::Queue);
            core.take_writes();
            message(&mut a, &mut core, "later", SendMode::Steer);
            a.command(&mut core, Command::QueueSteer { id: "later".into() });
            assert_eq!(core.state.queue.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["later"]);
            assert!(written(&mut core).is_empty());
        }
    }

    #[test]
    fn devin_steers_and_promotes_queued_work_without_ending_the_shared_turn_twice() -> anyhow::Result<()> {
        for replies in [[4, 3, 5], [3, 5, 4]] {
            let (mut a, mut core) = steering_session(Some(json!(true)), true);
            assert!(core.meta.features.iter().any(|f| f == "steer"));
            assert!(core.meta.features.iter().any(|f| f == "queue_steer"));
            message(&mut a, &mut core, "main", SendMode::Queue);
            let started = core.state.turn_started;
            message(&mut a, &mut core, "queued-steer", SendMode::Queue);
            message(&mut a, &mut core, "steer", SendMode::Steer);
            a.command(&mut core, Command::QueueSteer { id: "queued-steer".into() });
            a.command(&mut core, Command::QueueSteer { id: "absent".into() });
            message(&mut a, &mut core, "later", SendMode::Queue);
            let writes = written(&mut core);
            assert_eq!(writes.len(), 3);
            assert!(writes.iter().all(|v| v.get("method").and_then(Value::as_str) == Some("session/prompt") && v.pointer("/params/sessionId").and_then(Value::as_str) == Some("s1")));
            assert_eq!(writes.iter().filter_map(|v| v.pointer("/params/prompt/0/text").and_then(Value::as_str)).collect::<Vec<_>>(), ["main", "steer", "queued-steer"]);
            assert_eq!(a.prompting.as_deref(), Some("main"));
            assert_eq!(core.state.turn_started, started);
            for id in ["main", "steer", "queued-steer"] {
                assert_eq!(core.state.delivery.get(id), Some(&Delivery::Started));
                assert_eq!(core.events().filter(|e| matches!(&e.body, Body::User { client_id: Some(client), .. } if client == id)).count(), 1);
            }
            a.update(&mut core, &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "answer"}}));
            for (i, id) in replies.into_iter().enumerate() {
                feed(&mut a, &mut core, &[json!({"id": id, "result": {"stopReason": "end_turn", "usage": {"inputTokens": 100, "outputTokens": 20, "cachedReadTokens": 30}}})]);
                if i < 2 {
                    assert_eq!(core.state.status, Status::Running);
                    assert_eq!(core.state.turn_started, started);
                    assert_eq!(core.state.usage.turns, 0);
                    assert!(core.state.last_turn.is_none());
                    assert_eq!(core.state.queue.len(), 1);
                    assert!(written(&mut core).is_empty());
                    assert!(core.events().any(|e| matches!(&e.body, Body::Assistant { streaming: true, .. })));
                    a = serde_json::from_value(serde_json::to_value(&a)?)?;
                }
            }
            assert_eq!((core.state.usage.turns, core.state.usage.input_tokens, core.state.usage.output_tokens, core.state.usage.cache_read_tokens), (1, 100, 20, 30));
            assert_eq!(core.state.last_turn.as_ref().map(|t| t.how.as_str()), Some("done"));
            assert!(core.state.queue.is_empty());
            assert_eq!(a.prompting.as_deref(), Some("later"));
            assert_eq!(written(&mut core).iter().filter_map(|v| v.pointer("/params/prompt/0/text").and_then(Value::as_str)).collect::<Vec<_>>(), ["later"]);
            for id in ["main", "steer", "queued-steer"] {
                assert_eq!(core.state.delivery.get(id), Some(&Delivery::Completed));
            }
        }
        Ok(())
    }

    #[test]
    fn a_rejected_steer_does_not_cancel_the_original_turn_or_count_its_usage_again() {
        for replies in [[4, 3], [3, 4]] {
            let (mut a, mut core) = steering_session(Some(json!(true)), true);
            message(&mut a, &mut core, "main", SendMode::Queue);
            message(&mut a, &mut core, "steer", SendMode::Steer);
            message(&mut a, &mut core, "later", SendMode::Queue);
            core.take_writes();
            for (i, id) in replies.into_iter().enumerate() {
                let reply = if id == 4 { json!({"id": id, "error": {"code": -32602, "message": "Steering rejected"}}) } else { json!({"id": id, "result": {"stopReason": "end_turn", "usage": {"inputTokens": 12}}}) };
                feed(&mut a, &mut core, &[reply]);
                if i == 0 {
                    assert_eq!(core.state.status, Status::Running);
                    assert_eq!(core.state.usage.turns, 0);
                    assert_eq!(core.state.queue.len(), 1);
                    assert!(written(&mut core).is_empty());
                }
            }
            assert_eq!(core.state.delivery.get("main"), Some(&Delivery::Completed));
            assert_eq!(core.state.delivery.get("steer"), Some(&Delivery::Cancelled));
            assert!(core.events().any(|e| matches!(&e.body, Body::Notice { level: Level::Error, text } if text == "Steering rejected")));
            assert_eq!((core.state.usage.turns, core.state.usage.input_tokens), (1, 12));
            assert_eq!(a.prompting.as_deref(), Some("later"));
        }
    }

    #[test]
    fn steering_after_the_original_reply_starts_a_separate_turn_after_outstanding_replies() {
        let (mut a, mut core) = steering_session(Some(json!(true)), true);
        message(&mut a, &mut core, "main", SendMode::Queue);
        message(&mut a, &mut core, "steer", SendMode::Steer);
        core.take_writes();
        feed(&mut a, &mut core, &[json!({"id": 3, "result": {"stopReason": "end_turn", "usage": {"inputTokens": 12}}})]);
        message(&mut a, &mut core, "next", SendMode::Steer);
        assert_eq!(core.state.queue.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["next"]);
        assert!(written(&mut core).is_empty());
        feed(&mut a, &mut core, &[json!({"id": 4, "result": {"stopReason": "end_turn", "usage": {"inputTokens": 12}}})]);
        assert_eq!(a.prompting.as_deref(), Some("next"));
        assert_eq!(written(&mut core).iter().filter_map(|v| v.pointer("/params/prompt/0/text").and_then(Value::as_str)).collect::<Vec<_>>(), ["next"]);
        feed(&mut a, &mut core, &[json!({"id": 5, "result": {"stopReason": "end_turn", "usage": {"inputTokens": 20}}})]);
        assert_eq!((core.state.usage.turns, core.state.usage.input_tokens), (2, 32));
        assert_eq!(core.state.status, Status::Idle);
    }

    #[test]
    fn cancelling_devins_shared_turn_waits_for_every_prompt_before_sending_now() {
        let (mut a, mut core) = steering_session(Some(json!(true)), true);
        message(&mut a, &mut core, "main", SendMode::Queue);
        message(&mut a, &mut core, "steer", SendMode::Steer);
        core.take_writes();
        message(&mut a, &mut core, "now", SendMode::Now);
        assert_eq!(written(&mut core).iter().filter_map(|v| v.get("method").and_then(Value::as_str)).collect::<Vec<_>>(), ["session/cancel"]);
        for (i, id) in [3, 4].into_iter().enumerate() {
            feed(&mut a, &mut core, &[json!({"id": id, "result": {"stopReason": "cancelled", "usage": {"inputTokens": 12}}})]);
            if i == 0 {
                assert_eq!(core.state.status, Status::Running);
                assert!(written(&mut core).is_empty());
            }
        }
        assert_eq!(core.state.delivery.get("main"), Some(&Delivery::Cancelled));
        assert_eq!(core.state.delivery.get("steer"), Some(&Delivery::Cancelled));
        assert_eq!((core.state.usage.turns, core.state.usage.input_tokens), (1, 12));
        assert_eq!(core.state.last_turn.as_ref().map(|t| t.how.as_str()), Some("stopped"));
        assert_eq!(a.prompting.as_deref(), Some("now"));
        assert_eq!(written(&mut core).iter().filter_map(|v| v.pointer("/params/prompt/0/text").and_then(Value::as_str)).collect::<Vec<_>>(), ["now"]);
    }

    /// CP-T3.2: steering sent after a cancel belongs to the next turn, behind a pending Now,
    /// even when the old shared turn's replies arrive separately or an upgrade happens between.
    #[test]
    fn cp_t3_2_devin_queues_steering_after_cancel_until_the_shared_turn_ends() -> anyhow::Result<()> {
        for now in [false, true] {
            for replies in [[3, 4], [4, 3]] {
                let (mut a, mut core) = steering_session(Some(json!(true)), true);
                message(&mut a, &mut core, "main", SendMode::Queue);
                message(&mut a, &mut core, "old-steer", SendMode::Steer);
                core.take_writes();
                message(&mut a, &mut core, "waiting", SendMode::Queue);
                if now {
                    message(&mut a, &mut core, "now", SendMode::Now);
                } else {
                    a.command(&mut core, Command::Interrupt);
                }
                let cancel = written(&mut core);
                assert_eq!(cancel.iter().filter_map(|v| v.get("method").and_then(Value::as_str)).collect::<Vec<_>>(), ["session/cancel"]);
                message(&mut a, &mut core, "after-cancel", SendMode::Steer);
                message(&mut a, &mut core, "after-cancel-2", SendMode::Steer);
                let mut queued = vec!["waiting", "after-cancel", "after-cancel-2"];
                if now {
                    queued.insert(0, "now");
                }
                assert_eq!(core.state.queue.iter().map(|q| q.id.as_str()).collect::<Vec<_>>(), queued);
                assert!(written(&mut core).is_empty(), "steering entered the cancelled turn");
                for id in ["after-cancel", "after-cancel-2"] {
                    assert_eq!(core.state.delivery.get(id), Some(&Delivery::Queued));
                }
                a = serde_json::from_value(serde_json::to_value(&a)?)?;
                for (i, id) in replies.into_iter().enumerate() {
                    feed(&mut a, &mut core, &[json!({"id": id, "result": {"stopReason": "cancelled"}})]);
                    if i == 0 {
                        message(&mut a, &mut core, "between-replies", SendMode::Steer);
                        queued.push("between-replies");
                        assert_eq!(core.state.queue.iter().map(|q| q.id.as_str()).collect::<Vec<_>>(), queued);
                        assert_eq!(core.state.delivery.get("between-replies"), Some(&Delivery::Queued));
                        assert!(written(&mut core).is_empty(), "a partial cancellation delivered new input");
                    }
                }
                assert_eq!(core.state.delivery.get("main"), Some(&Delivery::Cancelled));
                assert_eq!(core.state.delivery.get("old-steer"), Some(&Delivery::Cancelled));
                let mut received = Vec::new();
                for expected in &queued {
                    let prompt = request(&mut core, "session/prompt")?;
                    let text = prompt.pointer("/params/prompt/0/text").and_then(Value::as_str).ok_or_else(|| anyhow::anyhow!("no prompt text: {prompt}"))?;
                    assert_eq!(text, *expected);
                    received.push(text.to_owned());
                    assert_eq!(core.state.delivery.get(*expected), Some(&Delivery::Started));
                    a.room(&mut core);
                    a.tick(&mut core);
                    assert!(written(&mut core).is_empty(), "queued input was injected into the next turn");
                    feed(&mut a, &mut core, &[json!({"id": prompt.get("id"), "result": {"stopReason": "end_turn"}})]);
                }
                assert_eq!(received, queued);
                assert!(core.state.queue.is_empty());
                for id in &queued {
                    assert_eq!(core.state.delivery.get(*id), Some(&Delivery::Completed));
                    assert_eq!(core.events().filter(|e| matches!(&e.body, Body::User { client_id: Some(client), .. } if client.as_str() == *id)).count(), 1);
                }
                a.room(&mut core);
                a.tick(&mut core);
                assert!(written(&mut core).is_empty(), "a delivered message was sent again");
                // Cancellation no longer blocks steering once a fresh turn starts.
                message(&mut a, &mut core, "fresh", SendMode::Queue);
                message(&mut a, &mut core, "fresh-steer", SendMode::Steer);
                assert_eq!(written(&mut core).iter().filter_map(|v| v.pointer("/params/prompt/0/text").and_then(Value::as_str)).collect::<Vec<_>>(), ["fresh", "fresh-steer"]);
                a.command(&mut core, Command::Interrupt);
                a.exited(&mut core, None, None);
                assert!(!a.cancelling, "an ended process kept its cancellation hold");
            }
        }
        Ok(())
    }

    #[test]
    fn adopted_devin_sessions_learn_steering_once_without_reopening_or_interrupting() -> anyhow::Result<()> {
        for busy in [false, true] {
            let (mut a, mut core) = steering_session(None, true);
            if busy {
                message(&mut a, &mut core, "main", SendMode::Queue);
            }
            core.take_writes();
            let mut frozen = serde_json::to_value(&a)?;
            let object = frozen.as_object_mut().ok_or_else(|| anyhow::anyhow!("the frozen adapter is not an object"))?;
            object.remove("steering");
            object.remove("prompt_result");
            object.remove("cancelling");
            let mut a: Acp = serde_json::from_value(frozen)?;
            let started = core.state.turn_started;
            a.tick(&mut core);
            a.tick(&mut core);
            let writes = written(&mut core);
            assert_eq!(writes.len(), 1);
            let request = writes.first().ok_or_else(|| anyhow::anyhow!("no capabilities request"))?;
            assert_eq!(request.get("method").and_then(Value::as_str), Some("initialize"));
            assert_eq!(a.steering, Some(false));
            let id = request.get("id").cloned().ok_or_else(|| anyhow::anyhow!("no capabilities request id"))?;
            feed(&mut a, &mut core, &[json!({"id": id, "result": {"agentCapabilities": {"_meta": {"cognition.ai/midTurnPrompts": true}}}})]);
            assert!(a.ready);
            assert_eq!(a.session.as_deref(), Some("s1"));
            assert_eq!(a.prompting.as_deref(), busy.then_some("main"));
            assert_eq!(core.state.turn_started, started);
            assert_eq!(a.steering, Some(true));
            assert!(core.meta.features.iter().any(|f| f == "steer"));
            a.tick(&mut core);
            assert!(written(&mut core).is_empty());
        }
        let (mut a, mut core) = steering_session(None, true);
        a.steering = None;
        a.tick(&mut core);
        let id = written(&mut core).first().and_then(|v| v.get("id")).cloned().ok_or_else(|| anyhow::anyhow!("no capabilities request id"))?;
        feed(&mut a, &mut core, &[json!({"id": id, "error": {"code": -32601, "message": "Unsupported"}})]);
        a.tick(&mut core);
        assert_eq!(a.steering, Some(false));
        assert!(a.ready);
        assert!(written(&mut core).is_empty());
        assert!(!core.meta.features.iter().any(|f| f == "steer"));
        Ok(())
    }

    // ------------------------------------------------------------------ subagents (docs/agents.md)

    /// A stand-in ACP agent with its session open (`s1`), what kiln wrote to it so far read.
    fn opened(a: &mut Acp, core: &mut Core) {
        core.state.cwd = "/w".into();
        a.start(core);
        feed(a, core, &[json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 1, "agentCapabilities": {}}}), json!({"jsonrpc": "2.0", "id": 2, "result": {"sessionId": "s1"}})]);
        let _ = written(core);
    }

    /// opencode says one of its subagents (a child session) started or ended.
    fn child(id: &str, parent: &str, status: &str) -> Value {
        json!({"jsonrpc": "2.0", "method": "_opencode/session/child_update", "params": {"rootSessionId": "s1", "childSessionId": id, "parentSessionId": parent, "depth": 1, "title": format!("Explore {id}"), "type": "status", "status": status}})
    }

    /// A request to go ahead with a call of `kind` at `path`, from subagent `from` (none: the agent's own).
    fn asks(rpc: u64, tool: &str, kind: &str, path: &str, from: Option<&str>) -> Value {
        let mut tc = json!({"toolCallId": tool, "kind": kind, "title": format!("{kind} {path}"), "locations": [{"path": path}]});
        if let (Some(c), Some(o)) = (from, tc.as_object_mut()) {
            o.insert("_meta".into(), json!({"opencode/child-session": {"id": c, "parentID": "s1", "depth": 1}}));
        }
        json!({"jsonrpc": "2.0", "id": rpc, "method": "session/request_permission", "params": {"sessionId": "s1", "toolCall": tc, "options": [{"optionId": "y", "name": "Allow", "kind": "allow_once"}, {"optionId": "n", "name": "Reject", "kind": "reject_once"}]}})
    }

    fn answer_to(w: &[Value], rpc: u64) -> Option<String> {
        w.iter().find(|v| v.get("id") == Some(&json!(rpc)) && v.get("result").is_some()).and_then(|v| v.pointer("/result/outcome/optionId")).and_then(Value::as_str).map(str::to_owned)
    }

    fn tool(core: &Core, id: &str) -> Option<ToolCall> {
        core.get(id).and_then(|e| match &e.body {
            Body::Tool(t) => Some(t.as_ref().clone()),
            _ => None,
        })
    }

    #[test]
    fn acp_subagent_paused_request_waits_until_resumed() {
        let (mut a, mut core) = (Acp::new(None), TestCore::new());
        opened(&mut a, &mut core);
        feed(&mut a, &mut core, &[child("c1", "s1", "created")]);
        a.command(&mut core, Command::Pause { on: true, task: Some("c1".into()) });
        // Held: no answer, no card, its call waiting under it.
        feed(&mut a, &mut core, &[asks(7, "c1:t1", "edit", "/w/a.rs", Some("c1"))]);
        assert!(core.state.approvals.is_empty());
        assert_eq!(answer_to(&written(&mut core), 7), None);
        assert_eq!(core.get("c1:t1").and_then(|e| e.parent.clone()).as_deref(), Some("c1"));
        // The agent's own request isn't held by its subagent's pause.
        feed(&mut a, &mut core, &[asks(8, "t2", "edit", "/w/b.rs", None)]);
        assert_eq!(core.state.approvals.len(), 1);
        // Resumed: it's asked as it came, naming the subagent.
        a.command(&mut core, Command::Pause { on: false, task: Some("c1".into()) });
        assert_eq!(core.state.approvals.len(), 2);
        assert!(core.state.approvals.iter().any(|ap| ap.agent.as_deref() == Some("Explore c1") && ap.tool_id.as_deref() == Some("c1:t1")));
        // Paused again and the turn cancelled: what's held is answered cancelled.
        a.command(&mut core, Command::Pause { on: true, task: Some("c1".into()) });
        a.prompting = Some("p".into());
        feed(&mut a, &mut core, &[asks(9, "c1:t3", "read", "/w/c.rs", Some("c1"))]);
        let _ = written(&mut core);
        a.command(&mut core, Command::Interrupt);
        assert!(written(&mut core).iter().any(|v| v.get("id") == Some(&json!(9)) && v.pointer("/result/outcome/outcome") == Some(&json!("cancelled"))));
        // No such subagent: said so.
        a.command(&mut core, Command::Pause { on: true, task: Some("nope".into()) });
        assert!(core.events().any(|e| matches!(&e.body, Body::Notice { text, .. } if text.contains("no such subagent"))));
    }

    #[test]
    fn acp_off_refuses_and_ask_shows_with_reason() {
        let (mut a, mut core) = (Acp::new(None), TestCore::new());
        opened(&mut a, &mut core);
        core.state.perms = Some(Perms { edit: Grant::Off, run: Grant::Ask, ..Perms::default() });
        feed(&mut a, &mut core, &[asks(7, "t1", "edit", "/w/a.rs", None)]);
        assert_eq!(answer_to(&written(&mut core), 7).as_deref(), Some("n"));
        assert!(core.state.approvals.is_empty());
        let t = tool(&core, "t1");
        assert_eq!(t.as_ref().map(|t| t.status), Some(ToolStatus::Denied));
        assert!(t.and_then(|t| t.output).is_some_and(|o| o.contains("change files")));
        feed(&mut a, &mut core, &[asks(8, "t2", "execute", "/w", None)]);
        assert!(core.state.approvals.iter().any(|ap| ap.id == "8" && ap.reason.as_deref().is_some_and(|r| r.contains("run commands"))));
        // What its perms let go is asked as it always was.
        feed(&mut a, &mut core, &[asks(9, "t3", "read", "/w/a.rs", None)]);
        assert!(core.state.approvals.iter().any(|ap| ap.id == "9" && ap.reason.is_none()));
        // No limits: as before.
        let (mut a, mut core) = (Acp::new(None), TestCore::new());
        opened(&mut a, &mut core);
        feed(&mut a, &mut core, &[asks(7, "t1", "edit", "/w/a.rs", None)]);
        assert_eq!(answer_to(&written(&mut core), 7), None);
        assert!(core.state.approvals.iter().any(|ap| ap.id == "7" && ap.reason.is_none()));
    }

    #[test]
    fn acp_bypass_still_held_to_limits() {
        let (mut a, mut core) = (Acp::new(None).with_mode(Some(KILN_BYPASS)), TestCore::new());
        opened(&mut a, &mut core);
        core.state.perms = Some(Perms { edit: Grant::Off, run: Grant::Ask, folder: Some("src".into()), ..Perms::default() });
        feed(&mut a, &mut core, &[asks(7, "t1", "read", "/w/src/a.rs", None), asks(8, "t2", "edit", "/w/src/a.rs", None), asks(9, "t3", "execute", "/w", None), asks(10, "t4", "read", "/etc/passwd", None)]);
        let w = written(&mut core);
        // Bypass answers what its perms let go; Off is refused; Ask is a person's; outside its folder, refused.
        assert_eq!(answer_to(&w, 7).as_deref(), Some("y"));
        assert_eq!(answer_to(&w, 8).as_deref(), Some("n"));
        assert_eq!(answer_to(&w, 9), None);
        assert_eq!(answer_to(&w, 10).as_deref(), Some("n"));
        assert_eq!(core.state.approvals.iter().map(|ap| ap.id.as_str()).collect::<Vec<_>>(), ["9"]);
    }

    #[test]
    fn acp_session_perms_hold_own_requests() {
        // Every ACP agent's own requests (Devin's account adapter and the rest alike), and a named
        // subagent's within what it's given.
        for devin in [false, true] {
            let (mut a, mut core) = (Acp::new(None), TestCore::new());
            a.account = devin;
            opened(&mut a, &mut core);
            core.state.perms = Some(Perms { web: Grant::Off, ..Perms::default() });
            feed(&mut a, &mut core, &[child("c1", "s1", "created")]);
            a.command(&mut core, Command::Perms { perms: Some(Perms { run: Grant::Off, ..Perms::default() }), task: Some("c1".into()) });
            feed(&mut a, &mut core, &[asks(7, "t1", "fetch", "https://x", None), asks(8, "c1:t2", "execute", "/w", Some("c1")), asks(9, "t3", "execute", "/w", None), asks(10, "c1:t4", "fetch", "https://x", Some("c1"))]);
            let w = written(&mut core);
            assert_eq!(answer_to(&w, 7).as_deref(), Some("n"), "session Off holds the agent's own (devin {devin})");
            assert_eq!(answer_to(&w, 8).as_deref(), Some("n"), "the subagent's own Off");
            assert_eq!(answer_to(&w, 9), None, "the agent may run commands: a person's, as always");
            assert_eq!(answer_to(&w, 10).as_deref(), Some("n"), "a subagent never gets more than its session");
            a.command(&mut core, Command::Perms { perms: None, task: Some("nope".into()) });
            assert!(core.events().any(|e| matches!(&e.body, Body::Notice { text, .. } if text.contains("no such subagent"))));
        }
    }

    #[test]
    fn acp_opencode_children_are_subagents_in_the_tree() {
        use super::super::kinds::Adapter;
        let mut core = TestCore::new();
        core.state.cwd = "/w".into();
        let mut ad = Adapter::Acp(Box::new(Acp::new(None)));
        ad.start(&mut core);
        // kiln asks opencode for its subagents (other agents ignore what they don't know).
        let w = written(&mut core);
        assert_eq!(w.first().and_then(|v| v.pointer("/params/clientCapabilities/_meta/opencode~1child-session-updates")), Some(&json!(true)));
        for l in [json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 1, "agentCapabilities": {}}}), json!({"jsonrpc": "2.0", "id": 2, "result": {"sessionId": "s1"}}), child("c1", "s1", "created")] {
            ad.line(&mut core, &l.to_string());
        }
        let update = |u: Value| json!({"jsonrpc": "2.0", "method": "_opencode/session/child_update", "params": {"rootSessionId": "s1", "childSessionId": "c1", "parentSessionId": "s1", "depth": 1, "type": "update", "update": u}});
        ad.line(&mut core, &update(json!({"sessionUpdate": "tool_call", "toolCallId": "c1:t1", "kind": "read", "title": "Read a.rs", "status": "in_progress"})).to_string());
        ad.line(&mut core, &update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Found it."}})).to_string());
        // Its spawning call names it.
        ad.line(&mut core, &json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1", "update": {"sessionUpdate": "tool_call", "toolCallId": "spawn", "kind": "other", "title": "subagent", "status": "in_progress", "rawInput": {"description": "Explore c1", "sessionID": "c1"}}}}).to_string());
        let t = core.state.tasks.iter().find(|t| t.id == "c1").cloned();
        assert!(t.as_ref().is_some_and(|t| t.subagent() && t.status == "running" && t.pausable && t.tool_uses == 1 && t.summary.as_deref() == Some("Found it.") && t.takes == [SendMode::Queue] && t.via.as_deref() == Some("parent")), "{t:?}");
        assert_eq!(core.get("c1:t1").and_then(|e| e.parent.clone()).as_deref(), Some("c1"));
        assert_eq!(tool(&core, "spawn").and_then(|t| t.task).as_deref(), Some("c1"));
        ad.line(&mut core, &child("c1", "s1", "completed").to_string());
        let t = core.state.tasks.iter().find(|t| t.id == "c1").cloned();
        assert!(t.as_ref().is_some_and(|t| t.status == "completed" && t.ended.is_some() && !t.pausable), "{t:?}");
        // Something it doesn't know: ignored, as before.
        ad.line(&mut core, &json!({"jsonrpc": "2.0", "method": "_other/thing", "params": {}}).to_string());
        assert_eq!(core.state.tasks.len(), 1);
    }

    #[test]
    fn acp_nested_child_under_its_parent() {
        let (mut a, mut core) = (Acp::new(None), TestCore::new());
        opened(&mut a, &mut core);
        feed(&mut a, &mut core, &[child("c1", "s1", "created"), child("c2", "c1", "running"), child("c2", "c1", "interrupted")]);
        let up = |id: &str| core.state.tasks.iter().find(|t| t.id == id).map(|t| (t.parent_task.clone(), t.status.clone()));
        assert_eq!(up("c1"), Some((None, "running".into())));
        assert_eq!(up("c2"), Some((Some("c1".into()), "stopped".into())));
        // A pause of the one above holds the one under it.
        a.command(&mut core, Command::Pause { on: true, task: Some("c1".into()) });
        feed(&mut a, &mut core, &[child("c3", "c1", "running"), asks(7, "c3:t1", "read", "/w/a.rs", Some("c3"))]);
        assert!(core.state.approvals.is_empty());
    }

    #[test]
    fn acp_opencode_message_goes_by_its_parent() {
        use super::super::kinds::Adapter;
        let mut core = TestCore::new();
        core.state.cwd = "/w".into();
        let mut ad = Adapter::Acp(Box::new(Acp::new(None)));
        ad.start(&mut core);
        for l in [json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 1, "agentCapabilities": {}}}), json!({"jsonrpc": "2.0", "id": 2, "result": {"sessionId": "s1"}}), child("c1", "s1", "created")] {
            ad.line(&mut core, &l.to_string());
        }
        let send = |id: &str, text: &str, task: Option<&str>| Command::Send { id: id.into(), text: text.into(), mode: SendMode::Queue, attachments: Vec::new(), overrides: None, reply_to: None, task: task.map(str::to_owned) };
        ad.command(&mut core, send("m1", "Port the parser", None));
        let w = written(&mut core);
        let pid = w.iter().find(|v| v.get("method").and_then(Value::as_str) == Some("session/prompt")).and_then(|p| p.get("id").cloned()).unwrap_or_default();
        // Its agent's turn runs: the message waits for it in its thread.
        ad.command(&mut core, send("m2", "Look at lexer.rs too", Some("c1")));
        assert!(core.state.tasks.iter().any(|t| t.id == "c1" && t.queue.iter().any(|m| m.id == "m2")));
        assert!(!written(&mut core).iter().any(|v| v.get("method").and_then(Value::as_str) == Some("session/prompt")));
        // The turn ends: the agent is asked to pass it on, by the subagent's session id.
        ad.line(&mut core, &json!({"jsonrpc": "2.0", "id": pid, "result": {"stopReason": "end_turn"}}).to_string());
        ad.tick(&mut core);
        let w = written(&mut core);
        let prompt = w.iter().find(|v| v.get("method").and_then(Value::as_str) == Some("session/prompt")).map(Value::to_string).unwrap_or_default();
        assert!(prompt.contains("Look at lexer.rs too") && prompt.contains(r#"sessionID \"c1\""#), "{prompt}");
        assert!(core.state.tasks.iter().any(|t| t.id == "c1" && t.queue.is_empty()));
        assert_eq!(core.state.delivery.get("m2"), Some(&Delivery::Sent));
        // One that ended still takes a follow-up (opencode resumes it).
        ad.line(&mut core, &child("c1", "s1", "completed").to_string());
        assert!(core.state.tasks.iter().any(|t| t.id == "c1" && t.takes == [SendMode::Queue]));
    }

    /// Cursor's ACP server as `agent acp` (2026.11.11) answers: its `initialize` (its one sign-in,
    /// `cursor_login`) and a session with its modes (Agent, Plan, Ask).
    fn cursor_session() -> (Acp, Core) {
        let mut a = Acp::from_spec(&super::super::session::Spec { kind: "cursor".into(), ..Default::default() });
        let mut core = Core::new();
        core.state.cwd = "/w".into();
        a.start(&mut core);
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 1, "result": cursor_init()})]);
        let modes = json!({"currentModeId": "agent", "availableModes": [{"id": "agent", "name": "Agent", "description": "Full agent capabilities with tool access"}, {"id": "plan", "name": "Plan", "description": "Read-only mode for planning and designing before implementation"}, {"id": "ask", "name": "Ask", "description": "Q&A mode - no edits or command execution"}]});
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 2, "result": {"sessionId": "c1", "modes": modes}})]);
        let _ = written(&mut core);
        (a, core)
    }

    fn cursor_init() -> Value {
        json!({"protocolVersion": 1, "agentCapabilities": {"loadSession": true, "mcpCapabilities": {"http": true, "sse": true}, "promptCapabilities": {"audio": false, "embeddedContext": false, "image": true}, "sessionCapabilities": {"list": {}}}, "authMethods": [{"id": "cursor_login", "name": "Cursor Login", "description": "Authenticate using existing Cursor login credentials. Run 'agent login' first if not logged in."}]})
    }

    fn approve(id: &str, decision: Decision, message: Option<&str>, choices: Option<Vec<ChoiceAnswer>>) -> Command {
        Command::Approve { id: id.into(), decision, message: message.map(str::to_owned), always: None, answers: None, choices }
    }

    /// Cursor's questions (`cursor/ask_question`, cursor.com/docs/cli/acp) wait on a person, kiln's
    /// Bypass or not, and their answers go back as the ids of the options chosen; skipped, with the
    /// person's words.
    #[test]
    fn cursors_questions_wait_on_a_person_and_go_back_as_its_option_ids() -> anyhow::Result<()> {
        let (mut a, mut core) = cursor_session();
        assert_eq!(core.state.mode, "agent");
        a.command(&mut core, Command::SetMode { mode: KILN_BYPASS.into() });
        let _ = written(&mut core);
        let ask = json!({"toolCallId": "call_123", "title": "Need input", "questions": [
            {"id": "q1", "prompt": "Which mode should I use?", "options": [{"id": "agent", "label": "Agent"}, {"id": "plan", "label": "Plan"}], "allowMultiple": false},
            {"id": "q2", "prompt": "Which files?", "options": [{"id": "a", "label": "a.rs"}, {"id": "b", "label": "b.rs"}], "allowMultiple": true},
        ]});
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 40, "method": "cursor/ask_question", "params": ask})]);
        assert!(written(&mut core).is_empty(), "nothing but a person answers it");
        let approval = core.state.approvals.first().cloned().ok_or_else(|| anyhow::anyhow!("no question shown"))?;
        assert_eq!((approval.tool, approval.title.as_str()), (ToolKind::Question, "Need input"));
        assert_eq!(approval.questions.iter().map(|q| (q.id.as_str(), q.multi, q.options.len())).collect::<Vec<_>>(), [("q1", false, 2), ("q2", true, 2)]);
        let choices = vec![
            ChoiceAnswer { question: "Which mode should I use?".into(), id: Some("q1".into()), selected: vec!["Plan".into()], other: None, note: None },
            ChoiceAnswer { question: "Which files?".into(), id: None, selected: vec!["a.rs".into(), "b.rs".into()], other: None, note: None },
        ];
        a.command(&mut core, approve("40", Decision::Allow, None, Some(choices)));
        assert_eq!(written(&mut core), [json!({"jsonrpc": "2.0", "id": 40, "result": {"outcome": {"outcome": "answered", "answers": [{"questionId": "q1", "selectedOptionIds": ["plan"]}, {"questionId": "q2", "selectedOptionIds": ["a", "b"]}]}}})]);
        assert!(core.state.approvals.is_empty());
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 41, "method": "cursor/ask_question", "params": ask})]);
        a.command(&mut core, approve("41", Decision::Deny, Some("Decide yourself"), None));
        assert_eq!(written(&mut core), [json!({"jsonrpc": "2.0", "id": 41, "result": {"outcome": {"outcome": "skipped", "reason": "Decide yourself"}}})]);
        Ok(())
    }

    /// Cursor's plan to approve (`cursor/create_plan`) waits for a person: accepted, or rejected
    /// with their words in its answer (not sent again as a prompt); its plan's to-dos are the
    /// session's.
    #[test]
    fn cursors_plans_wait_for_approval_and_a_rejection_carries_the_persons_words() -> anyhow::Result<()> {
        let (mut a, mut core) = cursor_session();
        let todos = json!([{"id": "todo-1", "content": "Inspect current tab sizing logic", "status": "completed"}, {"id": "todo-2", "content": "Update layout calculations", "status": "in_progress"}, {"id": "todo-3", "content": "Verify editor behavior", "status": "pending"}]);
        let plan = json!({"toolCallId": "call_124", "name": "Refactor tabs layout", "overview": "Tighten layout behavior and preserve existing UX.", "plan": "1. Inspect current tab sizing logic.\n2. Update layout calculations.\n3. Verify editor behavior.", "todos": todos, "isProject": false});
        let entries = json!([{"content": "Inspect current tab sizing logic", "priority": "medium", "status": "completed"}, {"content": "Update layout calculations", "priority": "medium", "status": "in_progress"}, {"content": "Verify editor behavior", "priority": "medium", "status": "pending"}]);
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "c1", "update": {"sessionUpdate": "plan", "entries": entries}}}), json!({"jsonrpc": "2.0", "id": 42, "method": "cursor/create_plan", "params": plan})]);
        let approval = core.state.approvals.first().cloned().ok_or_else(|| anyhow::anyhow!("no plan shown"))?;
        assert_eq!((approval.tool, approval.title.as_str(), approval.detail.as_deref()), (ToolKind::Plan, "Refactor tabs layout", Some("Tighten layout behavior and preserve existing UX.")));
        assert!(approval.plan.as_deref().is_some_and(|p| p.starts_with("1. Inspect current tab sizing logic.")));
        assert_eq!(core.state.todos.len(), 3);
        a.command(&mut core, approve("42", Decision::Deny, Some("Keep the old sizing"), None));
        assert_eq!(written(&mut core), [json!({"jsonrpc": "2.0", "id": 42, "result": {"outcome": {"outcome": "rejected", "reason": "Keep the old sizing"}}})]);
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 43, "method": "cursor/create_plan", "params": plan})]);
        a.command(&mut core, approve("43", Decision::Allow, None, None));
        assert_eq!(written(&mut core), [json!({"jsonrpc": "2.0", "id": 43, "result": {"outcome": {"outcome": "accepted"}}})]);
        Ok(())
    }

    /// Cursor's to-dos (`cursor/update_todos`): the list given, or merged into the list by id.
    #[test]
    fn cursors_to_dos_replace_the_list_or_merge_into_it_by_id() {
        let (mut a, mut core) = cursor_session();
        let update = |merge: bool, todos: Value| json!({"jsonrpc": "2.0", "method": "cursor/update_todos", "params": {"toolCallId": "call_125", "todos": todos, "merge": merge}});
        let now = |core: &Core| core.state.todos.iter().map(|t| (t.text.clone(), t.status.clone())).collect::<Vec<_>>();
        let pair = |text: &str, status: &str| (text.to_owned(), status.to_owned());
        feed(&mut a, &mut core, &[update(false, json!([{"id": "1", "content": "Set up project structure", "status": "completed"}, {"id": "2", "content": "Add authentication", "status": "in_progress"}, {"id": "3", "content": "Write unit tests", "status": "pending"}]))]);
        assert_eq!(now(&core), [pair("Set up project structure", "completed"), pair("Add authentication", "in_progress"), pair("Write unit tests", "pending")]);
        feed(&mut a, &mut core, &[update(true, json!([{"id": "2", "content": "Add authentication", "status": "completed"}, {"id": "4", "content": "Ship it", "status": "pending"}]))]);
        assert_eq!(now(&core), [pair("Set up project structure", "completed"), pair("Add authentication", "completed"), pair("Write unit tests", "pending"), pair("Ship it", "pending")]);
        feed(&mut a, &mut core, &[update(false, json!([{"id": "9", "content": "Only this", "status": "pending"}]))]);
        assert_eq!(now(&core), [pair("Only this", "pending")]);
    }

    /// Not signed in, Cursor opens no session and says so; signed in through kiln's account card,
    /// it takes the sign-in through `authenticate` (it knew only the one it started with) and then
    /// its session opens.
    #[test]
    fn cursor_takes_a_sign_in_made_in_kiln_through_authenticate_then_opens_its_session() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&super::super::session::Spec { kind: "cursor".into(), ..Default::default() });
        let mut core = Core::new();
        a.start(&mut core);
        let _ = written(&mut core);
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 1, "result": cursor_init()})]);
        let w = written(&mut core);
        assert!(!w.iter().any(|v| v.get("method") == Some(&json!("authenticate"))), "it's never asked to sign in by itself");
        let new = w.iter().find(|v| v.get("method") == Some(&json!("session/new"))).cloned().ok_or_else(|| anyhow::anyhow!("no session/new: {w:?}"))?;
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": new.get("id"), "error": {"code": -32000, "message": "Authentication required", "data": {"message": "Authentication required. Please run 'agent login' first, then call authenticate() with methodId 'cursor_login'."}}})]);
        assert_eq!(core.state.status, Status::Exited);
        assert!(core.events().any(|e| matches!(&e.body, Body::Notice { text, .. } if text.contains("/login"))));
        assert!(core.meta.commands.iter().any(|c| c.name == "login"), "its /login is kiln's account card");
        a.command(&mut core, Command::Control { id: "account".into(), value: None });
        let auth = request(&mut core, "authenticate")?;
        assert_eq!(auth.pointer("/params/methodId"), Some(&json!("cursor_login")));
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": auth.get("id"), "result": {}})]);
        let new = request(&mut core, "session/new")?;
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": new.get("id"), "result": {"sessionId": "c1"}})]);
        assert_eq!(core.state.harness_session.as_deref(), Some("c1"));
        assert_eq!(core.state.status, Status::Idle);
        // Devin's own model catalog and mid-turn prompts aren't Cursor's.
        assert!(!a.devin() && a.steering == Some(false));
        Ok(())
    }

    /// A session's models take each one's efforts from the catalog kiln knows (Antigravity's: `agy models` folded,
    /// `catalog::agy_catalog`) where the session says none for it: an ACP agent says them for the model in use alone.
    #[test]
    fn a_sessions_models_take_their_efforts_from_the_catalog() {
        let model = |id: &str, efforts: &[&str]| ModelOption { id: id.into(), label: id.into(), efforts: efforts.iter().map(|e| (*e).to_owned()).collect(), ..ModelOption::default() };
        let mut known = vec![model("gemini-4-neon", &["low", "high"])];
        with_catalog(&mut known, vec![model("gemini-4-neon", &["low", "medium", "high", "xhigh"]), model("gemini-3.8-flash", &["low", "medium", "high"])]);
        let got: Vec<(&str, usize)> = known.iter().map(|m| (m.id.as_str(), m.efforts.len())).collect();
        assert_eq!(got, [("gemini-4-neon", 2), ("gemini-3.8-flash", 3)], "the session's own for the one in use, the catalog's for the others");
    }

    /// Antigravity signs in with the ACP method kiln keeps for it before its session opens (where
    /// it offers that method), takes /login and /logout, and starts again on a sign-in from kiln.
    #[test]
    fn antigravity_authenticates_with_kilns_sign_in_and_starts_again_on_a_new_one() -> anyhow::Result<()> {
        let spec = super::super::session::Spec { kind: "antigravity".into(), ..Default::default() };
        let methods = json!([{"id": "oauth-personal", "name": "Log in with Google"}, {"id": "gemini-api-key", "name": "Gemini API key"}]);
        let mut a = Acp::from_spec(&spec).with_sign_in(Some("gemini-api-key".into()));
        let mut core = Core::new();
        a.start(&mut core);
        message(&mut a, &mut core, "first", SendMode::Queue);
        let init = request(&mut core, "initialize")?;
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": init.get("id"), "result": {"protocolVersion": 1, "authMethods": methods}})]);
        let w = written(&mut core);
        let auth = w.iter().find(|v| v.get("method") == Some(&json!("authenticate"))).cloned().ok_or_else(|| anyhow::anyhow!("no authenticate: {w:?}"))?;
        assert_eq!(auth.pointer("/params/methodId"), Some(&json!("gemini-api-key")));
        assert!(!w.iter().any(|v| v.get("method") == Some(&json!("session/new"))), "its session waits for the sign-in");
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": auth.get("id"), "result": {}})]);
        let session = request(&mut core, "session/new")?;
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": session.get("id"), "result": {"sessionId": "s1"}})]);
        let prompt = request(&mut core, "session/prompt")?;
        assert_eq!(prompt.pointer("/params/prompt/0/text"), Some(&json!("first")));
        assert!(core.meta.commands.iter().any(|c| c.name == "login") && core.meta.commands.iter().any(|c| c.name == "logout"));
        // Devin's own model catalog isn't Antigravity's; it steers all the same (its ACP server takes a message
        // into its turn).
        assert!(!a.devin() && a.steering == Some(true));
        // Signed in from kiln: it starts again, as agy reads its credentials as it starts; not
        // under a turn.
        core.effects.clear();
        a.command(&mut core, Command::Control { id: "account".into(), value: None });
        assert!(!core.effects.iter().any(|e| matches!(e, Effect::Restart { .. })), "not under a turn");
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": prompt.get("id"), "result": {"stopReason": "end_turn"}})]);
        assert!(core.effects.iter().any(|e| matches!(e, Effect::Restart { resume_at: None })), "once its turn ends");

        // A method it doesn't offer, or none: its own sign-in.
        let mut b = Acp::from_spec(&spec).with_sign_in(Some("agent-platform".into()));
        let mut core = Core::new();
        b.start(&mut core);
        let init = request(&mut core, "initialize")?;
        feed(&mut b, &mut core, &[json!({"jsonrpc": "2.0", "id": init.get("id"), "result": {"protocolVersion": 1, "authMethods": methods}})]);
        request(&mut core, "session/new")?;
        // Refused: what it said, and how to sign in from kiln.
        let mut c = Acp::from_spec(&spec);
        let mut core = Core::new();
        c.start(&mut core);
        let init = request(&mut core, "initialize")?;
        feed(&mut c, &mut core, &[json!({"jsonrpc": "2.0", "id": init.get("id"), "result": {"protocolVersion": 1}})]);
        let session = request(&mut core, "session/new")?;
        feed(&mut c, &mut core, &[json!({"jsonrpc": "2.0", "id": session.get("id"), "error": {"code": -32000, "message": "Authentication required"}})]);
        let said = core.state.exit.as_ref().and_then(|e| e.error.clone()).unwrap_or_default();
        assert!(said.contains("Authentication required") && said.contains("/login"), "{said}");
        // A sign-in from kiln then starts it again.
        c.command(&mut core, Command::Control { id: "account".into(), value: None });
        assert!(core.effects.iter().any(|e| matches!(e, Effect::Restart { resume_at: None })));
        // A sign-in it turns down says so.
        let mut d = Acp::from_spec(&spec).with_sign_in(Some("gemini-api-key".into()));
        let mut core = Core::new();
        d.start(&mut core);
        let init = request(&mut core, "initialize")?;
        feed(&mut d, &mut core, &[json!({"jsonrpc": "2.0", "id": init.get("id"), "result": {"protocolVersion": 1, "authMethods": methods}})]);
        let auth = request(&mut core, "authenticate")?;
        feed(&mut d, &mut core, &[json!({"jsonrpc": "2.0", "id": auth.get("id"), "error": {"code": -32000, "message": "API key not valid"}})]);
        let said = core.state.exit.as_ref().and_then(|e| e.error.clone()).unwrap_or_default();
        assert!(core.state.status == Status::Exited && said.contains("gemini-api-key") && said.contains("API key not valid") && said.contains("/login"), "{said}");
        Ok(())
    }

    /// A message steered into Antigravity's turn goes to it at once: agy answers the prompt it joined there and then,
    /// with no usage, goes on in the same turn, and gives the whole turn's usage with the last answer
    /// (docs/research/agy-acp/steer-1.5.14-macos-arm64.log). The turn ends once, its tokens counted once.
    #[test]
    fn a_message_steered_into_antigravitys_turn_goes_at_once_and_its_usage_comes_with_the_last() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&super::super::session::Spec { kind: "antigravity".into(), ..Default::default() });
        let mut core = Core::new();
        a.start(&mut core);
        let init = request(&mut core, "initialize")?;
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": init.get("id"), "result": {"protocolVersion": 1}})]);
        let session = request(&mut core, "session/new")?;
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": session.get("id"), "result": {"sessionId": "s1"}})]);
        assert!(core.meta.features.iter().any(|f| f == "steer"), "{:?}", core.meta.features);
        message(&mut a, &mut core, "count", SendMode::Queue);
        let first = request(&mut core, "session/prompt")?;
        message(&mut a, &mut core, "steer", SendMode::Steer);
        let steered = request(&mut core, "session/prompt")?;
        assert_eq!(steered.pointer("/params/prompt/0/text"), Some(&json!("steer")), "it goes at once");
        // agy answers the first at once, with no usage; the turn goes on.
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": first.get("id"), "result": {"stopReason": "end_turn"}})]);
        assert_eq!((core.state.status, core.state.usage.turns), (Status::Running, 0));
        // Its last answer, with the whole turn's usage.
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": steered.get("id"), "result": {"stopReason": "end_turn", "usage": {"inputTokens": 10875, "outputTokens": 90, "cachedReadTokens": 6624}}})]);
        assert_eq!((core.state.status, core.state.usage.turns, core.state.usage.input_tokens, core.state.usage.output_tokens), (Status::Idle, 1, 10875, 90));
        assert_eq!((core.state.delivery.get("count"), core.state.delivery.get("steer")), (Some(&Delivery::Completed), Some(&Delivery::Completed)));
        Ok(())
    }
}
