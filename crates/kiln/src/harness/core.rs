//! A session's normalized state and timeline, plus what came out of the last step: updates for
//! the UI, lines for the harness's stdin, previews to compute. Adapters mutate it; the brain that
//! owns the process drains it. No I/O here, so adapters are tested by feeding lines.

use std::collections::{HashMap, HashSet, VecDeque};

use serde::{Deserialize, Serialize};

use super::model::{Approval, Body, Compacting, Event, Level, Meta, State, Status, Task, ToolStatus, TurnEnd, clip_middle};

/// The ids of the messages kiln sends to keep an agent going (`goals::keep`); they show as kiln's.
pub const KEEP_ID: &str = "kiln-keep-";

/// What every compaction's marker's id starts with: a notice, which the UI draws as the boundary
/// it is (above it, the agent works from a summary).
pub const COMPACTION: &str = "compaction:";
/// What an agent is doing while its harness compacts its conversation (`State::doing`).
pub const COMPACTING: &str = "Compacting the conversation";

/// A count of tokens, short: "850", "967k", "1.2M".
pub fn tokens_short(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.0}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// How long something took, short: "42s", "1m 38s", "1h 02m" (as the UI's clocks say it).
fn took(ms: i64) -> String {
    let s = ms.max(0) / 1_000;
    match s {
        0..60 => format!("{s}s"),
        60..3_600 => format!("{}m {:02}s", s / 60, s % 60),
        _ => format!("{}h {:02}m", s / 3_600, s % 3_600 / 60),
    }
}

/// A compaction's marker, with what's known of it: "Compacted · 967k → 48k tokens · 1m 38s".
pub fn compacted_words(before: Option<u64>, after: Option<u64>, ms: Option<i64>) -> String {
    let mut words = vec!["Compacted".to_owned()];
    match (before, after) {
        (Some(b), Some(a)) => words.push(format!("{} → {} tokens", tokens_short(b), tokens_short(a))),
        (Some(b), None) => words.push(format!("was {} tokens", tokens_short(b))),
        _ => {}
    }
    if let Some(ms) = ms.filter(|ms| *ms >= 1_000) {
        words.push(took(ms));
    }
    words.join(" · ")
}

/// The marker of a compaction that didn't happen, and why, as its harness said.
pub fn compaction_failed_words(why: Option<&str>) -> String {
    match why.map(str::trim).filter(|w| !w.is_empty()) {
        Some(why) => format!("Couldn't compact: {}", clip_middle(why, 300).0),
        None => "Couldn't compact the conversation".to_owned(),
    }
}

/// Tasks a session's state keeps: beyond these the oldest finished go. The state goes to viewers
/// whole, in one frame, and a long Codex session runs hundreds of terminals.
pub const TASKS_KEPT: usize = 200;
/// Longest command a finished task keeps (its call in the timeline keeps it whole).
const ENDED_COMMAND_MAX: usize = 2_000;

/// The tasks a state carries kept bounded: a finished one keeps the start and the end of a long
/// command, and beyond [`TASKS_KEPT`] the oldest finished go, subagents last (a subagent's row is
/// how its thread is found, and there are few of them). The ids of those that went.
pub fn bound_tasks(tasks: &mut Vec<Task>) -> Vec<String> {
    for t in tasks.iter_mut().filter(|t| !t.live()) {
        if let Some(c) = t.command.as_mut().filter(|c| c.len() > ENDED_COMMAND_MAX) {
            // Under the limit once shortened, so never shortened again.
            *c = clip_middle(c, ENDED_COMMAND_MAX - 64).0;
        }
    }
    let mut gone = Vec::new();
    for agents in [false, true] {
        let mut over = tasks.len().saturating_sub(TASKS_KEPT);
        if over == 0 {
            break;
        }
        tasks.retain(|t| {
            if over == 0 || t.live() || (t.class.as_deref() == Some("agent")) != agents {
                return true;
            }
            over -= 1;
            gone.push(t.id.clone());
            false
        });
    }
    gone
}

fn merge_owned_reach(tasks: &mut Vec<Task>, owned: &HashMap<String, Task>) -> bool {
    let mut changed = false;
    let mut seen = HashSet::new();
    tasks.retain_mut(|task| {
        if let Some(actual) = owned.get(&task.id) {
            if !seen.insert(task.id.clone()) { changed = true; return false; }
            if task != actual { *task = actual.clone(); changed = true; }
        }
        true
    });
    let mut missing: Vec<_> = owned.values().filter(|task| !seen.contains(&task.id)).cloned().collect();
    missing.sort_by(|a, b| a.id.cmp(&b.id));
    changed |= !missing.is_empty();
    tasks.extend(missing);
    changed
}

/// Who a sent message is from, by its id: one of kiln's own (a keep-going one, a parent's news of
/// its children and runs), another agent's, or a person's.
pub fn origin_of(client_id: &str) -> &'static str {
    if client_id.starts_with(KEEP_ID) || client_id.starts_with(super::queued::NEWS) {
        "kiln"
    } else if super::queued::sender_of(client_id).is_some() {
        "agent"
    } else {
        "human"
    }
}

impl Core {
    /// Who a sent message is from ([`origin_of`]), the opening prompt of an agent another agent
    /// started being that agent's.
    pub fn origin_of(&self, client_id: &str) -> &'static str {
        if self.agent_opening.as_deref() == Some(client_id) { "agent" } else { origin_of(client_id) }
    }
}

/// Words that end by asking something (their last line ends with a question mark).
fn asks_you(text: &str) -> bool {
    text.trim_end().trim_end_matches(['*', '_', '`', ')', '"']).ends_with('?')
}

/// A call still running or waiting, or text still being written.
fn still_open(body: &Body) -> bool {
    match body {
        Body::Tool(t) => matches!(t.status, ToolStatus::Running | ToolStatus::Pending),
        Body::Assistant { streaming, .. } | Body::Thinking { streaming, .. } => *streaming,
        _ => false,
    }
}

/// Timeline events kept per session (the oldest go first).
pub const MAX_EVENTS: usize = 4_000;

/// A change for the UI (and for the server's mirror of a machine's session).
#[derive(Debug, Clone, Serialize, PartialEq)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Update {
    /// A session appeared, or is announced again after a reconnect (a snapshot follows). `since`:
    /// the server's copy keeps its events through that number and only what's after them follows
    /// (a runner that started again, `crate::wire::uplink`); None: the whole snapshot follows.
    Open {
        info: Box<super::session::Info>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        since: Option<u64>,
    },
    /// The session is gone.
    Closed,
    State { state: Box<State> },
    Meta { meta: Box<Meta> },
    /// Upserts by id.
    Events { events: Vec<Event> },
    /// The session's whole changeset so far (replaces the previous one).
    Changes { files: Vec<super::model::FileChange> },
    /// Text to append to a streaming event.
    Stream { id: String, text: String },
    /// The answer to one client's request (file suggestions ...).
    Reply { client: String, value: serde_json::Value },
    /// What became of a message sent to the session (CP-T3.2): its inbox took it (or had: the first
    /// time's answer), or refused it. For its sender; nothing a viewer shows or a store keeps.
    Inbox { said: Box<super::inbox::Said> },
    /// The timeline starts over (a snapshot follows). `from`: the number of the snapshot's first
    /// event. What came before it isn't in memory any more but is still the timeline's: a store
    /// keeps it, and drops only its events from there on that the snapshot doesn't bring again (a
    /// rewind's). None: from the start.
    Reset {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        from: Option<u64>,
    },
    /// What changed in the changeset since the last one its taker had: the files `set` (each in
    /// place of the one with its key, or after the rest when new) and those `gone`. A runner sends
    /// it a server that takes it (`proto::CAP_CHANGES_PATCH`), rather than the whole changeset for
    /// every file the agent touches; a snapshot always has the whole one.
    ChangesPatch {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        set: Vec<super::model::FileChange>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        gone: Vec<super::model::FileKey>,
    },
    /// Source-owned admission and provider acceptance evidence, for the durable relay.
    MailFlow { event: Box<super::admission::FlowEvent> },
    /// The session was archived cleanly without permanently closing it (Bugbash #15: keeps
    /// `closed_at` null so `agents.restore` can reopen the same session id).
    Archived,
}

/// An update read as serde's derive reads an internally tagged enum (`#[serde(tag = "t")]`: the same updates, the
/// same refusals), without the buffer the derive reads the whole map into first, the tag being anywhere in it: where
/// the tag comes first, as every writer of an update puts it (serde's tagged serializer writes it first), the
/// variant's fields are read from the rest of the map as they come. Goal 9, plan 01a1a87b2cec step 5: in rt7's calm
/// profile the runners' updates' JSON took 5% of the shards' user time (the net loop's), a third of it the buffer.
/// A tag elsewhere: the map read whole, as the derive would, and the tag taken out of it.
impl<'de> Deserialize<'de> for Update {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(UpdateVisitor)
    }
}

/// [`Update`]'s variants as its tag names them (`rename_all = "snake_case"`), in its order: an unknown one is
/// refused as the derive refuses it ("unknown variant `x`, expected one of ...").
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum UpdateKind {
    Open,
    Closed,
    State,
    Meta,
    Events,
    Changes,
    Stream,
    Reply,
    Inbox,
    Reset,
    ChangesPatch,
    MailFlow,
    Archived,
}

struct UpdateVisitor;

impl<'de> serde::de::Visitor<'de> for UpdateVisitor {
    type Value = Update;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("internally tagged enum Update")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Update, A::Error> {
        use serde::de::Error as _;
        let Some(first) = map.next_key::<String>()? else { return Err(A::Error::missing_field("t")) };
        if first == "t" {
            let kind = map.next_value::<UpdateKind>()?;
            return update_of(kind, serde::de::value::MapAccessDeserializer::new(map));
        }
        let mut rest = serde_json::Map::new();
        rest.insert(first, map.next_value::<serde_json::Value>()?);
        while let Some((key, value)) = map.next_entry::<String, serde_json::Value>()? {
            rest.insert(key, value);
        }
        let kind = rest.remove("t").ok_or_else(|| A::Error::missing_field("t"))?;
        let kind = UpdateKind::deserialize(kind).map_err(A::Error::custom)?;
        update_of(kind, serde_json::Value::Object(rest)).map_err(A::Error::custom)
    }
}

/// The update of variant `kind`, its fields read from `rest` (the map past its tag). Each variant's fields as
/// [`Update`] declares them, with the same defaults: kept in step with it (`tests`, each variant read back).
fn update_of<'de, D: serde::Deserializer<'de>>(kind: UpdateKind, rest: D) -> Result<Update, D::Error> {
    #[derive(Deserialize)]
    struct OpenOf {
        info: Box<super::session::Info>,
        #[serde(default)]
        since: Option<u64>,
    }
    #[derive(Deserialize)]
    struct StateOf {
        state: Box<State>,
    }
    #[derive(Deserialize)]
    struct MetaOf {
        meta: Box<Meta>,
    }
    #[derive(Deserialize)]
    struct EventsOf {
        events: Vec<Event>,
    }
    #[derive(Deserialize)]
    struct ChangesOf {
        files: Vec<super::model::FileChange>,
    }
    #[derive(Deserialize)]
    struct StreamOf {
        id: String,
        text: String,
    }
    #[derive(Deserialize)]
    struct ReplyOf {
        client: String,
        value: serde_json::Value,
    }
    #[derive(Deserialize)]
    struct InboxOf {
        said: Box<super::inbox::Said>,
    }
    #[derive(Deserialize)]
    struct MailFlowOf {
        event: Box<super::admission::FlowEvent>,
    }
    #[derive(Deserialize)]
    struct ResetOf {
        #[serde(default)]
        from: Option<u64>,
    }
    #[derive(Deserialize)]
    struct ChangesPatchOf {
        #[serde(default)]
        set: Vec<super::model::FileChange>,
        #[serde(default)]
        gone: Vec<super::model::FileKey>,
    }
    Ok(match kind {
        UpdateKind::Open => {
            let OpenOf { info, since } = OpenOf::deserialize(rest)?;
            Update::Open { info, since }
        }
        UpdateKind::Closed => {
            serde::de::IgnoredAny::deserialize(rest)?;
            Update::Closed
        }
        UpdateKind::State => Update::State { state: StateOf::deserialize(rest)?.state },
        UpdateKind::Meta => Update::Meta { meta: MetaOf::deserialize(rest)?.meta },
        UpdateKind::Events => Update::Events { events: EventsOf::deserialize(rest)?.events },
        UpdateKind::Changes => Update::Changes { files: ChangesOf::deserialize(rest)?.files },
        UpdateKind::Stream => {
            let StreamOf { id, text } = StreamOf::deserialize(rest)?;
            Update::Stream { id, text }
        }
        UpdateKind::Reply => {
            let ReplyOf { client, value } = ReplyOf::deserialize(rest)?;
            Update::Reply { client, value }
        }
        UpdateKind::Inbox => Update::Inbox { said: InboxOf::deserialize(rest)?.said },
        UpdateKind::MailFlow => Update::MailFlow { event: MailFlowOf::deserialize(rest)?.event },
        UpdateKind::Reset => Update::Reset { from: ResetOf::deserialize(rest)?.from },
        UpdateKind::ChangesPatch => {
            let ChangesPatchOf { set, gone } = ChangesPatchOf::deserialize(rest)?;
            Update::ChangesPatch { set, gone }
        }
        UpdateKind::Archived => {
            serde::de::IgnoredAny::deserialize(rest)?;
            Update::Archived
        }
    })
}

/// How a file was before the agent first changed it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Baseline {
    /// It did not exist.
    Absent,
    Text(String),
    /// Too large to keep: changes to it are counted, not shown.
    TooLarge,
    /// Not known yet: it is the file as it is now with these hunks undone (harnesses that report
    /// patches, not the file before them).
    Reverse(Vec<super::model::Hunk>),
}

/// Largest file content kept as a baseline.
pub const BASELINE_MAX: usize = 2 << 20;
/// Most files tracked in a session's changeset.
const MAX_CHANGED_FILES: usize = 500;

/// Recompute one file's cumulative change (reads the file as it is now; off the event loop).
#[derive(Debug, Clone, PartialEq)]
pub struct ChangeJob {
    pub abs: String,
    pub rel: String,
    pub baseline: Baseline,
    /// Its newest turn ([`Turn`]), by its number, when how the file was as it began is still to be
    /// worked out from the file as it is now: these hunks undone.
    pub turn: Option<(usize, Vec<super::model::Hunk>)>,
}

/// A turn at a file: one who changed it, from how they found it to how the next one to change it
/// did (or, for the latest, how it is now). What one of them changed alone is their turns' changes
/// (`Command::OwnEdits`; docs/agents.md, "One subagent's own edits").
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Turn {
    /// The agent itself ([`super::model::BY_AGENT`]) or a subagent run, as [`super::model::FileChange::by`] names them.
    pub by: String,
    pub before: Began,
}

/// How a file was as one who changed it began a turn at it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Began {
    /// The session's baseline (the first turn's).
    Baseline,
    /// It did not exist.
    Absent,
    Text(#[serde(with = "shared_text")] std::sync::Arc<str>),
    /// Too large to keep, as a baseline is: their part shows as changed, without its lines.
    TooLarge,
    /// Still to work out: the file as its change job finds it, these hunks undone (a harness that
    /// reports patches).
    Reverse(Vec<super::model::Hunk>),
    /// Not kept: the session kept as much as it may ([`OWN_MAX`]), or its harness didn't say how the
    /// file was (a shell command changed it).
    Unkept(Unkept),
}

/// Why how a file was as a turn began isn't kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unkept {
    /// The session keeps [`OWN_MAX`] of them at most.
    Cap,
    /// Its harness didn't say, or it couldn't be worked out.
    Unknown,
}

