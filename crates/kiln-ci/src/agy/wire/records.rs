//! What agy's records say of a session (A39, A65, A67): whether it has a reply queued, and which of its subagents are
//! still at work. They're files under its profile, `antigravity-acp/brain/<conversation>/.system_generated/`, read
//! within upstream's limits (CHILD:30-41, 500-822).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::files::{At, Files, Is};
use crate::agy::Os;

/// The most of a message, a subagent's record or the read receipts (CHILD:30).
const FILE_MAX: u64 = 1024 * 1024;
/// The most messages an inbox may hold (CHILD:38).
const MESSAGES_MAX: usize = 256;
/// The most subagents a session's records may hold (CHILD:39).
const CHILDREN_MAX: usize = 64;
/// How much of a transcript's end is read, and how much again where that holds no whole line (CHILD:34, 654).
const TAILS: [u64; 2] = [64 * 1024, 256 * 1024];

/// A65: what is at `segments` below `root`, the profile's real path, proven to be at that literal path: every part is
/// there as what it should be (a folder, the last a file where `file`), none is a link, and the path is its own real
/// path (PATHS:6-37). A link could name another session's records under the same profile.
pub fn managed(os: Os, files: &dyn Files, root: &str, segments: &[&str], file: bool) -> Option<(String, At)> {
    let mut path = root.to_owned();
    let mut last = None;
    for (i, segment) in segments.iter().enumerate() {
        path = os.join(&path, &[segment]);
        let at = files.at(&path)?;
        let expected = if file && i + 1 == segments.len() { Is::File } else { Is::Folder };
        if at.is != expected {
            return None;
        }
        last = Some(at);
    }
    let at = last?;
    (files.real(&path).as_deref() == Some(path.as_str())).then_some((path, at))
}

/// What a look at a session's records found.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Looked {
    /// The launching calls it was asked about.
    pub asked: Vec<String>,
    /// Those of them with a child still at work.
    pub at_work: Vec<String>,
    /// agy has a reply queued.
    pub pending: bool,
}

/// A look at `session`'s records in `profile`: whether a reply is queued, and which of `calls` has a child at work.
pub fn look(os: Os, files: &dyn Files, profile: &str, session: &str, calls: &[String]) -> Looked {
    Looked {
        asked: calls.to_vec(),
        at_work: if calls.is_empty() { Vec::new() } else { children_at_work(os, files, profile, session, calls).unwrap_or_default() },
        pending: pending_reply(os, files, profile, session),
    }
}

/// `^[A-Za-z0-9-]{1,64}$` (CHILD:134).
fn native_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn generated<'a>(conversation: &'a str, rest: &[&'a str]) -> Vec<&'a str> {
    ["antigravity-acp", "brain", conversation, ".system_generated"].into_iter().chain(rest.iter().copied()).collect()
}

/// A proven file's JSON, at most 1 MiB of it.
fn json_at(os: Os, files: &dyn Files, root: &str, segments: &[&str]) -> Option<Value> {
    let (path, at) = managed(os, files, root, segments, true)?;
    if at.size > FILE_MAX {
        return None;
    }
    serde_json::from_str(&String::from_utf8_lossy(&files.read(&path, FILE_MAX)?)).ok()
}

/// `Schema.optional(Schema.String)`: none for a field that isn't a string.
fn text<'a>(o: &'a Map<String, Value>, key: &str) -> Option<Option<&'a str>> {
    match o.get(key) {
        None => Some(None),
        Some(Value::String(s)) => Some(Some(s)),
        Some(_) => None,
    }
}

/// A39: agy has a high-priority message queued for the session, or has taken one and not answered it yet. False where
/// its records are missing, linked or unreadable (CHILD:671-777).
pub fn pending_reply(os: Os, files: &dyn Files, profile: &str, session: &str) -> bool {
    if !native_id(session) {
        return false;
    }
    let Some(root) = files.real(profile) else { return false };
    if unread_wake(os, files, &root, session).unwrap_or(false) {
        return true;
    }
    match last_step(os, files, &root, session) {
        Some((kind, content)) if kind == "SYSTEM_MESSAGE" => content.is_none_or(|c| c.contains("priority=MESSAGE_PRIORITY_HIGH") || !c.contains("priority=MESSAGE_PRIORITY_LOW")),
        _ => false,
    }
}

