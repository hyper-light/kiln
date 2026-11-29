use serde_json::json;

use super::*;

const SECOND: i64 = 1_000;
const MINUTE: i64 = 60_000;

/// A turn and its clock, with agy's records as they'd be read.
struct Sim {
    turn: Turn,
    now: i64,
    /// What agy's records say at each look.
    at_work: Vec<String>,
    pending: bool,
    acts: Vec<Act>,
}

/// agy's usage update at a reply's end.
fn usage() -> Value {
    json!({"sessionUpdate": "usage_update", "used": 10, "size": 100})
}

fn says(text: &str) -> Value {
    json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}})
}

/// A `run_command` call as agy reports it (apps/server/src/orchestration-v2/Adapters/AntigravityAdapterV2.test.ts).
fn command(input: Value, status: &str) -> Value {
    json!({"sessionUpdate": "tool_call", "toolCallId": "call_fetch", "kind": "execute", "title": "node fetch.mjs", "status": status, "rawInput": input})
}

fn end_of(id: &str, status: &str) -> Value {
    json!({"sessionUpdate": "tool_call_update", "toolCallId": id, "status": status, "rawOutput": {"output": "Command exited with code 0.", "exit_code": 0}})
}

impl Sim {
    fn new(reads: bool) -> Sim {
        let mut turn = Turn::default();
        turn.set_reads(reads);
        Sim { turn, now: 1_000_000, at_work: Vec::new(), pending: false, acts: Vec::new() }
    }

    fn prompt(&mut self) {
        self.turn.prompted(self.now);
    }

    fn take(&mut self, acts: Vec<Act>) {
        for act in acts {
            if let Act::Look { id, calls } = &act {
                let looked = Looked { asked: calls.clone(), at_work: self.at_work.iter().filter(|c| calls.contains(c)).cloned().collect(), pending: self.pending };
                let next = self.turn.looked(*id, &looked, self.now);
                self.take(next);
            } else {
                self.acts.push(act);
            }
        }
    }

    fn send(&mut self, update: &Value) {
        let acts = self.turn.update(update, self.now);
        self.take(acts);
    }

    /// The prompt is answered `end_turn`.
    fn settle(&mut self) {
        self.turn.answered_prompt();
        let calls = self.turn.calls();
        let looked = self.turn.reads.then(|| Looked { at_work: self.at_work.iter().filter(|c| calls.contains(c)).cloned().collect(), asked: calls, pending: self.pending });
        let acts = self.turn.settled(Ended::Completed, looked.as_ref(), self.now);
        self.take(acts);
    }

    /// Time passes, each thing due done at its time.
    fn pass(&mut self, ms: i64) {
        let until = self.now + ms;
        while let Some(due) = self.turn.due().filter(|d| *d <= until) {
            self.now = self.now.max(due);
            let acts = self.turn.tick(self.now);
            self.take(acts);
        }
        self.now = until;
    }

    fn ended(&self) -> bool {
        self.acts.contains(&Act::End(Ended::Completed))
    }

    /// How long the turn waits before it ends, by what's set now.
    fn set(&self) -> Option<i64> {
        self.turn.finalize.map(|f| f.at - self.now)
    }
}

#[test]
fn agy_t3code_a39_a_turn_with_nothing_running_ends_with_its_prompt() {
    let mut s = Sim::new(true);
    s.prompt();
    s.send(&says("FIXTURE_OK"));
    s.send(&usage());
    s.settle();
    assert_eq!(s.acts, [Act::End(Ended::Completed)]);
    assert!(!s.turn.is_open() && s.turn.due().is_none());
}

#[test]
fn agy_t3code_a39_a_finished_daemon_wakes_agy_into_one_turn_with_no_prompt() {
    // AntigravityAdapterV2.test.ts:1253-1320.
    let mut s = Sim::new(false);
    s.prompt();
    s.send(&command(json!({"IsDaemon": true, "WaitMsBeforeAsync": 500}), "in_progress"));
    s.send(&says("Started."));
    s.send(&usage());
    s.settle();
    assert_eq!(s.acts, [Act::End(Ended::Completed)], "a daemon doesn't hold the turn");
    s.acts.clear();
    s.send(&end_of("call_fetch", "completed"));
    assert_eq!(s.acts, [Act::Wake], "its end wakes agy");
    // agy asks before it goes on, and takes 10 s to answer the finished command.
    let acts = s.turn.asked("permission-1", true, s.now);
    s.take(acts);
    s.pass(10 * MINUTE);
    assert!(s.turn.is_held() && s.set().is_none(), "it waits for the answer");
    s.turn.answered("permission-1", s.now);
    assert_eq!(s.set(), Some(2 * MINUTE), "agy owes a reply");
    s.pass(10 * SECOND);
    s.send(&json!({"sessionUpdate": "tool_call", "toolCallId": "call_analyze", "kind": "execute", "title": "node analyze.mjs", "status": "completed"}));
    s.send(&says("Here is the chart."));
    s.pass(10 * SECOND);
    s.send(&usage());
    assert_eq!(s.set(), Some(3 * SECOND));
    s.pass(3 * SECOND);
    assert_eq!(s.acts, [Act::Wake, Act::End(Ended::Completed)], "one wake is one turn");
}

