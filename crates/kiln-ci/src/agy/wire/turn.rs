//! A turn as upstream keeps it open (A39, A41, A67). agy's work outlives its prompt: it runs commands, waits for a
//! scheduled wake and lets its subagents work after the prompt is answered, then goes on by itself, with no prompt and
//! no answer to end it. A turn is held through that. A41's watch on a silent prompt is here too, as both read the same
//! state. Time is Unix milliseconds, passed in.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::records::Looked;
use super::trim;

/// How long after a reply a held turn ends (ADAPTER:149-150, 8867-8897).
const QUIET_MS: i64 = 3_000;
/// How long it waits while agy owes a reply: a model can be silent this long before a reply's first token
/// (ADAPTER:151-152).
const REPLY_MS: i64 = 120_000;
/// How long a silent command holds a turn, as agy sometimes loses a command's end (ADAPT:249-253).
const COMMAND_MS: i64 = 30 * 60_000;
/// A41: how long a prompt may go with no activity (ADAPT:300-301).
pub const INACTIVE_MS: i64 = 15 * 60_000;
/// That wait is taken in slices; one that overran by more than the tolerance was the host asleep (ADAPTER:156-157,
/// 9028-9040).
const SLICE_MS: i64 = 60_000;
const SLEEP_MS: i64 = 10_000;
/// A41: how long the check of a silent prompt's outcome may take (ADAPTER:1783, 8976-8986).
pub const CHECK_SECS: u64 = 5;

/// A41: what a prompt ended for its silence says, kiln's where upstream names T3 Code (ADAPTER:8987-8996).
pub const SILENT: &str = "Antigravity sent nothing for 15 minutes, so kiln stopped the turn and its agent. Send a message to continue.";

/// The updates that are a prompt's activity (ADAPTER:226-242, 2799-2824).
const ACTIVITY: [&str; 14] = [
    "agent_message", "agent_message_chunk", "agent_thought", "agent_thought_chunk", "tool_call", "tool_call_update", "tool_call_content_chunk", "terminal_output_chunk", "terminal_update", "plan", "plan_update", "plan_removed", "compaction_update",
    "compaction_summary_chunk",
];

/// agy keeps its own `schedule` call in progress until its wake fires (PROTO:49-50).
const SCHEDULES: [&str; 2] = ["Run schedule", "Running schedule"];

/// agy's subagent calls (PROTO:549-556).
const SUBAGENTS: [&str; 5] = ["Running start_subagent", "Run start_subagent?", "Running invoke_subagent", "Run invoke_subagent?", "Run invoke_subagent"];

/// agy's legacy swarm tool titles (PROTO:792-805).
const SWARM_TITLES: [&str; 3] = ["Running swarm", "Run swarm?", "Run swarm"];

/// agy's native swarm tool names carried under `_meta.antigravity.swarm.tool` (PROTO:783-788).
const SWARM_TOOLS: [&str; 4] = ["swarm", "post_message", "read_board", "swarm_wait"];

/// The kinds whose calls upstream titles itself, so that agy's title no longer tells them
/// (packages/shared/src/toolActivity.ts:283-340, 446-506).
const RETITLED: [&str; 7] = ["execute", "read", "edit", "delete", "move", "search", "fetch"];

/// How a turn ended that kiln didn't end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Ended {
    Completed,
    /// agy cancelled it without being asked to.
    Cancelled,
}

/// What a turn asks of its caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Act {
    /// agy went on by itself: a turn is open, with no prompt.
    Wake,
    /// agy's records are to be looked at ([`super::records::look`], of these calls), for [`Turn::looked`].
    Look { id: u64, calls: Vec<String> },
    /// The turn ended.
    End(Ended),
    /// A41: its prompt had no activity for 15 minutes.
    Retire,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Status {
    Pending,
    Running,
    Completed,
    Failed,
}

