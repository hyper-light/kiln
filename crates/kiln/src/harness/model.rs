//! The normalized model every harness adapter produces and the UI renders: a timeline of events
//! (prompts, replies, thinking, tool calls with real diffs, notices), the live state of the session
//! (status, mode, pending approvals, kiln's message queue, subagent tasks, usage) and the commands
//! a person can give it. Adapters translate their harness's own protocol into this; nothing here is
//! specific to one harness.

use serde::{Deserialize, Serialize};

/// Longest tool output kept per call (the head and the tail survive; the middle is elided).
pub const OUTPUT_MAX: usize = 24 * 1024;
/// Longest text kept per message.
pub const TEXT_MAX: usize = 256 * 1024;

/// One item of the timeline. Upserted by `id`: a tool call is first sent running, then again
/// with its result; a streaming reply grows until it is final. Read by hand, as its derive would
/// read it (see its `Deserialize`).
#[derive(Debug, Clone, Serialize, PartialEq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Event {
    pub id: String,
    /// Order of first appearance in the session.
    pub seq: u64,
    /// Unix milliseconds.
    pub at: i64,
    /// The subagent run (its spawning tool call's id) this event belongs to; None for the main thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub parent: Option<String>,
    /// The harness that was running when it appeared ("Claude Code", "Codex"): a conversation
    /// switched between harnesses keeps who said what.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub by: Option<String>,
    #[serde(flatten)]
    pub body: Body,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Body {
    /// Something the person (or a peer, or the system) said to the agent.
    User {
        text: String,
        #[serde(default, skip_serializing_if = "is_zero")]
        images: u32,
        /// The id kiln gave the message when it sent it (matches a queue item / delivery state).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        client_id: Option<String>,
        /// "human", "system" (task notifications, reminders) ...
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        origin: Option<String>,
        /// Names of the files attached to it (images are counted in `images` too).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<String>,
        /// The event it answers (a messenger-style reply), shown as its quote.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        reply_to: Option<String>,
    },
    Assistant {
        text: String,
        #[serde(default, skip_serializing_if = "is_false")]
        streaming: bool,
    },
    Thinking {
        text: String,
        #[serde(default, skip_serializing_if = "is_false")]
        streaming: bool,
        /// The model thought, but only a signature was kept (the text is not available).
        #[serde(default, skip_serializing_if = "is_false")]
        redacted: bool,
    },
    Tool(Box<ToolCall>),
    /// Interruptions, compactions, errors, retries, hook output.
    Notice {
        level: Level,
        text: String,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Info,
    Warn,
    Error,
}

/// An event read as serde's derive reads one (its `body` flattened, `Body` tagged by `kind`: the same events, the
/// same refusals), without the two buffers the derive reads it into first: every field it doesn't name itself, read
/// whole into one (the flattened body's), then all of those but the tag again into another (the tagged body's), each
/// text copied into each. Here the body is read from the map as it comes, once its tag has come, the event's own
/// fields taken out wherever they are; only a field of its body that comes before its tag is kept aside (as JSON)
/// until the tag says what the body is. Every writer of an event puts its tag first of its body's fields (serde's
/// serializer writes the event's own fields, then the tag, then the body's), so none is. Goal 9, plan 01a1a87b2cec
/// step 5: an agent session's events are most of what its runner sends, each read on the hub's loop (rt9's calm
/// profile: the runners' updates' JSON 1.1% of the process's samples, a fifth of the loop's own).
impl<'de> Deserialize<'de> for Event {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_map(EventVisitor)
    }
}

/// [`Body`]'s variants, in its order.
#[derive(Clone, Copy)]
enum BodyKind {
    User,
    Assistant,
    Thinking,
    Tool,
    Notice,
}

impl BodyKind {
    const ALL: [BodyKind; 5] = [BodyKind::User, BodyKind::Assistant, BodyKind::Thinking, BodyKind::Tool, BodyKind::Notice];
    /// Their tags (`rename_all = "snake_case"`), in their order: what an unknown one is told it isn't, as the derive
    /// tells it.
    const TAGS: [&'static str; 5] = ["user", "assistant", "thinking", "tool", "notice"];
}

/// A body's tag as the derive reads it (its variant identifier, read from what the derive kept of it): by name, or by
/// its variant's index; anything else refused in the derive's words.
struct Tag(BodyKind);

impl<'de> Deserialize<'de> for Tag {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(TagVisitor)
    }
}

struct TagVisitor;

impl<'de> serde::de::Visitor<'de> for TagVisitor {
    type Value = Tag;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("variant identifier")
    }

    fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Tag, E> {
        usize::try_from(v).ok().and_then(|i| BodyKind::ALL.get(i)).map(|k| Tag(*k)).ok_or_else(|| E::invalid_value(serde::de::Unexpected::Unsigned(v), &"variant index 0 <= i < 5"))
    }

    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Tag, E> {
        BodyKind::TAGS.iter().position(|t| *t == v).and_then(|i| BodyKind::ALL.get(i)).map(|k| Tag(*k)).ok_or_else(|| E::unknown_variant(v, &BodyKind::TAGS))
    }

    fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> Result<Tag, E> {
        match std::str::from_utf8(v) {
            Ok(v) => self.visit_str(v),
            Err(_) => Err(E::unknown_variant(&String::from_utf8_lossy(v), &BodyKind::TAGS)),
        }
    }
}

/// An event's own fields, by name.
#[derive(Clone, Copy)]
enum Own {
    Id,
    Seq,
    At,
    Parent,
    By,
}

impl Own {
    fn name(self) -> &'static str {
        match self {
            Own::Id => "id",
            Own::Seq => "seq",
            Own::At => "at",
            Own::Parent => "parent",
            Own::By => "by",
        }
    }
}

/// What a key of an event's map names: one of its own fields, its body's tag, or a field of its body (borrowed from
/// what's read where it can be).
enum Key<'de> {
    Own(Own),
    Kind,
    Body(std::borrow::Cow<'de, str>),
}

impl<'k> Key<'k> {
    /// The key `name` names, but a body's field.
    fn named(name: &str) -> Option<Key<'k>> {
        Some(match name {
            "id" => Key::Own(Own::Id),
            "seq" => Key::Own(Own::Seq),
            "at" => Key::Own(Own::At),
            "parent" => Key::Own(Own::Parent),
            "by" => Key::Own(Own::By),
            "kind" => Key::Kind,
            _ => return None,
        })
    }
}

impl<'de> Deserialize<'de> for Key<'de> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_identifier(KeyVisitor)
    }
}

struct KeyVisitor;

impl<'de> serde::de::Visitor<'de> for KeyVisitor {
    type Value = Key<'de>;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("field identifier")
    }

    fn visit_borrowed_str<E: serde::de::Error>(self, v: &'de str) -> Result<Key<'de>, E> {
        Ok(Key::named(v).unwrap_or(Key::Body(std::borrow::Cow::Borrowed(v))))
    }

    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Key<'de>, E> {
        Ok(Key::named(v).unwrap_or_else(|| Key::Body(std::borrow::Cow::Owned(v.to_owned()))))
    }

    fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Key<'de>, E> {
        Ok(Key::named(&v).unwrap_or(Key::Body(std::borrow::Cow::Owned(v))))
    }
}

/// An event's own fields as they're read: each once at most, as the derive allows.
#[derive(Default)]
struct OwnFields {
    id: Option<String>,
    seq: Option<u64>,
    at: Option<i64>,
    parent: Option<Option<String>>,
    by: Option<Option<String>>,
}

impl OwnFields {
    /// Field `f`'s value, the next of `map`'s: a second of it refused as the derive refuses it, before its value is read.
    fn take<'de, A: serde::de::MapAccess<'de>>(&mut self, f: Own, map: &mut A) -> Result<(), A::Error> {
        use serde::de::Error as _;
        let had = match f {
            Own::Id => self.id.is_some(),
            Own::Seq => self.seq.is_some(),
            Own::At => self.at.is_some(),
            Own::Parent => self.parent.is_some(),
            Own::By => self.by.is_some(),
        };
        if had {
            return Err(A::Error::duplicate_field(f.name()));
        }
        match f {
            Own::Id => self.id = Some(map.next_value()?),
            Own::Seq => self.seq = Some(map.next_value()?),
            Own::At => self.at = Some(map.next_value()?),
            Own::Parent => self.parent = Some(map.next_value()?),
            Own::By => self.by = Some(map.next_value()?),
        }
        Ok(())
    }

    /// The event of these fields and `body`: the first field it must have that's missing refused as the derive refuses
    /// it, in its order.
    fn event<E: serde::de::Error>(self, body: Body) -> Result<Event, E> {
        let id = self.id.ok_or_else(|| E::missing_field("id"))?;
        let seq = self.seq.ok_or_else(|| E::missing_field("seq"))?;
        let at = self.at.ok_or_else(|| E::missing_field("at"))?;
        Ok(Event { id, seq, at, parent: self.parent.flatten(), by: self.by.flatten(), body })
    }

    /// [`OwnFields::event`]'s refusal, with no body to make one of.
    fn missing<E: serde::de::Error>(&self) -> Result<(), E> {
        if self.id.is_none() {
            return Err(E::missing_field("id"));
        }
        if self.seq.is_none() {
            return Err(E::missing_field("seq"));
        }
        if self.at.is_none() {
            return Err(E::missing_field("at"));
        }
        Ok(())
    }
}

struct EventVisitor;

impl<'de> serde::de::Visitor<'de> for EventVisitor {
    type Value = Event;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("struct Event")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Event, A::Error> {
        use serde::de::Error as _;
        let mut own = OwnFields::default();
        // Its body's fields that come before its tag, as they came.
        let mut early: Vec<(String, serde_json::Value)> = Vec::new();
        loop {
            match map.next_key::<Key<'de>>()? {
                Some(Key::Own(f)) => own.take(f, &mut map)?,
                Some(Key::Body(name)) => early.push((name.into_owned(), map.next_value()?)),
                // Its tag: its body read from what came of it before, then from the rest as it comes.
                Some(Key::Kind) => {
                    let Tag(kind) = map.next_value()?;
                    let rest = Rest { early: early.into_iter(), held: None, map, own: &mut own };
                    let body = body_of(kind, serde::de::value::MapAccessDeserializer::new(rest))?;
                    return own.event(body);
                }
                // No tag at all: what of its own is missing first, then the tag, as the derive says them.
                None => {
                    own.missing::<A::Error>()?;
                    return Err(A::Error::missing_field("kind"));
                }
            }
        }
    }
}

/// An event's map as its body reads it, once its tag has come: the body's fields that came before the tag first, as
/// they came, then the rest as it comes, the event's own fields taken out wherever they are and a second tag refused,
/// as the derive refuses it.
struct Rest<'a, A> {
    early: std::vec::IntoIter<(String, serde_json::Value)>,
    /// The value of the early field whose key was just read.
    held: Option<serde_json::Value>,
    map: A,
    own: &'a mut OwnFields,
}

impl<'de, A: serde::de::MapAccess<'de>> serde::de::MapAccess<'de> for Rest<'_, A> {
    type Error = A::Error;

    fn next_key_seed<K: serde::de::DeserializeSeed<'de>>(&mut self, seed: K) -> Result<Option<K::Value>, A::Error> {
        use serde::de::{Error as _, IntoDeserializer as _};
        if let Some((name, value)) = self.early.next() {
            self.held = Some(value);
            return seed.deserialize(name.into_deserializer()).map(Some);
        }
        loop {
            match self.map.next_key::<Key<'de>>()? {
                None => return Ok(None),
                Some(Key::Own(f)) => self.own.take(f, &mut self.map)?,
                Some(Key::Kind) => return Err(A::Error::duplicate_field("kind")),
                Some(Key::Body(name)) => return seed.deserialize(name.into_deserializer()).map(Some),
            }
        }
    }

    fn next_value_seed<V: serde::de::DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, A::Error> {
        use serde::de::Error as _;
        match self.held.take() {
            Some(value) => seed.deserialize(value).map_err(A::Error::custom),
            None => self.map.next_value_seed(seed),
        }
    }
}