#[test]
fn agy_t3code_a39_a_command_agy_awaits_holds_its_turn_while_it_reports() {
    // AntigravityAdapterV2.test.ts:1324-1360: progress keeps it past 30 minutes, which count silence alone.
    let mut s = Sim::new(false);
    s.prompt();
    s.send(&command(json!({"WaitMsBeforeAsync": 10000}), "in_progress"));
    s.settle();
    for _ in 0..3 {
        s.pass(10 * MINUTE);
        s.send(&json!({"sessionUpdate": "tool_call_update", "toolCallId": "call_fetch", "status": "in_progress", "rawOutput": {"output": "fetched 10 pages"}}));
    }
    s.pass(10 * MINUTE);
    s.send(&end_of("call_fetch", "completed"));
    s.pass(10 * SECOND);
    s.send(&says("Here is the chart."));
    s.send(&usage());
    assert!(!s.ended());
    s.pass(3 * SECOND);
    assert_eq!(s.acts, [Act::End(Ended::Completed)], "with no wake: the turn was open");
}

#[test]
fn agy_t3code_a39_a_silent_command_holds_its_turn_30_minutes() {
    // AntigravityAdapterV2.test.ts:1364-1394.
    let mut s = Sim::new(false);
    s.prompt();
    s.send(&command(json!({"WaitMsBeforeAsync": 10000}), "in_progress"));
    s.settle();
    s.pass(20 * MINUTE);
    assert!(!s.ended());
    s.pass(11 * MINUTE);
    assert_eq!(s.acts, [Act::End(Ended::Completed)]);
}

#[test]
fn agy_t3code_a39_a_scheduled_wake_holds_its_turn_with_no_limit() {
    // AntigravityAdapterV2.test.ts:1396-1433.
    let mut s = Sim::new(false);
    s.prompt();
    s.send(&json!({"sessionUpdate": "tool_call", "toolCallId": "call_schedule", "kind": "other", "title": "Run schedule", "status": "in_progress", "rawInput": {"DurationSeconds": 3600, "Prompt": "Continue the task"}}));
    s.settle();
    s.pass(61 * MINUTE);
    assert!(s.turn.is_held());
    s.send(&json!({"sessionUpdate": "tool_call_update", "toolCallId": "call_schedule", "status": "completed"}));
    s.send(&says("Picked the task back up."));
    s.send(&usage());
    s.pass(3 * SECOND);
    assert_eq!(s.acts, [Act::End(Ended::Completed)]);
}

#[test]
fn agy_t3code_a39_an_unanswered_question_holds_its_turn_past_a_silent_commands_limit() {
    // AntigravityAdapterV2.test.ts:1435-1469.
    let mut s = Sim::new(false);
    s.prompt();
    s.send(&command(json!({"WaitMsBeforeAsync": 10000}), "in_progress"));
    s.settle();
    let acts = s.turn.asked("question-1", true, s.now);
    s.take(acts);
    s.pass(31 * MINUTE);
    assert!(s.turn.is_held());
    s.turn.answered("question-1", s.now);
    s.send(&end_of("call_fetch", "completed"));
    s.send(&says("Here is the chart."));
    s.send(&usage());
    s.pass(3 * SECOND);
    assert_eq!(s.acts, [Act::End(Ended::Completed)]);
}