/// A tool call, its updates put together as upstream puts them (packages/provider-acp/src/server/runtimeModel.ts:828-979;
/// packages/shared/src/toolActivity.ts:227-254; PROTO:480-545).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Tool {
    /// None where no update said: it counts as running (ADAPTER:1599-1614).
    status: Option<Status>,
    kind: Option<String>,
    schedule: bool,
    subagent: bool,
    /// Legacy `"Run swarm"` / `"Running swarm"` / `"Run swarm?"` title (PROTO:792-795).
    #[serde(default)]
    swarm_title: bool,
    /// `_meta.antigravity.swarm.tool` when present and recognized (PROTO:831-835).
    #[serde(default)]
    swarm_meta_tool: Option<String>,
    /// `_meta.antigravity.swarm.action` when present (PROTO:863-866).
    #[serde(default)]
    swarm_meta_action: Option<String>,
    /// `rawInput.action` for swarm action detection (PROTO:867-872).
    #[serde(default)]
    swarm_input_action: Option<String>,
    /// Direct child conversation id reported in `rawOutput.conversation_id` (PROTO:1013-1018).
    #[serde(default)]
    swarm_child: Option<String>,
    /// Its `_meta` says it's an MCP tool's call.
    mcp: bool,
    input: Option<Input>,
    /// Its output names a command.
    output_command: bool,
    /// An update's input gave a command line of its own.
    command: bool,
}

/// What a call's input says.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Input {
    daemon: bool,
    command: bool,
}

impl Tool {
    fn status(&self) -> Status {
        self.status.unwrap_or(Status::Running)
    }

    fn running(&self) -> bool {
        self.status() == Status::Running
    }

    /// A command agy awaits, not a daemon's: it goes on past its prompt, and reports its progress (PROTO:61-66).
    fn awaited(&self) -> bool {
        !self.schedule && self.kind.as_deref() == Some("execute") && !self.input.is_some_and(|i| i.daemon)
    }

    /// agy goes on with it after its prompt (PROTO:52-59).
    fn outlives(&self) -> bool {
        self.schedule || self.awaited()
    }

    /// Native subagent or `swarm` worker (`action == "add"`) launch (PROTO:1032-1049).
    fn launches_subagent(&self) -> bool {
        if self.mcp || !self.kind.as_deref().is_none_or(|k| k == "other") {
            return false;
        }
        let swarm_tool = self.swarm_meta_tool.as_deref().or_else(|| self.swarm_title.then_some("swarm"));
        if let Some(tool) = swarm_tool {
            if tool != "swarm" {
                return false;
            }
            let action = self.swarm_meta_action.as_deref().or(self.swarm_input_action.as_deref());
            return action.is_some_and(|a| a.eq_ignore_ascii_case("add"));
        }
        self.subagent
    }

