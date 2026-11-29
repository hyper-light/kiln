//! Harnesses that speak the Agent Client Protocol (ACP: JSON-RPC 2.0 over stdio, as Zed and
//! other editors drive agents): Gemini CLI (`gemini --acp`), opencode (`opencode acp`), Goose
//! (`goose acp`), Amp through its ACP adapter, and any other ACP agent. kiln is the client: it
//! opens (or loads) a session, sends prompts, streams the agent's messages, thoughts, tool calls
//! (with diffs) and plan, answers its permission requests, switches modes and cancels turns.
//!
//! kiln advertises no file-system or terminal capabilities but Antigravity's file reads, so agents
//! use their own tools. Steering waits for the turn unless Devin advertises its mid-turn prompt
//! extension. Antigravity's ACP server takes a message into its turn too, from agy 1.5.0: it
//! answers the prompt the message joined at once, and gives the whole turn's usage with the last
//! (agy 1.5.14, docs/research/agy-acp/steer-1.5.14-macos-arm64.log).
//!
//! Devin CLI (`devin acp`) uses this adapter too, including ACP's session config options.
//!
//! So does Cursor's CLI (`agent acp`, cursor.com/docs/cli/acp): its questions
//! (`cursor/ask_question`) and plans to approve (`cursor/create_plan`), requests of its own that it
//! waits on, are a person's to answer, and its to-dos (`cursor/update_todos`) are the session's.
//!
//! And the Antigravity CLI's own ACP server (`agy acp`, agy 1.5 or newer), driven as t3code drives
//! it, since Google bans clients that behave unexpectedly (docs/research/agy-t3code/README.md):
//! what it is sent and answered is `kiln_ci::agy::wire`'s to decide, and this is its edge. It
//! authenticates with its account's method before its session opens, and starts again on a sign-in
//! from kiln, as agy reads its credentials as it starts.

use std::collections::HashMap;

use kiln_ci::agy::Method;
use kiln_ci::agy::account::{self, Gone};
use kiln_ci::agy::wire::{self, flight, link, outcome, reads, records, settings, turn};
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
    /// Antigravity's `authenticate` again after `-32000`, before its session open's one retry
    /// (agy-t3code A24).
    Reauth,
    /// An Antigravity setting written (agy-t3code A42): the want it carries out, and the mode
    /// `session/set_mode` sets where that's how it went.
    AgySetting(settings::Want, Option<String>),
    /// Antigravity's `session/close` at its teardown (agy-t3code A34).
    Close,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Ask {
    rpc: Value,
    /// (option id, kind) as the agent offered them.
    options: Vec<(String, String)>,
    /// A request of Cursor's own it waits on, rather than one to go ahead.
    #[serde(default)]
    cursor: Option<CursorAsk>,
    /// One of Antigravity's (agy-t3code A47, A50).
    #[serde(default)]
    agy: Option<AgyAsk>,
}

/// What Antigravity asked a person, kept to answer it in its own terms.
#[derive(Debug, Clone, Serialize, Deserialize)]
enum AgyAsk {
    /// A request to go ahead: its options as agy sent them (A47).
    Permission(Vec<Value>),
    /// A question of its own, an `interaction_` call: the request's params (A47).
    Question(Value),
    /// A form: the method it came by and its params (A50).
    Form(String, Value),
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
    /// Antigravity's own wire (agy-t3code).
    #[serde(default)]
    agy: Agy,
}

/// Antigravity's wire state (agy-t3code): what it said it takes, kiln's mode for it, and the opens,
/// settings, turns and limits its sessions go through.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Agy {
    /// What its `initialize` said (A22).
    agent: wire::Agent,
    /// What a person picked for it, kiln's mode among it (A43, A44), which agy's own isn't.
    selection: settings::Selection,
    /// What its session was last set up with; none where it has still to be.
    configured: Option<settings::Selection>,
    /// What it's being set up with now.
    writing: Option<settings::Selection>,
    /// agy's own mode as that left it, and kiln's mode before agy last changed its own (A44).
    left_mode: Option<String>,
    mode_before: Option<settings::Mode>,
    /// The mode the turn under way started in: what kiln answers its requests by (A47).
    turn_mode: Option<settings::Mode>,
    /// Its session answer's `modes`, its current mode kept as it changes (A42).
    modes: Option<Value>,
    /// The settings still to write, in A43's order.
    wants: Vec<settings::Want>,
    /// The start's session open went again after a sign-in (A24).
    retried: bool,
    /// The session to load once `session/new` answers: the one a restarted process had (A33).
    reload: Option<String>,
    /// The session `session/load` loads: its updates are dropped until it answers (A33).
    loading: Option<String>,
    /// Its stderr, read for sign-in links (A10).
    stderr: link::Stderr,
    /// Requests with a limit (A61): id, method, and when (Unix ms) kiln gives up on it.
    deadlines: Vec<(u64, String, i64)>,
    /// When the prompt Stop cancelled must have ended (A38).
    cancel_by: Option<i64>,
    /// A message waiting on its attachments' files, and agy's record, before it goes (A36, A40): kiln's
    /// queue has it until it does.
    preparing: Option<QueueItem>,
    /// Stop came while its turn's first message waited so: by when it goes, else it's given up (A38).
    stop_by: Option<i64>,
    /// `/compact` held for its session's commands, until when (A62); kiln's queue has it meanwhile.
    compact: Option<(QueueItem, i64)>,
    /// The commands it advertises for its session; none until they come (A62, A63).
    commands: Option<Vec<String>>,
    /// The turn's prompts (A37).
    flights: flight::Flights,
    /// The turn, kept open through agy's work past its prompt (A39, A41, A67).
    turn: turn::Turn,
    /// The turn's message takes no steers: it's `/compact` or `/logout` (A37).
    maintenance: bool,
    /// The turn's tokens, its prompts' together (A51).
    usage: Option<Value>,
    /// A passing failure was gone on from in this turn (A40).
    resumed: bool,
    /// What kiln says to go on from one, while agy's record is read before it goes (A40).
    going_on: Option<String>,
    /// Its newest prompt was answered, or is silent, and agy's records are being read for how it ended
    /// (A39-A41).
    settling: Option<Settling>,
    /// Queued messages to go into the turn once what's being read is (A37).
    steers: Vec<String>,
    /// The files agy's subagents read through kiln (A48), and its reads kiln hasn't answered: each
    /// request's id, its params and the turn's folder.
    reads: reads::Reads,
    file_reads: Vec<(Value, Value, String)>,
    /// Active `Run update_steps` tool calls whose `rawInput.steps` synthesize ACP `plan` updates
    /// (PROTO:606-633).
    #[serde(default)]
    update_steps: std::collections::BTreeSet<String>,
    /// Its process starts again before its next message (A40, A41), in a fresh session where its saved
    /// one can't go on.
    restart: bool,
    fresh: bool,
    /// Its account's profile on this machine, whose records are read for its turns (A39, A40, A67); none
    /// where its files aren't this machine's.
    profile: Option<String>,
    /// kiln's standing text for its system prompt: kiln's installed-skills list (Decisions), the
    /// catalogue it says, and whether its session opened with it.
    system_prompt: Option<String>,
    standing: Option<(String, bool)>,
    told: bool,
    /// kiln's MCP server over HTTP where kiln serves it: endpoint and `Authorization` (A32).
    mcp_http: Option<(String, String)>,
    /// Why kiln ended its process, which its exit's own words don't replace, and what starts it again.
    ended: Option<String>,
    rest: Option<Rest>,
    /// Its start was refused, or it asked for a sign-in: one starts it again (A25).
    refused: bool,
    /// It starts again for a sign-in: its session is resumed, not loaded (A33).
    signing_in: bool,
}

/// What starts Antigravity again once kiln ended its process (agy-t3code A22-A25, A38, A41, A60).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Rest {
    /// Its next message.
    Message,
    /// A person: its start failed, or it's signed out.
    Person,
}

/// How a prompt ended is being read in agy's records.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Settling {
    rpc: u64,
    /// The log as it was before the prompt (A40), and the prompt's stop reason.
    watch: outcome::Watch,
    stop: String,
    /// It's a silent prompt's, which ends by then whatever they say (A41; Unix ms).
    silent_by: Option<i64>,
}

/// Job names of Antigravity's file work, its request's id or its message's after them.
const AGY_READ: &str = "agy-read:";
const AGY_PROMPT: &str = "agy-prompt:";
/// Those of reading how a prompt ended, its request's id after it, agy's records later in its turn, a
/// look's after it, and agy's record before kiln goes on from a passing failure.
const AGY_SETTLE: &str = "agy-settle:";
const AGY_LOOK: &str = "agy-look:";
const AGY_GO_ON: &str = "agy-go-on";

/// kiln's mode for Antigravity by its id: agy's own, as kiln offers them, and kiln's Ask and Bypass
/// (agy-t3code A44).
fn agy_mode_of(id: &str) -> Option<settings::Mode> {
    match id {
        KILN_BYPASS => Some(settings::Mode::Bypass),
        KILN_ASK | "" => Some(settings::Mode::Ask),
        id => settings::Mode::of_agy(id),
    }
}

/// The id kiln shows for its mode for Antigravity.
fn agy_mode_id(mode: settings::Mode) -> &'static str {
    match mode {
        settings::Mode::Plan => "plan",
        settings::Mode::Ask => "default",
        settings::Mode::AcceptEdits => "accept-edits",
        settings::Mode::Auto => "auto",
        settings::Mode::Bypass => KILN_BYPASS,
    }
}

/// A person's answers to a form's questions as agy's form reads them (A50): each chosen option's
/// value, else the text typed.
fn form_answers(form: &wire::ask::Form, choices: &[ChoiceAnswer]) -> serde_json::Map<String, Value> {
    let mut answers = serde_json::Map::new();
    for q in &form.questions {
        let Some(c) = choices.iter().find(|c| c.id.as_deref() == Some(q.id.as_str())).or_else(|| choices.iter().find(|c| c.question == q.question)) else { continue };
        let picked: Vec<String> = c.selected.iter().filter_map(|label| q.options.iter().find(|o| o.label == *label).map(|o| o.value.clone())).collect();
        let answer = if q.multi {
            json!(picked)
        } else if let Some(value) = picked.into_iter().next() {
            json!(value)
        } else if let Some(text) = &c.other {
            json!(text)
        } else {
            continue;
        };
        answers.insert(q.id.clone(), answer);
    }
    answers
}

/// An attachment as Antigravity's prompt reads it (A36): attached as an image where its type is one.
fn agy_attachment(a: &super::model::Attachment) -> wire::prompt::Attachment<'_> {
    wire::prompt::Attachment { image: a.mime.to_ascii_lowercase().starts_with("image/"), name: &a.name, mime: &a.mime, path: a.path.as_deref(), pasted: false }
}

/// Antigravity's file work, done off the event loop, as adapters do no filesystem work (agy-t3code
/// A36, A39, A40, A48, A67). [`AgyWork::run`]'s answer comes back as a run's end.
#[derive(Debug, Clone, PartialEq)]
pub enum AgyWork {
    /// `fs/read_text_file`'s params, served from the turn's folder and kiln's attachments folder.
    Read { params: Value, cwd: String },
    /// The blocks a message's attachments go to agy as, after `text`, its words with their paths; and
    /// agy's log as it is before the message goes, in this profile and of this session (A40).
    Prompt { text: String, attachments: Vec<super::model::Attachment>, agent: wire::Agent, record: Option<(String, String)> },
    /// What agy's records of `session` in `profile` say: of the children `calls` launched and a queued
    /// reply (A39, A67), and of how a prompt ended (A40).
    Records { profile: String, session: String, calls: Vec<String>, outcome: Option<Outcome> },
}

/// A prompt whose outcome is read (A40): the log as it was before it, its stop reason, and whether it's a
/// silent prompt's (A41).
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    watch: outcome::Watch,
    stop: String,
    silent: bool,
}

impl AgyWork {
    /// Does it, given the session's attachments folder: JSON with `result`, `blocks` or `error`.
    pub fn run(&self, attachments: &std::path::Path) -> String {
        let os = if cfg!(windows) {
            kiln_ci::agy::Os::Windows
        } else if cfg!(target_os = "macos") {
            kiln_ci::agy::Os::Macos
        } else {
            kiln_ci::agy::Os::Linux
        };
        let answer = match self {
            AgyWork::Read { params, cwd } => {
                let folder = attachments.to_string_lossy();
                match wire::files::read_text_file(os, &Disk, &[cwd.as_str(), &*folder], params) {
                    Ok(result) => json!({"result": result}),
                    Err(e) => json!({"error": e.json()}),
                }
            }
            AgyWork::Prompt { text, attachments, agent, record } => {
                let views: Vec<wire::prompt::Attachment<'_>> = attachments.iter().map(agy_attachment).collect();
                let blocks = if views.is_empty() { Ok(Vec::new()) } else { wire::prompt::blocks(os, text, &views, agent, &Disk) };
                let watch = record.as_ref().map(|(profile, session)| outcome::Watch::before(os, &Disk, &SessionLog, profile, session));
                match blocks {
                    Ok(blocks) => json!({"blocks": blocks, "watch": watch}),
                    Err(e) => json!({"error": e.json()}),
                }
            }
            AgyWork::Records { profile, session, calls, outcome } => {
                let checked = outcome
                    .as_ref()
                    .map(|o| o.watch.check(os, &Disk, &SessionLog, &o.stop, (!o.silent).then(Core::now), o.silent))
                    .unwrap_or(outcome::Outcome::None);
                let (completed, failure) = match checked {
                    outcome::Outcome::Completed => (true, None),
                    outcome::Outcome::Failed(f) => (false, Some(f)),
                    outcome::Outcome::None => (false, None),
                };
                json!({"completed": completed, "failure": failure, "looked": records::look(os, &Disk, profile, session, calls)})
            }
        };
        answer.to_string()
    }
}

/// This machine's files, as Antigravity's file rules read them.
struct Disk;

impl wire::files::Files for Disk {
    fn real(&self, path: &str) -> Option<String> {
        let real = std::fs::canonicalize(path).ok()?.to_string_lossy().into_owned();
        // Windows' canonical form is verbatim (`\\?\C:\…`); Node's realpath, upstream's, isn't.
        Some(match real.strip_prefix(r"\\?\UNC\") {
            Some(share) => format!(r"\\{share}"),
            None => real.strip_prefix(r"\\?\").unwrap_or(&real).to_owned(),
        })
    }

    fn entry(&self, path: &str) -> bool {
        std::fs::symlink_metadata(path).map_or_else(|e| e.kind() != std::io::ErrorKind::NotFound, |_| true)
    }

    fn stat(&self, path: &str) -> Option<wire::files::Stat> {
        let meta = std::fs::metadata(path).ok()?;
        Some(if meta.is_file() { wire::files::Stat::File { size: meta.len() } } else { wire::files::Stat::Other })
    }

    fn read(&self, path: &str, most: u64) -> Option<Vec<u8>> {
        use std::io::Read as _;
        let mut bytes = Vec::new();
        std::fs::File::open(path).ok()?.take(most).read_to_end(&mut bytes).ok()?;
        Some(bytes)
    }

    fn at(&self, path: &str) -> Option<wire::files::At> {
        use wire::files::Is;
        let meta = std::fs::symlink_metadata(path).ok()?;
        let kind = meta.file_type();
        let is = if kind.is_symlink() {
            Is::Link
        } else if kind.is_file() {
            Is::File
        } else if kind.is_dir() {
            Is::Folder
        } else {
            Is::Other
        };
        // A folder can't be opened as a file is on Windows, where that says which it is.
        let identity = if is == Is::File { identity(path, &meta)? } else { (0, 0) };
        Some(wire::files::At { is, size: meta.len(), identity })
    }

    fn list(&self, path: &str) -> Option<Vec<String>> {
        std::fs::read_dir(path).ok()?.map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned())).collect()
    }

    fn tail(&self, path: &str, from: u64, most: u64) -> Option<Vec<u8>> {
        use std::io::{Read as _, Seek as _};
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.custom_flags(nix::libc::O_NOFOLLOW);
        }
        let mut file = options.open(path).ok()?;
        file.seek(std::io::SeekFrom::Start(from)).ok()?;
        let mut bytes = Vec::new();
        file.take(most).read_to_end(&mut bytes).ok()?;
        Some(bytes)
    }
}

/// A file's device and its number there.
#[cfg(unix)]
fn identity(_: &str, meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    Some((meta.dev(), meta.ino()))
}

#[cfg(windows)]
fn identity(path: &str, _: &std::fs::Metadata) -> Option<(u64, u64)> {
    crate::os::file_identity(std::path::Path::new(path)).ok()
}

/// agy's session log on this machine, opened read-only for each read and closed right after it (A65).
struct SessionLog;

impl SessionLog {
    /// The log, where it has steps; `Err` where it can't be read.
    fn open(path: &str) -> Result<Option<rusqlite::Connection>, rusqlite::Error> {
        let db = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        db.busy_timeout(std::time::Duration::from_millis(outcome::BUSY_TIMEOUT_MS))?;
        Ok(Self::has(&db, outcome::HAS_STEPS, [])?.then_some(db))
    }

    fn has(db: &rusqlite::Connection, sql: &str, params: impl rusqlite::Params) -> Result<bool, rusqlite::Error> {
        match db.query_row(sql, params, |_| Ok(())) {
            Ok(()) => Ok(true),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(false),
            Err(e) => Err(e),
        }
    }
}

impl outcome::Log for SessionLog {
    fn last_index(&self, path: &str) -> Option<i64> {
        let Some(db) = Self::open(path).ok()? else { return Some(-1) };
        let index: Option<i64> = db.query_row(outcome::LAST_INDEX, [], |r| r.get(0)).ok()?;
        Some(index.unwrap_or(-1))
    }

    fn last_step(&self, path: &str, index: i64) -> Option<outcome::Step> {
        use rusqlite::types::Value as Sql;
        let db = Self::open(path).ok()??;
        let has_status = Self::has(&db, outcome::HAS_STATUS, []).ok()?;
        let (kind, status, payload) = if has_status {
            db.query_row(outcome::LAST_STEP_WITH_STATUS, [outcome::PAYLOAD_MAX, index], |r| Ok((r.get::<_, Sql>(0)?, r.get::<_, Sql>(1)?, r.get::<_, Sql>(2)?))).ok()?
        } else {
            let (kind, payload) = db.query_row(outcome::LAST_STEP, [outcome::PAYLOAD_MAX, index], |r| Ok((r.get::<_, Sql>(0)?, r.get::<_, Sql>(1)?))).ok()?;
            (kind, Sql::Null, payload)
        };
        let Sql::Integer(kind) = kind else { return None };
        let status = match status {
            Sql::Integer(n) => Some(n),
            _ => None,
        };
        let payload = match payload {
            Sql::Blob(bytes) => Some(bytes),
            _ => None,
        };
        let reached_model = Self::has(&db, outcome::HAS_STEP, [index, outcome::MODEL_STEP]).ok()?;
        Some(outcome::Step { kind, status, payload, reached_model })
    }
}

/// Renders a recorded Antigravity failure for the session notice, including a validated Google
/// verification URL when present (`VALIDATION_REQUIRED`, OUTCOME:251-262).
fn agy_failure_words(f: &outcome::Failure) -> String {
    match &f.verification_url {
        Some(url) => format!("{} {url}", f.message),
        None => f.message.clone(),
    }
}

/// A field of a file work's answer.
fn answered<T: serde::de::DeserializeOwned>(answer: &Value, key: &str) -> Option<T> {
    answer.get(key).cloned().and_then(|v| serde_json::from_value(v).ok())
}