#[test]
fn agy_t3code_a39_two_commands_ending_together_wake_agy_once_or_twice() {
    // AntigravityAdapterV2.test.ts:1474-1694: the second's wake is queued as the first's reply ends.
    for (batched, stalls) in [(false, false), (true, false), (false, true)] {
        let mut s = Sim::new(true);
        s.prompt();
        for (id, line) in [("call_gates", "bin/gates back"), ("call_tests", "bin/session test")] {
            s.send(&json!({"sessionUpdate": "tool_call", "toolCallId": id, "kind": "execute", "title": line, "status": "in_progress", "rawInput": {"CommandLine": line, "WaitMsBeforeAsync": 10000}}));
        }
        s.settle();
        s.pending = true;
        s.send(&end_of("call_gates", "completed"));
        assert_eq!(s.set(), None, "the second still holds it");
        s.pass(500);
        s.send(&end_of("call_tests", "completed"));
        assert_eq!(s.set(), Some(2 * MINUTE));
        s.pass(8 * SECOND);
        s.send(&says(if batched { "gates and tests both passed." } else { "gates passed; waiting for tests." }));
        assert_eq!(s.set(), Some(2 * MINUTE));
        s.pending = !batched;
        s.send(&usage());
        assert_eq!(s.set(), Some(3 * SECOND));
        s.pass(3 * SECOND);
        if batched {
            assert!(s.ended(), "both were in one reply");
            continue;
        }
        assert_eq!(s.set(), Some(2 * MINUTE), "the second's wake is queued");
        if stalls {
            s.pass(2 * MINUTE);
            assert!(s.ended(), "a wake that never comes ends in 2 minutes");
            continue;
        }
        s.pass(6 * SECOND);
        s.send(&says("All 34 tests passed."));
        assert_eq!(s.set(), Some(2 * MINUTE));
        s.pending = false;
        s.send(&usage());
        assert_eq!(s.set(), Some(3 * SECOND));
        s.pass(3 * SECOND);
        assert_eq!(s.acts, [Act::End(Ended::Completed)]);
    }
}

#[test]
fn agy_t3code_a39_a_command_that_ended_before_its_prompt_leaves_its_wake_queued() {
    // AntigravityAdapterV2.test.ts:1699-1773.
    let mut s = Sim::new(true);
    s.prompt();
    let mix = json!({"CommandLine": "python3 voice.py mix", "WaitMsBeforeAsync": 10000});
    s.send(&json!({"sessionUpdate": "tool_call", "toolCallId": "call_mix", "kind": "execute", "title": "python3 voice.py mix", "status": "in_progress", "rawInput": mix}));
    s.send(&end_of("call_mix", "completed"));
    s.pending = true;
    s.settle();
    assert_eq!(s.set(), Some(2 * MINUTE));
    s.pass(9 * SECOND);
    s.send(&says("Mix finished."));
    assert_eq!(s.set(), Some(2 * MINUTE));
    s.pending = false;
    s.send(&usage());
    assert_eq!(s.set(), Some(3 * SECOND));
    s.pass(3 * SECOND);
    assert_eq!(s.acts, [Act::End(Ended::Completed)]);
}

#[test]
fn agy_t3code_a37_a_steer_carries_the_turn_on_and_leaves_its_work_running() {
    // AntigravityAdapterV2.test.ts:1796-1875: the steered prompt is answered, and the turn goes on under the steer.
    let mut s = Sim::new(true);
    s.prompt();
    s.send(&command(json!({}), "in_progress"));
    s.send(&json!({"sessionUpdate": "tool_call", "toolCallId": "call_artist", "kind": "other", "title": "Run invoke_subagent", "status": "completed", "rawInput": {"Role": "Artist", "Prompt": "Paint the scooter"}}));
    s.prompt();
    s.pass(10 * SECOND);
    assert!(s.acts.is_empty(), "the first prompt's answer ends nothing");
    s.send(&end_of("call_fetch", "completed"));
    s.send(&says("Switching to opus subagents."));
    s.send(&usage());
    s.settle();
    assert_eq!(s.acts, [Act::End(Ended::Completed)], "no record proves the child at work");
}

#[test]
fn agy_t3code_a37_a_wake_takes_a_steer_whose_silence_still_counts() {
    // AntigravityAdapterV2.test.ts:1878-1942.
    let mut s = Sim::new(false);
    s.prompt();
    s.send(&command(json!({"IsDaemon": true, "WaitMsBeforeAsync": 500}), "in_progress"));
    s.settle();
    s.send(&end_of("call_fetch", "completed"));
    let build = json!({"sessionUpdate": "tool_call", "toolCallId": "call_build", "kind": "execute", "title": "vp run build", "status": "in_progress"});
    s.send(&build);
    assert!(s.turn.is_held());
    s.prompt();
    assert!(s.turn.is_open() && !s.turn.is_held(), "the steer carries the wake on");
    s.send(&end_of("call_build", "completed"));
    s.pass(16 * MINUTE);
    assert_eq!(s.acts.last(), Some(&Act::Retire), "a silent steer still hits the inactivity limit");
}

