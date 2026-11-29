//! Reach (`docs/reach.md`): an agent, a person or a script on one runner runs commands on another
//! runner — a Linux build from a Mac, a test on the machine with the GPU — over an end-to-end
//! encrypted link the server only relays.

pub mod budget;
pub mod cli;
pub mod copies;
pub mod custody;
pub mod directory;
pub mod e2e;
pub(crate) mod heartbeat;
pub mod history;
pub mod keep;
pub mod keeper;
pub mod local;
pub mod loopback;
/// kiln's MCP for the agents on a runner: `kiln reach mcp` over the runner's reach socket (Unix),
/// and an isolated session's over its lane, in the runner's own process (every platform).
pub mod mcp;
pub mod measure;
pub mod node;
pub(crate) mod owned;
pub mod place;
pub mod quic;
pub mod relay;
pub mod reuse;
pub mod serve;
pub mod speeds;
pub mod sync;
pub mod told;
pub mod topo;
pub mod wire;

/// A program `kiln reach mcp`'s `code_run` runs lasts this long at most. It lives here, not in
/// `mcp` (which only Unix builds have), because every platform's harnesses take Codex's timeout
/// from it ([`codex_tool_timeout_sec`]).
pub(crate) const CODE_WALL_MAX: std::time::Duration = std::time::Duration::from_secs(3600);

/// Codex's `tool_timeout_sec` for kiln's server, on its machine (`mcp::codex_config`) and in a
/// microVM of its own (`harness::isolated::mcp`) alike: its tool calls wait as long as a program may
/// run (Codex otherwise stops waiting after 60 s). Every platform has it: on Windows a harness reaches
/// kiln's MCP only from a microVM, through the agent-control lane (Shards D254).
pub(crate) fn codex_tool_timeout_sec() -> u64 {
    CODE_WALL_MAX.as_secs() + 60
}