/// An unread high-priority message in the session's inbox (CHILD:671-709).
fn unread_wake(os: Os, files: &dyn Files, root: &str, session: &str) -> Option<bool> {
    let inbox = generated(session, &["messages"]);
    let (path, _) = managed(os, files, root, &inbox, false)?;
    let entries = files.list(&path)?;
    let names: Vec<&String> = entries.iter().filter(|n| n.ends_with(".json") && *n != "read.json").collect();
    if names.is_empty() || names.len() > MESSAGES_MAX {
        return None;
    }
    let file = |name: &str| json_at(os, files, root, &inbox.iter().copied().chain([name]).collect::<Vec<_>>());
    let mut read = BTreeSet::new();
    if entries.iter().any(|n| n == "read.json") {
        for (id, seen) in file("read.json")?.as_object()? {
            if seen.as_bool()? {
                read.insert(id.clone());
            }
        }
    }
    Some(names.into_iter().any(|name| {
        let waking = || {
            let message = file(name)?;
            let message = message.as_object()?;
            let (id, priority) = (text(message, "id")?, text(message, "priority")?);
            Some(id.is_none_or(|id| !read.contains(id)) && priority == Some("MESSAGE_PRIORITY_HIGH"))
        };
        name.strip_suffix(".json").is_none_or(|id| !read.contains(id)) && waking().unwrap_or(false)
    }))
}

/// The last line of the session's transcript: its step's type and content (CHILD:711-750, 309-319).
fn last_step(os: Os, files: &dyn Files, root: &str, session: &str) -> Option<(String, Option<String>)> {
    let (path, at) = managed(os, files, root, &generated(session, &["logs", "transcript.jsonl"]), true)?;
    for most in TAILS {
        let from = at.size.saturating_sub(most);
        let bytes = files.tail(&path, from, at.size - from)?;
        let end = bytes.iter().rposition(|b| !matches!(b, b'\n' | b'\r')).map_or(0, |i| i + 1);
        let trimmed = bytes.get(..end).unwrap_or_default();
        let newline = trimmed.iter().rposition(|b| *b == b'\n');
        if (trimmed.is_empty() || newline.is_none()) && from > 0 {
            continue;
        }
        let line = trimmed.get(newline.map_or(0, |i| i + 1)..).unwrap_or_default();
        let step: Value = serde_json::from_str(&String::from_utf8_lossy(line)).ok()?;
        let step = step.as_object()?;
        step.get("step_index").filter(|i| i.as_f64().is_some_and(|i| i >= 0.0 && i.fract() == 0.0))?;
        for key in ["status", "error"] {
            text(step, key)?;
        }
        if let Some(calls) = step.get("tool_calls")
            && !calls.as_array()?.iter().all(|c| c.get("name").is_some_and(Value::is_string))
        {
            return None;
        }
        return Some((step.get("type")?.as_str()?.to_owned(), text(step, "content")?.map(str::to_owned)));
    }
    None
}

/// A message in a conversation's inbox: who sent it, the child conversation named in `sourceMetadata`
/// (for `"system"` idle notices), and where a call of the sender's launched the conversation, that
/// call (CHILD:500-523, 1249-1257, 1608-1614).
struct Message {
    sender: String,
    source_conversation_id: Option<String>,
    /// The calling conversation where it's named, the call's id and its name.
    call: Option<(Option<String>, String, String)>,
}

impl Message {
    fn read(v: &Value) -> Option<Message> {
        let o = v.as_object()?;
        let sender = o.get("sender")?.as_str()?.to_owned();
        text(o, "content")?;
        let mut source_conversation_id = None;
        let mut call = None;
        if let Some(source) = o.get("sourceMetadata") {
            let source = source.as_object()?;
            source_conversation_id = text(source, "conversationId")?.map(str::to_owned);
            if let Some(tool) = source.get("tool") {
                let tool = tool.as_object()?;
                let from = text(tool, "conversationId")?.map(str::to_owned);
                if let Some(c) = tool.get("toolCall") {
                    let c = c.as_object()?;
                    text(c, "argumentsJson")?;
                    call = Some((from, c.get("id")?.as_str()?.to_owned(), c.get("name")?.as_str()?.to_owned()));
                }
            }
        }
        Some(Message { sender, source_conversation_id, call })
    }