/// Text shared between a turn and what asks for it, written whole.
mod shared_text {
    pub fn serialize<S: serde::Serializer>(t: &std::sync::Arc<str>, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(t)
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<std::sync::Arc<str>, D::Error> {
        <String as serde::Deserialize>::deserialize(d).map(std::sync::Arc::from)
    }
}

/// Most a session keeps of its files as they were when one who changed them began a turn (the
/// first turn's, its baseline, aside): past it, one's own edits of a file show one by one from its
/// events.
pub const OWN_MAX: usize = 64 << 20;
/// Most turns kept per file: past them, nobody's own edits of it are known.
const MAX_TURNS: usize = 256;

/// What one who changed files did to those another changed too ([`Core::ask_own`]): for each, its
/// turns at it, each from how it found the file to how the next one did ([`After`]).
#[derive(Debug, Clone, PartialEq)]
pub struct OwnAsk {
    pub by: String,
    pub files: Vec<OwnFile>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OwnFile {
    pub abs: String,
    /// The session's change to it: its place, its path and who changed it.
    pub change: super::model::FileChange,
    /// Its turns: how it found the file, and how it left it; or why they aren't all known.
    pub turns: Result<Vec<(Began, After)>, Unkept>,
}

/// How one left a file at the end of a turn.
#[derive(Debug, Clone, PartialEq)]
pub enum After {
    /// As the next one found it.
    Next(Began),
    /// As it is now: the latest to change it.
    Now,
}

/// `by`'s turns at a file whose turns are `turns` and baseline `baseline`: how they found it, how
/// they left it. Not all known: why.
fn own_turns(turns: &[Turn], by: &str, baseline: Option<&Baseline>) -> Result<Vec<(Began, After)>, Unkept> {
    let known = |b: &Began| match b {
        Began::Unkept(why) => Err(*why),
        Began::Reverse(_) => Err(Unkept::Unknown),
        _ => Ok(()),
    };
    let mut out = Vec::new();
    for (i, t) in turns.iter().enumerate().filter(|(_, t)| t.by == by) {
        let before = match &t.before {
            Began::Baseline => match baseline {
                Some(Baseline::Absent) => Began::Absent,
                Some(Baseline::Text(s)) => Began::Text(s.as_str().into()),
                Some(Baseline::TooLarge) => Began::TooLarge,
                Some(Baseline::Reverse(_)) | None => Began::Unkept(Unkept::Unknown),
            },
            b => b.clone(),
        };
        known(&before)?;
        let after = match turns.get(i + 1) {
            Some(next) => {
                known(&next.before)?;
                After::Next(next.before.clone())
            }
            None => After::Now,
        };
        out.push((before, after));
    }
    Ok(out)
}

/// A go-back operation done by kiln (`harness::goback`) where a harness lacks it natively.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoBackOp {
    /// Undo the prompt and everything after it: the conversation and the file changes.
    Rewind,
    /// Undo the file changes made since the prompt; keep the conversation.
    RewindFiles,
    /// A new session with the conversation up to the end of the prompt's turn.
    Branch,
    /// A new session with the whole conversation.
    Fork,
}

/// Something only the session (which owns the process) can do, asked for by an adapter.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// Start the harness again, continuing its session from `resume_at` (a rewind).
    Restart { resume_at: Option<String> },
    /// The go-back (rewind, restore files, branch, fork) that `harness::goback` does where the
    /// harness has none of its own: `event` is the prompt it goes back to (empty for a fork).
    GoBack { op: GoBackOp, event: String },
    /// From its next start the harness may skip every permission check: a person chose a mode
    /// that turns checks off, which it was not started able to use.
    AllowBypass,
    /// Start a new session that branches off this one at `resume_at`.
    Branch { resume: String, resume_at: Option<String> },
    /// Run the harness's own CLI beside the session (`mcp add ...`), in its directory and
    /// environment. Its exit and output come back to the adapter (`run_done`) under `job`.
    Run { job: String, args: Vec<String> },
    /// Answer `client` with the first of these files that can be read (`{"content", "path"}`),
    /// or `{"error"}`.
    Read { client: String, paths: Vec<String> },
    /// Answer `client` with what one who changed files did to them alone (`Command::OwnEdits`),
    /// worked out off the event loop (`super::diff::own_edits`).
    Own { client: String, ask: OwnAsk },
    /// Read the end of the harness's own transcript of `session` (Claude Code's, under its
    /// configuration directory `config`). The lines come back as a run's end (`run_done`, code 0,
    /// one record a line; code 1 when it can't be read) under `job`.
    TranscriptTail { job: String, config: String, session: String, bytes: u64 },
    /// Make a GET request to a sign-in callback the harness listens for on this machine's
    /// loopback (a browser on another device cannot reach it). Only loopback addresses are
    /// fetched. Its result comes back as a run's end (`run_done`) under `job`.
    Fetch { job: String, url: String },
    /// Stop a process the harness started and cannot stop itself (a terminal Codex left
    /// running): the newest process under the harness whose command line runs `command`, with
    /// everything it started. The outcome comes back as a run's end (`run_done`, code 0: stopped).
    Kill { job: String, command: String },
    /// Keep the session's folder as it is now in a hidden git ref (the pause that started at `at`
    /// gets it as `Pause::checkpoint`), when the folder is a repository. Nothing in the folder,
    /// its index or its branches changes.
    Checkpoint { at: i64 },
    /// Antigravity's file work, done off the event loop with the session's attachments folder
    /// (agy-t3code A36, A48): `work.run`'s answer comes back as a run's end (`run_done`, code 0)
    /// under `job`.
    AgyFiles { job: String, work: super::acp::AgyWork },
    /// Stop the harness's process, its exit then taken as any other: SIGTERM to its process group,
    /// then SIGKILL a second later where `force` and any of it lives on (agy-t3code A59).
    Stop { force: bool },
    /// Read Antigravity's usage limits from Google for its sign-in `method` (agy-t3code A55):
    /// `fresh`, a new read; else a good result kept will do. The result comes back as a run's end
    /// (`run_done`) under `harness::agy_quota::JOB`.
    AgyLimits { method: String, fresh: bool },
}

/// The output of a task kiln keeps itself (a harness that streams it rather than writing a
/// file): the last `TASK_OUTPUT_MAX` bytes, and how many there have been.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TaskOutput {
    pub data: VecDeque<u8>,
    /// Bytes appended so far (the offset just past the newest).
    pub total: u64,
}

/// Most output kept per task.
pub const TASK_OUTPUT_MAX: usize = 256 * 1024;

impl TaskOutput {
    pub fn append(&mut self, bytes: &[u8]) {
        self.data.extend(bytes);
        let excess = self.data.len().saturating_sub(TASK_OUTPUT_MAX);
        self.data.drain(..excess);
        self.total = self.total.saturating_add(bytes.len() as u64);
    }

    /// What came after `since` (all that is kept when `since` is older than that), and the offset
    /// to ask from next.
    pub fn since(&self, since: u64) -> (Vec<u8>, u64, bool) {
        let first = self.total.saturating_sub(self.data.len() as u64);
        let from = since.max(first);
        let skip = usize::try_from(from - first).unwrap_or(usize::MAX);
        (self.data.iter().skip(skip).copied().collect(), self.total, since < first)
    }
}

/// Work the brain does off the event loop and feeds back: e.g. reading a file to show what an
/// edit would change.
#[derive(Debug, Clone, PartialEq)]
pub struct PreviewJob {
    pub approval: String,
    pub cwd: String,
    pub tool: String,
    pub input: serde_json::Value,
    /// Where its harness sees its project, isolated (`sandbox::isolated::Seen`): the file it names is
    /// read where the machine has it.
    pub seen: Option<crate::sandbox::isolated::Seen>,
}

/// A tag of one run of a harness's adapter: the ids of the events it makes carry it, so a harness
/// started again (after a crash, or on another machine after a move) never takes the ids of an
/// earlier run's, which would put what it says over what was said before.
pub fn run_tag() -> String {
    crate::util::new_id().chars().skip(20).collect()
}

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize)]
pub enum SkillRefresh {
    #[default]
    Current,
    InstalledChanged,
    ProviderChanged,
    Both,
}

impl SkillRefresh {
    pub fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Current, event) | (event, Self::Current) => event,
            (Self::InstalledChanged, Self::InstalledChanged) => Self::InstalledChanged,
            (Self::ProviderChanged, Self::ProviderChanged) => Self::ProviderChanged,
            _ => Self::Both,
        }
    }
    pub fn apply(self, bridge: &mut crate::skills::bridge::Session) {
        if matches!(self, Self::InstalledChanged | Self::Both) { bridge.changed(); }
        if matches!(self, Self::ProviderChanged | Self::Both) { bridge.provider_ready(); }
    }
}

/// Keeps `State` small on the wire and in the conversation store: queued attachments live on disk
/// (`path`) and never carry multi-MB `data_base64` payloads inside `Update::State`.
fn strip_inline_attachments(state: &mut State) {
    for item in &mut state.queue {
        for a in &mut item.attachments {
            a.data_base64.clear();
        }
    }
    for t in &mut state.tasks {
        for item in &mut t.queue {
            for a in &mut item.attachments {
                a.data_base64.clear();
            }
        }
    }
}

/// An image file on disk to base64-encode into a queued stdin JSON line right before writing to
/// the harness (`session::flush`), so multi-MB image bytes never live inside `State` or
/// `Update::State`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingImage {
    /// Index into `Core::writes` of the JSON line holding this image block.
    pub write_idx: usize,
    /// RFC 6901 JSON pointer to the `"data"` string field inside that JSON line.
    pub pointer: String,
    /// Path on disk to read and base64-encode off the executor shard.
    pub path: String,
}

pub struct Core {
    /// The agent session it is (kiln's id): headroom holds and lets in work by it.
    pub session_id: String,
    /// W20-R01: this Codex process acknowledged its session-local installed skill roots.
    /// Ephemeral: an adopted/older process safely receives portable instructions until acknowledged.
    pub installed_skill_roots: bool,
    pub skill_bridge: std::sync::Arc<parking_lot::Mutex<crate::skills::bridge::Session>>,
    pub skill_refresh: SkillRefresh,
    skill_advertised: Option<(String, bool)>,
    /// The catalogue the provider's system prompt says (Antigravity's, agy-t3code A31), none where it says none,
    /// and that its session opened so, for the bridge to know with its next prompt.
    pub skill_system: Option<(String, bool)>,
    pub skill_told: bool,
    skill_projections: Vec<crate::skills::bridge::Projection>,
    pub state: State,
    pub input: Option<super::admission::Input>,
    pub input_receipts: Vec<super::admission::Receipt>,
    pub input_stages: Vec<String>,
    pub input_retained: Vec<String>,
    pub input_replay: super::admission::Replay,
    pub input_handoff_proofs: Vec<super::admission::HandoffProof>,
    pub input_legacy_flights: Vec<super::admission::LegacyFlight>,
    /// mc_attention (01a199e1b177752e84dad5dc990e6a15): Reach owns these
    /// lifecycles. A provider's task inventory or exit cannot end them.
    pub(crate) owned_reach: HashMap<String, Task>,
    pub meta: Meta,
    events: VecDeque<Event>,
    /// id → seq of every event still kept.
    index: HashMap<String, u64>,
    next_seq: u64,
    /// Updates not yet sent, in order.
    pub out: Vec<Update>,
    /// Lines for the harness's stdin.
    pub writes: Vec<String>,
    /// On-disk images to splice into `writes` in `session::flush`.
    write_images: Vec<PendingImage>,
    pub previews: Vec<PreviewJob>,
    state_dirty: bool,
    meta_dirty: bool,
    /// Streaming text not yet flushed, by event id (coalesced).
    stream: Vec<(String, String)>,
    /// Events changed since the last flush, by id (coalesced).
    changed: Vec<String>,
    /// Files the agent changed, as they were before its first change (absolute paths).
    pub baselines: HashMap<String, Baseline>,
    /// Files whose cumulative change must be recomputed.
    pub change_jobs: Vec<ChangeJob>,
    changing: HashSet<String>,
    /// The changeset: one entry per file that differs from its baseline (absolute path keys).
    changes: std::collections::BTreeMap<String, super::model::FileChange>,
    changes_dirty: bool,
    /// Who changed each file, in the order they first did ([`super::model::FileChange::by`]).
    by: HashMap<String, Vec<String>>,
    /// Who changed each file in turn, and how each found it ([`Turn`]); None for a file with more
    /// turns than are kept ([`MAX_TURNS`]).
    turns: HashMap<String, Option<Vec<Turn>>>,
    /// Bytes of files kept in `turns` ([`OWN_MAX`] at most).
    own_kept: usize,
    /// How the file the adapter says next it changed was before this edit ([`Core::note_baseline`]):
    /// a turn it begins starts from it.
    edit_before: Option<(String, Baseline)>,
    /// The folders it has worked in, the first it had first: their files are this project's
    /// ([`super::whose`]).
    folders: Vec<String>,
    /// What the session has to do for the adapter (restart, branch).
    pub effects: Vec<Effect>,
    /// Output of tasks kiln keeps itself, by task id (not sent with the state).
    pub task_output: HashMap<String, TaskOutput>,
    /// The timeline was cut (a rewind): viewers start over from a snapshot.
    reset: bool,
    /// Its timeline is the conversation store's as the store has it (it started again from it,
    /// [`Core::restore`]): its announcement needn't write the store it again.
    pub stored: bool,
    /// kiln's queue waits: the session goes on in another harness once the turn under way ends,
    /// and what is queued goes to that one.
    pub hold: bool,
    /// The harness running now (its name): new events say so (`Event::by`).
    pub harness: Option<String>,
    /// A limit another session on the account reached, asked of the harness before it holds this
    /// one too (`pause::account_hold`).
    pub limit_ask: Option<super::pause::Ask>,
    /// Whether it may go to work now: room on its machine for one more agent at work (at work
    /// already, it may), as its host keeps it (`super::limit`). None (a core of no machine's): it
    /// may.
    pub room: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>,
    /// The id of its opening prompt when an agent started it (`Spec::parent`): that agent's words,
    /// not a person's, whatever its harness says back (`Core::origin_of`).
    pub agent_opening: Option<String>,
}

impl Default for Core {
    fn default() -> Self {
        Self::new()
    }
}

/// A session's core written out whole, for this process's next image (an in-place upgrade): the
/// session goes on there, with the same harness process, where it was.
#[derive(Debug, Serialize, Deserialize)]
pub struct Frozen {
    state: State,
    #[serde(default)]
    skill_advertised: Option<(String, bool)>,
    #[serde(default)]
    skill_system: Option<(String, bool)>,
    #[serde(default)]
    skill_told: bool,
    #[serde(default)]
    skill_refresh: SkillRefresh,
    #[serde(default)]
    skill_projections: Vec<crate::skills::bridge::Projection>,
    #[serde(default)]
    input_receipts: Vec<super::admission::Receipt>,
    #[serde(default)]
    input_stages: Vec<String>,
    #[serde(default)]
    input_retained: Vec<String>,
    #[serde(default)]
    input_replay: super::admission::Replay,
    #[serde(default)]
    input_handoff_proofs: Vec<super::admission::HandoffProof>,
    #[serde(default)]
    input_legacy_flights: Vec<super::admission::LegacyFlight>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    owned_reach: HashMap<String, Task>,
    meta: Meta,
    events: Vec<Event>,
    next_seq: u64,
    baselines: HashMap<String, Baseline>,
    changes: std::collections::BTreeMap<String, super::model::FileChange>,
    /// Who changed each file in turn (`Core::turns`); none from an image before them.
    #[serde(default)]
    turns: HashMap<String, Option<Vec<Turn>>>,
    /// Task output kiln keeps itself: its bytes (base64), and how many there have been.
    task_output: HashMap<String, (String, u64)>,
    stream: Vec<(String, String)>,
    changed: Vec<String>,
    /// Updates not sent yet, and lines for the harness not written yet: the next image sends them.
    out: Vec<Update>,
    writes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    write_images: Vec<PendingImage>,
    hold: bool,
    harness: Option<String>,
}

impl Frozen {
    pub(super) fn epoch(&self) -> u64 { self.state.epoch }

    /// The depth its input learned: where its depth starts in the next image (W20 learned depth).
    pub fn learned_depth(&self) -> Option<usize> {
        super::admission::learned_depth(&self.state)
    }

    /// The exact source timeline signed before a native journal changes ownership.
    #[cfg(any(unix, test))]
    pub(crate) fn handover_source(&self) -> (u64, &[Event]) {
        (self.state.epoch, &self.events)
    }

    pub(super) fn transfer_epoch(&mut self, from: u64, to: u64) -> Result<(), String> {
        if self.state.epoch != from || from.checked_add(1) != Some(to) { return Err("native handover snapshot does not match its exact source/destination epoch".into()); }
        self.state.epoch = to;
        self.state.learned_depth = super::admission::learned_depth(&self.state);
        self.state.admission = None;
        Ok(())
    }

    pub(in crate::harness) fn restart_after_transfer(mut self, from: u64, to: u64) -> Result<super::session::Seed, String> {
        if self.state.epoch != from || !(to == from || from.checked_add(1) == Some(to)) { return Err("native recovery snapshot does not match its exact ownership epoch".into()); }
        self.state.epoch = to;
        self.state.status = Status::Exited;
        self.state.manual_resume = true;
        self.state.learned_depth = super::admission::learned_depth(&self.state);
        self.state.admission = None;
        Ok(super::session::Seed { events: self.events, state: self.state, items: None, from: String::new(), from_cwd: String::new(), picks_up: false, note: None, restored: true, synced: None, local: true })
    }
}