/// The body of kind `kind`, its fields read from `rest` (the event's map past its tag, its own fields out of it).
/// Each variant's fields as [`Body`] declares them, with the same defaults: kept in step with it (`tests`, every
/// variant read back as the derive reads it).
fn body_of<'de, D: serde::Deserializer<'de>>(kind: BodyKind, rest: D) -> Result<Body, D::Error> {
    #[derive(Deserialize)]
    struct UserOf {
        text: String,
        #[serde(default)]
        images: u32,
        #[serde(default)]
        client_id: Option<String>,
        #[serde(default)]
        origin: Option<String>,
        #[serde(default)]
        attachments: Vec<String>,
        #[serde(default)]
        reply_to: Option<String>,
    }
    #[derive(Deserialize)]
    struct AssistantOf {
        text: String,
        #[serde(default)]
        streaming: bool,
    }
    #[derive(Deserialize)]
    struct ThinkingOf {
        text: String,
        #[serde(default)]
        streaming: bool,
        #[serde(default)]
        redacted: bool,
    }
    #[derive(Deserialize)]
    struct NoticeOf {
        level: Level,
        text: String,
    }
    Ok(match kind {
        BodyKind::User => {
            let UserOf { text, images, client_id, origin, attachments, reply_to } = UserOf::deserialize(rest)?;
            Body::User { text, images, client_id, origin, attachments, reply_to }
        }
        BodyKind::Assistant => {
            let AssistantOf { text, streaming } = AssistantOf::deserialize(rest)?;
            Body::Assistant { text, streaming }
        }
        BodyKind::Thinking => {
            let ThinkingOf { text, streaming, redacted } = ThinkingOf::deserialize(rest)?;
            Body::Thinking { text, streaming, redacted }
        }
        BodyKind::Tool => Body::Tool(Box::new(ToolCall::deserialize(rest)?)),
        BodyKind::Notice => {
            let NoticeOf { level, text } = NoticeOf::deserialize(rest)?;
            Body::Notice { level, text }
        }
    })
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// What kind of thing a tool does, so the UI can render it properly whatever the harness named it.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    /// Runs a shell command.
    Shell,
    /// Changes a file (edit, write, patch, notebook).
    Edit,
    Read,
    /// Searches files or names (grep, glob, ls).
    Search,
    Web,
    /// Starts a subagent.
    Agent,
    Skill,
    Todo,
    /// Asks the person something (multiple choice).
    Question,
    /// Presents a plan for approval.
    Plan,
    Mcp,
    Other,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    /// Proposed, not yet started (or waiting for approval).
    Pending,
    Running,
    Done,
    Error,
    Denied,
    /// The turn was interrupted before it finished.
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ToolCall {
    pub tool_id: String,
    /// The harness's own name for the tool (Bash, Edit, mcp__github__search ...).
    pub name: String,
    pub tool: ToolKind,
    /// One line: the command, the path, the pattern, the question.
    pub title: String,
    /// A second line: the command's description, a line range, the search root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub detail: Option<String>,
    /// The input as the harness gave it (long strings shortened).
    pub input: serde_json::Value,
    pub status: ToolStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
    /// File changes, as unified hunks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diffs: Vec<FileDiff>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub todos: Vec<Todo>,
    /// The subagent task this call started (for Agent/Task tools).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub task: Option<String>,
    /// Exit code for shell commands, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub exit_code: Option<i32>,
    pub started: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub ended: Option<i64>,
    /// For an MCP tool: its server, and the tool's own name (`mcp__github__search` → "github",
    /// "search").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub server: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub tool_short: Option<String>,
    /// For a skill run: the skill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub skill: Option<String>,
    /// A command run on another machine (kiln reach): the runner it ran on once one is picked, what
    /// it must be (`linux/amd64`) until then, or empty while kiln picks the best.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub runner: Option<String>,
}

impl ToolCall {
    /// Fill in what the harness's naming says: an MCP tool's server and own name, a skill's name.
    pub fn annotate(&mut self) {
        if self.server.is_none()
            && let Some((server, tool)) = self.name.strip_prefix("mcp__").and_then(|rest| rest.split_once("__"))
            && !server.is_empty()
        {
            self.server = Some(server.to_owned());
            self.tool_short = Some(tool.to_owned());
            if self.tool == ToolKind::Other {
                self.tool = ToolKind::Mcp;
            }
        }
        if self.skill.is_none() && (self.tool == ToolKind::Skill || self.name == "Skill") {
            self.skill = ["skill", "command", "name"]
                .iter()
                .find_map(|k| self.input.get(*k).and_then(serde_json::Value::as_str))
                .map(|s| s.trim_start_matches('/').to_owned())
                .filter(|s| !s.is_empty());
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct FileDiff {
    pub path: String,
    /// The file did not exist before.
    #[serde(default, skip_serializing_if = "is_false")]
    pub created: bool,
    pub hunks: Vec<Hunk>,
}

/// One unified-diff hunk; `lines` carry their ' ', '-' or '+' prefix.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Hunk {
    pub old_start: u32,
    pub old_lines: u32,
    pub new_start: u32,
    pub new_lines: u32,
    pub lines: Vec<String>,
}

/// One file's cumulative change over the whole session: from how it was before the agent first
/// touched it to how it is now.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct FileChange {
    /// Relative to its working tree's top ([`FileChange::tree`]) when it's in one, else to the
    /// session's directory when inside it.
    pub path: String,
    /// The top of the git working tree it's in, when that's one of the session's repository's: its
    /// folder's own, or a worktree of it the agent works in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub tree: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub created: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub deleted: bool,
    pub added: u32,
    pub removed: u32,
    pub hunks: Vec<Hunk>,
    /// Too large (or binary) to show; counts only.
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
    /// Unix ms of the last change.
    pub at: i64,
    /// Who changed it, in the order they first did: the agent itself ([`BY_AGENT`]) or a subagent
    /// run of its harness's, by its spawning call's id (as its events' [`Event::parent`] names it).
    /// None from a runner that doesn't say.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub by: Vec<String>,
    /// Whose it is: the Changes tab's scope shows this project's at first. None from a runner that
    /// doesn't say: read as this project's, so it shows at every scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub place: Option<FilePlace>,
}

/// [`FileChange::by`]'s name for the agent itself, beside its subagents' runs.
pub const BY_AGENT: &str = "main";

/// Whose a changed file is (docs/agents.md, "Who changed a file, and whose it is").
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum FilePlace {
    /// This project's: in the agent's folder or one it moved to, or in a working tree of their
    /// repository, wherever that is.
    Project,
    /// Anything else it changed for the person: another repository, their home folder's files, the
    /// instructions and settings they keep in a harness's folder.
    User,
    /// An agent's own: a harness's state (its memory, transcripts, caches), kiln's own folders, and
    /// the machine's cache and temporary files.
    Agent,
}

impl FileChange {
    /// Which file of its changeset it is: what a changeset's patch names it by.
    pub fn key(&self) -> FileKey {
        FileKey { path: self.path.clone(), tree: self.tree.clone() }
    }

    /// The change with its diff left out, its counts kept: too large to send as it is.
    pub fn counts_only(&self) -> Self {
        Self { hunks: Vec::new(), truncated: true, ..self.clone() }
    }
}

/// A file of a changeset, as its [`FileChange`] names it: its path, and the top of its working
/// tree when it's in one. A changeset's patch says a file is gone from it by this.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct FileKey {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub tree: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Todo {
    pub text: String,
    /// "pending", "in_progress", "completed".
    pub status: String,
}

/// Where a session is in its life.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(rename = "SessionStatus"))]
#[serde(rename_all = "snake_case")]
pub enum Status {
    #[default]
    Starting,
    /// Waiting for the person.
    Idle,
    /// Working on a turn.
    Running,
    /// Waiting for an approval or an answer.
    Waiting,
    /// The harness process ended (it can be restarted from where it was).
    Exited,
    /// Its machine is not connected right now (the agent keeps running there).
    Disconnected,
    /// Its harness's process is gone while its machine is connected: no runner of it holds the
    /// session (the runner process that held it ended, and the one there now didn't take it).
    /// Offline is only ever a machine that is: this one is resumed in place, under its id
    /// (`POST /api/harness/sessions/{id}/resume`, `agents.resume`). Why: its `exit`.
    Crashed,
}

/// A decision the agent is waiting for: a tool call to approve, questions to answer, a plan.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Approval {
    /// The harness's request id (answers go back under it).
    pub id: String,
    pub tool_id: Option<String>,
    pub tool_name: String,
    pub tool: ToolKind,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub detail: Option<String>,
    pub input: serde_json::Value,
    /// For shell tools: the exact command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub command: Option<String>,
    pub cwd: String,
    /// For file changes: what would change, computed against the file as it is now.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diffs: Vec<FileDiff>,
    /// Why the harness is asking (its own words).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub reason: Option<String>,
    /// Ways to allow it from now on, as the harness offers them ("always allow npm test in this
    /// project", "accept edits for this session").
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub always: Vec<AlwaysOption>,
    /// Do not pre-select approve (dangerous command).
    #[serde(default, skip_serializing_if = "is_false")]
    pub default_to_no: bool,
    /// Questions to answer (AskUserQuestion-style tools).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<Question>,
    /// A plan to approve (plan-mode exits).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub plan: Option<String>,
    /// Which subagent is asking, if not the main thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub agent: Option<String>,
    pub at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct AlwaysOption {
    pub label: String,
    /// Where the rule is kept: "session", "project (local)", "project", "user".
    pub scope: String,
    /// The harness's own permission update, sent back verbatim when chosen.
    pub value: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Question {
    /// The harness's own id for it (Codex), when it has one.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    #[serde(default)]
    pub question: String,
    #[serde(default)]
    pub header: String,
    #[serde(default)]
    pub multi: bool,
    /// A free-text answer ("Other") is accepted.
    #[serde(default)]
    pub other: bool,
    /// The answer is a secret: masked as it is typed.
    #[serde(default)]
    pub secret: bool,
    #[serde(default)]
    pub options: Vec<QuestionOption>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct QuestionOption {
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub description: String,
    /// What to show while it is focused (Claude Code: a mockup, code, a comparison).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub preview: String,
}

/// An approval's answers, one per question: `choices`, or the older map (question → its answer as
/// one string) read as one choice each.
pub fn choices_of(answers: Option<std::collections::BTreeMap<String, String>>, choices: Option<Vec<ChoiceAnswer>>) -> Option<Vec<ChoiceAnswer>> {
    choices.or_else(|| answers.map(|m| m.into_iter().map(|(question, a)| ChoiceAnswer { question, selected: vec![a], ..ChoiceAnswer::default() }).collect()))
}

/// The answer to one question (`Command::Approve::choices`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ChoiceAnswer {
    /// The question's text; `id` its id when it has one.
    #[serde(default)]
    pub question: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub id: Option<String>,
    /// The labels of the options chosen.
    #[serde(default)]
    pub selected: Vec<String>,
    /// A free-text answer ("Other").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub other: Option<String>,
    /// A note with the answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub note: Option<String>,
}

/// A message kiln holds until the agent's current turn ends.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct QueueItem {
    pub id: String,
    pub text: String,
    pub at: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub overrides: Option<Overrides>,
    /// The event it answers (a messenger-style reply): its quote rides with the message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub reply_to: Option<String>,
}

/// What the timeline shows of a message's attachments: (images, file names).
pub fn attachment_summary(list: &[Attachment]) -> (u32, Vec<String>) {
    let images = u32::try_from(list.iter().filter(|a| a.is_image()).count()).unwrap_or(u32::MAX);
    (images, list.iter().map(|a| a.name.clone()).collect())
}

/// How a message should reach a busy agent.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SendMode {
    /// Wait in kiln's queue until the current turn ends.
    #[default]
    Queue,
    /// Into the running turn without stopping it (the agent sees it at its next step).
    Steer,
    /// Stop the current turn and send at once.
    Now,
}

/// Where a sent message is: written to the agent, accepted into its queue, being worked on,
/// finished, or dropped.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    Sent,
    Queued,
    Started,
    Completed,
    Cancelled,
}

/// A subagent or background task.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Task {
    pub id: String,
    /// The tool call that started it (its events carry this as `parent`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub tool_id: Option<String>,
    pub description: String,
    /// "general-purpose", "Explore", "shell", ...
    #[serde(default)]
    pub kind: String,
    /// "running", "completed", "failed", "stopped", "killed", "paused", "pending".
    pub status: String,
    #[serde(default)]
    pub background: bool,
    #[serde(default)]
    pub depth: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub parent_task: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub last_tool: Option<String>,
    #[serde(default)]
    pub tokens: u64,
    #[serde(default)]
    pub tool_uses: u64,
    #[serde(default)]
    pub duration_ms: u64,
    pub started: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub ended: Option<i64>,
    /// What it is: "shell" (a command left running), "monitor" (a watch whose events wake the
    /// agent), "agent" (a subagent), "workflow", "mcp" (an MCP call moved to the background).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub class: Option<String>,
    /// The command it runs (shells, monitors) and where.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub cwd: Option<String>,
    /// Where its output is written on its machine (read through the task output endpoint).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub output: Option<String>,
    /// The harness's own handle for its process (Codex).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub process: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub exit_code: Option<i32>,
    /// A monitor's events so far, and the latest one (one line).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub events: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub last_event: Option<String>,
    /// Who a monitor's events wake: "agent" (the session), or the subagent task that started it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub wakes: Option<String>,
    /// kiln can stop it (`stop_task`).
    #[serde(default)]
    pub stoppable: bool,
    /// How a person's message reaches this subagent now (`Command::Send` with its `task`): queued
    /// for when it finishes, steered into its turn, or sent now, its turn stopped. Empty: it takes
    /// none (it ended, or its harness lets nothing in), and what's written goes to the agent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub takes: Vec<SendMode>,
    /// "parent": a message to it goes by way of the agent that started it, which passes it on
    /// with its own tool (its harness takes nothing else from kiln).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub via: Option<String>,
    /// Messages waiting for it to finish what it's doing, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queue: Vec<QueueItem>,
    /// A person can pause it (`Command::Pause` with its `task`): its harness holds it at its next
    /// tool call (Claude Code's subagents).
    #[serde(default, skip_serializing_if = "is_false")]
    pub pausable: bool,
    /// A person paused it (unix ms): its next tool call, and those of the subagents under it, wait
    /// until they resume it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub paused_at: Option<i64>,
    /// What a person lets it do (`Command::Perms` with its `task`), within its session's and the
    /// subagent's it's under.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub perms: Option<Perms>,
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

