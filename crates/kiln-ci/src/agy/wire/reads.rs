//! The files agy's subagents read through kiln (A48): agy never completes a subagent's `client_view_file` call, then
//! fails every open call with the next unrelated step's error. A read kiln served counts as completed instead
//! (PROTO:298-377; ADAPT:165-199).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// The titles of those calls (PROTO:298-301).
const TITLES: [&str; 2] = ["Running client_view_file", "Run client_view_file?"];

/// The open reads of a prompt, and the requests that came before their calls were announced.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reads {
    open: Vec<Read>,
    /// A request's path and whether kiln served it.
    early: Vec<(String, bool)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Read {
    call: String,
    path: String,
    served: Option<bool>,
}

impl Reads {
    /// A prompt or a steer goes: earlier ones' calls are settled, and their unanswered reads take no credit (PROTO:328-332;
    /// ADAPT:193-194).
    pub fn reset(&mut self) {
        *self = Reads::default();
    }

    /// kiln answered a read of `path`, with the file where `served`: the oldest open call for it is what was answered.
    /// That call, where it's now completed (PROTO:333-346).
    pub fn attempted(&mut self, path: &str, served: bool) -> Option<String> {
        match self.open.iter_mut().find(|r| r.path == path && r.served.is_none()) {
            Some(read) => {
                read.served = Some(served);
                served.then(|| read.call.clone())
            }
            None => {
                self.early.push((path.to_owned(), served));
                None
            }
        }
    }

    /// An update as it's taken: a served read's, completed (PROTO:347-376).
    pub fn repair(&mut self, update: &Value) -> Option<Value> {
        if !matches!(update.get("sessionUpdate").and_then(Value::as_str), Some("tool_call" | "tool_call_update")) {
            return None;
        }
        let call = update.get("toolCallId").and_then(Value::as_str)?;
        if let Some(path) = path_of(update)
            && !self.open.iter().any(|r| r.call == call)
        {
            let served = self.early.iter().position(|(p, _)| p == path).map(|i| self.early.remove(i).1);
            self.open.push(Read { call: call.to_owned(), path: path.to_owned(), served });
        }
        let at = self.open.iter().position(|r| r.call == call);
        let served = at.and_then(|i| self.open.get(i)).is_some_and(|r| r.served == Some(true));
        let status = update.get("status").and_then(Value::as_str);
        match status {
            Some("pending" | "in_progress") => {}
            Some("completed" | "failed") => {
                if let Some(i) = at {
                    self.open.remove(i);
                }
                if status == Some("completed") {
                    return None;
                }
            }
            _ => return None,
        }
        if !served {
            return None;
        }
        let mut repaired: Map<String, Value> = update.as_object()?.clone();
        if status == Some("failed") {
            repaired.remove("rawOutput");
        }
        repaired.insert("status".into(), json!("completed"));
        Some(Value::Object(repaired))
    }
}

/// The file a `client_view_file` call reads (PROTO:303-313).
fn path_of(update: &Value) -> Option<&str> {
    let title = update.get("title").and_then(Value::as_str)?;
    if !TITLES.contains(&title) {
        return None;
    }
    let located = update.pointer("/locations/0/path").filter(|p| !p.is_null());
    located.or_else(|| update.pointer("/rawInput/absolute_path"))?.as_str().filter(|p| !p.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: &str, path: &str, status: &str) -> Value {
        json!({"sessionUpdate": "tool_call", "toolCallId": id, "title": "Running client_view_file", "status": status, "locations": [{"path": path}]})
    }

    fn update(id: &str, status: &str) -> Value {
        json!({"sessionUpdate": "tool_call_update", "toolCallId": id, "status": status, "rawOutput": "step error"})
    }

    fn status(v: Option<Value>) -> Option<String> {
        v.and_then(|v| v.get("status").and_then(Value::as_str).map(str::to_owned))
    }

    #[test]
    fn agy_t3code_a48_a_read_kiln_served_counts_as_completed_when_agy_fails_it() {
        // apps/server/src/orchestration-v2/Adapters/AntigravityAdapterV2.test.ts:2135-2353: agy announces each, never
        // completes it, and fails them all with the next step's error.
        let mut reads = Reads::default();
        let calls = [("call_native", "/w/served.ts", "Running view_file"), ("call_served", "/w/served.ts", "Running client_view_file"), ("call_missing", "/w/retried.ts", "Running client_view_file"), ("call_retried", "/w/retried.ts", "Running client_view_file"), ("call_denied", "/out/secret.txt", "Running client_view_file"), ("call_unseen", "/w/unseen.ts", "Running client_view_file")];
        for (id, path, title) in calls {
            let announced = json!({"sessionUpdate": "tool_call", "toolCallId": id, "title": title, "kind": "read", "status": "in_progress", "rawInput": {"absolute_path": path}, "locations": [{"path": path}]});
            assert_eq!(reads.repair(&announced), None);
        }
        let served = [("/w/served.ts", true), ("/w/retried.ts", false), ("/w/retried.ts", true), ("/out/secret.txt", false)].map(|(path, ok)| reads.attempted(path, ok));
        assert_eq!(served, [Some("call_served".to_owned()), None, Some("call_retried".to_owned()), None], "the calls kiln completes at once");
        for (id, ..) in calls {
            let failed = reads.repair(&update(id, "failed"));
            assert_eq!(failed.as_ref().is_some_and(|f| f.get("status") == Some(&json!("completed")) && f.get("rawOutput").is_none()), matches!(id, "call_served" | "call_retried"), "{id}");
        }
        assert_eq!(reads.repair(&update("call_served", "failed")), None, "the call is settled");
    }

    #[test]
    fn agy_t3code_a48_each_read_answers_the_oldest_open_call_of_its_path() {
        // PROTO:333-376.
        let mut reads = Reads::default();
        for id in ["c1", "c2"] {
            assert_eq!(reads.repair(&call(id, "/w/a.txt", "pending")), None);
        }
        assert_eq!(reads.attempted("/w/a.txt", false), None, "refused: the first's answer");
        assert_eq!(reads.attempted("/w/a.txt", true), Some("c2".into()));
        assert_eq!(reads.repair(&update("c1", "failed")), None, "a refused read fails");
        assert_eq!(status(reads.repair(&update("c2", "failed"))), Some("completed".into()));
        // A request can come before its call: its outcome waits for it.
        assert_eq!(reads.attempted("/w/b.txt", true), None);
        assert_eq!(status(reads.repair(&call("c3", "/w/b.txt", "in_progress"))), Some("completed".into()));
        // A new prompt settles what came before.
        reads.reset();
        assert_eq!(reads.repair(&update("c3", "failed")), None);
        // A path from the call's input, and calls that read nothing.
        let input = json!({"sessionUpdate": "tool_call", "toolCallId": "c4", "title": "Run client_view_file?", "status": "pending", "rawInput": {"absolute_path": "/w/c.txt"}});
        assert_eq!(reads.repair(&input), None);
        assert_eq!(reads.attempted("/w/c.txt", true), Some("c4".into()));
        assert_eq!(reads.repair(&json!({"sessionUpdate": "tool_call", "toolCallId": "c5", "title": "Run view_file", "status": "failed", "locations": [{"path": "/w/c.txt"}]})), None);
    }
}