#[test]
fn agy_t3code_a67_a_subagent_holds_the_turn_until_it_reports() {
    // AntigravityAdapterV2.test.ts:2013-2071: `during` is a report that came while the prompt ran.
    for during in [false, true] {
        let mut s = Sim::new(true);
        s.prompt();
        s.send(&json!({"sessionUpdate": "tool_call", "toolCallId": "call_research", "kind": "other", "title": "Run invoke_subagent", "status": "completed", "rawInput": {"Role": "Researcher", "Prompt": "Find it"}}));
        s.send(&says("Started a researcher."));
        s.send(&usage());
        s.at_work = if during { Vec::new() } else { vec!["call_research".into()] };
        s.settle();
        if during {
            assert_eq!(s.acts, [Act::End(Ended::Completed)]);
            continue;
        }
        s.pass(10 * MINUTE);
        assert!(s.turn.is_held(), "it works, and reports nothing to kiln");
        s.at_work.clear();
        s.send(&says("The researcher found it."));
        assert!(s.set().is_none(), "kiln reads its records at the reply's end");
        s.send(&usage());
        assert_eq!(s.set(), Some(3 * SECOND));
        s.pass(3 * SECOND);
        assert_eq!(s.acts, [Act::End(Ended::Completed)]);
    }
}

#[test]
fn agy_t3code_a67_a_turn_held_by_a_subagent_takes_a_steer() {
    // AntigravityAdapterV2.test.ts:1944-2009.
    let mut s = Sim::new(true);
    s.prompt();
    s.send(&json!({"sessionUpdate": "tool_call", "toolCallId": "call_research", "kind": "other", "title": "Run invoke_subagent", "status": "completed", "rawInput": {"Role": "Researcher", "Prompt": "Find it"}}));
    s.at_work = vec!["call_research".into()];
    s.settle();
    s.pass(10 * MINUTE);
    s.prompt();
    assert!(s.turn.is_open() && !s.turn.is_held());
    s.at_work.clear();
    s.send(&says("I'll have the footnotes checked too."));
    s.send(&usage());
    s.settle();
    assert_eq!(s.acts, [Act::End(Ended::Completed)]);
}

#[test]
fn agy_t3code_a67_with_no_records_a_subagent_holds_nothing() {
    // AntigravityAdapterV2.test.ts:2073-2102: nothing proves a child at work, so none holds a turn open; and where
    // kiln can't read agy's records (no profile), none does either (ADAPTER:4363-4368).
    for reads in [true, false] {
        let mut s = Sim::new(reads);
        s.prompt();
        s.settle();
        s.acts.clear();
        s.send(&json!({"sessionUpdate": "tool_call", "toolCallId": "call_follow_up", "kind": "other", "title": "Run invoke_subagent", "status": "completed", "rawInput": {"TypeName": "research", "Role": "Checker", "Prompt": "Check it"}}));
        s.send(&says("Started a checker."));
        s.send(&usage());
        s.pass(3 * SECOND);
        assert_eq!(s.acts, [Act::Wake, Act::End(Ended::Completed)], "{reads}");
    }
}

#[test]
fn agy_t3code_a67_a_subagent_call_by_its_title_and_its_failure() {
    // ADAPT:113-137; PROTO:549-572.
    let holds = |call: Value| {
        let mut s = Sim::new(true);
        s.prompt();
        s.at_work = vec!["c".into()];
        s.send(&call);
        s.settle();
        s.turn.is_held()
    };
    let call = |title: &str, kind: Option<&str>, status: &str| {
        let mut c = json!({"sessionUpdate": "tool_call", "toolCallId": "c", "title": title, "status": status});
        if let (Some(kind), Some(o)) = (kind, c.as_object_mut()) {
            o.insert("kind".into(), json!(kind));
        }
        c
    };
    for title in SUBAGENTS {
        assert!(holds(call(title, None, "completed")) && holds(call(title, Some("other"), "in_progress")), "{title}");
    }
    assert!(!holds(call("Run invoke_subagent", Some("execute"), "completed")) && !holds(call("Run other_tool", None, "completed")));
    assert!(!holds(call("Run invoke_subagent", None, "failed")), "a failed launch");
    let mut mcp = call("Run invoke_subagent", None, "completed");
    if let Some(o) = mcp.as_object_mut() {
        o.insert("_meta".into(), json!({"is_mcp_tool_call": true}));
    }
    assert!(!holds(mcp), "an MCP tool of that name");
}