/// A task's status, not finished in any way: running, waiting to start, or paused.
pub fn live_task(status: &str) -> bool {
    matches!(status, "running" | "pending" | "paused")
}

impl Task {
    /// Still running (or paused): not finished in any way.
    pub fn live(&self) -> bool {
        live_task(&self.status)
    }

    /// One of the agent's own subagents, not something it left running. Older machines only report
    /// the harness's own task kind: the same as the task inspector's classOf fallback.
    pub fn subagent(&self) -> bool {
        match self.class.as_deref() {
            Some(class) => class == "agent",
            None => !self.kind.starts_with("monitor") && !matches!(self.kind.as_str(), "local_bash" | "local_workflow") && !self.kind.contains("mcp"),
        }
    }

    /// Something it leaves running on its own: a shell, a monitor, a workflow, a background call
    /// or a subagent sent to the background.
    pub fn left_running(&self) -> bool {
        self.live() && (self.background || matches!(self.class.as_deref(), Some("shell" | "monitor" | "workflow" | "mcp")))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Usage {
    pub cost_usd: f64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub turns: u64,
    /// Tokens in the context window right now, and its size, when the harness says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub context_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub context_window: Option<u64>,
}

impl Usage {
    /// Its tokens, in and out: what an attachment's tokens a day count (`crate::ci::attach`) and an agent definition's
    /// token limit holds (`crate::agentdefs::limits`).
    pub fn tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }
}

/// One window of the plan limits of the account a session runs on (what the harness's own
/// /usage shows): how much of it is used and when it starts over.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Limit {
    /// Stable for the harness: "five_hour", "seven_day", "seven_day_opus", "codex.primary", ...
    pub id: String,
    /// "Session (5h)", "Weekly", "Weekly · Opus", ...
    pub label: String,
    /// How much of it is used, 0–100 (None: not a percentage, see `used` and `limit`).
    pub used_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub used: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub limit: Option<f64>,
    /// What `used` and `limit` count ("credits", "USD").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub unit: Option<String>,
    /// Unix ms the window starts over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub resets_at: Option<i64>,
    /// The window's length in short words: "5h", "7d", "month".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub window: Option<String>,
    /// The account it belongs to (as `State::account`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub account: Option<String>,
    /// "allowed", "warning" (close to the limit) or "rejected" (reached), when the harness says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub status: Option<String>,
}

/// Whether the harness has said what it has: an empty list reads as "none" only once it did.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum Known {
    /// Not reported yet (the harness is starting, or has not answered).
    #[default]
    Loading,
    /// Reported: an empty list means there are none.
    Ready,
    /// The harness has no way to report it.
    Unsupported,
}

/// What is known so far of each of the session's inventories (`State::mcp`, `State::skills`,
/// `State::plugins`, `State::limits`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Inventory {
    #[serde(default)]
    pub mcp: Known,
    #[serde(default)]
    pub skills: Known,
    #[serde(default)]
    pub plugins: Known,
    #[serde(default)]
    pub limits: Known,
}

/// One line of the harness's status (its own /status), for the inspector.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct StatusItem {
    pub group: String,
    /// Empty for a line that is a sentence on its own.
    #[serde(default)]
    pub label: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub tone: Option<Tone>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(rename = "StatusTone"))]
#[serde(rename_all = "snake_case")]
pub enum Tone {
    Ok,
    Warn,
    Error,
}

/// An MCP server the session can use, as the harness reports it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct McpServer {
    pub name: String,
    /// Where it is configured: "user", "project", "local", "config", "plugin", "dynamic", ...
    pub scope: String,
    /// "stdio", "http", "sse", "ws", ...
    pub transport: String,
    pub status: McpStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub error: Option<String>,
    pub enabled: bool,
    #[serde(default)]
    pub tools: Vec<McpTool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub resources: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub prompts: Option<u32>,
    /// Its command line (never its environment) or its URL (never credentials or the query).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub target: Option<String>,
    /// What the server calls itself, with its version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub server: Option<String>,
    /// How kiln's harness is signed in to it, where the harness says: "oauth", "bearer",
    /// "signed out".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub auth: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum McpStatus {
    Connected,
    Pending,
    Failed,
    NeedsAuth,
    Disabled,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct McpTool {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub description: Option<String>,
}

/// A skill the harness can use.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Skill {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// "user", "project", "plugin", "builtin", "system", "admin", ...
    pub source: String,
    /// Its SKILL.md on the machine, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub args_hint: Option<String>,
    /// A person can run it (`skill_run`); otherwise only the model uses it.
    pub user_invocable: bool,
    /// Switched on (one that is off is listed, not offered to the model).
    #[serde(default = "yes")]
    pub enabled: bool,
}

fn yes() -> bool {
    true
}

/// A plugin the harness has installed (read-only).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Plugin {
    pub name: String,
    #[serde(default)]
    pub source: String,
    pub enabled: bool,
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub version: Option<String>,
}

/// A permission mode the harness offers.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ModeOption {
    pub id: String,
    pub label: String,
    pub description: String,
    /// Needs an explicit warning before switching (skips all checks).
    #[serde(default, skip_serializing_if = "is_false")]
    pub dangerous: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ModelOption {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub description: String,
    /// The effort levels it takes, lowest first, when the harness says.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub efforts: Vec<String>,
    /// The harness's default model: what a session started without one runs.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub default: bool,
    /// The speeds faster than standard it runs at, slowest first, when the harness says (as
    /// `Meta::speeds` says them for the model in use): kept with the machine's models, so a new
    /// agent can start at one (`Spec::speed`) before any session of it runs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub speeds: Vec<ControlOption>,
}

/// An effort level as people read it: "xhigh" is "Extra high", the rest as they are, capitalized.
pub fn effort_label(id: &str) -> String {
    match id {
        "xhigh" => "Extra high".to_owned(),
        _ => {
            let mut c = id.chars();
            c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
        }
    }
}

/// One entry of a harness's command catalog (`Meta::commands`): every slash command it has, and
/// what running it from kiln does (`route`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SlashCommand {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// The placeholder for its words ("<model>", "[instructions]").
    #[serde(default)]
    pub hint: String,
    /// "Session", "Model & mode", "Context", "Tools & MCP", "Skills", "Plugins" or "Kiln".
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub group: String,
    /// Whether it takes words after its name: "none", "optional" or "required".
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub args: String,
    /// Other names it answers to (never another entry's name).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub route: Route,
}

/// What running a catalog command does.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Route {
    /// Sent as a message: `text` when given (with "{args}" replaced by the words typed after the
    /// name), else "/name words". A skill (`skill`) runs with `skill_run`.
    Prompt {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        text: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        skill: bool,
    },
    /// Sends this kiln `Command` (JSON), with "{args}" and "{client}" in its strings replaced (the
    /// words typed after the name; the asking client). One that answers replies to that client
    /// with `{title, text, format?, filename?}` ("text" or "markdown").
    Control { command: serde_json::Value },
    /// Opens a kiln panel: "model", "permissions", "settings", "mcp", "skills", "plugins",
    /// "hooks", "tasks", "changes", "usage", "status", "context", "files", "new_agent".
    View { view: String },
    /// Not available from kiln, and why.
    Unsupported { reason: String },
    /// Done in the harness's own terminal interface: kiln opens it beside the agent, in a terminal
    /// in the agent's folder on its machine, on `command` (typed by the user when the harness
    /// can't start on one). The agent starts again once it closes, to load what was changed.
    Terminal { command: String },
}

impl Default for Route {
    fn default() -> Self {
        Self::Prompt { text: None, skill: false }
    }
}

impl SlashCommand {
    pub fn new(name: &str, description: &str, hint: &str, group: &str, route: Route) -> Self {
        let args = if hint.starts_with('<') {
            "required"
        } else if hint.is_empty() {
            "none"
        } else {
            "optional"
        };
        Self { name: name.to_owned(), description: description.to_owned(), hint: hint.to_owned(), group: group.to_owned(), args: args.to_owned(), aliases: Vec::new(), route }
    }

    /// The same, answering to other names too.
    pub fn aka(mut self, aliases: &[&str]) -> Self {
        self.aliases = aliases.iter().map(|a| (*a).to_owned()).collect();
        self
    }

    /// Run by the harness itself: sent as "/name words".
    pub fn prompt(name: &str, description: &str, hint: &str, group: &str) -> Self {
        Self::new(name, description, hint, group, Route::default())
    }

    /// A kiln command (`command` as JSON, "{args}" and "{client}" filled in when sent).
    pub fn control(name: &str, description: &str, hint: &str, group: &str, command: serde_json::Value) -> Self {
        Self::new(name, description, hint, group, Route::Control { command })
    }

    pub fn view(name: &str, description: &str, group: &str, view: &str) -> Self {
        Self::new(name, description, "", group, Route::View { view: view.to_owned() })
    }

    pub fn unsupported(name: &str, description: &str, group: &str, reason: &str) -> Self {
        Self::new(name, description, "", group, Route::Unsupported { reason: reason.to_owned() })
    }

    /// One done in the harness's own screen, opened beside the agent on `/name`.
    pub fn terminal(name: &str, description: &str, group: &str) -> Self {
        Self::new(name, description, "", group, Route::Terminal { command: format!("/{name}") })
    }
}

/// The order groups are shown in.
pub fn group_rank(group: &str) -> usize {
    ["Session", "Model & mode", "Context", "Tools & MCP", "Skills", "Plugins", "Kiln"].iter().position(|g| *g == group).unwrap_or(7)
}

/// A catalog in group order, then by name, one entry per name (the first kept), and no alias
/// that is another entry's name (or an alias an earlier entry has).
pub fn sort_catalog(mut c: Vec<SlashCommand>) -> Vec<SlashCommand> {
    let mut seen = std::collections::HashSet::new();
    c.retain(|e| seen.insert(e.name.clone()));
    for e in &mut c {
        e.aliases.retain(|a| seen.insert(a.clone()));
    }
    c.sort_by(|a, b| group_rank(&a.group).cmp(&group_rank(&b.group)).then_with(|| a.name.cmp(&b.name)));
    c
}

/// A control the harness offers (a setting or an action), described so the UI can render it
/// without knowing the harness. Live values are in [`State::control_values`]; changes and
/// actions come back as [`Command::Control`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Control {
    pub id: String,
    /// Where it belongs: "Model", "Permissions", "Thinking", "Subagents", "Context", "MCP",
    /// "Session", "Output", "Hooks".
    pub group: String,
    pub label: String,
    #[serde(default)]
    pub description: String,
    pub kind: ControlKind,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<ControlOption>,
    /// The initial value (the live one is in `State::control_values`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub value: Option<serde_json::Value>,
    /// Ask before doing it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub dangerous: bool,
    /// Can also be set for a single message (`Command::Send::overrides`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub per_turn: bool,
    /// Only while the session has this feature (see `Meta::features`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub requires: Option<String>,
    /// "session": a session setting or action. "turn": an action on one prompt (rewind to it,
    /// branch from it): sent with `value: {"event": <the prompt's event id>}`.
    #[serde(default)]
    pub scope: ControlScope,
    /// An action that takes text (compact instructions, ...): its placeholder. Absent: no text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub input: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ControlKind {
    Select,
    Toggle,
    Action,
    Text,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ControlScope {
    #[default]
    Session,
    Turn,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ControlOption {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub dangerous: bool,
}

/// A file sent with a message: inline (`data_base64`), or uploaded first
/// (`POST /api/harness/files`, then `file_id`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Attachment {
    pub name: String,
    pub mime: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub data_base64: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub file_id: Option<String>,
    /// Where it was written on the agent's machine (set there; never taken from a client).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub path: Option<String>,
}

impl Attachment {
    pub fn is_image(&self) -> bool {
        matches!(self.mime.as_str(), "image/png" | "image/jpeg" | "image/gif" | "image/webp")
    }
}

/// Settings for one message only, where the harness can.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Overrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub effort: Option<String>,
}