/// What a runner asks the server, for itself or one of its agent sessions
/// ([`crate::proto::AgentMsg::ReachAsk`], read by `crate::wire::payload_of`), answered with
/// [`crate::proto::ServerMsg::ReachAnswer`]. A kind the server doesn't know is refused `unknown`,
/// and its asker answered so.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Question {
    /// The runners it may reach, and their identities.
    Directory,
    /// An enrolled session operator requests canonical placement at the original fleet API.
    SessionPlacement { key:String, agents:bool, body:serde_json::Value, expires:i64, proof:String },

    /// kiln's operations and skills, for an agent session's MCP server (`crate::mcp::runner_ask`),
    /// or a person's kiln shell (`terminal`).
    Registry {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        session: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        terminal: String,
    },
    /// One of kiln's operations, run for an agent session or a person's kiln shell.
    Call {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        session: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        terminal: String,
        name: String,
        #[serde(default)]
        input: serde_json::Value,
        /// Signed as the session (docs/ci.md W27-R08), as [`Question::Act`]'s is.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        act: Option<String>,
        /// A task the agent hands on, signed, to the subagents `agents.start` starts (W27-R08).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hand_on: Option<String>,
    },
    /// An act an agent session's runner asks kiln to take before it does it (a run on another
    /// machine): it counts only from the session's holder now (docs/ci.md W27-R08).
    Act {
        #[serde(default)]
        session: String,
        #[serde(default)]
        name: String,
        /// The act signed as the session (a Sigstore bundle, as JSON), over the ask without it
        /// (`crate::custody::act_counts`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        act: Option<String>,
    },
    /// A page an agent session shows in its conversation (`crate::harness::visuals::ask`): what
    /// it asks, kept as it came.
    Page {
        #[serde(default)]
        session: String,
        #[serde(flatten)]
        rest: serde_json::Map<String, serde_json::Value>,
    },
    /// A page an agent session streams live there (`crate::harness::streams::ask`).
    Stream {
        #[serde(default)]
        session: String,
        #[serde(flatten)]
        rest: serde_json::Map<String, serde_json::Value>,
    },
    /// What the runner holds of other runners' trees and let go (docs/reach.md §5.1), answered
    /// with the rules it weighs them with (`crate::reach::copies`). Read with the question, where
    /// its frame is (goal 9, plan 01a1a87b2cec step 3: kept as a JSON tree, it was read again from
    /// that on the hub's shard).
    Keep {
        #[serde(default)]
        report: Option<keep::Report>,
    },
    /// That the runner holds an object of the runners' caches (docs/ci.md W24-R27).
    Holds {
        #[serde(default)]
        repo: String,
        #[serde(default)]
        digest: String,
    },
    /// The runners that hold an object of the runners' caches, connected now.
    Holders {
        #[serde(default)]
        repo: String,
        #[serde(default)]
        digest: String,
    },
    /// A message an agent session's MCP server (`crate::reach::mcp`) couldn't read of what its
    /// agent sent: noted against the session (`crate::wire::unread`, wire `mcp_reach`).
    Unread {
        #[serde(default)]
        session: String,
        what: String,
        code: crate::wire::unread::Code,
        #[serde(default)]
        why: String,
    },
    /// What the runs kept under a run's history key say on each platform, with the person's
    /// `[reach]` policy (docs/reach.md, "Sizes from history"): answered with [`history::Sizes`]
    /// from one rolled-up row per platform. A server from before refuses it `unknown`, which its
    /// asker takes for "nothing known".
    Sizes {
        #[serde(default)]
        repo: String,
        #[serde(default)]
        command: String,
    },
    /// What a reach run used, measured on the runner that asks, to keep under its key; the runner,
    /// its platform and its cores are the server's own record of the connection it came on. Only
    /// the runner's own code says it: its local socket refuses it from an agent (audit H9,
    /// [`history::for_agent`]).
    Measured {
        #[serde(default)]
        repo: String,
        #[serde(default)]
        command: String,
        #[serde(default)]
        ask: kiln_ci::sched::state::Resources,
        #[serde(default)]
        size: Option<Box<kiln_ci::sizes::Size>>,
        #[serde(default)]
        used: Box<kiln_ci::sizes::Usage>,
    },
    /// News of a run an agent session left in the background or detached, from what follows it
    /// (`told`; docs/reach.md §7): kiln tells the agent in its news (`crate::harness::told`).
    /// Asked only of a server that says it takes it (the named feature `crate::proto::feature::TOLD`).
    Told {
        #[serde(default)]
        session: String,
        #[serde(default)]
        news: crate::harness::told::RunNews,
    },
    /// Placement's answer for a run an agent session asked of this runner, as it changes (AUDIT O5,
    /// docs/needs.md E5: queued with its place and expected start, started by its runner's word,
    /// never with why; `news` says it as `RunEvent::{Queued, Started, Never}`): kiln tells the
    /// agent in its news, as kiln's own word (`crate::harness::told::answer`). The asking runner is
    /// the run's owner, so it says it; asked only of a server that takes news (`told`).
    Answer {
        #[serde(default)]
        session: String,
        #[serde(default)]
        news: crate::harness::told::RunNews,
    },
    /// A runner's process that takes reach, as kiln names it (its identity's URI), for a custody
    /// record of what passes between two runners (docs/ci.md W27-R08).
    Custody {
        #[serde(default)]
        runner: String,
    },
    /// A run's ask of its server's run-lease broker, from a runner other than the server's own
    /// (Shards' D242; `crate::secrets::lessor::Remote`): a credential leased, given back or ended
    /// with its run, a sign-in captured or refreshed, answered from the broker as the server's own
    /// runner's runs are (`crate::secrets::lessor::answer`). A server from before refuses it
    /// `unknown`, which its runner takes for its broker unavailable.
    Lessor { ask: crate::secrets::lessor::Ask },
    /// Authoritative lookup of a conversation session's current executing owner, committed epoch,
    /// closed tombstone status, and whether it executes locally on the central server
    /// (`proto::feature::P2P_REDIRECT`). Appended LAST.
    SessionOwner {
        #[serde(default)]
        session: String,
    },
}

/// The MCP servers whose tools are reach's: a runner's own kiln server (`kiln`, `crate::reach::mcp`),
/// and `kiln-reach` (`kiln_reach` as Codex names it) as sessions from before it called it.
fn ours(server: &str) -> bool {
    matches!(server, "kiln" | "kiln-reach" | "kiln_reach")
}

/// How the timeline shows a call of reach's MCP tools: a command on another machine reads as a
/// command, saying where; a program reads as its first line.
pub fn describe(server: &str, tool: &str, input: &serde_json::Value) -> Option<(crate::harness::model::ToolKind, String, Option<String>)> {
    use crate::harness::model::ToolKind;
    if !ours(server) {
        return None;
    }
    let s = |k: &str| input.get(k).and_then(serde_json::Value::as_str).map(str::to_owned).filter(|v| !v.trim().is_empty());
    Some(match tool {
        "code_run" | "code_search" => {
            let program = s("program").unwrap_or_default();
            let first = program.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with("//")).unwrap_or("").chars().take(120).collect::<String>();
            let what = if tool == "code_run" { "kiln program" } else { "kiln operations" };
            (ToolKind::Mcp, if first.is_empty() { what.to_owned() } else { first }, Some(what.to_owned()))
        }
        "run" => {
            let on = s("on").map_or_else(|| "on the best runner".to_owned(), |o| format!("on {o}"));
            let how = if input.get("background").and_then(serde_json::Value::as_bool) == Some(true) { " · in the background" } else { "" };
            (ToolKind::Shell, s("command").unwrap_or_default(), Some(format!("{on}{how}")))
        }
        "runners" => (ToolKind::Search, s("want").map_or_else(|| "Runners".to_owned(), |w| format!("Runners for {w}")), None),
        "output" => (ToolKind::Shell, format!("output of {}", s("id").unwrap_or_default()), None),
        "stop" => (ToolKind::Shell, format!("stop {}", s("id").unwrap_or_default()), None),
        "show_page" => (ToolKind::Mcp, s("title").unwrap_or_else(|| "A page".to_owned()), None),
        "show_live" => (ToolKind::Web, s("title").or_else(|| s("url")).unwrap_or_else(|| "A live page".to_owned()), s("url")),
        "use_live" => {
            let n = input.get("actions").and_then(serde_json::Value::as_array).map_or(0, Vec::len);
            (ToolKind::Web, format!("Used the live page ({n} {})", if n == 1 { "action" } else { "actions" }), None)
        }
        "preview_page" => {
            let what = s("url").or_else(|| s("path")).unwrap_or_else(|| "a page".to_owned());
            let w = input.get("width").and_then(serde_json::Value::as_u64).unwrap_or(390);
            let h = input.get("height").and_then(serde_json::Value::as_u64).unwrap_or(844);
            (ToolKind::Web, format!("Preview {what}"), Some(format!("{w}×{h}")))
        }
        _ => return None,
    })
}