    fn merge(&mut self, update: &Map<String, Value>) {
        let given = |key: &str| update.get(key).filter(|v| !v.is_null());
        let cleared = |key: &str| update.get(key).is_some_and(Value::is_null);
        let kind = given("kind").and_then(Value::as_str).map(trim).filter(|k| !k.is_empty());
        let title = given("title").and_then(Value::as_str).map(trim).filter(|t| !t.is_empty());
        if cleared("title") {
            (self.schedule, self.subagent, self.swarm_title) = (false, false, false);
        }
        if kind.is_some_and(|k| RETITLED.contains(&k)) {
            (self.schedule, self.subagent, self.swarm_title) = (false, false, false);
        } else if let Some(t) = title {
            (self.schedule, self.subagent, self.swarm_title) = (SCHEDULES.contains(&t), SUBAGENTS.contains(&t), SWARM_TITLES.contains(&t));
        }
        match update.get("_meta") {
            Some(Value::Object(m)) => {
                self.mcp = m.get("is_mcp_tool_call") == Some(&Value::Bool(true));
                match m.get("antigravity") {
                    Some(Value::Null) => {
                        self.swarm_meta_tool = None;
                        self.swarm_meta_action = None;
                    }
                    Some(Value::Object(a)) => match a.get("swarm") {
                        Some(Value::Null) => {
                            self.swarm_meta_tool = None;
                            self.swarm_meta_action = None;
                        }
                        Some(Value::Object(s)) => {
                            self.swarm_meta_tool = s.get("tool").and_then(Value::as_str).filter(|t| SWARM_TOOLS.contains(t)).map(str::to_owned);
                            self.swarm_meta_action = s.get("action").and_then(Value::as_str).map(trim).filter(|a| !a.is_empty()).map(str::to_owned);
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
            Some(Value::Null) => {
                self.mcp = false;
                self.swarm_meta_tool = None;
                self.swarm_meta_action = None;
            }
            _ => {}
        }
        match update.get("rawInput") {
            Some(Value::Object(o)) if !o.is_empty() => {
                self.input = Some(Input { daemon: o.get("IsDaemon") == Some(&Value::Bool(true)), command: native(o, &["CommandLine", "command_line", "commandLine", "command"]) });
                self.command |= direct_command(o);
                match o.get("action") {
                    Some(Value::Null) => self.swarm_input_action = None,
                    Some(v) => self.swarm_input_action = v.as_str().map(trim).filter(|a| !a.is_empty()).map(str::to_owned),
                    None => {}
                }
            }
            Some(Value::Null) => {
                self.input = None;
                self.swarm_input_action = None;
            }
            _ => {}
        }
        match update.get("rawOutput") {
            Some(Value::Object(o)) => {
                self.output_command = native(o, &["commandLine", "command_line"]);
                if let Some(cid) = o.get("conversation_id").and_then(Value::as_str).map(trim).filter(|s| !s.is_empty()) {
                    self.swarm_child = Some(cid.to_owned());
                }
            }
            Some(_) => self.output_command = false,
            None => {}
        }
        if cleared("kind") {
            self.kind = None;
        }
        if let Some(k) = kind {
            self.kind = Some(k.to_owned());
        }
        if self.kind.is_none() && (self.command || self.output_command || self.input.is_some_and(|i| i.command)) {
            self.kind = Some("execute".into());
        }
        let said = match update.get("status") {
            Some(Value::Null) => Some(None),
            v => v.and_then(Value::as_str).and_then(status_of).map(Some),
        };
        let fallback = (update.get("sessionUpdate").and_then(Value::as_str) == Some("tool_call")).then_some(Status::Pending);
        match said {
            Some(None) => self.status = fallback,
            Some(said) => self.status = said,
            None => self.status = fallback.or(self.status),
        }
    }
}

fn status_of(said: &str) -> Option<Status> {
    match said {
        "pending" => Some(Status::Pending),
        "in_progress" | "inProgress" => Some(Status::Running),
        "completed" => Some(Status::Completed),
        "failed" | "cancelled" => Some(Status::Failed),
        _ => None,
    }
}

/// agy's own fields of a call's input or output, read only where every one of them is what it should be (PROTO:27-46):
/// whether the first of `keys` it has is a command line (PROTO:484-493).
fn native(o: &Map<String, Value>, keys: &[&str]) -> bool {
    const TEXTS: [&str; 12] = ["command", "CommandLine", "command_line", "commandLine", "cwd", "Cwd", "WorkingDirectory", "working_dir", "workingDir", "combinedOutput", "combined_output", "imagePath"];
    let sound = TEXTS.iter().all(|k| o.get(*k).is_none_or(Value::is_string)) && ["exitCode", "exit_code"].iter().all(|k| o.get(*k).is_none_or(|v| v.as_f64().is_some_and(|n| n.fract() == 0.0)));
    sound && keys.iter().find_map(|k| o.get(*k)).and_then(Value::as_str).is_some_and(|c| !trim(c).is_empty())
}

/// A command in an input's `command`, or its `executable` (packages/provider-acp/src/server/runtimeModel.ts:562-586).
fn direct_command(o: &Map<String, Value>) -> bool {
    let words = |v: &Value| match v {
        Value::String(s) => !trim(s).is_empty(),
        Value::Array(items) => items.iter().filter_map(Value::as_str).any(|s| !trim(s).is_empty()),
        _ => false,
    };
    o.get("command").is_some_and(words) || o.get("executable").and_then(Value::as_str).is_some_and(|e| !trim(e).is_empty())
}

/// A subagent agy launched, by the call that launched it. agy reports no end for one: its call completes while it works
/// (ADAPT:113-137).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Child {
    Pending,
    Running,
    /// Its records prove no work of it (ADAPTER:4377-4408).
    Idle,
    Failed,
}

impl Child {
    fn at_work(self) -> bool {
        matches!(self, Child::Pending | Child::Running)
    }
}

/// When a held turn ends, unless something is heard first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Finalize {
    at: i64,
    /// agy owed a reply as it was set.
    reply_open: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Slice {
    from: i64,
    until: i64,
}

/// What a look at agy's records is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Look {
    /// A reply ended: which children still work (ADAPTER:5836-5841).
    Reply,
    /// The turn would end: whether agy has a reply queued (ADAPTER:8882-8892).
    Quiet,
}

/// A conversation's turn. Closed, it still takes what agy does by itself, which can open one again.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Turn {
    open: bool,
    /// Its newest prompt was answered, and the turn is held.
    settled: Option<Ended>,
    /// agy's records can be read: its children hold the turn, and so does a reply it has queued.
    reads: bool,
    tools: BTreeMap<String, Tool>,
    children: BTreeMap<String, Child>,
    /// agy's requests kiln hasn't answered, and of those the ones that ask something of a person or kiln's policy.
    requests: BTreeSet<String>,
    asking: BTreeSet<String>,
    /// agy owes a reply, or is giving one; its `usage_update` ends it (ADAPT:246).
    reply_open: bool,
    finalize: Option<Finalize>,
    /// Since when a held turn's commands are silent.
    quiet_since: i64,
    /// agy's last activity.
    progress: i64,
    watch: Option<Slice>,
    look: Option<(u64, Look)>,
    looks: u64,
    /// Closed, agy did something that could be the start of a wake.
    stirred: bool,
    /// Stop ended the last turn: until the next prompt nothing agy does opens one (ADAPTER:8616-8631).
    stopped: bool,
}

impl Turn {
    /// Whether agy's records can be read.
    pub fn set_reads(&mut self, on: bool) {
        self.reads = on;
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Its prompt was answered, and agy still works.
    pub fn is_held(&self) -> bool {
        self.open && self.settled.is_some()
    }

    /// Stop ended it, and no prompt has gone since: agy's requests are cancelled (ADAPTER:5687-5692, 6656-6658, 7436-7442).
    pub fn is_stopped(&self) -> bool {
        self.stopped
    }

    /// A prompt goes: a new turn's, or a steer into the one that is open, which it carries on past a prompt that was
    /// already answered (ADAPTER:9676-9754, 9890-9898, 10032-10055).
    pub fn prompted(&mut self, now: i64) {
        let fresh = !self.open;
        if fresh {
            *self = Turn { open: true, reads: self.reads, requests: std::mem::take(&mut self.requests), asking: std::mem::take(&mut self.asking), looks: self.looks, ..Turn::default() };
        }
        self.stopped = false;
        self.settled = None;
        self.finalize = None;
        self.look = None;
        self.progress = now;
        self.watch = Some(Slice { from: now, until: now.saturating_add(SLICE_MS) });
    }

    /// The newest prompt's answer came: its silence is over (ADAPTER:8962).
    pub fn answered_prompt(&mut self) {
        self.watch = None;
    }

    /// The calls whose children may still work, to ask agy's records about.
    pub fn calls(&self) -> Vec<String> {
        if !self.reads {
            return Vec::new();
        }
        self.children.iter().filter(|(_, c)| c.at_work()).map(|(id, _)| id.clone()).collect()
    }

    /// The newest prompt ended with no failure: the turn ends, or agy's work holds it. `looked` is what agy's records
    /// say now ([`Self::calls`]), where they can be read (ADAPTER:9426-9473).
    pub fn settled(&mut self, ended: Ended, looked: Option<&Looked>, now: i64) -> Vec<Act> {
        if !self.open {
            return Vec::new();
        }
        self.idle(looked);
        let held = self.holds(false);
        let pending = !held && ended == Ended::Completed && looked.is_some_and(|l| l.pending);
        if !held && !pending {
            return self.end(ended);
        }
        self.settled = Some(ended);
        self.quiet_since = now;
        if pending {
            self.reply_open = true;
            self.schedule(now);
        }
        Vec::new()
    }

    /// An update of agy's session.
    pub fn update(&mut self, update: &Value, now: i64) -> Vec<Act> {
        let Some(update) = update.as_object() else { return Vec::new() };
        let kind = update.get("sessionUpdate").and_then(Value::as_str).unwrap_or("");
        if !self.open {
            return self.stir(kind, update, now);
        }
        if ACTIVITY.contains(&kind) {
            self.progress = now;
        }
        if kind == "usage_update" {
            self.reply_open = false;
            if self.settled.is_some() && !self.calls().is_empty() {
                return vec![self.ask(Look::Reply)];
            }
            self.rearm(now);
            return Vec::new();
        }
        self.apply(kind, update);
        if kind != "session_info_update" {
            self.rearm(now);
        }
        Vec::new()
    }

    /// agy asks something: a request to go ahead or a form where `asks`, which holds the turn until it's answered, else
    /// a file. A question while no turn is open opens one (ADAPTER:5680-5717).
    pub fn asked(&mut self, id: &str, asks: bool, now: i64) -> Vec<Act> {
        self.requests.insert(id.to_owned());
        if !asks {
            return Vec::new();
        }
        self.asking.insert(id.to_owned());
        if self.open || self.stopped { Vec::new() } else { self.wake(now) }
    }

    /// A request of agy's was answered: it goes on with its reply (ADAPTER:2825-2830, 5718-5734).
    pub fn answered(&mut self, id: &str, now: i64) {
        if self.requests.remove(id) && self.open {
            self.progress = now;
        }
        if self.asking.remove(id) && self.open {
            self.reply_open = true;
            self.rearm(now);
        }
    }

    /// Stop: what agy does until the next prompt opens no turn. One that's held is the caller's to end
    /// ([`Self::close`]); an open prompt's is ended by its answer (ADAPTER:10737-10776).
    pub fn stop(&mut self) {
        self.stopped = true;
        self.finalize = None;
        self.look = None;
        self.watch = None;
        self.stirred = false;
    }

    /// The turn is over.
    pub fn close(&mut self) {
        *self = Turn { reads: self.reads, requests: std::mem::take(&mut self.requests), asking: std::mem::take(&mut self.asking), looks: self.looks, stopped: self.stopped, ..Turn::default() };
    }

    /// agy's process ended: nothing it asked is answered.
    pub fn exited(&mut self) {
        *self = Turn { reads: self.reads, looks: self.looks, ..Turn::default() };
    }

    /// The look whose answer hasn't come, asked again: a session handed over leaves it behind.
    pub fn look_again(&self) -> Option<Act> {
        self.look.map(|(id, _)| Act::Look { id, calls: self.calls() })
    }

    /// What agy's records said, for the look `id`; one out of date is passed over.
    pub fn looked(&mut self, id: u64, looked: &Looked, now: i64) -> Vec<Act> {
        let Some((_, what)) = self.look.filter(|(at, _)| *at == id) else { return Vec::new() };
        self.look = None;
        let Some(ended) = self.settled else { return Vec::new() };
        match what {
            Look::Reply => {
                self.idle(Some(looked));
                self.rearm(now);
                Vec::new()
            }
            Look::Quiet if self.holds(false) => Vec::new(),
            Look::Quiet if looked.pending => {
                self.reply_open = true;
                self.schedule(now);
                Vec::new()
            }
            Look::Quiet => self.end(ended),
        }
    }

    /// What is due at `now`.
    pub fn tick(&mut self, now: i64) -> Vec<Act> {
        if let Some(ended) = self.settled {
            if let Some(f) = self.finalize.filter(|f| f.at <= now) {
                self.finalize = None;
                if !self.holds(false) {
                    if f.reply_open || !self.reads {
                        return self.end(ended);
                    }
                    return vec![self.ask(Look::Quiet)];
                }
            }
            self.quiet_since = self.quiet_since.max(self.progress);
            if self.quiet_since.saturating_add(COMMAND_MS) <= now {
                if self.tools.values().any(|t| t.running() && t.awaited()) && !self.holds(true) {
                    return self.end(ended);
                }
                // Something else holds it: its silence is counted again once that clears (ADAPTER:8925-8926).
                self.quiet_since = now;
            }
        }
        match self.watch.filter(|w| w.until <= now) {
            Some(w) => self.watched(w, now),
            None => Vec::new(),
        }
    }

    /// When [`Self::tick`] next has something to do.
    pub fn due(&self) -> Option<i64> {
        let hold = self.settled.map(|_| self.quiet_since.max(self.progress).saturating_add(COMMAND_MS));
        [self.finalize.map(|f| f.at), hold, self.watch.map(|w| w.until)].into_iter().flatten().min()
    }

    /// A41's watch, at the end of a slice (ADAPTER:8951-8968, 9020-9047).
    fn watched(&mut self, w: Slice, now: i64) -> Vec<Act> {
        if now.saturating_sub(w.from) > w.until.saturating_sub(w.from).saturating_add(SLEEP_MS) {
            self.progress = now;
        }
        if self.progress.saturating_add(INACTIVE_MS) <= now {
            if !self.waits() {
                self.watch = None;
                return vec![Act::Retire];
            }
            self.progress = now;
        }
        let left = self.progress.saturating_add(INACTIVE_MS).saturating_sub(now);
        self.watch = Some(Slice { from: now, until: now.saturating_add(left.min(SLICE_MS)) });
        Vec::new()
    }

    /// A41's clock doesn't run while agy waits for kiln, or a tool or a subagent works (ADAPTER:8932-8945).
    fn waits(&self) -> bool {
        !self.requests.is_empty() || !self.asking.is_empty() || self.tools.values().any(|t| matches!(t.status(), Status::Pending | Status::Running)) || self.children.values().any(|c| c.at_work())
    }

    /// agy's work holds the turn (ADAPTER:4339-4375): it waits for an answer, runs a call that goes on past its prompt,
    /// or has a subagent at work. `but_commands`: the commands it awaits don't count.
    fn holds(&self, but_commands: bool) -> bool {
        !self.asking.is_empty() || self.tools.values().any(|t| t.running() && t.outlives() && !(but_commands && t.awaited())) || (self.reads && self.children.values().any(|c| c.at_work()))
    }

    /// The children its records prove no work of are done, or wait for guidance (ADAPTER:4377-4408).
    fn idle(&mut self, looked: Option<&Looked>) {
        let Some(looked) = looked.filter(|_| self.reads) else { return };
        for call in looked.asked.iter().filter(|call| !looked.at_work.contains(call)) {
            if let Some(child) = self.children.get_mut(call).filter(|c| c.at_work()) {
                *child = Child::Idle;
            }
        }
    }

    /// A held turn nothing holds any more ends in a while (ADAPTER:4420-4427).
    fn rearm(&mut self, now: i64) {
        if self.settled.is_some() && !self.holds(false) {
            self.schedule(now);
        }
    }

    fn schedule(&mut self, now: i64) {
        self.finalize = Some(Finalize { at: now.saturating_add(if self.reply_open { REPLY_MS } else { QUIET_MS }), reply_open: self.reply_open });
        self.look = self.look.filter(|(_, what)| *what != Look::Quiet);
    }

    fn ask(&mut self, what: Look) -> Act {
        self.looks = self.looks.saturating_add(1);
        self.look = Some((self.looks, what));
        Act::Look { id: self.looks, calls: self.calls() }
    }

    fn end(&mut self, ended: Ended) -> Vec<Act> {
        self.close();
        vec![Act::End(ended)]
    }

    /// agy goes on by itself after its turn ended: output of its own, and a message or a call's end among it
    /// (ADAPTER:1829-1869, 5446-5562).
    fn stir(&mut self, kind: &str, update: &Map<String, Value>, now: i64) -> Vec<Act> {
        if self.stopped {
            return Vec::new();
        }
        if kind == "usage_update" {
            // A reply that ended before its turn opened is over as it opens (ADAPTER:5827-5834).
            self.reply_open = self.reply_open && !self.stirred;
            return Vec::new();
        }
        let message = update.get("content").and_then(shown);
        if !ingests(kind, update) || (kind == "agent_message_chunk" && message.is_some_and(|m| m.is_some_and(|text| trim(text).is_empty()))) {
            return Vec::new();
        }
        self.stirred = true;
        self.apply(kind, update);
        let offers = match kind {
            "agent_message_chunk" => true,
            "tool_call" | "tool_call_update" => update.get("status").and_then(Value::as_str).and_then(status_of).is_some_and(|s| matches!(s, Status::Completed | Status::Failed)),
            _ => false,
        };
        if offers { self.wake(now) } else { Vec::new() }
    }

    /// A turn opens with no prompt, what agy did since the last one in it (ADAPTER:9807-9878).
    fn wake(&mut self, now: i64) -> Vec<Act> {
        self.open = true;
        self.stirred = false;
        self.settled = Some(Ended::Completed);
        self.quiet_since = now;
        let mut acts = vec![Act::Wake];
        if self.calls().is_empty() {
            self.rearm(now);
        } else {
            acts.push(self.ask(Look::Reply));
        }
        acts
    }

    /// What an update says of agy's work.
    fn apply(&mut self, kind: &str, update: &Map<String, Value>) {
        if ingests(kind, update) {
            self.reply_open = true;
        }
        match kind {
            "tool_call" | "tool_call_update" => {
                let Some(id) = update.get("toolCallId").and_then(Value::as_str).map(trim).filter(|id| !id.is_empty()) else { return };
                let tool = self.tools.entry(id.to_owned()).or_default();
                tool.merge(update);
                if tool.launches_subagent() {
                    let said = match tool.status() {
                        Status::Failed => Child::Failed,
                        Status::Pending => Child::Pending,
                        Status::Running | Status::Completed => Child::Running,
                    };
                    let direct = tool.swarm_child.as_deref().map(|cid| format!("swarm:{cid}"));
                    let key = if let Some(direct) = direct {
                        // Once `rawOutput.conversation_id` arrives for a `swarm` `add`, migrate any
                        // provisional `toolCallId` tracking entry to `swarm:<child_id>` (CHILD:1627).
                        if let Some(prev) = self.children.remove(id) {
                            self.children.entry(direct.clone()).or_insert(prev);
                        }
                        direct
                    } else {
                        id.to_owned()
                    };
                    let child = self.children.entry(key).or_insert(said);
                    // One that's done isn't at work again (ADAPTER:3716-3723).
                    if child.at_work() || !said.at_work() {
                        *child = said;
                    }
                }
            }
            "compaction_update" | "compaction_summary_chunk" => {
                let Some(id) = update.get("compactionId").and_then(Value::as_str) else { return };
                let tool = self.tools.entry(format!("acp-compaction:{id}")).or_default();
                tool.kind = Some("think".into());
                let status = match update.get("status").and_then(Value::as_str) {
                    Some("completed") => Status::Completed,
                    Some("failed" | "cancelled") => Status::Failed,
                    _ => Status::Running,
                };
                if kind == "compaction_update" || tool.status.is_none() {
                    tool.status = Some(status);
                }
            }
            _ => {}
        }
    }
}

/// A content block's words: none for no block, and within that none for one with no words of its own, which still
/// shows something (packages/provider-acp/src/server/runtimeModel.ts:320-355).
fn shown(content: &Value) -> Option<Option<&str>> {
    let kind = content.get("type").and_then(Value::as_str)?;
    Some(match kind {
        "text" => content.get("text").and_then(Value::as_str),
        "resource" => content.pointer("/resource/text").and_then(Value::as_str),
        _ => None,
    })
}

/// An update that is output of agy's (ADAPTER:1797-1823).
fn ingests(kind: &str, update: &Map<String, Value>) -> bool {
    let shows = |content: &Value| shown(content).is_some_and(|text| text.is_none_or(|t| !t.is_empty()));
    let named = |v: Option<&Value>| v.and_then(Value::as_str).is_some_and(|id| !trim(id).is_empty());
    match kind {
        "agent_message_chunk" | "agent_thought_chunk" => update.get("content").is_some_and(shows),
        "agent_message" | "agent_thought" => update.get("content").and_then(Value::as_array).is_some_and(|blocks| blocks.iter().any(shows)),
        "tool_call" | "tool_call_update" => named(update.get("toolCallId")),
        "plan" | "compaction_update" | "compaction_summary_chunk" => true,
        "plan_update" => named(update.get("plan").and_then(|p| p.get("planId"))),
        "plan_removed" => named(update.get("planId")),
        _ => false,
    }
}

#[cfg(test)]
mod tests;