impl Core {
    pub fn new() -> Self {
        Self {
            session_id: String::new(),
            installed_skill_roots: false,
            skill_bridge: std::sync::Arc::new(parking_lot::Mutex::new(crate::skills::bridge::Session::default())),
            skill_refresh: SkillRefresh::Current,
            skill_advertised: None,
            skill_system: None,
            skill_told: false,
            skill_projections: Vec::new(),
            state: State::default(),
            input: None,
            input_receipts: Vec::new(),
            input_stages: Vec::new(),
            input_retained: Vec::new(),
            input_replay: super::admission::Replay::Waiting,
            input_handoff_proofs: Vec::new(),
            input_legacy_flights: Vec::new(),
            owned_reach: HashMap::new(),
            meta: Meta::default(),
            events: VecDeque::new(),
            index: HashMap::new(),
            next_seq: 1,
            out: Vec::new(),
            writes: Vec::new(),
            write_images: Vec::new(),
            previews: Vec::new(),
            state_dirty: true,
            meta_dirty: true,
            stream: Vec::new(),
            changed: Vec::new(),
            baselines: HashMap::new(),
            change_jobs: Vec::new(),
            changing: HashSet::new(),
            changes: std::collections::BTreeMap::new(),
            changes_dirty: false,
            by: HashMap::new(),
            turns: HashMap::new(),
            own_kept: 0,
            edit_before: None,
            folders: Vec::new(),
            effects: Vec::new(),
            task_output: HashMap::new(),
            reset: false,
            stored: false,
            hold: false,
            harness: None,
            limit_ask: None,
            room: None,
            agent_opening: None,
        }
    }

    /// Whether it may go to work now ([`Core::room`]): its state says since when it waits for room
    /// (`State::room_wait`), and that it no longer does once it may.
    pub fn has_room(&mut self) -> bool {
        if !self.input_ready() { return false; }
        let Some(room) = &self.room else { return true };
        let ok = room();
        let wait = if ok { None } else { Some(self.state.room_wait.unwrap_or_else(Self::now)) };
        if self.state.room_wait != wait {
            self.state.room_wait = wait;
            self.touch_state();
        }
        ok
    }

    pub fn input_ready(&self) -> bool { self.input.as_ref().is_none_or(|input| input.controller.lock().writes_ready()) }

    /// Everything in it, for this process's next image ([`Core::thaw`]).
    pub fn freeze(&self) -> Frozen {
        use base64::Engine as _;
        Frozen {
            state: self.state.clone(),
            skill_advertised: self.skill_advertised.clone(),
            skill_system: self.skill_system.clone(),
            skill_told: self.skill_told,
            skill_refresh: self.skill_refresh,
            skill_projections: self.skill_projections.clone(),
            input_receipts: self.input_receipts.clone(),
            input_stages: self.input_stages.clone(),
            input_retained: self.input_retained.clone(),
            input_replay: self.input_replay,
            input_handoff_proofs: self.input_handoff_proofs.clone(),
            input_legacy_flights: self.input_legacy_flights.clone(),
            owned_reach: self.owned_reach.clone(),
            meta: self.meta.clone(),
            events: self.events.iter().cloned().collect(),
            next_seq: self.next_seq,
            baselines: self.baselines.clone(),
            changes: self.changes.clone(),
            turns: self.turns.clone(),
            task_output: self.task_output.iter().map(|(id, t)| (id.clone(), (base64::engine::general_purpose::STANDARD.encode(t.data.iter().copied().collect::<Vec<u8>>()), t.total))).collect(),
            stream: self.stream.clone(),
            changed: self.changed.clone(),
            out: self.out.clone(),
            writes: self.writes.clone(),
            write_images: self.write_images.clone(),
            hold: self.hold,
            harness: self.harness.clone(),
        }
    }

    /// The core a previous image of this process froze ([`Core::freeze`]), whole. What it hadn't
    /// sent yet goes out with the next flush; viewers get it all again from the session's
    /// announcement.
    pub fn thaw(f: Frozen) -> Self {
        use base64::Engine as _;
        let mut c = Self::new();
        c.index = f.events.iter().map(|e| (e.id.clone(), e.seq)).collect();
        c.events = f.events.into();
        c.next_seq = f.next_seq;
        c.state = f.state;
        c.skill_bridge = std::sync::Arc::new(parking_lot::Mutex::new(crate::skills::bridge::Session::restore(f.skill_advertised.clone(), f.skill_system.clone())));
        c.skill_advertised = f.skill_advertised;
        c.skill_system = f.skill_system;
        c.skill_told = f.skill_told;
        c.skill_refresh = f.skill_refresh;
        c.skill_projections = f.skill_projections;
        c.input_receipts = f.input_receipts;
        c.input_stages = f.input_stages;
        c.input_retained = f.input_retained;
        c.input_replay = f.input_replay;
        c.input_handoff_proofs = f.input_handoff_proofs;
        c.input_legacy_flights = f.input_legacy_flights;
        c.owned_reach = f.owned_reach;
        c.sync_owned_reach();
        c.meta = f.meta;
        c.baselines = f.baselines;
        c.by = f.changes.iter().filter(|(_, ch)| !ch.by.is_empty()).map(|(abs, ch)| (abs.clone(), ch.by.clone())).collect();
        c.changes = f.changes;
        c.changes_dirty = !c.changes.is_empty();
        c.own_kept = f.turns.values().flatten().flatten().map(|t| if let Began::Text(s) = &t.before { s.len() } else { 0 }).sum();
        c.turns = f.turns;
        c.task_output = f
            .task_output
            .into_iter()
            .map(|(id, (data, total))| (id, TaskOutput { data: base64::engine::general_purpose::STANDARD.decode(data).unwrap_or_default().into(), total }))
            .collect();
        c.stream = f.stream;
        c.changed = f.changed;
        c.out = f.out;
        c.writes = f.writes;
        c.write_images = f.write_images;
        c.hold = f.hold;
        c.harness = f.harness;
        // An older image kept every task: the first state this one sends must fit a frame.
        for id in bound_tasks(&mut c.state.tasks) {
            c.task_output.remove(&id);
        }
        c
    }

    /// Take over the timeline and state the session had on another machine (it moved here): its
    /// events as they were (ids, order, times, who said them), its queue, todos and title. What
    /// belonged to the process over there (its tasks, a turn's state) stays there.
    pub fn adopt(&mut self, events: Vec<Event>, state: State) {
        self.take_in(events, state);
        self.reset = true;
    }

    /// Go on from the timeline and state the conversation store kept of this session (it starts
    /// again on this machine). Its events go out again only when their numbers had to change (the
    /// store lacked some of them): else the store has them as they are, and the server's copy
    /// gets what it lacks when the session's stream starts (`crate::wire::sums`). True: they kept
    /// their numbers.
    pub fn restore(&mut self, events: Vec<Event>, state: State) -> bool {
        let kept = self.take_in(events, state);
        self.reset = !kept;
        self.stored = kept;
        kept
    }

    /// The timeline and state as [`Core::adopt`] and [`Core::restore`] take them in: whether the
    /// events kept their numbers.
    fn take_in(&mut self, mut events: Vec<Event>, state: State) -> bool {
        // A conversation cleared since: what came before it is history, not the timeline.
        if let Some(from) = state.cleared {
            events.retain(|e| e.seq >= from);
        }
        let first = events.first().map_or(1, |e| e.seq.max(1));
        let mut kept = true;
        // Numbers stay contiguous: an event's place is found from its number.
        self.events = events
            .into_iter()
            .enumerate()
            .map(|(i, mut e)| {
                let seq = first + i as u64;
                kept &= e.seq == seq;
                e.seq = seq;
                e
            })
            .collect();
        self.index = self.events.iter().map(|e| (e.id.clone(), e.seq)).collect();
        self.next_seq = self.events.back().map_or(1, |e| e.seq + 1).max(state.cleared.unwrap_or(1));
        let cwd = std::mem::take(&mut self.state.cwd);
        let harness_session = self.state.harness_session.take();
        self.state = state;
        self.state.cwd = cwd;
        self.state.harness_session = harness_session;
        self.state.status = super::model::Status::Starting;
        self.state.turn_started = None;
        self.state.approvals.clear();
        self.state.tasks.clear();
        self.state.exit = None;
        self.state.activity = None;
        self.state.compacting = None;
        self.state.doing = None;
        self.state.switching = None;
        self.changed.clear();
        self.stream.clear();
        self.state_dirty = true;
        self.meta_dirty = true;
        kept
    }

    /// Drop `id` and every event after it (a rewind); viewers get the timeline again.
    pub fn truncate_from(&mut self, id: &str) {
        let Some(seq) = self.index.get(id).copied() else { return };
        while self.events.back().is_some_and(|e| e.seq >= seq) {
            if let Some(e) = self.events.pop_back() {
                self.index.remove(&e.id);
            }
        }
        // Sequence numbers stay contiguous: an event's place is found from its number.
        self.next_seq = seq;
        self.changed.clear();
        self.stream.clear();
        self.reset = true;
        self.state_dirty = true;
    }

    /// The conversation starts over (`/clear`): the timeline empties and its numbers go on. What
    /// it held stays history, as events dropped to bound memory do: viewers get the timeline
    /// again, the store keeps the events, and a timeline taken up again leaves them out.
    pub fn clear(&mut self) {
        self.events.clear();
        self.index.clear();
        self.changed.clear();
        self.stream.clear();
        self.state.cleared = Some(self.next_seq);
        self.state.dropped = 0;
        self.reset = true;
        self.state_dirty = true;
    }

    /// Set a control's live value (sent with the state).
    pub fn set_control(&mut self, id: &str, value: serde_json::Value) {
        if self.state.control_values.get(id) != Some(&value) {
            self.state.control_values.insert(id.to_owned(), value);
            self.state_dirty = true;
        }
    }

    /// The agent is about to change (or just changed) `abs`; `before` is how it was. The first is
    /// its baseline: the changeset is relative to how the file was before the session. A later one
    /// is where a turn the edit begins starts from ([`Turn`]).
    pub fn note_baseline(&mut self, abs: &str, before: Baseline) {
        if self.baselines.contains_key(abs) {
            // How it was before this edit: a turn the edit begins starts from it.
            self.edit_before = Some((abs.to_owned(), before));
            return;
        }
        if self.baselines.len() >= MAX_CHANGED_FILES {
            return;
        }
        self.baselines.insert(abs.to_owned(), before);
    }

    /// Recompute `abs` (shown as `rel`) once the brain gets to it, `by` having changed it: the agent
    /// itself ([`super::model::BY_AGENT`]) or a subagent run of its harness's.
    pub fn want_change(&mut self, abs: &str, rel: &str, by: &str) {
        let before = self.edit_before.take().filter(|(a, _)| a == abs).map(|(_, b)| b);
        let Some(baseline) = self.baselines.get(abs).cloned() else { return };
        let who = self.by.entry(abs.to_owned()).or_default();
        if !who.iter().any(|w| w == by) {
            who.push(by.to_owned());
        }
        let turn = self.take_turn(abs, by, before);
        self.change_jobs.retain(|j| j.abs != abs);
        self.change_jobs.push(ChangeJob { abs: abs.to_owned(), rel: rel.to_owned(), baseline, turn });
    }

    /// `by` changed `abs`, which was `before` as they did when its harness said: a turn of theirs
    /// begins unless the last was theirs. Returns the turn to work out how it began from the file
    /// (its change job's), when that's still to do.
    fn take_turn(&mut self, abs: &str, by: &str, before: Option<Baseline>) -> Option<(usize, Vec<super::model::Hunk>)> {
        let slot = self.turns.entry(abs.to_owned()).or_insert_with(|| Some(Vec::new()));
        let turns = slot.as_mut()?;
        if let Some(last) = turns.last() {
            if last.by == by {
                return None;
            }
            if turns.len() >= MAX_TURNS {
                *slot = None;
                return None;
            }
        }
        let began = if turns.is_empty() {
            Began::Baseline
        } else {
            match before {
                Some(Baseline::Absent) => Began::Absent,
                Some(Baseline::TooLarge) => Began::TooLarge,
                Some(Baseline::Reverse(hunks)) => Began::Reverse(hunks),
                Some(Baseline::Text(t)) if self.own_kept + t.len() <= OWN_MAX => {
                    self.own_kept += t.len();
                    Began::Text(t.into())
                }
                Some(Baseline::Text(_)) => Began::Unkept(Unkept::Cap),
                None => Began::Unkept(Unkept::Unknown),
            }
        };
        let work = if let Began::Reverse(h) = &began { Some((turns.len(), h.clone())) } else { None };
        turns.push(Turn { by: by.to_owned(), before: began });
        work
    }

    /// What a file's change job found ([`super::diff::placed_change`]).
    pub fn found(&mut self, abs: &str, found: super::diff::Found) {
        if let Some((n, began)) = found.turn {
            self.set_turn(abs, n, began);
        }
        self.set_change(abs, found.change, found.baseline);
    }

    /// How a file was as its turn `n` began, worked out by its change job ([`ChangeJob::turn`]).
    pub fn set_turn(&mut self, abs: &str, n: usize, found: Baseline) {
        let Some(turn) = self.turns.get_mut(abs).and_then(Option::as_mut).and_then(|t| t.get_mut(n)) else { return };
        if !matches!(turn.before, Began::Reverse(_)) {
            return;
        }
        turn.before = match found {
            Baseline::Absent => Began::Absent,
            Baseline::TooLarge => Began::TooLarge,
            Baseline::Text(t) if self.own_kept + t.len() <= OWN_MAX => {
                self.own_kept += t.len();
                Began::Text(t.into())
            }
            Baseline::Text(_) => Began::Unkept(Unkept::Cap),
            Baseline::Reverse(_) => Began::Unkept(Unkept::Unknown),
        };
    }

    /// Bytes kept of files as turns began at them ([`OWN_MAX`] at most).
    pub fn own_kept(&self) -> usize {
        self.own_kept
    }

    /// How `by` left the files it changed in its repository's working trees (Compare's agent
    /// points, `crate::workspace::git::Point::Agent`): each as the next one to change it found it,
    /// or as it is now where `by` was the latest, or where how it left it isn't known.
    pub fn version_of(&self, by: &str) -> Vec<crate::workspace::git::LeftFile> {
        use crate::workspace::git::{Left, LeftFile};
        let mut out = Vec::new();
        for (abs, change) in &self.changes {
            if change.tree.is_none() || !change.by.iter().any(|b| b == by) {
                continue;
            }
            let after = match self.turns.get(abs) {
                Some(Some(turns)) => turns.iter().rposition(|t| t.by == by).and_then(|i| turns.get(i + 1)).map(|t| &t.before),
                _ => None,
            };
            let left = match after {
                Some(Began::Text(t)) => Left::Text(t.clone()),
                Some(Began::Absent) => Left::Absent,
                _ => Left::Now,
            };
            out.push(LeftFile { path: change.path.clone(), abs: abs.clone(), left });
        }
        out
    }

    /// Ask, off the event loop, what `by` did alone to each file they changed that another did too
    /// (`Command::OwnEdits`): answered to `client` (`super::diff::own_edits`). Files only they
    /// changed need nothing: their change is the session's.
    pub fn ask_own(&mut self, client: String, by: &str) {
        let mut files = Vec::new();
        for (abs, change) in &self.changes {
            if change.by.len() < 2 || !change.by.iter().any(|b| b == by) {
                continue;
            }
            let turns = match self.turns.get(abs) {
                Some(Some(turns)) => own_turns(turns, by, self.baselines.get(abs)),
                // More turns than are kept, or none from before a restart.
                Some(None) | None => Err(Unkept::Unknown),
            };
            files.push(OwnFile { abs: abs.clone(), change: change.clone(), turns });
        }
        self.effects.push(Effect::Own { client, ask: OwnAsk { by: by.to_owned(), files } });
    }

    /// Only one recomputation per file runs; later edits wait as its latest pending job.
    pub fn take_change_jobs(&mut self) -> Vec<ChangeJob> {
        self.change_jobs.extract_if(.., |j| !self.changing.contains(&j.abs)).collect()
    }

    pub fn start_change(&mut self, abs: &str) {
        self.changing.insert(abs.to_owned());
    }

    /// A file's cumulative change, recomputed (None: it is back to how it was), and its baseline
    /// when the recomputation had to work it out.
    pub fn set_change(&mut self, abs: &str, mut change: Option<super::model::FileChange>, resolved: Option<Baseline>) {
        self.changing.remove(abs);
        if let Some(b) = resolved {
            self.baselines.insert(abs.to_owned(), b);
        }
        if let Some(next) = self.change_jobs.iter_mut().find(|j| j.abs == abs) {
            if let Some(b) = self.baselines.get(abs) {
                next.baseline.clone_from(b);
            }
            return;
        }
        if let Some(c) = change.as_mut() {
            c.by = self.by.get(abs).cloned().unwrap_or_default();
            if let Some(before) = self.changes.get(abs) {
                // Recomputing the same diff does not make it a newer change.
                let at = c.at;
                c.at = before.at;
                if *c == *before {
                    return;
                }
                c.at = at;
            }
        } else if !self.changes.contains_key(abs) {
            return;
        }
        match change {
            Some(c) => {
                self.changes.insert(abs.to_owned(), c);
            }
            None => {
                self.changes.remove(abs);
            }
        }
        // What it changed is this project's files (the Changes tab's scope at first): the person's
        // elsewhere and the agents' own are in the changeset, not in these counts.
        let project = |c: &&super::model::FileChange| c.place.is_none_or(|p| p == super::model::FilePlace::Project);
        let s = &mut self.state;
        s.files_changed = u32::try_from(self.changes.values().filter(project).count()).unwrap_or(u32::MAX);
        s.lines_added = self.changes.values().filter(project).map(|c| c.added).sum();
        s.lines_removed = self.changes.values().filter(project).map(|c| c.removed).sum();
        // Its work is in the working tree of its latest change in one (a worktree it went into, or
        // its folder's own): a scratch file elsewhere doesn't move it.
        s.tree = self.changes.values().filter(|c| c.tree.is_some()).max_by_key(|c| c.at).and_then(|c| c.tree.clone());
        self.changes_dirty = true;
        self.state_dirty = true;
    }