/// For a call of reach's `run`: where it goes, as said (a runner's name or what it must be, empty
/// for the best), so the timeline shows it as a command on another machine from the start.
pub fn remote(server: &str, tool: &str, input: &serde_json::Value) -> Option<String> {
    (ours(server) && tool == "run").then(|| input.get("on").and_then(serde_json::Value::as_str).unwrap_or("").trim().to_owned())
}

/// What a reach tool returned, as the timeline shows a command's result: its output, its exit
/// code, and where it ran. `result` is the tool's answer (its JSON, as text or structured).
pub struct Shown {
    pub output: String,
    pub exit_code: Option<i32>,
    pub runner: Option<String>,
}

pub fn shown(tool_name: &str, result: &serde_json::Value) -> Option<Shown> {
    let tool = tool_name.strip_prefix("mcp__kiln__").or_else(|| tool_name.strip_prefix("mcp__kiln-reach__")).or_else(|| tool_name.strip_prefix("mcp__kiln_reach__"))?;
    // A page shown or previewed: what it said, on one line (its picture is for the agent; the
    // conversation shows the page itself).
    if matches!(tool, "show_page" | "preview_page" | "show_live" | "use_live") {
        let text = match result {
            serde_json::Value::String(s) => s.lines().find(|l| l.starts_with('{')).map(str::to_owned),
            serde_json::Value::Object(o) => o
                .get("content")
                .and_then(serde_json::Value::as_array)
                .and_then(|c| c.iter().find_map(|b| b.get("text").and_then(serde_json::Value::as_str)))
                .map(str::to_owned)
                .or_else(|| o.get("structuredContent").map(serde_json::Value::to_string)),
            _ => None,
        }?;
        let v: serde_json::Value = serde_json::from_str(&text).ok()?;
        return Some(Shown { output: v.to_string(), exit_code: None, runner: None });
    }
    if !matches!(tool, "run" | "output" | "stop") {
        return None;
    }
    // Text holding JSON, MCP content blocks, or the structured answer itself.
    let v = match result {
        serde_json::Value::String(s) => serde_json::from_str(s).ok()?,
        serde_json::Value::Object(o) if o.contains_key("structuredContent") => o.get("structuredContent").cloned()?,
        serde_json::Value::Object(o) if o.contains_key("content") => {
            let text = o.get("content").and_then(serde_json::Value::as_array)?.iter().find_map(|b| b.get("text").and_then(serde_json::Value::as_str))?;
            serde_json::from_str(text).ok()?
        }
        other => other.clone(),
    };
    let mut output = v.get("output").and_then(serde_json::Value::as_str).unwrap_or("").to_owned();
    if let Some(e) = v.get("error").and_then(serde_json::Value::as_str) {
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
        }
        output.push_str(e);
    }
    if v.get("running").and_then(serde_json::Value::as_bool) == Some(true) {
        output.push_str(&format!("\n[still running in the background as {}]", v.get("id").and_then(serde_json::Value::as_str).unwrap_or("?")));
    }
    Some(Shown {
        output,
        exit_code: v.get("exit_code").and_then(serde_json::Value::as_i64).and_then(|c| i32::try_from(c).ok()),
        runner: v.get("runner").and_then(serde_json::Value::as_str).filter(|r| !r.is_empty()).map(str::to_owned),
    })
}

// Two nodes through the relay, over local sockets and bash: Unix.
#[cfg(all(test, unix))]
mod tests;
// Three nodes, an owner killed mid-run, its run adopted (LB03): Unix.
#[cfg(all(test, unix))]
mod handoff_tests;