/// A goal the harness itself pursues across turns (Claude Code's /goal, Codex's thread goal).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Objective {
    /// The condition or objective, as given.
    pub text: String,
    /// "active", "met", "unmet" (it gave up, or it can't be met: `reason`), "paused", "cleared".
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub reason: Option<String>,
    /// Unix ms it last changed.
    #[serde(default)]
    pub at: i64,
}

impl Objective {
    pub fn new(text: &str, status: &str, reason: Option<String>) -> Self {
        Self { text: text.trim().to_owned(), status: status.to_owned(), reason, at: super::core::Core::now() }
    }
}

/// Everything about a session that is not the timeline. Small; sent whole on change.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(rename = "AgentState"))]
pub struct State {
    /// Receiver-owned application credit, updated only by real delivery and lifecycle events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub admission: Option<super::admission::Capacity>,
    /// The depth its input learned (W20 learned depth), kept apart from `admission` across a
    /// native handover, which clears that for the new owner to say its own: where its depth
    /// starts there, so an upgrade is no cold start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub learned_depth: Option<usize>,
    /// Bounded transport projection: missing detail fields are read from their owner at this revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub view: Option<super::state_view::Metadata>,
    /// Moved here: where its folder stood in its repo's sync log on the machine it left. It goes
    /// on once the folder here has taken the log that far, after a restart too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub arriving: Option<crate::sync::runner::Mark>,
    pub status: Status,
    /// The harness's own session id (what `--resume` takes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub harness_session: Option<String>,
    /// How many times the session went on on another machine (a move, a resume elsewhere): its
    /// conversation's writer. A store takes a session's rows from its latest writer alone
    /// (`docs/conversations.md`, "Fencing").
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub epoch: u64,
    /// Where its commands may run besides its machine (`Spec::reach`): None anywhere it needs,
    /// `"off"` only its own machine, else a runner or platform it prefers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub reach: Option<String>,
    #[serde(default)]
    pub cwd: String,
    /// The working tree its work is in: the top of the one its latest change is in (its folder's,
    /// or a worktree of its repository), once it has changed a file in one. What's asked of git
    /// about its work is asked there (`Info::work_dir`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub tree: Option<String>,
    /// The commit its folder had checked out as it began: the commits after it are this session's
    /// (the Changes tab's Commits). None for a session from before kiln kept it, or one begun
    /// outside a repository: its own are told by when they were made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub started_head: Option<String>,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub mode: String,
    /// How much its launcher, or a person since, let it do unasked, on kiln's one scale of modes (`lineage::Level`):
    /// kiln's own record, set as it starts (`Spec::launched`) and by each mode set by a command it takes (a person's,
    /// any; an agent's, no higher than its own grant: `lineage::may_command`), never by what its harness reports. Its
    /// permissions are judged by the lower of this and `mode` (`lineage::granted`; the person's rule, 2026-11-18: an
    /// agent never raises its own permission). None: a session an older kiln runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional, type = "\"plan\" | \"ask\" | \"accept_edits\" | \"auto\" | \"bypass\""))]
    pub launched: Option<super::lineage::Level>,
    #[serde(default)]
    pub title: String,
    /// The session's name as a person last gave it (empty: the one it started with).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// What the person first asked for (the session's goal), shortened.
    #[serde(default)]
    pub goal: String,
    /// The goal the harness itself pursues across turns (Claude Code's /goal, Codex's thread
    /// goal), and how it stands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub objective: Option<Objective>,
    /// Unix ms the current turn started (None when idle).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub turn_started: Option<i64>,
    /// The agent's latest words (main thread), shortened: what it last said it did or found.
    #[serde(default)]
    pub summary: String,
    /// What it is doing right now, in plain words ("Running cargo test", "Editing src/main.rs").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub doing: Option<String>,
    /// The changeset so far, in numbers (the files themselves come as a `changes` update).
    #[serde(default)]
    pub files_changed: u32,
    #[serde(default)]
    pub lines_added: u32,
    #[serde(default)]
    pub lines_removed: u32,
    #[serde(default)]
    pub approvals: Vec<Approval>,
    #[serde(default)]
    pub queue: Vec<QueueItem>,
    /// Delivery state of every message kiln sent this session, by client id.
    #[serde(default)]
    pub delivery: std::collections::BTreeMap<String, Delivery>,
    #[serde(default)]
    pub tasks: Vec<Task>,
    #[serde(default)]
    pub todos: Vec<Todo>,
    #[serde(default)]
    pub usage: Usage,
    /// What the harness is doing right now, in a few words ("requesting", "compacting").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub activity: Option<String>,
    /// Its harness is compacting a conversation now (summarizing it to free context): what its
    /// marker, a `compaction:` notice, says once that's over. None: it isn't.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub compacting: Option<Compacting>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub exit: Option<ExitInfo>,
    /// Where its harness runs now (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 17): a process of
    /// its machine's, or its image's member in a microVM of its own. None while none runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub runs: Option<super::session::Runs>,
    /// kiln's record of each start of its harness (`session::Start`): one a start, as kiln's restart
    /// rule paces them (`session::again`), kept with the session, and handed to kiln's next
    /// image with it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub starts: Vec<super::session::Start>,
    /// Events dropped from the front of the timeline to bound memory.
    #[serde(default)]
    pub dropped: u64,
    /// The conversation was cleared (`/clear`): the number of the timeline's first event since.
    /// The events before it stay history (the store keeps them and search finds them), and a
    /// timeline taken up again (a restart, a move) leaves them out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub cleared: Option<u64>,
    /// The effort / reasoning level in use, where the harness has one.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub effort: String,
    /// The speed it runs at: "" standard, else one of `Meta::speeds` (Claude Code's fast mode,
    /// Codex's service tiers, an ACP agent's `speed` option).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub speed: String,
    /// Why its faster speeds can't serve it now, in words, as its harness said (its account
    /// doesn't allow them). None: nothing it said stands in the way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub speed_blocked: Option<String>,
    /// Fast, but at standard speed for now: fast mode's own rate limit was reached, and it goes
    /// back to fast by itself once that cools down (Claude Code).
    #[serde(default, skip_serializing_if = "is_false")]
    pub speed_cooldown: bool,
    /// The live value of each control (`Meta::controls`), by id.
    #[serde(default)]
    pub control_values: std::collections::BTreeMap<String, serde_json::Value>,
    /// The account it runs on, as "<harness>:<plan>[:<short hash of the account>]" (never the
    /// address itself), so one account's limits show once across sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub account: Option<String>,
    /// The plan, in words ("Max", "Pro", "API key").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub plan: Option<String>,
    /// The account's plan limits, window by window, when the harness reports them.
    #[serde(default)]
    pub limits: Vec<Limit>,
    /// The harness's own status lines (version, account, model, servers, ...).
    #[serde(default)]
    pub harness_status: Vec<StatusItem>,
    /// Its MCP servers, live.
    #[serde(default)]
    pub mcp: Vec<McpServer>,
    /// Its skills (and the commands it treats as skills).
    #[serde(default)]
    pub skills: Vec<Skill>,
    /// Its plugins, read-only.
    #[serde(default)]
    pub plugins: Vec<Plugin>,
    /// Which of those lists the harness has reported yet (loading / ready / unsupported).
    #[serde(default)]
    pub inventory: Inventory,
    /// Tasks left running while the agent is idle or exited (shells, monitors, background
    /// work): `Task::left_running` ones, counted when no turn is under way.
    #[serde(default)]
    pub left_behind: u32,
    /// A switch to another harness's model, waiting for the turn under way to end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub switching: Option<Switching>,
    /// Nothing more goes to the harness until this ends: its account reached a usage limit
    /// (`harness::pause`). The queue, goals and plan steps wait; a message sent meanwhile joins
    /// the queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub pause: Option<Pause>,
    /// What keeps its harness from its provider, as its harness's own stream says it: a credential
    /// refused, or a provider it can't reach (`harness::trouble`). Said at its harness's first
    /// retry, not once it gives up, and standing until its model answers again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub trouble: Option<super::trouble::Trouble>,
    /// Since when (Unix ms) it waits for room on its machine to go to work: as many of its agents
    /// are at work as its limit lets be (`harness::limit`). What it was sent waits in its queue
    /// meanwhile, and goes once there's room, the longest waiting first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_wait: Option<i64>,
    /// Stop between turns once any of the account's limits is this full (percent), before the
    /// limit cuts a turn off. None: only when a limit is reached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub pause_at: Option<u8>,
    /// The most subagents it has at work at once (Agent settings): its harness's own and the agents
    /// it starts through kiln, one pool (`lineage::room`). None: no limit of its own (kiln's `[agents]
    /// max_children`, only when its config sets one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub max_subagents: Option<u32>,
    /// A pause ends only when a person resumes it, not by itself at the reset.
    #[serde(default, skip_serializing_if = "is_false")]
    pub manual_resume: bool,
    /// A person chose that at a usage limit (or its stop point) it goes on on another machine whose
    /// harness is signed in to an account with room, its conversation and repository going along:
    /// what every conversation does now unless one waits (`wait_at_limit`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub move_on_limit: bool,
    /// A person chose that it waits for its limit's reset. Every other conversation goes on on
    /// another machine at a limit by itself (the server sees to it, `harness::elsewhere`): the
    /// user's third exception to opt-in automation (docs/ci.md §0.3, 2026-11-13).
    #[serde(default, skip_serializing_if = "is_false")]
    pub wait_at_limit: bool,
    /// Where it goes on then, if a person said (`MovePlan`). Always sent, so a viewer knows its
    /// runner takes one.
    #[serde(default)]
    pub move_plan: MovePlan,
    /// Windows a person resumed it in past its stop point (their `Limit::id`, and when they start
    /// over): the stop point leaves them be until then (`pause::waive_stop_point`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stop_waived: Vec<(String, i64)>,
    /// How its last turn ended (`Core::end_turn`): what kiln's keep-going reads (`goals::keep`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub last_turn: Option<TurnEnd>,
    /// Turns in a row kiln started to keep it going (`Core::note_sent`), since a person last said
    /// something.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub kept: u32,
    /// kiln's own messages its harness was handed lately (a goal stack's words, a parent's news),
    /// each with a digest of the words it had then, the newest last: what the server judges its
    /// words by, said in the same state as its queue (CP-T3.2, the fourteenth adversarial check's).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub given: Vec<Given>,
    /// A person paused it (unix ms, `Command::Pause`): its processes stopped where they are, held
    /// by its machine's pacer (`crate::headroom::pause`) until they resume it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub frozen: Option<i64>,
    /// What a person lets it do (`Command::Perms`): every call of its own and of its harness's
    /// subagents, within its parent's (the server narrows it so).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub perms: Option<Perms>,
    /// What a person changed of it while it runs, in place (`Command::Override`, `super::overrides`): its ports,
    /// egress, networks and volumes, each with how each place took it, given again at its harness's every start.
    #[serde(default, skip_serializing_if = "super::overrides::Overrides::is_empty")]
    pub overrides: super::overrides::Overrides,
}

/// One of kiln's own messages its harness was handed (`State::given`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Given {
    pub id: String,
    /// `queued::stable` of the words it had then.
    pub digest: String,
}

/// Where an agent goes on at a usage limit, when it does (`State::move_on_limit`), as a person
/// chose: a machine, and a harness and model there. What isn't said is left to kiln: whichever
/// machine has room, in its own harness or one its conversation can be carried into
/// (`harness::elsewhere`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct MovePlan {
    /// The machine, `agent:<name>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub to: Option<String>,
    /// The harness it goes on in there (none: its own, or one it can be carried into).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub kind: Option<String>,
    /// The model, in that harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub model: Option<String>,
}

impl MovePlan {
    pub fn is_empty(&self) -> bool {
        self.to.is_none() && self.kind.is_none() && self.model.is_none()
    }

    /// The machine it names, without `agent:`.
    pub fn machine(&self) -> Option<&str> {
        self.to.as_deref().map(|t| t.strip_prefix("agent:").unwrap_or(t))
    }
}

/// How a turn ended (`Core::end_turn`): enough for kiln to tell a turn that's done from one that
/// stopped part-way through the work (`goals::keep`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct TurnEnd {
    /// Unix ms.
    pub at: i64,
    /// "done": it ended as turns do; "cut": it stopped part-way (an unexpected stop, out of
    /// output, an error); "stopped": you stopped it; "limit": a turn or budget limit ended it;
    /// "refused": the model wouldn't go on; "blocked": what it needed to do wasn't allowed (a
    /// harness that can't ask, denying it).
    pub how: String,
    /// The harness's own word for it ("end_turn", "stop_sequence", "max_tokens", "failed" …).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub why: Option<String>,
    /// The tools it called in the turn.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub tools: u32,
    /// Its last step was a tool that failed, with nothing said after it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub after_error: bool,
    /// Its last words ask you something.
    #[serde(default, skip_serializing_if = "is_false")]
    pub asks: bool,
    /// `State::kept` when it ended: kiln started it and that many before it.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub kept: u32,
}