    /// The id of the `invoke_subagent` or `swarm` call of `root`'s that launched the conversation it's
    /// in (CHILD:1249-1257).
    fn launch(&self, root: &str) -> Option<&str> {
        let (from, id, name) = self.call.as_ref()?;
        (self.sender == root && from.as_deref().is_none_or(|f| f == root) && (name == "invoke_subagent" || name == "swarm")).then_some(id)
    }
}

/// A non-coordinator member recorded in `.system_generated/swarm/members.json` (CHILD:1265-1317).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SwarmMember {
    killed: bool,
    parked: bool,
}

/// Swarm members indexed by `conversation_id`, skipping coordinators (CHILD:1291-1317).
fn swarm_members(os: Os, files: &dyn Files, root: &str, session: &str) -> BTreeMap<String, SwarmMember> {
    let mut by_conversation = BTreeMap::new();
    let Some(roster) = json_at(os, files, root, &generated(session, &["swarm", "members.json"])) else {
        return by_conversation;
    };
    let Some(members) = roster.get("members").and_then(Value::as_object) else {
        return by_conversation;
    };
    for member in members.values() {
        let Some(o) = member.as_object() else { continue };
        let Some(Some(conv_id)) = text(o, "conversation_id") else { continue };
        if !native_id(conv_id) {
            continue;
        }
        let Some(role) = text(o, "role") else { continue };
        if role.unwrap_or("worker") == "coordinator" {
            continue;
        }
        let Some(desired_state) = text(o, "desired_state") else { continue };
        let Some(phase) = text(o, "phase") else { continue };
        let Some(wake_mode) = text(o, "wake_mode") else { continue };
        let killed = desired_state == Some("KILLED") || phase == Some("KILLED");
        let parked = matches!(wake_mode, Some("mentions" | "anything"));
        by_conversation.insert(conv_id.to_owned(), SwarmMember { killed, parked });
    }
    by_conversation
}

/// A conversation's inbox; none where it's past its bound or has a message that can't be read, so that nothing is
/// proven (CHILD:539-556).
fn inbox(os: Os, files: &dyn Files, root: &str, conversation: &str) -> Option<Vec<Message>> {
    let folder = generated(conversation, &["messages"]);
    let Some((path, _)) = managed(os, files, root, &folder, false) else { return Some(Vec::new()) };
    let names: Vec<String> = files.list(&path)?.into_iter().filter(|n| n.ends_with(".json") && n != "read.json").collect();
    if names.len() > MESSAGES_MAX {
        return None;
    }
    names.iter().map(|name| Message::read(&json_at(os, files, root, &folder.iter().copied().chain([name.as_str()]).collect::<Vec<_>>())?)).collect()
}

/// A67: the calls of `calls` whose children still work. agy 1.5's children outlive the call that launched them, and agy
/// reports no end for them: one is done, or waits for guidance, once its message or `"system"` idle notice is in the
/// session's inbox, its swarm roster marks it killed/parked, or its subagent record says it was killed. None where the
/// records prove nothing (CHILD:1588-1645).
pub fn children_at_work(os: Os, files: &dyn Files, profile: &str, session: &str, calls: &[String]) -> Option<Vec<String>> {
    if !native_id(session) {
        return None;
    }
    let root = files.real(profile)?;
    let folder = generated(session, &["subagents"]);
    let (path, _) = managed(os, files, &root, &folder, false)?;
    let children: Vec<String> = files.list(&path)?.iter().filter_map(|n| n.strip_suffix(".json")).filter(|id| native_id(id)).map(str::to_owned).collect();
    if children.len() > CHILDREN_MAX {
        return None;
    }
    let reported: BTreeSet<String> = inbox(os, files, &root, session)?
        .into_iter()
        .filter_map(|m| if m.sender == "system" { m.source_conversation_id } else { Some(m.sender) })
        .collect();
    let swarm = swarm_members(os, files, &root, session);
    let mut at_work = BTreeSet::new();
    for child in children.iter().filter(|c| !reported.contains(*c)) {
        if swarm.get(child).is_some_and(|m| m.killed || m.parked) {
            continue;
        }
        if killed(os, files, &root, &folder, child).unwrap_or(false) {
            continue;
        }
        let direct = format!("swarm:{child}");
        if calls.iter().any(|c| c == &direct) {
            at_work.insert(direct);
        }
        for id in inbox(os, files, &root, child)?.iter().filter_map(|m| m.launch(session)).filter(|id| calls.iter().any(|c| c == id)) {
            at_work.insert(id.to_owned());
        }
    }
    Some(at_work.into_iter().collect())
}