#[test]
fn agy_t3code_a39_the_calls_that_outlive_their_prompt() {
    // apps/server/src/provider/acp/AntigravityProtocol.test.ts:27-58.
    let outlives = |updates: &[Value]| {
        let mut turn = Turn::default();
        turn.prompted(0);
        for u in updates {
            turn.update(u, 0);
        }
        turn.holds(false)
    };
    let call = |title: &str, kind: &str, input: Value| json!({"sessionUpdate": "tool_call", "toolCallId": "t", "title": title, "kind": kind, "status": "in_progress", "rawInput": input});
    assert!(outlives(&[call("sleep 30", "execute", json!({"CommandLine": "sleep 30"}))]));
    assert!(!outlives(&[call("npm run dev", "execute", json!({"CommandLine": "npm run dev", "IsDaemon": true}))]), "a daemon");
    assert!(outlives(&[call("sleep 30", "execute", json!({"IsDaemon": "true"}))]), "only `true` makes a daemon");
    assert!(outlives(&[call("Run schedule", "other", json!({}))]) && outlives(&[call("Running schedule", "other", json!({}))]));
    assert!(!outlives(&[call("Run read_file", "read", json!({}))]) && !outlives(&[call("Run schedule", "read", json!({}))]), "upstream titles a read itself");
    // A call that never started, or ended, holds nothing.
    let status = |s: &str| json!({"sessionUpdate": "tool_call", "toolCallId": "t", "title": "x", "kind": "execute", "status": s, "rawInput": {"CommandLine": "x"}});
    assert!(!outlives(&[status("pending")]) && !outlives(&[status("completed")]) && !outlives(&[status("cancelled")]) && outlives(&[status("in_progress")]));
    // What an update leaves out stays, an empty input keeps the last one, and null takes it away.
    let update = |patch: Value| {
        let mut u = json!({"sessionUpdate": "tool_call_update", "toolCallId": "t"});
        if let (Some(u), Some(p)) = (u.as_object_mut(), patch.as_object()) {
            u.extend(p.clone());
        }
        u
    };
    let daemon = call("npm run dev", "execute", json!({"IsDaemon": true}));
    assert!(!outlives(&[daemon.clone(), update(json!({"rawInput": {}}))]), "an empty input resent");
    assert!(outlives(&[daemon.clone(), update(json!({"rawInput": null}))]));
    assert!(outlives(&[daemon, update(json!({"rawInput": {"CommandLine": "x"}}))]), "a new input replaces the last");
    // A command with no kind is one all the same, and a call with no status runs.
    assert!(outlives(&[update(json!({"rawInput": {"CommandLine": "x"}}))]));
    assert!(outlives(&[update(json!({"rawOutput": {"commandLine": "x"}}))]));
    assert!(!outlives(&[update(json!({"rawInput": {"CommandLine": "x", "exitCode": "0"}}))]), "fields that aren't agy's aren't read");
    assert!(outlives(&[call("x", "execute", json!({"CommandLine": "x"})), update(json!({"status": null, "kind": null}))]), "cleared, its command makes it one again");
}

#[test]
fn agy_t3code_a39_a_reply_ends_with_its_usage_update() {
    // ADAPTER:5826-5844, 8867-8897.
    let mut s = Sim::new(false);
    s.prompt();
    s.send(&command(json!({}), "in_progress"));
    s.settle();
    s.send(&end_of("call_fetch", "completed"));
    assert_eq!(s.set(), Some(2 * MINUTE), "agy owes a reply to its command's end");
    s.pass(MINUTE);
    s.send(&says("Still"));
    assert_eq!(s.set(), Some(2 * MINUTE), "each piece of it waits anew");
    s.send(&json!({"sessionUpdate": "session_info_update", "title": "t"}));
    assert_eq!(s.set(), Some(2 * MINUTE));
    s.send(&usage());
    assert_eq!(s.set(), Some(3 * SECOND));
    s.pass(SECOND);
    s.send(&json!({"sessionUpdate": "session_info_update", "title": "t"}));
    assert_eq!(s.set(), Some(2 * SECOND), "which its title's update doesn't");
    s.send(&says(" more"));
    s.pass(2 * MINUTE);
    assert_eq!(s.acts, [Act::End(Ended::Completed)], "a reply that never ends waits 2 minutes");
}

#[test]
fn agy_t3code_a39_a_turn_agy_cancels_is_held_like_one_it_completes_but_for_a_queued_reply() {
    // ADAPTER:9426-9473.
    let mut turn = Turn::default();
    turn.set_reads(true);
    turn.prompted(0);
    let looked = Looked { pending: true, ..Looked::default() };
    assert_eq!(turn.settled(Ended::Cancelled, Some(&looked), 0), [Act::End(Ended::Cancelled)]);
    turn.prompted(0);
    turn.update(&command(json!({}), "in_progress"), 0);
    assert!(turn.settled(Ended::Cancelled, Some(&looked), 0).is_empty() && turn.is_held());
    turn.update(&end_of("call_fetch", "completed"), 0);
    turn.update(&usage(), 0);
    assert_eq!(turn.tick(3 * SECOND), [Act::Look { id: 1, calls: Vec::new() }]);
    assert_eq!(turn.looked(1, &Looked::default(), 3 * SECOND), [Act::End(Ended::Cancelled)]);
}