/// How far a subagent may go with one kind of tool call (`Perms`), narrowest first: not at all,
/// asking a person each time, or as what it's under lets it.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Default)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum Grant {
    Off,
    Ask,
    #[default]
    Allow,
}

/// What a person lets a subagent do (`Command::Perms`): each kind of tool call, the folder its file
/// calls stay in, and how long and how much it may work. Never more than what it's under lets it
/// ([`Perms::narrow`]).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Perms {
    /// Reading and searching files.
    #[serde(default)]
    pub read: Grant,
    /// Changing files.
    #[serde(default)]
    pub edit: Grant,
    /// Running commands, and MCP tools' calls.
    #[serde(default)]
    pub run: Grant,
    /// Fetching and searching the web.
    #[serde(default)]
    pub web: Grant,
    /// The folder its file calls stay in (absolute, or under its own folder).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub folder: Option<String>,
    /// The most minutes it works, from when it started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub minutes: Option<u32>,
    /// The most tokens it uses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub tokens: Option<u64>,
}

impl Perms {
    /// These, never more than `up` lets: the narrower grant of each kind, the folder inside `up`'s
    /// (`up`'s own where this one isn't in it), and the smaller of each limit.
    #[must_use]
    pub fn narrow(&self, up: &Perms) -> Perms {
        let trim = |f: &str| f.trim_end_matches('/').to_owned();
        let folder = match (self.folder.as_deref().map(trim), up.folder.as_deref().map(trim)) {
            (Some(mine), Some(theirs)) if mine == theirs || mine.starts_with(&format!("{theirs}/")) => Some(mine),
            (_, Some(theirs)) => Some(theirs),
            (mine, None) => mine,
        };
        let least = |a: Option<u64>, b: Option<u64>| match (a, b) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        Perms {
            read: self.read.min(up.read),
            edit: self.edit.min(up.edit),
            run: self.run.min(up.run),
            web: self.web.min(up.web),
            folder,
            minutes: least(self.minutes.map(u64::from), up.minutes.map(u64::from)).and_then(|m| u32::try_from(m).ok()),
            tokens: least(self.tokens, up.tokens),
        }
    }

    /// `mine` (none: no limits of its own), never more than `up` lets (none: no limits above).
    #[must_use]
    pub fn within(mine: Option<&Perms>, up: Option<&Perms>) -> Option<Perms> {
        match (mine, up) {
            (Some(m), Some(u)) => Some(m.narrow(u)),
            (m, u) => m.or(u).cloned(),
        }
    }
}

/// Why a session waits, and until when (`State::pause`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Pause {
    /// "limit" (a usage limit was reached) or "threshold" (a limit got as full as `pause_at`).
    pub reason: String,
    /// The window, as `Limit::id` ("five_hour", "seven_day", "codex.primary", ...), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub window: Option<String>,
    /// That window's label ("Session", "Weekly").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub label: Option<String>,
    /// What the harness said, as it said it ("You've hit your session limit · resets 10:30pm").
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub said: String,
    /// Unix ms the window starts over, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub until: Option<i64>,
    /// Unix ms it paused.
    pub since: i64,
    /// It goes on by itself once the window starts over (else when a person resumes it).
    pub auto: bool,
    /// "harness" (it reached the limit itself), "account" (another session on its account did)
    /// or "threshold".
    pub by: String,
    /// The turn the limit cut off: it goes on first when the pause ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub cut: Option<Cut>,
    /// Its folder as it was when it paused, kept in a hidden git ref.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub checkpoint: Option<Checkpoint>,
    /// Checks at the reset that found the limit still reached.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub tries: u32,
    /// Unix ms a check started, while it waits for the harness's answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub checking: Option<i64>,
    /// Unix ms of the next check, when the reset time isn't known (or a check found the limit
    /// still reached).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub next_check: Option<i64>,
}

/// A turn a limit cut off (`Pause::cut`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Cut {
    /// The client id of the message that started it, when kiln sent it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub message: Option<String>,
    /// What that message said, shortened.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    pub at: i64,
}

/// A folder kept as it was (`Pause::checkpoint`): a commit outside every branch.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Checkpoint {
    /// "refs/kiln/checkpoints/<session>/<unix ms>".
    pub git_ref: String,
    pub commit: String,
    pub at: i64,
}

/// A compaction under way (`State::compacting`): one at a time, the main thread's over a
/// subagent's.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Compacting {
    /// Unix ms it began, as kiln heard.
    pub since: i64,
    /// The context it compacts, in tokens, as its harness last said (the main thread's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub tokens: Option<u64>,
    /// The subagent run whose conversation it is (its spawning call's id); None: the main thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub parent: Option<String>,
}

/// A switch the session will make (`State::switching`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Switching {
    /// The harness ("codex").
    pub kind: String,
    pub model: String,
    /// What it goes on with there, as the switch carries them over: the permission mode (the same
    /// latitude, never more) and the nearest effort; with that harness's own choices of each, so
    /// its page shows the session as it will run while the switch waits, not as the old harness ran it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modes: Vec<ModeOption>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub efforts: Vec<ControlOption>,
}

impl State {
    /// How many tasks are left running with no turn under way (`State::left_behind`).
    pub fn count_left_behind(&self) -> u32 {
        if !matches!(self.status, Status::Idle | Status::Exited) {
            return 0;
        }
        u32::try_from(self.tasks.iter().filter(|t| t.left_running()).count()).unwrap_or(u32::MAX)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ExitInfo {
    pub code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub error: Option<String>,
    /// Unix ms it ended: what a stop is known by (its card, a person's mark of it), so a refresh
    /// or a restart is never another stop.
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub at: i64,
    /// Unix ms kiln starts it again by itself: its process ended without anyone ending the agent
    /// (docs/agents.md, "An agent lives until it's ended").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub again_at: Option<i64>,
}

impl ExitInfo {
    /// It ended now, with `code` and `error`.
    pub fn now(code: Option<i32>, error: Option<String>) -> Self {
        Self { code, error, at: crate::util::now_ms(), again_at: None }
    }
}

fn is_zero_i64(n: &i64) -> bool {
    *n == 0
}

/// What rarely changes: what the harness supports and offers.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Meta {
    pub version: String,
    #[serde(default)]
    pub modes: Vec<ModeOption>,
    #[serde(default)]
    pub models: Vec<ModelOption>,
    #[serde(default)]
    pub commands: Vec<SlashCommand>,
    /// Subagent types it can start.
    #[serde(default)]
    pub agents: Vec<String>,
    /// Features this adapter drives for this harness: "steer", "send_now", "queue_cancel",
    /// "interrupt", "set_mode", "set_model", "set_effort", "set_speed", "stop_task", "file_suggestions",
    /// "resume", "attachments", "images", "overrides", "switch_harness" (a model of another
    /// harness: `Command::SetModel::kind`), "own_edits" (`Command::OwnEdits`: the session answers
    /// it whatever its harness), "remove_task" (`Command::RemoveTask`: its harness's subagents that
    /// ended are removed), "limits" (a person's pause and what each may do hold at its own
    /// subagents' tool calls: `Command::Pause`, `Command::Perms` with a task), "limits_asked" (they
    /// hold only at the calls it asks about before making them: an ACP agent's), "web_whole" (its
    /// web search is set for the whole agent, allowed or off: no call of it can be held or asked).
    #[serde(default)]
    pub features: Vec<String>,
    /// Effort / reasoning levels the harness offers (empty: none).
    #[serde(default)]
    pub efforts: Vec<ControlOption>,
    /// The speeds faster than standard the model in use runs at, slowest first (empty: none, or
    /// a harness without them): what `Command::SetSpeed` takes besides "" (standard).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub speeds: Vec<ControlOption>,
    /// Every other control the harness offers.
    #[serde(default)]
    pub controls: Vec<Control>,
    /// The hooks configured for the harness, read-only.
    #[serde(default)]
    pub hooks: Vec<HookInfo>,
}

/// A hook the harness runs on an event (read-only).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct HookInfo {
    pub event: String,
    #[serde(default)]
    pub matcher: String,
    pub command: String,
    #[serde(default)]
    pub source: String,
}