/// A subagent's record says it was killed; none where it has no record that can be read (CHILD:588-609, 805-807).
fn killed(os: Os, files: &dyn Files, root: &str, folder: &[&str], child: &str) -> Option<bool> {
    let name = format!("{child}.json");
    let record = json_at(os, files, root, &folder.iter().copied().chain([name.as_str()]).collect::<Vec<_>>())?;
    let record = record.as_object()?;
    let (conversation, state) = (text(record, "conversationId")?, text(record, "state")?);
    if let Some(descriptor) = record.get("subagentDescriptor") {
        text(descriptor.as_object()?, "role")?;
    }
    Some(conversation.is_none_or(|c| c == child) && state == Some("SUBAGENT_STATE_KILLED"))
}

#[cfg(test)]
mod tests {
    use super::super::files::tests::Fake;
    use super::*;
    use serde_json::json;

    const ROOT: &str = "e6aba774-5472-4277-b6ee-27b2e05570a7";

    /// A profile at `/p` whose `brain` holds these files.
    fn profile(brain: &[(&str, String)]) -> Fake {
        let mut fake = Fake::default();
        fake.folders.push("/p".into());
        for (path, body) in brain {
            fake.files.insert(format!("/p/antigravity-acp/brain/{path}"), body.clone().into_bytes());
        }
        fake
    }

    fn own(path: &str) -> String {
        format!("/p/antigravity-acp/brain/{ROOT}/.system_generated/{path}")
    }

    fn pending(fake: &Fake) -> bool {
        pending_reply(Os::Linux, fake, "/p", ROOT)
    }

    fn put(fake: &mut Fake, path: &str, body: &str) {
        fake.files.insert(own(path), body.as_bytes().to_vec());
    }