#[test]
fn agy_t3code_a39_a_look_out_of_date_is_passed_over() {
    let mut turn = Turn::default();
    turn.set_reads(true);
    turn.prompted(0);
    turn.update(&command(json!({}), "in_progress"), 0);
    turn.settled(Ended::Completed, Some(&Looked::default()), 0);
    turn.update(&end_of("call_fetch", "completed"), 0);
    turn.update(&usage(), 0);
    let look = Act::Look { id: 1, calls: Vec::new() };
    assert_eq!(turn.tick(3 * SECOND), std::slice::from_ref(&look));
    assert_eq!(turn.look_again(), Some(look), "a session handed over asks again");
    // agy speaks before the answer: the turn isn't over, whatever the records said.
    turn.update(&says("One more thing."), 3 * SECOND);
    assert!(turn.looked(1, &Looked::default(), 3 * SECOND).is_empty() && turn.is_held());
    assert_eq!(turn.look_again(), None);
}

#[test]
fn agy_t3code_a38_after_stop_agys_own_doings_open_no_turn_until_the_next_prompt() {
    // ADAPTER:8616-8631, 5456-5462, 9754.
    let mut s = Sim::new(false);
    s.prompt();
    s.turn.stop();
    s.turn.close();
    s.send(&says("One more thing."));
    assert!(s.acts.is_empty() && !s.turn.is_open() && s.turn.is_stopped());
    let acts = s.turn.asked("p", true, s.now);
    assert!(acts.is_empty(), "nor does a question, which is cancelled");
    s.turn.answered("p", s.now);
    s.prompt();
    assert!(s.turn.is_open() && !s.turn.is_stopped());
    s.settle();
    s.acts.clear();
    s.send(&says("And now it may."));
    assert_eq!(s.acts, [Act::Wake]);
}

#[test]
fn agy_t3code_a39_what_wakes_a_closed_turn() {
    // ADAPTER:1829-1869.
    let wakes = |updates: &[Value]| {
        let mut turn = Turn::default();
        updates.iter().flat_map(|u| turn.update(u, 0)).any(|a| a == Act::Wake)
    };
    let image = json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "image", "data": "", "mimeType": "image/png"}});
    assert!(wakes(&[says("Hello")]) && wakes(&[image]) && wakes(&[end_of("t", "completed")]) && wakes(&[end_of("t", "failed")]));
    assert!(!wakes(&[says("")]) && !wakes(&[says(" \n")]) && !wakes(&[usage()]) && !wakes(&[end_of("t", "in_progress")]));
    let thought = json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "Hm."}});
    assert!(!wakes(std::slice::from_ref(&thought)), "a thought alone doesn't");
    // What came before the wake is in its turn: a command that runs on holds it.
    let mut s = Sim::new(false);
    s.send(&thought);
    s.send(&command(json!({}), "in_progress"));
    s.send(&says("It runs."));
    s.send(&usage());
    s.pass(10 * MINUTE);
    assert!(s.turn.is_held());
}

#[test]
fn agy_t3code_a41_a_silent_prompt_is_ended_at_15_minutes() {
    // ADAPT:300-301; ADAPTER:8951-9047.
    let mut s = Sim::new(false);
    s.prompt();
    s.pass(15 * MINUTE - 1);
    assert!(s.acts.is_empty());
    s.pass(1);
    assert_eq!(s.acts, [Act::Retire]);
    // Each kind of activity starts it over; what a session says of itself doesn't.
    for kind in ACTIVITY {
        let mut s = Sim::new(false);
        s.prompt();
        s.pass(14 * MINUTE);
        s.send(&json!({"sessionUpdate": kind}));
        s.pass(14 * MINUTE);
        assert!(s.acts.is_empty(), "{kind}");
        s.pass(MINUTE);
        assert_eq!(s.acts, [Act::Retire], "{kind}");
    }
    let mut s = Sim::new(false);
    s.prompt();
    s.pass(14 * MINUTE);
    s.send(&usage());
    s.send(&json!({"sessionUpdate": "available_commands_update", "availableCommands": []}));
    s.pass(MINUTE);
    assert_eq!(s.acts, [Act::Retire]);
}