/// A command from a person (any device) to a session.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Command {
    Send {
        /// Client-made id; delivery state is reported under it.
        id: String,
        text: String,
        #[serde(default)]
        #[cfg_attr(test, ts(as = "Option<SendMode>", optional))]
        mode: SendMode,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<Attachment>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        overrides: Option<Overrides>,
        /// The event it answers (a messenger-style reply): its quote rides with the prompt.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        reply_to: Option<String>,
        /// To one of its subagents (its task's id, as `Task::takes` allows), not to the agent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        task: Option<String>,
    },
    QueueEdit {
        id: String,
        text: String,
        /// Its new attachment set, when the edit changed it (a queued message gains or drops
        /// files until it is sent).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        attachments: Option<Vec<Attachment>>,
    },
    QueueRemove {
        id: String,
    },
    QueueMove {
        id: String,
        index: usize,
    },
    /// Stop the turn and send this queued message now.
    QueueSendNow {
        id: String,
    },
    /// Deliver this queued message into the running turn as steering (no interrupt); with no
    /// turn running it is sent as the next one. (Feature "queue_steer".)
    QueueSteer {
        id: String,
    },
    Approve {
        /// The approval's id.
        id: String,
        decision: Decision,
        /// Feedback for a denial, or a note with an approval.
        #[serde(default)]
        #[cfg_attr(test, ts(optional = nullable))]
        message: Option<String>,
        /// For "always": which of the approval's `always` options.
        #[serde(default)]
        #[cfg_attr(test, ts(optional = nullable))]
        always: Option<usize>,
        /// Answers to questions: question text → chosen label(s) (multi-select comma-separated).
        #[serde(default)]
        #[cfg_attr(test, ts(optional = nullable))]
        answers: Option<std::collections::BTreeMap<String, String>>,
        /// Answers to questions, one per question (over `answers`): labels with commas, free
        /// text and notes come through as they are.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        choices: Option<Vec<ChoiceAnswer>>,
    },
    Interrupt,
    /// The turn didn't stop when asked: the harness starts again at once, the conversation going
    /// on, and what it was running in the turn stops with it.
    ForceStop,
    SetMode {
        mode: String,
    },
    SetModel {
        model: String,
        /// The harness the model belongs to, when it is another one than the session's (feature
        /// "switch_harness"): the session goes on in that one once the turn under way ends, with
        /// the conversation so far.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        kind: Option<String>,
    },
    SetEffort {
        effort: String,
    },
    /// The speed it runs at: "" standard, else one of `Meta::speeds` (feature "set_speed").
    SetSpeed {
        #[serde(default)]
        #[cfg_attr(test, ts(as = "Option<String>", optional))]
        speed: String,
    },
    /// Go on on runner `to`, in its folder `cwd` (a path there, or `~/…`), once the turn under way
    /// ends: the session moves there, conversation, timeline and queue alike (`harness::moving`).
    MoveTo {
        to: String,
        cwd: String,
        /// What came along of the folder, said in the timeline ("its repository, kept in step").
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        note: Option<String>,
        /// Not waiting for the turn under way: it is interrupted, and picked up over there.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        now: bool,
        /// It goes on there in another harness (`Kind::id`), its conversation carried over, with
        /// this model (None: that harness's default).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        model: Option<String>,
        /// `to` is this machine itself: the session goes to its newer runner process, which takes
        /// this one's place (a take-over, `harness::handover`). Same disk, same home: nothing of
        /// its folder or its harness's record travels, and it goes by way of the server.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        local: bool,
        /// With `local`: the newer process reads a package that goes on natively from the harness's
        /// own record here (`proto::feature::NATIVE_RESUME`), so an ACP agent or Antigravity goes on
        /// in its own conversation; else (an older build, a rollback) its conversation goes in words.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        native: bool,
        /// Its workspace volume goes with it, by Slates' own move to the target's node (K4,
        /// `workspace::slates_move`): moved once its harness is down, before the session is handed over.
        /// The server's alone to set; no person's view shows it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(skip))]
        slates: Option<crate::workspace::slates_move::VolumeMove>,
    },
    /// How a move is getting on before it starts (its repository being copied over): shown.
    Moving {
        text: String,
    },
    /// The server's word on a hand-over to the machine's newer runner process (a local
    /// [`Command::MoveTo`]): taken over there (no `error`: this process lets go of the session),
    /// or not (it goes on here). Never a person's; only to runners announcing
    /// `proto::CAP_HANDOVER`. With an `error`: `by_newest`, the newer process itself said no;
    /// `unsure`, the server can't say whether it took it (it went away once its whole package
    /// went to it): it waits, and is asked again (CP-T3.2: `super::handing`).
    HandedOver {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        error: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        unsure: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        by_newest: bool,
        /// With an `error`: no newer process of the machine runs to take it, so the process takes
        /// the try back unless one took it before, as on a refusal (CP-T3.2, `super::handing`).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        none_newer: bool,
    },
    /// Set a control's value, or run an action (its argument, if any, in `value`).
    Control {
        id: String,
        #[serde(default)]
        #[cfg_attr(test, ts(optional = nullable))]
        value: Option<serde_json::Value>,
    },
    StopTask {
        task: String,
    },
    /// Start the harness again where it left off (after it exited).
    Restart,
    /// File-path completions for an @-mention; answered as a `reply` update to `client`.
    Suggest {
        client: String,
        query: String,
    },
    /// Announce the session again with its whole state (a server that lost track of it).
    Snapshot,
    /// CP-T3.2: a bounded read of detail omitted from the live control view.
    StateRead {
        client: String,
        read: super::state_view::Read,
    },
    /// Apply a queue action only while the exact state its page described is still current.
    AtState {
        client: String,
        revision: String,
        command: Box<Command>,
    },
    /// Switch an MCP server on or off.
    McpEnable {
        name: String,
        enabled: bool,
    },
    McpReconnect {
        name: String,
    },
    /// Ask the harness for every MCP server's state again.
    McpRefresh,
    /// Sign in to an MCP server, the harness's own way. Answered to `client` with
    /// `{"url": ...}` to open. When the sign-in ends on a page that does not load (the harness
    /// waits for it on its own machine), send that page's address back as `redirect`.
    McpAuth {
        name: String,
        #[serde(default)]
        #[cfg_attr(test, ts(as = "Option<String>", optional))]
        client: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        redirect: Option<String>,
    },
    /// Add an MCP server with the harness's own CLI (answered to `client`, when given, with
    /// `{"ok": bool, "message": ...}`).
    McpAdd {
        #[serde(default)]
        #[cfg_attr(test, ts(as = "Option<String>", optional))]
        scope: String,
        name: String,
        #[serde(default)]
        #[cfg_attr(test, ts(as = "Option<String>", optional))]
        transport: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        command: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        env: std::collections::BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        url: Option<String>,
        #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        headers: std::collections::BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        client: Option<String>,
    },
    McpRemove {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        scope: Option<String>,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        client: Option<String>,
    },
    /// A skill's SKILL.md, answered to `client` as `{"content": ..., "path": ...}`.
    SkillView {
        name: String,
        client: String,
    },
    /// Run a skill the harness's way; delivered like a message (`id` and `mode` as for Send).
    SkillRun {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        args: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        id: Option<String>,
        #[serde(default)]
        #[cfg_attr(test, ts(as = "Option<SendMode>", optional))]
        mode: SendMode,
    },
    /// Read the skills from disk again.
    SkillsReload,
    /// Stop every task still running (shells, monitors, background agents).
    StopTasks,
    /// End a pause now (`State::pause`): the turn it cut off goes on, then the queue.
    Resume,
    /// Whether a pause ends by itself once its limit resets.
    AutoResume {
        on: bool,
    },
    /// Pause once a limit is this full (`State::pause_at`): between turns, or at the next step of
    /// one under way. None: only when one is reached.
    PauseAt {
        #[serde(default)]
        #[cfg_attr(test, ts(optional = nullable))]
        percent: Option<u8>,
    },
    /// The most subagents it runs at once (`State::max_subagents`). None: no limit of its own.
    MaxSubagents {
        #[serde(default)]
        #[cfg_attr(test, ts(optional = nullable))]
        count: Option<u32>,
    },
    /// Whether at a usage limit it goes on on another machine with room (`State::move_on_limit`),
    /// and where (`State::move_plan`): a machine (`agent:<name>`), a harness and a model there.
    MoveOnLimit {
        on: bool,
        #[serde(default)]
        #[cfg_attr(test, ts(optional = nullable))]
        to: Option<String>,
        #[serde(default)]
        #[cfg_attr(test, ts(optional = nullable))]
        kind: Option<String>,
        #[serde(default)]
        #[cfg_attr(test, ts(optional = nullable))]
        model: Option<String>,
    },
    /// Another session on the same account reached a usage limit: wait for its reset too, if its
    /// own usage says the limit is its own as well (the server sends it; `pause::account_hold`).
    LimitHold {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        window: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        until: Option<i64>,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        said: String,
        /// The account that reached it (`account_id`): a session signed in as another by now, as
        /// it knows itself, takes no hold for it. None from a server that didn't say.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        account: Option<String>,
    },
    /// What `by` (as [`FileChange::by`] names them) did alone to each file they changed that
    /// another did too, for the Changes tab narrowed to them; answered as a `reply` update to
    /// `client` (`super::diff::own_edits`). A session whose features have "own_edits" answers it.
    OwnEdits {
        client: String,
        by: String,
    },
    /// A person pauses it (`on`), or resumes it. Without `task`: its processes stop where they are,
    /// held by its machine's pacer under its guard, and so does every subagent kiln started under
    /// it (the server sends each its own). With `task`: that subagent of its harness's own
    /// (`Task::pausable`) is held at its next tool call, and the subagents under it with it.
    Pause {
        on: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        task: Option<String>,
    },
    /// What a person lets it do (none: no limits of its own). Without `task`: the whole of it, its
    /// harness's subagents too, within its parent's; the server narrows it so, and narrows the
    /// subagents kiln started under it by it. With `task`: that subagent of its harness's own,
    /// within the session's and the subagent's it's under.
    Perms {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        perms: Option<Perms>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        task: Option<String>,
    },
    /// A person branches it, or one of its harness's own subagents (`task`): a new session on its
    /// machine from the conversation so far and their `words`, a Variant beside it (under the same
    /// agent) or a New agent of its own (`top`) (`goback::branch_spec`).
    Branch {
        words: String,
        #[serde(default, skip_serializing_if = "is_false")]
        top: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        task: Option<String>,
    },
    /// A person removes one of its harness's own subagents that has ended (`task`), as kiln's
    /// Remove does an agent that has: it, and those under it that ended, leave the session's tasks
    /// for good; the call that started it stays in the conversation. One still going stays.
    RemoveTask { task: String },
    /// Server-authenticated custody envelope. The source host reserves and journals this before
    /// handing its inner message to the adapter; ordinary callers never choose these grants.
    Admit {
        peer: String,
        token: super::mail::Token,
        epoch: u64,
        generation: u64,
        peers: Vec<String>,
        command: Box<Command>,
    },
    /// The server committed this exact terminal delivery receipt; its source journal can
    /// release its replay copy. A stale epoch or attempt cannot acknowledge a newer one.
    MailAck {
        message: String,
        token: super::mail::Token,
        epoch: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        disposition: Option<super::admission::Disposition>,
    },
    /// Current authenticated demand, pushed when pending peer membership changes.
    MailPeers {
        epoch: u64,
        peers: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        demand: Vec<super::admission::Demand>,
    },
    /// Register an exact wait response at the current owner. The original queue and lease
    /// remain until correlated native tool-result evidence proves the response was observed.
    MailHandoff {
        client: String,
        revision: String,
        handoff: String,
        turn: Option<i64>,
        ids: Vec<String>,
        response_digest: String,
    },
    /// A person changes a live override of it, in place (kiln plan 01a1dd2e…, P6b.4; `super::overrides`): a port, an
    /// egress grant, a network or a volume. Its session takes it as its own record, then its microVM and its harness,
    /// each as it can, and keeps it for its harness's every start.
    Override { change: super::overrides::Change },
    /// Its environment replaced (docs/agents.md, "Environments"), then its harness started again on its
    /// conversation unless `restart` is false: what kiln's server resolved, its secrets' values opened,
    /// or none (the machine's user's environment). The server's alone: one from a client is refused.
    Agentenv {
        #[cfg_attr(test, ts(skip))]
        agentenv: Option<super::agentenv::Resolved>,
        restart: bool,
    },
    /// Reset (docs/agents.md, "Reset"; Ada, 2026-11-21): everything pending ends (each message it was sent and
    /// never finished cancelled, its queue, its approvals and its tasks; a pause, a hold and a move or switch
    /// waiting), its message intake opens again, and its harness is killed and started again fresh on the same
    /// conversation. `by` is who asked, as kiln says it, and `why` their words, said in its timeline. kiln's alone
    /// to send (`agents.reset`, which ends what kiln holds for it first): one from a client is refused.
    Reset {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        by: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        why: Option<String>,
    },
    /// Target isolation state prepared by the server immediately before moving an isolated session
    /// to another runner: fresh target placement claim, custom Agentfile text, build secrets, and
    /// egress ceiling. Server-only: refused from browser clients.
    MoveIsolation {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(skip))]
        claim: Option<crate::reach::place::Claim>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(skip))]
        agentfile: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[cfg_attr(test, ts(skip))]
        build_secrets: Vec<crate::secrets::mine::BuildSecret>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[cfg_attr(test, ts(skip))]
        egress_ceiling: Vec<String>,
    },
}

impl Command {
    /// Its serialized `type` tag, without allocating a `serde_json::Value`.
    pub fn audit_kind(&self) -> &'static str {
        match self {
            Command::Send { .. } => "send",
            Command::QueueEdit { .. } => "queue_edit",
            Command::QueueRemove { .. } => "queue_remove",
            Command::QueueMove { .. } => "queue_move",
            Command::QueueSendNow { .. } => "queue_send_now",
            Command::QueueSteer { .. } => "queue_steer",
            Command::Approve { .. } => "approve",
            Command::Interrupt => "interrupt",
            Command::ForceStop => "force_stop",
            Command::SetMode { .. } => "set_mode",
            Command::SetModel { .. } => "set_model",
            Command::SetEffort { .. } => "set_effort",
            Command::SetSpeed { .. } => "set_speed",
            Command::MoveTo { .. } => "move_to",
            Command::Moving { .. } => "moving",
            Command::HandedOver { .. } => "handed_over",
            Command::Control { .. } => "control",
            Command::StopTask { .. } => "stop_task",
            Command::Restart => "restart",
            Command::Suggest { .. } => "suggest",
            Command::Snapshot => "snapshot",
            Command::StateRead { .. } => "state_read",
            Command::AtState { .. } => "at_state",
            Command::McpEnable { .. } => "mcp_enable",
            Command::McpReconnect { .. } => "mcp_reconnect",
            Command::McpRefresh => "mcp_refresh",
            Command::McpAuth { .. } => "mcp_auth",
            Command::McpAdd { .. } => "mcp_add",
            Command::McpRemove { .. } => "mcp_remove",
            Command::SkillView { .. } => "skill_view",
            Command::SkillRun { .. } => "skill_run",
            Command::SkillsReload => "skills_reload",
            Command::StopTasks => "stop_tasks",
            Command::Resume => "resume",
            Command::AutoResume { .. } => "auto_resume",
            Command::PauseAt { .. } => "pause_at",
            Command::MaxSubagents { .. } => "max_subagents",
            Command::MoveOnLimit { .. } => "move_on_limit",
            Command::LimitHold { .. } => "limit_hold",
            Command::OwnEdits { .. } => "own_edits",
            Command::Pause { .. } => "pause",
            Command::Perms { .. } => "perms",
            Command::Branch { .. } => "branch",
            Command::RemoveTask { .. } => "remove_task",
            Command::Admit { .. } => "admit",
            Command::MailAck { .. } => "mail_ack",
            Command::MailPeers { .. } => "mail_peers",
            Command::MailHandoff { .. } => "mail_handoff",
            Command::Override { .. } => "override",
            Command::Agentenv { .. } => "agentenv",
            Command::Reset { .. } => "reset",
            Command::MoveIsolation { .. } => "move_isolation",
        }
    }

    /// Control-plane commands that must preempt queued prompts and bulk mail bursts on a
    /// session's host lane (stops, approvals, reasoning/model/effort/mode changes, resets).
    pub fn is_priority_control(&self) -> bool {
        match self {
            Command::Interrupt
            | Command::ForceStop
            | Command::Reset { .. }
            | Command::Approve { .. }
            | Command::SetMode { .. }
            | Command::SetModel { .. }
            | Command::SetEffort { .. }
            | Command::SetSpeed { .. }
            | Command::Control { .. }
            | Command::StopTask { .. }
            | Command::StopTasks
            | Command::Pause { .. }
            | Command::Resume
            | Command::Perms { .. }
            | Command::Restart
            | Command::Snapshot
            | Command::Agentenv { .. }
            | Command::Override { .. }
            | Command::RemoveTask { .. }
            | Command::SkillsReload
            | Command::McpRefresh
            | Command::McpReconnect { .. }
            | Command::McpEnable { .. }
            | Command::LimitHold { .. }
            | Command::AutoResume { .. }
            | Command::PauseAt { .. }
            | Command::MaxSubagents { .. }
            | Command::MoveOnLimit { .. }
            | Command::HandedOver { .. } => true,
            Command::AtState { command, .. } => command.is_priority_control(),
            Command::Send { .. }
            | Command::QueueEdit { .. }
            | Command::QueueRemove { .. }
            | Command::QueueMove { .. }
            | Command::QueueSendNow { .. }
            | Command::QueueSteer { .. }
            | Command::MoveTo { .. }
            | Command::Moving { .. }
            | Command::Suggest { .. }
            | Command::StateRead { .. }
            | Command::McpAuth { .. }
            | Command::McpAdd { .. }
            | Command::McpRemove { .. }
            | Command::SkillView { .. }
            | Command::SkillRun { .. }
            | Command::OwnEdits { .. }
            | Command::Branch { .. }
            | Command::Admit { .. }
            | Command::MailAck { .. }
            | Command::MailPeers { .. }
            | Command::MailHandoff { .. }
            | Command::MoveIsolation { .. } => false,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allow,
    Always,
    Deny,
}

/// The id of the account a session runs on: "<harness>:<plan>", and a short hash of who it is
/// when known (an address or an organization), never the thing itself.
pub fn account_id(harness: &str, plan: &str, who: Option<&str>) -> String {
    let plan: String = plan.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    match who.and_then(who_hash) {
        Some(h) => format!("{harness}:{plan}:{h}"),
        None => format!("{harness}:{plan}"),
    }
}

/// The part of an account id that says who it is, without saying it: a short hash of the address.
fn who_hash(who: &str) -> Option<String> {
    use sha2::Digest as _;
    let w = who.trim().to_lowercase();
    (!w.is_empty()).then(|| hex::encode(sha2::Sha256::digest(w.as_bytes()).get(..5).unwrap_or_default()))
}

/// Whether two account ids (`account_id`) name the same account: the short hash that ends an id
/// says who it is, and different places name the same plan differently ("max", "claude_max"); ids
/// without a who compare whole. Another harness's id is another account.
pub fn same_account(a: &str, b: &str) -> bool {
    let (ha, hb) = (a.split(':').next(), b.split(':').next());
    let who = |id: &str| id.split(':').nth(2).map(str::to_owned);
    match (who(a), who(b)) {
        (Some(x), Some(y)) => ha == hb && x == y,
        _ => a == b,
    }
}

/// Whether account id `account` (`account_id`) is `harness` signed in as `who`: Some(true) or
/// Some(false), None when the id doesn't say who (an API key, a provider of its own).
pub fn account_is(account: &str, harness: &str, who: &str) -> Option<bool> {
    let mut parts = account.split(':');
    let (Some(h), Some(_plan), Some(hash)) = (parts.next(), parts.next(), parts.next()) else { return None };
    Some(h == harness && who_hash(who).is_some_and(|w| w == hash))
}

/// Plan words for the UI: "max" → "Max", "self_serve_business_prolite" → "Self serve business prolite".
pub fn plan_label(plan: &str) -> String {
    let words = plan.replace(['_', '-'], " ");
    let mut c = words.trim().chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// Email addresses in `s`, shortened to their first letter and domain ("a…@example.com").
pub fn mask_emails(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for (i, word) in s.split(' ').enumerate() {
        if i > 0 {
            out.push(' ');
        }
        match word.split_once('@') {
            Some((user, domain)) if !user.is_empty() && domain.contains('.') && !user.contains('/') && !user.contains(':') => {
                let lead: String = user.chars().take(1).collect();
                out.push_str(&format!("{lead}…@{domain}"));
            }
            _ => out.push_str(word),
        }
    }
    out
}

/// A server URL safe to show: no credentials, query or fragment.
pub fn safe_url(url: &str) -> String {
    let url = url.split(['?', '#']).next().unwrap_or("");
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let (host, path) = rest.split_once('/').map_or((rest, ""), |(h, p)| (h, p));
            let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
            if path.is_empty() { format!("{scheme}://{host}") } else { format!("{scheme}://{host}/{path}") }
        }
        None => url.to_owned(),
    }
}