    pub fn changes(&self) -> Vec<super::model::FileChange> {
        self.changes.values().cloned().collect()
    }

    /// It works in `dir` (its folder now): kept among the folders it has worked in.
    pub fn note_folder(&mut self, dir: &str) {
        if !dir.is_empty() && !self.folders.iter().any(|f| f == dir) {
            self.folders.push(dir.to_owned());
        }
    }

    /// The folders it has worked in, the first it had first.
    pub fn folders(&self) -> &[String] {
        &self.folders
    }

    pub fn now() -> i64 {
        crate::util::now_ms()
    }

    /// A message went to the agent, saying `text`: one kiln sent to keep it going counts toward
    /// `State::kept`; anyone else's starts the count again. One of kiln's own is noted given
    /// (`State::given`), with what it said then, in the state that shows it gone from the queue.
    pub fn note_sent(&mut self, client_id: &str, text: &str) {
        if let Some(input) = &self.input && input.controller.lock().stage(client_id, super::admission::Stage::ProviderFlight).is_ok() && !self.input_stages.iter().any(|id| id == client_id) { self.input_stages.push(client_id.to_owned()); }
        let kept = if client_id.starts_with(KEEP_ID) { self.state.kept.saturating_add(1) } else { 0 };
        if kept != self.state.kept {
            self.state.kept = kept;
            self.touch_state();
        }
        if super::queued::own(client_id) && !self.state.given.iter().any(|g| g.id == client_id) {
            super::queued::note_given(&mut self.state.given, client_id, super::queued::stable(text));
            self.touch_state();
        }
    }

    pub fn skills_changed(&mut self) { self.skill_refresh = self.skill_refresh.merge(SkillRefresh::InstalledChanged); }

    /// The provider's session opened with the catalogue `standing` in its system prompt (its revision, and
    /// whether it says any skill), or with none there: its prompts say what isn't there.
    pub fn skills_told(&mut self, standing: Option<(String, bool)>) {
        self.skill_system = standing;
        self.skill_told = true;
    }

    pub fn skills_provider_ready(&mut self) {
        self.skill_refresh = self.skill_refresh.merge(SkillRefresh::ProviderChanged);
        self.skill_advertised = None;
        self.input_replay = super::admission::Replay::ProviderReady;
    }

    /// A native refusal leaves the existing body and lease retriable. It is neither delivered
    /// nor an archival cancellation, and a refusal cannot trigger its own immediate retry.
    pub fn input_retained(&mut self, message: &str) -> bool {
        let known = self.input.as_ref().is_some_and(|input| input.controller.lock().lease(message).is_some()) || self.input_legacy_flights.iter().any(|flight| flight.id == message);
        if !known { return false; }
        if !self.input_retained.iter().any(|id| id == message) { self.input_retained.push(message.to_owned()); }
        self.input_replay = super::admission::Replay::Waiting;
        self.state.delivery.insert(message.to_owned(), super::model::Delivery::Queued);
        self.touch_state();
        true
    }

    pub fn skills_delivered(&mut self, projections: Vec<crate::skills::bridge::Projection>, advertised: Option<(String, bool)>) {
        self.skill_advertised = advertised;
        self.skill_projections(projections);
    }

    /// Store only exact emitted provenance, beside originals already retained by the timeline.
    /// A later human message containing the same literal tags has another client identity.
    pub fn skill_projections(&mut self, projections: Vec<crate::skills::bridge::Projection>) {
        let retained = &self.index;
        self.skill_projections.retain(|p| p.client_id.as_deref().is_some_and(|id| retained.contains_key(id)));
        for projection in projections {
            let Some(client) = projection.client_id.as_deref().filter(|id| retained.contains_key(*id)) else { continue };
            if let Some(previous) = self.skill_projections.iter_mut().find(|p| p.client_id.as_deref() == Some(client)) { *previous = projection; }
            else { self.skill_projections.push(projection); }
        }
    }

    pub fn skill_original(&self, client: &str, effective: &str) -> Option<Body> {
        if !self.skill_projections.iter().any(|p| p.matches(client, effective)) { return None; }
        self.get(client).and_then(|event| match &event.body { body @ Body::User { .. } => Some(body.clone()), _ => None })
    }

    /// Only adapters with a matching provider response/lifecycle call this. Presentation states
    /// such as Sent/Started, stdin writes and the durable inbox ACK never enter this path.
    pub fn input_consumed(&mut self, message: &str, boundary: super::admission::Consumption) {
        self.inputs_consumed(std::slice::from_ref(&message), boundary);
    }

    pub fn inputs_consumed(&mut self, messages: &[&str], boundary: super::admission::Consumption) {
        let controller = self.input.as_ref().map(|input| input.controller.lock());
        let mut batch = Vec::new();
        for message in messages {
            if (controller.as_ref().is_some_and(|controller| controller.lease(message).is_some()) || self.input_legacy_flights.iter().any(|flight| flight.id == *message)) && !batch.iter().any(|id: &String| id.as_str() == *message) && !self.input_receipts.iter().any(|r| r.messages.iter().any(|id| id.as_str() == *message)) { batch.push((*message).to_owned()); }
        }
        drop(controller);
        if batch.is_empty() { return; }
        // Controller tracks whether accepted work stayed present between handoffs, including
        // native pending input. State.queue alone excludes that charged provider-flight work.
        // Per-item dequeue notifications can be emitted consecutively for one native drain;
        // their spacing is not a model service interval. Only completed actual work/batches
        // can train the estimator. Dequeue still returns the proven application credit.
        let continuously_available = self.input.is_some() && boundary != super::admission::Consumption::ProviderAccepted && !self.hold && self.state.pause.is_none() && self.state.frozen.is_none();
        self.input_receipts.push(super::admission::Receipt { messages: batch, disposition: super::admission::Disposition::Consumed { boundary }, at_ns: self.input.as_ref().map_or(0, super::admission::Input::now_ns), continuously_available });
    }

    pub fn input_cancelled(&mut self, message: &str, reason: super::admission::CancelReason) {
        let Some(input) = &self.input else { return };
        if input.controller.lock().lease(message).is_none() || self.input_receipts.iter().any(|r| r.messages.iter().any(|id| id == message)) { return; }
        self.input_receipts.push(super::admission::Receipt { messages: vec![message.to_owned()], disposition: super::admission::Disposition::Cancelled { reason }, at_ns: input.now_ns(), continuously_available: false });
    }

    /// Called only for a completed, exactly named kiln agents_wait native tool result. The
    /// matching source registration is authority; literal markers or HTTP return are not proof.
    pub fn observe_handoff_result(&mut self, native_id: &str, result: &serde_json::Value) {
        use serde_json::Value;
        if native_id.is_empty() || result.get("isError").and_then(Value::as_bool) == Some(true) { return; }
        let parsed;
        let payload = if let Some(structured) = result.get("structuredContent").filter(|value| value.is_object()) { structured }
        else if result.get("mail_handoff").is_some() { result }
        else {
            let Some(content) = result.get("content").and_then(Value::as_array).filter(|content| content.len() == 1) else { return };
            let Some(text) = content.first().filter(|value| value.get("type").and_then(Value::as_str) == Some("text")).and_then(|value| value.get("text")).and_then(Value::as_str).filter(|text| text.len() <= super::state_view::FRAME) else { return };
            let Ok(value) = serde_json::from_str::<Value>(text) else { return };
            parsed = value;
            &parsed
        };
        let Some(marker) = payload.get("mail_handoff") else { return };
        if !marker.as_object().is_some_and(|marker| marker.len() == 2 && marker.contains_key("id") && marker.contains_key("turn")) { return; }
        let Some(id) = marker.get("id").and_then(Value::as_str) else { return };
        let Some(turn) = marker.get("turn").and_then(Value::as_i64) else { return };
        if self.state.turn_started != Some(turn) { return; }
        let Some(messages) = payload.get("messages").and_then(Value::as_array) else { return };
        let Ok(digest) = super::wait::handoff_digest(id, Some(turn), messages) else { return };
        let Some(input) = &self.input else { return };
        let handoff = super::admission::Handoff { id: id.to_owned(), turn: Some(turn), digest };
        let mut ids = Vec::new();
        {
            let controller = input.controller.lock();
            for message in messages {
                let Some(id) = message.get("id").and_then(Value::as_str) else { return };
                if ids.iter().any(|current: &String| current == id) || !controller.lease(id).is_some_and(|lease| lease.epoch == self.state.epoch && lease.handoff.as_ref() == Some(&handoff)) { return; }
                if !self.state.queue.iter().any(|queued| queued.id == id && queued.attachments.is_empty()) { return; }
                ids.push(id.to_owned());
            }
        }
        if ids.is_empty() || self.input_handoff_proofs.iter().any(|proof| proof.handoff == handoff) { return; }
        self.input_handoff_proofs.push(super::admission::HandoffProof { handoff, messages: ids, native_id: native_id.to_owned() });
    }

    /// Admission envelopes belong to Host's durable owner path. A misroute leaves every
    /// accepted lease/journal untouched and reports uncertainty instead of handing its body on.
    pub fn refuse_owner_mail(&mut self, token: Option<super::mail::Token>, epoch: u64) {
        use super::admission::{Capacity, Fault, FlowEvent, Learning, WaitCause};
        let capacity = self.input.as_ref().map(|input| input.controller.lock().capacity()).or_else(|| self.state.admission.clone()).unwrap_or(Capacity {
            epoch: self.state.epoch, generation: 0, retry_generation: None, learning: Learning::Bootstrap, target: 0, admitted: 0, bytes: 0, peers: 0, eligible_peer: None, feedback_generation: None, depth: None,
        });
        let event = match token {
            Some(token) => FlowEvent::Waiting { token, epoch, cause: WaitCause::SourceUnavailable, capacity },
            None => FlowEvent::Fault { epoch, code: Fault::OwnerOnly, capacity },
        };
        self.out.push(Update::MailFlow { event: Box::new(event) });
    }

    /// The turn under way ended (`how`, `why`: see [`TurnEnd`]). What it did is read from the
    /// timeline since it `started` (unknown: since the last thing said to it).
    pub fn end_turn(&mut self, started: Option<i64>, how: &str, why: Option<&str>) {
        // A proven tool result followed by its actual successful native turn completion is a
        // conservative handoff. Missing/result-lost/interrupted turns leave the queue untouched.
        for proof in std::mem::take(&mut self.input_handoff_proofs) {
            if how != "done" || proof.handoff.turn != started || started.is_none() || proof.native_id.is_empty() { continue; }
            let valid = self.input.as_ref().is_some_and(|input| {
                let controller = input.controller.lock();
                proof.messages.iter().all(|id| controller.lease(id).is_some_and(|lease| lease.handoff.as_ref() == Some(&proof.handoff)))
            });
            if !valid { continue; }
            let ids: Vec<_> = proof.messages.iter().map(String::as_str).collect();
            self.inputs_consumed(&ids, super::admission::Consumption::WaitHandoff);
            self.state.queue.retain(|queued| !proof.messages.contains(&queued.id));
            for id in proof.messages { self.state.delivery.insert(id, super::model::Delivery::Completed); }
        }
        let since = started.unwrap_or_else(|| self.events.iter().rev().find(|e| e.parent.is_none() && matches!(e.body, Body::User { .. })).map_or(0, |e| e.at));
        let (tools, after_error, asks) = {
            let mut tools = 0u32;
            let mut last: Option<&Body> = None;
            for e in self.events.iter().filter(|e| e.parent.is_none() && e.at >= since) {
                match &e.body {
                    Body::Tool(_) => {
                        tools = tools.saturating_add(1);
                        last = Some(&e.body);
                    }
                    Body::Assistant { text, .. } if !text.trim().is_empty() => last = Some(&e.body),
                    _ => {}
                }
            }
            let after_error = matches!(last, Some(Body::Tool(t)) if t.status == ToolStatus::Error);
            let asks = matches!(last, Some(Body::Assistant { text, .. }) if asks_you(text));
            (tools, after_error, asks)
        };
        self.state.last_turn = Some(TurnEnd { at: Self::now(), how: how.to_owned(), why: why.map(str::to_owned), tools, after_error, asks, kept: self.state.kept });
        self.touch_state();
    }

    /// Its harness began compacting the conversation of `parent` (a subagent's, by its call's id;
    /// None: the main thread's), or says again that it goes on: when it began stays as it was.
    pub fn compacting(&mut self, parent: Option<String>) {
        if self.state.compacting.as_ref().is_some_and(|c| c.parent == parent || c.parent.is_none()) {
            return;
        }
        let main = parent.is_none();
        self.state.compacting = Some(Compacting { since: Self::now(), tokens: if main { self.state.usage.context_tokens } else { None }, parent });
        if main {
            self.state.doing = Some(COMPACTING.to_owned());
        }
        self.touch_state();
    }

    /// The compaction of `parent`'s conversation under way, if there is one.
    pub fn compacting_of(&self, parent: Option<&str>) -> Option<&Compacting> {
        self.state.compacting.as_ref().filter(|c| c.parent.as_deref() == parent)
    }

    /// The compaction of `parent`'s conversation under way is over, however it went: what it was.
    pub fn compacting_over(&mut self, parent: Option<&str>) -> Option<Compacting> {
        self.compacting_of(parent)?;
        let c = self.state.compacting.take();
        if parent.is_none() && self.state.doing.as_deref() == Some(COMPACTING) {
            self.state.doing = (self.state.status == Status::Running).then(|| "Thinking".to_owned());
        }
        self.touch_state();
        c
    }

    /// `parent`'s conversation was compacted, or wasn't (`level` Warn), as `text` says: its marker
    /// goes where the conversation is now, as `compaction:<key>` (said again with the same key, the
    /// same marker, where it was).
    pub fn compacted(&mut self, key: &str, parent: Option<String>, level: Level, text: String) {
        if parent.is_none() && level == Level::Info && self.get(&format!("{COMPACTION}{key}")).is_none() { self.skills_provider_ready(); }
        self.compacting_over(parent.as_deref());
        self.upsert(&format!("{COMPACTION}{key}"), parent, Body::Notice { level, text });
    }

    /// A compaction of `parent`'s conversation still under way ended without its harness saying
    /// how (its turn or its process ended first): its marker says it stopped, after how long.
    pub fn compaction_stopped(&mut self, parent: Option<&str>) {
        let Some(c) = self.compacting_over(parent) else { return };
        let ms = Self::now() - c.since;
        let text = if ms >= 1_000 { format!("Compaction stopped after {}", took(ms)) } else { "Compaction stopped".to_owned() };
        self.upsert(&format!("{COMPACTION}stopped-{}", self.next_seq), c.parent, Body::Notice { level: Level::Warn, text });
    }

    pub fn events(&self) -> impl DoubleEndedIterator<Item = &Event> {
        self.events.iter()
    }