/// A request's id as kiln's approvals name it.
fn rpc_id(rpc: &Value) -> String {
    match rpc {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// `secs` from now, in Unix ms.
fn in_secs(secs: u64) -> i64 {
    Core::now().saturating_add(i64::try_from(secs.saturating_mul(1000)).unwrap_or(i64::MAX))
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
    pub(crate) fn retained_input_ids(&self) -> Vec<super::admission::LegacyFlight> { self.pending.iter().filter_map(|(request, pending)| match pending { Pending::Prompt(id) if !id.is_empty() => Some(super::admission::LegacyFlight { id: id.clone(), protocol: super::admission::FlightProtocol::Acp, request: Some(*request) }), _ => None }).collect() }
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
            agy: Agy::default(),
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

    /// Antigravity's sign-in method (A23): its account's, else `oauth-personal` (ACP:124).
    fn agy_method(&self) -> Method {
        self.sign_in.as_deref().and_then(Method::parse).unwrap_or(Method::OauthPersonal)
    }

    fn agy_mode(&self) -> settings::Mode {
        self.agy.selection.mode()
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
        if a.agy() {
            // kiln's mode is kiln's (A44): agy's own is set from it, after its model and thinking level (A43).
            let mode = agy_mode_of(spec.mode.as_deref().unwrap_or("")).unwrap_or(settings::Mode::Ask);
            let given = |v: &Option<String>| v.clone().filter(|v| !v.is_empty());
            a.agy.selection = settings::Selection { model: given(&spec.model), thinking: given(&spec.effort), options: Vec::new(), mode: Some(mode) };
            a.settings.clear();
            a.startup_mode = None;
            a.bypass = false;
        }
        a.local = spec.isolation.is_none() && spec.container.is_none();
        a
    }

    /// kiln's standing text for Antigravity's system prompt (Decisions: kiln's installed-skills
    /// list), which its session takes as `_meta.antigravity.systemPrompt.append` where agy says it
    /// does (agy-t3code A31), and the catalogue it says (`skills::bridge::Session::standing`).
    pub fn offer_system_prompt(&mut self, text: Option<String>, standing: Option<(String, bool)>) {
        self.agy.system_prompt = text.filter(|t| !t.is_empty());
        self.agy.standing = standing;
    }

    /// Antigravity's account's profile on this machine: agy's records of its turns are read there
    /// (agy-t3code A39, A40, A67).
    pub fn offer_profile(&mut self, dir: Option<String>) {
        let dir = dir.filter(|d| !d.trim().is_empty());
        self.agy.turn.set_reads(dir.is_some());
        self.agy.profile = dir;
    }

    /// kiln's MCP server over HTTP, its endpoint and `Authorization` value: Antigravity's session
    /// takes it so where agy says it does (agy-t3code A32).
    pub fn offer_mcp_http(&mut self, endpoint: String, authorization: String) {
        self.agy.mcp_http = Some((endpoint, authorization));
    }

    /// This process starts after Antigravity's last one ended or had to start again: its session
    /// opens new, then loads the one it had (agy-t3code A33).
    pub fn reload(&mut self) {
        if self.agy() {
            self.agy.reload.clone_from(&self.resume);
        }
    }

    /// Antigravity's next process reloads its session rather than resuming it (agy-t3code A33): this one
    /// had it open, or was to load it, and doesn't end for a sign-in.
    pub fn reloads(&self) -> bool {
        self.agy() && !self.agy.signing_in && (self.session.is_some() || self.agy.reload.is_some())
    }

    /// Its session opened in this process.
    pub fn opened(&self) -> bool {
        self.session.is_some()
    }

    /// Antigravity's next process starts a session of its own, given the conversation so far: the one it has
    /// can't be opened again, or go on (agy-t3code A33, A40).
    pub fn fresh(&self) -> bool {
        self.agy() && self.agy.fresh
    }

    /// Why Antigravity doesn't start again by itself: kiln ended its process (agy-t3code A22-A25, A38,
    /// A41, A60), and what starts it again.
    pub fn rests(&self) -> Option<Rest> {
        self.agy.rest.filter(|_| self.agy())
    }

    /// When Antigravity's limits next come to something (agy-t3code A37-A41, A61, A62; Unix ms).
    pub fn due(&self) -> Option<i64> {
        if !self.agy() {
            return None;
        }
        let a = &self.agy;
        let answer = a.deadlines.iter().filter(|(id, ..)| self.pending.contains_key(id)).map(|(.., by)| *by).min();
        let compact = a.compact.as_ref().map(|(_, by)| *by);
        let silent = a.settling.as_ref().and_then(|s| s.silent_by);
        [a.turn.due(), a.flights.next_due(), a.cancel_by, a.stop_by, compact, silent, answer].into_iter().flatten().min()
    }

    /// The sign-in its account's usage limits are read with: Antigravity's, on this machine or in
    /// its microVM, the method it authenticates with (agy-t3code A52, A55; Google's own where kiln keeps none).
    fn quota(&self) -> Option<kiln_ci::agy::Method> {
        if !self.agy() || (!self.local && self.agy.profile.is_none()) {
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
        self.request_with_images(core, kind, method, params, Vec::new());
    }

    fn request_with_images(&mut self, core: &mut Core, kind: Pending, method: &str, params: Value, images: Vec<(String, String)>) {
        self.next_id += 1;
        self.pending.insert(self.next_id, kind);
        // Antigravity's has its keys in upstream's order (agy-t3code A60).
        let line = if self.agy() { wire::request(self.next_id, method, params) } else { json!({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params}) };
        core.write_with_images(&line, images);
    }

    /// A request of Antigravity's wire, with the time agy has to answer it where it has one (A61).
    fn agy_request(&mut self, core: &mut Core, kind: Pending, method: &str, params: Value, starting: bool) {
        self.request(core, kind, method, params);
        if let Some(secs) = wire::timeout_secs(method, starting) {
            self.agy.deadlines.push((self.next_id, method.to_owned(), in_secs(secs)));
        }
    }

    fn notify(core: &mut Core, method: &str, params: Value) {
        core.write(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    fn notice(&mut self, core: &mut Core, level: Level, text: impl Into<String>) {
        self.notice_seq += 1;
        core.upsert(&format!("notice-{}-{}", self.run, self.notice_seq), None, Body::Notice { level, text: text.into() });
    }

    fn busy(&self, core: &Core) -> bool {
        self.prompting.is_some()
            || self.pending.values().any(|p| matches!(p, Pending::Initialize | Pending::Session | Pending::Refresh | Pending::RefreshNew | Pending::SetMode(_) | Pending::SetModel(_) | Pending::SetConfig(_, _) | Pending::Authenticate | Pending::SignIn | Pending::Reauth | Pending::AgySetting(..)))
            || !core.state.approvals.is_empty()
            || self.agy.preparing.is_some()
            || self.agy.compact.is_some()
            || self.agy.turn.is_open()
    }

    /// A turn is under way: a prompt, or agy's work past one (agy-t3code A39).
    fn in_turn(&self) -> bool {
        self.prompting.is_some() || self.agy.turn.is_open()
    }

    fn settle(&self, core: &mut Core) {
        core.settle_status(self.in_turn() || self.agy.preparing.is_some());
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
        // Antigravity's process ends with its start (ADAPTER:7819-7834, 8078-8096), and a sign-in starts it again.
        if self.agy() {
            self.agy.refused = true;
            self.agy_stops(core, &text, Rest::Person, false);
        }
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
        if self.agy() {
            let params = wire::initialize(wire::Process::Conversation, env!("CARGO_PKG_VERSION"));
            self.agy_request(core, kind, "initialize", params, true);
            return;
        }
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
        // Antigravity's takes a message into its turn from agy 1.5.0 (agy-t3code A37, A22).
        let steering = (self.devin() && result.pointer("/agentCapabilities/_meta/cognition.ai~1midTurnPrompts").and_then(Value::as_bool) == Some(true)) || (self.agy() && wire::Agent::read(result).steers());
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
        if self.agy() {
            self.agy_tick(core);
        }
    }

    /// Antigravity's limits as time passes: a start request it didn't answer (A61), a cancelled prompt
    /// that didn't end (A38), prompts it turned away as busy (A37), `/compact` waiting for its
    /// commands (A62), and its turn's own (A39, A41).
    fn agy_tick(&mut self, core: &mut Core) {
        let now = Core::now();
        let pending = &self.pending;
        let (late, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut self.agy.deadlines).into_iter().filter(|(id, ..)| pending.contains_key(id)).partition(|(_, _, by)| *by <= now);
        self.agy.deadlines = kept;
        for (id, method, _) in late {
            let Some(kind) = self.pending.remove(&id) else { continue };
            if !matches!(kind, Pending::Close) {
                self.startup_failed(core, kind, wire::timed_out(&method));
            }
        }
        if self.agy.cancel_by.take_if(|by| *by <= now).is_some() && self.cancelling && self.agy.flights.is_open() {
            self.agy_ends(core, wire::CANCEL_FAILED, Rest::Message, true);
        }
        if let Some(f) = self.agy.flights.due(now) {
            self.request(core, Pending::Prompt(f.message.clone().unwrap_or_default()), "session/prompt", f.params.clone());
            self.agy.flights.sent(flight::Flight { rpc: self.next_id, ..f });
            self.agy.reads.reset();
        }
        if let Some((m, _)) = self.agy.compact.take_if(|(_, by)| *by <= now) {
            self.agy_refuse(core, &m, wire::COMPACT_REFUSED);
            self.next(core);
        }
        if self.agy.stop_by.take_if(|by| *by <= now).is_some()
            && let Some(m) = self.agy.preparing.take()
        {
            self.agy_refuse(core, &m, "Stopped before it was sent: its attachments were still being read.");
            self.next(core);
        }
        if self.agy.settling.take_if(|s| s.silent_by.is_some_and(|by| by <= now)).is_some() {
            self.agy_silent(core, false, None);
        }
        let acts = self.agy.turn.tick(now);
        self.agy_acts(core, acts);
        self.settle(core);
    }

    /// A message refused here, never sent to agy (A36, A62, A63): shown with why, and given up as
    /// never accepted.
    fn agy_refuse(&mut self, core: &mut Core, m: &QueueItem, words: &str) {
        self.show(core, m, Delivery::Queued);
        core.state.queue.retain(|q| q.id != m.id);
        core.state.delivery.insert(m.id.clone(), Delivery::Cancelled);
        core.input_cancelled(&m.id, super::admission::CancelReason::BeforeAcceptance);
        core.touch_state();
        self.notice(core, Level::Warn, words);
    }

    /// Antigravity's session ends here (A10, A25, A38, A60): what it says, and its process is stopped,
    /// by force where A59 forces it.
    fn agy_ends(&mut self, core: &mut Core, words: &str, rest: Rest, force: bool) {
        self.notice(core, Level::Error, words);
        core.state.exit = Some(ExitInfo::now(None, Some(words.to_owned())));
        core.touch_state();
        self.agy_stops(core, words, rest, force);
    }

    /// kiln ends agy's process: why, which its exit's own words don't replace, and what starts it again.
    fn agy_stops(&mut self, core: &mut Core, words: &str, rest: Rest, force: bool) {
        self.ready = false;
        self.agy.ended = Some(words.to_owned());
        self.agy.rest = Some(rest);
        core.effects.push(Effect::Stop { force });
    }

    /// agy's stderr as it comes (A10): a sign-in link no sign-in takes ends its session, its process
    /// stopped by force (A59). Every other line is passed over.
    pub fn stderr(&mut self, core: &mut Core, text: &str) {
        if self.agy() && self.agy.ended.is_none() && self.agy.stderr.feed(text, false).contains(&link::ErrLine::SignIn) {
            self.agy.refused = true;
            self.agy_ends(core, wire::SIGN_IN_REQUIRED, Rest::Person, true);
        }
    }

    /// Adopted by this process's next image: what it had being read off the event loop was left behind, and is
    /// read again.
    pub fn adopted(&mut self, core: &mut Core) {
        if !self.agy() {
            return;
        }
        for (rpc, params, cwd) in &self.agy.file_reads {
            core.effects.push(Effect::AgyFiles { job: format!("{AGY_READ}{rpc}"), work: AgyWork::Read { params: params.clone(), cwd: cwd.clone() } });
        }
        if let Some(m) = self.agy.preparing.clone() {
            let record = self.agy.profile.clone().zip(self.session.clone());
            let work = AgyWork::Prompt { text: self.agy_text(&m), attachments: m.attachments.clone(), agent: self.agy.agent.clone(), record };
            core.effects.push(Effect::AgyFiles { job: format!("{AGY_PROMPT}{}", m.id), work });
        }
        if let Some((s, (profile, session))) = self.agy.settling.clone().zip(self.agy.profile.clone().zip(self.session.clone())) {
            let outcome = (!matches!(s.stop.as_str(), "error" | "cancelled")).then(|| Outcome { watch: s.watch, stop: s.stop.clone(), silent: s.silent_by.is_some() });
            let work = AgyWork::Records { profile, session, calls: self.agy.turn.calls(), outcome };
            core.effects.push(Effect::AgyFiles { job: format!("{AGY_SETTLE}{}", s.rpc), work });
        }
        if let Some(words) = self.agy.going_on.clone() {
            let record = self.agy.profile.clone().zip(self.session.clone());
            let work = AgyWork::Prompt { text: words, attachments: Vec::new(), agent: self.agy.agent.clone(), record };
            core.effects.push(Effect::AgyFiles { job: AGY_GO_ON.to_owned(), work });
        }
        if let Some(turn::Act::Look { id, calls }) = self.agy.turn.look_again() {
            self.agy_look(core, id, calls);
        }
    }

    /// Antigravity's session closes cleanly where it can (A34): `session/close`, where agy advertises
    /// it, kiln owes agy no answer and it doesn't start again, which the teardown waits 10 s for at most.
    /// True where sent.
    pub fn teardown(&mut self, core: &mut Core) -> bool {
        let Some(session) = self.session.clone().filter(|_| self.agy()) else { return false };
        let restarting = self.agy.restart || self.agy.ended.is_some();
        if !wire::closes(&self.agy.agent, restarting, !self.asks.is_empty() || !self.held_asks.is_empty()) {
            return false;
        }
        self.agy_request(core, Pending::Close, "session/close", wire::close(&session), false);
        true
    }

    /// It was asked to close its session, and hasn't answered (A34).
    pub fn closing(&self) -> bool {
        self.pending.values().any(|p| matches!(p, Pending::Close))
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
        // What its process never got is in kiln's queue for the next one; the rest of its wire starts over.
        let agy = std::mem::take(&mut self.agy);
        self.agy = Agy {
            agent: agy.agent,
            selection: agy.selection,
            system_prompt: agy.system_prompt,
            standing: agy.standing,
            mcp_http: agy.mcp_http,
            profile: agy.profile,
            rest: agy.rest,
            refused: agy.refused,
            ..Agy::default()
        };
        self.agy.turn.set_reads(self.agy.profile.is_some());
        core.state.approvals.clear();
        core.state.exit = Some(match agy.ended {
            Some(words) => ExitInfo::now(None, (!words.is_empty()).then_some(words)),
            None => ExitInfo::now(code, error),
        });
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
                    if let Some(profile) = self.agy.profile.as_deref() {
                        super::agy_quota::interrupt(profile);
                    } else if self.local {
                        super::agy_quota::interrupt(&super::agy_quota::profile());
                    }
                }
                if core.state.status != Status::Exited || self.startup_refusal.is_some() || self.agy.refused {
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
            Command::StopTask { .. } | Command::StopTasks | Command::Restart | Command::ForceStop | Command::Snapshot | Command::MoveTo { .. } | Command::Moving { .. } | Command::HandedOver { .. } | Command::OwnEdits { .. } | Command::RemoveTask { .. } | Command::Override { .. } | Command::Agentenv { .. } | Command::Reset { .. } | Command::MoveIsolation { .. } => {}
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
                let m = QueueItem { id: id.unwrap_or_else(crate::util::new_id), text, at: Core::now(), attachments: Vec::new(), overrides: None, reply_to: None };
                self.send(core, m, mode);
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

    /// What ran beside it: Antigravity's file work (agy-t3code A36, A39, A40, A48, A67) and the read of
    /// its usage limits (A55).
    pub fn run_done(&mut self, core: &mut Core, job: &str, _code: Option<i32>, output: &str) {
        if let Some(rpc) = job.strip_prefix(AGY_READ) {
            self.agy_read_done(core, rpc, output);
        } else if let Some(id) = job.strip_prefix(AGY_PROMPT) {
            self.agy_prepared(core, id, output);
        } else if let Some(rpc) = job.strip_prefix(AGY_SETTLE) {
            self.agy_settled(core, rpc, output);
        } else if let Some(id) = job.strip_prefix(AGY_LOOK) {
            self.agy_looked(core, id, output);
        } else if job == AGY_GO_ON {
            self.agy_went_on(core, output);
        } else if !self.local && self.agy.profile.is_none() {
            if job.starts_with(super::agy_quota::JOB) {
                super::agy_quota::clear(core);
            }
            return;
        } else if let Some(lands) = super::agy_quota::lands_in(self.agy.profile.as_deref(), job)
            && let Some(method) = self.quota()
        {
            super::agy_quota::landed(core, method, if lands { output } else { "" });
            if let Some(p) = super::pause::checked(core, Core::now()) {
                self.go_on(core, p);
            }
            return;
        } else {
            return;
        }
        self.settle(core);
    }

    /// A pause's limit should have reset: Antigravity's usage limits are read anew (agy-t3code A55;
    /// the answer goes to `pause::checked`). False where it has none to read.
    pub fn check_limits(&mut self, core: &mut Core) -> bool {
        super::agy_quota::ask(core, self.quota(), true)
    }

    /// The account's models or limits went with it: the session's own copies go too (agy-t3code A29, A30).
    pub fn account_gone(&mut self, core: &mut Core, gone: Gone) {
        if gone.models {
            core.meta.models.clear();
            core.meta.efforts.clear();
            core.touch_meta();
        }
        if gone.limits {
            super::agy_quota::clear(core);
        }
    }

    /// agy's `fs/read_text_file`, answered once its file was read (A48). A subagent's call for a file kiln
    /// served is completed, as agy completes none itself.
    fn agy_read_done(&mut self, core: &mut Core, rpc: &str, output: &str) {
        let Ok(rpc) = serde_json::from_str::<Value>(rpc) else { return };
        let asked = self.agy.file_reads.iter().position(|(id, ..)| *id == rpc).map(|i| self.agy.file_reads.remove(i));
        let answer: Value = serde_json::from_str(output).unwrap_or_else(|_| json!({"error": wire::RpcError::internal("Could not read the file.").json()}));
        let mut reply = serde_json::Map::new();
        reply.insert("jsonrpc".into(), json!("2.0"));
        reply.insert("id".into(), rpc.clone());
        for key in ["result", "error"] {
            if let Some(v) = answer.get(key) {
                reply.insert(key.into(), v.clone());
            }
        }
        core.write(&Value::Object(reply));
        self.agy.turn.answered(&rpc_id(&rpc), Core::now());
        let path = asked.as_ref().and_then(|(_, p, _)| p.get("path")).and_then(Value::as_str);
        if let Some(call) = path.and_then(|path| self.agy.reads.attempted(path, answer.get("result").is_some())) {
            self.agy_update(core, &json!({"sessionUpdate": "tool_call_update", "toolCallId": call, "status": "completed"}));
        }
    }

    fn account_refresh(&mut self, core: &mut Core) -> bool {
        if !self.refresh {
            return false;
        }
        if self.busy(core) || (core.state.status == Status::Exited && self.startup_refusal.is_none() && !self.agy.refused) {
            return true;
        }
        self.refresh = false;
        // Antigravity reads its credentials (and the sign-in method kiln keeps for it) as it starts.
        if self.agy() {
            self.agy.signing_in = true;
            self.ready = false;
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
        if self.agy() {
            self.agy_open(core);
            return;
        }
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

    /// Antigravity's session opens (A31, A33): resumed where it has one, else new. A restarted
    /// process's opens new, then loads the one it had ([`Self::agy_set_up`]).
    fn agy_open(&mut self, core: &mut Core) {
        match self.resume.clone().filter(|_| self.agy.reload.is_none()) {
            Some(sid) if self.agy.agent.resume => self.agy_send_open(core, wire::Open::Resume(&sid), true),
            Some(_) => self.startup_failed(core, Pending::Session, wire::NO_RESUME.to_owned()),
            None => self.agy_send_open(core, wire::Open::New, true),
        }
    }

    fn agy_send_open(&mut self, core: &mut Core, open: wire::Open<'_>, starting: bool) {
        let cwd = self.cwd(core);
        let kiln = wire::KilnMcp { acp: false, http: self.agy.mcp_http.clone(), stdio: self.mcp.clone() };
        let mcp = wire::mcp_servers(&self.agy.agent, &kiln);
        let with = wire::Opening { cwd: &cwd, dirs: &self.dirs, mcp, system_prompt: self.agy.system_prompt.as_deref() };
        let (method, params) = wire::session(&self.agy.agent, wire::Process::Conversation, open, &with);
        self.agy.told = params.get("_meta").is_some();
        if let wire::Open::Load(id) = open {
            self.agy.loading = Some(id.to_owned());
        }
        self.agy_request(core, Pending::Session, method, params, starting);
    }

    /// Antigravity's session didn't open (A24, A25, A33): the start's `session/new` or
    /// `session/resume` signs in again once after `-32000`; a session that won't resume or load gives
    /// way to a new one, in a new process; a load gets no retry.
    fn agy_open_failed(&mut self, core: &mut Core, code: i64, message: &str) {
        let loading = self.agy.loading.take();
        if loading.is_none() && code == -32000 && !self.agy.retried {
            self.agy.retried = true;
            match wire::reauthenticate(&self.agy.agent, self.agy_method()) {
                Ok(params) => self.request(core, Pending::Reauth, "authenticate", params),
                Err(words) => self.startup_failed(core, Pending::Session, words),
            }
            return;
        }
        if loading.is_some() || (self.agy.reload.is_none() && self.resume.is_some()) {
            if !wire::needs_sign_in(code, message) {
                self.notice(core, Level::Warn, format!("Antigravity couldn't open its session again ({message}); it starts a new one, given the conversation so far."));
            }
            self.ready = false;
            self.agy.fresh = true;
            core.effects.push(Effect::Restart { resume_at: None });
            return;
        }
        let words = if wire::needs_sign_in(code, message) { wire::SIGN_IN_REQUIRED.to_owned() } else { format!("The agent could not open a session: {message}") };
        self.startup_failed(core, Pending::Session, words);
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
        if self.agy() {
            self.agy_change(core, &id, &value);
            return;
        }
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
        if self.agy() {
            self.agy_picked(core);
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

    /// A person changes one of Antigravity's settings (A42-A45). kiln's mode is kiln's, and goes to agy as
    /// A44 says. Nothing is written here: what they picked goes as the next turn starts (A43), or at once
    /// where the last was refused and nothing goes until they pick again.
    fn agy_change(&mut self, core: &mut Core, id: &str, value: &Value) {
        let text = value.as_str().map(str::to_owned);
        let picked = &mut self.agy.selection;
        match (id, text) {
            ("model", Some(model)) => picked.model = Some(model).filter(|m| !m.is_empty()),
            ("thought_level", Some(level)) => picked.thinking = Some(level).filter(|l| !l.is_empty()),
            ("mode", Some(id)) => {
                let Some(mode) = agy_mode_of(&id) else { return };
                picked.mode = Some(mode);
                self.agy.mode_before = None;
            }
            (other, text) => {
                let Some(option) = other.strip_prefix("acp:") else { return };
                let value = match (value.as_bool(), text) {
                    (Some(flag), _) => settings::ConfigValue::Flag(flag),
                    (None, Some(text)) => settings::ConfigValue::Text(text),
                    (None, None) => return,
                };
                picked.option(option, value);
            }
        }
        self.agy_picked(core);
        core.touch_meta();
        core.touch_state();
        if self.failed_setting.take().is_some() && self.session.is_some() && core.state.status != Status::Exited {
            self.agy_set_up(core);
        }
    }

    /// What a person picked shows, though it's written only as the next turn starts (A43): agy's own values
    /// do once it's what its session was set up with.
    fn agy_picked(&self, core: &mut Core) {
        core.state.mode = agy_mode_id(self.agy_mode()).to_owned();
        if !self.agy_unset() {
            return;
        }
        let picked = &self.agy.selection;
        if let Some(model) = picked.model.as_ref().filter(|m| core.meta.models.iter().any(|o| o.id == **m)) {
            core.state.model.clone_from(model);
        }
        if let Some(level) = picked.thinking.as_ref().filter(|l| core.meta.efforts.iter().any(|o| o.id == **l)) {
            core.state.effort.clone_from(level);
        }
        for (id, value) in &picked.options {
            let key = format!("acp:{id}");
            let value = match value {
                settings::ConfigValue::Text(t) => json!(t),
                settings::ConfigValue::Flag(b) => json!(b),
            };
            if let Some(control) = core.meta.controls.iter_mut().find(|c| c.id == key) {
                control.value = Some(value.clone());
                core.state.control_values.insert(key, value);
            }
        }
    }

    /// Its session isn't set up with what a person picked (A43; ADAPTER:9563-9573).
    fn agy_unset(&self) -> bool {
        self.agy.configured.as_ref() != Some(&self.agy.selection)
    }

    /// Antigravity's session is set up with all a person picked, in A43's order; a restarted process's session
    /// is loaded first (A33).
    fn agy_set_up(&mut self, core: &mut Core) {
        if let Some(old) = self.agy.reload.take() {
            self.agy_send_open(core, wire::Open::Load(&old), true);
            return;
        }
        self.agy.configured = None;
        self.agy.wants = self.agy.selection.wants();
        self.agy.writing = Some(self.agy.selection.clone());
        self.agy_configure(core);
    }

    /// Antigravity's settings, one write at a time, each decided with the session as it is now (A42-A45).
    /// It's ready once none waits.
    fn agy_configure(&mut self, core: &mut Core) {
        let Some(session) = self.session.clone() else { return };
        while !self.agy.wants.is_empty() {
            let want = self.agy.wants.remove(0);
            let modes = settings::Modes::read(self.agy.modes.as_ref(), &self.config);
            match settings::step(&self.config, modes.as_ref(), &want) {
                Ok(settings::Step::Write(write)) => {
                    let mode = match &write {
                        settings::Write::Mode { id } => Some(id.clone()),
                        settings::Write::Config { .. } => None,
                    };
                    let (method, params) = write.request(&session);
                    self.request(core, Pending::AgySetting(want, mode), method, params);
                    return;
                }
                Ok(settings::Step::Current | settings::Step::Absent) => {}
                Err(refused) if matches!(want, settings::Want::Thinking(_) | settings::Want::Option { .. }) => self.notice(core, Level::Warn, refused.message),
                // A45: a model the account doesn't offer, or a mode agy won't take.
                Err(refused) => {
                    self.agy_unsettled(core, &want, &format!("{} No prompt was sent.", refused.message));
                    return;
                }
            }
        }
        self.agy.configured = self.agy.writing.take();
        self.agy.left_mode = settings::Modes::read(self.agy.modes.as_ref(), &self.config).map(|m| m.current);
        self.failed_setting = None;
        if self.has_config {
            self.config_options(core, &self.config.clone());
        }
        if !self.ready {
            self.ready = true;
            core.set_status(Status::Idle);
        }
        self.next(core);
    }

    /// A model or a mode its session can't have: nothing is sent until a person picks again (A45).
    fn agy_unsettled(&mut self, core: &mut Core, want: &settings::Want, words: &str) {
        self.agy.wants.clear();
        self.agy.writing = None;
        self.failed_setting = Some(if matches!(want, settings::Want::Model(_)) { "model" } else { "mode" }.to_owned());
        self.notice(core, Level::Error, words);
        self.next(core);
    }

    /// agy's mode is kiln's again where agy changed its own in the turn that ends (A44).
    fn agy_took_mode(&mut self, core: &mut Core) {
        let picked = self.agy_mode();
        let set_up = self.agy.configured.as_ref().is_some_and(|c| c.mode() == picked);
        let Some(modes) = settings::Modes::read(self.agy.modes.as_ref(), &self.config).filter(|_| set_up) else { return };
        let Some(mode) = settings::changed(picked, self.agy.mode_before, self.agy.left_mode.as_deref(), &modes.current) else { return };
        self.agy.mode_before = Some(picked);
        self.agy.left_mode = Some(modes.current);
        self.agy.selection.mode = Some(mode);
        if let Some(configured) = self.agy.configured.as_mut() {
            configured.mode = Some(mode);
        }
        core.state.mode = agy_mode_id(mode).to_owned();
        core.touch_state();
    }

    fn configured(&mut self, core: &mut Core) {
        if self.agy() {
            self.agy_set_up(core);
            return;
        }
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

    /// Stop for Antigravity (A38). A turn under way is stopped: what waits on a person is answered
    /// `cancelled`, then `session/cancel` goes, after its prompt was answered too, as that is what ends agy's
    /// background commands; a prompt still open has 15 s to end before agy's process is stopped by force
    /// (A59). With no turn there's nothing to stop, and nothing goes (ADAPTER:10614-10683). A turn's first
    /// message still waiting on its files goes first, then the cancel; a steer waiting on its own goes back to
    /// kiln's queue (ADAPTER:9951-9955, 9971-9983).
    fn agy_cancel(&mut self, core: &mut Core) {
        let Some(s) = self.session.clone() else { return };
        if let Some((m, _)) = self.agy.compact.take() {
            self.agy_refuse(core, &m, "Stopped before it was sent.");
        }
        self.agy.steers.clear();
        if !self.in_turn() {
            if self.agy.preparing.is_some() && self.agy.stop_by.is_none() {
                self.agy.stop_by = Some(in_secs(wire::CANCEL_SECS));
            }
            self.settle(core);
            self.next(core);
            return;
        }
        let silent = self.agy.settling.as_ref().is_some_and(|s| s.silent_by.is_some());
        if self.cancelling || silent {
            return;
        }
        self.agy.preparing = None;
        self.agy.going_on = None;
        self.agy.turn.stop();
        self.agy_cancel_asks(core);
        Self::notify(core, "session/cancel", wire::cancel(&s));
        // A prompt it turned away as busy isn't sent again (ADAPTER:195-215).
        if let Some(late) = self.agy.flights.stop() {
            self.agy_unsent(core, &late);
        }
        if self.agy.flights.is_open() {
            self.cancelling = true;
            self.agy.cancel_by = Some(in_secs(wire::CANCEL_SECS));
        } else {
            // Its prompt was answered already: the turn it's held through ends (ADAPTER:10745-10750).
            self.agy_over(core, "cancelled");
        }
        self.settle(core);
    }

    /// What agy asked a person, answered `cancelled` (A38; ADAPTER:10743).
    fn agy_cancel_asks(&mut self, core: &mut Core) {
        let held = std::mem::take(&mut self.held_asks).into_iter().map(|(rpc, _)| (rpc, wire::ask::cancelled()));
        let mut asks: Vec<(String, Ask)> = std::mem::take(&mut self.asks).into_iter().collect();
        // As they came.
        asks.sort_by_key(|(id, _)| id.parse::<u64>().unwrap_or(u64::MAX));
        for (id, _) in &asks {
            core.take_approval(id);
        }
        let asked = asks.into_iter().map(|(_, ask)| match &ask.agy {
            Some(AgyAsk::Form(method, _)) => (ask.rpc, wire::ask::elicitation_reply(method, json!({"action": "cancel"}))),
            _ => (ask.rpc, wire::ask::cancelled()),
        });
        for (rpc, result) in asked.chain(held).collect::<Vec<_>>() {
            self.agy_reply(core, &rpc, result);
        }
    }

    /// kiln's answer to a request of agy's that asked something, which goes on with its reply.
    fn agy_reply(&mut self, core: &mut Core, rpc: &Value, result: Value) {
        core.write(&json!({"jsonrpc": "2.0", "id": rpc, "result": result}));
        self.agy.turn.answered(&rpc_id(rpc), Core::now());
    }

    /// A prompt agy turned away as busy doesn't go again (A37): its message, if it has one, never got there.
    fn agy_unsent(&mut self, core: &mut Core, late: &flight::Flight) {
        let Some(id) = &late.message else { return };
        core.state.delivery.insert(id.clone(), Delivery::Cancelled);
        core.touch_state();
        self.notice(core, Level::Warn, "Antigravity was busy and never took that message.");
    }

    fn cancel(&mut self, core: &mut Core) {
        if self.agy() {
            self.agy_cancel(core);
            return;
        }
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
        if self.agy() {
            self.agy_send(core, m, mode);
            return;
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

    /// A message to Antigravity (A30, A37, A63). A `/logout` is refused at once. Where agy has its own `/goal`, only
    /// `/goal <objective>` goes, stopping a running prompt first. During a turn a message asked to go now steers it,
    /// from agy 1.5.0, and never cancels it; a slash command, and any message to a turn that takes none, waits for the
    /// turn's end.
    fn agy_send(&mut self, core: &mut Core, m: QueueItem, mode: SendMode) {
        if self.agy_refuses_logout(core, &m) {
            return;
        }
        let goal = self.agy_advertises("goal").then(|| wire::goal(&m.text, m.attachments.len())).flatten();
        if goal.as_ref().is_some_and(|g| !matches!(g, wire::Goal::Set(_))) {
            self.agy_refuse(core, &m, wire::GOAL_REFUSED);
            return;
        }
        if !self.ready || self.session.is_none() {
            self.queue(core, m, false);
            return;
        }
        if self.in_turn() || self.agy.preparing.is_some() || self.agy.compact.is_some() {
            let takes_none = self.agy_takes_none();
            let alone = takes_none || wire::slash_command(&m.text, m.attachments.len());
            // A turn that only waits for agy's work isn't stopped for a goal
            // (apps/server/src/orchestration-v2/Orchestrator.ts:7643-7670).
            let stops = goal.is_some() && !takes_none && !self.agy.turn.is_held();
            match wire::during(self.steering == Some(true), mode != SendMode::Queue, stops, alone) {
                wire::During::StopFirst => {
                    self.queue(core, m, true);
                    self.cancel(core);
                }
                wire::During::Steer if !self.cancelling => self.agy_steer(core, m),
                _ => {
                    core.state.queue.push(m);
                    core.touch_state();
                    self.next(core);
                }
            }
            return;
        }
        if self.busy(core) {
            core.state.queue.push(m);
            core.touch_state();
            return;
        }
        if mode == SendMode::Queue && !core.state.queue.is_empty() {
            core.state.queue.push(m);
            core.touch_state();
            self.next(core);
            return;
        }
        if self.account_refresh(core) || self.agy.restart || self.failed_setting.is_some() || self.agy_unset() {
            core.state.queue.insert(0, m);
            core.touch_state();
            self.next(core);
            return;
        }
        self.prompt(core, m);
    }

    /// The turn under way, or its message still waiting on its files, takes no steers (A37).
    fn agy_takes_none(&self) -> bool {
        let first = self.agy.preparing.as_ref().or(self.agy.compact.as_ref().map(|(m, _)| m)).filter(|_| !self.in_turn());
        first.map_or(self.agy.maintenance, |m| wire::maintenance(&m.text, m.attachments.len()))
    }

    /// A steer waits: a message's files, agy's record or its turn's end is being read, or its turn is being set up.
    fn agy_reading(&self) -> bool {
        self.agy.preparing.is_some() || self.agy.compact.is_some() || self.agy.settling.is_some() || self.agy.going_on.is_some() || self.agy.writing.is_some()
    }

    /// A steer goes into the turn, once nothing is being read it waits for (A37).
    fn agy_steer(&mut self, core: &mut Core, m: QueueItem) {
        if self.agy_reading() {
            self.agy.steers.push(m.id.clone());
            self.queue(core, m, false);
        } else {
            self.prompt(core, m);
        }
    }

    /// What goes to Antigravity before kiln's queue may (true where something did, or the queue waits): a
    /// steer that waited, a message a held turn takes (A37), its process started again (A40, A41), and what a
    /// person picked (A43).
    fn agy_next(&mut self, core: &mut Core, pop_held: bool) -> bool {
        if !self.ready || self.session.is_none() || core.state.status == Status::Exited || self.cancelling || self.agy_reading() {
            return false;
        }
        if self.agy.turn.is_open() {
            let steers = self.steering == Some(true) && !self.agy_takes_none();
            let waited = core.state.queue.iter().position(|q| self.agy.steers.contains(&q.id)).filter(|_| steers);
            // A held turn has no prompt: what waits for that goes into it, but for what must go alone.
            let held = pop_held && steers && self.agy.turn.is_held() && core.state.approvals.is_empty();
            let first = held && core.state.queue.first().is_some_and(|q| !wire::slash_command(&q.text, q.attachments.len()));
            let at = match waited {
                Some(at) => at,
                None if first && super::pause::open(core) => 0,
                None => return true,
            };
            let m = core.state.queue.remove(at);
            core.touch_state();
            self.agy.steers.retain(|id| *id != m.id);
            let id = m.id.clone();
            self.prompt(core, m);
            super::pause::sent_from_queue(core, &id);
            return true;
        }
        if core.state.queue.is_empty() || self.busy(core) {
            return false;
        }
        if self.failed_setting.is_some() {
            return true;
        }
        if self.agy.restart {
            if super::pause::open(core) {
                self.ready = false;
                core.effects.push(Effect::Restart { resume_at: None });
            }
            return true;
        }
        if self.agy_unset() {
            if super::pause::open(core) {
                self.agy_set_up(core);
            }
            return true;
        }
        false
    }

    fn agy_advertises(&self, command: &str) -> bool {
        self.agy.commands.as_ref().is_some_and(|c| c.iter().any(|n| n == command))
    }

    /// Whether `m` is a `/logout`, refused and never sent to agy, whoever sent it: a person signs out with kiln's own
    /// `/logout`, in its composer, or on the account card, as for every harness (A30).
    fn agy_refuses_logout(&mut self, core: &mut Core, m: &QueueItem) -> bool {
        if !account::is_logout(&m.text, m.attachments.len()) {
            return false;
        }
        self.agy_refuse(core, m, account::LOGOUT_REFUSED);
        self.agy.steers.retain(|id| *id != m.id);
        true
    }

    /// The next in kiln's queue is a `/logout`, a waiting message edited into one: it's refused before anything of agy's
    /// its turn would start with, its session's opening, its settings or its process's start again (A30). True where it
    /// was.
    fn agy_next_refuses_logout(&mut self, core: &mut Core, pop_held: bool) -> bool {
        let next = core.state.queue.first().filter(|q| account::is_logout(&q.text, q.attachments.len())).cloned();
        let Some(m) = next else { return false };
        self.agy_refuses_logout(core, &m);
        self.next_with(core, pop_held);
        true
    }

    /// A prompt to Antigravity (A36, A62). `/compact` goes only where agy advertises it, waiting
    /// briefly for the session's commands; a message's attachments, and agy's record before it (A40), are read
    /// off the event loop first, then it goes with their blocks. Until it does kiln's queue has it.
    fn agy_prompt(&mut self, core: &mut Core, m: QueueItem) {
        if self.session.is_none() {
            return;
        }
        if self.agy_refuses_logout(core, &m) {
            self.next(core);
            return;
        }
        if !self.in_turn() && wire::compacts(&m.text, m.attachments.len()) {
            let names: Option<Vec<&str>> = self.agy.commands.as_ref().map(|c| c.iter().map(String::as_str).collect());
            match wire::compact(names.as_deref()) {
                wire::Compact::Send => {}
                wire::Compact::Wait => {
                    self.agy_keep(core, &m);
                    self.agy.compact = Some((m, in_secs(wire::COMPACT_WAIT_SECS)));
                    return;
                }
                wire::Compact::Refuse => {
                    self.agy_refuse(core, &m, wire::COMPACT_REFUSED);
                    self.next(core);
                    return;
                }
            }
        }
        let record = self.agy.profile.clone().zip(self.session.clone());
        if m.attachments.is_empty() && record.is_none() {
            core.state.queue.retain(|q| q.id != m.id);
            self.agy_write_prompt(core, &m, Vec::new(), outcome::Watch::default());
            return;
        }
        let work = AgyWork::Prompt { text: self.agy_text(&m), attachments: m.attachments.clone(), agent: self.agy.agent.clone(), record };
        core.effects.push(Effect::AgyFiles { job: format!("{AGY_PROMPT}{}", m.id), work });
        self.agy_keep(core, &m);
        self.agy.preparing = Some(m);
        self.settle(core);
    }

    /// A message on its way to agy stays in kiln's queue, which outlives kiln's process, until it goes.
    fn agy_keep(&mut self, core: &mut Core, m: &QueueItem) {
        self.show(core, m, Delivery::Queued);
        if !core.state.queue.iter().any(|q| q.id == m.id) {
            core.state.queue.insert(0, m.clone());
        }
        core.touch_state();
    }

    /// The message as agy gets it, its attachments' paths after its text: a turn's own trimmed, a steer's as
    /// it is (A36; ADAPTER:9176, 10024-10031).
    fn agy_text(&self, m: &QueueItem) -> String {
        let views: Vec<wire::prompt::Attachment<'_>> = m.attachments.iter().map(agy_attachment).collect();
        let text = wire::prompt::with_notes(&m.text, &views);
        if self.in_turn() { text } else { wire::turn_text(&text).to_owned() }
    }

    /// A message's attachments, and agy's record before it, were read (A36, A40): it goes with their blocks,
    /// or is refused, saying why. One a person took back meanwhile doesn't go, and one they changed is read
    /// again.
    fn agy_prepared(&mut self, core: &mut Core, id: &str, output: &str) {
        let Some(was) = self.agy.preparing.take_if(|m| m.id == id) else { return };
        let stop = self.agy.stop_by.take().is_some();
        let Some(at) = core.state.queue.iter().position(|q| q.id == id) else {
            self.next(core);
            return;
        };
        let m = core.state.queue.remove(at);
        core.touch_state();
        self.agy.steers.retain(|s| s != id);
        if m.text != was.text || m.attachments != was.attachments {
            if stop {
                core.state.queue.insert(0, m);
            } else {
                self.agy_prompt(core, m);
            }
            return;
        }
        let answer: Value = serde_json::from_str(output).unwrap_or(Value::Null);
        match answer.get("blocks").and_then(Value::as_array) {
            Some(blocks) => self.agy_write_prompt(core, &m, blocks.clone(), answered(&answer, "watch").unwrap_or_default()),
            None => {
                let why = answer.pointer("/error/message").and_then(Value::as_str).unwrap_or("Its attachments couldn't be read.").to_owned();
                self.agy_refuse(core, &m, &why);
            }
        }
        if stop {
            self.agy_cancel(core);
        }
        self.next(core);
    }

    /// A prompt to Antigravity: kiln's carried conversation once, the message with its attachments'
    /// paths, then their blocks (A36, A37). During a turn it's a steer. A slash command of agy's own
    /// goes alone, as upstream gives one no context (ADAPTER:9139, 9960).
    fn agy_write_prompt(&mut self, core: &mut Core, m: &QueueItem, blocks: Vec<Value>, watch: outcome::Watch) {
        let Some(s) = self.session.clone() else { return };
        self.empty = false;
        self.close_streams(core);
        let text = self.agy_text(m);
        let mut prompt = Vec::new();
        if !m.text.trim_start().starts_with('/')
            && let Some(c) = self.context.take()
        {
            prompt.push(json!({"type": "text", "text": c}));
        }
        if !text.is_empty() {
            prompt.push(json!({"type": "text", "text": text}));
        }
        prompt.extend(blocks);
        if !self.in_turn() {
            self.agy_begins(core);
            self.agy.maintenance = wire::maintenance(&m.text, m.attachments.len());
        }
        self.prompting.get_or_insert_with(|| m.id.clone());
        core.state.doing = Some("Thinking".to_owned());
        self.agy_send_prompt(core, Some(m.id.clone()), json!({"sessionId": s, "prompt": prompt}), watch);
        let t = m.text.trim();
        if t == "/compact" && core.meta.commands.iter().any(|c| c.name == "compact") {
            self.compact_prompt = Some(m.id.clone());
            core.compacting(None);
        }
        self.show(core, m, Delivery::Started);
        super::pause::sent_from_queue(core, &m.id);
        self.settle(core);
    }

    /// A turn begins: a message's, or one agy goes on into by itself (A39).
    fn agy_begins(&mut self, core: &mut Core) {
        self.agy.turn_mode = Some(self.agy_mode());
        self.agy.maintenance = false;
        self.agy.resumed = false;
        self.agy.usage = None;
        core.state.turn_started = Some(Core::now());
        core.touch_state();
    }

    /// A `session/prompt` goes: the turn's first, or a steer into it. One agy turned away as busy isn't sent
    /// again after it (A37).
    fn agy_send_prompt(&mut self, core: &mut Core, message: Option<String>, params: Value, watch: outcome::Watch) {
        self.request(core, Pending::Prompt(message.clone().unwrap_or_default()), "session/prompt", params.clone());
        if let Some(late) = self.agy.flights.sent(flight::Flight { rpc: self.next_id, message, params, watch }) {
            self.agy_unsent(core, &late);
        }
        self.agy.reads.reset();
        self.agy.turn.prompted(Core::now());
    }

    /// agy answered a prompt (A37-A40). The newest's answer is its turn's; one a steer superseded ends nothing.
    /// How the newest ended is read in agy's records, where kiln can read them.
    fn agy_answered(&mut self, core: &mut Core, rpc: Option<u64>, v: &Value) {
        let Some((f, newest)) = rpc.and_then(|n| self.agy.flights.answered(n)) else { return };
        let error = v.get("error");
        let message = error.and_then(|e| e.get("message")).and_then(Value::as_str).unwrap_or("request failed").to_owned();
        if newest && error.is_some() && wire::busy(&message) && !self.cancelling {
            self.agy.flights.away(f, in_secs(wire::BUSY_RETRY_SECS));
            return;
        }
        if let Some(id) = &f.message {
            self.prompt_answered(core, id, v);
        }
        self.agy.usage = wire::add_usage(self.agy.usage.take(), v.pointer("/result/usage").unwrap_or(&Value::Null));
        if !newest {
            if error.is_some() && !wire::busy(&message) {
                self.notice(core, Level::Error, message);
            }
            return;
        }
        self.agy.turn.answered_prompt();
        self.agy.cancel_by = None;
        if std::mem::take(&mut self.cancelling) {
            self.agy_over(core, "cancelled");
            return;
        }
        if error.is_some() {
            // A prompt that went on from a passing failure stands in for it, which always restarts agy
            // (ADAPTER:9497-9502).
            self.agy.restart |= self.agy.resumed;
            let class = if super::pause::says_limit(&message) { outcome::Class::UsageLimit } else { outcome::Class::Provider };
            self.agy_fails(core, class, message, None, "error");
            return;
        }
        let stop = v.pointer("/result/stopReason").and_then(Value::as_str).unwrap_or("end_turn").to_owned();
        let checks = !matches!(stop.as_str(), "error" | "cancelled");
        match self.agy.profile.clone().zip(self.session.clone()) {
            Some((profile, session)) => {
                let outcome = checks.then(|| Outcome { watch: f.watch.clone(), stop: stop.clone(), silent: false });
                let work = AgyWork::Records { profile, session, calls: self.agy.turn.calls(), outcome };
                core.effects.push(Effect::AgyFiles { job: format!("{AGY_SETTLE}{}", f.rpc), work });
                self.agy.settling = Some(Settling { rpc: f.rpc, watch: f.watch, stop, silent_by: None });
            }
            None => {
                let failure = if checks { outcome::failure(&stop, None, Some(Core::now())) } else { None };
                self.agy_prompt_ended(core, &stop, failure, None);
            }
        }
    }

    /// agy's records of how its newest prompt ended were read (A39-A41).
    fn agy_settled(&mut self, core: &mut Core, rpc: &str, output: &str) {
        let Some(s) = self.agy.settling.take_if(|s| s.rpc.to_string() == rpc) else { return };
        let answer: Value = serde_json::from_str(output).unwrap_or(Value::Null);
        let failure: Option<outcome::Failure> = answered(&answer, "failure");
        let completed = answered::<bool>(&answer, "completed").unwrap_or(false);
        if s.silent_by.is_some() {
            self.agy_silent(core, completed, failure);
        } else {
            self.agy_prompt_ended(core, &s.stop, failure, answered(&answer, "looked"));
        }
    }

    /// The newest prompt ended, `stop` its stop reason: in a failure agy's record alone says (A40), or well,
    /// its turn over or held through agy's work (A39, A67).
    fn agy_prompt_ended(&mut self, core: &mut Core, stop: &str, failure: Option<outcome::Failure>, looked: Option<records::Looked>) {
        match failure {
            Some(f) => {
                if let Some(words) = f.resume_with.clone().filter(|_| self.steering == Some(true) && !self.agy.resumed) {
                    self.agy_go_on(core, words, &f.message);
                    return;
                }
                self.agy.restart = true;
                self.agy.fresh |= f.broken;
                let words = agy_failure_words(&f);
                let why = f.code.unwrap_or_else(|| "error".to_owned());
                self.agy_fails(core, f.class, words, f.reset_at, &why);
            }
            // Ended without finishing: nothing holds it (ADAPTER:1209-1222, 9410-9434).
            None if matches!(stop, "error" | "max_tokens" | "max_turn_requests") => self.agy_over(core, stop),
            None => {
                let ended = if stop == "cancelled" { turn::Ended::Cancelled } else { turn::Ended::Completed };
                let acts = self.agy.turn.settled(ended, looked.as_ref(), Core::now());
                self.agy_acts(core, acts);
                if self.agy.turn.is_held() {
                    self.close_streams(core);
                    self.prompting = None;
                    core.state.doing = Some("Waiting for what it runs".to_owned());
                    core.touch_state();
                    self.next(core);
                }
            }
        }
    }

    /// agy's turn ended on an error of one of Google's edges after the model answered: kiln asks it to go on,
    /// once a turn (A40; ADAPTER:9373-9409).
    fn agy_go_on(&mut self, core: &mut Core, words: String, why: &str) {
        self.agy.resumed = true;
        self.notice(core, Level::Warn, format!("Antigravity stopped on an error that passes ({why}); kiln asked it to go on."));
        let record = self.agy.profile.clone().zip(self.session.clone());
        let work = AgyWork::Prompt { text: words.clone(), attachments: Vec::new(), agent: self.agy.agent.clone(), record };
        core.effects.push(Effect::AgyFiles { job: AGY_GO_ON.to_owned(), work });
        self.agy.going_on = Some(words);
    }

    /// agy's record was read: kiln's words to go on go.
    fn agy_went_on(&mut self, core: &mut Core, output: &str) {
        let (Some(words), Some(s)) = (self.agy.going_on.take(), self.session.clone()) else { return };
        let answer: Value = serde_json::from_str(output).unwrap_or(Value::Null);
        self.close_streams(core);
        let prompt = json!([{"type": "text", "text": words}]);
        self.agy_send_prompt(core, None, json!({"sessionId": s, "prompt": prompt}), answered(&answer, "watch").unwrap_or_default());
        self.next(core);
    }

    /// What its turn asks for (A39, A41).
    fn agy_acts(&mut self, core: &mut Core, acts: Vec<turn::Act>) {
        for act in acts {
            match act {
                turn::Act::Wake => {
                    self.agy_begins(core);
                    core.state.doing = Some("Going on by itself".to_owned());
                    self.settle(core);
                    // It's set up with what a person picked since, as any turn's start is (A43; ADAPTER:9565-9588).
                    if self.agy_unset() && self.agy.writing.is_none() && self.failed_setting.is_none() {
                        self.agy_set_up(core);
                    }
                }
                turn::Act::Look { id, calls } => self.agy_look(core, id, calls),
                turn::Act::End(ended) => self.agy_over(core, if ended == turn::Ended::Cancelled { "cancelled" } else { "end_turn" }),
                turn::Act::Retire => self.agy_retire(core),
            }
        }
    }

    /// agy's records are looked at for its turn (A39, A67).
    fn agy_look(&mut self, core: &mut Core, id: u64, calls: Vec<String>) {
        if let Some((profile, session)) = self.agy.profile.clone().zip(self.session.clone()) {
            core.effects.push(Effect::AgyFiles { job: format!("{AGY_LOOK}{id}"), work: AgyWork::Records { profile, session, calls, outcome: None } });
        }
    }

    fn agy_looked(&mut self, core: &mut Core, id: &str, output: &str) {
        let Ok(id) = id.parse() else { return };
        let answer: Value = serde_json::from_str(output).unwrap_or(Value::Null);
        let acts = self.agy.turn.looked(id, &answered::<records::Looked>(&answer, "looked").unwrap_or_default(), Core::now());
        self.agy_acts(core, acts);
    }

    /// Its prompt had no activity for 15 minutes (A41): nothing more is read of agy or sent to it, its record
    /// says how the prompt ended where it does, within 5 s, and its process ends.
    fn agy_retire(&mut self, core: &mut Core) {
        let watch = self.agy.flights.newest().map(|f| f.watch.clone()).unwrap_or_default();
        match self.agy.profile.clone().zip(self.session.clone()) {
            Some((profile, session)) => {
                let outcome = Some(Outcome { watch: watch.clone(), stop: "end_turn".to_owned(), silent: true });
                core.effects.push(Effect::AgyFiles { job: format!("{AGY_SETTLE}0"), work: AgyWork::Records { profile, session, calls: Vec::new(), outcome } });
                self.agy.settling = Some(Settling { rpc: 0, watch, stop: "end_turn".to_owned(), silent_by: Some(in_secs(turn::CHECK_SECS)) });
            }
            None => self.agy_silent(core, false, None),
        }
    }

    /// A silent prompt's turn ends, and its process stops with no `session/cancel`; its next message starts
    /// agy again (A41; ADAPTER:10147-10164). If agy's log recorded a `DONE` `PLANNER_RESPONSE`, the turn
    /// completes cleanly instead of failing as silent.
    fn agy_silent(&mut self, core: &mut Core, completed: bool, failure: Option<outcome::Failure>) {
        self.agy.restart = true;
        if completed && failure.is_none() {
            let answer = json!({"result": {"stopReason": "end_turn"}});
            for flight in self.agy.flights.drain_open() {
                if let Some(id) = &flight.message {
                    self.prompt_answered(core, id, &answer);
                }
            }
            if let Some(late) = self.agy.flights.stop() {
                self.agy_unsent(core, &late);
            }
            self.agy_stops(core, "", Rest::Message, false);
            self.agy_over(core, "end_turn");
            return;
        }
        let (class, words, reset_at, why) = match failure {
            Some(f) => {
                self.agy.fresh |= f.broken;
                let words = agy_failure_words(&f);
                (f.class, words, f.reset_at, f.code.unwrap_or_else(|| "error".to_owned()))
            }
            None => (outcome::Class::Provider, turn::SILENT.to_owned(), None, "error".to_owned()),
        };
        self.agy_stops(core, &words, Rest::Message, false);
        self.agy_fails(core, class, words, reset_at, &why);
    }

    /// Its turn failed: a usage limit pauses the session until it resets (Decisions), any other failure says so.
    fn agy_fails(&mut self, core: &mut Core, class: outcome::Class, words: String, reset_at: Option<i64>, why: &str) {
        let usage = self.agy_closes(core);
        let how = if class == outcome::Class::UsageLimit {
            let hit = super::pause::Hit::from_limits(&core.state.limits, words, reset_at, Core::now());
            let cut = super::pause::cut_now(core);
            super::pause::hold(core, super::pause::LIMIT, "harness", hit, Some(cut));
            "limit"
        } else {
            self.notice(core, Level::Error, words);
            "cut"
        };
        self.turn_ended(core, how, why, usage.as_ref());
    }

    /// Its turn is over, `stop` its stop reason.
    fn agy_over(&mut self, core: &mut Core, stop: &str) {
        let usage = self.agy_closes(core);
        self.turn_over(core, stop, usage.as_ref());
    }

    /// The turn's wire state ends with it, and its tokens are given back. agy's mode is kiln's where agy
    /// changed its own (A44).
    fn agy_closes(&mut self, core: &mut Core) -> Option<Value> {
        self.agy.turn.close();
        self.agy.settling = None;
        self.agy.going_on = None;
        self.agy.steers.clear();
        self.agy.update_steps.clear();
        self.agy.cancel_by = None;
        self.agy.turn_mode = None;
        self.agy.maintenance = false;
        self.cancelling = false;
        self.agy_took_mode(core);
        self.agy.usage.take()
    }

    fn prompt(&mut self, core: &mut Core, m: QueueItem) {
        if self.agy() {
            self.agy_prompt(core, m);
            return;
        }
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
        let mut pending_images: Vec<(String, String)> = Vec::new();
        for a in &m.attachments {
            if a.is_image() && self.images && !a.data_base64.is_empty() {
                blocks.push(json!({"type": "image", "mimeType": a.mime, "data": a.data_base64}));
            } else if a.is_image()
                && self.images
                && let Some(p) = &a.path
            {
                let idx = blocks.len();
                blocks.push(json!({"type": "image", "mimeType": a.mime, "data": ""}));
                pending_images.push((format!("/params/prompt/{idx}/data"), p.clone()));
            } else if let Some(p) = &a.path {
                blocks.push(json!({"type": "resource_link", "uri": format!("file://{p}"), "name": a.name, "mimeType": a.mime}));
            }
        }
        self.request_with_images(core, Pending::Prompt(m.id.clone()), "session/prompt", json!({"sessionId": s, "prompt": blocks}), pending_images);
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
        self.next_with(core, true);
    }

    fn next_with(&mut self, core: &mut Core, pop_held: bool) {
        self.restore_waiting(core);
        if self.agy() && self.agy_next_refuses_logout(core, pop_held) {
            return;
        }
        if self.account_refresh(core) {
            return;
        }
        if self.next_change(core) {
            return;
        }
        if self.agy() && self.agy_next(core, pop_held) {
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
            // Antigravity's may wait in the queue for its process to start again (agy-t3code A40).
            let id = if self.agy() { format!("{}{}", super::pause::KILN_ID, crate::util::new_id()) } else { crate::util::new_id() };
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
        if ask.agy.is_some() {
            self.agy_answer(core, &approval, ask, decision, choices.as_deref().unwrap_or_default());
            // ACP carries no words with a refusal: the feedback becomes the next prompt.
            let mut feedback = false;
            if decision == Decision::Deny
                && let Some(f) = message.filter(|m| !m.trim().is_empty())
            {
                let m = QueueItem { id: crate::util::new_id(), text: f, at: Core::now(), attachments: Vec::new(), overrides: None, reply_to: None };
                self.queue(core, m, true);
                feedback = true;
            }
            // After Allow/Always (or bare Deny), agy owes a reply (`reply_open = true`); let steers,
            // account_refresh, and next_change proceed without popping an unrelated SendMode::Queue
            // message ahead of the approved tool.
            self.next_with(core, feedback);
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
        self.asks.insert(id, Ask { rpc, options: Vec::new(), cursor: Some(ask), agy: None });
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

    /// A request of agy's (A47-A50): to go ahead, a file to read, a form. Every other gets `-32601`
    /// (A49): agy's client serves no file writes or terminals, nor Cursor's methods.
    fn agy_asked(&mut self, core: &mut Core, method: &str, rpc: Value, p: Value) {
        match method {
            "session/request_permission" => self.agy_permission(core, rpc, p),
            "fs/read_text_file" => {
                let acts = self.agy.turn.asked(&rpc_id(&rpc), false, Core::now());
                self.agy_acts(core, acts);
                let cwd = core.state.cwd.clone();
                core.effects.push(Effect::AgyFiles { job: format!("{AGY_READ}{rpc}"), work: AgyWork::Read { params: p.clone(), cwd: cwd.clone() } });
                self.agy.file_reads.push((rpc, p, cwd));
            }
            m if wire::ask::elicits(m) => self.agy_elicitation(core, m, rpc, p),
            m => core.write(&json!({"jsonrpc": "2.0", "id": rpc, "error": wire::RpcError::method_not_found(m).json()})),
        }
    }

    /// agy asks something of a person, or of kiln's policy: its turn waits for the answer, and one that comes
    /// while none is open opens one (A39; ADAPTER:5680-5717).
    fn agy_asks(&mut self, core: &mut Core, rpc: &Value) {
        let acts = self.agy.turn.asked(&rpc_id(rpc), true, Core::now());
        self.agy_acts(core, acts);
    }

    /// agy's request to go ahead (A47). Another session's is cancelled; an `interaction_` call is a
    /// question of its own for a person. Otherwise a person's limits come first, as upstream's sandbox
    /// does, then the policy of the mode its turn started in, kiln answering itself where that
    /// allows or denies.
    fn agy_permission(&mut self, core: &mut Core, rpc: Value, p: Value) {
        // Another session's, and any after Stop until the next prompt (A38; ADAPTER:5687-5692, 7392-7398).
        if p.get("sessionId").and_then(Value::as_str) != self.session.as_deref() || self.agy.turn.is_stopped() {
            self.agy_reply(core, &rpc, wire::ask::cancelled());
            return;
        }
        self.agy_asks(core, &rpc);
        let id = rpc_id(&rpc);
        let tc = p.get("toolCall").cloned().unwrap_or(Value::Null);
        let tool_id = tc.get("toolCallId").and_then(Value::as_str).map(str::to_owned);
        let known = tool_id.as_deref().and_then(|t| core.get(t)).and_then(|e| match &e.body {
            Body::Tool(t) => Some(t.as_ref().clone()),
            _ => None,
        });
        let known_kind = known.as_ref().map(|t| t.name.clone()).filter(|k| k != "tool");
        let call = merge(known, &tc, &self.cwd(core));
        if let Some(q) = wire::ask::question(&p) {
            let question = Question {
                id: tool_id.clone().unwrap_or_default(),
                question: q.text.clone(),
                header: "Question".into(),
                options: q.labels().into_iter().map(|label| QuestionOption { description: label.clone(), label, ..QuestionOption::default() }).collect(),
                ..Question::default()
            };
            let approval = Approval { id: id.clone(), tool_id, tool_name: call.name.clone(), tool: ToolKind::Question, title: q.text, detail: None, input: call.input.clone(), command: None, cwd: self.cwd(core), diffs: Vec::new(), reason: None, always: Vec::new(), default_to_no: false, questions: vec![question], plan: None, agent: None, at: Core::now() };
            core.state.doing = Some("Waiting for your answer".to_owned());
            self.asks.insert(id, Ask { rpc, options: Vec::new(), cursor: None, agy: Some(AgyAsk::Question(p)) });
            core.add_approval(approval);
            return;
        }
        let options: Vec<Value> = p.get("options").and_then(Value::as_array).cloned().unwrap_or_default();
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
        let (reason, refusal) = match super::hold::verdict(core, task.as_deref(), call.tool, &paths) {
            Some(("deny", why)) => (None, Some(why)),
            Some((_, why)) => (Some(why), None),
            None => (None, None),
        };
        let kind = tc.get("kind").and_then(Value::as_str).map(str::to_owned).or(known_kind);
        let tools = crate::reach::mcp::tool_names();
        let names: Vec<&str> = tools.iter().map(String::as_str).collect();
        let disposition = match (&refusal, &reason) {
            (Some(_), _) => wire::ask::Disposition::Deny,
            (None, Some(_)) => wire::ask::Disposition::Ask,
            (None, None) => wire::ask::disposition(self.agy.turn_mode.unwrap_or_else(|| self.agy_mode()), kind.as_deref(), wire::ask::kiln_tool(&tc, &names)),
        };
        if disposition != wire::ask::Disposition::Ask {
            let allow = disposition == wire::ask::Disposition::Allow;
            self.agy_reply(core, &rpc, wire::ask::auto_answer(&options, allow));
            if let Some(t) = &tool_id {
                let mut answered = call;
                answered.status = if allow { ToolStatus::Running } else { ToolStatus::Denied };
                if !allow {
                    answered.output = refusal;
                }
                core.upsert(t, task, Body::Tool(Box::new(answered)));
            }
            return;
        }
        let offer = wire::ask::offer(&options);
        let always = if offer.always {
            let label = offer.warning.map_or_else(|| "Allow for this conversation".to_owned(), |w| format!("Allow for this conversation. {w}"));
            vec![AlwaysOption { label, scope: "this conversation".into(), value: json!("allow_always") }]
        } else {
            Vec::new()
        };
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
        self.asks.insert(id, Ask { rpc, options: Vec::new(), cursor: None, agy: Some(AgyAsk::Permission(options)) });
        core.add_approval(approval);
    }

    /// agy's elicitation (A50): refused, answered at once, or its form's questions go to a person.
    fn agy_elicitation(&mut self, core: &mut Core, method: &str, rpc: Value, p: Value) {
        match wire::ask::elicitation(wire::Process::Conversation, method, &p) {
            wire::ask::Elicit::Reply(result) => self.agy_reply(core, &rpc, wire::ask::elicitation_reply(method, result)),
            wire::ask::Elicit::Refuse(err) => core.write(&json!({"jsonrpc": "2.0", "id": rpc, "error": err.json()})),
            // After Stop, until the next prompt (A38; ADAPTER:6656-6658).
            wire::ask::Elicit::Ask(_) if self.agy.turn.is_stopped() => self.agy_reply(core, &rpc, wire::ask::elicitation_reply(method, json!({"action": "cancel"}))),
            wire::ask::Elicit::Ask(form) => {
                self.agy_asks(core, &rpc);
                let id = rpc_id(&rpc);
                let questions = form
                    .questions
                    .iter()
                    .map(|q| Question {
                        id: q.id.clone(),
                        question: q.question.clone(),
                        header: q.header.clone(),
                        multi: q.multi,
                        other: q.custom,
                        secret: false,
                        options: q.options.iter().map(|o| QuestionOption { label: o.label.clone(), description: o.description.clone(), ..QuestionOption::default() }).collect(),
                    })
                    .collect();
                let title = p.get("message").and_then(Value::as_str).filter(|m| !m.trim().is_empty()).unwrap_or("Antigravity asks").to_owned();
                let approval = Approval { id: id.clone(), tool_id: None, tool_name: method.to_owned(), tool: ToolKind::Question, title, detail: None, input: clip_json(&p, 64 * 1024), command: None, cwd: core.state.cwd.clone(), diffs: Vec::new(), reason: None, always: Vec::new(), default_to_no: false, questions, plan: None, agent: None, at: Core::now() };
                core.state.doing = Some("Waiting for your answer".to_owned());
                self.asks.insert(id, Ask { rpc, options: Vec::new(), cursor: None, agy: Some(AgyAsk::Form(method.to_owned(), p)) });
                core.add_approval(approval);
            }
        }
    }

    /// A person's answer to what Antigravity asked, in agy's terms (A47, A50).
    fn agy_answer(&mut self, core: &mut Core, approval: &Approval, ask: Ask, decision: Decision, choices: &[ChoiceAnswer]) {
        let Some(asked) = ask.agy else { return };
        let result = match &asked {
            AgyAsk::Permission(options) => {
                let choice = match decision {
                    Decision::Allow => wire::ask::Choice::Allow,
                    Decision::Always => wire::ask::Choice::Always,
                    Decision::Deny => wire::ask::Choice::Deny,
                };
                wire::ask::answer(options, &wire::ask::offer(options), choice)
            }
            AgyAsk::Question(params) => {
                let choice = choices.first().filter(|_| decision != Decision::Deny);
                match choice.map(|c| (c.selected.first(), c.other.as_ref())) {
                    Some((Some(label), _)) => wire::ask::question_pick(params, label),
                    Some((None, Some(words))) => wire::ask::question_answer(params, &json!(words)),
                    _ => wire::ask::cancelled(),
                }
            }
            AgyAsk::Form(method, params) => {
                let answered = match wire::ask::elicitation(wire::Process::Conversation, method, params) {
                    wire::ask::Elicit::Ask(form) => {
                        let answers = (decision != Decision::Deny).then(|| form_answers(&form, choices));
                        wire::ask::form_answer(&form, answers.as_ref())
                    }
                    _ => json!({"action": "cancel"}),
                };
                wire::ask::elicitation_reply(method, answered)
            }
        };
        self.agy_reply(core, &ask.rpc, result);
        if let AgyAsk::Permission(_) = asked
            && let Some(tid) = approval.tool_id.as_deref()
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
        if self.agy() {
            // Nothing more is read of one kiln ends (A41, A60).
            if self.agy.ended.is_some() || self.agy.settling.as_ref().is_some_and(|s| s.silent_by.is_some()) {
                return;
            }
            // agy's sign-in lines never reach the parser, and a line that isn't JSON ends its session
            // (A10, A60).
            match link::stdout(line, false) {
                link::Out::Blank | link::Out::Link(_) => {}
                link::Out::End(end) => {
                    self.agy.refused |= end == link::End::SignIn;
                    let rest = if end == link::End::SignIn { Rest::Person } else { Rest::Message };
                    self.agy_ends(core, end.words(), rest, false);
                }
                link::Out::Messages(messages) => {
                    for v in &messages {
                        self.message(core, v);
                    }
                }
            }
            self.settle(core);
            return;
        }
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            self.notice(core, Level::Warn, clip_middle(line, 2000).0);
            return;
        };
        self.message(core, &v);
        self.settle(core);
    }

    /// One of the agent's JSON-RPC messages: a request of its own, a notification, or an answer.
    /// opencode's and Cursor's notifications are unknown to Antigravity's client, and passed over
    /// (A49).
    fn message(&mut self, core: &mut Core, v: &Value) {
        let method = v.get("method").and_then(Value::as_str).map(str::to_owned);
        let params = v.get("params").cloned().unwrap_or(Value::Null);
        match (method, v.get("id").cloned()) {
            (Some(m), Some(id)) => self.agent_request(core, &m, id, params),
            (Some(m), None) => {
                if m == "session/update" {
                    // Antigravity's own session's alone, none replayed or being loaded (A33, A51).
                    let update = params.get("update").unwrap_or(&Value::Null);
                    if !self.agy() {
                        self.update(core, update);
                    } else if wire::takes_update(&params, self.session.as_deref(), self.agy.loading.as_deref()) {
                        self.agy_update(core, update);
                    }
                } else if !self.agy() && m.strip_prefix('_').unwrap_or(&m) == OPENCODE_CHILD_UPDATE {
                    self.child_update(core, &params);
                } else if !self.agy() && m == CURSOR_UPDATE_TODOS {
                    self.cursor_todos(core, &params);
                }
            }
            (None, Some(id)) => self.response(core, &id, v),
            (None, None) => {}
        }
    }

    /// An update of Antigravity's session: its turn's first (A39, A41), then shown. A read kiln served a
    /// subagent counts as completed (A48), and `Run update_steps` tool calls synthesize ACP `plan` todos
    /// (PROTO:606-633).
    fn agy_update(&mut self, core: &mut Core, update: &Value) {
        let repaired = self.agy.reads.repair(update);
        let update = repaired.as_ref().unwrap_or(update);
        let Some(update) = self.agy_update_steps(update) else { return };
        let acts = self.agy.turn.update(&update, Core::now());
        self.agy_acts(core, acts);
        self.update(core, &update);
    }

    /// Synthesizes an ACP `plan` update from agy's `Run update_steps` tool calls, dropping updates
    /// for tracked `update_steps` calls that carry no `rawInput.steps` (PROTO:581-633).
    fn agy_update_steps<'a>(&mut self, update: &'a Value) -> Option<std::borrow::Cow<'a, Value>> {
        let kind = update.get("sessionUpdate").and_then(Value::as_str);
        if !matches!(kind, Some("tool_call" | "tool_call_update")) {
            return Some(std::borrow::Cow::Borrowed(update));
        }
        let Some(tool_id) = update.get("toolCallId").and_then(Value::as_str) else {
            return Some(std::borrow::Cow::Borrowed(update));
        };
        let key = format!("{}\0{tool_id}", self.session.as_deref().unwrap_or(""));
        if update.get("title").and_then(Value::as_str) == Some("Run update_steps") && update.get("kind").is_none_or(|k| k.is_null() || k.as_str() == Some("other")) {
            self.agy.update_steps.insert(key.clone());
        }
        if !self.agy.update_steps.contains(&key) {
            return Some(std::borrow::Cow::Borrowed(update));
        }
        if matches!(update.get("status").and_then(Value::as_str), Some("completed" | "failed")) {
            self.agy.update_steps.remove(&key);
        }
        let steps = update.get("rawInput").and_then(|r| r.get("steps")).and_then(Value::as_array)?;
        let entries: Vec<Value> = steps
            .iter()
            .filter_map(|step| {
                let o = step.as_object()?;
                let title = o.get("title")?.as_str()?;
                let status = match o.get("status").and_then(Value::as_str) {
                    Some("done") => "completed",
                    Some(other) => other,
                    None => "pending",
                };
                Some(json!({"content": title, "priority": "medium", "status": status}))
            })
            .collect();
        Some(std::borrow::Cow::Owned(json!({"sessionUpdate": "plan", "entries": entries})))
    }

    /// The answers Antigravity's wire takes itself (A24, A33, A37, A42); the rest go on as every ACP
    /// agent's do.
    fn agy_response(&mut self, core: &mut Core, kind: Pending, id: &Value, v: &Value) -> Option<Pending> {
        let n = id.as_u64();
        self.agy.deadlines.retain(|(d, ..)| Some(*d) != n);
        let error = v.get("error");
        let code = error.and_then(|e| e.get("code")).and_then(Value::as_i64).unwrap_or(0);
        let message = error.and_then(|e| e.get("message")).and_then(Value::as_str).unwrap_or("request failed").to_owned();
        match kind {
            Pending::Prompt(_) => {
                self.agy_answered(core, n, v);
                None
            }
            Pending::Reauth => {
                match error {
                    None => self.agy_open(core),
                    Some(_) => {
                        let words = if wire::needs_sign_in(code, &message) { wire::SIGN_IN_REQUIRED.to_owned() } else { format!("The agent could not open a session: {message}") };
                        self.startup_failed(core, Pending::Session, words);
                    }
                }
                None
            }
            Pending::Session if error.is_some() => {
                self.agy_open_failed(core, code, &message);
                None
            }
            Pending::Session => {
                // A resumed or loaded session is the one it named, whatever the answer says of it, and has the
                // conversation: in words, it would be said twice.
                let named = self.agy.loading.take().or_else(|| self.resume.clone().filter(|_| self.agy.reload.is_none()));
                if let Some(sid) = named {
                    self.context = None;
                    self.session = Some(sid.clone());
                    core.state.harness_session = Some(sid);
                }
                core.skills_told(self.agy.standing.clone().filter(|_| self.agy.told));
                if let Some(modes) = v.pointer("/result/modes") {
                    self.agy.modes = Some(modes.clone());
                }
                Some(Pending::Session)
            }
            Pending::AgySetting(want, mode) => {
                match error {
                    None => {
                        if let Some(options) = v.pointer("/result/configOptions").and_then(Value::as_array).cloned() {
                            self.config_options(core, &options);
                        } else if let Some(mode) = mode {
                            self.agy_mode_now(&mode);
                        }
                    }
                    // A value the session refuses is passed over; a refused model or mode stops what follows
                    // (ADAPTER:8186-8192, 8330-8340).
                    Some(_) if code == -32602 && matches!(want, settings::Want::Thinking(_) | settings::Want::Option { .. }) => {
                        self.notice(core, Level::Warn, format!("Antigravity didn't take a setting: {message}"));
                    }
                    Some(_) => {
                        self.agy_unsettled(core, &want, &format!("The agent could not apply the requested settings: {message}. No prompt was sent."));
                        return None;
                    }
                }
                self.agy_configure(core);
                None
            }
            Pending::Close => None,
            kind => Some(kind),
        }
    }

    /// agy's mode is now `id`, as it said or as kiln set it: in its mode option and its modes (A42).
    fn agy_mode_now(&mut self, id: &str) {
        if let Some(modes) = self.agy.modes.as_mut().and_then(Value::as_object_mut) {
            modes.insert("currentModeId".into(), json!(id));
        }
        let option = self.config.iter_mut().find(|c| c.get("category").and_then(Value::as_str) == Some("mode") && c.get("type").and_then(Value::as_str) == Some("select"));
        if let Some(o) = option.and_then(Value::as_object_mut) {
            o.insert("currentValue".into(), json!(id));
        }
    }

    fn response(&mut self, core: &mut Core, id: &Value, v: &Value) {
        let Some(kind) = id.as_u64().and_then(|n| self.pending.remove(&n)) else { return };
        let kind = if self.agy() {
            match self.agy_response(core, kind, id, v) {
                Some(kind) => kind,
                None => return,
            }
        } else {
            kind
        };
        let response;
        let v = if let Pending::Prompt(client) = &kind {
            self.prompt_answered(core, client, v);
            // The turn's usage is whichever of its answers gives one: Devin gives each prompt of a turn the
            // turn's own.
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
                    // Antigravity wanting a sign-in says so in its own words (agy-t3code A25).
                    let text = if self.agy() && wire::needs_sign_in(err.get("code").and_then(Value::as_i64).unwrap_or(0), &msg) {
                        wire::SIGN_IN_REQUIRED.to_owned()
                    } else {
                        let method = if self.agy() { self.agy_method().id().to_owned() } else { self.sign_in.clone().unwrap_or_default() };
                        format!("The agent couldn't sign in with {method} ({why}): sign in with /login, and it starts again")
                    };
                    self.startup_failed(core, Pending::SignIn, text);
                }
                Pending::Capabilities | Pending::Reauth | Pending::AgySetting(..) | Pending::Close => {}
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
                if self.agy() {
                    self.agy.agent = wire::Agent::read(&result);
                    // A start refused for its version stops after initialize (agy-t3code A22, A12).
                    if let Some(words) = self.agy.agent.version.as_deref().and_then(wire::refuses) {
                        self.startup_failed(core, Pending::Initialize, words);
                        return;
                    }
                    // Its account's method at once, whether agy lists it or not (A23).
                    let params = wire::authenticate(self.agy_method());
                    self.request(core, Pending::SignIn, "authenticate", params);
                    return;
                }
                // The sign-in kiln keeps for it, where it offers that one, before its session opens.
                match self.sign_in.clone().filter(|m| self.auth.contains(m)) {
                    Some(method) => self.request(core, Pending::SignIn, "authenticate", json!({"methodId": method})),
                    None => self.open_session(core),
                }
            }
            Pending::Capabilities => self.capabilities(core, &result),
            Pending::Reauth | Pending::AgySetting(..) | Pending::Close => {}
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
                    // One Antigravity opens to load its own in isn't its conversation's (agy-t3code A33).
                    if !self.agy() || self.agy.reload.is_none() {
                        core.state.harness_session = Some(s.to_owned());
                    }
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
                // kiln's mode for Antigravity is kiln's, whatever agy's own is (agy-t3code A44).
                if self.agy() {
                    core.state.mode = agy_mode_id(self.agy_mode()).to_owned();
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
                let stop = result.get("stopReason").and_then(Value::as_str).unwrap_or("end_turn");
                self.turn_over(core, stop, result.get("usage"));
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

    /// A prompt was answered: where its message is now.
    fn prompt_answered(&mut self, core: &mut Core, client: &str, v: &Value) {
        let cancelled = v.get("error").is_some() || v.pointer("/result/stopReason").and_then(Value::as_str) == Some("cancelled");
        let refused = v.get("error").is_some() || v.pointer("/result/stopReason").and_then(Value::as_str) == Some("refusal");
        if !cancelled && v.pointer("/result/stopReason").and_then(Value::as_str) == Some("end_turn") { core.input_consumed(client, super::admission::Consumption::ProviderCompleted); }
        if !refused || !core.input_retained(client) { core.state.delivery.insert(client.to_owned(), if cancelled { Delivery::Cancelled } else { Delivery::Completed }); }
        core.touch_state();
        // Its `/compact` is over: its words say how it went (one it reports ends as it says).
        if self.compact_prompt.as_deref() == Some(client) {
            self.compact_prompt = None;
            if self.compaction.is_none() {
                core.compacting_over(None);
            }
        }
    }

    /// A turn is over, `stop` its stop reason.
    fn turn_over(&mut self, core: &mut Core, stop: &str, usage: Option<&Value>) {
        match stop {
            "cancelled" => self.notice(core, Level::Info, "Interrupted"),
            "refusal" => self.notice(core, Level::Warn, "The agent refused to continue."),
            "max_tokens" => self.notice(core, Level::Warn, "Stopped: the output limit was reached."),
            "max_turn_requests" => self.notice(core, Level::Warn, "Stopped: the turn limit was reached."),
            _ => {}
        }
        // How it ended, for kiln's keep-going.
        let how = match stop {
            "end_turn" => "done",
            "cancelled" => "stopped",
            "refusal" => "refused",
            "max_turn_requests" => "limit",
            _ => "cut",
        };
        self.turn_ended(core, how, stop, usage);
    }

    /// A turn ended (`how`, `why`: see `TurnEnd`), and what waits goes.
    fn turn_ended(&mut self, core: &mut Core, how: &str, why: &str, usage: Option<&Value>) {
        self.close_streams(core);
        self.prompting = None;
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
        if let Some(usage) = usage {
            core.state.usage.input_tokens += usage.get("inputTokens").and_then(Value::as_u64).unwrap_or(0);
            core.state.usage.output_tokens += usage.get("outputTokens").and_then(Value::as_u64).unwrap_or(0);
            core.state.usage.cache_read_tokens += usage.get("cachedReadTokens").and_then(Value::as_u64).unwrap_or(0);
        }
        core.end_turn(core.state.turn_started, how, Some(why));
        core.state.turn_started = None;
        core.state.doing = None;
        core.touch_state();
        self.next(core);
    }

    fn agent_request(&mut self, core: &mut Core, method: &str, rpc: Value, p: Value) {
        if self.agy() {
            self.agy_asked(core, method, rpc, p);
            return;
        }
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
        self.asks.insert(id, Ask { rpc, options, cursor: None, agy: None });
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
                if self.agy() {
                    // What `/compact` and `/goal` go by (A62, A63); a `/compact` waiting for them goes now.
                    let names = u.get("availableCommands").and_then(Value::as_array).into_iter().flatten().filter_map(|c| c.get("name").and_then(Value::as_str).map(str::to_owned)).collect();
                    self.agy.commands = Some(names);
                    if let Some((m, _)) = self.agy.compact.take() {
                        core.state.queue.retain(|q| q.id != m.id);
                        self.agy_prompt(core, m);
                    }
                }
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
            "current_mode_update" if self.agy() => {
                if let Some(m) = u.get("currentModeId").and_then(Value::as_str) {
                    self.agy_mode_now(m);
                }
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
            // Antigravity's plans by id, and its notices (A51; packages/provider-acp/src/server/runtimeModel.ts:1494-1690).
            "plan_update" if self.agy() => {
                if u.pointer("/plan/type").and_then(Value::as_str) == Some("items") {
                    let entries = u.pointer("/plan/entries").and_then(Value::as_array).cloned().unwrap_or_default();
                    core.state.todos = entries
                        .iter()
                        .enumerate()
                        .filter_map(|(i, e)| {
                            let content = e.get("content")?.as_str()?.trim();
                            let text = if content.is_empty() { format!("Step {}", i + 1) } else { content.to_owned() };
                            Some(Todo { text, status: e.get("status").and_then(Value::as_str).unwrap_or("pending").to_owned() })
                        })
                        .collect();
                    self.todo_ids.clear();
                    core.touch_state();
                }
            }
            "plan_removed" if self.agy() => {
                core.state.todos.clear();
                self.todo_ids.clear();
                core.touch_state();
            }
            "notice" if self.agy() => {
                let title: String = u.get("title").and_then(Value::as_str).unwrap_or("").trim().chars().take(1_024).collect();
                if !title.is_empty() {
                    let description: String = u.get("description").and_then(Value::as_str).unwrap_or("").trim().chars().take(4_096).collect();
                    let level = match u.get("severity").and_then(Value::as_str) {
                        Some("error") => Level::Error,
                        Some("warning" | "warn") => Level::Warn,
                        _ => Level::Info,
                    };
                    self.notice(core, level, if description.is_empty() { title } else { format!("{title}\n{description}") });
                }
            }
            // A compaction's summary (`compaction_summary_chunk`) and Antigravity's session title
            // (`session_info_update`) aren't shown.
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

    /// The ACP agents on kiln's own wire: Antigravity's is t3code's (agy-t3code), checked by its own
    /// tests below.
    fn acp_kinds() -> impl Iterator<Item = &'static str> {
        super::super::kinds::Kind::all().iter().filter(|k| matches!(k.protocol, super::super::kinds::Protocol::Acp(_)) && k.id != "antigravity").map(|k| k.id)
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

    /// agy 1.5.14's answer to `initialize` (docs/research/agy-acp/live-1.5.14-macos-arm64.log:10), at `version`.
    fn agy_init(version: &str) -> Value {
        json!({
            "protocolVersion": 1,
            "agentCapabilities": {
                "loadSession": true,
                "promptCapabilities": {"image": true, "audio": false, "embeddedContext": true},
                "sessionCapabilities": {"resume": {}, "close": {}, "load": {}, "list": {}, "additionalDirectories": {}},
                "auth": {"logout": {}},
                "_meta": {"antigravity": {"tier": true, "systemPrompt": {"append": true}}}
            },
            "agentInfo": {"name": "Antigravity ACP Server", "version": version},
            "authMethods": [{"id": "oauth-personal", "name": "Log in with Google"}, {"id": "oauth-business", "name": "Log in with Gemini Enterprise"}, {"id": "gemini-api-key", "name": "Gemini API key"}, {"id": "agent-platform", "name": "Gemini Enterprise Agent Platform"}]
        })
    }

    /// agy 1.5.14's config options (live-1.5.14-macos-arm64.log:12), with its model, thinking level and mode as given.
    fn agy_options(model: &str, level: &str, mode: &str) -> Value {
        let named = |ids: &[&str]| ids.iter().map(|v| json!({"value": v, "name": v})).collect::<Vec<_>>();
        json!([
            {"id": "model", "name": "Model", "category": "model", "type": "select", "currentValue": model, "options": named(&["gemini-4-neon", "gemini-4-carbon", "gemini-3.8-flash", "claude-opus-5-5", "gpt-oss-120b-medium"])},
            {"id": "thought_level", "name": "Thinking Level", "category": "thought_level", "type": "select", "currentValue": level, "options": named(&["low", "medium", "high", "xhigh"])},
            {"id": "mode", "name": "Mode", "category": "mode", "type": "select", "currentValue": mode, "options": named(&["default", "accept-edits", "auto", "plan"])}
        ])
    }

    /// agy 1.5.14's answer to `session/new` (live-1.5.14-macos-arm64.log:12), trimmed to what kiln reads.
    fn agy_new(id: &str) -> Value {
        json!({
            "sessionId": id,
            "modes": {"currentModeId": "default", "availableModes": [{"id": "default", "name": "Default"}, {"id": "accept-edits", "name": "Accept edits"}, {"id": "auto", "name": "Auto"}, {"id": "plan", "name": "Plan"}]},
            "configOptions": agy_options("gemini-4-neon", "high", "default")
        })
    }

    fn agy_spec() -> super::super::session::Spec {
        super::super::session::Spec { kind: "antigravity".into(), ..Default::default() }
    }

    /// agy answers `request` with `result`.
    fn reply(a: &mut Acp, core: &mut Core, request: &Value, result: Value) {
        feed(a, core, &[json!({"jsonrpc": "2.0", "id": request.get("id"), "result": result})]);
    }

    /// agy answers `request` with an error.
    fn refuse(a: &mut Acp, core: &mut Core, request: &Value, code: i64, message: &str) {
        feed(a, core, &[json!({"jsonrpc": "2.0", "id": request.get("id"), "error": {"code": code, "message": message}})]);
    }

    /// An Antigravity session through its handshake as agy 1.5.14 answers it: `initialize`, `authenticate`, `session/new`.
    fn agy_opened(a: &mut Acp, core: &mut Core) -> anyhow::Result<()> {
        a.start(core);
        let init = request(core, "initialize")?;
        reply(a, core, &init, agy_init("1.5.14"));
        let auth = request(core, "authenticate")?;
        reply(a, core, &auth, json!({}));
        let new = request(core, "session/new")?;
        reply(a, core, &new, agy_new("s1"));
        anyhow::ensure!(core.state.status == Status::Idle, "not ready: {:?}", core.state.status);
        Ok(())
    }

    fn methods(w: &[Value]) -> Vec<String> {
        w.iter().filter_map(|v| v.get("method").and_then(Value::as_str).map(str::to_owned)).collect()
    }

    fn update(session: &str, update: Value) -> Value {
        json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": session, "update": update}})
    }

    fn turn(a: &mut Acp, core: &mut Core, id: &str) -> anyhow::Result<Value> {
        message(a, core, id, SendMode::Queue);
        request(core, "session/prompt")
    }

    fn stopped(core: &Core) -> Option<bool> {
        core.effects.iter().find_map(|e| match e {
            Effect::Stop { force } => Some(*force),
            _ => None,
        })
    }

    fn exit_words(core: &Core) -> String {
        core.state.exit.as_ref().and_then(|e| e.error.clone()).unwrap_or_default()
    }

    /// agy-t3code A20: `initialize` goes as upstream's does, kiln named in it, its keys in upstream's order
    /// (CLIENT:693-717; RT:1873-1888; ACP:131-139). The order holds where kiln's serde_json keeps insertion order
    /// (`preserve_order`, which qlog turns on).
    #[test]
    fn agy_t3code_a20_initialize_goes_in_upstreams_shape_and_key_order() {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        a.start(&mut core);
        let v = env!("CARGO_PKG_VERSION");
        let info = format!("{{\"name\":\"kiln\",\"title\":\"kiln\",\"version\":\"{v}\"}}");
        let expected = String::from("{\"jsonrpc\":\"2.0\",\"method\":\"initialize\",\"params\":{\"protocolVersion\":2,\"info\":")
            + &info
            + ",\"capabilities\":{\"elicitation\":{\"form\":{}}},\"clientCapabilities\":{\"fs\":{\"readTextFile\":true,\"writeTextFile\":false},\"terminal\":false,\"session\":{\"notices\":{},\"compaction\":{}},\"elicitation\":{\"form\":{}}},\"clientInfo\":"
            + &info
            + "},\"id\":1}";
        assert_eq!(core.take_writes().first(), Some(&expected));
    }

    /// agy-t3code A60: a request puts its id last, as upstream's codec writes it
    /// (.repos/effect/packages/effect/src/rpc/RpcSerialization.ts:497-511); every other ACP agent's is as it was.
    #[test]
    fn agy_t3code_a60_antigravitys_requests_put_their_id_last_and_no_other_agents_do() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        message(&mut a, &mut core, "main", SendMode::Queue);
        assert_eq!(core.take_writes(), [r#"{"jsonrpc":"2.0","method":"session/prompt","params":{"sessionId":"s1","prompt":[{"type":"text","text":"main"}]},"id":4}"#]);
        for kind in acp_kinds() {
            let mut a = Acp::from_spec(&super::super::session::Spec { kind: kind.into(), ..Default::default() });
            let mut core = Core::new();
            a.start(&mut core);
            assert!(core.take_writes().first().is_some_and(|w| w.starts_with(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":"#)), "{kind}");
        }
        Ok(())
    }

    /// agy-t3code A23: `authenticate` goes at once, with the account's method whether agy lists it or not, and the
    /// session opens only once it answers (ACP:124-125; RT:2495-2506).
    #[test]
    fn agy_t3code_a23_authenticate_goes_at_once_with_the_accounts_method() -> anyhow::Result<()> {
        for (method, expected) in [(None, "oauth-personal"), (Some("agent-platform"), "agent-platform")] {
            let mut a = Acp::from_spec(&agy_spec()).with_sign_in(method.map(str::to_owned));
            let mut core = Core::new();
            a.start(&mut core);
            message(&mut a, &mut core, "first", SendMode::Queue);
            let init = request(&mut core, "initialize")?;
            let mut listing_one = agy_init("1.5.14");
            if let Some(o) = listing_one.as_object_mut() {
                o.insert("authMethods".into(), json!([{"id": "oauth-personal"}]));
            }
            reply(&mut a, &mut core, &init, listing_one);
            let w = written(&mut core);
            assert_eq!(methods(&w), ["authenticate"], "nothing else before it answers");
            assert_eq!(w.first().and_then(|v| v.get("params")), Some(&json!({"methodId": expected})));
            reply(&mut a, &mut core, w.first().unwrap_or(&Value::Null), json!({}));
            let new = request(&mut core, "session/new")?;
            reply(&mut a, &mut core, &new, agy_new("s1"));
            assert_eq!(request(&mut core, "session/prompt")?.pointer("/params/prompt/0/text"), Some(&json!("first")));
        }
        Ok(())
    }

    /// agy-t3code A22, A12: a version below 1.5.0 is refused after `initialize`, with no `authenticate`
    /// (DRV:337-357; MAN:89-98).
    #[test]
    fn agy_t3code_a22_a_version_below_1_5_0_stops_after_initialize() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        a.start(&mut core);
        let init = request(&mut core, "initialize")?;
        reply(&mut a, &mut core, &init, agy_init("1.4.9"));
        assert!(written(&mut core).is_empty(), "no authenticate");
        assert_eq!((core.state.status, exit_words(&core)), (Status::Exited, "Antigravity 1.4.9 does not work with kiln. Update Antigravity to >=1.5.12 <2, then retry.".to_owned()));
        Ok(())
    }

    /// agy-t3code A24, A25: the start's `session/new` signs in again once after `-32000`, and a second `-32000`
    /// asks for a sign-in; a method agy lists none of isn't tried (RT:2393-2437). A signed-out agy 1.5.14 answers
    /// `authenticate` with `-32603` "No browser is available here" (probe-1.5.14.md).
    #[test]
    fn agy_t3code_a24_session_new_signs_in_again_once_after_32000() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        a.start(&mut core);
        let init = request(&mut core, "initialize")?;
        reply(&mut a, &mut core, &init, agy_init("1.5.14"));
        let auth = request(&mut core, "authenticate")?;
        reply(&mut a, &mut core, &auth, json!({}));
        let new = request(&mut core, "session/new")?;
        refuse(&mut a, &mut core, &new, -32000, "Authentication required");
        let again = request(&mut core, "authenticate")?;
        assert_eq!(again.get("params"), Some(&json!({"methodId": "oauth-personal"})));
        reply(&mut a, &mut core, &again, json!({}));
        let retried = request(&mut core, "session/new")?;
        refuse(&mut a, &mut core, &retried, -32000, "Authentication required");
        assert!(written(&mut core).is_empty(), "one retry");
        assert_eq!((core.state.status, exit_words(&core)), (Status::Exited, wire::SIGN_IN_REQUIRED.to_owned()));

        let mut a = Acp::from_spec(&agy_spec()).with_sign_in(Some("gemini-api-key".into()));
        let mut core = Core::new();
        a.start(&mut core);
        let init = request(&mut core, "initialize")?;
        let mut listing_one = agy_init("1.5.14");
        if let Some(o) = listing_one.as_object_mut() {
            o.insert("authMethods".into(), json!([{"id": "oauth-personal"}]));
        }
        reply(&mut a, &mut core, &init, listing_one);
        let auth = request(&mut core, "authenticate")?;
        reply(&mut a, &mut core, &auth, json!({}));
        let new = request(&mut core, "session/new")?;
        refuse(&mut a, &mut core, &new, -32000, "Authentication required");
        assert!(written(&mut core).is_empty());
        assert_eq!(exit_words(&core), "ACP agent did not advertise configured authentication method \"gemini-api-key\"");

        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        a.start(&mut core);
        let init = request(&mut core, "initialize")?;
        reply(&mut a, &mut core, &init, agy_init("1.5.14"));
        let auth = request(&mut core, "authenticate")?;
        refuse(&mut a, &mut core, &auth, -32603, "No browser is available here (this is a remote (SSH) session, ...)");
        assert_eq!(exit_words(&core), wire::SIGN_IN_REQUIRED);
        Ok(())
    }

    /// agy-t3code A31, A32: `session/new` carries kiln's MCP server as agy 1.5.14 takes it (stdio, as it advertises
    /// no `mcpCapabilities`), and kiln's installed-skills list as its system prompt's append, in upstream's key order
    /// (RT:2452-2482; ACP:86-104).
    #[test]
    fn agy_t3code_a31_session_new_takes_kilns_skills_and_mcp_server() -> anyhow::Result<()> {
        let dirs = vec![super::super::overrides::Dir { at: "/data".into(), writable: true }];
        let mut a = Acp::from_spec(&super::super::session::Spec { kind: "antigravity".into(), cwd: Some("/w".into()), dirs, ..Default::default() });
        let stdio = json!({"name": "kiln", "command": "/usr/bin/kiln", "args": ["reach", "mcp"], "env": []});
        a.offer_mcp(vec![stdio.clone()]);
        a.offer_system_prompt(Some("<kiln_installed_skills/>".into()), Some(("rev".into(), true)));
        let mut core = Core::new();
        core.state.cwd = "/w".into();
        a.start(&mut core);
        let init = request(&mut core, "initialize")?;
        reply(&mut a, &mut core, &init, agy_init("1.5.14"));
        let auth = request(&mut core, "authenticate")?;
        reply(&mut a, &mut core, &auth, json!({}));
        let new = core.take_writes();
        let expected = String::from("{\"jsonrpc\":\"2.0\",\"method\":\"session/new\",\"params\":{\"cwd\":\"/w\",\"additionalDirectories\":[\"/data\"],\"mcpServers\":[")
            + &stdio.to_string()
            + "],\"_meta\":{\"antigravity\":{\"systemPrompt\":{\"append\":\"<kiln_installed_skills/>\"}}}},\"id\":3}";
        assert_eq!(new.first(), Some(&expected));
        // The bridge says it with no prompt while the system prompt does (Decisions).
        let open: Value = serde_json::from_str(new.first().map_or("", String::as_str))?;
        reply(&mut a, &mut core, &open, agy_new("s1"));
        assert_eq!((core.skill_told, core.skill_system.clone()), (true, Some(("rev".into(), true))));

        // An agy that doesn't take it there is told with its prompts, as it was.
        let mut a = Acp::from_spec(&agy_spec());
        a.offer_system_prompt(Some("<kiln_installed_skills/>".into()), Some(("rev".into(), true)));
        let mut core = Core::new();
        a.start(&mut core);
        let init = request(&mut core, "initialize")?;
        let mut plain = agy_init("1.5.14");
        if let Some(caps) = plain.pointer_mut("/agentCapabilities").and_then(Value::as_object_mut) {
            caps.remove("_meta");
        }
        reply(&mut a, &mut core, &init, plain);
        let auth = request(&mut core, "authenticate")?;
        reply(&mut a, &mut core, &auth, json!({}));
        let new = request(&mut core, "session/new")?;
        assert_eq!(new.pointer("/params/_meta"), None);
        reply(&mut a, &mut core, &new, agy_new("s1"));
        assert_eq!((core.skill_told, core.skill_system.clone()), (true, None));
        Ok(())
    }

    /// agy-t3code A33: a stored session is resumed; one that won't resume gives way to a new one in a new process,
    /// nothing more written to this one (RT:2446-2470; ADAPTER:7819-7826, 8075-8097).
    #[test]
    fn agy_t3code_a33_a_stored_session_resumes_and_one_that_wont_starts_again_fresh() -> anyhow::Result<()> {
        for fails in [false, true] {
            let mut a = Acp::from_spec(&super::super::session::Spec { kind: "antigravity".into(), resume: Some("old".into()), ..Default::default() });
            let mut core = Core::new();
            a.start(&mut core);
            let init = request(&mut core, "initialize")?;
            reply(&mut a, &mut core, &init, agy_init("1.5.14"));
            let auth = request(&mut core, "authenticate")?;
            reply(&mut a, &mut core, &auth, json!({}));
            let resume = request(&mut core, "session/resume")?;
            assert_eq!(resume.get("params"), Some(&json!({"sessionId": "old", "cwd": "", "mcpServers": []})));
            if fails {
                a.offer_context(Some("what was said".into()));
                refuse(&mut a, &mut core, &resume, -32602, "Session not found");
                assert!(written(&mut core).is_empty(), "the process whose resume failed gets nothing more");
                assert!(core.effects.iter().any(|e| matches!(e, Effect::Restart { resume_at: None })) && a.fresh());
                assert!(!a.seeded(), "the conversation in words is still to be given");
                message(&mut a, &mut core, "waits", SendMode::Queue);
                assert!(written(&mut core).is_empty() && core.state.queue.len() == 1);
            } else {
                a.offer_context(Some("what was said".into()));
                reply(&mut a, &mut core, &resume, json!({"configOptions": agy_options("gemini-4-neon", "high", "default")}));
                assert_eq!(core.state.harness_session.as_deref(), Some("old"));
                assert!(a.seeded() && !a.fresh(), "its own session has the conversation");
                assert_eq!(core.state.status, Status::Idle);
            }
        }
        Ok(())
    }

    /// agy-t3code A33: a restarted process opens a new session, then loads the one it had, dropping that session's
    /// updates while the load runs (ADAPTER:8120-8146; RT:1800-1849).
    #[test]
    fn agy_t3code_a33_a_restarted_process_opens_new_then_loads_and_drops_the_replay() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&super::super::session::Spec { kind: "antigravity".into(), resume: Some("old".into()), ..Default::default() });
        a.reload();
        let mut core = Core::new();
        a.start(&mut core);
        let init = request(&mut core, "initialize")?;
        reply(&mut a, &mut core, &init, agy_init("1.5.14"));
        let auth = request(&mut core, "authenticate")?;
        reply(&mut a, &mut core, &auth, json!({}));
        let new = request(&mut core, "session/new")?;
        assert!(a.reloads(), "one whose start fails reloads again");
        reply(&mut a, &mut core, &new, agy_new("s2"));
        assert_eq!(core.state.harness_session, None, "the one it opens to load in isn't the conversation's");
        let load = request(&mut core, "session/load")?;
        assert_eq!(load.pointer("/params/sessionId"), Some(&json!("old")));
        let said = |core: &Core| core.events().filter(|e| matches!(&e.body, Body::Assistant { .. })).count();
        feed(&mut a, &mut core, &[update("old", json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "replayed"}}))]);
        assert_eq!(said(&core), 0, "the loaded session's replay is dropped");
        reply(&mut a, &mut core, &load, json!({"configOptions": agy_options("gemini-4-neon", "high", "default")}));
        assert_eq!((core.state.harness_session.as_deref(), core.state.status), (Some("old"), Status::Idle));
        let prompt = turn(&mut a, &mut core, "next")?;
        assert_eq!(prompt.pointer("/params/sessionId"), Some(&json!("old")));
        feed(&mut a, &mut core, &[update("old", json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "live"}}))]);
        assert_eq!(said(&core), 1);
        Ok(())
    }

    /// agy-t3code A42, A43, A44: a start's settings go as `session/set_config_option`, the model first, then the
    /// thinking level, then the mode, each skipped where it's already so; kiln's Accept edits is agy's `default`
    /// (ADAPTER:8176-8453; ACP:156-184).
    #[test]
    fn agy_t3code_a42_a43_a44_a_starts_settings_in_order_skipping_what_is_current() -> anyhow::Result<()> {
        let spec = super::super::session::Spec { kind: "antigravity".into(), model: Some("gemini-3.8-flash".into()), effort: Some("low".into()), mode: Some("auto".into()), ..Default::default() };
        let mut a = Acp::from_spec(&spec);
        let mut core = Core::new();
        a.start(&mut core);
        let init = request(&mut core, "initialize")?;
        reply(&mut a, &mut core, &init, agy_init("1.5.14"));
        let auth = request(&mut core, "authenticate")?;
        reply(&mut a, &mut core, &auth, json!({}));
        let new = request(&mut core, "session/new")?;
        reply(&mut a, &mut core, &new, agy_new("s1"));
        let mut sent = Vec::new();
        for (current, next) in [(("gemini-3.8-flash", "high", "default"), "model"), (("gemini-3.8-flash", "low", "default"), "thought_level"), (("gemini-3.8-flash", "low", "auto"), "mode")] {
            let w = written(&mut core);
            assert_eq!(methods(&w), ["session/set_config_option"], "one at a time: {next}");
            let set = w.first().cloned().unwrap_or_default();
            sent.push(set.get("params").cloned().unwrap_or_default());
            reply(&mut a, &mut core, &set, json!({"configOptions": agy_options(current.0, current.1, current.2)}));
        }
        assert_eq!(
            sent,
            [
                json!({"sessionId": "s1", "configId": "model", "value": "gemini-3.8-flash"}),
                json!({"sessionId": "s1", "configId": "thought_level", "value": "low"}),
                json!({"sessionId": "s1", "configId": "mode", "value": "auto"})
            ]
        );
        assert!(written(&mut core).is_empty() && core.state.status == Status::Idle);
        assert_eq!(core.state.mode, "auto");

        let mut a = Acp::from_spec(&super::super::session::Spec { kind: "antigravity".into(), mode: Some("accept-edits".into()), ..Default::default() });
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        assert!(written(&mut core).is_empty(), "accept-edits is agy's default, already current");
        assert_eq!(core.state.mode, "accept-edits", "kiln's own mode");
        a.command(&mut core, Command::SetMode { mode: "plan".into() });
        assert!(written(&mut core).is_empty(), "nothing goes until the next turn starts");
        assert_eq!(core.state.mode, "plan", "what was picked shows");
        message(&mut a, &mut core, "go", SendMode::Queue);
        let plan = written(&mut core);
        assert_eq!(plan.first().and_then(|v| v.get("params")), Some(&json!({"sessionId": "s1", "configId": "mode", "value": "plan"})));
        assert_eq!(methods(&plan), ["session/set_config_option"], "the prompt waits for it");
        reply(&mut a, &mut core, plan.first().unwrap_or(&Value::Null), json!({"configOptions": agy_options("gemini-4-neon", "high", "plan")}));
        assert_eq!(request(&mut core, "session/prompt")?.pointer("/params/prompt/0/text"), Some(&json!("go")));
        Ok(())
    }

    /// agy-t3code A43: what a person picks, in whatever order and during a turn too, is written right before the next
    /// turn's prompt, once each, in upstream's order (ADAPTER:8176-8453, 9563-9589).
    #[test]
    fn agy_t3code_a43_what_is_picked_goes_before_the_next_turns_prompt_in_order() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        let main = turn(&mut a, &mut core, "main")?;
        for c in [Command::SetMode { mode: "auto".into() }, Command::SetEffort { effort: "low".into() }, Command::SetModel { model: "gemini-4-carbon".into(), kind: None }, Command::SetModel { model: "gemini-3.8-flash".into(), kind: None }] {
            a.command(&mut core, c);
        }
        assert!(written(&mut core).is_empty(), "nothing during the turn");
        assert_eq!((core.state.model.as_str(), core.state.effort.as_str(), core.state.mode.as_str()), ("gemini-3.8-flash", "low", "auto"));
        reply(&mut a, &mut core, &main, json!({"stopReason": "end_turn"}));
        assert!(written(&mut core).is_empty(), "nor as it ends, with nothing to send");
        message(&mut a, &mut core, "next", SendMode::Queue);
        let mut sent = Vec::new();
        for now in [("gemini-3.8-flash", "high", "default"), ("gemini-3.8-flash", "low", "default"), ("gemini-3.8-flash", "low", "auto")] {
            let set = request(&mut core, "session/set_config_option")?;
            sent.push((set.pointer("/params/configId").cloned(), set.pointer("/params/value").cloned()));
            reply(&mut a, &mut core, &set, json!({"configOptions": agy_options(now.0, now.1, now.2)}));
        }
        assert_eq!(sent, [("model", "gemini-3.8-flash"), ("thought_level", "low"), ("mode", "auto")].map(|(id, v)| (Some(json!(id)), Some(json!(v)))));
        let next = request(&mut core, "session/prompt")?;
        assert_eq!(next.pointer("/params/prompt/0/text"), Some(&json!("next")));
        reply(&mut a, &mut core, &next, json!({"stopReason": "end_turn"}));
        message(&mut a, &mut core, "again", SendMode::Queue);
        assert_eq!(methods(&written(&mut core)), ["session/prompt"], "written once");
        Ok(())
    }

    /// agy-t3code A43: what a person picked since the last turn is written as agy goes on by itself too, and a steer waits
    /// for it (ADAPTER:9565-9588, 9623-9625, 9971).
    #[test]
    fn agy_t3code_a43_what_is_picked_goes_as_agy_goes_on_by_itself() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        let main = turn(&mut a, &mut core, "main")?;
        reply(&mut a, &mut core, &main, json!({"stopReason": "end_turn"}));
        a.command(&mut core, Command::SetEffort { effort: "low".into() });
        assert!(written(&mut core).is_empty(), "with no turn nothing goes");
        feed(&mut a, &mut core, &[update("s1", json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "One more thing."}}))]);
        let set = request(&mut core, "session/set_config_option")?;
        assert_eq!((set.pointer("/params/configId"), set.pointer("/params/value")), (Some(&json!("thought_level")), Some(&json!("low"))));
        message(&mut a, &mut core, "steer", SendMode::Steer);
        assert!(written(&mut core).is_empty(), "it waits");
        reply(&mut a, &mut core, &set, json!({"configOptions": agy_options("gemini-4-neon", "low", "default")}));
        assert_eq!(methods(&written(&mut core)), ["session/prompt"]);
        Ok(())
    }

    /// agy-t3code A44: agy leaving Plan by itself isn't undone: kiln's mode follows it at the turn's end, and the next
    /// turn writes no mode (ADAPTER:8633-8664).
    #[test]
    fn agy_t3code_a44_a_mode_agy_leaves_by_itself_isnt_put_back() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&super::super::session::Spec { kind: "antigravity".into(), mode: Some("plan".into()), ..Default::default() });
        let mut core = Core::new();
        a.start(&mut core);
        let init = request(&mut core, "initialize")?;
        reply(&mut a, &mut core, &init, agy_init("1.5.14"));
        let auth = request(&mut core, "authenticate")?;
        reply(&mut a, &mut core, &auth, json!({}));
        let new = request(&mut core, "session/new")?;
        reply(&mut a, &mut core, &new, agy_new("s1"));
        let set = request(&mut core, "session/set_config_option")?;
        assert_eq!(set.pointer("/params/value"), Some(&json!("plan")));
        reply(&mut a, &mut core, &set, json!({"configOptions": agy_options("gemini-4-neon", "high", "plan")}));
        let main = turn(&mut a, &mut core, "main")?;
        feed(&mut a, &mut core, &[update("s1", json!({"sessionUpdate": "current_mode_update", "currentModeId": "default"}))]);
        assert_eq!(core.state.mode, "plan", "its turn's");
        reply(&mut a, &mut core, &main, json!({"stopReason": "end_turn"}));
        assert_eq!(core.state.mode, "default");
        message(&mut a, &mut core, "next", SendMode::Queue);
        assert_eq!(methods(&written(&mut core)), ["session/prompt"]);
        Ok(())
    }

    /// agy-t3code A45: a model the account doesn't offer is refused with upstream's words and nothing is sent;
    /// runtime 1.3's id for a listed family goes as it is (ACP:254-326).
    #[test]
    fn agy_t3code_a45_an_unavailable_model_sends_nothing_and_a_legacy_id_goes_as_it_is() -> anyhow::Result<()> {
        for (model, written_as) in [("gemini-removed", None), ("gemini-3.8-flash-high", Some("gemini-3.8-flash-high"))] {
            let mut a = Acp::from_spec(&super::super::session::Spec { kind: "antigravity".into(), model: Some(model.into()), ..Default::default() });
            let mut core = Core::new();
            a.start(&mut core);
            message(&mut a, &mut core, "first", SendMode::Queue);
            let init = request(&mut core, "initialize")?;
            reply(&mut a, &mut core, &init, agy_init("1.5.14"));
            let auth = request(&mut core, "authenticate")?;
            reply(&mut a, &mut core, &auth, json!({}));
            let new = request(&mut core, "session/new")?;
            reply(&mut a, &mut core, &new, agy_new("s1"));
            let w = written(&mut core);
            match written_as {
                None => {
                    assert!(w.is_empty(), "{w:?}");
                    assert!(core.events().any(|e| matches!(&e.body, Body::Notice { text, .. } if text.contains(&format!("Antigravity model '{model}' is unavailable for this Google account")))));
                    assert_eq!(core.state.queue.len(), 1, "the message waits");
                }
                Some(id) => assert_eq!(w.first().and_then(|v| v.pointer("/params/value")), Some(&json!(id))),
            }
        }
        Ok(())
    }

    /// agy-t3code A47: kiln answers by its mode's policy, reads going ahead and the rest asked in Ask, everything
    /// going ahead in Bypass, another session's request cancelled; a person's Deny picks `reject_once`
    /// (ACP:204-220; ADAPTER:7390-7557).
    #[test]
    fn agy_t3code_a47_requests_are_answered_by_kilns_mode() -> anyhow::Result<()> {
        let options = json!([{"optionId": "always", "name": "Allow always", "kind": "allow_always"}, {"optionId": "once", "name": "Allow", "kind": "allow_once"}, {"optionId": "no", "name": "Deny", "kind": "reject_once"}]);
        let ask = |rpc: u64, session: &str, kind: &str| json!({"jsonrpc": "2.0", "id": rpc, "method": "session/request_permission", "params": {"sessionId": session, "toolCall": {"toolCallId": format!("t{rpc}"), "title": "Tool", "kind": kind}, "options": options}});
        let outcome = |w: &[Value], rpc: u64| w.iter().find(|v| v.get("id") == Some(&json!(rpc))).and_then(|v| v.pointer("/result/outcome")).cloned();

        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        feed(&mut a, &mut core, &[ask(7, "s1", "read"), ask(8, "s2", "read"), ask(9, "s1", "execute")]);
        let w = written(&mut core);
        assert_eq!(outcome(&w, 7), Some(json!({"outcome": "selected", "optionId": "once"})), "a read goes ahead");
        assert_eq!(outcome(&w, 8), Some(json!({"outcome": "cancelled"})), "another session's");
        assert_eq!(outcome(&w, 9), None, "a command is asked");
        assert_eq!(core.state.approvals.first().map(|ap| ap.always.len()), Some(1));
        a.command(&mut core, Command::Approve { id: "9".into(), decision: Decision::Deny, message: None, always: None, answers: None, choices: None });
        assert_eq!(outcome(&written(&mut core), 9), Some(json!({"outcome": "selected", "optionId": "no"})));

        let mut a = Acp::from_spec(&super::super::session::Spec { kind: "antigravity".into(), mode: Some(KILN_BYPASS.into()), ..Default::default() });
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        feed(&mut a, &mut core, &[ask(10, "s1", "execute")]);
        assert_eq!(outcome(&written(&mut core), 10), Some(json!({"outcome": "selected", "optionId": "once"})), "Bypass is full access");

        let mut a = Acp::from_spec(&super::super::session::Spec { kind: "antigravity".into(), mode: Some("auto".into()), ..Default::default() });
        let mut core = Core::new();
        a.start(&mut core);
        let init = request(&mut core, "initialize")?;
        reply(&mut a, &mut core, &init, agy_init("1.5.14"));
        let auth = request(&mut core, "authenticate")?;
        reply(&mut a, &mut core, &auth, json!({}));
        let new = request(&mut core, "session/new")?;
        reply(&mut a, &mut core, &new, agy_new("s1"));
        let set = request(&mut core, "session/set_config_option")?;
        reply(&mut a, &mut core, &set, json!({"configOptions": agy_options("gemini-4-neon", "high", "auto")}));
        let own = json!({"jsonrpc": "2.0", "id": 12, "method": "session/request_permission", "params": {"sessionId": "s1", "toolCall": {"toolCallId": "t12", "title": "Run mcp_kiln_code_run", "kind": "execute"}, "options": options}});
        feed(&mut a, &mut core, &[ask(11, "s1", "read"), own]);
        let w = written(&mut core);
        assert_eq!(outcome(&w, 11), None, "agy's Auto asks about reads too");
        assert_eq!(outcome(&w, 12), Some(json!({"outcome": "selected", "optionId": "once"})), "kiln's own tool goes ahead");
        Ok(())
    }

    /// agy-t3code A47: agy's own question, an `interaction_` call, goes back as the chosen option's id
    /// (PROTO:138-185; apps/server/src/provider/acp/AntigravityProtocol.test.ts:79-91, 192-205).
    #[test]
    fn agy_t3code_a47_its_questions_go_back_as_option_ids() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 5, "method": "session/request_permission", "params": {"sessionId": "s1", "toolCall": {"toolCallId": "interaction_9960062f", "status": "pending", "title": "Which result label should be used for the verification?", "rawInput": {}}, "options": [{"optionId": "1", "name": "Verified", "kind": "allow_once"}, {"optionId": "2", "name": "Needs review", "kind": "allow_once"}]}})]);
        let asked = core.state.approvals.first().cloned().ok_or_else(|| anyhow::anyhow!("no question"))?;
        assert_eq!(asked.questions.first().map(|q| q.options.iter().map(|o| o.label.clone()).collect::<Vec<_>>()), Some(vec!["Verified".to_owned(), "Needs review".to_owned()]));
        let choice = ChoiceAnswer { question: asked.title.clone(), id: Some("interaction_9960062f".into()), selected: vec!["Needs review".into()], ..ChoiceAnswer::default() };
        a.command(&mut core, approve("5", Decision::Allow, None, Some(vec![choice])));
        let w = written(&mut core);
        assert_eq!(w.first().and_then(|v| v.pointer("/result/outcome")), Some(&json!({"outcome": "selected", "optionId": "2"})));
        Ok(())
    }

    /// agy-t3code A48: `fs/read_text_file` is read off the event loop, confined to the turn's folder and kiln's
    /// attachments folder, and its answer goes back under its request's id (CLIENTFILES:15-111).
    #[test]
    fn agy_t3code_a48_file_reads_go_off_the_loop_and_back() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let work = dir.path().join("work");
        let attachments = dir.path().join("attachments");
        std::fs::create_dir_all(&work)?;
        std::fs::create_dir_all(&attachments)?;
        std::fs::write(work.join("notes.txt"), "one\ntwo\nthree")?;
        std::fs::write(dir.path().join("secret.txt"), "no")?;
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        core.state.cwd = work.to_string_lossy().into_owned();
        let notes = work.join("notes.txt").to_string_lossy().into_owned();
        // A subagent's call for it, which agy announces and never completes (PROTO:319-377).
        feed(&mut a, &mut core, &[update("s1", json!({"sessionUpdate": "tool_call", "toolCallId": "call_view", "title": "Running client_view_file", "kind": "read", "status": "in_progress", "locations": [{"path": notes}]}))]);
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 21, "method": "fs/read_text_file", "params": {"sessionId": "s1", "path": notes, "line": 2, "limit": 1}})]);
        assert!(written(&mut core).is_empty(), "nothing read on the event loop");
        let (job, read) = core.effects.iter().find_map(|e| match e {
            Effect::AgyFiles { job, work } => Some((job.clone(), work.clone())),
            _ => None,
        }).ok_or_else(|| anyhow::anyhow!("no file work"))?;
        let output = read.run(&attachments);
        a.run_done(&mut core, &job, Some(0), &output);
        assert_eq!(written(&mut core).first(), Some(&json!({"jsonrpc": "2.0", "id": 21, "result": {"content": "two"}})));
        let shown = core.get("call_view").and_then(|e| match &e.body {
            Body::Tool(t) => Some(t.status),
            _ => None,
        });
        assert_eq!(shown, Some(ToolStatus::Done), "kiln served it");
        let outside = AgyWork::Read { params: json!({"sessionId": "s1", "path": dir.path().join("secret.txt").to_string_lossy()}), cwd: work.to_string_lossy().into_owned() };
        let refused: Value = serde_json::from_str(&outside.run(&attachments))?;
        assert_eq!(refused.pointer("/error/code"), Some(&json!(-32602)));
        let odd = AgyWork::Read { params: json!({"sessionId": "s1", "path": notes, "line": -1}), cwd: work.to_string_lossy().into_owned() };
        assert_eq!(serde_json::from_str::<Value>(&odd.run(&attachments))?.get("error"), Some(&json!({"code": -32603, "message": "Internal error"})));
        Ok(())
    }

    /// agy-t3code A49: file writes, terminals, Cursor's requests and anything unknown get `-32601`
    /// (CLIENT:869-893; packages/effect-acp/src/errors.ts:379-384).
    #[test]
    fn agy_t3code_a49_every_other_request_gets_method_not_found() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        for (rpc, method) in ["fs/write_text_file", "terminal/create", "cursor/ask_question", "x/unknown"].into_iter().enumerate() {
            feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": rpc, "method": method, "params": {"sessionId": "s1"}})]);
            assert_eq!(written(&mut core), [json!({"jsonrpc": "2.0", "id": rpc, "error": {"code": -32601, "message": format!("Method not found: {method}")}})]);
        }
        assert!(core.state.approvals.is_empty());
        Ok(())
    }

    /// agy-t3code A50: a URL elicitation is refused or declined by how it came, and a form's answers go back typed
    /// (CLIENT:956-1006; ADAPTER:7576-7700).
    #[test]
    fn agy_t3code_a50_urls_are_refused_and_forms_asked() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        let url = json!({"mode": "url", "url": "https://example.com", "elicitationId": "e1", "message": "Open it"});
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 31, "method": "elicitation/create", "params": url}), json!({"jsonrpc": "2.0", "id": 32, "method": "session/elicitation", "params": url})]);
        let w = written(&mut core);
        assert_eq!(w.first().and_then(|v| v.get("error")), Some(&json!({"code": -32602, "message": "Elicitation mode 'url' was not advertised by the client."})));
        assert_eq!(w.get(1).and_then(|v| v.get("result")), Some(&json!({"action": {"action": "decline"}})));
        let form = json!({"mode": "form", "message": "Pick one", "requestedSchema": {"type": "object", "properties": {"answer": {"type": "string", "enum": ["a", "b"]}}, "required": ["answer"]}});
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 33, "method": "elicitation/create", "params": form})]);
        let asked = core.state.approvals.first().cloned().ok_or_else(|| anyhow::anyhow!("no form"))?;
        assert_eq!(asked.questions.first().map(|q| q.id.as_str()), Some("answer"));
        let choice = ChoiceAnswer { question: "Pick one".into(), id: Some("answer".into()), selected: vec!["b".into()], ..ChoiceAnswer::default() };
        a.command(&mut core, approve("33", Decision::Allow, None, Some(vec![choice])));
        assert_eq!(written(&mut core).first().and_then(|v| v.get("result")), Some(&json!({"action": "accept", "content": {"answer": "b"}})));
        Ok(())
    }

    /// agy-t3code A10, A60: a sign-in link on stdout or stderr ends a session no sign-in takes, as does a line that
    /// isn't JSON; a blank line is passed over (AUTHSUP:646-748; packages/effect-acp/src/protocol.ts:193-230).
    #[test]
    fn agy_t3code_a10_a60_sign_in_lines_and_garbage_end_the_session() -> anyhow::Result<()> {
        let url = "https://accounts.google.com/o/oauth2/v2/auth?response_type=code&client_id=c&redirect_uri=http%3A%2F%2F127.0.0.1%3A46353%2F&state=s";
        for (stdout, stderr, words, force) in [
            (Some(format!("{}{url}\n", link::STDOUT_PREFIX)), None, wire::SIGN_IN_REQUIRED, false),
            (Some("this is not JSON\n".to_owned()), None, "Antigravity sent a line that isn't JSON-RPC.", false),
            (None, Some(format!("{}{}\n", link::BROWSER_MARKER, json!(url))), wire::SIGN_IN_REQUIRED, true),
        ] {
            let mut a = Acp::from_spec(&agy_spec());
            let mut core = Core::new();
            agy_opened(&mut a, &mut core)?;
            core.effects.clear();
            a.line(&mut core, " \r\n");
            assert!(core.effects.is_empty() && core.state.exit.is_none(), "a blank line");
            if let Some(line) = stdout {
                a.line(&mut core, &line);
            }
            if let Some(text) = stderr {
                a.stderr(&mut core, &text);
            }
            assert_eq!((stopped(&core), exit_words(&core)), (Some(force), words.to_owned()));
        }
        Ok(())
    }

    /// agy-t3code A37: from agy 1.5.0 a message sent now steers the turn as a second prompt and never cancels it;
    /// where its version can't be read it waits (ACP:76-84; AntigravityAdapterV2.test.ts:2104-2108).
    #[test]
    fn agy_t3code_a37_a_message_sent_now_steers_and_never_cancels() -> anyhow::Result<()> {
        for (version, steers) in [("1.5.14", true), ("dev-build", false)] {
            let mut a = Acp::from_spec(&agy_spec());
            let mut core = Core::new();
            a.start(&mut core);
            let init = request(&mut core, "initialize")?;
            reply(&mut a, &mut core, &init, agy_init(version));
            let auth = request(&mut core, "authenticate")?;
            reply(&mut a, &mut core, &auth, json!({}));
            let new = request(&mut core, "session/new")?;
            reply(&mut a, &mut core, &new, agy_new("s1"));
            turn(&mut a, &mut core, "main")?;
            message(&mut a, &mut core, "now", SendMode::Now);
            let w = written(&mut core);
            assert!(!methods(&w).iter().any(|m| m == "session/cancel"), "{version}: a new message never cancels");
            assert_eq!(methods(&w) == ["session/prompt"], steers, "{version}");
            assert_eq!(core.state.queue.len(), usize::from(!steers), "{version}");
        }
        Ok(())
    }

    /// agy-t3code A37: a prompt agy turns away as busy goes again, its turn going on (ADAPTER:153-215).
    #[test]
    fn agy_t3code_a37_a_prompt_turned_away_as_busy_goes_again() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        let prompt = turn(&mut a, &mut core, "main")?;
        refuse(&mut a, &mut core, &prompt, -32603, "Agent is already processing a prompt");
        assert_eq!((core.state.status, core.state.delivery.get("main")), (Status::Running, Some(&Delivery::Started)));
        let busy = a.agy.flights.due(i64::MAX).ok_or_else(|| anyhow::anyhow!("it doesn't go again"))?;
        a.agy.flights.away(busy, 0);
        a.tick(&mut core);
        let again = request(&mut core, "session/prompt")?;
        assert_eq!(again.get("params"), prompt.get("params"));
        reply(&mut a, &mut core, &again, json!({"stopReason": "end_turn"}));
        assert_eq!(core.state.delivery.get("main"), Some(&Delivery::Completed));
        Ok(())
    }

    /// agy-t3code A38: Stop answers what waits on a person `cancelled`, then sends `session/cancel`, and stops agy by
    /// force when its prompt doesn't end in time (RT:2590-2661; ADAPTER:10737-10776). With no turn it sends nothing
    /// (ADAPTER:10614-10683).
    #[test]
    fn agy_t3code_a38_stop_cancels_a_turn_and_a_stuck_prompt_is_stopped() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        a.command(&mut core, Command::Interrupt);
        assert!(written(&mut core).is_empty(), "no turn, nothing to cancel");
        turn(&mut a, &mut core, "main")?;
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 40, "method": "session/request_permission", "params": {"sessionId": "s1", "toolCall": {"toolCallId": "t40", "kind": "execute", "title": "Run"}, "options": [{"optionId": "y", "kind": "allow_once"}]}})]);
        a.command(&mut core, Command::Interrupt);
        assert_eq!(written(&mut core), [json!({"jsonrpc": "2.0", "id": 40, "result": {"outcome": {"outcome": "cancelled"}}}), json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": "s1"}})]);
        a.command(&mut core, Command::Interrupt);
        assert!(written(&mut core).is_empty(), "one cancel is under way");
        assert!(a.agy.cancel_by.is_some() && a.due().is_some());
        a.agy.cancel_by = Some(0);
        a.tick(&mut core);
        assert_eq!((stopped(&core), a.rests()), (Some(true), Some(Rest::Message)));
        assert!(core.events().any(|e| matches!(&e.body, Body::Notice { text, .. } if text == wire::CANCEL_FAILED)));
        a.exited(&mut core, Some(137), None);
        assert_eq!((a.rests(), exit_words(&core)), (Some(Rest::Message), wire::CANCEL_FAILED.to_owned()), "its next message starts it again");
        Ok(())
    }

    /// agy-t3code A38: after Stop, until the next prompt, what agy asks is cancelled (ADAPTER:5687-5692, 6656-6658,
    /// 7436-7442).
    #[test]
    fn agy_t3code_a38_after_stop_agys_requests_are_cancelled_until_the_next_prompt() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        let main = turn(&mut a, &mut core, "main")?;
        a.command(&mut core, Command::Interrupt);
        assert_eq!(methods(&written(&mut core)), ["session/cancel"]);
        let ask = |rpc: u64| json!({"jsonrpc": "2.0", "id": rpc, "method": "session/request_permission", "params": {"sessionId": "s1", "toolCall": {"toolCallId": format!("t{rpc}"), "kind": "read", "title": "Read"}, "options": [{"optionId": "y", "kind": "allow_once"}]}});
        let form = json!({"jsonrpc": "2.0", "id": 51, "method": "elicitation/create", "params": {"mode": "form", "message": "Pick", "requestedSchema": {"type": "object", "properties": {"answer": {"type": "string"}}}}});
        feed(&mut a, &mut core, &[ask(50), form]);
        assert_eq!(written(&mut core).iter().map(|v| v.get("result").cloned()).collect::<Vec<_>>(), [Some(json!({"outcome": {"outcome": "cancelled"}})), Some(json!({"action": "cancel"}))]);
        reply(&mut a, &mut core, &main, json!({"stopReason": "cancelled"}));
        feed(&mut a, &mut core, &[ask(52), update("s1", json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "late"}}))]);
        assert_eq!(written(&mut core).first().and_then(|v| v.pointer("/result/outcome/outcome")), Some(&json!("cancelled")));
        assert_eq!(core.state.status, Status::Idle, "nor does its late output open a turn");
        turn(&mut a, &mut core, "next")?;
        feed(&mut a, &mut core, &[ask(53)]);
        assert_eq!(written(&mut core).first().and_then(|v| v.pointer("/result/outcome/optionId")), Some(&json!("y")), "a new turn's read goes ahead");
        Ok(())
    }

    /// The last file work asked for, taken.
    fn work(core: &mut Core) -> anyhow::Result<(String, AgyWork)> {
        let at = core.effects.iter().rposition(|e| matches!(e, Effect::AgyFiles { .. })).ok_or_else(|| anyhow::anyhow!("no file work"))?;
        match core.effects.remove(at) {
            Effect::AgyFiles { job, work } => Ok((job, work)),
            other => anyhow::bail!("{other:?}"),
        }
    }

    /// agy-t3code A38: Stop while a turn's first message waits on its files: it goes, then the cancel, and it's given up
    /// where they aren't read in 15 s (ADAPTER:9951-9955, 10513). A steer waiting on its files goes back to the queue, and
    /// the cancel goes at once (ADAPTER:9971-9983).
    #[test]
    fn agy_t3code_a38_stop_while_attachments_are_read() -> anyhow::Result<()> {
        let file = || vec![super::super::model::Attachment { name: "a.png".into(), mime: "image/png".into(), data_base64: String::new(), file_id: None, path: Some("/at/a.png".into()) }];
        let send = |a: &mut Acp, core: &mut Core, id: &str, mode| a.command(core, Command::Send { id: id.into(), text: "Look.".into(), mode, attachments: file(), overrides: None, reply_to: None, task: None });
        for late in [false, true] {
            let mut a = Acp::from_spec(&agy_spec());
            let mut core = Core::new();
            agy_opened(&mut a, &mut core)?;
            send(&mut a, &mut core, "look", SendMode::Queue);
            let (job, _) = work(&mut core)?;
            assert_eq!(core.state.queue.len(), 1, "kiln's queue keeps it until it goes");
            a.command(&mut core, Command::Interrupt);
            assert!(written(&mut core).is_empty());
            if late {
                a.agy.stop_by = Some(0);
                a.tick(&mut core);
                a.run_done(&mut core, &job, Some(0), &json!({"blocks": []}).to_string());
                assert!(written(&mut core).is_empty(), "nothing goes of one given up");
                assert_eq!((core.state.delivery.get("look"), core.state.queue.len(), core.state.status), (Some(&Delivery::Cancelled), 0, Status::Idle));
            } else {
                a.run_done(&mut core, &job, Some(0), &json!({"blocks": []}).to_string());
                assert_eq!(methods(&written(&mut core)), ["session/prompt", "session/cancel"]);
            }
        }
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        turn(&mut a, &mut core, "main")?;
        send(&mut a, &mut core, "steer", SendMode::Steer);
        let (job, _) = work(&mut core)?;
        a.command(&mut core, Command::Interrupt);
        assert_eq!(methods(&written(&mut core)), ["session/cancel"]);
        a.run_done(&mut core, &job, Some(0), &json!({"blocks": []}).to_string());
        assert!(written(&mut core).is_empty());
        assert_eq!(core.state.queue.iter().map(|q| q.id.as_str()).collect::<Vec<_>>(), ["steer"]);
        Ok(())
    }

    /// agy-t3code A37: a slash command waits for the running turn's end, and a `/compact` turn takes no steers
    /// (apps/server/src/orchestration-v2/CommandPolicy.ts:117-136).
    #[test]
    fn agy_t3code_a37_a_slash_command_waits_for_the_turns_end() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        feed(&mut a, &mut core, &[update("s1", json!({"sessionUpdate": "available_commands_update", "availableCommands": [{"name": "compact", "description": "c"}]}))]);
        let main = turn(&mut a, &mut core, "main")?;
        message(&mut a, &mut core, "/context all", SendMode::Now);
        assert!(written(&mut core).is_empty());
        message(&mut a, &mut core, "/src/a.ts fails", SendMode::Now);
        let path = request(&mut core, "session/prompt")?;
        reply(&mut a, &mut core, &main, json!({"stopReason": "end_turn"}));
        reply(&mut a, &mut core, &path, json!({"stopReason": "end_turn"}));
        let context = request(&mut core, "session/prompt")?;
        assert_eq!(context.pointer("/params/prompt"), Some(&json!([{"type": "text", "text": "/context all"}])));
        reply(&mut a, &mut core, &context, json!({"stopReason": "end_turn"}));
        let compact = turn(&mut a, &mut core, "/compact")?;
        message(&mut a, &mut core, "steer", SendMode::Steer);
        assert!(written(&mut core).is_empty(), "a compaction takes no steer");
        reply(&mut a, &mut core, &compact, json!({"stopReason": "end_turn"}));
        assert_eq!(request(&mut core, "session/prompt")?.pointer("/params/prompt/0/text"), Some(&json!("steer")));
        Ok(())
    }

    /// agy-t3code A37: a prompt agy turned away as busy isn't sent again once a steer went after it (ADAPTER:195-215).
    #[test]
    fn agy_t3code_a37_a_prompt_turned_away_gives_way_to_a_newer_one() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        let main = turn(&mut a, &mut core, "main")?;
        refuse(&mut a, &mut core, &main, -32603, "Agent is already processing a prompt");
        message(&mut a, &mut core, "steer", SendMode::Steer);
        let steer = request(&mut core, "session/prompt")?;
        assert_eq!(a.agy.flights.due(i64::MAX), None);
        a.tick(&mut core);
        assert!(written(&mut core).is_empty());
        assert_eq!(core.state.delivery.get("main"), Some(&Delivery::Cancelled));
        reply(&mut a, &mut core, &steer, json!({"stopReason": "end_turn"}));
        assert_eq!((core.state.status, core.state.usage.turns), (Status::Idle, 1));
        Ok(())
    }

    /// agy-t3code A62, A63: a turn's own text goes trimmed, so that agy reads its command, and a steer's as it is
    /// (ADAPTER:9176, 10024-10031).
    #[test]
    fn agy_t3code_a62_a_turns_own_text_goes_trimmed_and_a_steers_as_it_is() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        let prompt = turn(&mut a, &mut core, "  /goal ship it")?;
        assert_eq!(prompt.pointer("/params/prompt"), Some(&json!([{"type": "text", "text": "/goal ship it"}])));
        message(&mut a, &mut core, "  and fast", SendMode::Steer);
        assert_eq!(request(&mut core, "session/prompt")?.pointer("/params/prompt"), Some(&json!([{"type": "text", "text": "  and fast"}])));
        Ok(())
    }

    /// agy-t3code A47: a picked choice goes back as its own option's id, whatever another's id or label (PROTO:151-185).
    #[test]
    fn agy_t3code_a47_a_picked_choice_is_its_own_option() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        let options = json!([{"optionId": "2", "name": "Same", "kind": "allow_once"}, {"optionId": "x", "name": "2", "kind": "allow_once"}, {"optionId": "y", "name": "Same", "kind": "allow_once"}]);
        for (rpc, label, id) in [(5, "2", "x"), (6, "Same (2)", "2"), (7, "Same (y)", "y")] {
            feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": rpc, "method": "session/request_permission", "params": {"sessionId": "s1", "toolCall": {"toolCallId": format!("interaction_{rpc}"), "status": "pending", "title": "Which?"}, "options": options}})]);
            let shown = core.state.approvals.first().and_then(|ap| ap.questions.first()).map(|q| q.options.iter().map(|o| o.label.clone()).collect::<Vec<_>>());
            assert_eq!(shown, Some(vec!["Same (2)".into(), "2".into(), "Same (y)".into()]));
            let choice = ChoiceAnswer { question: "Which?".into(), selected: vec![label.into()], ..ChoiceAnswer::default() };
            a.command(&mut core, approve(&rpc.to_string(), Decision::Allow, None, Some(vec![choice])));
            assert_eq!(written(&mut core).first().and_then(|v| v.pointer("/result/outcome/optionId")), Some(&json!(id)), "{label}");
        }
        Ok(())
    }

    /// A command agy awaits, as it reports it.
    fn runs(status: &str) -> Value {
        update("s1", json!({"sessionUpdate": "tool_call", "toolCallId": "call_fetch", "kind": "execute", "title": "node fetch.mjs", "status": status, "rawInput": {"CommandLine": "node fetch.mjs", "WaitMsBeforeAsync": 10000}}))
    }

    /// Time passes for agy's turn, far past everything due.
    fn later(a: &mut Acp, core: &mut Core, ms: i64) {
        let acts = a.agy.turn.tick(Core::now() + ms);
        a.agy_acts(core, acts);
        a.settle(core);
    }

    /// agy-t3code A39, A38: a command agy awaits holds its turn past its prompt. A message then goes into it, Stop sends
    /// `session/cancel` and ends it (ADAPTER:4339-4375, 10737-10776; AntigravityAdapterV2.test.ts:2104-2131), and one that
    /// ends by itself ends with agy's reply.
    #[test]
    fn agy_t3code_a39_a_command_agy_awaits_holds_its_turn() -> anyhow::Result<()> {
        let held = |a: &mut Acp, core: &mut Core| -> anyhow::Result<()> {
            agy_opened(a, core)?;
            let main = turn(a, core, "main")?;
            feed(a, core, &[runs("in_progress")]);
            reply(a, core, &main, json!({"stopReason": "end_turn"}));
            anyhow::ensure!((core.state.status, core.state.usage.turns) == (Status::Running, 0), "not held");
            anyhow::ensure!(core.state.delivery.get("main") == Some(&Delivery::Completed));
            Ok(())
        };
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        held(&mut a, &mut core)?;
        a.command(&mut core, Command::Interrupt);
        assert_eq!(written(&mut core), [json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": "s1"}})]);
        assert_eq!((core.state.status, core.state.usage.turns, core.state.last_turn.as_ref().map(|t| t.how.as_str())), (Status::Idle, 1, Some("stopped")));

        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        held(&mut a, &mut core)?;
        feed(&mut a, &mut core, &[update("s1", json!({"sessionUpdate": "tool_call_update", "toolCallId": "call_fetch", "status": "completed"})), update("s1", json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Done."}})), update("s1", json!({"sessionUpdate": "usage_update", "used": 1, "size": 2}))]);
        assert_eq!(core.state.status, Status::Running);
        later(&mut a, &mut core, 3_000);
        assert_eq!((core.state.status, core.state.last_turn.as_ref().map(|t| t.how.as_str())), (Status::Idle, Some("done")));
        assert!(written(&mut core).is_empty());

        // A message waiting for the prompt goes into the held turn, but for a slash command, which waits for its end.
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        held(&mut a, &mut core)?;
        message(&mut a, &mut core, "also", SendMode::Queue);
        let also = request(&mut core, "session/prompt")?;
        reply(&mut a, &mut core, &also, json!({"stopReason": "end_turn"}));
        message(&mut a, &mut core, "/context", SendMode::Queue);
        assert!(written(&mut core).is_empty());
        later(&mut a, &mut core, 40 * 60_000);
        assert_eq!(request(&mut core, "session/prompt")?.pointer("/params/prompt/0/text"), Some(&json!("/context")), "a silent command holds it 30 minutes");
        Ok(())
    }

    /// agy-t3code A39: agy going on by itself opens a turn with no prompt, which Stop cancels (ADAPTER:5446-5562,
    /// 9807-9878); a daemon's command holds none.
    #[test]
    fn agy_t3code_a39_agy_going_on_by_itself_is_a_turn() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        let main = turn(&mut a, &mut core, "main")?;
        feed(&mut a, &mut core, &[update("s1", json!({"sessionUpdate": "tool_call", "toolCallId": "d", "kind": "execute", "title": "npm run dev", "status": "in_progress", "rawInput": {"CommandLine": "npm run dev", "IsDaemon": true}}))]);
        reply(&mut a, &mut core, &main, json!({"stopReason": "end_turn"}));
        assert_eq!(core.state.status, Status::Idle, "a daemon holds nothing");
        feed(&mut a, &mut core, &[update("s1", json!({"sessionUpdate": "tool_call_update", "toolCallId": "d", "status": "failed"}))]);
        assert_eq!(core.state.status, Status::Running, "its end wakes agy");
        a.command(&mut core, Command::Interrupt);
        assert_eq!(methods(&written(&mut core)), ["session/cancel"]);
        assert_eq!(core.state.status, Status::Idle);
        Ok(())
    }

    /// agy-t3code A22-A25: a start that fails ends agy's process, its words kept past the process's end, and a sign-in
    /// starts it again (ADAPTER:7819-7834, 8078-8096).
    #[test]
    fn agy_t3code_a25_a_failed_start_ends_its_process_and_a_sign_in_starts_it_again() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        a.start(&mut core);
        let init = request(&mut core, "initialize")?;
        reply(&mut a, &mut core, &init, agy_init("1.5.14"));
        let auth = request(&mut core, "authenticate")?;
        refuse(&mut a, &mut core, &auth, -32000, "Authentication required");
        assert_eq!((stopped(&core), a.rests(), a.reloads()), (Some(false), Some(Rest::Person), false));
        a.exited(&mut core, Some(143), Some("Terminated".into()));
        assert_eq!((exit_words(&core), a.rests()), (wire::SIGN_IN_REQUIRED.to_owned(), Some(Rest::Person)));
        core.effects.clear();
        a.command(&mut core, Command::Control { id: "account".into(), value: None });
        assert!(core.effects.iter().any(|e| matches!(e, Effect::Restart { resume_at: None })), "its next start signs in");
        Ok(())
    }

    /// agy-t3code A33: its next process loads its session, but after a sign-in, which resumes it (ADAPTER:8075-8077,
    /// 8120-8146).
    #[test]
    fn agy_t3code_a33_a_process_that_ends_is_reloaded_but_for_a_sign_in() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        assert!(!a.reloads(), "nothing opened yet");
        agy_opened(&mut a, &mut core)?;
        assert!(a.reloads());
        a.command(&mut core, Command::Control { id: "account".into(), value: None });
        assert!(!a.reloads());
        message(&mut a, &mut core, "waits", SendMode::Queue);
        assert!(written(&mut core).is_empty(), "nothing goes to a process that starts again");
        Ok(())
    }

    /// An Antigravity session whose records kiln reads, its first prompt sent and answered `stop`: how its records are
    /// asked for.
    fn recorded(a: &mut Acp, core: &mut Core, stop: &str) -> anyhow::Result<String> {
        a.offer_profile(Some("/p".into()));
        agy_opened(a, core)?;
        message(a, core, "main", SendMode::Queue);
        anyhow::ensure!(written(core).is_empty(), "agy's record is read first");
        let (job, read) = work(core)?;
        anyhow::ensure!(matches!(&read, AgyWork::Prompt { record: Some((p, s)), .. } if p == "/p" && s == "s1"), "{read:?}");
        a.run_done(core, &job, Some(0), &json!({"blocks": [], "watch": {"log": null}}).to_string());
        let main = request(core, "session/prompt")?;
        anyhow::ensure!(main.pointer("/params/prompt") == Some(&json!([{"type": "text", "text": "main"}])), "{main}");
        reply(a, core, &main, json!({"stopReason": stop}));
        anyhow::ensure!(core.state.status == Status::Running, "it ended before its records were read");
        let (job, read) = work(core)?;
        anyhow::ensure!(matches!(&read, AgyWork::Records { outcome, .. } if outcome.is_some() == (stop != "cancelled")), "{read:?}");
        Ok(job)
    }

    fn failed(class: &str, code: &str, resume: Option<&str>, broken: bool) -> String {
        json!({"failure": {"class": class, "message": "It failed.", "code": code, "retryable": true, "reset_at": null, "broken": broken, "resume_with": resume}, "looked": {"asked": [], "at_work": [], "pending": false}}).to_string()
    }

    /// agy-t3code A40: agy's record is read before a prompt and after its answer. A usage limit pauses the session, and
    /// any failure there starts agy again before the next message (ADAPTER:9366-9434).
    #[test]
    fn agy_t3code_a40_a_failure_agys_answer_hides_pauses_or_restarts() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        let job = recorded(&mut a, &mut core, "end_turn")?;
        a.run_done(&mut core, &job, Some(0), &failed("UsageLimit", "RESOURCE_EXHAUSTED", None, false));
        assert_eq!(core.state.pause.as_ref().map(|p| (p.reason.as_str(), p.said.as_str(), p.cut.is_some())), Some((super::super::pause::LIMIT, "It failed.", true)));
        assert_eq!((core.state.status, core.state.last_turn.as_ref().map(|t| t.how.as_str())), (Status::Idle, Some("limit")));

        for (broken, says) in [(false, false), (true, true)] {
            let mut a = Acp::from_spec(&agy_spec());
            let mut core = Core::new();
            let job = recorded(&mut a, &mut core, "end_turn")?;
            a.run_done(&mut core, &job, Some(0), &failed("Provider", "INVALID_ARGUMENT", None, broken));
            assert_eq!(core.state.last_turn.as_ref().map(|t| (t.how.as_str(), t.why.as_deref())), Some(("cut", Some("INVALID_ARGUMENT"))));
            core.effects.clear();
            message(&mut a, &mut core, "next", SendMode::Queue);
            assert!(written(&mut core).is_empty(), "nothing goes before agy starts again");
            assert!(core.effects.iter().any(|e| matches!(e, Effect::Restart { resume_at: None })) && core.state.queue.len() == 1);
            assert_eq!(a.fresh(), says, "a saved conversation that can't go on starts a session of its own");
        }
        // A turn that ended well ends once its records say so.
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        let job = recorded(&mut a, &mut core, "end_turn")?;
        a.run_done(&mut core, &job, Some(0), &json!({"failure": null, "looked": {"asked": [], "at_work": [], "pending": false}}).to_string());
        assert_eq!((core.state.status, core.state.last_turn.as_ref().map(|t| t.how.as_str())), (Status::Idle, Some("done")));
        Ok(())
    }

    /// agy-t3code A40: a 404 after the model answered is gone on from once, with "continue" as a steer; a second fails
    /// the turn (ADAPTER:9373-9412). A typed `refusal` is a usage limit with no record to read (OUTCOME:131-153).
    #[test]
    fn agy_t3code_a40_a_passing_error_is_gone_on_from_once() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        let job = recorded(&mut a, &mut core, "end_turn")?;
        a.run_done(&mut core, &job, Some(0), &failed("Provider", "NOT_FOUND", Some("continue"), false));
        assert!(written(&mut core).is_empty(), "agy's record is read before it goes");
        let (go_on, _) = work(&mut core)?;
        a.run_done(&mut core, &go_on, Some(0), &json!({"blocks": [], "watch": {"log": null}}).to_string());
        let steer = request(&mut core, "session/prompt")?;
        assert_eq!(steer.get("params"), Some(&json!({"sessionId": "s1", "prompt": [{"type": "text", "text": "continue"}]})));
        assert_eq!(core.state.status, Status::Running, "in the same turn");
        reply(&mut a, &mut core, &steer, json!({"stopReason": "end_turn"}));
        let (job, _) = work(&mut core)?;
        a.run_done(&mut core, &job, Some(0), &failed("Provider", "NOT_FOUND", Some("continue"), false));
        assert_eq!((core.state.status, core.state.last_turn.as_ref().map(|t| t.how.as_str())), (Status::Idle, Some("cut")));
        assert!(a.agy.restart && written(&mut core).is_empty(), "once a turn");

        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        let main = turn(&mut a, &mut core, "main")?;
        reply(&mut a, &mut core, &main, json!({"stopReason": "refusal"}));
        assert_eq!(core.state.pause.as_ref().map(|p| p.said.as_str()), Some("You have reached your Antigravity quota for this period."));
        Ok(())
    }

    /// agy-t3code A40, A65: agy's own log is read on its machine, read-only, the steps the prompt added alone
    /// (OUTCOME:199-274).
    #[test]
    fn agy_t3code_a40_the_log_on_this_machine_says_how_the_prompt_ended() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let conversations = dir.path().join("antigravity-acp/conversations");
        std::fs::create_dir_all(&conversations)?;
        let profile = dir.path().to_string_lossy().into_owned();
        let db = conversations.join("s1.db");
        let step = |kind: i64, payload: &str| -> anyhow::Result<()> {
            let conn = rusqlite::Connection::open(&db)?;
            conn.execute("CREATE TABLE IF NOT EXISTS steps (idx INTEGER PRIMARY KEY, step_type INTEGER, step_payload BLOB)", [])?;
            conn.execute("INSERT INTO steps (step_type, step_payload) VALUES (?1, ?2)", rusqlite::params![kind, payload.as_bytes()])?;
            Ok(())
        };
        let run = |work: AgyWork| -> anyhow::Result<Value> { Ok(serde_json::from_str(&work.run(dir.path()))?) };
        let before = || run(AgyWork::Prompt { text: "x".into(), attachments: Vec::new(), agent: wire::Agent::default(), record: Some((profile.clone(), "s1".into())) });
        let after = |watch: Value| -> anyhow::Result<Value> {
            let outcome = Some(Outcome { watch: serde_json::from_value(watch)?, stop: "end_turn".into(), silent: false });
            run(AgyWork::Records { profile: profile.clone(), session: "s1".into(), calls: Vec::new(), outcome })
        };
        let error = "agent executor error: Error 429, Message: Quota exhausted., Status: RESOURCE_EXHAUSTED, Details: [reason:QUOTA_EXHAUSTED]";
        step(17, error)?;
        let watch = before()?.get("watch").cloned().unwrap_or_default();
        step(14, "Run it.")?;
        step(15, "FIXTURE_OK")?;
        assert_eq!(after(watch)?.get("failure"), Some(&Value::Null), "an earlier turn's error isn't this one's");
        let watch = before()?.get("watch").cloned().unwrap_or_default();
        step(17, error)?;
        let said = after(watch.clone())?;
        assert_eq!((said.pointer("/failure/class"), said.pointer("/failure/code")), (Some(&json!("UsageLimit")), Some(&json!("RESOURCE_EXHAUSTED"))));
        // Another file in its place isn't this session's log.
        std::fs::rename(&db, conversations.join("old.db"))?;
        step(17, error)?;
        assert_eq!(after(watch)?.get("failure"), Some(&Value::Null));
        Ok(())
    }

    /// agy-t3code A67: a subagent agy's records show at work holds the turn until they show it done
    /// (ADAPTER:4339-4408).
    #[test]
    fn agy_t3code_a67_a_subagent_at_work_holds_its_turn() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        a.offer_profile(Some("/p".into()));
        agy_opened(&mut a, &mut core)?;
        message(&mut a, &mut core, "main", SendMode::Queue);
        let (job, _) = work(&mut core)?;
        a.run_done(&mut core, &job, Some(0), &json!({"blocks": [], "watch": {"log": null}}).to_string());
        let main = request(&mut core, "session/prompt")?;
        feed(&mut a, &mut core, &[update("s1", json!({"sessionUpdate": "tool_call", "toolCallId": "call_research", "kind": "other", "title": "Run invoke_subagent", "status": "completed", "rawInput": {"Role": "Researcher", "Prompt": "Find it"}}))]);
        reply(&mut a, &mut core, &main, json!({"stopReason": "end_turn"}));
        let (job, read) = work(&mut core)?;
        assert!(matches!(&read, AgyWork::Records { calls, .. } if *calls == ["call_research"]), "{read:?}");
        let says = |at_work: &[&str]| json!({"failure": null, "looked": {"asked": ["call_research"], "at_work": at_work, "pending": false}}).to_string();
        a.run_done(&mut core, &job, Some(0), &says(&["call_research"]));
        assert_eq!(core.state.status, Status::Running);
        feed(&mut a, &mut core, &[update("s1", json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Found."}})), update("s1", json!({"sessionUpdate": "usage_update", "used": 1, "size": 2}))]);
        let (job, _) = work(&mut core)?;
        a.run_done(&mut core, &job, Some(0), &says(&[]));
        later(&mut a, &mut core, 3_000);
        let (job, _) = work(&mut core)?;
        a.run_done(&mut core, &job, Some(0), &says(&[]));
        assert_eq!((core.state.status, core.state.last_turn.as_ref().map(|t| t.how.as_str())), (Status::Idle, Some("done")));
        Ok(())
    }

    /// agy-t3code A41: a silent prompt ends agy's process, with no `session/cancel`, its record read first; its next
    /// message starts agy again (ADAPTER:8951-9018).
    #[test]
    fn agy_t3code_a41_a_silent_prompt_ends_its_process_and_sends_nothing() -> anyhow::Result<()> {
        for reads in [false, true] {
            let mut a = Acp::from_spec(&agy_spec());
            let mut core = Core::new();
            if reads {
                a.offer_profile(Some("/p".into()));
            }
            agy_opened(&mut a, &mut core)?;
            message(&mut a, &mut core, "main", SendMode::Queue);
            if reads {
                let (job, _) = work(&mut core)?;
                a.run_done(&mut core, &job, Some(0), &json!({"blocks": [], "watch": {"log": null}}).to_string());
            }
            request(&mut core, "session/prompt")?;
            core.effects.clear();
            // Each slice as it ends, as the session's loop wakes for it.
            for minute in 1..=15 {
                later(&mut a, &mut core, minute * 60_000);
            }
            if reads {
                let (job, read) = work(&mut core)?;
                assert!(matches!(&read, AgyWork::Records { outcome: Some(o), .. } if o.silent), "{read:?}");
                feed(&mut a, &mut core, &[update("s1", json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "late"}}))]);
                assert!(!core.events().any(|e| matches!(&e.body, Body::Assistant { .. })), "nothing more is read of it");
                a.run_done(&mut core, &job, Some(0), &json!({"failure": null, "looked": {"asked": [], "at_work": [], "pending": false}}).to_string());
            }
            assert!(written(&mut core).is_empty(), "no session/cancel");
            assert_eq!((stopped(&core), a.rests(), a.reloads()), (Some(false), Some(Rest::Message), true));
            assert!(core.events().any(|e| matches!(&e.body, Body::Notice { text, .. } if text == turn::SILENT)));
            message(&mut a, &mut core, "next", SendMode::Queue);
            assert!(written(&mut core).is_empty() && core.state.queue.len() == 1, "it waits for agy to start again");
        }
        Ok(())
    }

    /// agy-t3code A36, A39, A40, A48: a session this process's next image adopts has read again what it had being read.
    #[test]
    fn agy_t3code_a40_an_adopted_session_reads_again_what_it_had_being_read() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        let job = recorded(&mut a, &mut core, "end_turn")?;
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 9, "method": "fs/read_text_file", "params": {"sessionId": "s1", "path": "/w/a"}})]);
        core.effects.clear();
        let mut next: Acp = serde_json::from_str(&serde_json::to_string(&a)?)?;
        next.adopted(&mut core);
        let jobs: Vec<String> = core.effects.iter().filter_map(|e| match e {
            Effect::AgyFiles { job, .. } => Some(job.clone()),
            _ => None,
        }).collect();
        assert_eq!(jobs, [format!("{AGY_READ}9"), job.clone()]);
        next.run_done(&mut core, &job, Some(0), &json!({"failure": null, "looked": {"asked": [], "at_work": [], "pending": false}}).to_string());
        assert_eq!(core.state.status, Status::Idle);
        Ok(())
    }

    /// agy-t3code A62, A63: `/compact` goes only where agy advertises it; `/goal` is agy's own, every form but
    /// `/goal <objective>` refused here, and an objective stops the turn under way before it goes
    /// (ADAPTER:990-992, 9590-9614; apps/server/src/orchestration-v2/Orchestrator.ts:1702-1717).
    #[test]
    fn agy_t3code_a62_a63_compact_and_goal_go_where_agy_offers_them() -> anyhow::Result<()> {
        let commands = |names: &[&str]| update("s1", json!({"sessionUpdate": "available_commands_update", "availableCommands": names.iter().map(|n| json!({"name": n, "description": n})).collect::<Vec<_>>()}));
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        feed(&mut a, &mut core, &[commands(&["goal"])]);
        a.command(&mut core, Command::Send { id: "c".into(), text: "/compact".into(), mode: SendMode::Queue, attachments: vec![], overrides: None, reply_to: None, task: None });
        assert!(written(&mut core).is_empty());
        assert_eq!(core.state.delivery.get("c"), Some(&Delivery::Cancelled));
        a.command(&mut core, Command::Send { id: "g".into(), text: "/goal pause".into(), mode: SendMode::Queue, attachments: vec![], overrides: None, reply_to: None, task: None });
        assert!(written(&mut core).is_empty());
        assert!(core.events().any(|e| matches!(&e.body, Body::Notice { text, .. } if text == wire::GOAL_REFUSED)));

        feed(&mut a, &mut core, &[commands(&["goal", "compact"])]);
        let compact = turn(&mut a, &mut core, "/compact")?;
        assert_eq!(compact.pointer("/params/prompt"), Some(&json!([{"type": "text", "text": "/compact"}])));
        reply(&mut a, &mut core, &compact, json!({"stopReason": "end_turn"}));
        let main = turn(&mut a, &mut core, "main")?;
        a.command(&mut core, Command::Send { id: "objective".into(), text: "/goal ship the release".into(), mode: SendMode::Steer, attachments: vec![], overrides: None, reply_to: None, task: None });
        assert_eq!(methods(&written(&mut core)), ["session/cancel"], "it stops the turn and doesn't steer it");
        reply(&mut a, &mut core, &main, json!({"stopReason": "cancelled"}));
        assert_eq!(request(&mut core, "session/prompt")?.pointer("/params/prompt/0/text"), Some(&json!("/goal ship the release")));
        Ok(())
    }

    /// A `/logout` refused: never accepted, and the person told where to sign out (agy-t3code A30).
    fn logout_refused(core: &Core, id: &str) -> bool {
        core.state.delivery.get(id) == Some(&Delivery::Cancelled) && core.events().any(|e| matches!(&e.body, Body::Notice { text, .. } if text == account::LOGOUT_REFUSED))
    }

    /// agy-t3code A30 (Decisions, scope, Ada 2026-11-24): a `/logout` message is refused at once, whoever sent it, a
    /// person, an agent or a skill's run, and never goes to agy, not even as a steer. Nothing is signed out: the turn
    /// under way, and what waits, go on in the same process.
    #[test]
    fn agy_t3code_a30_a_logout_is_refused_whoever_sent_it_and_the_session_goes_on() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        let main = turn(&mut a, &mut core, "main")?;
        message(&mut a, &mut core, "next", SendMode::Queue);
        let agent = super::super::queued::from_agent("a1");
        for id in ["/logout", agent.as_str()] {
            a.command(&mut core, Command::Send { id: id.into(), text: "/logout".into(), mode: SendMode::Steer, attachments: vec![], overrides: None, reply_to: None, task: None });
        }
        a.command(&mut core, Command::SkillRun { name: "logout".into(), args: None, id: Some("skill".into()), mode: SendMode::Queue });
        message(&mut a, &mut core, "after", SendMode::Queue);
        assert!(["/logout", agent.as_str(), "skill"].iter().all(|id| logout_refused(&core, id)), "refused at once");
        assert!(written(&mut core).is_empty(), "it steers no turn");
        reply(&mut a, &mut core, &main, json!({"stopReason": "end_turn"}));
        let next = request(&mut core, "session/prompt")?;
        assert_eq!(next.pointer("/params/prompt/0/text"), Some(&json!("next")));
        reply(&mut a, &mut core, &next, json!({"stopReason": "end_turn"}));
        assert_eq!(request(&mut core, "session/prompt")?.pointer("/params/prompt/0/text"), Some(&json!("after")));
        assert!(a.ready && stopped(&core).is_none() && !core.effects.iter().any(|e| matches!(e, Effect::Restart { .. })), "nothing signed out");
        Ok(())
    }

    /// agy-t3code A30: a `/logout` is refused before anything of agy's starts for it: as its process starts or its
    /// session opens, which go on, with a setting picked or a start again due, which wait for the next message, and as a
    /// waiting message edited into one comes up. In a microVM too: it never goes to agy as a prompt.
    #[test]
    fn agy_t3code_a30_a_logout_is_refused_before_anything_of_agys() -> anyhow::Result<()> {
        for opening in [false, true] {
            let mut a = Acp::from_spec(&agy_spec());
            let mut core = Core::new();
            a.start(&mut core);
            let init = request(&mut core, "initialize")?;
            if !opening {
                message(&mut a, &mut core, "/logout", SendMode::Queue);
            }
            reply(&mut a, &mut core, &init, agy_init("1.5.14"));
            let auth = request(&mut core, "authenticate")?;
            reply(&mut a, &mut core, &auth, json!({}));
            let new = request(&mut core, "session/new")?;
            if opening {
                message(&mut a, &mut core, "/logout", SendMode::Queue);
            }
            assert!(logout_refused(&core, "/logout") && core.state.queue.is_empty(), "opening {opening}");
            message(&mut a, &mut core, "after", SendMode::Now);
            reply(&mut a, &mut core, &new, agy_new("s1"));
            assert_eq!(request(&mut core, "session/prompt")?.pointer("/params/prompt/0/text"), Some(&json!("after")), "opening {opening}");
        }

        let restarts = |core: &Core| core.effects.iter().any(|e| matches!(e, Effect::Restart { .. }));
        for restart in [false, true] {
            let mut a = Acp::from_spec(&agy_spec());
            let mut core = Core::new();
            agy_opened(&mut a, &mut core)?;
            core.effects.clear();
            if restart {
                a.agy.restart = true;
            } else {
                a.command(&mut core, Command::SetModel { model: "claude-opus-5-5".into(), kind: None });
            }
            message(&mut a, &mut core, "/logout", SendMode::Queue);
            assert!(logout_refused(&core, "/logout") && written(&mut core).is_empty() && !restarts(&core), "restart {restart}");
            message(&mut a, &mut core, "go on", SendMode::Queue);
            let wrote = methods(&written(&mut core));
            assert!(if restart { restarts(&core) } else { wrote == ["session/set_config_option"] }, "restart {restart}: the next message's turn starts with it: {wrote:?}");
        }

        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        let main = turn(&mut a, &mut core, "main")?;
        message(&mut a, &mut core, "edited", SendMode::Queue);
        a.command(&mut core, Command::QueueEdit { id: "edited".into(), text: "/logout".into(), attachments: None });
        a.command(&mut core, Command::SetModel { model: "claude-opus-5-5".into(), kind: None });
        reply(&mut a, &mut core, &main, json!({"stopReason": "end_turn"}));
        assert!(logout_refused(&core, "edited") && core.state.queue.is_empty() && written(&mut core).is_empty(), "no setting is written for it");
        message(&mut a, &mut core, "go on", SendMode::Queue);
        assert_eq!(methods(&written(&mut core)), ["session/set_config_option"], "the next message's turn writes it");

        let spec = super::super::session::Spec { isolation: Some(super::super::session::Isolation::microvm()), ..agy_spec() };
        let mut a = Acp::from_spec(&spec);
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        message(&mut a, &mut core, "/logout", SendMode::Queue);
        assert!(logout_refused(&core, "/logout") && written(&mut core).is_empty(), "in a microVM too");
        Ok(())
    }

    /// agy-t3code A36: a message's attachments are read off the event loop, then it goes with their paths in its text
    /// and their blocks after it (ACP:406-545; packages/provider-core/src/server/attachmentPrompt.ts:160-183).
    #[test]
    fn agy_t3code_a36_attachments_are_read_off_the_loop_then_go_after_the_message() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        let attachments = vec![super::super::model::Attachment { name: "a.png".into(), mime: "image/png".into(), data_base64: String::new(), file_id: None, path: Some("/at/a.png".into()) }];
        a.command(&mut core, Command::Send { id: "look".into(), text: "Look.".into(), mode: SendMode::Queue, attachments, overrides: None, reply_to: None, task: None });
        assert!(written(&mut core).is_empty(), "nothing goes before its files are read");
        let job = core.effects.iter().find_map(|e| match e {
            Effect::AgyFiles { job, work: AgyWork::Prompt { text, .. } } => Some((job.clone(), text.clone())),
            _ => None,
        });
        let (job, text) = job.ok_or_else(|| anyhow::anyhow!("no prompt work"))?;
        assert_eq!(text, "Look.\n\n[Attached image \"a.png\" is saved at: /at/a.png]");
        let image = json!({"type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png"});
        a.run_done(&mut core, &job, Some(0), &json!({"blocks": [image]}).to_string());
        let prompt = request(&mut core, "session/prompt")?;
        assert_eq!(prompt.pointer("/params/prompt"), Some(&json!([{"type": "text", "text": text}, image])));
        a.command(&mut core, Command::Send { id: "big".into(), text: "And this.".into(), mode: SendMode::Queue, attachments: vec![], overrides: None, reply_to: None, task: None });
        reply(&mut a, &mut core, &prompt, json!({"stopReason": "end_turn"}));
        assert_eq!(request(&mut core, "session/prompt")?.pointer("/params/prompt/0/text"), Some(&json!("And this.")));
        Ok(())
    }

    /// agy-t3code A30: a session shows none of the models, thinking levels and limits of an account signed out, then what
    /// agy lists as its next process opens (PROV:508-538; apps/server/src/provider/AntigravityProvider.test.ts:460-496).
    #[test]
    fn agy_t3code_a30_a_sessions_models_and_limits_go_with_the_account() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        let listed = core.meta.models.clone();
        anyhow::ensure!(!listed.is_empty() && !core.meta.efforts.is_empty());
        let limit = || vec![super::super::model::Limit { id: "gemini-5h".into(), ..Default::default() }];
        core.state.limits = limit();
        a.account_gone(&mut core, Gone { models: false, limits: true });
        anyhow::ensure!(core.state.limits.is_empty() && core.meta.models == listed, "a new sign-in's: {:?}", core.meta.models);
        core.state.limits = limit();
        a.account_gone(&mut core, Gone { models: true, limits: true });
        anyhow::ensure!(core.state.limits.is_empty() && core.meta.models.is_empty() && core.meta.efforts.is_empty());
        anyhow::ensure!(core.state.inventory.limits == Known::Unsupported);
        a.exited(&mut core, Some(0), None);
        let mut a = Acp::from_spec(&agy_spec());
        agy_opened(&mut a, &mut core)?;
        anyhow::ensure!(core.meta.models.iter().map(|m| &m.id).eq(listed.iter().map(|m| &m.id)), "{:?}", core.meta.models);
        Ok(())
    }

    /// agy-t3code A51: only its own session's updates are taken (RT:1850-1857).
    #[test]
    fn agy_t3code_a51_another_sessions_updates_are_dropped() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        turn(&mut a, &mut core, "main")?;
        let chunk = |text: &str| json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}});
        feed(&mut a, &mut core, &[update("s9", chunk("other")), update("s1", chunk("own"))]);
        let said: Vec<String> = core.events().filter_map(|e| match &e.body {
            Body::Assistant { text, .. } => Some(text.clone()),
            _ => None,
        }).collect();
        assert_eq!(said, ["own"]);
        Ok(())
    }

    /// agy-t3code A34, A61: a teardown closes the session where agy advertises it and no answer waits, and a start
    /// request agy doesn't answer in time ends the start (ADAPTER:10127-10148; RT:1404-1420).
    #[test]
    fn agy_t3code_a34_a61_close_at_teardown_and_a_start_that_doesnt_answer() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        assert!(a.teardown(&mut core) && a.closing());
        let close = written(&mut core);
        assert_eq!(close, [json!({"jsonrpc": "2.0", "id": 4, "method": "session/close", "params": {"sessionId": "s1"}})]);
        reply(&mut a, &mut core, close.first().unwrap_or(&Value::Null), json!({}));
        assert!(!a.closing());

        // A prompt still open doesn't hold it back, and an answer kiln owes agy does (ADAPTER:10103-10148).
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        turn(&mut a, &mut core, "main")?;
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 40, "method": "session/request_permission", "params": {"sessionId": "s1", "toolCall": {"toolCallId": "t40", "kind": "execute", "title": "Run"}, "options": [{"optionId": "y", "kind": "allow_once"}]}})]);
        assert!(!a.teardown(&mut core) && written(&mut core).is_empty());
        a.command(&mut core, approve("40", Decision::Allow, None, None));
        let _ = written(&mut core);
        assert!(a.teardown(&mut core));
        assert_eq!(methods(&written(&mut core)), ["session/close"]);

        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        a.start(&mut core);
        for deadline in &mut a.agy.deadlines {
            deadline.2 = 0;
        }
        a.tick(&mut core);
        assert_eq!((stopped(&core), exit_words(&core)), (Some(false), "initialize timed out waiting for RPC response".to_owned()));
        Ok(())
    }

    /// A message steered into Antigravity's turn goes to it at once: agy answers the prompt it joined there and then,
    /// with no usage, goes on in the same turn, and gives the whole turn's usage with the last answer
    /// (docs/research/agy-acp/steer-1.5.14-macos-arm64.log). The turn ends once, its tokens counted once.
    #[test]
    fn a_message_steered_into_antigravitys_turn_goes_at_once_and_its_usage_comes_with_the_last() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        assert!(core.meta.features.iter().any(|f| f == "steer"), "{:?}", core.meta.features);
        let first = turn(&mut a, &mut core, "count")?;
        message(&mut a, &mut core, "steer", SendMode::Steer);
        let steered = request(&mut core, "session/prompt")?;
        assert_eq!(steered.pointer("/params/prompt/0/text"), Some(&json!("steer")), "it goes at once");
        reply(&mut a, &mut core, &first, json!({"stopReason": "end_turn"}));
        assert_eq!((core.state.status, core.state.usage.turns), (Status::Running, 0));
        reply(&mut a, &mut core, &steered, json!({"stopReason": "end_turn", "usage": {"inputTokens": 10875, "outputTokens": 90, "cachedReadTokens": 6624}}));
        assert_eq!((core.state.status, core.state.usage.turns, core.state.usage.input_tokens, core.state.usage.output_tokens), (Status::Idle, 1, 10875, 90));
        assert_eq!((core.state.delivery.get("count"), core.state.delivery.get("steer")), (Some(&Delivery::Completed), Some(&Delivery::Completed)));
        Ok(())
    }

    /// Antigravity starts again on a sign-in from kiln, as agy reads its credentials as it starts, once its turn
    /// ends; it takes /login and /logout.
    #[test]
    fn antigravity_starts_again_on_a_sign_in_from_kiln_once_its_turn_ends() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        assert!(core.meta.commands.iter().any(|c| c.name == "login") && core.meta.commands.iter().any(|c| c.name == "logout"));
        let prompt = turn(&mut a, &mut core, "first")?;
        core.effects.clear();
        a.command(&mut core, Command::Control { id: "account".into(), value: None });
        assert!(!core.effects.iter().any(|e| matches!(e, Effect::Restart { .. })), "not under a turn");
        reply(&mut a, &mut core, &prompt, json!({"stopReason": "end_turn"}));
        assert!(core.effects.iter().any(|e| matches!(e, Effect::Restart { resume_at: None })), "once its turn ends");
        Ok(())
    }

    #[test]
    fn agy_t3code_update_steps_synthesizes_plan_todos_and_drops_empty_updates() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        feed(
            &mut a,
            &mut core,
            &[
                update(
                    "s1",
                    json!({
                        "sessionUpdate": "tool_call",
                        "toolCallId": "steps-1",
                        "kind": "other",
                        "title": "Run update_steps",
                        "status": "in_progress",
                        "rawInput": {"steps": [{"title": "Read code", "status": "done"}, {"title": "Patch bug", "status": "in_progress"}, {"title": "Run tests"}]}
                    }),
                ),
                update("s1", json!({"sessionUpdate": "tool_call_update", "toolCallId": "steps-1", "status": "completed"})),
            ],
        );
        let todos: Vec<(&str, &str)> = core.state.todos.iter().map(|t| (t.text.as_str(), t.status.as_str())).collect();
        assert_eq!(todos, [("Read code", "completed"), ("Patch bug", "in_progress"), ("Run tests", "pending")]);
        assert!(core.get("steps-1").is_none(), "update_steps tool call does not clutter timeline");
        assert!(a.agy.update_steps.is_empty(), "completed update_steps call is cleared");

        // An interrupted in-progress `update_steps` call is cleared when the turn closes (`agy_closes`).
        let prompt = turn(&mut a, &mut core, "steps-interrupted")?;
        feed(
            &mut a,
            &mut core,
            &[update(
                "s1",
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "steps-2",
                    "kind": "other",
                    "title": "Run update_steps",
                    "status": "in_progress",
                    "rawInput": {"steps": [{"title": "Interrupted", "status": "in_progress"}]}
                }),
            )],
        );
        assert!(!a.agy.update_steps.is_empty(), "in-progress update_steps call is tracked");
        reply(&mut a, &mut core, &prompt, json!({"stopReason": "cancelled"}));
        assert!(a.agy.update_steps.is_empty(), "agy_closes clears interrupted update_steps keys");
        Ok(())
    }

    #[test]
    fn agy_t3code_ask_approval_calls_next_so_queued_prompt_and_refresh_proceed() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        // Idle session receives a permission ask; answering Deny with feedback queues the feedback
        // message and `self.next(core)` immediately sends it as a steer into the wake's held turn.
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 77, "method": "session/request_permission", "params": {"sessionId": "s1", "toolCall": {"toolCallId": "t77", "kind": "execute", "title": "Run"}, "options": [{"optionId": "y", "kind": "allow_once"}, {"optionId": "n", "kind": "reject_once"}]}})]);
        let _ = written(&mut core);
        core.effects.clear();
        a.command(&mut core, approve("77", Decision::Deny, Some("Try another approach"), None));
        let sent = written(&mut core);
        assert!(sent.iter().any(|v| v.get("id") == Some(&json!(77))), "approval reply sent");
        assert!(sent.iter().any(|v| v.get("method") == Some(&json!("session/prompt")) && v.pointer("/params/prompt/0/text") == Some(&json!("Try another approach"))), "queued feedback prompt sent immediately via self.next(core)");
        Ok(())
    }

    #[test]
    fn agy_t3code_ask_allow_keeps_queued_message_until_approved_tool_finishes() -> anyhow::Result<()> {
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        agy_opened(&mut a, &mut core)?;
        // Idle session wakes on a permission ask; user queues an unrelated message while deciding.
        feed(&mut a, &mut core, &[json!({"jsonrpc": "2.0", "id": 78, "method": "session/request_permission", "params": {"sessionId": "s1", "toolCall": {"toolCallId": "t78", "kind": "execute", "title": "Run"}, "options": [{"optionId": "y", "kind": "allow_once"}, {"optionId": "n", "kind": "reject_once"}]}})]);
        let _ = written(&mut core);
        message(&mut a, &mut core, "later", SendMode::Queue);
        assert!(written(&mut core).is_empty(), "queued message waits while approval is open");
        assert_eq!(core.state.queue.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["later"]);

        // Approving with Allow sends only the approval reply and leaves the unrelated queued message
        // in the queue so agy can execute the approved tool first.
        a.command(&mut core, approve("78", Decision::Allow, None, None));
        let sent = written(&mut core);
        assert!(sent.iter().any(|v| v.get("id") == Some(&json!(78))), "approval reply sent");
        assert!(!sent.iter().any(|v| v.get("method") == Some(&json!("session/prompt"))), "Allow must not pop an unrelated queued message ahead of the approved tool");
        assert_eq!(core.state.queue.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["later"]);

        // Once agy completes its reply and the held turn settles, the queued message proceeds.
        feed(&mut a, &mut core, &[update("s1", json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Done."}})), update("s1", json!({"sessionUpdate": "usage_update", "used": 1, "size": 2}))]);
        later(&mut a, &mut core, 3_000);
        let next = request(&mut core, "session/prompt")?;
        assert_eq!(next.pointer("/params/prompt/0/text"), Some(&json!("later")));
        Ok(())
    }

    #[test]
    fn agy_t3code_retired_planner_response_done_completes_cleanly_and_relative_read_works() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let conversations = dir.path().join("antigravity-acp/conversations");
        let work = dir.path().join("work");
        std::fs::create_dir_all(&conversations)?;
        std::fs::create_dir_all(&work)?;
        std::fs::write(work.join("rel.txt"), "hello relative")?;
        let rel_read = AgyWork::Read { params: json!({"sessionId": "s1", "path": "rel.txt"}), cwd: work.to_string_lossy().into_owned() };
        assert_eq!(serde_json::from_str::<Value>(&rel_read.run(dir.path()))?, json!({"result": {"content": "hello relative"}}));

        // Database with `status` column records PLANNER_RESPONSE (15) with DONE (3).
        let db = conversations.join("s1.db");
        let conn = rusqlite::Connection::open(&db)?;
        conn.execute("CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, status INTEGER, step_payload BLOB)", [])?;
        let profile = dir.path().to_string_lossy().into_owned();
        let before: Value = serde_json::from_str(&AgyWork::Prompt { text: "hi".into(), attachments: Vec::new(), agent: wire::Agent::default(), record: Some((profile.clone(), "s1".into())) }.run(dir.path()))?;
        conn.execute("INSERT INTO steps (step_type, status, step_payload) VALUES (?1, ?2, ?3)", rusqlite::params![15i64, 3i64, b"Done.".as_slice()])?;
        drop(conn);
        let outcome = Some(Outcome { watch: serde_json::from_value(before.get("watch").cloned().unwrap_or_default())?, stop: "end_turn".into(), silent: true });
        let checked: Value = serde_json::from_str(&AgyWork::Records { profile: profile.clone(), session: "s1".into(), calls: Vec::new(), outcome }.run(dir.path()))?;
        assert_eq!((checked.get("completed"), checked.get("failure")), (Some(&json!(true)), Some(&Value::Null)));

        // Feed completed=true into a retired silent turn: settles active flight Delivery::Completed
        // and finishes cleanly as done without SILENT error.
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        a.offer_profile(Some(profile.clone()));
        agy_opened(&mut a, &mut core)?;
        message(&mut a, &mut core, "main", SendMode::Queue);
        let (job, _) = work_item(&mut core)?;
        a.run_done(&mut core, &job, Some(0), &json!({"blocks": [], "watch": {"log": null}}).to_string());
        request(&mut core, "session/prompt")?;
        assert_eq!(core.state.delivery.get("main"), Some(&Delivery::Started));
        core.effects.clear();
        for minute in 1..=15 {
            later(&mut a, &mut core, minute * 60_000);
        }
        let (settle_job, _) = work_item(&mut core)?;
        a.run_done(&mut core, &settle_job, Some(0), &checked.to_string());
        assert_eq!(core.state.delivery.get("main"), Some(&Delivery::Completed));
        assert_eq!((core.state.status, core.state.last_turn.as_ref().map(|t| t.how.as_str())), (Status::Idle, Some("done")));
        assert!(!core.events().any(|e| matches!(&e.body, Body::Notice { text, .. } if text == turn::SILENT)), "no silent failure notice");
        assert_eq!((stopped(&core), a.rests()), (Some(false), Some(Rest::Message)));

        // Retired `/compact` completing with DONE PLANNER_RESPONSE also clears `core.state.compacting`.
        let mut a = Acp::from_spec(&agy_spec());
        let mut core = Core::new();
        a.offer_profile(Some(profile));
        agy_opened(&mut a, &mut core)?;
        feed(&mut a, &mut core, &[update("s1", json!({"sessionUpdate": "available_commands_update", "availableCommands": [{"name": "compact", "description": "c"}]}))]);
        message(&mut a, &mut core, "/compact", SendMode::Queue);
        let (job, _) = work_item(&mut core)?;
        a.run_done(&mut core, &job, Some(0), &json!({"blocks": [], "watch": {"log": null}}).to_string());
        request(&mut core, "session/prompt")?;
        assert!(core.state.compacting.is_some());
        core.effects.clear();
        for minute in 1..=15 {
            later(&mut a, &mut core, minute * 60_000);
        }
        let (settle_job, _) = work_item(&mut core)?;
        a.run_done(&mut core, &settle_job, Some(0), &checked.to_string());
        assert_eq!(core.state.delivery.get("/compact"), Some(&Delivery::Completed));
        assert!(core.state.compacting.is_none(), "retired /compact clears compacting state via prompt_answered");
        Ok(())
    }

    fn work_item(core: &mut Core) -> anyhow::Result<(String, AgyWork)> {
        work(core)
    }

    #[test]
    fn rt3_isolated_acp_uses_its_own_agy_quota_profile_not_host() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let iso_profile = dir.path().join("iso-profile").to_string_lossy().into_owned();
        let spec = super::super::session::Spec {
            kind: "antigravity".into(),
            isolation: Some(super::super::session::Isolation::microvm()),
            ..Default::default()
        };
        let mut a = Acp::from_spec(&spec);
        a.offer_profile(Some(iso_profile.clone()));
        let mut core = Core::new();
        // Seed an isolated READS entry via answer_in so interrupt increments its counter.
        let iso_profile_run = iso_profile.clone();
        let (job0, _) = crate::rt::block_on(async move { Ok(crate::harness::agy_quota::answer_in(Some(&iso_profile_run), "oauth-personal", true).await) })?;
        assert_eq!(job0, format!("{}:0", crate::harness::agy_quota::JOB));
        a.command(&mut core, Command::Control { id: "account".into(), value: None });
        // The isolated job from before the account control must now be rejected by lands_in(Some(&iso_profile), ..).
        assert_eq!(crate::harness::agy_quota::lands_in(Some(&iso_profile), &job0), Some(false));
        assert_eq!(crate::harness::agy_quota::lands_in(Some(&iso_profile), &format!("{}:1", crate::harness::agy_quota::JOB)), Some(true));
        // Feeding the stale isolated read into run_done must NOT populate limits.
        let now = crate::util::now_ms();
        let w = kiln_ci::agy::quota::Window { id: "gemini-5h".into(), label: "Gemini · 5-hour".into(), kind: kiln_ci::agy::quota::Kind::Session, used_percent: 12.0, resets_at: None, minutes: Some(300) };
        let read = kiln_ci::agy::quota::Limits::Read { checked_at: now, windows: vec![w], account: "iso".into() };
        a.run_done(&mut core, &job0, Some(0), &serde_json::to_string(&read)?);
        assert!(core.state.limits.is_empty(), "stale read before isolated account interrupt must be discarded");
        // Feeding a read at generation 1 lands cleanly.
        a.run_done(&mut core, &format!("{}:1", crate::harness::agy_quota::JOB), Some(0), &serde_json::to_string(&read)?);
        assert_eq!(core.state.limits.len(), 1, "fresh read at isolated generation must land");
        Ok(())
    }

    #[test]
    fn rt3_container_and_unprofiled_isolated_acp_disable_quota_and_reject_host_completion() -> anyhow::Result<()> {
        let now = crate::util::now_ms();
        let w = kiln_ci::agy::quota::Window { id: "gemini-5h".into(), label: "Gemini · 5-hour".into(), kind: kiln_ci::agy::quota::Kind::Session, used_percent: 42.0, resets_at: None, minutes: Some(300) };
        let host_read = serde_json::to_string(&kiln_ci::agy::quota::Limits::Read { checked_at: now, windows: vec![w], account: "host-acct".into() })?;

        let specs = [
            (
                "container",
                super::super::session::Spec {
                    kind: "antigravity".into(),
                    container: Some(super::super::session::InContainer { image: "kiln/agy:latest".into() }),
                    ..Default::default()
                },
            ),
            (
                "unprofiled-microvm",
                super::super::session::Spec {
                    kind: "antigravity".into(),
                    isolation: Some(super::super::session::Isolation::microvm()),
                    ..Default::default()
                },
            ),
        ];

        for (label, spec) in specs {
            let mut a = Acp::from_spec(&spec);
            assert_eq!(a.quota(), None, "{label}: non-local session without isolated profile must return None from quota()");
            let mut core = Core::new();
            a.start(&mut core);
            assert!(
                !core.effects.iter().any(|e| matches!(e, Effect::AgyLimits { .. })),
                "{label}: start() must never emit Effect::AgyLimits without isolated profile: {:?}",
                core.effects
            );
            assert_eq!(core.state.inventory.limits, Known::Unsupported, "{label}: inventory limits must be Unsupported");
            assert!(!a.check_limits(&mut core), "{label}: check_limits() must return false");

            // Feeding a host `agy-limits:0` completion must NEVER populate limits into this session.
            a.run_done(&mut core, &format!("{}:0", crate::harness::agy_quota::JOB), Some(0), &host_read);
            assert!(core.state.limits.is_empty(), "{label}: host agy-limits:0 completion must be rejected");
            assert_eq!(core.state.inventory.limits, Known::Unsupported, "{label}: inventory limits must stay Unsupported");

            a.run_done(&mut core, crate::harness::agy_quota::JOB, Some(0), &host_read);
            assert!(core.state.limits.is_empty(), "{label}: bare host agy-limits completion must be rejected");
        }
        Ok(())
    }
}