#[test]
fn agy_t3code_a41_the_clock_waits_for_kiln_for_tools_and_for_subagents() {
    // ADAPTER:8932-8945: what it waited for over, it counts 15 minutes from then.
    let waits = |begin: &dyn Fn(&mut Sim), end: &dyn Fn(&mut Sim)| {
        let mut s = Sim::new(false);
        s.prompt();
        begin(&mut s);
        s.pass(40 * MINUTE);
        assert!(s.acts.is_empty());
        end(&mut s);
        s.pass(14 * MINUTE);
        assert!(s.acts.is_empty());
        s.pass(2 * MINUTE);
        assert_eq!(s.acts, [Act::Retire]);
    };
    let file = |s: &mut Sim| assert!(s.turn.asked("read-1", false, s.now).is_empty());
    waits(&file, &|s| s.turn.answered("read-1", s.now));
    let ask = |s: &mut Sim| assert!(s.turn.asked("ask-1", true, s.now).is_empty());
    waits(&ask, &|s| s.turn.answered("ask-1", s.now));
    for status in ["pending", "in_progress"] {
        let tool = |s: &mut Sim| s.send(&json!({"sessionUpdate": "tool_call", "toolCallId": "t", "kind": "read", "title": "x", "status": status}));
        waits(&tool, &|s| s.send(&json!({"sessionUpdate": "tool_call_update", "toolCallId": "t", "status": "completed"})));
    }
    // A subagent's call counts while it works, its records unread.
    let mut s = Sim::new(false);
    s.prompt();
    s.send(&json!({"sessionUpdate": "tool_call", "toolCallId": "c", "title": "Run invoke_subagent", "status": "completed"}));
    s.pass(40 * MINUTE);
    assert!(s.acts.is_empty());
}

#[test]
fn agy_t3code_a41_a_host_that_slept_starts_the_clock_over() {
    // ADAPTER:9028-9040: a 60 s slice that overran by more than 10 s.
    let mut turn = Turn::default();
    turn.prompted(0);
    assert!(turn.tick(14 * MINUTE).is_empty(), "the host slept through the first slices");
    assert!(turn.tick(15 * MINUTE).is_empty());
    let mut now = 15 * MINUTE;
    let mut retired = None;
    while retired.is_none() && now < 40 * MINUTE {
        now += MINUTE;
        retired = turn.tick(now).contains(&Act::Retire).then_some(now);
    }
    assert_eq!(retired, Some(29 * MINUTE), "15 minutes from the wake");
    // One that ran late by up to 10 s didn't sleep.
    let mut turn = Turn::default();
    turn.prompted(0);
    let mut now = 0;
    let mut retired = None;
    while retired.is_none() && now < 40 * MINUTE {
        now += MINUTE + 10 * SECOND;
        retired = turn.tick(now).contains(&Act::Retire).then_some(now);
    }
    assert_eq!(retired.map(|r| r / MINUTE), Some(15));
}

#[test]
fn agy_t3code_a41_an_answered_prompt_isnt_silent() {
    let mut s = Sim::new(false);
    s.prompt();
    s.send(&command(json!({}), "in_progress"));
    s.settle();
    s.pass(29 * MINUTE);
    assert!(s.acts.is_empty(), "a held turn has no prompt to be silent");
}

#[test]
fn agy_t3code_a39_a_turns_state_survives_a_hand_over() {
    let mut s = Sim::new(true);
    s.prompt();
    s.send(&command(json!({}), "in_progress"));
    s.settle();
    let kept = serde_json::to_string(&s.turn).ok().and_then(|t| serde_json::from_str::<Turn>(&t).ok());
    assert_eq!(kept, Some(s.turn));
}