    #[test]
    fn agy_t3code_a39_an_unread_wake_or_one_agy_is_answering_is_a_pending_reply() {
        // apps/server/src/provider/acp/AntigravityChildWork.test.ts:575-684.
        let mut fake = profile(&[]);
        assert!(!pending(&fake), "an empty profile");
        assert!(!pending_reply(Os::Linux, &fake, "/p", "../escape"));
        put(&mut fake, "messages/low-1.json", r#"{"id":"low-1","priority":"MESSAGE_PRIORITY_LOW","sender":"system"}"#);
        assert!(!pending(&fake), "a low-priority notice wakes nothing");
        put(&mut fake, "messages/high-1.json", &json!({"id": "high-1", "priority": "MESSAGE_PRIORITY_HIGH", "sender": format!("{ROOT}/task-1")}).to_string());
        assert!(pending(&fake), "an unread high-priority message");
        put(&mut fake, "messages/read.json", r#"{"high-1":true}"#);
        put(&mut fake, "logs/transcript.jsonl", "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"content\":\"Done.\"}\n");
        assert!(!pending(&fake), "read, and answered");
        let filler = json!({"step_index": 0, "type": "GENERIC", "status": "DONE", "content": "x".repeat(8_000)}).to_string();
        let long = format!("{}\n{}\n", vec![filler; 12].join("\n"), json!({"step_index": 2, "type": "SYSTEM_MESSAGE", "status": "DONE", "content": "priority=MESSAGE_PRIORITY_HIGH task-2 finished"}));
        put(&mut fake, "logs/transcript.jsonl", &long);
        assert!(pending(&fake), "a wake as the last step, past 64 KiB of others");
        put(&mut fake, "logs/transcript.jsonl", "{\"step_index\":3,\"type\":\"SYSTEM_MESSAGE\",\"status\":\"DONE\",\"content\":\"priority=MESSAGE_PRIORITY_LOW server restart notice\"}\n");
        assert!(!pending(&fake), "a low-priority last step");
        put(&mut fake, "messages/read.json", "{not json");
        assert!(!pending(&fake), "receipts that can't be read prove no message unread");
        // A linked transcript fails closed.
        fake.files.insert("/out/transcript.jsonl".into(), b"{\"step_index\":4,\"type\":\"SYSTEM_MESSAGE\",\"status\":\"DONE\",\"content\":\"priority=MESSAGE_PRIORITY_HIGH\"}\n".to_vec());
        fake.files.remove(&own("logs/transcript.jsonl"));
        fake.links.insert(own("logs/transcript.jsonl"), "/out/transcript.jsonl".into());
        assert!(!pending(&fake));
    }

    #[test]
    fn agy_t3code_a39_the_limits_of_a_pending_replys_reads() {
        // CHILD:38, 671-750: past a bound a file proves nothing.
        let message = |id: &str| json!({"id": id, "priority": "MESSAGE_PRIORITY_HIGH", "sender": "s"}).to_string();
        let mut many = profile(&[]);
        for i in 0..257 {
            put(&mut many, &format!("messages/m{i}.json"), &message(&format!("m{i}")));
        }
        assert!(!pending(&many), "257 messages");
        many.files.remove(&own("messages/m0.json"));
        assert!(pending(&many), "256 are read");
        let mut big = profile(&[]);
        put(&mut big, "messages/m.json", &format!("{}{}", message("m"), " ".repeat(1024 * 1024)));
        assert!(!pending(&big), "a message past 1 MiB is skipped");
        put(&mut big, "messages/n.json", &message("n"));
        assert!(pending(&big), "and the rest are read");
        put(&mut big, "messages/read.json", &format!("{{\"x\":true}}{}", " ".repeat(1024 * 1024)));
        assert!(!pending(&big), "receipts past 1 MiB");
        // A message read by its file's name, or by its own id.
        let mut read = profile(&[]);
        put(&mut read, "messages/file-name.json", &message("own-id"));
        put(&mut read, "messages/read.json", r#"{"file-name":true}"#);
        assert!(!pending(&read));
        put(&mut read, "messages/read.json", r#"{"own-id":true}"#);
        assert!(!pending(&read));
        put(&mut read, "messages/read.json", r#"{"own-id":false}"#);
        assert!(pending(&read));
        put(&mut read, "messages/read.json", r#"{"own-id":1}"#);
        assert!(!pending(&read), "receipts that aren't booleans can't be read");
        // A last line longer than 64 KiB is read from the last 256 KiB; past that it isn't.
        let step = |n: usize| json!({"step_index": 1, "type": "SYSTEM_MESSAGE", "content": "y".repeat(n)}).to_string();
        let mut long = profile(&[]);
        put(&mut long, "logs/transcript.jsonl", &format!("{{}}\n{}\r\n", step(100 * 1024)));
        assert!(pending(&long));
        put(&mut long, "logs/transcript.jsonl", &format!("{{}}\n{}\n", step(300 * 1024)));
        assert!(!pending(&long));
        // A step with no index, or no content: the content-less one is a wake.
        put(&mut long, "logs/transcript.jsonl", "{\"type\":\"SYSTEM_MESSAGE\"}\n");
        assert!(!pending(&long));
        put(&mut long, "logs/transcript.jsonl", "{\"step_index\":0,\"type\":\"SYSTEM_MESSAGE\"}\n");
        assert!(pending(&long));
    }

    const CHILD: &str = "child-1";

    fn launch(sender: &str, call: &str, name: &str) -> String {
        json!({"sender": sender, "sourceMetadata": {"tool": {"toolCall": {"id": call, "name": name}}}}).to_string()
    }

    fn at_work(fake: &Fake, calls: &[&str]) -> Vec<String> {
        children_at_work(Os::Linux, fake, "/p", ROOT, &calls.iter().map(|c| (*c).to_owned()).collect::<Vec<_>>()).unwrap_or_default()
    }

    fn one_child() -> Fake {
        profile(&[
            (&format!("{ROOT}/.system_generated/subagents/{CHILD}.json"), "{}".into()),
            (&format!("{CHILD}/.system_generated/messages/launch.json"), launch(ROOT, "call_research", "invoke_subagent")),
        ])
    }

    #[test]
    fn agy_t3code_a67_a_child_works_until_its_message_is_in_the_sessions_inbox() {
        // apps/server/src/orchestration-v2/Adapters/AntigravityAdapterV2.test.ts:2013-2071, and
        // AntigravityChildWork.test.ts:443-452: a follow-up message is no launch.
        let mut fake = one_child();
        assert_eq!(at_work(&fake, &["call_research"]), ["call_research"]);
        assert_eq!(at_work(&fake, &["call_other"]), Vec::<String>::new());
        fake.files.insert(format!("/p/antigravity-acp/brain/{CHILD}/.system_generated/messages/follow.json"), launch(ROOT, "call_followup", "send_message").into_bytes());
        assert_eq!(at_work(&fake, &["call_followup"]), Vec::<String>::new());
        put(&mut fake, "messages/report.json", r#"{"sender":"child-1"}"#);
        assert_eq!(at_work(&fake, &["call_research"]), Vec::<String>::new(), "it reported");
    }

    #[test]
    fn agy_t3code_a67_a_killed_child_no_longer_works() {
        // AntigravityChildWork.test.ts:502-542.
        let killed = "0a591388-d9d9-439d-a2a0-90932fd25b39";
        let mut fake = one_child();
        for (child, state, call) in [(CHILD, "SUBAGENT_STATE_ALIVE", "call_alive"), (killed, "SUBAGENT_STATE_KILLED", "call_killed")] {
            put(&mut fake, &format!("subagents/{child}.json"), &json!({"conversationId": child, "subagentDescriptor": {"typeName": "research", "role": "Researcher"}, "state": state}).to_string());
            let message = json!({"sender": ROOT, "content": "Look", "sourceMetadata": {"tool": {"conversationId": ROOT, "toolCall": {"id": call, "name": "invoke_subagent"}}}});
            fake.files.insert(format!("/p/antigravity-acp/brain/{child}/.system_generated/messages/launch.json"), message.to_string().into_bytes());
        }
        assert_eq!(at_work(&fake, &["call_alive", "call_killed"]), ["call_alive"]);
        // A record of another conversation doesn't say this one was killed.
        put(&mut fake, &format!("subagents/{killed}.json"), &json!({"conversationId": "other", "state": "SUBAGENT_STATE_KILLED"}).to_string());
        assert_eq!(at_work(&fake, &["call_killed"]), ["call_killed"]);
    }

    #[test]
    fn agy_t3code_a67_records_that_cant_be_read_prove_no_child_at_work() {
        // CHILD:539-556, 560-576, 779-822.
        assert_eq!(at_work(&profile(&[]), &["call_research"]), Vec::<String>::new(), "no records");
        let mut unreadable = one_child();
        put(&mut unreadable, "messages/odd.json", "not json");
        assert_eq!(at_work(&unreadable, &["call_research"]), Vec::<String>::new());
        let mut linked = one_child();
        linked.files.insert("/out/x.json".into(), launch(ROOT, "call_research", "invoke_subagent").into_bytes());
        linked.links.insert(format!("/p/antigravity-acp/brain/{CHILD}/.system_generated/messages/linked.json"), "/out/x.json".into());
        assert_eq!(at_work(&linked, &["call_research"]), Vec::<String>::new(), "a linked message");
        let mut many = one_child();
        for i in 0..64 {
            put(&mut many, &format!("subagents/c{i}.json"), "{}");
        }
        assert_eq!(at_work(&many, &["call_research"]), Vec::<String>::new(), "65 subagents");
        let mut other = one_child();
        other.files.insert(format!("/p/antigravity-acp/brain/{CHILD}/.system_generated/messages/launch.json"), launch("another", "call_research", "invoke_subagent").into_bytes());
        assert_eq!(at_work(&other, &["call_research"]), Vec::<String>::new(), "another conversation's launch");
    }

    #[test]
    fn agy_t3code_a65_a_path_is_proven_part_by_part_on_each_platform() {
        // PATHS:6-37.
        let fake = one_child();
        let segments = generated(CHILD, &["messages", "launch.json"]);
        assert!(managed(Os::Linux, &fake, "/p", &segments, true).is_some());
        assert_eq!(managed(Os::Linux, &fake, "/p", &segments, false), None, "a file where a folder should be");
        assert_eq!(managed(Os::Linux, &fake, "/p", &generated(CHILD, &["messages"]), true), None, "a folder where a file should be");
        let mut linked = one_child();
        linked.links.insert("/p/antigravity-acp/brain/alias".into(), format!("/p/antigravity-acp/brain/{CHILD}"));
        assert_eq!(managed(Os::Linux, &linked, "/p", &generated("alias", &["messages", "launch.json"]), true), None, "a link on the way");
        let mut windows = Fake { os: Some(Os::Windows), ..Fake::default() };
        windows.files.insert(r"C:\p\antigravity-acp\brain\c\x.json".into(), b"{}".to_vec());
        assert_eq!(managed(Os::Windows, &windows, r"C:\p", &["antigravity-acp", "brain", "c", "x.json"], true).map(|(p, _)| p), Some(r"C:\p\antigravity-acp\brain\c\x.json".to_owned()));
    }

    #[test]
    fn agy_t3code_swarm_members_direct_ids_and_system_idle_notices() {
        // CHILD:1249-1317, 1594-1645: swarm launches, direct `swarm:<child>` matching,
        // `members.json` killed/parked filtering, coordinator skipping, and system idle notices.
        let mut fake = profile(&[
            (&format!("{ROOT}/.system_generated/subagents/{CHILD}.json"), "{}".into()),
            (&format!("{CHILD}/.system_generated/messages/launch.json"), launch(ROOT, "call_swarm", "swarm")),
        ]);
        assert_eq!(at_work(&fake, &["call_swarm"]), ["call_swarm"]);
        assert_eq!(at_work(&fake, &[&format!("swarm:{CHILD}")]), [format!("swarm:{CHILD}")]);

        // System idle notice names the child only in `sourceMetadata.conversationId`.
        put(&mut fake, "messages/idle.json", &json!({"sender": "system", "content": "worker has gone idle", "sourceMetadata": {"conversationId": CHILD}}).to_string());
        assert_eq!(at_work(&fake, &["call_swarm", &format!("swarm:{CHILD}")]), Vec::<String>::new(), "system idle notice clears child");

        // Fresh child without system notice, controlled by `swarm/members.json`.
        let mut swarm_fake = profile(&[
            (&format!("{ROOT}/.system_generated/subagents/{CHILD}.json"), "{}".into()),
            (&format!("{ROOT}/.system_generated/subagents/child-2.json"), "{}".into()),
            (&format!("{ROOT}/.system_generated/subagents/child-3.json"), "{}".into()),
            (&format!("{CHILD}/.system_generated/messages/launch.json"), launch(ROOT, "call_1", "swarm")),
            ("child-2/.system_generated/messages/launch.json", launch(ROOT, "call_2", "swarm")),
            ("child-3/.system_generated/messages/launch.json", launch(ROOT, "call_3", "swarm")),
        ]);
        put(
            &mut swarm_fake,
            "swarm/members.json",
            &json!({
                "members": {
                    "w1": {"conversation_id": CHILD, "role": "worker", "desired_state": "RUNNING", "phase": "RUNNING", "wake_mode": "always"},
                    "w2": {"conversation_id": "child-2", "role": "worker", "desired_state": "KILLED", "phase": "RUNNING", "wake_mode": "always"},
                    "w3": {"conversation_id": "child-3", "role": "worker", "desired_state": "RUNNING", "phase": "IDLE", "wake_mode": "mentions"},
                    "coord": {"conversation_id": ROOT, "role": "coordinator", "desired_state": "KILLED"}
                }
            })
            .to_string(),
        );
        assert_eq!(at_work(&swarm_fake, &["call_1", "call_2", "call_3"]), ["call_1"], "killed and parked swarm workers no longer hold the turn");
    }
}