/// A limit window's length in short words: 300 → "5h", 10080 → "7d".
pub fn window_words(minutes: i64) -> String {
    match minutes {
        m if m > 0 && m % 1440 == 0 => format!("{}d", m / 1440),
        m if m > 0 && m % 60 == 0 => format!("{}h", m / 60),
        m => format!("{m}m"),
    }
}

/// Shorten `s` to at most `max` bytes, keeping its head and tail (a char boundary each).
pub fn clip_middle(s: &str, max: usize) -> (String, bool) {
    if s.len() <= max {
        return (s.to_owned(), false);
    }
    let half = max / 2;
    let mut head = half;
    while head > 0 && !s.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = s.len().saturating_sub(half);
    while tail < s.len() && !s.is_char_boundary(tail) {
        tail += 1;
    }
    let omitted = tail.saturating_sub(head);
    let (a, b) = (s.get(..head).unwrap_or(""), s.get(tail..).unwrap_or(""));
    (format!("{a}\n… {omitted} bytes omitted …\n{b}"), true)
}

/// Shorten long strings inside a JSON value (tool inputs can carry whole files).
pub fn clip_json(v: &serde_json::Value, max: usize) -> serde_json::Value {
    match v {
        serde_json::Value::String(s) if s.len() > max => serde_json::Value::String(clip_middle(s, max).0),
        serde_json::Value::Array(a) => serde_json::Value::Array(a.iter().map(|x| clip_json(x, max)).collect()),
        serde_json::Value::Object(o) => serde_json::Value::Object(o.iter().map(|(k, x)| (k.clone(), clip_json(x, max))).collect()),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Goal 9, plan 01a1a87b2cec step 5: an event reads as serde's derive (its body flattened, tagged by `kind`) read it,
    /// the derive kept here for it: every kind of body, as written (its tag after the event's own fields), with its own
    /// fields after its body's, its tag first, its tag last, fields it doesn't know about it, a key written escaped, from
    /// a JSON value, and inside an update; and the same refusals, in the same words: a kind it doesn't know, no tag, a
    /// field it must have missing, one given twice, the wrong type, not a map.
    #[test]
    fn g9_s5_an_event_reads_as_serdes_derive_read_it() -> anyhow::Result<()> {
        #[derive(Deserialize)]
        struct Derived {
            id: String,
            seq: u64,
            at: i64,
            #[serde(default)]
            parent: Option<String>,
            #[serde(default)]
            by: Option<String>,
            #[serde(flatten)]
            body: Body,
        }
        let derived = |json: &str| -> Result<Event, serde_json::Error> {
            let Derived { id, seq, at, parent, by, body } = serde_json::from_str(json)?;
            Ok(Event { id, seq, at, parent, by, body })
        };
        // The words of a refusal, where it was said left out (the derive says it once it has read the whole map).
        let words = |r: Result<Event, serde_json::Error>| r.err().map(|e| e.to_string().split(" at line").next().unwrap_or_default().replace("struct Derived", "struct Event"));
        // `pairs` as a JSON object, in their order.
        let object = |pairs: &[(&str, &serde_json::Value)]| -> anyhow::Result<String> {
            let fields: Vec<String> = pairs.iter().map(|(k, v)| Ok(format!("{}:{}", serde_json::to_string(k)?, serde_json::to_string(v)?))).collect::<anyhow::Result<_>>()?;
            Ok(format!("{{{}}}", fields.join(",")))
        };
        let tool = ToolCall {
            tool_id: "t1".into(),
            name: "mcp__github__search".into(),
            tool: ToolKind::Mcp,
            title: "deadline".into(),
            detail: Some("in kiln".into()),
            input: serde_json::json!({"q": "deadline", "n": [1, 2.5, null], "deep": {"kind": "not the tag"}}),
            status: ToolStatus::Done,
            output: Some("a\nb".into()),
            truncated: true,
            diffs: vec![FileDiff { path: "src/a.rs".into(), created: true, hunks: vec![Hunk { old_start: 1, old_lines: 1, new_start: 1, new_lines: 2, lines: vec!["-a".into(), "+b".into(), "+c".into()] }] }],
            todos: vec![Todo { text: "read the deadline".into(), status: "in_progress".into() }],
            task: Some("task-1".into()),
            exit_code: Some(-1),
            started: 5,
            ended: Some(9),
            server: Some("github".into()),
            tool_short: Some("search".into()),
            skill: Some("review".into()),
            runner: Some("linux/amd64".into()),
        };
        let bodies = [
            Body::User { text: "fix the deadline".into(), images: 2, client_id: Some("c1".into()), origin: Some("human".into()), attachments: vec!["a.png".into()], reply_to: Some("e0".into()) },
            Body::User { text: "hi".into(), images: 0, client_id: None, origin: None, attachments: Vec::new(), reply_to: None },
            Body::Assistant { text: "the retry loop reads its deadline".into(), streaming: true },
            Body::Assistant { text: String::new(), streaming: false },
            Body::Thinking { text: "hmm".into(), streaming: true, redacted: true },
            Body::Thinking { text: String::new(), streaming: false, redacted: false },
            Body::Tool(Box::new(tool)),
            Body::Notice { level: Level::Warn, text: "compacted".into() },
        ];
        const OWN: [&str; 5] = ["id", "seq", "at", "parent", "by"];
        let unknown = serde_json::json!({"x": [1]});
        for (n, body) in bodies.into_iter().enumerate() {
            for (parent, by) in [(None, None), (Some("t0".to_owned()), Some("Claude Code".to_owned()))] {
                let e = Event { id: format!("e{n}"), seq: u64::try_from(n)?, at: -7, parent, by, body: body.clone() };
                let written = serde_json::to_string(&e)?;
                anyhow::ensure!(serde_json::from_str::<Event>(&written)? == e && derived(&written)? == e, "as written: {written}");
                let value = serde_json::to_value(&e)?;
                anyhow::ensure!(Event::deserialize(&value)? == e && serde_json::from_value::<Event>(value.clone())? == e, "from a value: {written}");
                let update = format!(r#"{{"t":"events","events":[{written},{written}]}}"#);
                anyhow::ensure!(serde_json::from_str::<super::super::core::Update>(&update)? == super::super::core::Update::Events { events: vec![e.clone(), e.clone()] }, "in an update: {written}");
                // Its pairs, each kind apart: its own, its tag, its body's.
                let pairs: Vec<(&str, &serde_json::Value)> = value.as_object().into_iter().flatten().map(|(k, v)| (k.as_str(), v)).collect();
                let own: Vec<(&str, &serde_json::Value)> = pairs.iter().copied().filter(|(k, _)| OWN.contains(k)).collect();
                let tag: Vec<(&str, &serde_json::Value)> = pairs.iter().copied().filter(|(k, _)| *k == "kind").collect();
                let fields: Vec<(&str, &serde_json::Value)> = pairs.iter().copied().filter(|(k, _)| !OWN.contains(k) && *k != "kind").collect();
                let half = fields.get(..fields.len() / 2).unwrap_or_default();
                let rest = fields.get(fields.len() / 2..).unwrap_or_default();
                let orders = [
                    // Its tag first, its own last.
                    [tag.clone(), fields.clone(), own.clone()].concat(),
                    // Its own about its body's fields, its tag among them.
                    [own.get(..1).unwrap_or_default().to_vec(), tag.clone(), half.to_vec(), own.get(1..).unwrap_or_default().to_vec(), rest.to_vec()].concat(),
                    // Its tag last: its body's fields before it.
                    [own.clone(), fields.clone(), tag.clone()].concat(),
                    // Fields it doesn't know, about its tag.
                    [vec![("before", &unknown)], own.clone(), tag.clone(), vec![("after", &unknown)], fields.clone()].concat(),
                ];
                for order in orders {
                    let json = object(&order)?;
                    anyhow::ensure!(serde_json::from_str::<Event>(&json)? == e && derived(&json)? == e, "reordered: {json}");
                }
            }
        }
        // Taken alike: a key written escaped is the key it says; a tag may be its variant's index, as the derive reads it.
        for taken in [r#"{"id":"e1","seq":1,"at":2,"kind":"assistant","text":"x"}"#, r#"{"id":"e1","seq":1,"at":2,"kind":1,"text":"x"}"#, r#"{"id":"e1","text":"x","seq":1,"kind":"assistant","at":2,"text2":"y"}"#] {
            anyhow::ensure!(serde_json::from_str::<Event>(taken)? == derived(taken)?, "{taken}");
        }
        // Refused alike, in the same words.
        for refused in [
            r#"{"id":"e1","seq":1,"at":2,"kind":"telepathy","text":"x"}"#,
            r#"{"seq":1,"at":2,"kind":"assistant","text":"x"}"#,
            r#"{"id":"e1","seq":1,"kind":"assistant","text":"x"}"#,
            r#"{"id":"e1","seq":1,"at":2,"text":"x"}"#,
            r#"{"id":"e1","seq":1,"at":2}"#,
            r#"{"id":"e1","seq":1,"at":2,"kind":"assistant"}"#,
            r#"{"id":"e1","seq":1,"at":2,"kind":"notice","text":"x","level":"loud"}"#,
            r#"{"id":"e1","id":"e2","seq":1,"at":2,"kind":"assistant","text":"x"}"#,
            r#"{"id":"e1","seq":1,"at":2,"kind":"assistant","text":"x","text":"y"}"#,
            r#"{"id":"e1","seq":1,"at":2,"kind":"assistant","kind":"user","text":"x"}"#,
            r#"{"id":"e1","seq":1,"at":2,"text":"x","kind":"assistant","kind":"user"}"#,
            r#"{"id":1,"seq":1,"at":2,"kind":"assistant","text":"x"}"#,
            r#"{"id":"e1","seq":1,"at":2,"kind":"assistant","text":5}"#,
            r#"{"id":"e1","seq":1,"at":2,"text":5,"kind":"assistant"}"#,
            r#"{"id":"e1","seq":1,"at":2,"kind":5,"text":"x"}"#,
            r#"{"id":"e1","seq":1,"at":2,"kind":-1,"text":"x"}"#,
            r#"{"id":"e1","seq":1,"at":2,"kind":1.5,"text":"x"}"#,
            r#"{"id":"e1","seq":1,"at":2,"kind":null,"text":"x"}"#,
            r#"{"id":"e1","seq":1,"at":2,"kind":"1","text":"x"}"#,
            r#"{"id":"e1","seq":1,"at":2,"kind":{"a":1},"text":"x"}"#,
            r#"[1]"#,
            r#""e1""#,
            "null",
        ] {
            let (mine, theirs) = (serde_json::from_str::<Event>(refused), derived(refused));
            anyhow::ensure!(mine.is_err() && theirs.is_err(), "{refused}: {mine:?} and {theirs:?}");
            let (mine, theirs) = (words(mine), words(theirs));
            anyhow::ensure!(mine == theirs, "{refused}: said {mine:?}, the derive {theirs:?}");
        }
        Ok(())
    }

    #[test]
    fn a_subagent_s_perms_never_let_it_do_more_than_what_it_s_under() {
        let up = Perms { read: Grant::Allow, edit: Grant::Ask, run: Grant::Off, web: Grant::Ask, folder: Some("/w/kiln/".into()), minutes: Some(30), tokens: None };
        let asked = Perms { read: Grant::Ask, edit: Grant::Allow, run: Grant::Allow, web: Grant::Off, folder: Some("/w/kiln/crates/raft".into()), minutes: Some(90), tokens: Some(50_000) };
        let got = asked.narrow(&up);
        assert_eq!((got.read, got.edit, got.run, got.web), (Grant::Ask, Grant::Ask, Grant::Off, Grant::Off), "the narrower of each");
        assert_eq!(got.folder.as_deref(), Some("/w/kiln/crates/raft"), "a folder inside its parent's stays");
        assert_eq!((got.minutes, got.tokens), (Some(30), Some(50_000)), "the smaller of each limit");
        // A folder beside its parent's, not in it, is its parent's; one under a sibling's name isn't in it.
        let beside = Perms { folder: Some("/w/kiln-other".into()), ..Perms::default() };
        assert_eq!(beside.narrow(&up).folder.as_deref(), Some("/w/kiln"));
        // None of its own: its parent's; none above: its own.
        assert_eq!(Perms::within(None, Some(&up)), Some(up.clone()));
        assert_eq!(Perms::within(Some(&asked), None), Some(asked.clone()));
        assert_eq!(Perms::within(None, None), None);
        assert!(Grant::Off < Grant::Ask && Grant::Ask < Grant::Allow);
        assert_eq!(serde_json::to_value(&got).ok(), Some(serde_json::json!({"read": "ask", "edit": "ask", "run": "off", "web": "off", "folder": "/w/kiln/crates/raft", "minutes": 30, "tokens": 50000})));
    }

    #[test]
    fn a_catalog_has_one_entry_per_name_and_no_alias_hides_one() {
        let c = sort_catalog(vec![
            SlashCommand::prompt("usage", "", "", "Session").aka(&["cost", "stats"]),
            SlashCommand::control("cost", "", "", "Session", serde_json::json!({"type": "control", "id": "session_cost"})),
            SlashCommand::prompt("usage", "a second one", "", "Session"),
            SlashCommand::prompt("clear", "", "[name]", "Context").aka(&["stats", "reset"]),
            SlashCommand::prompt("zed", "", "<x>", "Nowhere"),
        ]);
        let names: Vec<(&str, Vec<String>, &str)> = c.iter().map(|e| (e.name.as_str(), e.aliases.clone(), e.args.as_str())).collect();
        assert_eq!(
            names,
            vec![("cost", vec![], "none"), ("usage", vec!["stats".to_owned()], "none"), ("clear", vec!["reset".to_owned()], "optional"), ("zed", vec![], "required")]
        );
        assert_eq!(c.get(1).map(|e| e.description.as_str()), Some(""));
        // The route's JSON: tagged by kind; a plain prompt is just its kind.
        assert_eq!(serde_json::to_value(Route::default()).ok(), Some(serde_json::json!({"kind": "prompt"})));
        assert_eq!(serde_json::to_value(Route::Unsupported { reason: "r".into() }).ok(), Some(serde_json::json!({"kind": "unsupported", "reason": "r"})));
        assert_eq!(serde_json::to_value(Route::Terminal { command: "/doctor".into() }).ok(), Some(serde_json::json!({"kind": "terminal", "command": "/doctor"})));
    }

    #[test]
    fn clipping_keeps_head_and_tail_on_char_boundaries() {
        let s = "é".repeat(100);
        let (c, cut) = clip_middle(&s, 41);
        assert!(cut);
        assert!(c.starts_with('é') && c.ends_with('é'));
        assert!(c.contains("bytes omitted"));
        assert_eq!(clip_middle("short", 10), ("short".to_owned(), false));
        let v = serde_json::json!({"content": "x".repeat(50), "n": 3, "list": ["y".repeat(50)]});
        let c = clip_json(&v, 20);
        assert!(c.get("content").and_then(serde_json::Value::as_str).is_some_and(|s| s.len() < 50));
        assert_eq!(c.get("n"), Some(&serde_json::json!(3)));
    }

    #[test]
    fn accounts_and_urls_are_shown_without_secrets() {
        let a = account_id("claude", "max", Some("Someone@Example.com"));
        assert!(a.starts_with("claude:max:") && a.len() == "claude:max:".len() + 10 && !a.contains("example"));
        assert_eq!(a, account_id("claude", "max", Some("someone@example.com ")));
        assert_eq!(account_id("codex", "API key", None), "codex:api-key");
        assert_eq!(plan_label("self_serve_business_prolite"), "Self serve business prolite");
        assert_eq!(mask_emails("Email: someone@example.com (pro)"), "Email: s…@example.com (pro)");
        assert_eq!(mask_emails("uds:/run/x.sock no@mail"), "uds:/run/x.sock no@mail");
        assert_eq!(safe_url("https://user:pw@mcp.example.com/v1/mcp?token=abc#x"), "https://mcp.example.com/v1/mcp");
        assert_eq!(safe_url("http://127.0.0.1:27190"), "http://127.0.0.1:27190");
        assert_eq!((window_words(300), window_words(10080), window_words(90)), ("5h".to_owned(), "7d".to_owned(), "90m".to_owned()));
    }

    #[test]
    fn tool_calls_name_their_server_and_skill() {
        let mut t = ToolCall {
            tool_id: "t".into(),
            name: "mcp__github__search_issues".into(),
            tool: ToolKind::Other,
            title: String::new(),
            detail: None,
            input: serde_json::json!({}),
            status: ToolStatus::Running,
            output: None,
            truncated: false,
            diffs: vec![],
            todos: vec![],
            task: None,
            exit_code: None,
            started: 0,
            ended: None,
            server: None,
            tool_short: None,
            skill: None,
            runner: None,
        };
        t.annotate();
        assert_eq!((t.server.as_deref(), t.tool_short.as_deref(), t.tool), (Some("github"), Some("search_issues"), ToolKind::Mcp));
        let mut s = ToolCall { name: "Skill".into(), tool: ToolKind::Skill, input: serde_json::json!({"skill": "/review", "args": "x"}), server: None, tool_short: None, ..t };
        s.annotate();
        assert_eq!((s.skill.as_deref(), s.server.as_deref()), (Some("review"), None));
    }

    #[test]
    fn events_serialize_flat_with_a_kind_tag() -> anyhow::Result<()> {
        let e = Event {
            id: "e1".into(),
            seq: 1,
            at: 5,
            parent: None,
            by: None,
            body: Body::Assistant { text: "hi".into(), streaming: false },
        };
        let v = serde_json::to_value(&e)?;
        assert_eq!(v, serde_json::json!({"id": "e1", "seq": 1, "at": 5, "kind": "assistant", "text": "hi"}));
        let back: Event = serde_json::from_value(v)?;
        assert_eq!(back, e);
        let c: Command = serde_json::from_str(r#"{"type":"send","id":"m1","text":"go","mode":"steer"}"#)?;
        assert_eq!(c, Command::Send { id: "m1".into(), text: "go".into(), mode: SendMode::Steer, attachments: vec![], overrides: None, reply_to: None, task: None});
        let c: Command = serde_json::from_str(r#"{"type":"control","id":"compact","value":"keep the API notes"}"#)?;
        assert_eq!(c, Command::Control { id: "compact".into(), value: Some(serde_json::json!("keep the API notes")) });
        let c: Command = serde_json::from_str(r#"{"type":"send","id":"m2","text":"see","attachments":[{"name":"a.png","mime":"image/png","data_base64":"iVBO"}],"overrides":{"effort":"high"}}"#)?;
        assert!(matches!(c, Command::Send { ref attachments, ref overrides, .. } if attachments.len() == 1 && attachments.first().is_some_and(Attachment::is_image) && overrides.as_ref().and_then(|o| o.effort.as_deref()) == Some("high")));
        let c: Command = serde_json::from_str(r#"{"type":"interrupt"}"#)?;
        assert_eq!(c, Command::Interrupt);
        let c: Command = serde_json::from_str(r#"{"type":"mcp_add","scope":"user","name":"echo","transport":"stdio","command":"python3","args":["-I","echo.py"],"env":{"K":"v"}}"#)?;
        assert!(matches!(c, Command::McpAdd { ref name, ref args, ref env, .. } if name == "echo" && args.len() == 2 && env.get("K").map(String::as_str) == Some("v")));
        let c: Command = serde_json::from_str(r#"{"type":"mcp_auth","name":"gh","client":"c1"}"#)?;
        assert_eq!(c, Command::McpAuth { name: "gh".into(), client: "c1".into(), redirect: None });
        let c: Command = serde_json::from_str(r#"{"type":"skill_run","name":"review","args":"src"}"#)?;
        assert_eq!(c, Command::SkillRun { name: "review".into(), args: Some("src".into()), id: None, mode: SendMode::Queue });
        Ok(())
    }

    #[test]
    fn command_audit_kind_matches_serde_tag_and_priority_control() -> anyhow::Result<()> {
        let samples = vec![
            (Command::Send { id: "m1".into(), text: "hi".into(), mode: SendMode::Queue, attachments: vec![], overrides: None, reply_to: None, task: None }, false),
            (Command::QueueEdit { id: "m1".into(), text: "edit".into(), attachments: None }, false),
            (Command::QueueRemove { id: "m1".into() }, false),
            (Command::QueueMove { id: "m1".into(), index: 0 }, false),
            (Command::QueueSendNow { id: "m1".into() }, false),
            (Command::QueueSteer { id: "m1".into() }, false),
            (Command::Approve { id: "a1".into(), decision: Decision::Allow, message: None, always: None, answers: None, choices: None }, true),
            (Command::Interrupt, true),
            (Command::ForceStop, true),
            (Command::SetMode { mode: "plan".into() }, true),
            (Command::SetModel { model: "claude".into(), kind: None }, true),
            (Command::SetEffort { effort: "high".into() }, true),
            (Command::SetSpeed { speed: "fast".into() }, true),
            (Command::Control { id: "compact".into(), value: None }, true),
            (Command::StopTask { task: "t1".into() }, true),
            (Command::StopTasks, true),
            (Command::Restart, true),
            (Command::Snapshot, true),
            (Command::Pause { on: true, task: None }, true),
            (Command::Resume, true),
            (Command::Reset { by: None, why: None }, true),
            (Command::Suggest { client: "c1".into(), query: "src".into() }, false),
            (Command::Branch { words: "try".into(), top: false, task: None }, false),
            (Command::AtState { client: "c1".into(), revision: "r1".into(), command: Box::new(Command::Interrupt) }, true),
            (Command::AtState { client: "c1".into(), revision: "r1".into(), command: Box::new(Command::Send { id: "m2".into(), text: "hi".into(), mode: SendMode::Queue, attachments: vec![], overrides: None, reply_to: None, task: None }) }, false),
        ];
        for (cmd, expected_priority) in samples {
            let v = serde_json::to_value(&cmd)?;
            let tag = v.get("type").and_then(serde_json::Value::as_str);
            anyhow::ensure!(tag == Some(cmd.audit_kind()), "audit_kind {:?} != serde type {:?}", cmd.audit_kind(), tag);
            anyhow::ensure!(cmd.is_priority_control() == expected_priority, "is_priority_control mismatch for {}", cmd.audit_kind());
        }
        Ok(())
    }
}