#[test]
fn agy_t3code_swarm_add_tracks_native_subagents_and_ignores_non_add_or_mcp() {
    // PROTO:783-1049: `swarm` `action == "add"` launches a tracked subagent; `status`/`kill`,
    // `post_message`/`read_board`/`swarm_wait`, and MCP calls do not.
    let mut s = Sim::new(true);
    s.prompt();
    s.send(&json!({"sessionUpdate": "tool_call", "toolCallId": "call_status", "kind": "other", "title": "Run swarm", "status": "completed", "rawInput": {"action": "status"}}));
    s.send(&json!({"sessionUpdate": "tool_call", "toolCallId": "call_mcp", "kind": "other", "title": "Run swarm", "status": "completed", "rawInput": {"action": "add"}, "_meta": {"is_mcp_tool_call": true}}));
    s.send(&json!({"sessionUpdate": "tool_call", "toolCallId": "call_board", "kind": "other", "title": "Run post_message", "status": "completed", "_meta": {"antigravity": {"swarm": {"tool": "post_message", "action": "add"}}}}));
    assert!(s.turn.calls().is_empty(), "non-add, MCP, and board tools launch no subagent");

    // Single worker `swarm` `add` migrates to `swarm:<conversation_id>` once rawOutput arrives.
    s.send(&json!({"sessionUpdate": "tool_call", "toolCallId": "call_add_1", "kind": "other", "title": "Run swarm", "status": "in_progress", "rawInput": {"action": "ADD", "name": "worker"}}));
    assert_eq!(s.turn.calls(), ["call_add_1"]);
    s.send(&json!({"sessionUpdate": "tool_call_update", "toolCallId": "call_add_1", "status": "completed", "rawOutput": {"conversation_id": "worker-conv-1"}}));
    assert_eq!(s.turn.calls(), ["swarm:worker-conv-1"]);

    // `_meta.antigravity.swarm` without legacy title and without single conversation_id stays on toolCallId.
    s.send(&json!({"sessionUpdate": "tool_call", "toolCallId": "call_add_batch", "kind": "other", "title": "Add 2 swarm workers", "status": "completed", "_meta": {"antigravity": {"swarm": {"tool": "swarm", "action": "add"}}}}));
    assert_eq!(s.turn.calls(), ["call_add_batch", "swarm:worker-conv-1"]);

    s.at_work = vec!["swarm:worker-conv-1".into()];
    s.settle();
    assert!(s.turn.is_held(), "swarm worker at work holds turn");
    assert_eq!(s.turn.calls(), ["swarm:worker-conv-1"]);
    s.at_work.clear();
    s.send(&usage());
    s.pass(3 * SECOND);
    assert!(s.ended());
}

#[test]
fn agy_t3code_swarm_partial_meta_and_input_updates_preserve_metadata_and_transition_failures() {
    // (a) `_meta: {}` on follow-up `tool_call_update` preserves `_meta.antigravity.swarm`
    // so `rawOutput.conversation_id` migrates `toolCallId` -> `swarm:w1`.
    let mut s = Sim::new(true);
    s.prompt();
    s.send(&json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "call_swarm_migrate",
        "kind": "other",
        "title": "Add worker",
        "status": "in_progress",
        "_meta": {"antigravity": {"swarm": {"tool": "swarm", "action": "add"}}}
    }));
    assert_eq!(s.turn.calls(), ["call_swarm_migrate"]);
    s.send(&json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "call_swarm_migrate",
        "_meta": {},
        "status": "completed",
        "rawOutput": {"conversation_id": "w1"}
    }));
    assert_eq!(s.turn.calls(), ["swarm:w1"], "partial _meta: {{}} preserves swarm metadata for migration");

    // Partial `rawInput` omitting `action` preserves `swarm_input_action`.
    s.send(&json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "call_swarm_input",
        "kind": "other",
        "title": "Run swarm",
        "status": "in_progress",
        "rawInput": {"action": "add", "name": "worker-2"}
    }));
    assert_eq!(s.turn.calls(), ["call_swarm_input", "swarm:w1"]);
    s.send(&json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "call_swarm_input",
        "rawInput": {"name": "worker-2"},
        "status": "completed",
        "rawOutput": {"conversation_id": "w2"}
    }));
    assert_eq!(s.turn.calls(), ["swarm:w1", "swarm:w2"], "partial rawInput omitting action preserves swarm launch");

    // (b) `_meta: {}` with `status: "failed"` transitions Child to Failed instead of leaking Child::Running.
    let mut f = Sim::new(true);
    f.prompt();
    f.send(&json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "call_swarm_fail",
        "kind": "other",
        "title": "Add worker",
        "status": "in_progress",
        "_meta": {"antigravity": {"swarm": {"tool": "swarm", "action": "add"}}}
    }));
    assert_eq!(f.turn.calls(), ["call_swarm_fail"]);
    f.send(&json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "call_swarm_fail",
        "_meta": {},
        "status": "failed"
    }));
    assert!(f.turn.calls().is_empty(), "failed swarm launch must not leak Child::Running");
    assert_eq!(f.turn.children.get("call_swarm_fail"), Some(&Child::Failed));
    f.at_work = vec!["call_swarm_fail".into()];
    f.settle();
    assert!(f.ended(), "failed child does not hold the turn open");

    // Explicit `null` clears swarm metadata / input action.
    let mut cleared = Sim::new(true);
    cleared.prompt();
    cleared.send(&json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "call_cleared",
        "kind": "other",
        "title": "Add worker",
        "status": "pending",
        "_meta": {"antigravity": {"swarm": {"tool": "swarm", "action": "add"}}}
    }));
    cleared.send(&json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "call_cleared",
        "_meta": null,
        "status": "completed",
        "rawOutput": {"conversation_id": "w3"}
    }));
    assert!(!cleared.turn.children.contains_key("swarm:w3"), "explicit _meta: null clears swarm metadata");
}