    pub fn get(&self, id: &str) -> Option<&Event> {
        let seq = *self.index.get(id)?;
        let front = self.events.front()?.seq;
        self.events.get(usize::try_from(seq.checked_sub(front)?).ok()?)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut Event> {
        let seq = *self.index.get(id)?;
        let front = self.events.front()?.seq;
        let pos = usize::try_from(seq.checked_sub(front)?).ok()?;
        if !self.changed.iter().any(|c| c == id) {
            self.changed.push(id.to_owned());
        }
        self.events.get_mut(pos)
    }

    /// Add an event, or replace the one with the same id (keeping its place and time).
    pub fn upsert(&mut self, id: &str, parent: Option<String>, mut body: Body) {
        if let Body::Tool(t) = &mut body {
            t.annotate();
        }
        if let Some(e) = self.get_mut(id) {
            e.body = body;
            if parent.is_some() {
                e.parent = parent;
            }
            return;
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        self.events.push_back(Event { id: id.to_owned(), seq, at: Self::now(), parent, by: self.harness.clone(), body });
        self.index.insert(id.to_owned(), seq);
        self.changed.push(id.to_owned());
        if self.events.len() > MAX_EVENTS {
            // Whole runs of the server's digests at a time (`crate::wire::sums::run_after`): its
            // copy, which keeps more, compares run for run with what's here after a restart.
            let over = self.events.len() - MAX_EVENTS;
            let from = self.events.get(over).map_or(0, |e| crate::wire::sums::run_after(e.seq));
            while self.events.front().is_some_and(|e| e.seq < from) {
                if let Some(old) = self.events.pop_front() {
                    self.index.remove(&old.id);
                    self.state.dropped += 1;
                    self.state_dirty = true;
                }
            }
        }
    }

    /// Text arriving for a streaming event (created by the caller beforehand).
    pub fn append(&mut self, id: &str, text: &str) {
        if text.is_empty() {
            return;
        }
        let Some(seq) = self.index.get(id).copied() else { return };
        let Some(front) = self.events.front().map(|e| e.seq) else { return };
        let Some(e) = usize::try_from(seq.saturating_sub(front)).ok().and_then(|p| self.events.get_mut(p)) else { return };
        match &mut e.body {
            Body::Assistant { text: t, .. } | Body::Thinking { text: t, .. } => {
                if t.len() >= super::model::TEXT_MAX {
                    return;
                }
                t.push_str(text);
            }
            _ => return,
        }
        // An event created in this same step goes out whole; otherwise only the delta.
        if self.changed.iter().any(|c| c == id) {
            return;
        }
        match self.stream.iter_mut().find(|(i, _)| i == id) {
            Some((_, buf)) => buf.push_str(text),
            None => self.stream.push((id.to_owned(), text.to_owned())),
        }
    }

    pub fn touch_state(&mut self) {
        if let Some(input) = &self.input {
            let capacity = {
                let mut controller = input.controller.lock();
                match controller.available(!self.hold && self.state.pause.is_none() && self.state.frozen.is_none()) {
                    Ok(true) => { controller.advertised_ready(input.now_ns()); Some(controller.capacity()) }
                    _ => None,
                }
            };
            if let Some(capacity) = capacity {
                self.state.admission = Some(capacity.clone());
                self.out.push(Update::MailFlow { event: Box::new(super::admission::FlowEvent::Capacity { capacity }) });
            }
        }
        self.state_dirty = true;
    }

    /// A person's Remove of one of its harness's subagents that ended (`Command::RemoveTask`, by its
    /// task's id): it and those under it that ended leave its tasks for good. One still going, or
    /// one it doesn't have, stays as it is. Whether any went.
    pub fn remove_task(&mut self, task: &str) -> bool {
        self.sync_owned_reach();
        if !self.state.tasks.iter().any(|t| t.id == task && !t.live()) {
            return false;
        }
        let mut gone = vec![task.to_owned()];
        let mut i = 0;
        while let Some(p) = gone.get(i).cloned() {
            i += 1;
            for t in &self.state.tasks {
                if !t.live() && t.parent_task.as_deref() == Some(p.as_str()) && !gone.contains(&t.id) {
                    gone.push(t.id.clone());
                }
            }
        }
        self.state.tasks.retain(|t| !gone.contains(&t.id));
        self.owned_reach.retain(|id, _| !gone.contains(id));
        self.touch_state();
        true
    }

    pub fn touch_meta(&mut self) {
        self.meta_dirty = true;
    }

    pub fn write(&mut self, v: &serde_json::Value) {
        self.writes.push(v.to_string());
    }

    /// Queues a JSON line for the harness's stdin along with on-disk images whose base64 bytes
    /// `session::flush` will splice into the line off-shard before sending to stdin.
    pub fn write_with_images(&mut self, v: &serde_json::Value, images: Vec<(String, String)>) {
        let write_idx = self.writes.len();
        self.writes.push(v.to_string());
        for (pointer, path) in images {
            self.write_images.push(PendingImage { write_idx, pointer, path });
        }
    }

    pub(super) fn restore_write_images(&mut self, images: Vec<PendingImage>) {
        self.write_images = images;
    }

    pub fn reply(&mut self, client: String, value: serde_json::Value) {
        self.flush();
        self.out.push(Update::Reply { client, value });
    }

    pub fn set_status(&mut self, s: Status) {
        if self.state.status != s {
            // Gone (ended, or it never got going): any place headroom gave it goes.
            if s == Status::Exited {
                crate::headroom::turn_ended(&self.session_id);
            }
            self.state.status = s;
            self.state_dirty = true;
        }
    }

    /// Recompute the status from what is pending: an open approval means the agent waits.
    pub fn settle_status(&mut self, running: bool) {
        let was = self.state.status == Status::Running;
        let s = match self.state.status {
            Status::Exited | Status::Disconnected | Status::Crashed | Status::Starting if !running => self.state.status,
            _ if !self.state.approvals.is_empty() => Status::Waiting,
            _ if running => Status::Running,
            _ => Status::Idle,
        };
        // A turn ended: headroom learns what it took, and the session asks again for its next.
        if was && matches!(s, Status::Idle | Status::Exited) {
            crate::headroom::turn_ended(&self.session_id);
        }
        self.set_status(s);
    }

    pub fn add_approval(&mut self, a: Approval) {
        self.state.approvals.retain(|x| x.id != a.id);
        self.state.approvals.push(a);
        self.state_dirty = true;
    }

    pub fn take_approval(&mut self, id: &str) -> Option<Approval> {
        let pos = self.state.approvals.iter().position(|a| a.id == id)?;
        self.state_dirty = true;
        Some(self.state.approvals.remove(pos))
    }

    /// The harness's process ended, or a new one starts: nothing the old one ran goes on (what
    /// kiln took back over runs apart from it: `survivors`), whichever harness it was and
    /// whatever its adapter knew. Its tasks still live end stopped, its calls still running or
    /// waiting end cancelled, text it was writing stops; all of it stays to read.
    pub fn end_harness_work(&mut self) {
        if let Some(parent) = self.state.compacting.as_ref().map(|c| c.parent.clone()) {
            self.compaction_stopped(parent.as_deref());
        }
        let now = Self::now();
        for t in self.state.tasks.iter_mut().filter(|t| t.live() && !t.id.starts_with(super::survivors::LEFT) && !t.id.starts_with(crate::reach::owned::PREFIX)) {
            t.status = "stopped".into();
            t.ended.get_or_insert(now);
            self.state_dirty = true;
        }
        let ids: Vec<String> = self.events.iter().filter(|e| still_open(&e.body)).map(|e| e.id.clone()).collect();
        self.close(&ids, now);
    }

    /// Its harness's process is gone: a message it was handed and never finished (sent, in the
    /// harness's own queue, or under way) ends dropped, never left saying it's on its way (CP-T3.2).
    /// It may have run, so it isn't sent again; Codex's history, read as it resumes, says one that
    /// did. One that waits in kiln's queue, or a subagent's, still goes, unless the agent ended
    /// (`queued`): then none of it does.
    pub fn drop_unfinished(&mut self, queued: bool) {
        use super::model::Delivery;
        let waits: HashSet<String> = if queued { HashSet::new() } else { self.state.queue.iter().chain(self.state.tasks.iter().flat_map(|t| t.queue.iter())).map(|q| q.id.clone()).collect() };
        let mut dropped = false;
        for (id, d) in &mut self.state.delivery {
            if matches!(d, Delivery::Sent | Delivery::Queued | Delivery::Started) && !waits.contains(id) {
                *d = Delivery::Cancelled;
                dropped = true;
            }
        }
        if dropped {
            self.touch_state();
        }
    }

    /// A queue command on a message the conversation shows waiting (held for a harness that has
    /// since ended, now in kiln's queue): taken out, it's dropped there; changed, it says its new
    /// words there before it goes.
    pub fn shown_queued(&mut self, c: &super::model::Command) {
        use super::model::{Command, Delivery};
        let (Command::QueueRemove { id } | Command::QueueEdit { id, .. }) = c else { return };
        let waits = self.state.queue.iter().chain(self.state.tasks.iter().flat_map(|t| t.queue.iter())).any(|q| &q.id == id);
        if waits && matches!(c, Command::QueueRemove { .. }) { self.input_cancelled(id, super::admission::CancelReason::User); }
        if !waits || !matches!(self.state.delivery.get(id), Some(Delivery::Sent | Delivery::Queued | Delivery::Started)) {
            return;
        }
        match c {
            Command::QueueRemove { .. } => {
                self.state.delivery.insert(id.clone(), Delivery::Cancelled);
                self.touch_state();
            }
            Command::QueueEdit { text: new, attachments, .. } => {
                if let Some(e) = self.get_mut(id)
                    && let Body::User { text, images, attachments: names, .. } = &mut e.body
                {
                    new.clone_into(text);
                    if let Some(list) = attachments {
                        (*images, *names) = super::model::attachment_summary(list);
                    }
                }
            }
            _ => {}
        }
    }

    /// Going on with a harness process after an upgrade: what another harness (the one before a
    /// switch) left running in the timeline, and the tasks it started, can't still be running (an
    /// older image left them so).
    pub fn settle_foreign(&mut self) {
        let Some(now_in) = self.harness.clone() else { return };
        let foreign = |e: &Event| e.by.as_deref().is_some_and(|by| by != now_in);
        let ids: Vec<String> = self.events.iter().filter(|e| foreign(e) && still_open(&e.body)).map(|e| e.id.clone()).collect();
        let theirs: Vec<String> = self
            .state
            .tasks
            .iter()
            .filter(|t| t.live() && !t.id.starts_with(super::survivors::LEFT))
            .filter(|t| t.tool_id.as_deref().and_then(|id| self.get(id)).is_some_and(foreign))
            .map(|t| t.id.clone())
            .collect();
        let now = Self::now();
        for t in self.state.tasks.iter_mut().filter(|t| theirs.contains(&t.id)) {
            t.status = "stopped".into();
            t.ended.get_or_insert(now);
            self.state_dirty = true;
        }
        self.close(&ids, now);
    }

    /// These events end: a call cancelled, text no longer streaming.
    fn close(&mut self, ids: &[String], now: i64) {
        for id in ids {
            let Some(e) = self.get_mut(id) else { continue };
            match &mut e.body {
                Body::Tool(t) if matches!(t.status, ToolStatus::Running | ToolStatus::Pending) => {
                    t.status = ToolStatus::Cancelled;
                    t.ended.get_or_insert(now);
                }
                Body::Assistant { streaming, .. } | Body::Thinking { streaming, .. } => *streaming = false,
                _ => {}
            }
        }
    }

    /// Move everything pending into `out`, in order: changed events, streamed text, then state.
    pub fn flush(&mut self) {
        self.sync_owned_reach();
        if self.state_dirty || self.reset {
            for id in bound_tasks(&mut self.state.tasks) {
                self.task_output.remove(&id);
                self.owned_reach.remove(&id);
            }
        }
        if std::mem::take(&mut self.reset) {
            let snap = self.snapshot(256 * 1024);
            self.out.extend(snap);
            self.changed.clear();
            self.stream.clear();
            self.state_dirty = false;
            self.meta_dirty = false;
            self.changes_dirty = false;
            return;
        }
        let changed = std::mem::take(&mut self.changed);
        if !changed.is_empty() {
            let events: Vec<Event> = changed.iter().filter_map(|id| self.get(id).cloned()).collect();
            // Text streamed into those same events is already in them.
            self.stream.retain(|(id, _)| !changed.contains(id));
            if !events.is_empty() {
                self.out.push(Update::Events { events });
            }
        }
        for (id, text) in std::mem::take(&mut self.stream) {
            self.out.push(Update::Stream { id, text });
        }
        if self.meta_dirty {
            self.meta_dirty = false;
            self.out.push(Update::Meta { meta: Box::new(self.meta.clone()) });
        }
        if self.changes_dirty {
            self.changes_dirty = false;
            self.out.push(Update::Changes { files: self.changes() });
        }
        if self.state_dirty {
            self.state_dirty = false;
            self.state.left_behind = self.state.count_left_behind();
            let mut state = self.state.clone();
            strip_inline_attachments(&mut state);
            self.out.push(Update::State { state: Box::new(state) });
        }
    }

    /// Everything a newly attached viewer needs, as updates (events in bounded batches).
    pub fn snapshot(&self, batch_bytes: usize) -> Vec<Update> {
        // Cleared and nothing since: the store still keeps what came before.
        let from = self.events.front().map(|e| e.seq).or(self.state.cleared);
        let mut state = self.state.clone();
        merge_owned_reach(&mut state.tasks, &self.owned_reach);
        state.left_behind = state.count_left_behind();
        bound_tasks(&mut state.tasks);
        strip_inline_attachments(&mut state);
        let mut out = vec![Update::Reset { from }, Update::Meta { meta: Box::new(self.meta.clone()) }, Update::State { state: Box::new(state) }];
        if !self.changes.is_empty() {
            out.push(Update::Changes { files: self.changes() });
        }
        let mut batch: Vec<Event> = Vec::new();
        let mut size = 0usize;
        for e in &self.events {
            let n = serde_json::to_vec(e).map(|v| v.len()).unwrap_or(0);
            if size + n > batch_bytes && !batch.is_empty() {
                out.push(Update::Events { events: std::mem::take(&mut batch) });
                size = 0;
            }
            size += n;
            batch.push(e.clone());
        }
        if !batch.is_empty() {
            out.push(Update::Events { events: batch });
        }
        out
    }

    pub fn take_out(&mut self) -> Vec<Update> {
        self.flush();
        let mut out = std::mem::take(&mut self.out);
        for update in &mut out {
            if let Update::State { state } = update {
                merge_owned_reach(&mut state.tasks, &self.owned_reach);
                state.left_behind = state.count_left_behind();
            }
        }
        out
    }

    pub(crate) fn sync_owned_reach(&mut self) {
        if merge_owned_reach(&mut self.state.tasks, &self.owned_reach) {
            self.touch_state();
        }
    }

    pub fn take_writes(&mut self) -> Vec<String> {
        self.write_images.clear();
        std::mem::take(&mut self.writes)
    }

    pub fn take_writes_with_images(&mut self) -> (Vec<String>, Vec<PendingImage>) {
        (std::mem::take(&mut self.writes), std::mem::take(&mut self.write_images))
    }

    /// The conversation as Markdown, from the timeline (for harnesses without an export of their
    /// own): what was said, and the tool calls in one line each.
    pub fn export(&self) -> String {
        use super::model::Body;
        let mut out = String::new();
        if !self.state.title.is_empty() {
            out.push_str(&format!("# {}\n\n", self.state.title));
        }
        for e in self.events().filter(|e| e.parent.is_none()) {
            match &e.body {
                Body::User { text, origin, .. } if origin.as_deref() != Some("system") => out.push_str(&format!("## You\n\n{}\n\n", text.trim())),
                Body::Assistant { text, .. } if !text.trim().is_empty() => out.push_str(&format!("## Agent\n\n{}\n\n", text.trim())),
                Body::Tool(t) => out.push_str(&format!("- `{}` {}\n\n", t.name, t.title.lines().next().unwrap_or(""))),
                Body::Notice { text, .. } => out.push_str(&format!("> {}\n\n", text.lines().next().unwrap_or(""))),
                _ => {}
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_of_tells_kiln_and_agents_from_a_person() {
        assert_eq!(origin_of(&super::super::queued::made(super::super::queued::NEWS)), "kiln");
        assert_eq!(origin_of(&format!("{KEEP_ID}1")), "kiln");
        assert_eq!(origin_of(&super::super::queued::from_agent("01a1d07d0bff71179835e1526868a53a")), "agent");
        assert_eq!(origin_of("01a1d0b4c3f5"), "human");
        let mut core = Core::new();
        assert_eq!(core.origin_of("opening"), "human");
        core.agent_opening = Some("opening".into());
        assert_eq!(core.origin_of("opening"), "agent");
        assert_eq!(core.origin_of("01a1d0b4c3f5"), "human");
    }

    #[test]
    fn exact_legacy_native_proof_survives_before_journal_attachment() {
        let mut core = Core::new();
        core.input_legacy_flights.push(super::super::admission::LegacyFlight { id: "actual".into(), protocol: super::super::admission::FlightProtocol::Codex, request: None });
        core.inputs_consumed(&["guess", "actual", "actual"], super::super::admission::Consumption::ProviderAccepted);
        assert_eq!(core.input_receipts.len(), 1);
        assert!(core.input_receipts.first().is_some_and(|receipt| receipt.messages == ["actual"] && !receipt.continuously_available));
        assert!(core.input_retained("actual"));
        assert_eq!(core.state.delivery.get("actual"), Some(&super::super::model::Delivery::Queued));
        assert!(matches!(core.input_replay, super::super::admission::Replay::Waiting));
        core.skills_provider_ready();
        assert!(matches!(core.input_replay, super::super::admission::Replay::ProviderReady));
    }

    #[test]
    fn wait_handoff_needs_exact_registered_result_and_its_successful_native_turn() -> anyhow::Result<()> {
        use std::sync::Arc;
        use crate::harness::admission::{Handoff, Input, Lease, PhysicalBudget, Stage, Disposition, Consumption};
        for (altered, native, ending, attachment, consumed) in [(false, "native-tool", "done", false, true), (true, "native-tool", "done", false, false), (false, "", "done", false, false), (false, "native-tool", "stopped", false, false), (false, "native-tool", "done", true, false)] {
            let mut core = Core::new();
            core.state.turn_started = Some(20);
            let mut messages = vec![serde_json::json!({"id":"original","from":"peer","name":null,"text":"actual words","at":1})];
            let handoff_id = crate::util::new_id();
            let digest = crate::harness::wait::handoff_digest(&handoff_id, Some(20), &messages).map_err(|error| anyhow::anyhow!("fixture digest: {error:?}"))?;
            let handoff = Handoff { id: handoff_id.clone(), turn: Some(20), digest };
            let records = Arc::new(kiln_seams::records::SimRecords::new());
            let inbox = Arc::new(crate::harness::inbox::Inbox::new(records, crate::harness::inbox::Limits::default()));
            let input = Input::new(0, PhysicalBudget::new(1024), inbox);
            input.controller.lock().restore(Lease { message: "original".into(), peer: "peer".into(), epoch: 0, bytes: 128, stage: Stage::Queued, token: None, handoff: Some(handoff) }).map_err(|error| anyhow::anyhow!("fixture restore: {error:?}"))?;
            core.input = Some(input.clone());
            let attachments = if attachment { vec![crate::harness::model::Attachment { name: "original.txt".into(), mime: "text/plain".into(), data_base64: "eA==".into(), file_id: None, path: None }] } else { Vec::new() };
            core.state.queue.push(crate::harness::model::QueueItem { id: "original".into(), text: "actual words".into(), at: 1, attachments, overrides: None, reply_to: None });
            if altered && let Some(message) = messages.first_mut().and_then(serde_json::Value::as_object_mut) { message.insert("text".into(), serde_json::json!("different words")); }
            let result = serde_json::json!({"structuredContent":{"mail_handoff":{"id":handoff_id,"turn":20},"messages":messages},"isError":false});
            core.observe_handoff_result(native, &result);
            assert_eq!(core.state.queue.len(), 1, "tool result observation alone does not consume before actual turn completion");
            core.end_turn(Some(20), ending, None);
            assert_eq!(core.state.queue.is_empty(), consumed);
            assert_eq!(core.input_receipts.len(), usize::from(consumed));
            if consumed { assert!(core.input_receipts.first().is_some_and(|receipt| receipt.disposition == Disposition::Consumed { boundary: Consumption::WaitHandoff })); }
            assert!(input.controller.lock().lease("original").is_some(), "only the durable owner flush may release credit");
        }
        Ok(())
    }

    /// Goal 9, plan 01a1a87b2cec step 5: an update reads as serde's derive for an internally tagged enum read it (the
    /// derive kept here for it): every variant as it's written (its tag first), its tag last, from a JSON value, and
    /// with a field it doesn't know; and the same refusals: an unknown variant (the same words), no tag, a missing field,
    /// not a map.
    #[test]
    fn g9_s5_an_update_reads_as_serdes_tagged_derive_read_it() -> anyhow::Result<()> {
        use super::super::inbox::{Refusal, Said};
        use super::super::model::{FileChange, FileKey};
        use super::super::session::Info;
        #[derive(Deserialize)]
        #[serde(tag = "t", rename_all = "snake_case")]
        enum Derived {
            Open {
                info: Box<Info>,
                #[serde(default)]
                since: Option<u64>,
            },
            Closed,
            State { state: Box<State> },
            Meta { meta: Box<Meta> },
            Events { events: Vec<Event> },
            Changes { files: Vec<FileChange> },
            Stream { id: String, text: String },
            Reply { client: String, value: serde_json::Value },
            Inbox { said: Box<Said> },
            Reset {
                #[serde(default)]
                from: Option<u64>,
            },
            ChangesPatch {
                #[serde(default)]
                set: Vec<FileChange>,
                #[serde(default)]
                gone: Vec<FileKey>,
            },
            MailFlow { event: Box<super::super::admission::FlowEvent> },
            Archived,
        }
        let derived = |json: &str| -> Result<Update, serde_json::Error> {
            Ok(match serde_json::from_str::<Derived>(json)? {
                Derived::Open { info, since } => Update::Open { info, since },
                Derived::Closed => Update::Closed,
                Derived::State { state } => Update::State { state },
                Derived::Meta { meta } => Update::Meta { meta },
                Derived::Events { events } => Update::Events { events },
                Derived::Changes { files } => Update::Changes { files },
                Derived::Stream { id, text } => Update::Stream { id, text },
                Derived::Reply { client, value } => Update::Reply { client, value },
                Derived::Inbox { said } => Update::Inbox { said },
                Derived::MailFlow { event } => Update::MailFlow { event },
                Derived::Reset { from } => Update::Reset { from },
                Derived::ChangesPatch { set, gone } => Update::ChangesPatch { set, gone },
                Derived::Archived => Update::Archived,
            })
        };
        let file = FileChange { path: "src/a.rs".into(), tree: Some("/w".into()), created: true, deleted: false, added: 3, removed: 1, hunks: Vec::new(), truncated: false, at: 9, by: vec!["s1".into()], place: None };
        let event = Event { id: "e1".into(), seq: 4, at: 7, parent: Some("p".into()), by: None, body: Body::Assistant { text: "the retry loop's deadline".into(), streaming: false } };
        let all = [
            Update::Open { info: Box::new(Info { id: "s1".into(), kind: "claude".into(), ..Info::default() }), since: Some(12) },
            Update::Open { info: Box::new(Info { id: "s1".into(), ..Info::default() }), since: None },
            Update::Closed,
            Update::State { state: Box::new(State { summary: "it reads its deadline".into(), doing: Some("Running cargo test".into()), files_changed: 2, ..State::default() }) },
            Update::Meta { meta: Box::new(Meta { version: "2.1".into(), ..Meta::default() }) },
            Update::Events { events: vec![event.clone(), Event { id: "e2".into(), seq: 5, ..event }] },
            Update::Changes { files: vec![file.clone()] },
            Update::Stream { id: "e1".into(), text: " and more".into() },
            Update::Reply { client: "c1".into(), value: serde_json::json!({"items": [1, "a", null], "more": true}) },
            Update::Inbox { said: Box::new(Said { message: "m1".into(), answer: Err(Refusal::Moved { session: "s1".into(), epoch: 2 }) }) },
            Update::MailFlow { event: Box::new(super::super::admission::FlowEvent::Capacity { capacity: super::super::admission::Capacity { epoch: 0, generation: 1, retry_generation: Some(0), learning: super::super::admission::Learning::Bootstrap, target: 2, admitted: 0, bytes: 0, peers: 1, eligible_peer: None, feedback_generation: None, depth: None } }) },
            Update::Reset { from: Some(3) },
            Update::Reset { from: None },
            Update::ChangesPatch { set: vec![file], gone: vec![FileKey { path: "src/b.rs".into(), tree: None }] },
            Update::ChangesPatch { set: Vec::new(), gone: Vec::new() },
            Update::Archived,
        ];
        for u in all {
            let written = serde_json::to_string(&u)?;
            anyhow::ensure!(written.starts_with(r#"{"t":"#), "written with its tag first: {written}");
            anyhow::ensure!(serde_json::from_str::<Update>(&written)? == u && derived(&written)? == u, "as written: {written}");
            let value = serde_json::to_value(&u)?;
            anyhow::ensure!(Update::deserialize(&value)? == u && serde_json::from_value::<Update>(value.clone())? == u, "from a value: {written}");
            // The tag last, and a field it doesn't know, first.
            let mut last = serde_json::Map::new();
            last.insert("later".into(), serde_json::json!({"x": [1]}));
            for (k, v) in value.as_object().into_iter().flatten().filter(|(k, _)| *k != "t") {
                last.insert(k.clone(), v.clone());
            }
            last.insert("t".into(), value.get("t").cloned().unwrap_or_default());
            let last = serde_json::to_string(&last)?;
            anyhow::ensure!(serde_json::from_str::<Update>(&last)? == u && derived(&last)? == u, "its tag last: {last}");
            // A field it doesn't know, after its tag.
            let unknown = written.replacen(',', r#","later":{"x":[1]},"#, 1);
            let unknown = if unknown == written { written.replace('}', r#","later":1}"#) } else { unknown };
            anyhow::ensure!(serde_json::from_str::<Update>(&unknown)? == u && derived(&unknown)? == u, "a field it doesn't know: {unknown}");
        }
        for refused in [r#"{"t":"stated","state":{}}"#, r#"{"state":{}}"#, r#"{}"#, r#"{"t":"state"}"#, r#"{"t":"stream","id":"e1"}"#, r#""state""#, r#"[1]"#, r#"{"t":3}"#, r#"{"state":{},"t":"stated"}"#] {
            let (mine, theirs) = (serde_json::from_str::<Update>(refused), derived(refused));
            anyhow::ensure!(mine.is_err() && theirs.is_err(), "{refused}: {mine:?} and {theirs:?}");
        }
        let unknown = |r: Result<Update, serde_json::Error>| r.err().map(|e| e.to_string().split(" at line").next().unwrap_or_default().to_owned());
        let said = unknown(serde_json::from_str::<Update>(r#"{"t":"stated","state":{}}"#));
        anyhow::ensure!(said.is_some() && said == unknown(derived(r#"{"t":"stated","state":{}}"#)), "an unknown variant in the same words: {said:?}");
        Ok(())
    }

    #[test]
    fn mc_attention_owned_work_survives_native_projection_reset_and_every_state_export() {
        let mut core = Core::new();
        let task = Task { id: format!("{}simulated", crate::reach::owned::PREFIX), kind: "reach".into(), class: Some("shell".into()), status: "running".into(), background: true, ..Default::default() };
        core.owned_reach.insert(task.id.clone(), task.clone());
        // Include an already queued native snapshot, not just one made by this flush.
        core.out.push(Update::State { state: Box::new(State::default()) });
        core.state.tasks = vec![Task { status: "completed".into(), ..task.clone() }];
        assert!(!core.remove_task(&task.id), "a stale native terminal projection cannot erase live ownership");
        let updates = core.take_out();
        let states: Vec<_> = updates.iter().filter_map(|update| if let Update::State { state } = update { Some(state) } else { None }).collect();
        assert!(!states.is_empty());
        assert!(states.iter().all(|state| state.tasks.iter().filter(|t| t.id == task.id).count() == 1 && state.tasks.iter().any(|t| t.id == task.id && t.live())));
        core.adopt(Vec::new(), State::default());
        assert!(core.state.tasks.is_empty(), "native adopt still owns its native projection");
        let snapshots = core.snapshot(1024);
        assert!(snapshots.iter().any(|update| matches!(update, Update::State { state } if state.tasks.iter().any(|t| t.id == task.id && t.live()))));
        let mut thawed = Core::thaw(core.freeze());
        assert!(thawed.take_out().iter().any(|update| matches!(update, Update::State { state } if state.tasks.iter().any(|t| t.id == task.id && t.live()))));
        let mut ended = task.clone(); ended.status = "completed".into();
        thawed.owned_reach.insert(task.id.clone(), ended);
        assert!(thawed.take_out().iter().any(|update| matches!(update, Update::State { state } if !state.tasks.iter().any(|t| t.id == task.id && t.live()))));
    }

    /// A subagent that ended is removed with those under it that ended; one still going, under it or
    /// on its own, stays, and so does everything when what's named is still going or isn't there.
    #[test]
    fn removing_a_subagent_that_ended_takes_it_and_its_ended_ones_and_nothing_still_going() {
        use super::super::model::Task;
        let task = |id: &str, status: &str, parent: Option<&str>| Task { id: id.into(), status: status.into(), parent_task: parent.map(Into::into), class: Some("agent".into()), ..Task::default() };
        let mut core = Core::new();
        core.state.tasks = vec![
            task("a", "stopped", None),
            task("a1", "completed", Some("a")),
            task("a2", "running", Some("a")),
            task("a11", "failed", Some("a1")),
            task("b", "running", None),
            task("c", "completed", None),
        ];
        assert!(!core.remove_task("b"), "one still going stays");
        assert!(!core.remove_task("nope"));
        assert_eq!(core.state.tasks.len(), 6);
        assert!(core.remove_task("a"));
        let left: Vec<&str> = core.state.tasks.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(left, ["a2", "b", "c"]);
    }

    fn tool(status: ToolStatus) -> Body {
        use super::super::model::{ToolCall, ToolKind};
        Body::Tool(Box::new(ToolCall {
            tool_id: "t".into(),
            name: "Bash".into(),
            tool: ToolKind::Shell,
            title: "run it".into(),
            detail: None,
            input: serde_json::Value::Null,
            status,
            output: None,
            truncated: false,
            diffs: Vec::new(),
            todos: Vec::new(),
            task: None,
            exit_code: None,
            started: 0,
            ended: None,
            server: None,
            tool_short: None,
            skill: None,
            runner: None,
        }))
    }

    fn said(text: &str) -> Body {
        Body::Assistant { text: text.into(), streaming: false }
    }

    /// A compaction under way: what the agent does says so, its harness saying so again keeps when
    /// it began, and its marker (a `compaction:` notice) goes where the conversation is at its end.
    #[test]
    fn a_compaction_goes_on_until_its_marker() {
        let mut core = Core::new();
        core.set_status(Status::Running);
        core.state.usage.context_tokens = Some(967_000);
        core.compacting(None);
        let since = core.state.compacting.as_ref().map(|c| c.since);
        assert_eq!(core.state.compacting.as_ref().and_then(|c| c.tokens), Some(967_000));
        assert_eq!(core.state.doing.as_deref(), Some(COMPACTING));
        core.compacting(None);
        assert_eq!(core.state.compacting.as_ref().map(|c| c.since), since);
        // A subagent's waits behind the main thread's.
        core.compacting(Some("toolu_9".into()));
        assert_eq!(core.state.compacting.as_ref().and_then(|c| c.parent.clone()), None);
        core.compacted("k1", None, Level::Info, compacted_words(Some(967_000), Some(48_400), Some(98_000)));
        assert!(core.state.compacting.is_none());
        assert_eq!(core.state.doing.as_deref(), Some("Thinking"));
        assert!(matches!(core.get("compaction:k1").map(|e| &e.body), Some(Body::Notice { level: Level::Info, text }) if text == "Compacted · 967k → 48k tokens · 1m 38s"));
    }

    /// One its harness's process ended during says it stopped, in its thread; one taken up again
    /// elsewhere isn't under way there.
    #[test]
    fn a_compaction_its_process_ended_during_stopped() {
        let mut core = Core::new();
        core.compacting(Some("toolu_9".into()));
        core.end_harness_work();
        assert!(core.state.compacting.is_none());
        let stopped = core.events().find(|e| e.id.starts_with(COMPACTION));
        assert!(matches!(stopped.map(|e| (&e.body, e.parent.as_deref())), Some((Body::Notice { level: Level::Warn, text }, Some("toolu_9"))) if text.starts_with("Compaction stopped")));
        core.compacting(None);
        let state = core.state.clone();
        core.restore(Vec::new(), state);
        assert!(core.state.compacting.is_none());
    }

    #[test]
    fn compaction_words() {
        assert_eq!(compacted_words(Some(967_000), Some(48_400), Some(98_000)), "Compacted · 967k → 48k tokens · 1m 38s");
        assert_eq!(compacted_words(Some(1_240_000), None, Some(42_400)), "Compacted · was 1.2M tokens · 42s");
        assert_eq!(compacted_words(None, None, Some(400)), "Compacted");
        assert_eq!(compacted_words(None, None, Some(3_725_000)), "Compacted · 1h 02m");
        assert_eq!(compaction_failed_words(Some(" prompt too long ")), "Couldn't compact: prompt too long");
        assert_eq!(compaction_failed_words(None), "Couldn't compact the conversation");
    }

    /// CP-T3.2 (the fourteenth adversarial check's): kiln's own message handed to the harness is
    /// noted given (`State::given`) with what it said then, once, in the state its queue goes in;
    /// another's message isn't.
    #[test]
    fn kiln_s_own_message_handed_is_noted_given_once() {
        let mut core = Core::new();
        core.note_sent("goal-1", "/goal tests pass");
        core.note_sent("goal-1", "/goal tests pass, sent again");
        core.note_sent("m-person", "hello");
        let digest = crate::harness::queued::stable("/goal tests pass");
        assert_eq!(core.state.given, vec![crate::harness::model::Given { id: "goal-1".into(), digest }]);
    }

    #[test]
    fn a_turn_end_says_what_the_turn_did() {
        let mut core = Core::new();
        core.note_sent("u1", "");
        core.upsert("u1", None, Body::User { text: "go".into(), images: 0, client_id: Some("u1".into()), origin: Some("human".into()), attachments: Vec::new(), reply_to: None });
        core.upsert("a1", None, said("Running it."));
        core.upsert("t1", None, tool(ToolStatus::Done));
        core.upsert("t2", None, tool(ToolStatus::Error));
        core.end_turn(None, "done", Some("end_turn"));
        let t = core.state.last_turn.clone().unwrap_or_default();
        assert_eq!((t.tools, t.after_error, t.asks, t.kept), (2, true, false, 0), "a failed last step, nothing said after it");
        // Words after the failure: not ended on it; a question at the end asks you.
        core.upsert("a2", None, said("That failed on the box. **Should I retry there?**"));
        core.end_turn(None, "done", None);
        let t = core.state.last_turn.clone().unwrap_or_default();
        assert_eq!((t.after_error, t.asks), (false, true));
    }

    #[test]
    fn child_work_cannot_change_the_parent_turns_keep_going_decision() -> anyhow::Result<()> {
        let mut core = Core::new();
        core.upsert("parent-prompt", None, Body::User { text: "go".into(), images: 0, client_id: None, origin: Some("human".into()), attachments: Vec::new(), reply_to: None });
        core.upsert("parent-tool", None, tool(ToolStatus::Error));
        core.upsert("child-prompt", Some("spawn".into()), Body::User { text: "audit".into(), images: 0, client_id: None, origin: Some("human".into()), attachments: Vec::new(), reply_to: None });
        core.upsert("child-tool", Some("spawn".into()), tool(ToolStatus::Done));
        core.upsert("child-answer", Some("spawn".into()), said("Should I try again?"));
        // Distinct times also exercise the fallback to the parent's prompt when no start
        // timestamp survives a reconnect.
        for (id, at) in [("parent-prompt", 10), ("parent-tool", 20), ("child-prompt", 30), ("child-tool", 40), ("child-answer", 50)] {
            core.get_mut(id).ok_or_else(|| anyhow::anyhow!("missing event {id}"))?.at = at;
        }
        for started in [None, Some(10)] {
            core.end_turn(started, "done", None);
            let turn = core.state.last_turn.as_ref().ok_or_else(|| anyhow::anyhow!("missing turn end"))?;
            assert_eq!((turn.tools, turn.after_error, turn.asks), (1, true, false), "child work changed the parent turn");
        }

        core.upsert("parent-answer", None, said("Should I retry the failed command?"));
        core.upsert("child-error", Some("spawn".into()), tool(ToolStatus::Error));
        core.end_turn(Some(10), "done", None);
        let turn = core.state.last_turn.as_ref().ok_or_else(|| anyhow::anyhow!("missing turn end"))?;
        assert_eq!((turn.tools, turn.after_error, turn.asks), (1, false, true), "the child's error hid the parent's question");
        Ok(())
    }

    #[test]
    fn kiln_keep_going_messages_count_and_a_persons_restarts_the_count() {
        let mut core = Core::new();
        assert_eq!(origin_of("kiln-keep-1"), "kiln");
        assert_eq!(origin_of("m1"), "human");
        core.note_sent(&format!("{KEEP_ID}1"), "");
        core.note_sent(&format!("{KEEP_ID}2"), "");
        assert_eq!(core.state.kept, 2);
        core.end_turn(None, "cut", Some("stop_sequence"));
        assert_eq!(core.state.last_turn.as_ref().map(|t| t.kept), Some(2));
        core.note_sent("m2", "");
        assert_eq!(core.state.kept, 0);
    }

    #[test]
    fn upserts_keep_order_and_stream_deltas_coalesce() {
        let mut c = Core::new();
        c.upsert("a", None, Body::Assistant { text: "he".into(), streaming: true });
        c.append("a", "llo");
        let out = c.take_out();
        // Created this step: one event carrying all the text, no separate stream update.
        assert!(matches!(out.first(), Some(Update::Events { events }) if events.len() == 1 && events.first().is_some_and(|e| matches!(&e.body, Body::Assistant { text, .. } if text == "hello"))));
        assert!(!out.iter().any(|u| matches!(u, Update::Stream { .. })));
        c.append("a", " wor");
        c.append("a", "ld");
        let out = c.take_out();
        assert_eq!(out, vec![Update::Stream { id: "a".into(), text: " world".into() }]);
        c.upsert("b", None, Body::Notice { level: super::super::model::Level::Info, text: "x".into() });
        c.upsert("a", None, Body::Assistant { text: "hello world!".into(), streaming: false });
        let out = c.take_out();
        let ids: Vec<&str> = match out.first() {
            Some(Update::Events { events }) => events.iter().map(|e| e.id.as_str()).collect(),
            _ => Vec::new(),
        };
        assert_eq!(ids, vec!["b", "a"]);
        assert_eq!(c.events().map(|e| e.seq).collect::<Vec<_>>(), vec![1, 2]);
    }

    #[test]
    fn streaming_deltas_stop_where_the_kept_text_stops() {
        for body in [
            Body::Assistant { text: "x".repeat(super::super::model::TEXT_MAX - 1), streaming: true },
            Body::Thinking { text: "x".repeat(super::super::model::TEXT_MAX - 1), streaming: true, redacted: false },
        ] {
            let mut c = Core::new();
            c.upsert("a", None, body);
            c.take_out();
            // Keep the existing whole-chunk boundary behavior, including multibyte text.
            c.append("a", "é");
            c.append("a", "discarded");
            assert_eq!(c.take_out(), vec![Update::Stream { id: "a".into(), text: "é".into() }]);
            assert!(c.get("a").is_some_and(|e| matches!(&e.body, Body::Assistant { text, .. } | Body::Thinking { text, .. } if text.len() == super::super::model::TEXT_MAX + 1 && text.ends_with('é'))));
            c.append("a", "also discarded");
            assert!(c.take_out().is_empty());
        }
    }

    #[test]
    fn the_timeline_is_bounded_and_snapshots_batch() {
        let mut c = Core::new();
        for i in 0..(MAX_EVENTS + 10) {
            c.upsert(&format!("e{i}"), None, Body::Assistant { text: "x".repeat(100), streaming: false });
        }
        // Past the bound it lets go of a whole run (`crate::wire::sums`): it begins where one does.
        let run = usize::try_from(crate::wire::sums::RUN).unwrap_or(64);
        let n = c.events().count();
        assert_eq!(n, MAX_EVENTS + 10 - run);
        assert_eq!(c.state.dropped, crate::wire::sums::RUN);
        assert_eq!(c.events().next().map(|e| e.seq), Some(crate::wire::sums::RUN + 1));
        assert!(c.get("e63").is_none() && c.get("e64").is_some());
        let snap = c.snapshot(64 * 1024);
        assert!(matches!(snap.first(), Some(Update::Reset { .. })));
        let total: usize = snap.iter().map(|u| if let Update::Events { events } = u { events.len() } else { 0 }).sum();
        assert_eq!(total, n);
        assert!(snap.len() > 4);
    }

    /// Started again from the conversation store: its events go out again only when their numbers
    /// had to change.
    #[test]
    fn a_timeline_restored_as_the_store_kept_it_goes_out_once() {
        let ev = |seq: u64| Event { id: format!("e{seq}"), seq, at: 0, parent: None, by: None, body: Body::Assistant { text: format!("line {seq}"), streaming: false } };
        let mut c = Core::new();
        assert!(c.restore((1..=5).map(ev).collect(), State::default()));
        assert!(c.stored);
        let out = c.take_out();
        assert!(!out.iter().any(|u| matches!(u, Update::Reset { .. } | Update::Events { .. })), "the store has them: {out:?}");
        // A gap in what the store kept: numbered again, so they go out again.
        let mut c = Core::new();
        assert!(!c.restore([1, 2, 4, 5].into_iter().map(ev).collect(), State::default()));
        assert!(!c.stored);
        let out = c.take_out();
        assert!(matches!(out.first(), Some(Update::Reset { .. })), "{out:?}");
        // One that moved here goes out whole, as it always did.
        let mut c = Core::new();
        c.adopt((1..=5).map(ev).collect(), State::default());
        assert!(matches!(c.take_out().first(), Some(Update::Reset { .. })));
    }

    #[test]
    fn events_after_a_rewind_go_out() {
        let mut c = Core::new();
        for id in ["one", "reply one", "two", "reply two"] {
            c.upsert(id, None, Body::Assistant { text: id.into(), streaming: false });
        }
        c.take_out();
        c.truncate_from("two");
        let out = c.take_out();
        assert!(matches!(out.first(), Some(Update::Reset { .. })));
        c.upsert("three", None, Body::Assistant { text: "three".into(), streaming: true });
        c.append("three", "!");
        let out = c.take_out();
        assert!(matches!(out.first(), Some(Update::Events { events }) if events.iter().map(|e| e.id.as_str()).collect::<Vec<_>>() == ["three"]));
        c.append("three", "?");
        assert_eq!(c.take_out(), vec![Update::Stream { id: "three".into(), text: "?".into() }]);
        assert_eq!(c.events().map(|e| e.id.as_str()).collect::<Vec<_>>(), vec!["one", "reply one", "three"]);
        assert!(c.get("three").is_some_and(|e| matches!(&e.body, Body::Assistant { text, .. } if text == "three!?")));
    }

    #[test]
    fn changes_wait_for_the_same_file_and_keep_only_its_latest_job() {
        use super::super::model::FileChange;
        let mut c = Core::new();
        let change = |added, at| FileChange {
            path: "a.rs".into(), tree: None, created: false, deleted: false, added, removed: 1,
            hunks: Vec::new(), truncated: true, at, by: Vec::new(), place: None,
        };
        let before = change(1, 1);
        c.set_change("/a.rs", Some(before.clone()), None);
        c.take_out();
        c.note_baseline("/a.rs", Baseline::Reverse(Vec::new()));
        c.want_change("/a.rs", "first.rs", super::super::model::BY_AGENT);
        let jobs = c.take_change_jobs();
        assert_eq!(jobs.len(), 1);
        c.start_change("/a.rs");
        c.want_change("/a.rs", "old.rs", super::super::model::BY_AGENT);
        c.want_change("/a.rs", "latest.rs", super::super::model::BY_AGENT);
        assert_eq!(c.change_jobs.len(), 1);
        assert!(c.take_change_jobs().is_empty());
        // Another file need not wait for this one.
        c.note_baseline("/b.rs", Baseline::Absent);
        c.want_change("/b.rs", "b.rs", super::super::model::BY_AGENT);
        assert_eq!(c.take_change_jobs().iter().map(|j| j.abs.as_str()).collect::<Vec<_>>(), vec!["/b.rs"]);
        // A superseded result can resolve the original baseline, but cannot replace the shown diff.
        let baseline = Baseline::Text("original\n".into());
        c.set_change("/a.rs", None, Some(baseline.clone()));
        assert_eq!(c.changes(), vec![before]);
        assert!(c.take_out().is_empty());
        assert_eq!(c.take_change_jobs(), vec![ChangeJob { abs: "/a.rs".into(), rel: "latest.rs".into(), baseline, turn: None }]);
        c.start_change("/a.rs");
        let latest = change(2, 3);
        c.set_change("/a.rs", Some(latest.clone()), None);
        assert_eq!(c.changes(), vec![FileChange { by: vec![super::super::model::BY_AGENT.into()], ..latest }]);
        assert_eq!((c.state.files_changed, c.state.lines_added, c.state.lines_removed), (1, 2, 1));
        assert!(c.take_out().iter().any(|u| matches!(u, Update::Changes { .. })));
    }

    #[test]
    fn its_work_is_in_the_working_tree_of_its_latest_change_in_one() {
        use super::super::model::FileChange;
        let mut c = Core::new();
        let change = |path: &str, tree: Option<&str>, at| FileChange {
            path: path.into(), tree: tree.map(str::to_owned), created: true, deleted: false, added: 1, removed: 0,
            hunks: Vec::new(), truncated: false, at, by: Vec::new(), place: None,
        };
        c.set_change("/r/a.rs", Some(change("a.rs", Some("/r"), 1)), None);
        assert_eq!(c.state.tree.as_deref(), Some("/r"));
        // Into a worktree of its repository: its work is there now.
        c.set_change("/r/.claude/worktrees/w/b.rs", Some(change("b.rs", Some("/r/.claude/worktrees/w"), 2)), None);
        assert_eq!(c.state.tree.as_deref(), Some("/r/.claude/worktrees/w"));
        // A scratch file in no working tree of it doesn't move it.
        c.set_change("/tmp/x.txt", Some(change("/tmp/x.txt", None, 3)), None);
        assert_eq!(c.state.tree.as_deref(), Some("/r/.claude/worktrees/w"));
        // Its change there undone, its work is back where its latest one is.
        c.set_change("/r/.claude/worktrees/w/b.rs", None, None);
        assert_eq!(c.state.tree.as_deref(), Some("/r"));
    }

    /// Who changed a file is said in the order they first did: the agent, then a subagent run of
    /// its harness's; the agent again adds nothing (docs/agents.md, "Who changed a file").
    #[test]
    fn a_file_says_who_changed_it_in_the_order_they_first_did() {
        use super::super::model::{BY_AGENT, FileChange, FilePlace};
        let mut c = Core::new();
        let change = |added| FileChange {
            path: "a.rs".into(), tree: None, created: false, deleted: false, added, removed: 0,
            hunks: Vec::new(), truncated: true, at: 1, by: Vec::new(), place: Some(FilePlace::Project),
        };
        c.note_baseline("/w/a.rs", Baseline::Text("one\n".into()));
        c.want_change("/w/a.rs", "a.rs", BY_AGENT);
        for j in c.take_change_jobs() {
            c.start_change(&j.abs);
        }
        c.set_change("/w/a.rs", Some(change(1)), None);
        c.want_change("/w/a.rs", "a.rs", "toolu_sub");
        c.want_change("/w/a.rs", "a.rs", BY_AGENT);
        for j in c.take_change_jobs() {
            c.start_change(&j.abs);
        }
        c.set_change("/w/a.rs", Some(change(2)), None);
        let by: Vec<Vec<String>> = c.changes().into_iter().map(|f| f.by).collect();
        assert_eq!(by, vec![vec![BY_AGENT.to_owned(), "toolu_sub".to_owned()]]);
        // An in-place upgrade keeps who changed it.
        let thawed = Core::thaw(c.freeze());
        assert_eq!(thawed.by.get("/w/a.rs").cloned(), Some(vec![BY_AGENT.to_owned(), "toolu_sub".to_owned()]));
    }

    /// Its counts (the tab's, Mission control's) are this project's files: the person's elsewhere
    /// and the agents' own stay in its changeset, out of them; one from a runner that doesn't say
    /// whose it is counts as this project's.
    #[test]
    fn its_counts_are_this_projects_files() {
        use super::super::model::{FileChange, FilePlace};
        let mut c = Core::new();
        let change = |path: &str, added, place| FileChange {
            path: path.into(), tree: None, created: true, deleted: false, added, removed: 0,
            hunks: Vec::new(), truncated: true, at: 1, by: Vec::new(), place,
        };
        c.set_change("/w/a.rs", Some(change("a.rs", 3, Some(FilePlace::Project))), None);
        c.set_change("/h/.zshrc", Some(change("/h/.zshrc", 1, Some(FilePlace::User))), None);
        c.set_change("/h/.claude/projects/w/memory/m.md", Some(change("/h/.claude/projects/w/memory/m.md", 5, Some(FilePlace::Agent))), None);
        c.set_change("/w/b.rs", Some(change("b.rs", 2, None)), None);
        assert_eq!((c.changes().len(), c.state.files_changed, c.state.lines_added), (4, 2, 5));
    }

    /// One edit each, in turn, its harness saying how the file was before it (Claude Code's
    /// `originalFile`); the session's change to it, as its change job found it.
    fn edited_in_turns(c: &mut Core, abs: &str, versions: &[&str], by: &[&str]) {
        use super::super::model::{FileChange, FilePlace};
        for (v, who) in versions.iter().zip(by) {
            c.note_baseline(abs, Baseline::Text((*v).to_owned()));
            c.want_change(abs, "a.rs", who);
        }
        for j in c.take_change_jobs() {
            c.start_change(&j.abs);
        }
        let change = FileChange { path: "a.rs".into(), tree: Some("/w".into()), created: false, deleted: false, added: 1, removed: 1, hunks: Vec::new(), truncated: false, at: 1, by: Vec::new(), place: Some(FilePlace::Project) };
        c.set_change(abs, Some(change), None);
    }

    /// What `by` did alone to the files another changed too, as the session answers it.
    fn own(c: &mut Core, by: &str, now: &str) -> anyhow::Result<Vec<serde_json::Value>> {
        c.ask_own("v1".into(), by);
        let Some(Effect::Own { client, ask }) = c.effects.pop() else { anyhow::bail!("no ask") };
        anyhow::ensure!(client == "v1" && ask.by == by);
        let reply = super::super::diff::own_edits(&ask, |_| Some(Ok(now.to_owned())));
        Ok(reply.get("files").and_then(serde_json::Value::as_array).cloned().unwrap_or_default())
    }

    /// The Changes tab narrowed to one who changed a file another changed too shows only their
    /// part (the Changes panel plan 01a194444b1d, step 3).
    #[test]
    fn two_subagents_and_the_agent_edit_one_file_in_turns_and_each_ones_diff_is_its_own_edits() -> anyhow::Result<()> {
        use super::super::model::{BY_AGENT, FileChange};
        let mut c = Core::new();
        let v = ["one\ntwo\nthree\n", "ONE\ntwo\nthree\n", "ONE\nTWO\nthree\n", "ONE\nTWO\nTHREE\n"];
        edited_in_turns(&mut c, "/w/a.rs", &[v[0], v[1], v[2]], &[BY_AGENT, "toolu_a", "toolu_b"]);
        for (by, gone, came) in [(BY_AGENT, "-one", "+ONE"), ("toolu_a", "-two", "+TWO"), ("toolu_b", "-three", "+THREE")] {
            let files = own(&mut c, by, v[3])?;
            let [file] = files.as_slice() else { anyhow::bail!("{by}: {files:?}") };
            assert_eq!(file.get("kept"), Some(&serde_json::Value::Bool(true)), "{by}");
            let edits: Vec<FileChange> = serde_json::from_value(file.get("edits").cloned().unwrap_or_default())?;
            let [edit] = edits.as_slice() else { anyhow::bail!("{by}: {edits:?}") };
            let lines: Vec<&str> = edit.hunks.iter().flat_map(|h| h.lines.iter()).map(String::as_str).filter(|l| l.starts_with(['+', '-'])).collect();
            assert_eq!((edit.added, edit.removed, lines), (1, 1, vec![gone, came]), "{by}");
            assert_eq!((edit.tree.as_deref(), edit.by.clone()), (Some("/w"), vec![by.to_owned()]));
        }
        // One who changed nothing here has nothing of it; an in-place upgrade keeps the turns.
        assert!(own(&mut c, "toolu_other", v[3])?.is_empty());
        let mut thawed = Core::thaw(c.freeze());
        assert_eq!((thawed.own_kept(), own(&mut thawed, "toolu_a", v[3])?), (c.own_kept(), own(&mut c, "toolu_a", v[3])?));
        Ok(())
    }

    /// One who changed it again after another did has its turns one by one, each its own; a turn
    /// whose start its harness didn't say (a shell command's change) isn't known.
    #[test]
    fn turns_taken_in_between_are_each_its_own_and_an_unsaid_start_is_unknown() -> anyhow::Result<()> {
        use super::super::model::{BY_AGENT, FileChange};
        let mut c = Core::new();
        let v = ["a\nb\n", "A\nb\n", "A\nB\n"];
        edited_in_turns(&mut c, "/w/a.rs", &[v[0], v[1]], &[BY_AGENT, "toolu_a"]);
        // The agent again, its edit's start said: two turns of its own.
        c.note_baseline("/w/a.rs", Baseline::Text(v[2].to_owned()));
        c.want_change("/w/a.rs", "a.rs", BY_AGENT);
        let files = own(&mut c, BY_AGENT, "A!\nB\n")?;
        let edits: Vec<FileChange> = serde_json::from_value(files.first().and_then(|f| f.get("edits")).cloned().unwrap_or_default())?;
        assert_eq!(edits.iter().map(|e| (e.added, e.removed)).collect::<Vec<_>>(), vec![(1, 1), (1, 1)]);
        // A subagent's shell command changed it: how it found it isn't known.
        c.want_change("/w/a.rs", "a.rs", "toolu_b");
        for j in c.take_change_jobs() {
            c.start_change(&j.abs);
        }
        let was = c.changes().first().cloned().ok_or_else(|| anyhow::anyhow!("no change"))?;
        c.set_change("/w/a.rs", Some(FileChange { added: 2, ..was }), None);
        let files = own(&mut c, "toolu_b", "A!\nB\n")?;
        assert_eq!(files.first().map(|f| (f.get("kept").cloned(), f.get("why").cloned())), Some((Some(serde_json::json!(false)), Some(serde_json::json!("unknown")))));
        Ok(())
    }

    /// What it keeps of files as turns began is 64 MiB at most, however much they edit: past it, a
    /// turn isn't kept, and asked for, it says so (its edits show one by one from its events).
    #[test]
    fn what_it_keeps_for_subagents_own_edits_is_64_mib_at_most() -> anyhow::Result<()> {
        use super::super::model::{BY_AGENT, FileChange};
        let mut c = Core::new();
        let big = "x\n".repeat(1 << 19); // 1 MiB
        for i in 0..80 {
            let abs = format!("/w/{i}.rs");
            c.note_baseline(&abs, Baseline::Text(big.clone()));
            c.want_change(&abs, "f.rs", BY_AGENT);
            c.note_baseline(&abs, Baseline::Text(big.clone()));
            c.want_change(&abs, "f.rs", "toolu_a");
            assert!(c.own_kept() <= OWN_MAX, "{i}: {}", c.own_kept());
            for j in c.take_change_jobs() {
                c.start_change(&j.abs);
            }
        }
        assert_eq!(c.own_kept(), OWN_MAX);
        for i in [0, 79] {
            let change = FileChange { path: format!("{i}.rs"), tree: None, created: false, deleted: false, added: 1, removed: 0, hunks: Vec::new(), truncated: true, at: 1, by: Vec::new(), place: None };
            c.set_change(&format!("/w/{i}.rs"), Some(change), None);
        }
        let files = own(&mut c, "toolu_a", &big)?;
        let kept: Vec<(Option<&str>, Option<&serde_json::Value>, Option<&serde_json::Value>)> = files.iter().map(|f| (f.get("path").and_then(serde_json::Value::as_str), f.get("kept"), f.get("why"))).collect();
        assert_eq!(kept, vec![(Some("0.rs"), Some(&serde_json::json!(true)), None), (Some("79.rs"), Some(&serde_json::json!(false)), Some(&serde_json::json!("cap")))]);
        Ok(())
    }

    /// A turn begun by a harness that reports patches is worked out by the file's change job, and
    /// what it keeps counts toward the cap.
    #[test]
    fn a_patch_turn_waits_for_its_change_job() {
        use super::super::model::{BY_AGENT, Hunk};
        let mut c = Core::new();
        c.note_baseline("/w/a.rs", Baseline::Text("a\n".into()));
        c.want_change("/w/a.rs", "a.rs", BY_AGENT);
        let hunks = vec![Hunk { old_start: 1, old_lines: 1, new_start: 1, new_lines: 1, lines: vec!["-b".into(), "+c".into()] }];
        c.note_baseline("/w/a.rs", Baseline::Reverse(hunks.clone()));
        c.want_change("/w/a.rs", "a.rs", "kid");
        let jobs = c.take_change_jobs();
        assert_eq!(jobs.iter().map(|j| j.turn.clone()).collect::<Vec<_>>(), vec![Some((1, hunks))]);
        c.found("/w/a.rs", super::super::diff::Found { change: None, baseline: None, turn: Some((1, Baseline::Text("b\n".into()))) });
        assert_eq!(c.own_kept(), 2);
    }

    #[test]
    fn unchanged_diffs_do_not_resend_the_changeset() {
        use super::super::model::{FileChange, Hunk};
        let mut c = Core::new();
        c.take_out();
        let first = FileChange {
            path: "a.rs".into(), tree: None, created: true, deleted: false, added: 1, removed: 0,
            hunks: vec![Hunk { old_start: 0, old_lines: 0, new_start: 1, new_lines: 1, lines: vec!["+one".into()] }],
            truncated: false, at: 1, by: Vec::new(), place: None,
        };
        c.set_change("/a.rs", Some(first.clone()), None);
        assert!(c.take_out().iter().any(|u| matches!(u, Update::Changes { files } if files.as_slice() == std::slice::from_ref(&first))));
        let mut same = first.clone();
        same.at = 2;
        c.set_change("/a.rs", Some(same), Some(Baseline::Absent));
        assert!(c.take_out().is_empty());
        assert_eq!(c.baselines.get("/a.rs"), Some(&Baseline::Absent));
        assert_eq!(c.changes(), vec![first.clone()]);
        let mut changed = first;
        changed.at = 3;
        changed.hunks = vec![Hunk { old_start: 0, old_lines: 0, new_start: 1, new_lines: 1, lines: vec!["+two".into()] }];
        c.set_change("/a.rs", Some(changed.clone()), None);
        assert!(c.take_out().iter().any(|u| matches!(u, Update::Changes { files } if files.as_slice() == std::slice::from_ref(&changed))));
        c.set_change("/a.rs", None, None);
        assert!(c.take_out().iter().any(|u| matches!(u, Update::Changes { files } if files.is_empty())));
        assert_eq!((c.state.files_changed, c.state.lines_added, c.state.lines_removed), (0, 0, 0));
        c.set_change("/a.rs", None, None);
        assert!(c.take_out().is_empty());
    }

    fn task(id: &str, tool: Option<&str>, status: &str) -> Task {
        Task { id: id.into(), tool_id: tool.map(str::to_owned), status: status.into(), class: Some("shell".into()), ..Task::default() }
    }

    fn status_of(c: &Core, id: &str) -> Option<ToolStatus> {
        c.get(id).and_then(|e| match &e.body {
            Body::Tool(t) => Some(t.status),
            _ => None,
        })
    }

    #[test]
    fn a_state_keeps_its_tasks_bounded_and_the_live_ones_whole() -> anyhow::Result<()> {
        let mut c = Core::new();
        c.take_out();
        // A long Codex session: a heredoc in nearly every finished terminal, one server running.
        let server = format!("python3 -m http.server 17873 # {}", "s".repeat(30_000));
        c.state.tasks.push(Task { command: Some(server.clone()), ..task("terminal-server", Some("server"), "running") });
        c.state.tasks.push(task("child", Some("spawn"), "paused"));
        // A subagent long finished: its row stays (it's how its thread is found) while shells go.
        c.state.tasks.push(Task { class: Some("agent".into()), ..task("01a15b9d", Some("call_spawn"), "completed") });
        for i in 0..TASKS_KEPT + 48 {
            c.state.tasks.push(Task { command: Some(format!("cat > index.html <<'HTML'\n{}\nHTML", "y".repeat(20_000))), ..task(&format!("terminal-{i}"), Some(&format!("exec-{i}")), "completed") });
        }
        c.task_output.entry("terminal-0".into()).or_default().append(b"old output");
        c.task_output.entry("terminal-60".into()).or_default().append(b"kept output");
        c.touch_state();
        let sent = |out: Vec<Update>| {
            out.into_iter().find_map(|u| match u {
                Update::State { state } => Some(*state),
                _ => None,
            })
        };
        let state = sent(c.take_out()).ok_or_else(|| anyhow::anyhow!("no state"))?;
        assert_eq!(state.tasks.len(), TASKS_KEPT);
        // The live ones whole (stopping a terminal finds it by its whole command), the oldest
        // finished gone with the output kiln kept of them.
        assert_eq!(state.tasks.first().and_then(|t| t.command.clone()), Some(server));
        assert!(state.tasks.iter().any(|t| t.id == "child") && state.tasks.iter().any(|t| t.id == "01a15b9d"));
        assert!(!state.tasks.iter().any(|t| t.id == "terminal-50") && state.tasks.iter().any(|t| t.id == "terminal-51"));
        assert!(!c.task_output.contains_key("terminal-0") && c.task_output.contains_key("terminal-60"));
        let ended = state.tasks.iter().find(|t| t.id == "terminal-60").and_then(|t| t.command.clone()).unwrap_or_default();
        assert!(ended.len() <= ENDED_COMMAND_MAX && ended.starts_with("cat > index.html") && ended.ends_with("\nHTML"), "{}", ended.len());
        assert!(serde_json::to_vec(&Update::State { state: Box::new(state.clone()) })?.len() < 512 * 1024, "fits one frame");
        // Bounded once, it stays as it is.
        c.touch_state();
        assert_eq!(sent(c.take_out()).map(|s| s.tasks), Some(state.tasks));
        Ok(())
    }

    #[test]
    fn what_a_harness_ran_ends_with_it_but_what_kiln_took_over_does_not() {
        let mut c = Core::new();
        c.state.tasks = vec![
            task("terminal-server", Some("server"), "running"),
            Task { class: Some("agent".into()), ..task("child", Some("spawn"), "paused") },
            task("left-4242", None, "running"),
            Task { ended: Some(5), ..task("terminal-done", Some("done"), "failed") },
        ];
        c.upsert("server", None, tool(ToolStatus::Running));
        c.upsert("spawn", None, tool(ToolStatus::Done));
        c.upsert("done", None, tool(ToolStatus::Error));
        c.upsert("child:child:command", Some("spawn".into()), tool(ToolStatus::Pending));
        c.upsert("child:child:said", Some("spawn".into()), Body::Assistant { text: "Checking".into(), streaming: true });
        c.take_out();
        c.end_harness_work();
        let status = |id: &str| c.state.tasks.iter().find(|t| t.id == id).map(|t| (t.status.clone(), t.ended.is_some()));
        assert_eq!(status("terminal-server"), Some(("stopped".to_owned(), true)));
        assert_eq!(status("child"), Some(("stopped".to_owned(), true)));
        assert_eq!(status("left-4242"), Some(("running".to_owned(), false)), "kiln's own, taken back over, runs apart from it");
        assert_eq!(c.state.tasks.iter().find(|t| t.id == "terminal-done").and_then(|t| t.ended), Some(5));
        assert_eq!(
            ["server", "spawn", "done", "child:child:command"].map(|id| status_of(&c, id)),
            [Some(ToolStatus::Cancelled), Some(ToolStatus::Done), Some(ToolStatus::Error), Some(ToolStatus::Cancelled)]
        );
        assert!(c.get("server").is_some_and(|e| matches!(&e.body, Body::Tool(t) if t.ended.is_some())));
        // All of it stays to read.
        assert!(c.get("child:child:said").is_some_and(|e| matches!(&e.body, Body::Assistant { text, streaming: false } if text == "Checking")));
        assert_eq!(c.events().count(), 5);
        assert!(c.take_out().iter().any(|u| matches!(u, Update::State { .. })));
    }

    #[test]
    fn going_on_after_an_upgrade_settles_only_what_the_harness_before_a_switch_left_open() {
        let mut c = Core::new();
        c.harness = Some("Codex".into());
        c.upsert("exec-server", None, tool(ToolStatus::Running));
        c.state.tasks.push(task("terminal-exec-server", Some("exec-server"), "running"));
        c.harness = Some("Claude Code".into());
        c.upsert("toolu_1", None, tool(ToolStatus::Running));
        c.upsert("msg:0", None, Body::Assistant { text: "Working".into(), streaming: true });
        c.state.tasks.push(task("b7", Some("toolu_1"), "running"));
        c.settle_foreign();
        assert_eq!([status_of(&c, "exec-server"), status_of(&c, "toolu_1")], [Some(ToolStatus::Cancelled), Some(ToolStatus::Running)]);
        assert_eq!(c.state.tasks.iter().map(|t| t.status.as_str()).collect::<Vec<_>>(), ["stopped", "running"]);
        assert!(c.get("msg:0").is_some_and(|e| matches!(&e.body, Body::Assistant { streaming: true, .. })));
    }

    #[test]
    fn kept_task_output_reads_from_an_offset() {
        let mut o = TaskOutput::default();
        o.append(b"hello ");
        o.append(b"world");
        assert_eq!(o.since(0), (b"hello world".to_vec(), 11, false));
        assert_eq!(o.since(6), (b"world".to_vec(), 11, false));
        assert_eq!(o.since(11), (Vec::new(), 11, false));
        let big = vec![b'x'; TASK_OUTPUT_MAX + 10];
        o.append(&big);
        let (bytes, offset, truncated) = o.since(0);
        assert_eq!((bytes.len(), offset, truncated), (TASK_OUTPUT_MAX, 11 + TASK_OUTPUT_MAX as u64 + 10, true));
    }

    #[test]
    fn queued_attachments_never_carry_inline_base64_in_state_updates() -> anyhow::Result<()> {
        use super::super::model::{Attachment, QueueItem};
        let mut c = Core::new();
        let big = Attachment { name: "photo.png".into(), mime: "image/png".into(), data_base64: "A".repeat(1024), file_id: None, path: Some("/tmp/photo.png".into()) };
        c.state.queue.push(QueueItem { id: "m1".into(), text: "look".into(), at: 1, attachments: vec![big.clone()], overrides: None, reply_to: None });
        let mut t = task("sub-1", Some("t1"), "running");
        t.queue.push(QueueItem { id: "m2".into(), text: "sub".into(), at: 2, attachments: vec![big], overrides: None, reply_to: None });
        c.state.tasks.push(t);
        c.touch_state();
        let live = c.take_out().into_iter().find_map(|u| if let Update::State { state } = u { Some(*state) } else { None }).ok_or_else(|| anyhow::anyhow!("no live state"))?;
        assert!(live.queue.iter().flat_map(|q| &q.attachments).all(|a| a.data_base64.is_empty()));
        assert!(live.tasks.iter().flat_map(|t| &t.queue).flat_map(|q| &q.attachments).all(|a| a.data_base64.is_empty()));
        assert_eq!(live.queue.first().and_then(|q| q.attachments.first()).and_then(|a| a.path.as_deref()), Some("/tmp/photo.png"));
        let snap = c.snapshot(256 * 1024).into_iter().find_map(|u| if let Update::State { state } = u { Some(*state) } else { None }).ok_or_else(|| anyhow::anyhow!("no snapshot state"))?;
        assert!(snap.queue.iter().flat_map(|q| &q.attachments).all(|a| a.data_base64.is_empty()));
        assert!(snap.tasks.iter().flat_map(|t| &t.queue).flat_map(|q| &q.attachments).all(|a| a.data_base64.is_empty()));
        Ok(())
    }
}
