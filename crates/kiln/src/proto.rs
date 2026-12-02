//! Agent ⇄ server protocol, carried over hyper-transport lanes (ordered, mutually authenticated
//! QUIC streams). Messages are postcard-encoded: compact, schema'd by Rust types, and decoding a
//! malformed frame is an error, never a panic.
//!
//! Lanes:
//! * [`LANE_CONTROL`] — control messages in both directions (class `Control`, highest priority).
//! * [`LANE_TERM`]    — interactive PTY traffic (class `Control`: keystrokes must not queue behind
//!   bulk logs).
//! * [`LANE_LOGS`]    — job output (class `Bulk`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::metrics::HostSample;
use crate::store::Status;

pub const LANE_CONTROL: u32 = 0;
pub const LANE_TERM: u32 = 1;
pub const LANE_LOGS: u32 = 2;
/// Repo sync's lane (`crate::sync`): a queue of its own, so a burst of sync never sheds a job's or a
/// terminal's frames.
pub const LANE_SYNC: u32 = 3;
/// Reach's lane (`crate::reach`): links between runners, relayed by the server. Interactive class:
/// a remote command's output must not queue behind job logs.
pub const LANE_REACH: u32 = 4;
/// Observe's lane (`crate::observe`): the observe group's messages and writes, a queue of their own
/// so replication never sheds a job's, a terminal's or sync's frames, nor waits behind them.
pub const LANE_OBSERVE: u32 = 5;
/// The conversation feed's lane (`crate::convo::feed`): a runner's store sent to the server's, in
/// bulk frames, never in the way of a job's or a terminal's (lane 5 is observe's).
pub const LANE_CONVO: u32 = 6;
/// Files read on a machine for the people viewing its agent sessions (`crate::harness::files`):
/// what a message mentions, shown in the conversation. Bulk frames of their own, so a video being
/// read never holds up a job's log, a terminal or the conversation feed. The last of a peer's eight.
pub const LANE_FILES: u32 = 7;
/// Pages streamed from a machine (`crate::browser::stream`): their picture and sound up, what their
/// viewers do down. Interactive frames of their own, so a stream never waits behind a log, a file or
/// the feed. Past the first eight lanes: a peer allows sixteen (`crate::net::limits`); only runners
/// announcing [`CAP_STREAM`] open it, and only to a server that asked them to stream.
pub const LANE_STREAM: u32 = 8;
/// Ports of agents' machines opened through the server for people's own devices
/// (`crate::browser::ports`, `crate::harness::opened`): the bytes of each connection both ways.
/// A lane of its own, so a page's files never wait behind a stream's picture or a terminal; only to
/// runners announcing [`CAP_PORTS`].
pub const LANE_PORTS: u32 = 9;
/// A leg's output fenced by the grant it runs under ([`FencedLog`], docs/ci.md W05-R34): bulk
/// frames as [`LANE_LOGS`]' are, on a lane of their own so a server tells them from a [`LogChunk`].
/// Only to a server announcing [`CAP_LEASES`].
pub const LANE_FENCED_LOGS: u32 = 10;

/// A lane's name, as metrics and runner pages say it.
pub fn lane_name(lane: u32) -> &'static str {
    match lane {
        LANE_CONTROL => "control",
        LANE_TERM => "term",
        LANE_LOGS => "logs",
        LANE_SYNC => "sync",
        LANE_REACH => "reach",
        5 => "observe",
        LANE_CONVO => "convo",
        LANE_FILES => "files",
        LANE_STREAM => "stream",
        LANE_PORTS => "ports",
        LANE_FENCED_LOGS => "fenced-logs",
        _ => "other",
    }
}

/// The lane a name says (as [`lane_name`] says it), or its number.
pub fn lane_named(name: &str) -> Option<u32> {
    (0..16).find(|l| lane_name(*l) == name).or_else(|| name.parse().ok())
}

/// Protocol version; bumped on incompatible changes. Agents with another version are refused.
pub const VERSION: u32 = 1;

/// Largest single log chunk an agent sends (fits comfortably inside one lane frame).
pub const LOG_CHUNK: usize = 32 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum AgentMsg {
    Hello(Hello),
    Heartbeat { free_slots: u32, running: Vec<String> },
    Sample(HostSample),
    JobStarted { job: String },
    StepStarted { job: String, idx: u32 },
    StepFinished { job: String, idx: u32, status: Status, exit_code: Option<i32> },
    JobFinished(JobResult),
    JobSample { job: String, rss: u64, cpu_seconds: f64 },
    /// The agent could not take the job (e.g. no slot after a race); server requeues it.
    Reject { job: String, reason: String },
    TermOutput { session: String, #[serde(with = "wire_bytes")] data: Vec<u8> },
    TermExit { session: String, code: Option<i32>, error: Option<String> },
    /// The terminals still running on this machine (sent on every (re)connect, so a restarted
    /// server learns about sessions that outlived it).
    TermList { sessions: Vec<TermInfo> },
    /// Bytes that bring a fresh terminal to the session's current state (answer to TermAttach).
    TermReplay { session: String, #[serde(with = "wire_bytes")] data: Vec<u8> },
    /// The AI coding sessions running on this machine, as a JSON array of
    /// [`crate::aisessions::AiSession`] (JSON, so either side can add fields). Sent when they
    /// change. Appended last: postcard encodes variants by index.
    AiSessions { json: String },
    /// Answer to [`ServerMsg::AiTranscript`]: the messages as JSON, `None` when that session has
    /// no transcript (any more).
    AiTranscript { req: u64, json: Option<String> },
    /// One update of a kiln-native agent session running on this machine (JSON
    /// [`crate::harness::core::Update`]). Appended last: postcard encodes variants by index.
    Harness { session: String, json: String },
    /// The agent sessions this machine runs and the harnesses it offers (JSON
    /// [`crate::harness::host::Inventory`]); sent on every (re)connect, before their snapshots.
    HarnessInventory { json: String },
    /// Answer to [`ServerMsg::AiView`]: the session's normalized view (JSON: events, state,
    /// changes), `None` when there is none. Appended last: postcard encodes variants by index.
    AiView { req: u64, json: Option<String> },
    /// Which runner process of its machine this connection is, sent before [`Hello`]. A machine
    /// runs two while one replaces the other without a restart (the old one keeps its terminals
    /// until they end); runners from before this never send it and count as "legacy".
    /// Appended last: postcard encodes variants by index (an older server skips the frame).
    Instance(InstanceHello),
    /// The build this runner runs (a short hash of its binary) and what it can do ([`CAP_UPGRADE`]:
    /// it takes [`ServerMsg::Upgrade`]). Sent after Hello; runners from before this never send it.
    /// Appended last: postcard encodes variants by index (an older server skips the frame).
    Build { build: String, caps: u32 },
    /// A line of output from an upgrade this runner is doing ([`ServerMsg::Upgrade`]).
    UpgradeLog { job: String, line: String },
    /// That upgrade finished (`ok`), or failed with `error`.
    UpgradeDone { job: String, ok: bool, error: Option<String> },
    /// Answer to [`ServerMsg::HarnessTaskOutput`]: JSON `{data, offset, live, ...}` or `{error}`,
    /// `None` when this machine has no such session. Appended last: postcard encodes variants by
    /// index.
    HarnessTaskOutput { req: u64, json: Option<String> },
    /// Answer to [`ServerMsg::DirList`]: JSON [`crate::dirs::Listing`]. Appended last: postcard
    /// encodes variants by index.
    DirList { req: u64, json: String },
    /// Answer to [`ServerMsg::HarnessHistory`] and [`ServerMsg::HarnessHistoryFor`]: JSON
    /// `[`[`crate::aisessions::PastSession`]`]`, `None` when this machine does not look. Appended
    /// last: postcard encodes variants by index.
    HarnessHistory { req: u64, json: Option<String> },
    /// Repo sync (`crate::sync`, on [`LANE_SYNC`]): `json` a [`crate::sync::wire::Msg`], `raft` the
    /// bytes of the hyper-raft message it carries (empty when none). Only from runners announcing
    /// [`CAP_SYNC`]. Appended last: postcard encodes variants by index.
    Sync { json: String, #[serde(with = "wire_bytes")] raft: Vec<u8> },
    /// This machine's front door (JSON [`crate::frontdoor::Status`]): how its DNS, HTTPS and
    /// `.local` listeners and its certificate are doing, and a CSR when it needs a certificate from
    /// the kiln CA. Sent on every (re)connect and whenever it changes. Appended last: postcard
    /// encodes variants by index.
    FrontDoorStatus { json: String },
    /// CI (docs/ci.md §2.5): one event of a leg this runner runs from an [`ServerMsg::AssignV2`]
    /// (JSON `JobEventV2`: steps starting and finishing, annotations, groups, summaries, outputs,
    /// failure classes). Only from runners announcing [`CAP_CI2`]. Appended last: postcard encodes
    /// variants by index.
    JobEvent { job: String, json: String },
    /// CI: what this runner is (JSON `RunnerFacts`, docs/ci.md W13-R01): OS, architecture, CPUs,
    /// memory, disk, GPUs, executors, tools, declared facts. Sent on connect, every 10 minutes and
    /// when asked ([`ServerMsg::ProbeFacts`]); only from runners announcing [`CAP_FACTS`].
    /// Appended last: postcard encodes variants by index.
    Facts { json: String },
    /// Reach (`crate::reach`, on [`LANE_REACH`]): a frame of a link to runner `to`, for the server
    /// to relay. `data` is the link's ciphertext; `open` on a link's first frame; `close` ends the
    /// link (with why). Only from runners announcing [`CAP_REACH`]. Appended last: postcard
    /// encodes variants by index.
    Reach { to: String, link: String, open: bool, #[serde(with = "wire_bytes")] data: Vec<u8>, close: Option<String> },
    /// Reach: this runner's identity and whether it takes links (JSON
    /// [`crate::reach::relay::Announce`]). Sent on every (re)connect. Appended last: postcard
    /// encodes variants by index.
    ReachHello { json: String },
    /// Reach: a question for the server (JSON `{"op": "directory"}`), answered by
    /// [`ServerMsg::ReachAnswer`]. Appended last: postcard encodes variants by index.
    ReachAsk { req: u64, json: String },
    /// The conversation feed (`crate::convo::feed`, on [`LANE_CONVO`]): `json` a
    /// [`crate::convo::feed::Msg`], `data` a batch's bytes (empty for the rest). Only from runners
    /// announcing [`CAP_CONVO`]. Appended last: postcard encodes variants by index.
    Convo { json: String, #[serde(with = "wire_bytes")] data: Vec<u8> },
    /// Whether this machine takes upgrades from its server (its kiln config's `[updates] accept`):
    /// `false` and the server never upgrades it, whatever its policy there. Sent on every
    /// (re)connect, and when it changes. Appended last: postcard encodes variants by index.
    UpdatePrefs { accept: bool },
    /// This machine's battery (JSON [`crate::os::battery::Battery`]), when it has one: sent when it
    /// changes, and every 10 minutes. A machine on battery sleeps when it runs out, and its runner
    /// with it; the server says so first. Appended last: postcard encodes variants by index.
    Power { json: String },
    /// The answer to a question the server asked by `req` ([`ServerMsg::Diagnose`],
    /// [`ServerMsg::Repair`]): JSON, or `None` when there's nothing to say. Appended last: postcard
    /// encodes variants by index.
    Answer { req: u64, json: Option<String> },
    /// Answer to [`ServerMsg::HarnessFileRead`] (on [`LANE_FILES`]): `json` a
    /// [`crate::harness::files::Answer`] (the file's size, type and dimensions, or why it can't
    /// be read), `data` the bytes asked for. Only from runners announcing [`CAP_FILES`]. Appended
    /// last: postcard encodes variants by index.
    HarnessFileData { req: u64, json: String, #[serde(with = "wire_bytes")] data: Vec<u8> },
    /// A chunk of stream `stream` (on [`LANE_STREAM`]): `crate::browser::stream::frame`'s bytes.
    /// Only from runners announcing [`CAP_STREAM`]. Appended last: postcard encodes variants by
    /// index.
    StreamFrame { stream: String, #[serde(with = "wire_bytes")] data: Vec<u8> },
    /// What stream `stream` says (JSON: opened, navigated, loaded, focus, dialog, closed, error), on
    /// [`LANE_STREAM`]. Appended last: postcard encodes variants by index.
    StreamEvent { stream: String, json: String },
    /// Connection `conn` reached its port, or why not (`error`). On [`LANE_PORTS`].
    PortOpened { conn: u64, error: Option<String> },
    /// Bytes from connection `conn`'s port: at most `crate::browser::ports::WINDOW` the server
    /// hasn't acknowledged ([`ServerMsg::PortAck`]).
    PortData { conn: u64, #[serde(with = "wire_bytes")] data: Vec<u8> },
    /// The runner took `bytes` more of what the server sent connection `conn`.
    PortAck { conn: u64, bytes: u64 },
    /// Connection `conn`'s port ended it (or it failed: `error`).
    PortClose { conn: u64, error: Option<String> },
    /// CI: one of a pool's executors this runner was asked to start is ready, or failed (JSON
    /// `crate::runner::pool::Said`, docs/ci.md W13-R09). Only from runners announcing
    /// [`CAP_POOLS`]. Appended last: postcard encodes variants by index.
    Executor { json: String },
    /// CI: a deployment it was asked to take down ([`ServerMsg::Undeploy`]) is gone, or why it
    /// couldn't be (JSON `kiln_ci::wire::Undeployed`). Appended last: postcard encodes variants
    /// by index.
    Undeployed { json: String },
    /// What this runner can do, in 64 bits ([`AgentMsg::Build`]'s 32 ran out): the first 32 are
    /// `Build`'s, mirrored, and the rest new ([`CAP_WIRE`] on). Sent after `Build`; a runner from
    /// before this never sends it, and an older server skips it. Appended last: postcard encodes
    /// variants by index.
    Caps { caps: u64 },
    /// A frame of the channel between this runner and the server ([`crate::wire::channel`],
    /// docs/wire.md): numbered items carrying messages, their answers, and what each side has
    /// after a reconnect. Only once both sides announced [`CAP_WIRE`]. Appended last: postcard
    /// encodes variants by index.
    Wire(crate::wire::channel::Frame),
    /// The cluster group (docs/p2p.md, P2, on [`LANE_SYNC`]): `json` a
    /// `crate::store::learner::Msg`, `raft` the bytes of the hyper-raft message it carries (empty
    /// when none) from this runner's learner. Only from runners announcing [`CAP_CLUSTER`].
    /// Appended last: postcard encodes variants by index.
    Cluster { json: String, #[serde(with = "wire_bytes")] raft: Vec<u8> },
    /// What this runner's QUIC layer let go before it reached the wire since it started, by lane
    /// and reason (`crate::metrics::NetMetrics`): each supersedes the last. Sent with its samples
    /// once it changed, only to a server announcing [`CAP_NET_DROPS`]. Appended last: postcard
    /// encodes variants by index.
    NetDrops { dropped: Vec<NetDrop> },
    /// Agent session `session`, packed by this runner process for its machine's newer one (a
    /// take-over: [`ServerMsg::HarnessCmd`]'s local move), in pieces as
    /// [`ServerMsg::HarnessPackage`] carries them: the server passes them on to the newer process.
    /// On [`LANE_CONVO`]. Only to a server announcing [`CAP_HANDOVER`]. Appended last: postcard
    /// encodes variants by index.
    HarnessHandOver { session: String, offset: u64, #[serde(with = "wire_bytes")] data: Vec<u8>, done: bool },
    /// This runner process took over agent session `session` from an older one of its machine,
    /// or why it couldn't (`error`): the older one lets go of it, or goes on with it. Only to a
    /// server announcing [`CAP_HANDOVER`]. Appended last: postcard encodes variants by index.
    HarnessAdopted { session: String, error: Option<String> },
    /// CI: what this runner holds warm (JSON `kiln_ci::work::slots::WorkState`, docs/ci.md W24-R11,
    /// R18): each lane's workspaces and how long its legs took here, for placement. Sent once it
    /// changed, and every 10 minutes, each superseding the last; only to a server announcing
    /// [`CAP_WORK`]. Appended last: postcard encodes variants by index.
    WorkState { json: String },
    /// The most agent sessions this machine has at work at once, and where that comes from (JSON
    /// [`crate::harness::limit::Held`]: what a person set from the server, its config's, or kiln's
    /// default). Sent as it's welcomed and whenever it changes, each superseding the last; only to
    /// a server announcing [`CAP_AGENT_LIMIT`]. Appended last: postcard encodes variants by index.
    AgentLimit { json: String },

    /// An identity asked for (JSON [`IdentityAsk`], docs/ci.md W27-R01): a CSR for a key this
    /// runner process made and keeps (for itself, an agent session it holds at an epoch, a leg it
    /// runs); the server answers with [`ServerMsg::Identity`]. Only to a server announcing
    /// [`CAP_IDENTITY`]. Appended last: postcard encodes variants by index.
    Identity { json: String },
    /// Observe (`crate::observe`, on [`LANE_OBSERVE`]): `json` a [`crate::observe::wire::Msg`],
    /// `bytes` what it carries (a raft message's, or a write's entry; empty when none). Only from
    /// runners announcing [`CAP_OBSERVE`]. Appended last, after main's (deployed first): postcard
    /// encodes variants by index.
    Observe { json: String, #[serde(with = "wire_bytes")] bytes: Vec<u8> },
    /// This machine's headroom (JSON [`crate::headroom::Status`], docs/headroom.md): its targets'
    /// latencies, its window, what waits and what is paced. Sent on every (re)connect and when what
    /// it decides changes; only to a server announcing [`CAP_HEADROOM`]. Appended last: postcard
    /// encodes variants by index.
    HeadroomStatus { json: String },
    /// A frame of the server's this runner couldn't read (`crate::wire::unread`): on which wire,
    /// what it was (never what it said), why, how many more before it went untold (`folded`), and
    /// the agent session it was about, when that much of it could be read (`session`). The server
    /// notes it against this runner, and on that session's page too. Only to a server announcing
    /// [`CAP_UNREAD`]. Appended last, after identities', observe's and headroom's (`Identity`, `Observe`,
    /// `HeadroomStatus`): postcard encodes variants by index.
    Unread { wire: crate::wire::unread::Wire, what: String, code: crate::wire::unread::Code, why: String, folded: u64, session: Option<String> },
    /// Reach: a message on link `link` this runner couldn't read, from runner `from` (the link's
    /// other end): what it was (never what it said), a code and why. Its link ended. The server
    /// notes it against `from`, on this runner's page too. Only to a server announcing
    /// [`CAP_UNREAD`]. Appended last: postcard encodes variants by index.
    LinkUnread { from: String, link: String, what: String, code: crate::wire::unread::Code, why: String },
    /// A leg's records, signed as the leg on its runner at its end under the server's delegation of
    /// it (docs/ci.md W27-R05): a JSON array of Sigstore bundles, its results (kiln's statement of
    /// them, `kiln_ci::attest::leg`) and its custody records (a receipt of each thing it received,
    /// then its hand-on of what it made). Sent before its [`AgentMsg::JobFinished`] and again with
    /// it until the server says it's received. Only to a server announcing [`CAP_LEG_SIGNS`].
    /// Appended last, after `Unread` and `LinkUnread`: postcard encodes variants by index.
    LegResults { job: String, bundles: String },
    /// A leg's answer to [`ServerMsg::SignAsLeg`]: the provenance kiln wrote of what it built, signed
    /// as the leg (a Sigstore bundle), or why it isn't (docs/ci.md W27-R06). Appended last: postcard
    /// encodes variants by index.
    LegSignature { job: String, nonce: String, bundle: Option<String>, error: Option<String> },
    /// Custody (docs/ci.md W27-R08, `crate::custody`): a signed custody record or delegation, its
    /// Sigstore bundle as JSON, that this runner process or a session it holds signed, or carried
    /// (a giver's hand-on, from the package it took). Only to a server announcing [`CAP_CUSTODY`].
    /// Appended last: postcard encodes variants by index.
    Custody { json: String },
    /// The machine this runner is ([`crate::os::machine_id`]), said before its `Instance` and
    /// `Hello` on every connection (docs/machines.md, "One record a machine"): a runner whose
    /// certificate carries a name from before is keyed by this id from its Hello on. A job's pod
    /// never says it (it's known by its pod). An older server skips it. Appended last: postcard
    /// encodes variants by index.
    Machine { id: String },
    /// Admission (docs/resilience.md R5, [`CAP_ADMISSION`]): the first thing a runner says on every connection, before
    /// `Machine`, `Instance` and `Hello`. The server admits it, or tells it its turn ([`ServerMsg::Later`]) and lets go
    /// of what its connection sends until it closes. An older server skips it. Appended last: postcard encodes variants
    /// by index.
    Admit,
    /// Admission: what this runner sends on its `Welcome` (what it held, its jobs' events and results, its terminals, its
    /// sessions' inventory and first updates) is out, after it: its admission ends. Only to a server announcing
    /// [`CAP_ADMISSION`]. Appended last: postcard encodes variants by index.
    Settled,
    /// CI (docs/ci.md W05-R34): the grants this runner holds (each leg it runs or whose result the
    /// server hasn't said it has), renewed for a lease from when the server takes this, which
    /// answers [`ServerMsg::Renewed`] under `seq`. A lease runner's heartbeat, three times a lease
    /// and at most every 10 s, and sent as the server welcomes it; only to a server announcing
    /// [`CAP_LEASES`]. Appended last: postcard encodes variants by index.
    Renew { seq: u64, held: Vec<Grant> },
    /// CI: [`AgentMsg::Reject`] naming the grant it refuses (W05-R34): one refused before that
    /// leg's grant now refuses nothing. Only to a server announcing [`CAP_LEASES`]. Appended last:
    /// postcard encodes variants by index.
    Refused { grant: Grant, reason: String },
    /// CI: what this runner sends about a leg it holds a grant for (its steps and events, its
    /// result), fenced by that grant (W05-R34): what a grant that isn't the leg's now sends is
    /// told from what its grant sends. Only to a server announcing [`CAP_LEASES`]. Appended last:
    /// postcard encodes variants by index.
    Fenced { grant: Grant, msg: Box<AgentMsg> },
    /// The features this runner speaks, by name ([`feature`], docs/wire.md, "Named features"):
    /// sent once a server's [`ServerMsg::Caps`] says [`CAP_FEATURES`], and again whenever they
    /// change; each supersedes the last. From [`CAP_FEATURES`] on, a new capability is a name
    /// here, not a bit. Only to a server announcing [`CAP_FEATURES`]. Appended last, after
    /// needs-engine's `Fenced`: postcard encodes variants by index.
    Features { names: Vec<String> },
    /// What this runner's admission holds, as a hint for the server's offers view (docs/needs.md
    /// E5; JSON `crate::offers::Hint`, lb/offers-ui): its budget and room, its line by class, its
    /// quotes, and its own runs that wait. Sent only when a decision-relevant value changes, never
    /// per sample; only to a server that named [`feature::OFFERS`]. Appended last: postcard encodes
    /// variants by index.
    Offers { json: String },
    /// What placement says of an agent session's start that the server asked this runner to own
    /// ([`ServerMsg::Place`] `req`; JSON `crate::reach::place::SessionWord`), as it changes: its
    /// answer (queued, never), `go` (its runner and claim), or `fallback`. Appended last, after
    /// `Offers`: postcard encodes variants by index.
    Placed { req: u64, json: String },
    /// Installed skills on this machine (JSON, `crate::skills::heard`): the files it wants
    /// (`want`, by SHA-256), each package's state here (`states`), or the files of a folder it was
    /// asked to read (`read`, its `req`; their bytes as [`AgentMsg::SkillFile`]). Only to a server
    /// that named [`feature::SKILLS`]. Appended last, after `Placed`: postcard encodes variants by
    /// index.
    Skills { json: String },
    /// A piece of a file of a folder this runner was asked to read for skills, at `offset`, by its
    /// SHA-256; `done` on the last. Only to a server that named [`feature::SKILLS`]. Appended
    /// last, after `Skills`: postcard encodes variants by index.
    SkillFile { req: u64, sha256: String, offset: u64, #[serde(with = "wire_bytes")] data: Vec<u8>, done: bool },
    /// Exact source offer or destination receipt for journal custody. Only when both peers
    /// name mail-transfer; appended to preserve postcard variant indices. Control lane only.
    HarnessMailTransfer { json: String },
    /// Where a build of an Agentfile the server asked for ahead of its sessions is
    /// ([`ServerMsg::Prebuild`]; JSON `crate::agentfiles::prebuild::Said`; kiln plan 01a1dd2e…, P4.5):
    /// building, done (its image, pinned) or failed (Shards' words). Only to a server that named
    /// [`feature::PREBUILD`]. Appended last, after `HarnessMailTransfer`: postcard encodes variants
    /// by index.
    Prebuilt { json: String },
    /// This runner took the certificate [`ServerMsg::RunnerRole`] gave it in the runner's role (`serial`, hex): kept where it
    /// reads its certificate as it starts, and presented on its link's next connections, so the one it connected with is
    /// superseded (docs/agentic.md W10). Only to a server that named [`feature::RUNNER_ROLE`]. Appended last, after
    /// `Prebuilt`: postcard encodes variants by index.
    RunnerRole { serial: String },
    /// A message routed to this runner ([`ServerMsg::HarnessSend`] whose JSON carries its `route`) for session
    /// `session`, which it doesn't hold: it moved on, or was never here (docs/sends.md, "Routed to its session"; Ada,
    /// 2026-11-20). Sent on, its route a hop further (`crate::harness::route::Route::onward`), in place of a
    /// `no_session` refusal: the server sends it to where the session is now, whose inbox answers its sender. `epoch`
    /// is the one it was sent for. Only for a message that came with a route, which only a server that named
    /// [`feature::MAIL_ROUTE`] sends. Appended last, after `RunnerRole`: postcard encodes variants by index.
    HarnessForward { session: String, epoch: u64, json: String },
    /// Receipt for a single destination request. Frame identity and operation nonce are both verified.
    HarnessRouteReceipt { session: String, request: String, json: String },
}

/// A grant as the wire names it (docs/ci.md W05-R34): its leg, its attempt, and its fence (the
/// epoch it was made in and its number there, `kiln_ci::sched::Fence`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Grant {
    pub leg: String,
    pub attempt: u32,
    pub epoch: u64,
    pub n: u64,
}

impl Grant {
    /// The grant of `attempt` of `leg` under `fence`.
    pub fn of(leg: &str, attempt: u32, fence: kiln_ci::sched::Fence) -> Grant {
        Grant { leg: leg.to_owned(), attempt, epoch: fence.epoch, n: fence.n }
    }

    /// Its fence, as the scheduler keeps it.
    pub fn fence(&self) -> kiln_ci::sched::Fence {
        kiln_ci::sched::Fence { epoch: self.epoch, n: self.n }
    }
}

/// One chunk of output for a leg's step, fenced by the grant it runs under (docs/ci.md W05-R34), on
/// [`LANE_FENCED_LOGS`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FencedLog {
    pub grant: Grant,
    pub idx: u32,
    pub data: Vec<u8>,
}

/// What a runner sends about a leg it holds a grant for, fenced by that grant (docs/ci.md
/// W05-R34): its steps, events and result wrapped ([`AgentMsg::Fenced`]), a refusal naming it
/// ([`AgentMsg::Refused`]). `None` for anything else, and for a leg it holds no grant for.
pub fn fenced(m: AgentMsg, grants: &std::collections::HashMap<String, Grant>) -> Option<AgentMsg> {
    let job = match &m {
        AgentMsg::StepStarted { job, .. } | AgentMsg::StepFinished { job, .. } | AgentMsg::JobEvent { job, .. } => job,
        AgentMsg::JobFinished(r) => &r.job,
        AgentMsg::Reject { job, reason } => return grants.get(job).map(|g| AgentMsg::Refused { grant: g.clone(), reason: reason.clone() }),
        _ => return None,
    };
    let grant = grants.get(job)?.clone();
    Some(AgentMsg::Fenced { grant, msg: Box::new(m) })
}

/// A leg's event as a runner sends it ([`AgentMsg::JobEvent`]'s JSON): the event, and its place in
/// its attempt (`seq`, from runners that send a leg's events again after a reconnect).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobEvent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    #[serde(flatten)]
    pub event: kiln_ci::wire::JobEventV2,
}

/// A secret that became available to a running leg ([`ServerMsg::SecretsFor`]'s JSON). Never
/// logged, so no `Debug`.
#[derive(Clone, Serialize, Deserialize)]
pub struct SecretFor {
    pub name: String,
    pub value: String,
}

/// Frames a QUIC layer let go of one lane, for one reason ([`AgentMsg::NetDrops`]).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct NetDrop {
    pub lane: String,
    pub reason: String,
    pub frames: u64,
}

/// [`AgentMsg::Build`] capability: the runner takes [`ServerMsg::Upgrade`].
pub const CAP_UPGRADE: u32 = 1;
/// [`AgentMsg::Build`] capability: the runner waits for a taken-over session's process to end
/// before it resumes the conversation (`Spec::takeover_pid`). Without it, take-over would race.
pub const CAP_TAKEOVER: u32 = 2;
/// [`AgentMsg::Build`] capability: the runner answers [`ServerMsg::DirList`] (lists its folders).
pub const CAP_DIRS: u32 = 4;
/// [`AgentMsg::Build`] capability: the runner ends a taken-over session that runs outside kiln
/// itself (`Spec::takeover_stop`), then resumes the conversation. Without it, such a session has to
/// be quit by hand first.
pub const CAP_TAKEOVER_STOP: u32 = 8;
/// [`AgentMsg::Build`] capability: the runner syncs repos ([`ServerMsg::Sync`], `crate::sync`).
pub const CAP_SYNC: u32 = 64;
/// [`AgentMsg::Build`] capability: the runner replicates the observe group and writes into it
/// ([`ServerMsg::Observe`], `crate::observe`).
pub const CAP_OBSERVE: u32 = 128;
/// [`AgentMsg::Build`] capability: the runner runs a front door ([`ServerMsg::FrontDoor`]: DNS for
/// a domain, HTTPS in front of the server, a `.local` name) and reports it with
/// [`AgentMsg::FrontDoorStatus`].
pub const CAP_FRONT_DOOR: u32 = 16;
/// [`AgentMsg::Build`] capability: the runner says which git repositories its machine holds and
/// clones, bundles and deletes them for the server's tasks (`crate::sync::repos`), inside
/// [`AgentMsg::Sync`] / [`ServerMsg::Sync`]. Clear of CI's bits and of `CAP_REACH` (1 << 17).
pub const CAP_REPOS: u32 = 1 << 18;
/// [`AgentMsg::Build`] capability: an outpost, kiln run on a machine where it isn't installed
/// (`kiln outpost`). It takes no jobs and the server never upgrades it (nothing there is installed
/// to upgrade); the machine's terminals, AI sessions and agents work as a runner's do. It also
/// carries [`OUTPOST_LABEL`], so it is known as one while it's away too.
pub const CAP_OUTPOST: u32 = 32;
/// [`AgentMsg::Build`] capability: it reports whether its machine takes upgrades
/// ([`AgentMsg::UpdatePrefs`]) and takes the notice of a newer kiln ([`ServerMsg::UpdateAvailable`]).
pub const CAP_UPDATES: u32 = 256;
/// [`AgentMsg::Build`] capability: it upgrades blue/green (`crate::bluegreen`): the new build comes
/// up beside it as another instance, reports in, and takes over. An upgrade of it is done when it
/// says so ([`AgentMsg::UpgradeDone`]), not when the new build reports in.
pub const CAP_BLUE_GREEN: u32 = 512;
/// The label an outpost carries (see [`CAP_OUTPOST`]).
pub const OUTPOST_LABEL: &str = "outpost";

// CI's capability bits (docs/ci.md §2.5) start at 1 << 10, clear of the rest of kiln's.
/// The runner takes [`ServerMsg::AssignV2`], sends [`AgentMsg::JobEvent`], runs the GitHub-exact
/// step runtime (docs/ci.md W06).
pub const CAP_CI2: u32 = 1 << 10;
/// The runner runs `uses:` actions (docs/ci.md W07).
pub const CAP_ACTIONS: u32 = 1 << 11;
/// The runner has a working Docker or Podman (job containers, services, Docker actions).
pub const CAP_DOCKER: u32 = 1 << 12;
/// The runner can boot Firecracker microVMs.
pub const CAP_FIRECRACKER: u32 = 1 << 13;
/// The runner can run shards microVMs.
pub const CAP_SHARDS: u32 = 1 << 14;
/// The runner sends [`AgentMsg::Facts`] (docs/ci.md W13).
pub const CAP_FACTS: u32 = 1 << 15;
/// The runner opens terminals into legs ([`ServerMsg::JobTerminalOpen`], docs/ci.md W17).
pub const CAP_JOB_TTY: u32 = 1 << 16;
/// The runner's Docker or Podman runs rootless, so untrusted legs may use it (docs/ci.md W18-R07).
/// Clear of `CAP_REACH`, `CAP_REPOS` and `CAP_CONVO`.
pub const CAP_DOCKER_ROOTLESS: u32 = 1 << 20;
/// The runner takes reach links ([`ServerMsg::Reach`], `crate::reach`).
pub const CAP_REACH: u32 = 1 << 17;
/// [`AgentMsg::Build`] capability: the runner keeps its agent sessions' conversations in a store
/// and sends it to the server's ([`AgentMsg::Convo`], `crate::convo::feed`), so the server keeps
/// them from that, not from the sessions' updates. Clear of CI's bits, `CAP_REPOS` and the bits
/// observe and updates take (128, 256, 512).
pub const CAP_CONVO: u32 = 1 << 19;
/// [`AgentMsg::Build`] capability: the runner looks at its own machine and repairs it
/// ([`ServerMsg::Diagnose`], [`ServerMsg::Repair`], `crate::doctor`).
pub const CAP_DOCTOR: u32 = 1 << 21;
/// [`AgentMsg::Build`] capability: the runner reads files for the people viewing its agent
/// sessions ([`ServerMsg::HarnessFileRead`], answered on [`LANE_FILES`]).
pub const CAP_FILES: u32 = 1 << 22;
/// [`AgentMsg::Build`] capability: the runner streams pages for the people viewing its agent
/// sessions (`crate::browser::stream`, [`ServerMsg::StreamOpen`], on [`LANE_STREAM`]).
pub const CAP_STREAM: u32 = 1 << 23;
/// [`AgentMsg::Build`] capability: the runner says what a person may open live from its sessions
/// and starts their projects' apps ([`ServerMsg::Preview`], `crate::browser::apps`).
pub const CAP_PREVIEW: u32 = 1 << 24;
/// [`AgentMsg::Build`] capability: the runner connects the server to ports its machine's processes
/// listen on ([`ServerMsg::PortOpen`], on [`LANE_PORTS`], `crate::browser::ports`).
pub const CAP_PORTS: u32 = 1 << 25;
/// [`AgentMsg::Build`] capability: the runner streams pages in other engines (Firefox, WebKit) and
/// laid out as devices (`crate::browser::driven`, `crate::browser::devices`): a stream's spec's
/// `engine` and `device`.
pub const CAP_ENGINES: u32 = 1 << 26;
/// [`AgentMsg::Build`] capability: the runner answers questions about its agents' folders and
/// pushes their work for review ([`ServerMsg::Workspace`], `crate::workspace`).
pub const CAP_WORKSPACE: u32 = 1 << 27;
/// The runner starts a pool's executors when asked ([`ServerMsg::Executor`], docs/ci.md W13-R09).
/// Clear of every bit above (1 << 21 is `CAP_DOCTOR`, 1 << 22 `CAP_FILES`, 1 << 23 `CAP_STREAM`,
/// 1 << 24 `CAP_PREVIEW`, 1 << 25 `CAP_PORTS`, 1 << 26 `CAP_ENGINES`, 1 << 27 `CAP_WORKSPACE`).
pub const CAP_POOLS: u32 = 1 << 28;
/// [`AgentMsg::Build`] capability: the runner keeps a job's result and its events (each with its
/// `seq`) until the server says it has the result ([`ServerMsg::Received`]), and sends them again
/// after a reconnect, so what was in flight as the connection dropped isn't lost.
pub const CAP_RECEIVED: u32 = 1 << 29;
/// The runner takes down a deployment it made when its environment goes ([`ServerMsg::Undeploy`],
/// docs/ci.md W15-R07), and says so ([`AgentMsg::Undeployed`]).
pub const CAP_UNDEPLOY: u32 = 1 << 30;
/// The runner holds a learner replica of the cluster group, kiln's records (docs/p2p.md, P2;
/// [`AgentMsg::Cluster`], [`ServerMsg::Cluster`]). The last bit of the 32.
pub const CAP_CLUSTER: u32 = 1 << 31;

/// [`AgentMsg::Caps`] and [`ServerMsg::Caps`] capability, the first past `Build`'s 32 bits: the
/// peer keeps the channel (`crate::wire::channel`, docs/wire.md). What must arrive goes as
/// numbered items, answered by the process that applied them and sent again after a reconnect.
pub const CAP_WIRE: u64 = 1 << 32;

/// [`ServerMsg::Caps`] capability: the server takes [`AgentMsg::NetDrops`], what a runner's QUIC
/// layer let go, for its page.
pub const CAP_NET_DROPS: u64 = 1 << 33;
/// [`AgentMsg::Caps`] capability: the runner's sessions have inboxes (CP-T3.2): it takes a message
/// as [`ServerMsg::HarnessSend`], for an epoch, and answers what became of it
/// (`crate::harness::core::Update::Inbox`). Past `Build`'s 32 bits, which ran out; a bit of its
/// own (1 << 33 is the server's `CAP_NET_DROPS`).
pub const CAP_INBOX: u64 = 1 << 34;

/// [`AgentMsg::Caps`] and [`ServerMsg::Caps`] capability: hand-overs between a machine's runner
/// processes. A runner hands an agent session to its machine's newer process when told to
/// ([`AgentMsg::HarnessHandOver`]) and says whether it took one over ([`AgentMsg::HarnessAdopted`]);
/// the server passes the session on and says how it went (`Command::HandedOver`, in a
/// [`ServerMsg::HarnessCmd`]). Bit 34 is T3's `CAP_INBOX` (docs/wire.md).
pub const CAP_HANDOVER: u64 = 1 << 35;

/// [`AgentMsg::Caps`] and [`ServerMsg::Caps`] capability: warm workspaces, for placement
/// (docs/ci.md W24-R18). A runner that says it tells the server what it holds warm
/// ([`AgentMsg::WorkState`]); a server that says it takes that.
pub const CAP_WORK: u64 = 1 << 36;

/// [`AgentMsg::Caps`] and [`ServerMsg::Caps`] capability: the most agent sessions a machine has at
/// work at once, set from the server (docs/agents.md, "How many agents a machine runs"). A runner that
/// says it takes [`ServerMsg::AgentLimit`] and says what it holds ([`AgentMsg::AgentLimit`]); a
/// server that says it takes that.
pub const CAP_AGENT_LIMIT: u64 = 1 << 37;

/// [`AgentMsg::Caps`] and [`ServerMsg::Caps`] capability: identities (docs/ci.md W27-R01). A runner
/// that says it asks for certificates for keys it makes and keeps ([`AgentMsg::Identity`]); a
/// server that says it issues them ([`ServerMsg::Identity`]).
pub const CAP_IDENTITY: u64 = 1 << 38;

/// [`AgentMsg::Caps`] and [`ServerMsg::Caps`] capability: headroom (docs/headroom.md). A runner
/// that says it keeps its machine's headroom from settings the server sends
/// ([`ServerMsg::Headroom`]) and reports it ([`AgentMsg::HeadroomStatus`]); a server that says it
/// takes that.
pub const CAP_HEADROOM: u64 = 1 << 39;

/// [`ServerMsg::Caps`] capability: the server takes a session's changeset as what changed in it
/// (`crate::harness::core::Update::ChangesPatch`), merged into its copy, so a runner sends the files
/// an agent touched rather than the whole changeset each time. Without it, a runner sends it whole.
pub const CAP_CHANGES_PATCH: u64 = 1 << 40;

/// [`ServerMsg::Caps`] capability: the server gives an agent session its own git credential for
/// kiln's repositories (the operation `agents.credential`, docs/ci.md W27-R03), so a runner sets its
/// sessions' git to push as the agent. Without it, a runner leaves their pushes as they were.
/// (Bits 41 to 43 are main's `CAP_UNREAD`, `CAP_WORKSPACE_COMMITS` and `CAP_WORKSPACE_COMPARE`.)
pub const CAP_AGENT_GIT: u64 = 1 << 44;

/// [`AgentMsg::Caps`] and [`ServerMsg::Caps`] capability: a leg signs as itself what it hands on
/// (docs/ci.md W27-R05, R06). A runner that says its legs sign their results at their end
/// ([`AgentMsg::LegResults`]) and the provenance kiln writes of what they built when asked
/// ([`ServerMsg::SignAsLeg`]); a server that says it takes them. (Bits 41 to 43 are main's, 44
/// `CAP_AGENT_GIT`.)
pub const CAP_LEG_SIGNS: u64 = 1 << 45;

/// [`AgentMsg::Caps`] and [`ServerMsg::Caps`] capability: custody (docs/ci.md W27-R08). A runner
/// that says it signs its agent sessions' hand-overs (a hand-on as it lets one go, a receipt as it
/// takes one) and sends them ([`AgentMsg::Custody`]); a server that says it takes them
/// (`crate::custody::take`). (Bits 41 to 43 are main's, 44 `CAP_AGENT_GIT`, 45 `CAP_LEG_SIGNS`.)
pub const CAP_CUSTODY: u64 = 1 << 46;

/// [`AgentMsg::Caps`] and [`ServerMsg::Caps`] capability: relays record what they pass on
/// (docs/ci.md W27-R08's relays). A runner that says it sends its record of each act of its agents'
/// it passes on to kiln (`passed_on` beside the ask), checks what kiln relays to it (an agent's words
/// with their records, `relayed`; kiln's records of a reach link's frames) and signs its receipts;
/// a server that says it checks the runner's records and relays so. Neither sends the other these
/// without it. (Bits 41 to 46 are main's `CAP_UNREAD`, `CAP_WORKSPACE_COMMITS` and
/// `CAP_WORKSPACE_COMPARE`, then W27's `CAP_AGENT_GIT`, `CAP_LEG_SIGNS` and `CAP_CUSTODY`; 53 is
/// `CAP_FREEZE`.)
pub const CAP_RELAYS: u64 = 1 << 47;

/// What an [`AgentMsg::Identity`] asks for: a certificate for the key of `csr`, as `kind` says.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct IdentityAsk {
    /// `runner` (this process), `agent` (a session it holds, at `epoch`) or `leg` (one it runs).
    pub kind: String,
    pub csr: String,
    /// `agent`: the session; `leg`: the leg's id.
    pub of: Option<String>,
    /// `agent`: the epoch the key is for.
    pub epoch: Option<u64>,
    /// `agent`, at the epoch a hand-over raised it to (docs/ci.md W27-R08): the hand-on its package
    /// carried (a Sigstore bundle, as JSON), signed by the session at the epoch it left. kiln
    /// records it before the epoch rises, and certifies the key only then. None: no hand-on
    /// signed (a runner from before custody), or not a hand-over.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hand_on: Option<String>,
    /// With `hand_on`: this process's receipt for it, signed with the key of `csr`, which kiln
    /// bundles with the certificate it issues and records with the hand-on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipt: Option<Unbundled>,
    /// `leg`: the leg signs its records at its end and, asked ([`ServerMsg::SignAsLeg`]), the
    /// provenance kiln writes of what it built (docs/ci.md W27-R05, R06). Said of the leg, since
    /// an ephemeral runner (a `k8s` pool's pod) says nothing of itself past `Build`'s caps; an
    /// older runner says nothing, and is asked nothing.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub signs: bool,
}

/// A statement signed with a key kiln hasn't certified yet ([`IdentityAsk::receipt`]): its DSSE
/// payload type, payload and signature (base64), bundled once kiln has certified the key.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Unbundled {
    pub payload_type: String,
    pub payload: String,
    pub signature: String,
}

/// The answer to an [`IdentityAsk`]: its kind and subject, and the certificate (PEM) or why not.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct IdentityGiven {
    pub kind: String,
    pub of: Option<String>,
    pub epoch: Option<u64>,
    /// The identity's kiln:// URI.
    pub uri: String,
    pub cert_pem: Option<String>,
    pub error: Option<String>,
    /// A leg's: the server's delegation of the leg to it, by its digest, for its records to name
    /// in `under` (docs/ci.md W27-R05, R06). Older servers send none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delegation: Option<String>,
}

/// [`AgentMsg::Caps`] and [`ServerMsg::Caps`] capability: the peer takes word that a frame of its
/// couldn't be read ([`AgentMsg::Unread`], [`ServerMsg::Unread`]; `crate::wire::unread`, docs/wire.md
/// "What can't be read"). One without it is told nothing new; what it sends that can't be read is
/// noted all the same. Bit 37 is the agent limit's [`CAP_AGENT_LIMIT`], 38 identities'
/// [`CAP_IDENTITY`], 39 headroom's [`CAP_HEADROOM`], 40 changesets' patches'
/// [`CAP_CHANGES_PATCH`].
pub const CAP_UNREAD: u64 = 1 << 41;

/// [`AgentMsg::Caps`] capability: the runner answers [`ServerMsg::Workspace`]'s `commits`
/// (`crate::workspace::Ask::Commits`): a branch's commits since its trunk, its session's own
/// marked, and what picked ones change together, for the Changes tab's Commits (docs/agents.md).
/// A runner without it isn't asked, and Commits says why. Bit 41 is [`CAP_UNREAD`].
pub const CAP_WORKSPACE_COMMITS: u64 = 1 << 42;

/// [`AgentMsg::Caps`] capability: the runner answers [`ServerMsg::Workspace`]'s `refs` and `compare`
/// (`crate::workspace::Ask::Refs`, `Ask::Compare`): a repository's branches, tags and latest
/// commits, and what changes from one point to another (the folder now, as its session began, a
/// branch, tag or commit, an agent's files as it left them), for the Changes tab's Compare
/// (docs/agents.md). Bit 42 is [`CAP_WORKSPACE_COMMITS`].
pub const CAP_WORKSPACE_COMPARE: u64 = 1 << 43;

/// [`AgentMsg::Caps`] capability: the runner freezes a job it runs where it runs, and lets it go on
/// (Pause and Resume, docs/ci.md W26-R22; [`ServerMsg::Freeze`]). Runners on Unix and Windows say
/// it; a server sends `Freeze` to no other. Bits 44 to 52 are kept for lines on their way: W27's
/// (`CAP_AGENT_GIT`, `CAP_LEG_SIGNS`, `CAP_CUSTODY`) and the unification's, which held bits from 42
/// on their branches before the Changes tab took 42 and 43.
pub const CAP_FREEZE: u64 = 1 << 53;
/// Grants are leases (docs/ci.md W05-R34): a runner saying so renews the grants it holds
/// ([`AgentMsg::Renew`]) and names them in what it sends about their legs ([`AgentMsg::Fenced`],
/// [`AgentMsg::Refused`], [`LANE_FENCED_LOGS`]); a server saying so takes those, answers renewals
/// ([`ServerMsg::Renewed`]) and stops a leg by its grant ([`ServerMsg::Stop`]). Each side uses them
/// only once the other said it, in [`AgentMsg::Caps`] and [`ServerMsg::Caps`].
/// Bit 62, past every bit of main's: needs-engine had 38, which main gave [`CAP_IDENTITY`]
/// (bit 63 is kept for a later change).
pub const CAP_LEASES: u64 = 1 << 62;
/// The last bit (docs/wire.md, "Named features"): this side speaks named features, and says
/// which in [`AgentMsg::Features`] / [`ServerMsg::Features`] once the other side said this bit
/// too. The 64 bits ran out (main and the lines on their way hold 0 to 62 between them): from
/// here on a new capability is a name in [`feature`], never a bit, and two lines can't take the
/// same one by accident, as they could a bit.
pub const CAP_FEATURES: u64 = 1 << 63;

/// Named features (docs/wire.md, "Named features"): what a side speaks past the capability bits,
/// said by name ([`AgentMsg::Features`], [`ServerMsg::Features`], and in a runner's reach
/// [`crate::reach::relay::Announce`] for its peers). A name means one thing for good: a change to
/// what it means is a new name. A side that doesn't know a name ignores it.
pub mod feature {
    /// Placement with no engine in the middle (docs/needs.md E5, docs/reach.md §2): a runner
    /// that says it admits runs owners probe it with against its own measured room
    /// (`kiln_ci::place::runner`), over reach links (`Ask::Place`, `Say::Place`); an owner that
    /// says it places its runs by probing (`kiln_ci::place::owner`).
    pub const PLACE: &str = "place";
    /// Reach links that negotiate features (`Ask::Features`, `Say::Features`, docs/wire.md): a
    /// runner whose announce lists this may be sent `Ask::Features` on a link.
    pub const LINK_FEATURES: &str = "link-features";

    /// Hints of runners' admission state (docs/needs.md E5, AUDIT O1): a runner that says it
    /// sends [`super::AgentMsg::Offers`] when its admission's state changes as a decision sees it,
    /// a server that says it reads them (the offers view) and passes them to the owners asking.
    pub const OFFERS: &str = "offers";
    /// News of queued and started runs to the asking agent (lb/told; it replaces the bit 58 its
    /// branch had).
    pub const TOLD: &str = "told";
    /// Sizes from history on reach links (lb/history: `Ask::RunWith`, `Say::Used`, reach index 15).
    pub const SIZES: &str = "reach.sizes";
    /// Agent sessions placed by a runner's owner (AUDIT M4): a runner that says it takes
    /// [`super::ServerMsg::Place`] and holds a session's claim while it runs.
    pub const SESSIONS: &str = "place.sessions";
    /// An owner that reads a runner's health in its words (AUDIT L1, L2:
    /// `kiln_ci::place::msg::Reason::{Strained, Barred}`, appended to placement's reasons). To an
    /// owner on a link that didn't name it, a runner says them as `Draining`, a reason it reads:
    /// it waits there, taking nothing new.
    pub const PLACE_HEALTH: &str = "place.health";
    /// The placement kernel's starts (docs/lb.md, "Adopted"; W05-R03, W05-R23): a runner that says
    /// it admits `kiln_ci::place::msg::ToRunner::Fast` (an ordinary run started at once when its
    /// room covers it, answered `FastStarted`, `FastDeclined`, `FastEnded`) and puts its kernel
    /// word in its hints (`offers`' `fast`); an owner that decides an uncontended ask by the
    /// runners' words before it probes. To a runner that didn't name it, nothing changes.
    pub const FAST: &str = "place.fast";
    /// Placement's words for what was started, across restarts (LB03, W05-R25): a runner that
    /// names it answers `Sync` with what it holds a record of (`kiln_ci::place::msg::ToRunner::Sync`).
    pub const PLACE_SYNC: &str = "place.sync";
    /// The server's word on a runner's rules for the copies of other runners' trees it keeps, and
    /// its ask to let go now, as they change ([`super::ServerMsg::Copies`], goal 9): a runner that
    /// names it hears them at once, not at its keeper's next report.
    pub const KEEP: &str = "reach.keep";
    /// The hand-off of runs whose owner can't be reached (LB03, W05-R25; docs/reach.md §2.4,
    /// `kiln_ci::place::handoff`): a runner that names it takes and answers the hand-off's words
    /// (claims, promises, a run's members growing) and adopts runs; only such runners are asked to,
    /// and a run is adopted only where every runner holding it names it.
    pub const PLACE_HANDOFF: &str = "place.handoff";

    /// Every name this build speaks, in the order it says them.
    /// The owner holds runs back for their tenant's budget and moves budget rights with its peers in
    /// placement's channel (`{"epoch", "budget"}`, docs/needs.md §9.1, LB08); a runner that didn't
    /// name it is in no budget's split and is asked for no rights.
    pub const PLACE_BUDGET: &str = "place.budget";
    /// Room tokens on placement's channel (docs/lb.md "Room tokens"; LB08, W05-R03): a runner that
    /// names it takes what an owner gives back of what it holds there
    /// (`kiln_ci::place::msg::ToRunner::FastRelease`, forwarded to the owner whose run waited); an
    /// owner that names it hears a runner's word to it alone, what it holds there
    /// (`ToOwner::FastHint`), and takes no hint of that runner's while it does. Only a runner whose
    /// person declared `[reach] tokens` tells it so; to an owner that didn't name it, a runner says
    /// its room in hints, as before.
    pub const PLACE_TOKENS: &str = "place.tokens";
    /// Skills kiln installs for agents (docs/agents.md, "Skills kiln installs"): a runner that
    /// names it takes [`super::ServerMsg::Skills`] (what's installed, which session has which, or a
    /// folder to read) and the files it asks for ([`super::ServerMsg::SkillFile`]), and says its
    /// packages' states, the files it wants and a folder's files ([`super::AgentMsg::Skills`],
    /// [`super::AgentMsg::SkillFile`]); a server that names it sends them.
    pub const SKILLS: &str = "skills";
    /// Bounded session control projections and revisioned, on-demand detail reads.
    pub const STATE_PAGES: &str = "state-pages";
    /// Durable communications with consumption-driven receiver credit.
    pub const MAIL_FLOW: &str = "mail-flow";
    pub const MAIL_TRANSFER: &str = "mail-transfer";
    /// This runner reads a session's package that goes on natively from its harness's own record
    /// on this machine (`harness::moving::Carry::Native`, package version 5): handed one by an
    /// older runner process of its machine, an ACP agent or Antigravity continues its own
    /// conversation rather than taking it in words (Ada, 2026-11-13).
    pub const NATIVE_RESUME: &str = "native-resume";
    /// An owner that reads a runner's word that it isn't synced with its machine's capacity keeper
    /// (`kiln_ci::place::msg::Reason::Unsynced`; docs/lb.md "A machine's keeper", Hex's
    /// capacity-view.md CV11). To an owner on a link that didn't name it, a runner says it as
    /// `Strained` where that owner reads health's words ([`PLACE_HEALTH`]), else as `Draining`:
    /// either way it waits there, taking nothing new.
    pub const PLACE_KEEPER: &str = "place.keeper";
    /// This runner lists, with its own past conversations, those kept in the asking person's
    /// microVM volumes here, each saying it ran in one ([`super::ServerMsg::HarnessHistoryFor`];
    /// kiln plan 01a1d2c16eb074f19cf7ae7f1025c0be step 5). A runner that didn't name it is asked
    /// as before, for its own alone.
    pub const HISTORY_VOLUMES: &str = "harness.history-volumes";
    /// This runner takes the room its hand-overs' spools leave as the server says it
    /// ([`super::ServerMsg::AdoptPolicy`]; CP-T3.2), each time it names this: a session moved to it
    /// from another machine is taken over under it. A runner that didn't name it hears it only with
    /// a transfer's offer, as before, and refuses a move until then.
    pub const ADOPT_POLICY: &str = "reach.adopt-policy";
    /// This runner builds an Agentfile ahead of its sessions as the server asks
    /// ([`super::ServerMsg::Prebuild`]; kiln plan 01a1dd2e…, P4.5) and says where each build is
    /// ([`super::AgentMsg::Prebuilt`]); a server that names it asks, and reads the answers. A
    /// runner that didn't name it is asked nothing: its sessions build their images as they start.
    pub const PREBUILD: &str = "agentfiles.prebuild";
    /// This runner ends a build it runs ahead of an Agentfile's sessions ([`PREBUILD`]) where no one waits for it:
    /// its harness's build of an older version as the next version's ask comes (saved over), and every build of
    /// an Agentfile the server says was deleted (a [`super::ServerMsg::Prebuild`] whose JSON is `{"end": <id>}`,
    /// sent only to a runner that named this). A build ended drops its `shards build` and all it started (kiln goal
    /// 3cd82843: r707's stuck build held every later start on its runner). A runner that didn't name it is told no
    /// end.
    pub const PREBUILD_END: &str = "agentfiles.prebuild.end";
    /// The server answers its runners' runs' credential leases and sign-ins from its run-lease broker
    /// (`crate::reach::Question::Lessor`, `crate::secrets::lessor::answer`; plan step 33, Shards' D242). A runner asks
    /// them only of a server that named it, and grants its isolated harnesses no sign-in until one has: they sign in
    /// themselves, as before.
    pub const LEASES: &str = "secrets.leases";
    /// This runner lists the agent volumes its microVMs' store keeps, those of the names asked alone, and clears one
    /// once no session holds it, as the server asks ([`super::ServerMsg::Volumes`]; kiln plan 01a1dd2e…, P6.2). A
    /// runner that didn't name it isn't asked: a person's view of their volumes says it couldn't be, and a start's
    /// placement counts none of its volumes' bytes as held there.
    pub const VOLUMES: &str = "agents.volumes";
    /// This runner moves an agent's workspace volume with it by Slates' own move (`Command::MoveTo::slates`, kiln goal
    /// 95101ef3, K4), and mounts one that arrived with a session before its harness starts; the server moves a volume
    /// only between two runners that name it, and refuses the move otherwise (an older runner would hand the session
    /// over without its volume).
    pub const SLATES_MOVE: &str = "workspace.slates.move";
    /// This runner runs sessions with the environments the server resolves for them (docs/agents.md,
    /// "Environments": `Spec::agentenv`, `Command::Agentenv`), and says which variables its user has, by
    /// name, as the server asks ([`super::ServerMsg::UserEnv`]). A runner that didn't name it isn't sent
    /// one: a start with an environment there is refused, saying so.
    pub const AGENTENV: &str = "agentenv";
    /// This runner holds a volume given to a running microVM session with its files kept from running
    /// (`Command::Override`'s volume `exec` off: each member's mount of it `noexec`, Shards' D279; kiln plan 01a1dd2e…,
    /// P6b.4); the server sends one only to a runner that names it, and refuses it otherwise (an older runner would
    /// give the volume with its files run).
    pub const VOLUME_EXEC: &str = "sessions.volumes.exec";
    /// This runner takes the certificate the server reissues it in the runner's role ([`super::ServerMsg::RunnerRole`],
    /// docs/agentic.md W10): it keeps it where it reads its certificate as it starts, presents it on its link's next
    /// connections, and says so ([`super::AgentMsg::RunnerRole`]). Only a runner that named it is reissued one; another
    /// connected with a certificate from before machines' certificates held their role keeps it until it does.
    pub const RUNNER_ROLE: &str = "runner-role";
    /// This runner holds a workspace for a session that runs elsewhere, a Kubernetes pod's (`crate::workspace::Ask::Hold`
    /// and `Release`, `crate::workspace::held`; docs/agentic.md W10): its volume made with no mount over its folder here and
    /// exported to the folder's owner, and the questions about that session's folder answered from it. Only a runner that
    /// named it is asked to hold one.
    pub const WORKSPACE_HOLD: &str = "workspace.hold";
    /// Messages go to the runner their session is on, and are taken into custody there (docs/sends.md, "Routed to its
    /// session"; Ada, 2026-11-20). A runner that names it takes a message routed to it (`route` beside the command in
    /// [`super::ServerMsg::HarnessSend`]'s JSON: its target, its sender, its hops) into its session's own inbox at once,
    /// and admits it there itself; one for a session it doesn't hold it sends on ([`super::AgentMsg::HarnessForward`]).
    /// A server that names it sends such a runner a person's and an agent's message at once, with its route, and keeps
    /// none of it: it holds one in its own custody (W20's) for a runner that didn't name it, or one that's away, and holds
    /// kiln's own there still (docs/sends.md, "What's open").
    pub const ROUTE_RECEIPT: &str = "mail-route-receipt";
    pub const MAIL_ROUTE: &str = "mail-route";
    /// This runner resets its agents (`harness::model::Command::Reset`, docs/agents.md "Reset"): what each has pending
    /// ends, its intake opens again and its harness starts again fresh. Only a runner that named it is asked to reset one.
    pub const RESET: &str = "harness.reset";
    /// Peer-to-peer routed harness messages directly between runners over encrypted reach links (`reach::wire::Ask::HarnessSend`,
    /// `Say::HarnessSaid`): any node receiving a message for a session owned by another runner forwards it directly to that
    /// runner's inbox without enqueueing it locally.
    pub const P2P_MAIL: &str = "p2p-mail";
    /// Append-only peer-to-peer session owner redirect (`reach::wire::P2pSendReply::Redirect`,
    /// `SESSION_OWNER_QUERY`, `reach::Question::SessionOwner`): a non-owning node returns the
    /// authoritative owner/epoch/closed tombstone instead of `NoSession` so senders hop directly
    /// with a fresh signed grant and never falsely fail moved sessions.
    pub const P2P_REDIRECT: &str = "p2p-redirect-v1";
    /// CP-T3.2. The destination can check a fleet-authorized user message over Reach.
    pub const AUTHORITY_MAIL: &str = "p2p-fleet-mail";
    /// Per-session conversation Raft replication (`convo::raft`, `reach::wire::Ask::ConvoRaft`,
    /// `Say::ConvoRaft`, `convo::feed::Msg::Raft`): each session runs its own hyper-raft group led
    /// by the node where the session runs and replicated across connected nodes in the fleet.
    pub const CONVO_RAFT: &str = "convo-raft";
    /// Append-only extension of [`CONVO_RAFT`] negotiating chunked `KRC1` snapshot wire framing
    /// and multi-part `WireEntry::Part` WAL entries for oversized single rows.
    pub const CONVO_RAFT_V2: &str = "convo-raft-v2";
    /// Append-only extension of [`CONVO_RAFT_V2`] negotiating compact binary postcard
    /// `ConvoEntry` (`KCE3`) and raw binary multi-part (`KCP3`) WAL entries (eliminating
    /// JSON+base64 payload bloat while decoding legacy JSON entries cleanly during rolling upgrades).
    pub const CONVO_RAFT_V3: &str = "convo-raft-v3";
    /// Dedicated AES-256-GCM UDP control plane (`hyper-datagram::Plane` + `PlaneSocket`) keyed
    /// from the peer's QUIC TLS exporter, coalescing `hyper-liveness` heartbeats, `hyper-swim`
    /// peer-address hints, and per-conversation Raft control/small-append RPCs into one datagram
    /// per peer per flush.
    pub const P2P_DATAGRAM_V1: &str = "p2p-datagram-v1";
    /// Prioritized persistent-lane peer-to-peer QUIC transport (`hyper-transport::Endpoint` +
    /// `hyper-rt-transport::Driver`) with `Control`, `SessionRpc`, `RaftData`, and `SnapshotBulk`
    /// lanes and bidirectional `ExchangeId` RPCs.
    pub const P2P_TRANSPORT_V1: &str = "p2p-transport-v1";
    /// A process with a session host can take over execution of a replicated conversation.
    pub const CONVO_EXECUTOR: &str = "convo-executor";
    /// CP-T3.2. Can durably witness a fleet session-name claim under a signed charter.
    /// Destination-confirmed session starts over direct or relayed reach, with per-slot replies.
    pub const SESSION_STARTS:&str="session-start-receipts";
    /// Links limited to authenticated conversation traffic, without general Reach execution.
    pub const SESSION_LINK_ONLY: &str = "session-links-only";
    pub const CONVO_NAME_CHARTER: &str = "convo-name-charter";
    /// AD-1. This node has a running, authenticated, kernel-stamped failure detector.
    pub const CONVO_LIVENESS: &str = "convo-liveness";
    pub const CONVO_MOVE: &str = "convo-raft-move";
    /// This runner installs the harnesses kiln installs itself (Antigravity's agy CLI, from Google's manifest;
    /// agy-t3code A12 to A18) and says how each install stands, as the server asks
    /// ([`super::ServerMsg::HarnessInstall`]). A runner that didn't name it isn't asked: a person is told to upgrade it.
    pub const HARNESS_INSTALL: &str = "harness.install";
    /// This runner signs its machine's Antigravity account in and out itself, as the server asks, and says whether it's
    /// signed in and which models it has (agy-t3code A26 to A30, A46; [`super::ServerMsg::HarnessAccount`]). A runner
    /// that didn't name it isn't asked: a person is told to upgrade it.
    pub const HARNESS_ACCOUNT: &str = "harness.account";
    /// Capability-gated sub-framed peer-to-peer FastCDC CAS chunk transfer over `hyper-transport`
    /// QUIC (`P2pKind::CasChunk`, sub-framed into `<= 2 MiB` slices with bounded request/retransmit
    /// recovery and transparent fallback to server `Blobs`; AD-2). Older peers lacking this feature
    /// never receive `P2pKind::CasChunk` frames during rolling upgrades.
    pub const P2P_CAS_CHUNKS: &str = "p2p-cas-chunks-v1";
    /// Append-only extension negotiating `hyper-swim::Detector` active probing (`Ping`, `PingReq`,
    /// `Ack`, `IndirectAck`, `Nack`) and late-homework `SwimFrame::Extend` over `DG_TAG_SWIM = 2`.
    /// Advertised only when the node has an active liveness detector (`for_session_host(..., true)`).
    pub const P2P_SWIM_DETECTOR_V1: &str = "p2p-swim-detector-v1";
    /// Append-only extension negotiating dedicated non-lossless `LANE_RAFT_CONTROL = 4`
    /// (`P2pKind::RaftControl = 6`, rank `0`) on the `hyper-transport` P2P QUIC endpoint so Raft
    /// control frames bypass bulk appends without sharing `LANE_CONTROL` with `PlaneHello`.
    pub const P2P_RAFT_CONTROL_V1: &str = "p2p-raft-control-v1";
    pub const ALL: &[&str] = &[PLACE, LINK_FEATURES, OFFERS, TOLD, SIZES, SESSIONS, PLACE_HEALTH, PLACE_SYNC, FAST, KEEP, PLACE_BUDGET, PLACE_HANDOFF, PLACE_TOKENS, SKILLS, STATE_PAGES, MAIL_FLOW, MAIL_TRANSFER, NATIVE_RESUME, PLACE_KEEPER, HISTORY_VOLUMES, ADOPT_POLICY, PREBUILD, LEASES, VOLUMES, PREBUILD_END, SLATES_MOVE, AGENTENV, VOLUME_EXEC, RUNNER_ROLE, WORKSPACE_HOLD, MAIL_ROUTE, RESET, P2P_MAIL, P2P_REDIRECT, CONVO_RAFT, CONVO_RAFT_V2, CONVO_RAFT_V3, P2P_DATAGRAM_V1, P2P_TRANSPORT_V1, ROUTE_RECEIPT, CONVO_MOVE, CONVO_EXECUTOR, CONVO_NAME_CHARTER, CONVO_LIVENESS, SESSION_STARTS, AUTHORITY_MAIL, HARNESS_INSTALL, HARNESS_ACCOUNT, P2P_CAS_CHUNKS, P2P_SWIM_DETECTOR_V1, P2P_RAFT_CONTROL_V1];

    /// [`ALL`], as a message carries them.
    pub fn for_session_host(executable: bool, detector: bool) -> Vec<String> {
        ALL.iter().filter(|n| (detector || !matches!(**n, CONVO_LIVENESS | P2P_SWIM_DETECTOR_V1)) && (executable || !matches!(**n, CONVO_EXECUTOR | CONVO_NAME_CHARTER | SESSION_STARTS))).map(|n| (*n).to_owned()).collect()
    }

    pub fn can_elect(names: &[String]) -> bool {
        speaks(names, CONVO_EXECUTOR) && speaks(names, CONVO_LIVENESS)
    }

    pub fn all() -> Vec<String> {
        ALL.iter().map(|n| (*n).to_owned()).collect()
    }

    /// Whether `names` (what a peer said) has `name`.
    pub fn speaks(names: &[String], name: &str) -> bool {
        names.iter().any(|n| n == name)
    }
}

/// [`AgentMsg::Caps`] capability: the runner takes an agent session's commands on the session's own command streams
/// (`p:<born>.<gen>/<session>` and `l:<born>.<gen>/<session>`, `crate::wire::commands`; runner-fan): the loop on the shard
/// that owns the session takes them, in the session's order, and no session's waits for another's (docs/wire.md,
/// "Commands"). A server sends a runner without it every command on the process's own two streams, as before.
pub const CAP_SESSION_STREAMS: u64 = 1 << 54;

/// [`AgentMsg::Caps`] and [`ServerMsg::Caps`] capability: admission of runners reconnecting (docs/resilience.md R5;
/// `crate::hub::admission`). The runner says [`AgentMsg::Admit`] first on every connection (a server from before skips
/// it, as an older server skips `Machine`), takes [`ServerMsg::Later`] (over the admission limit: its next dial at its
/// turn, its link closed) and [`ServerMsg::Back`] (the server's drain: when it expects to answer again), and says
/// [`AgentMsg::Settled`] once what it sends on its Welcome is out; the server says it takes `Settled`, and sends `Back`
/// to runners that say it. A runner without it is taken as before. Bit 54 is [`CAP_SESSION_STREAMS`].
pub const CAP_ADMISSION: u64 = 1 << 55;

/// W29-R24: verifies immutable runtime archives and enforces image and Dockerfile locks.
/// Assignments carrying dependency_locks go only to runners announcing this bit.
pub const CAP_DEPENDENCY_LOCKS: u64 = 1 << 56;

/// [`AgentMsg::Caps`] capability (attention plan 01a199e1b177752e84dad5dc990e6a15): the runner archives an agent
/// session without discarding its workspace or attachments and restores its exact recorded spec
/// ([`ServerMsg::HarnessArchive`]), or continues it from kiln's saved conversation ([`ServerMsg::HarnessRestoreCopy`]).
/// A server sends neither to a runner without it. Bit 56 is [`CAP_DEPENDENCY_LOCKS`]; 44 to 52 stay kept (see
/// [`CAP_FREEZE`]).
pub const CAP_HARNESS_ARCHIVE: u64 = 1 << 57;

/// See [`AgentMsg::Instance`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct InstanceHello {
    /// `main` for a machine's usual runner; a uuid for one set up beside it.
    pub id: String,
    /// When this instance was set up (unix seconds; 0 for `main`). The newest gets new work.
    pub created_at: i64,
    pub pid: u32,
}

/// A terminal session kept by an agent.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TermInfo {
    pub session: String,
    pub cols: u16,
    pub rows: u16,
    pub command: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Hello {
    pub protocol: u32,
    pub name: String,
    pub labels: Vec<String>,
    pub slots: u32,
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub version: String,
    pub ephemeral: bool,
    /// Pod agents are launched for exactly one job.
    pub dedicated_job: Option<String>,
    /// Jobs the agent is still executing (after a reconnect).
    pub running: Vec<String>,
    pub terminal: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct JobResult {
    pub job: String,
    pub status: Status,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    pub peak_rss: Option<u64>,
    pub cpu_seconds: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum ServerMsg {
    Welcome { server_version: String, sample_seconds: u32 },
    Refused { reason: String },
    Assign(Box<Assignment>),
    Cancel { job: String, reason: String },
    /// Stop accepting jobs and exit once idle (ephemeral agents, upgrades).
    Drain,
    TermOpen { session: String, cols: u16, rows: u16, command: Option<String> },
    TermInput { session: String, #[serde(with = "wire_bytes")] data: Vec<u8> },
    TermResize { session: String, cols: u16, rows: u16 },
    TermClose { session: String },
    /// Send the session's replay (TermReplay); live output keeps flowing as TermOutput.
    TermAttach { session: String },
    /// Send the recent messages of the AI session running as `pid` (answered by AiTranscript).
    /// Appended last: postcard encodes variants by index.
    AiTranscript { req: u64, pid: u32 },
    /// Start a kiln-native agent session under this id (JSON [`crate::harness::session::Spec`]).
    /// Appended last: postcard encodes variants by index.
    HarnessOpen { session: String, json: String },
    /// A command for an agent session (JSON [`crate::harness::model::Command`]).
    HarnessCmd { session: String, json: String },
    /// Stop an agent session for good.
    HarnessClose { session: String },
    /// Send the normalized view of the AI session running as `pid` (answered by AiView).
    /// Appended last: postcard encodes variants by index.
    AiView { req: u64, pid: u32 },
    /// A piece of a file attached to a message for an agent session (frames are bounded, files
    /// are not): written at `offset`; `done` on the last piece. The message refers to it by `file`.
    /// Appended last: postcard encodes variants by index.
    HarnessFile { session: String, file: String, offset: u64, #[serde(with = "wire_bytes")] data: Vec<u8>, done: bool },
    /// Sent to a machine's newest runner process: the older one, `instance` ("legacy" for one
    /// that never announced itself), has nothing left to run (no terminals, agent sessions or
    /// jobs) and can be stopped. Appended last: postcard encodes variants by index.
    Retire { instance: String },
    /// Upgrade this machine's runner without a restart: fetch the binary at `path` on the server
    /// (it must match `sha256` and `size`), then run its `install --agent --upgrade`, reporting
    /// with UpgradeLog / UpgradeDone under `job`. Only sent to runners that announced
    /// [`CAP_UPGRADE`]. Appended last: postcard encodes variants by index.
    Upgrade { job: String, path: String, sha256: String, size: u64 },
    /// Read the output of one of an agent session's tasks after byte `since` (its tail without
    /// one); answered by [`AgentMsg::HarnessTaskOutput`]. Appended last: postcard encodes
    /// variants by index.
    HarnessTaskOutput { req: u64, session: String, task: String, since: Option<u64> },
    /// List the folders at `path` on this machine (see `crate::dirs`); answered by
    /// [`AgentMsg::DirList`]. Only sent to runners that announced [`CAP_DIRS`]. Appended last:
    /// postcard encodes variants by index.
    DirList { req: u64, path: String },
    /// List this machine's past sessions (of one `kind`, or all), newest first, at most `limit`;
    /// answered by [`AgentMsg::HarnessHistory`]. Appended last: postcard encodes variants by
    /// index.
    HarnessHistory { req: u64, kind: Option<String>, limit: u32 },
    /// Repo sync (`crate::sync`, on [`LANE_SYNC`]): as [`AgentMsg::Sync`]. Only to runners that
    /// announced [`CAP_SYNC`]. Appended last: postcard encodes variants by index.
    Sync { json: String, #[serde(with = "wire_bytes")] raft: Vec<u8> },
    /// This machine's front door (JSON [`crate::frontdoor::Push`]): its settings, and a
    /// certificate the kiln CA issued for it or one uploaded for it. Sent when it connects and
    /// whenever that changes; only to runners that announced [`CAP_FRONT_DOOR`]. Appended last:
    /// postcard encodes variants by index.
    FrontDoor { json: String },
    /// CI (docs/ci.md §2.5): run this leg (JSON `AssignmentV2`). Only to runners announcing
    /// [`CAP_CI2`]; others keep getting [`ServerMsg::Assign`]. Appended last: postcard encodes
    /// variants by index.
    AssignV2 { json: String },
    /// CI: secrets that became available to a running leg (an environment's, once approved; JSON
    /// `[{name, value}]`). Appended last: postcard encodes variants by index.
    SecretsFor { job: String, json: String },
    /// CI: open a terminal inside a running or kept leg's environment (docs/ci.md W17); output
    /// flows as terminal output for `session`. Only to runners announcing [`CAP_JOB_TTY`].
    /// Appended last: postcard encodes variants by index.
    JobTerminalOpen { job: String, session: String, cols: u16, rows: u16 },
    /// CI: a leg kept after failing (docs/ci.md W17-R02) may be cleaned up now. Appended last:
    /// postcard encodes variants by index.
    KeepRelease { job: String },
    /// CI: send [`AgentMsg::Facts`] now. Only to runners announcing [`CAP_FACTS`]. Appended last:
    /// postcard encodes variants by index.
    ProbeFacts,
    /// Reach (`crate::reach`, on [`LANE_REACH`]): a frame of a link from runner `from` (the name
    /// its certificate carries), as [`AgentMsg::Reach`]. Only to runners announcing [`CAP_REACH`].
    /// Appended last: postcard encodes variants by index.
    Reach { from: String, link: String, open: bool, #[serde(with = "wire_bytes")] data: Vec<u8>, close: Option<String> },
    /// Reach: the answer to [`AgentMsg::ReachAsk`] (JSON). Appended last: postcard encodes
    /// variants by index.
    ReachAnswer { req: u64, json: String },
    /// CI: keep a kept leg `minutes` from now (docs/ci.md W17-R02, "Extend"). Only to runners
    /// announcing [`CAP_JOB_TTY`]. Appended last: postcard encodes variants by index.
    KeepExtend { job: String, minutes: u32 },
    /// CI: run step `step` of kept leg `job` again in place, as step `idx` of its log (docs/ci.md
    /// W17-R04). Only to runners announcing [`CAP_JOB_TTY`]. Appended last: postcard encodes
    /// variants by index.
    JobRerunStep { job: String, step: u32, idx: u32 },
    /// CI: run `command` in running or kept leg `job`'s shell (its workspace and environment, or
    /// its container), its output on terminal session `session` (docs/ci.md W17-R05). Only to
    /// runners announcing [`CAP_JOB_TTY`]. Appended last: postcard encodes variants by index.
    JobExec { job: String, session: String, command: String },
    /// The conversation feed (`crate::convo::feed`, on [`LANE_CONVO`]): as [`AgentMsg::Convo`].
    /// Only to runners announcing [`CAP_CONVO`]. Appended last: postcard encodes variants by
    /// index.
    Convo { json: String, #[serde(with = "wire_bytes")] data: Vec<u8> },
    /// A piece of a session's package (`crate::harness::moving::Package`, JSON) for it to go on on
    /// this machine, made from the server's conversation store (`crate::convo::resume`): its
    /// machine is gone. Written at `offset`; on the last piece (`done`) the runner takes the
    /// session over. On [`LANE_CONVO`]; only to runners announcing [`CAP_CONVO`]. Appended last:
    /// postcard encodes variants by index.
    HarnessPackage { session: String, offset: u64, #[serde(with = "wire_bytes")] data: Vec<u8>, done: bool },
    /// Let go of this session: it went on on another machine since (its copy here is from an
    /// earlier epoch). Its harness stops; it isn't closed. Only to runners announcing
    /// [`CAP_CONVO`]. Appended last: postcard encodes variants by index.
    HarnessRelease { session: String },
    /// A newer kiln is available for this machine's runner: `commit` (`build`, its binary for this
    /// platform, when there is one) and where it comes from. Said whatever its update policy, once a
    /// commit; only to runners announcing [`CAP_UPDATES`]. Appended last: postcard encodes variants
    /// by index.
    UpdateAvailable { commit: String, build: String, from: String },
    /// Look at this machine and say what's wrong (JSON `crate::doctor::Machine`), answered by
    /// [`AgentMsg::Answer`]. Only to runners announcing [`CAP_DOCTOR`]. Appended last: postcard
    /// encodes variants by index.
    Diagnose { req: u64 },
    /// Make repair `action` on this machine (`crate::doctor::RUNNER_ACTIONS`), answered by
    /// [`AgentMsg::Answer`] (`{message}` or `{error}`). Only to runners announcing [`CAP_DOCTOR`].
    /// Appended last: postcard encodes variants by index.
    Repair { req: u64, action: String },
    /// Read up to `len` bytes of `path` from `offset`, for whoever views agent session `session`
    /// (a file one of its messages mentions); answered by [`AgentMsg::HarnessFileData`]. Only to
    /// runners announcing [`CAP_FILES`]. Appended last: postcard encodes variants by index.
    HarnessFileRead { req: u64, session: String, path: String, offset: u64, len: u32 },
    /// Stream a page for whoever views agent session `session` (`json` a
    /// `crate::browser::stream::Spec`), as `stream`. Only to runners announcing [`CAP_STREAM`].
    /// Appended last: postcard encodes variants by index.
    StreamOpen { stream: String, session: String, json: String },
    /// What a viewer asks of stream `stream` (`crate::browser::stream::Stream::control`). Appended
    /// last: postcard encodes variants by index.
    StreamControl { stream: String, session: String, json: String },
    /// What a viewer did in stream `stream`: `crate::browser::stream::Input`s, in order, as JSON.
    /// Appended last: postcard encodes variants by index.
    StreamInput { stream: String, session: String, json: String },
    /// Close stream `stream`. Appended last: postcard encodes variants by index.
    StreamClose { stream: String, session: String },
    /// What a person opens live from agent session `session` (`crate::browser::apps`): `json` is
    /// `{"op": "look"}` (the ports the machine serves, the project's app), `{"op": "start"}` (its
    /// app, as its `.kiln/preview.yaml` says) or `{"op": "stop"}`; answered by
    /// [`AgentMsg::Answer`]. Only to runners announcing [`CAP_PREVIEW`]. Appended last: postcard
    /// encodes variants by index.
    Preview { req: u64, session: String, json: String },
    /// Connect connection `conn` to port `port` on agent session `session`'s machine (on loopback,
    /// a port its processes listen on: `crate::browser::ports`); answered by
    /// [`AgentMsg::PortOpened`]. Only to runners announcing [`CAP_PORTS`], on [`LANE_PORTS`].
    PortOpen { conn: u64, session: String, port: u16 },
    /// Bytes for connection `conn`'s port.
    PortData { conn: u64, session: String, #[serde(with = "wire_bytes")] data: Vec<u8> },
    /// The server took `bytes` more of what connection `conn`'s runner sent: it may send that many
    /// more (`crate::browser::ports::WINDOW`).
    PortAck { conn: u64, session: String, bytes: u64 },
    /// Connection `conn` is done with.
    PortClose { conn: u64, session: String },
    /// A question about agent session `session`'s folder (`json` a [`crate::workspace::Ask`]: its
    /// repository, or a commit of the agent's work pushed for review), answered by
    /// [`AgentMsg::Answer`]. Only to runners announcing [`CAP_WORKSPACE`]. Appended last: postcard
    /// encodes variants by index.
    Workspace { req: u64, session: String, json: String },
    /// CI: start or stop one of a pool's executors (JSON `crate::runner::pool::Ask`, docs/ci.md
    /// W13-R09). Only to runners announcing [`CAP_POOLS`]. Appended last: postcard encodes
    /// variants by index.
    Executor { json: String },
    /// The server has job `job`'s result ([`AgentMsg::JobFinished`]): the runner forgets it and
    /// the job's events. With no `job`, said as the server hears the runner's capabilities: it
    /// takes each event once (by its `seq`), so the runner may send them again after a reconnect.
    /// Only to runners announcing [`CAP_RECEIVED`]. Appended last: postcard encodes variants by
    /// index.
    Received { job: String },
    /// CI: take down a deployment this runner made (JSON `kiln_ci::wire::Undeploy`, docs/ci.md
    /// W15-R07): its environment, a preview, went. Only to runners announcing [`CAP_UNDEPLOY`].
    /// Appended last: postcard encodes variants by index.
    Undeploy { json: String },
    /// What this server can do, in 64 bits, as [`AgentMsg::Caps`]: sent after `Welcome` to a
    /// runner that announced [`CAP_WIRE`]. Appended last: postcard encodes variants by index.
    Caps { caps: u64 },
    /// A frame of the channel between the server and this runner, as [`AgentMsg::Wire`]. Appended
    /// last: postcard encodes variants by index.
    Wire(crate::wire::channel::Frame),
    /// The cluster group (docs/p2p.md, P2, on [`LANE_SYNC`]): as [`AgentMsg::Cluster`], to the
    /// runner's learner. Only to runners announcing [`CAP_CLUSTER`]. Appended last: postcard
    /// encodes variants by index.
    Cluster { json: String, #[serde(with = "wire_bytes")] raft: Vec<u8> },
    /// What the server's copy of each of this runner's agent sessions has: sent before `Welcome`
    /// to a runner that keeps the channel (as many of these as it takes), so a stream it starts
    /// (it started again, or the server lost its streams) sends only what the copy lacks
    /// (docs/wire.md, "Restarts"). Appended last: postcard encodes variants by index.
    Kept { sessions: Vec<KeptSession> },
    /// A message for agent session `session` (JSON [`crate::harness::model::Command`], a send or a
    /// skill run with its id), sent for the session's epoch `epoch` as the server last heard it: the
    /// session's inbox takes it once, refuses it if the session has left that epoch, and answers
    /// either way (CP-T3.2). Only to runners announcing [`CAP_INBOX`]. Appended last, after the
    /// wire's, the cluster group's and the restarts' `Kept` (CP-T3.2 landed after them): postcard
    /// encodes variants by index.
    HarnessSend { session: String, epoch: u64, json: String },
    /// What a person set from the server for the most agent sessions this machine has at work at
    /// once (JSON [`crate::harness::limit::Asked`]), over its config's; none set, its config's (or
    /// kiln's default) holds. Sent as the runner says [`CAP_AGENT_LIMIT`] and whenever it changes;
    /// the runner keeps it for its restarts. Appended last: postcard encodes variants by index.
    AgentLimit { json: String },

    /// The certificate for an [`AgentMsg::Identity`], or why there's none (JSON [`IdentityGiven`],
    /// docs/ci.md W27-R01). Only to runners announcing [`CAP_IDENTITY`]. Appended last: postcard
    /// encodes variants by index.
    Identity { json: String },
    /// Observe (`crate::observe`, on [`LANE_OBSERVE`]): as [`AgentMsg::Observe`]. Only to runners
    /// announcing [`CAP_OBSERVE`]. Appended last, after main's (deployed first): postcard encodes
    /// variants by index.
    Observe { json: String, #[serde(with = "wire_bytes")] bytes: Vec<u8> },
    /// This machine's headroom settings (JSON [`crate::headroom::Push`]): applied at once and kept
    /// for the runner's next start. Only to runners announcing [`CAP_HEADROOM`]. Appended last:
    /// postcard encodes variants by index.
    Headroom { json: String },
    /// A frame of this runner's the server couldn't read (`crate::wire::unread`): on which wire,
    /// what it was (never what it said), why, and how many more before it went untold (`folded`).
    /// Only to runners announcing [`CAP_UNREAD`]. Appended last, after identities', observe's and headroom's
    /// (`Identity`, `Observe`, `Headroom`): postcard encodes variants by index.
    Unread { wire: crate::wire::unread::Wire, what: String, code: crate::wire::unread::Code, why: String, folded: u64 },
    /// Reach (on [`LANE_REACH`]): a frame of this runner's the relay refused, about link `link` to
    /// runner `from`: why in a code from a closed set (`crate::reach::relay::Refusal`) and in words.
    /// To runners announcing [`CAP_UNREAD`], in place of [`ServerMsg::Reach`]'s `close`. Appended
    /// last: postcard encodes variants by index.
    ReachRefused { from: String, link: String, code: crate::reach::relay::Refusal, why: String },
    /// CI (docs/ci.md W26-R22): job `job`, running there, frozen where it runs (`frozen`: its
    /// steps' processes stopped, its job container paused, its time limit stopped) or let go on.
    /// Answered once done, or refused saying why. Only to runners announcing [`CAP_FREEZE`].
    /// Appended last: postcard encodes variants by index.
    Freeze { job: String, frozen: bool },
    /// The provenance kiln wrote of what leg `job` built for its attest step's report `nonce`
    /// (`payload` of `payload_type`, an in-toto statement), for the leg to sign as itself when it's
    /// of what the leg reported (docs/ci.md W27-R06); it answers [`AgentMsg::LegSignature`]. Only to
    /// runners announcing [`CAP_LEG_SIGNS`]. Appended last: postcard encodes variants by index.
    SignAsLeg { job: String, nonce: String, payload_type: String, #[serde(with = "wire_bytes")] payload: Vec<u8> },
    /// Work kiln's server handed one of the runner's agent sessions (docs/ci.md W27-R08; the
    /// Transfers plan's step 6): `{session, hand_on}`, the hand-on (a Sigstore bundle, as JSON) of a
    /// plan's step, a subagent's task or what a person handed off, whose receipt the runner
    /// process holding the session signs as the session's next turn starts (it takes the work up
    /// then) and sends ([`AgentMsg::Custody`]). Only to runners announcing [`CAP_CUSTODY`].
    /// Appended last, after main's `Freeze` (W26-R22, on main first): postcard encodes variants by
    /// index.
    Custody { json: String },
    /// Admission (docs/resilience.md R5): the server is over its admission limit, so this runner, which said
    /// [`AgentMsg::Admit`], is to close its link and dial again `after_us` microseconds from now, at a point it draws
    /// within `width_us` (its turn: one admission's time on the server). Until it closes, what it sends is let go;
    /// coming back at its turn it's admitted. Only to runners that said `Admit`. Appended last: postcard encodes
    /// variants by index.
    Later { after_us: u64, width_us: u64 },
    /// Admission, the server's drain (docs/resilience.md C3 step 5): the server is going down and expects to answer
    /// again `after_us` microseconds from now, this runner's turn among its runners at a point it draws within
    /// `width_us`; it closes its link, and dials then. Only to runners announcing [`CAP_ADMISSION`]. Appended last:
    /// postcard encodes variants by index.
    Back { after_us: u64, width_us: u64 },
    /// Archive/restore (attention plan 01a199e1b177752e84dad5dc990e6a15), acknowledged only after the session's
    /// durable record and process transition. Only to runners announcing [`CAP_HARNESS_ARCHIVE`]. Appended after
    /// main's `Later` and `Back`: postcard encodes variants by index.
    HarnessArchive { session: String, restore: bool, only_if_quiet: bool },
    /// Explicitly continue an archive in a new native conversation using kiln's saved history.
    /// [`CAP_HARNESS_ARCHIVE`]; appended after `HarnessArchive` to preserve variant indices.
    HarnessRestoreCopy { session: String },
    /// CI (docs/ci.md W05-R34): the answer to [`AgentMsg::Renew`] `seq`: each grant it named lives
    /// `lease_ms` from when the server took it, but those in `lost`, which aren't the runner's any
    /// more (lost, or granted again); `epoch` is the server's. Only to runners announcing
    /// [`CAP_LEASES`]. Appended last: postcard encodes variants by index.
    Renewed { seq: u64, lease_ms: u64, epoch: u64, lost: Vec<Grant> },
    /// CI: [`ServerMsg::Cancel`] naming the grant to stop (W05-R34): a runner running another of
    /// the leg's grants (a later attempt, or one granted again) lets that one be. Only to runners
    /// announcing [`CAP_LEASES`]. Appended last: postcard encodes variants by index.
    Stop { grant: Grant, reason: String },
    /// The features this server speaks, by name, as [`AgentMsg::Features`]: sent after
    /// [`ServerMsg::Caps`] to a runner whose [`AgentMsg::Caps`] says [`CAP_FEATURES`]. Only to
    /// runners announcing [`CAP_FEATURES`]. Appended last, after needs-engine's `Stop`: postcard
    /// encodes variants by index.
    Features { names: Vec<String> },
    /// Another runner's room as its admission last said it (docs/needs.md E5, AUDIT O1; JSON
    /// `crate::offers::Room`): `{runner, epoch, seq, room}`, passed on as the server heard it, for
    /// this runner's owner to choose where to probe by (`kiln_ci::place::owner::Owner::hint`). A
    /// hint, never a claim. Only to runners that named `offers` ([`feature::OFFERS`]), and only
    /// when a runner said a change that decides something. Appended last, after `Features`:
    /// postcard encodes variants by index.
    Offers { json: String },
    /// Own an agent session's start (docs/needs.md E5, AUDIT M4; JSON
    /// `crate::reach::place::SessionAsk`): place it as this runner's owner places its own runs,
    /// among the machines that can run its harness, answered by [`AgentMsg::Placed`] under `req`
    /// until it's told to go; or let go of it. Only to runners that named
    /// [`feature::SESSIONS`]. Appended last, after `Offers`: postcard encodes variants by index.
    Place { req: u64, json: String },
    /// This runner's rules for the copies of other runners' trees it keeps and the last ask to let
    /// go now (JSON `crate::reach::keep::Answer`, as a report's answer carries them), sent as they
    /// change: its keeper looks at once (docs/reach.md §5.1; goal 9). Only to runners that named
    /// [`feature::KEEP`]. Appended last, after `Place`: postcard encodes variants by index.
    Copies { json: String },
    /// Installed skills (JSON, `crate::skills::place::Manifest` as `manifest`): every package
    /// this machine lays out and which of its sessions has which, sent as they change and on
    /// every connect; or a folder to read for skills (`read`: `req`, `path`), answered by
    /// [`AgentMsg::Skills`] and [`AgentMsg::SkillFile`]. Only to runners that named
    /// [`feature::SKILLS`]. Appended last, after `Copies`: postcard encodes variants by index.
    Skills { json: String },
    /// A piece of a file of an installed package this runner asked for ([`AgentMsg::Skills`]
    /// `want`), at `offset`, by its SHA-256; `done` on the last. Only to runners that named
    /// [`feature::SKILLS`]. Appended last, after `Skills`: postcard encodes variants by index.
    SkillFile { sha256: String, offset: u64, #[serde(with = "wire_bytes")] data: Vec<u8>, done: bool },
    /// Authoritative durable transfer phase for the exact manifest, on Control. A receiver
    /// keeps its imported journal fenced until Committed. Only with mail-transfer.
    HarnessMailTransfer { json: String },
    /// [`ServerMsg::HarnessHistory`] for a person (JSON [`crate::aisessions::Asked`]): this machine's
    /// past sessions with those kept in that person's microVM volumes here, each saying so (kiln plan
    /// 01a1d2c16eb074f19cf7ae7f1025c0be step 5); answered by [`AgentMsg::HarnessHistory`]. Only to
    /// runners that named [`feature::HISTORY_VOLUMES`]. Appended last, after `HarnessMailTransfer`:
    /// postcard encodes variants by index.
    HarnessHistoryFor { req: u64, json: String },
    /// Retired (the person's decision of 2026-11-23: each agent session chooses its engine, and a runner
    /// has none). It carried what a runner's owner set on a server from before for how it ran new
    /// sessions, to runners that named `runner.engine` (kiln plan 01a1dd2e…, P2.3). Its place is kept,
    /// as postcard encodes variants by index and `AdoptPolicy` follows it: no server sends it, and a
    /// runner ignores it unread (`crate::wire::payload`).
    RunnerEngine { json: String },
    /// The room a hand-over's spool leaves on this runner's volume (JSON
    /// [`crate::harness::moving::stream::Told`]: the operator's floor, or none set; CP-T3.2). A
    /// runner takes no session over until it knows it, forgets it as its server drops, and heard
    /// it only with a transfer's offer (`HarnessMailTransfer`), which a move between machines
    /// doesn't make: every such move was refused. Only to runners that named
    /// [`feature::ADOPT_POLICY`], as they name it. Appended last, after `RunnerEngine`: postcard
    /// encodes variants by index.
    AdoptPolicy { json: String },
    /// Withdrawn: P7.1b's replay of a recorded session in a split's variant (the person, 2026-11-16: "Replays
    /// weren't and never were a part of experiments"). Its place is kept, as postcard encodes variants by index and
    /// `Prebuild` follows it; no server sends it, and a runner refuses it as a kind it doesn't know, answering its
    /// `req` why (`crate::wire::payload`).
    Replay { req: u64, json: String },
    /// Build an Agentfile ahead of its sessions (JSON `crate::agentfiles::prebuild::Ask`; kiln plan
    /// 01a1dd2e…, P4.5): its text at a version, for one of kiln's harnesses, with the secrets its
    /// build is given, built as a session of that harness here builds it, so the session that starts
    /// after it builds nothing; answered by [`AgentMsg::Prebuilt`] as it goes. Only to runners that
    /// named [`feature::PREBUILD`]. Appended last, after `Replay`: postcard encodes variants by
    /// index.
    Prebuild { json: String },
    /// The agent volumes this runner's microVMs' store keeps (JSON `crate::agentdefs::volumes::Ask`; kiln plan
    /// 01a1dd2e…, P6.2): those of the names asked, as its store reads them, or one cleared; answered by
    /// [`AgentMsg::Answer`] under `req` (`crate::agentdefs::volumes::Answer`). Only to runners that named
    /// [`feature::VOLUMES`]. Appended last, after `Prebuild`: postcard encodes variants by index.
    Volumes { req: u64, json: String },
    /// Which variables this runner's user has, by name, and where each is set (JSON
    /// `crate::harness::agentenv::Ask`; docs/agents.md, "Environments"); answered by
    /// [`AgentMsg::Answer`] under `req` (`crate::harness::agentenv::Answer`). Only to runners that
    /// named [`feature::AGENTENV`]. Appended last, after `Volumes`: postcard encodes variants by index.
    UserEnv { req: u64, json: String },
    /// A certificate in the runner's role (clientAuth alone, PEM) for this runner's key and name, reissued over its link in
    /// place of the one it connected with, which kiln's CA issued before machines' certificates held their role and which
    /// serves both sides (docs/agentic.md W10). The runner checks it ([`crate::pki::take_runner_role`]), keeps it, presents
    /// it from its link's next connection on, and says so ([`AgentMsg::RunnerRole`]). Only to runners that named
    /// [`feature::RUNNER_ROLE`]. Appended last, after `UserEnv`: postcard encodes variants by index.
    RunnerRole { cert_pem: String },
    /// CP-T3.2. The authorized API asks the current session leader to transfer after native staging.
    ConvoTransferOwnership { session: String, target: String, epoch: u64, digest: String },
    /// How this machine's managed install of a harness stands, or one started (JSON
    /// `crate::harness::agy_install::Ask`; agy-t3code A12 to A18): answered by [`AgentMsg::Answer`] under `req`
    /// (`crate::harness::agy_install::Answer`). Only to runners that named [`feature::HARNESS_INSTALL`]. Appended
    /// last, after `ConvoTransferOwnership`: postcard encodes variants by index.
    HarnessInstall { req: u64, json: String },
    /// This machine's Antigravity account (JSON `crate::harness::agy_account::Ask`; agy-t3code A26 to A30, A46): how it
    /// stands, a sign-in begun, followed, answered or cancelled, a sign-out, or its models read again; answered by
    /// [`AgentMsg::Answer`] under `req` (`crate::harness::agy_account::Answer`). It may carry a sign-in's API key or a
    /// person's answer to one: wiped once read, never logged. Only to runners that named
    /// [`feature::HARNESS_ACCOUNT`]. Appended last, after `HarnessInstall`: postcard encodes variants by index.
    HarnessAccount { req: u64, json: String },
}

/// What the server's copy of one agent session has of its events, said in digests
/// ([`ServerMsg::Kept`], `crate::wire::sums`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct KeptSession {
    pub session: String,
    /// The epoch its copy is of: a session that went on elsewhere since starts over whole.
    pub epoch: u64,
    /// Its newest event's number in the copy (0: it has none).
    pub seq: u64,
    /// Where its first run begins: its oldest event's number in the copy, or before it where a run
    /// of `run` begins (1, 1 + `run` …; an older server says its oldest event's number, and the
    /// runs begin there).
    pub from: u64,
    /// How many events a digest in `runs` covers.
    pub run: u64,
    /// A digest of each run of `run` events from `from` on (each of the copy's events numbered
    /// within it), up to the events `last` has one of each.
    pub runs: Vec<u64>,
    /// A digest of each of its newest events, through `seq` (0: the copy lacks that one).
    pub last: Vec<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(rename = "JobResources"))]
#[serde(deny_unknown_fields)]
pub struct Resources {
    #[serde(default)]
    pub cpu: Option<String>,
    #[serde(default)]
    pub memory: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct StepSpec {
    #[serde(default)]
    pub name: Option<String>,
    pub run: String,
    #[serde(default)]
    pub shell: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub working_directory: Option<String>,
    #[serde(default)]
    pub timeout_minutes: Option<u32>,
    #[serde(default)]
    pub continue_on_error: bool,
    /// Allocate a pseudo-terminal so tools emit colour and progress bars.
    #[serde(default)]
    pub tty: bool,
}

/// A concrete, matrix-expanded unit of work ready to be queued.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PlannedJob {
    /// `test` or `test (profile=release)`.
    pub key: String,
    /// Job id in the YAML.
    pub spec_id: String,
    pub display: String,
    pub needs: Vec<String>,
    pub labels: Vec<String>,
    pub image: Option<String>,
    pub toolchain: Option<String>,
    pub env: BTreeMap<String, String>,
    pub timeout_minutes: u32,
    pub retries: u32,
    pub exclusive: bool,
    pub resources: Resources,
    pub artifacts: Vec<String>,
    pub cache: Vec<String>,
    pub condition: Option<String>,
    /// What a runner's facts must meet for the job to go there ([`JobSpec::requires`]). Written even
    /// when empty: an assignment carries the job in postcard, which reads each field in turn, so one
    /// left out puts every field after it out of step and the runner refuses the job as malformed.
    /// Only a runner from before the CI work goes without it ([`PlannedJob::for_runner`]).
    #[serde(default)]
    pub requires: Vec<String>,
    pub steps: Vec<StepSpec>,
    /// Written without `requires`, for a runner that reads a job without it; never kept.
    #[serde(skip)]
    pub without_requires: bool,
}

impl PlannedJob {
    /// Wire-tombstone helper: legacy CI v1 job layout as a runner with capabilities `caps` reads it
    /// (append-only postcard layout preserved for older peers lacking [`CAP_CI2`]).
    pub fn for_runner(mut self, caps: u32) -> Self {
        self.without_requires = caps & CAP_CI2 == 0;
        self
    }

    /// Wire-tombstone helper: legacy CI v1 job layout for an assignee (`ephemeral` or `caps`).
    pub fn for_assignee(self, caps: u32, ephemeral: bool) -> Self {
        self.for_runner(if ephemeral { caps | CAP_CI2 } else { caps })
    }
}

// Append-only wire tombstone for `ServerMsg::Assign` (index 2): fields serialized in exact order
// matching derived `Deserialize` so older peers keep decoding cleanly.
impl Serialize for PlannedJob {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut j = s.serialize_struct("PlannedJob", 16 + usize::from(!self.without_requires))?;
        j.serialize_field("key", &self.key)?;
        j.serialize_field("spec_id", &self.spec_id)?;
        j.serialize_field("display", &self.display)?;
        j.serialize_field("needs", &self.needs)?;
        j.serialize_field("labels", &self.labels)?;
        j.serialize_field("image", &self.image)?;
        j.serialize_field("toolchain", &self.toolchain)?;
        j.serialize_field("env", &self.env)?;
        j.serialize_field("timeout_minutes", &self.timeout_minutes)?;
        j.serialize_field("retries", &self.retries)?;
        j.serialize_field("exclusive", &self.exclusive)?;
        j.serialize_field("resources", &self.resources)?;
        j.serialize_field("artifacts", &self.artifacts)?;
        j.serialize_field("cache", &self.cache)?;
        j.serialize_field("condition", &self.condition)?;
        if self.without_requires {
            j.skip_field("requires")?;
        } else {
            j.serialize_field("requires", &self.requires)?;
        }
        j.serialize_field("steps", &self.steps)?;
        j.end()
    }
}

/// Deprecated wire tombstone for legacy CI v1 (`ServerMsg::Assign`, variant index 2). Never renumber.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Assignment {
    pub job_id: String,
    pub run_id: String,
    pub repo: String,
    pub clone_url: String,
    pub sha: String,
    pub branch: String,
    pub event: String,
    pub run_number: i64,
    pub attempt: u32,
    pub spec: PlannedJob,
    /// Already resolved secrets; masked from logs by the agent.
    pub secrets: Vec<(String, String)>,
    /// Bearer token scoped to this job for the source tarball and artifact upload endpoints.
    pub job_token: String,
    /// Base URL of the server HTTP API.
    pub server_url: String,
}

/// One chunk of output for a job's step.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LogChunk {
    pub job: String,
    pub idx: u32,
    #[serde(with = "wire_bytes")]
    pub data: Vec<u8>,
}


/// A `Vec<u8>` field of a message, written and read whole as postcard's bytes (goal 9, plan 01a1a87b2cec
/// step 3): the same bytes on the wire as the sequence of `u8` serde makes of a `Vec<u8>` without it (a
/// varint length, then each byte as itself), so a peer of any build reads either (`tests`,
/// `bytes_fields_keep_the_wire`); and read and written with one copy rather than a call a byte, which held
/// the shards that read runners' frames and wrote the server's (the lab's calm baseline, research f21).
pub(crate) mod wire_bytes {
    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(v)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        d.deserialize_byte_buf(Bytes)
    }

    /// Bytes as postcard gives them (whole), or a sequence of `u8` as a format that has no bytes gives
    /// them (JSON's array of numbers).
    struct Bytes;

    impl<'de> serde::de::Visitor<'de> for Bytes {
        type Value = Vec<u8>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("bytes")
        }

        fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> Result<Vec<u8>, E> {
            Ok(v.to_vec())
        }

        fn visit_byte_buf<E: serde::de::Error>(self, v: Vec<u8>) -> Result<Vec<u8>, E> {
            Ok(v)
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<u8>, A::Error> {
            // Not sized from the sequence's word of its length: that's the sender's to say.
            let mut out = Vec::new();
            while let Some(b) = seq.next_element::<u8>()? {
                out.push(b);
            }
            Ok(out)
        }
    }
}

/// A name a message carries that its maker shares where it keeps it (`Arc<str>`; goal 9, plan 01a1a87b2cec step 3): text on
/// the wire, as a `String` is, so a peer of any build reads either; read into one block, as a `String` is (serde's own
/// `Arc<str>` reads a `Box<str>` first and copies it into another).
pub(crate) mod shared_str {
    use std::sync::Arc;

    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &str, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(v)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Arc<str>, D::Error> {
        d.deserialize_str(Text)
    }

    struct Text;

    impl serde::de::Visitor<'_> for Text {
        type Value = Arc<str>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("text")
        }

        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Arc<str>, E> {
            Ok(Arc::from(v))
        }
    }
}

/// `v` as postcard writes it, into one buffer the size it comes to (goal 9, plan 01a1a87b2cec step 5): measured
/// first (a walk that adds up lengths, a byte string's or a text's at once), then written once. Written into a buffer
/// that grew as it went, a message was copied again at each doubling: in rt7's calm profile half of what the cluster
/// loop cost its shard was growing the buffers its learners' entries were encoded into.
pub fn encode<T: Serialize>(v: &T) -> anyhow::Result<Vec<u8>> {
    let size = postcard::experimental::serialized_size(v).map_err(|e| anyhow::anyhow!("encode: {e}"))?;
    postcard::serialize_with_flavor::<T, Exact, Vec<u8>>(v, Exact(Vec::with_capacity(size))).map_err(|e| anyhow::anyhow!("encode: {e}"))
}

/// JSON room inside a Harness message, including the maximum postcard length prefix.
pub(crate) fn harness_json_room(session: &str, cap: usize) -> usize {
    if session.len() > cap { return 0 }
    let empty = AgentMsg::Harness { session: session.to_owned(), json: String::new() };
    let overhead = postcard::experimental::serialized_size(&empty).unwrap_or(cap);
    let length = postcard::experimental::serialized_size(&cap).unwrap_or(cap);
    cap.saturating_sub(overhead).saturating_sub(length)
}

/// postcard's output as one buffer made the size it will come to ([`encode`]).
struct Exact(Vec<u8>);

impl postcard::ser_flavors::Flavor for Exact {
    type Output = Vec<u8>;

    fn try_push(&mut self, b: u8) -> postcard::Result<()> {
        self.0.push(b);
        Ok(())
    }

    fn try_extend(&mut self, b: &[u8]) -> postcard::Result<()> {
        self.0.extend_from_slice(b);
        Ok(())
    }

    fn finalize(self) -> postcard::Result<Vec<u8>> {
        Ok(self.0)
    }
}

/// Why a frame couldn't be read ([`read`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unreadable {
    /// Its variant's index is past the `known` variants this build has: a newer peer's.
    Unknown { index: u64, known: usize },
    /// It isn't one: cut short, bytes left over, or otherwise unreadable. `variant`: its variant's
    /// index, when that much could be read.
    Malformed { variant: Option<u64>, why: String },
}

impl Unreadable {
    pub fn code(&self) -> crate::wire::unread::Code {
        match self {
            Unreadable::Unknown { .. } => crate::wire::unread::Code::Unknown,
            Unreadable::Malformed { .. } => crate::wire::unread::Code::Malformed,
        }
    }

    /// What it was, as `crate::wire::unread::Unread` says it: its variant, never what it said.
    pub fn what(&self) -> String {
        match self {
            Unreadable::Unknown { index, .. } | Unreadable::Malformed { variant: Some(index), .. } => format!("variant {index}"),
            Unreadable::Malformed { variant: None, .. } => "a frame".to_owned(),
        }
    }

    /// Why, of a frame that was to be an `of`.
    pub fn why(&self, of: &str) -> String {
        match self {
            Unreadable::Unknown { known, .. } => format!("{of} has {known} variants"),
            Unreadable::Malformed { why, .. } => why.clone(),
        }
    }
}

/// A frame read whole into `T`, an enum of `variants()` variants (postcard), or why it couldn't
/// be: a variant this build doesn't know (its index past them), or bytes that aren't one, or that
/// are one with more after it.
pub fn read<'a, T: Deserialize<'a>>(b: &'a [u8], variants: impl FnOnce() -> usize) -> Result<T, Unreadable> {
    // A test build's frame made unreadable comes marked (`crate::net::MARK`): the mark comes off,
    // and it's said.
    #[cfg(any(test, feature = "chaos"))]
    let b = crate::net::unmarked(b);
    let variant = varint(b);
    match postcard::take_from_bytes::<T>(b) {
        Ok((m, [])) => Ok(m),
        Ok((_, rest)) => Err(Unreadable::Malformed { variant, why: format!("{} bytes left over", rest.len()) }),
        Err(e) => {
            let known = variants();
            match variant {
                Some(index) if usize::try_from(index).ok().is_none_or(|i| i >= known) => Err(Unreadable::Unknown { index, known }),
                _ => Err(Unreadable::Malformed { variant, why: unreadable(&e) }),
            }
        }
    }
}

/// A frame read whole into `T`, a message that isn't an enum ([`LogChunk`]), or why it couldn't be.
pub fn read_whole<'a, T: Deserialize<'a>>(b: &'a [u8]) -> Result<T, Unreadable> {
    #[cfg(any(test, feature = "chaos"))]
    let b = crate::net::unmarked(b);
    match postcard::take_from_bytes::<T>(b) {
        Ok((m, [])) => Ok(m),
        Ok((_, rest)) => Err(Unreadable::Malformed { variant: None, why: format!("{} bytes left over", rest.len()) }),
        Err(e) => Err(Unreadable::Malformed { variant: None, why: unreadable(&e) }),
    }
}

/// A runner's frame, read ([`read`]).
pub fn read_agent(b: &[u8]) -> Result<AgentMsg, Unreadable> {
    read(b, || crate::wire::agent_classes().len())
}

/// The server's frame, read ([`read`]).
pub fn read_server(b: &[u8]) -> Result<ServerMsg, Unreadable> {
    read(b, || crate::wire::server_classes().len())
}

/// A channel item's frame as its bytes hold it ([`item_at`]).
pub(crate) struct ItemAt<'a> {
    pub stream: &'a str,
    pub seq: crate::wire::channel::Seq,
    pub low: crate::wire::channel::Seq,
    /// The message it carries, as its wire encodes it: the frame's bytes from `at` to its end.
    pub body: &'a [u8],
    pub at: usize,
}

/// `b` as a channel item's frame, `AgentMsg::Wire(Frame::Item { .. })` read whole (nothing left over), each field where it
/// lies in it, nothing copied; none for any other frame, or one that isn't read so (`read_agent` reads or refuses those). The
/// hub's loop reads an item's head so, and the message it carries where it lies (`crate::wire::payload::read_item`; goal 9,
/// plan 01a1a87b2cec step 3).
pub(crate) fn item_at(b: &[u8]) -> Option<ItemAt<'_>> {
    let tags = in_place()?;
    let ((wire, item), rest) = postcard::take_from_bytes::<(u32, u32)>(b).ok()?;
    if wire != tags.wire || item != tags.item {
        return None;
    }
    let ((stream, seq, low, body), left) = postcard::take_from_bytes::<(&str, u64, u64, &[u8])>(rest).ok()?;
    left.is_empty().then_some(ItemAt { stream, seq, low, body, at: b.len().saturating_sub(body.len()) })
}

/// An agent session's update as its frame's bytes hold it ([`harness_at`]).
pub(crate) struct HarnessAt<'a> {
    pub session: &'a str,
    /// Its JSON, not yet read as text: the frame's bytes from `at` to its end.
    pub json: &'a [u8],
    pub at: usize,
}

/// `b` as an agent session's update, `AgentMsg::Harness { .. }` read whole (nothing left over), each field where it lies in
/// it, nothing copied and its JSON not yet read as text; none for any other frame, or one that isn't read so (`read_agent`
/// reads or refuses those). Its JSON is read where it lies (`crate::wire::payload`'s `read_update`).
pub(crate) fn harness_at(b: &[u8]) -> Option<HarnessAt<'_>> {
    let tags = in_place()?;
    let (variant, rest) = postcard::take_from_bytes::<u32>(b).ok()?;
    if variant != tags.harness {
        return None;
    }
    let ((session, json), left) = postcard::take_from_bytes::<(&str, &[u8])>(rest).ok()?;
    left.is_empty().then_some(HarnessAt { session, json, at: b.len().saturating_sub(json.len()) })
}

/// The variants a frame read in place is known by ([`item_at`], [`harness_at`]): `AgentMsg::Harness`'s index on the wire,
/// `AgentMsg::Wire`'s, and `Frame::Item`'s inside a `Wire`.
struct InPlace {
    harness: u32,
    wire: u32,
    item: u32,
}

/// [`InPlace`], read once off a message of each kind as postcard writes it (its variant index, a varint), so it's
/// what the types say; none where one couldn't be written.
fn in_place() -> Option<&'static InPlace> {
    static TAGS: std::sync::OnceLock<Option<InPlace>> = std::sync::OnceLock::new();
    TAGS.get_or_init(|| {
        let update = encode(&AgentMsg::Harness { session: String::new(), json: String::new() }).ok()?;
        let item = encode(&AgentMsg::Wire(crate::wire::channel::Frame::Item { stream: String::new(), seq: 0, low: 0, body: Vec::new() })).ok()?;
        let (harness, _) = postcard::take_from_bytes::<u32>(&update).ok()?;
        let ((wire, item), _) = postcard::take_from_bytes::<(u32, u32)>(&item).ok()?;
        Some(InPlace { harness, wire, item })
    })
    .as_ref()
}

/// Why postcard couldn't read a frame, as an `Unread` says it.
fn unreadable(e: &postcard::Error) -> String {
    match e {
        postcard::Error::DeserializeUnexpectedEnd => "cut short".to_owned(),
        e => e.to_string(),
    }
}

/// The varint `b` starts with: a postcard enum's variant index, when it has one.
fn varint(b: &[u8]) -> Option<u64> {
    let mut v: u64 = 0;
    for (i, byte) in b.iter().take(10).enumerate() {
        v |= u64::from(byte & 0x7f) << (7 * i);
        if byte & 0x80 == 0 {
            return Some(v);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame as postcard reads it, bytes left over or not: what these tests compare with what was
    /// encoded. What the server and a runner read goes through `read` (`read_agent`, `read_server`).
    fn decode<'a, T: Deserialize<'a>>(b: &'a [u8]) -> anyhow::Result<T> {
        postcard::from_bytes(b).map_err(|e| anyhow::anyhow!("decode: {e}"))
    }

    /// Goal 9, plan 01a1a87b2cec step 5: a message is written once into a buffer the size it comes to, the same bytes
    /// postcard writes into one that grows: a learner's entry with its raft bytes, an empty one, and a small frame.
    #[test]
    fn g9_s5_a_message_is_written_once_into_its_size() -> anyhow::Result<()> {
        let raft: Vec<u8> = (0..70_000_u32).map(|i| u8::try_from(i % 251).unwrap_or(0)).collect();
        for m in [ServerMsg::Cluster { json: "{\"t\":\"append\"}".into(), raft }, ServerMsg::Cluster { json: String::new(), raft: Vec::new() }] {
            let once = encode(&m)?;
            anyhow::ensure!(once == postcard::to_allocvec(&m)?, "the same bytes");
            anyhow::ensure!(once.capacity() == once.len(), "{} bytes in a buffer of {}", once.len(), once.capacity());
        }
        let caps = AgentMsg::Caps { caps: CAP_WIRE };
        let small = encode(&caps)?;
        anyhow::ensure!(small == postcard::to_allocvec(&caps)? && small.capacity() == small.len(), "{small:?}");
        Ok(())
    }

    /// Goal 9, plan 01a1a87b2cec step 5: a channel item's body, written as bytes, is the same on the wire as the
    /// sequence of `u8` it was, at each length where its varint grows, alone and inside `AgentMsg::Wire` as a
    /// runner sends it; each shape reads the other's, and their JSON is the same.
    #[test]
    fn g9_s5_a_channel_items_body_keeps_the_wire() -> anyhow::Result<()> {
        use crate::wire::channel::{Frame, Seq};
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        enum Old {
            Item { stream: String, seq: Seq, low: Seq, body: Vec<u8> },
        }
        for len in [0_usize, 1, 127, 128, 16_383, 16_384] {
            let body: Vec<u8> = (0..len).map(|i| u8::try_from(i % 251).unwrap_or(0)).collect();
            let new = Frame::Item { stream: "s:s1#7.0".into(), seq: 9, low: 4, body: body.clone() };
            let old = Old::Item { stream: "s:s1#7.0".into(), seq: 9, low: 4, body };
            let (n, o) = (encode(&new)?, encode(&old)?);
            anyhow::ensure!(n == o, "{len} bytes: {} and {} on the wire", n.len(), o.len());
            anyhow::ensure!(decode::<Frame>(&o)? == new && decode::<Old>(&n)? == old, "{len} bytes didn't read back");
            anyhow::ensure!(serde_json::to_string(&new)? == serde_json::to_string(&old)?, "{len} bytes in JSON");
            match read_agent(&encode(&AgentMsg::Wire(new.clone()))?).map_err(|e| anyhow::anyhow!("{}", e.why("AgentMsg")))? {
                AgentMsg::Wire(f) => anyhow::ensure!(f == new, "{len} bytes in AgentMsg::Wire"),
                _ => anyhow::bail!("read back as another message"),
            }
        }
        Ok(())
    }

    /// Goal 9, plan 01a1a87b2cec step 3: a `Vec<u8>` field written as bytes (`wire_bytes`) is the same on the
    /// wire as one written as a sequence of `u8`, at each length where its varint grows, and each shape reads
    /// the other's; in JSON both are an array of numbers. So is a message: a frame the old shape of
    /// `AgentMsg::Convo` wrote reads as the new one.
    #[test]
    fn g9_s3_bytes_fields_keep_the_wire() -> anyhow::Result<()> {
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        struct Seq {
            a: String,
            data: Vec<u8>,
            b: u64,
        }
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        struct Whole {
            a: String,
            #[serde(with = "super::wire_bytes")]
            data: Vec<u8>,
            b: u64,
        }
        for len in [0_usize, 1, 127, 128, 16_383, 16_384, 2_097_151, 2_097_152] {
            let data: Vec<u8> = (0..len).map(|i| u8::try_from(i % 251).unwrap_or(0)).collect();
            let (seq, whole) = (Seq { a: "x".into(), data: data.clone(), b: 7 }, Whole { a: "x".into(), data, b: 7 });
            let (s, w) = (encode(&seq)?, encode(&whole)?);
            anyhow::ensure!(s == w, "{len} bytes: {} and {} bytes on the wire", s.len(), w.len());
            anyhow::ensure!(decode::<Whole>(&s)? == whole && decode::<Seq>(&w)? == seq, "{len} bytes didn't read back");
            let json = serde_json::to_string(&seq)?;
            anyhow::ensure!(json == serde_json::to_string(&whole)? && serde_json::from_str::<Whole>(&json)? == whole, "{len} bytes in JSON");
        }
        // A whole message: the frame an old peer writes, as postcard writes a variant (its index, then its
        // fields in order), reads as the new type, and the new type writes the same frame.
        #[derive(Serialize)]
        enum Old {
            Convo { json: String, data: Vec<u8> },
        }
        let (json, data) = ("{}".to_owned(), vec![1_u8, 2, 3, 200]);
        let mut frame = encode(&Old::Convo { json: json.clone(), data: data.clone() })?;
        // `Old`'s index is 0: the frame takes `AgentMsg::Convo`'s instead, the varint postcard writes.
        let index = encode(&AgentMsg::Convo { json: json.clone(), data: data.clone() })?;
        let tail = frame.split_off(1);
        anyhow::ensure!(index.ends_with(&tail), "the fields differ on the wire");
        match read_agent(&index).map_err(|e| anyhow::anyhow!("{}", e.why("AgentMsg")))? {
            AgentMsg::Convo { json: j, data: d } => anyhow::ensure!(j == json && d == data, "read back as {j:?} {d:?}"),
            _ => anyhow::bail!("read back as another message"),
        }
        Ok(())
    }

    /// Goal 9, plan 01a1a87b2cec step 3: a channel answer's stream name, shared where its receiver keeps it (`shared_str`),
    /// is the same on the wire and in JSON as the `String` it was, each shape reads the other's, and read off the wire it's
    /// one block, as a `String`'s is (serde's own `Arc<str>` makes two).
    #[test]
    fn g9_s3_a_shared_name_keeps_the_wire_and_reads_into_one_block() -> anyhow::Result<()> {
        use crate::wire::channel::{Frame, Has, Nack, Refusal, Seq};
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        struct Old {
            stream: String,
            upto: Seq,
            nacks: Vec<Nack>,
        }
        let nacks = vec![Nack { seq: 8, code: Refusal::Unknown, why: "gone".into() }];
        let new = Has { stream: "s:s1#7.0".into(), upto: 9, nacks: nacks.clone() };
        let old = Old { stream: "s:s1#7.0".into(), upto: 9, nacks };
        let (n, o) = (encode(&new)?, encode(&old)?);
        anyhow::ensure!(n == o, "{} and {} bytes on the wire", n.len(), o.len());
        anyhow::ensure!(decode::<Has>(&o)? == new && decode::<Old>(&n)? == old, "didn't read back");
        let json = serde_json::to_string(&new)?;
        anyhow::ensure!(json == serde_json::to_string(&old)? && serde_json::from_str::<Has>(&json)? == new, "in JSON: {json}");
        let answer = encode(&Frame::Ack(Has { stream: "s:s1#7.0".into(), upto: 9, nacks: Vec::new() }))?;
        let before = crate::os::counted::made();
        let read = decode::<Frame>(&answer)?;
        let made = crate::os::counted::made().blocks - before.blocks;
        drop(read);
        anyhow::ensure!(made == 1, "its name read into {made} blocks");
        Ok(())
    }

    #[test]
    fn roundtrip() -> anyhow::Result<()> {
        let m = AgentMsg::StepFinished {
            job: "j".into(),
            idx: 3,
            status: Status::Failed,
            exit_code: Some(2),
        };
        let b = encode(&m)?;
        assert_eq!(decode::<AgentMsg>(&b)?, m);
        assert!(decode::<AgentMsg>(&[0xff, 0xff, 0xff]).is_err());
        Ok(())
    }

    #[test]
    fn w05_r22_an_assignment_reaches_its_runner_whether_its_job_requires_anything_or_not() -> anyhow::Result<()> {
        // Append-only wire tombstone: ServerMsg::Assign stays variant index 2, CAP_CI2 stays bit 10.
        assert_eq!(CAP_CI2, 1 << 10);
        let step = |run: &str| StepSpec { run: run.into(), ..StepSpec::default() };
        let jobs = vec![
            PlannedJob { key: "any".into(), spec_id: "any".into(), display: "any".into(), labels: vec!["k8s".into()], timeout_minutes: 60, steps: vec![step("x")], ..PlannedJob::default() },
            PlannedJob { key: "linux".into(), spec_id: "linux".into(), display: "linux".into(), labels: vec!["k8s".into()], timeout_minutes: 60, requires: vec!["os == linux".into()], steps: vec![step("y")], ..PlannedJob::default() },
        ];
        let assign = |spec: PlannedJob| {
            ServerMsg::Assign(Box::new(Assignment {
                job_id: "j".into(),
                run_id: "r".into(),
                repo: "o/r".into(),
                clone_url: String::new(),
                sha: "0".repeat(40),
                branch: "main".into(),
                event: "push".into(),
                run_number: 7,
                attempt: 0,
                spec,
                secrets: vec![("K".into(), "v".into())],
                job_token: "t".into(),
                server_url: "http://kiln".into(),
            }))
        };
        for spec in &jobs {
            let m = assign(spec.clone().for_runner(CAP_CI2));
            let enc = encode(&m)?;
            assert_eq!(enc.first(), Some(&2u8), "ServerMsg::Assign must stay variant index 2");
            assert_eq!(decode::<ServerMsg>(&enc)?, m);
            // The store keeps the job as JSON, and reads one kept before `requires` was.
            assert_eq!(&serde_json::from_str::<PlannedJob>(&serde_json::to_string(spec)?)?, spec);
            let mut before = serde_json::to_value(spec)?;
            if let Some(o) = before.as_object_mut() {
                o.remove("requires");
            }
            assert!(serde_json::from_value::<PlannedJob>(before)?.requires.is_empty());
        }
        // A runner from before the CI work (W22-AC09's mixed fleet, a kiln of edc9ae8) reads a job
        // that requires nothing as it always did: every field but `requires`, nothing left over.
        #[derive(Deserialize)]
        #[allow(dead_code, reason = "read only for its layout")]
        struct OldJob {
            key: String,
            spec_id: String,
            display: String,
            needs: Vec<String>,
            labels: Vec<String>,
            image: Option<String>,
            toolchain: Option<String>,
            env: std::collections::BTreeMap<String, String>,
            timeout_minutes: u32,
            retries: u32,
            exclusive: bool,
            resources: Resources,
            artifacts: Vec<String>,
            cache: Vec<String>,
            condition: Option<String>,
            steps: Vec<StepSpec>,
        }
        #[derive(Deserialize)]
        #[allow(dead_code, reason = "read only for its layout")]
        struct OldAssignment {
            job_id: String,
            run_id: String,
            repo: String,
            clone_url: String,
            sha: String,
            branch: String,
            event: String,
            run_number: i64,
            attempt: u32,
            spec: OldJob,
            secrets: Vec<(String, String)>,
            job_token: String,
            server_url: String,
        }
        let any = jobs.iter().find(|j| j.requires.is_empty()).cloned().ok_or_else(|| anyhow::anyhow!("no job that requires nothing"))?;
        let (old, new) = (encode(&assign(any.clone().for_runner(0)))?, encode(&assign(any.for_runner(CAP_CI2)))?);
        assert_eq!(old.first(), new.first(), "the same variant");
        let (a, rest) = postcard::take_from_bytes::<OldAssignment>(old.get(1..).unwrap_or_default())?;
        assert!(rest.is_empty(), "{} bytes past the assignment", rest.len());
        assert_eq!((a.spec.key.as_str(), a.spec.steps.len(), a.secrets.len(), a.server_url.as_str()), ("any", 1, 1, "http://kiln"));
        Ok(())
    }

    /// W05-R22 wire-tombstone layout check: `PlannedJob::for_assignee` keeps the full postcard
    /// layout with `requires` for newer peers and the pre-`CAP_CI2` layout without `requires`.
    #[test]
    fn w05_r22_a_job_pod_reads_its_assignment_whole() -> anyhow::Result<()> {
        let step = |name: Option<&str>, run: &str| StepSpec { name: name.map(str::to_owned), run: run.into(), ..StepSpec::default() };
        let jobs = vec![
            PlannedJob {
                key: "rust".into(), spec_id: "rust".into(), display: "rust".into(), labels: vec!["k8s".into()],
                toolchain: Some("rust".into()), timeout_minutes: 60,
                resources: Resources { cpu: Some("2".into()), memory: Some("16Gi".into()) },
                steps: vec![step(Some("clippy"), "cargo clippy"), step(Some("test"), "cargo test")],
                ..PlannedJob::default()
            },
            PlannedJob {
                key: "ui".into(), spec_id: "ui".into(), display: "ui".into(), labels: vec!["k8s".into()],
                toolchain: Some("node".into()), timeout_minutes: 60,
                steps: vec![step(None, "npm ci"), step(None, "npm run lint")],
                ..PlannedJob::default()
            },
            PlannedJob {
                key: "linux".into(), spec_id: "linux".into(), display: "linux".into(), labels: vec!["k8s".into()],
                timeout_minutes: 60, requires: vec!["os == linux".into()],
                steps: vec![step(None, "uname")],
                ..PlannedJob::default()
            },
        ];
        assert_eq!(jobs.len(), 3);
        let assign = |spec: PlannedJob| {
            ServerMsg::Assign(Box::new(Assignment {
                job_id: "j".into(),
                run_id: "r".into(),
                repo: "o/r".into(),
                clone_url: String::new(),
                sha: "0".repeat(40),
                branch: "main".into(),
                event: "push".into(),
                run_number: 7,
                attempt: 0,
                spec,
                secrets: vec![("K".into(), "v".into())],
                job_token: "t".into(),
                server_url: "http://kiln".into(),
            }))
        };
        for spec in &jobs {
            let read = decode::<ServerMsg>(&encode(&assign(spec.clone().for_assignee(0, true)))?)?;
            let ServerMsg::Assign(a) = read else { anyhow::bail!("{} came back as another message", spec.key) };
            assert_eq!((&a.spec.key, &a.spec.steps, &a.spec.requires), (&spec.key, &spec.steps, &spec.requires), "{} as its pod reads it", spec.key);
            assert_eq!((a.secrets.len(), a.server_url.as_str()), (1, "http://kiln"), "{}: the fields after the job", spec.key);
            let before = decode::<ServerMsg>(&encode(&assign(spec.clone().for_runner(0)))?);
            assert!(!matches!(&before, Ok(m) if m == &assign(spec.clone())), "{}: read whole without `requires`", spec.key);
        }
        let any = jobs.iter().find(|j| j.key == "ui").cloned().ok_or_else(|| anyhow::anyhow!("no ui"))?;
        assert_eq!(encode(&assign(any.clone().for_assignee(0, false)))?, encode(&assign(any.clone().for_runner(0)))?);
        assert_eq!(encode(&assign(any.clone().for_assignee(CAP_CI2, false)))?, encode(&assign(any.for_runner(CAP_CI2)))?);
        Ok(())
    }

    #[test]
    fn appended_variants_keep_their_indexes() -> anyhow::Result<()> {
        // Older peers decode by variant index: the new ones must come after every existing one.
        let i = encode(&AgentMsg::Instance(InstanceHello { id: "main".into(), created_at: 0, pid: 7 }))?;
        let h = encode(&AgentMsg::HarnessInventory { json: String::new() })?;
        assert!(i.first() > h.first(), "Instance must be appended after HarnessInventory");
        let r = encode(&ServerMsg::Retire { instance: "legacy".into() })?;
        let c = encode(&ServerMsg::HarnessClose { session: String::new() })?;
        assert!(r.first() > c.first(), "Retire must be appended after HarnessClose");
        assert_eq!(decode::<ServerMsg>(&r)?, ServerMsg::Retire { instance: "legacy".into() });
        let b = encode(&AgentMsg::Build { build: "abc".into(), caps: CAP_UPGRADE })?;
        assert!(b.first() > i.first(), "Build must be appended after Instance");
        let d = encode(&AgentMsg::UpgradeDone { job: "j".into(), ok: true, error: None })?;
        assert!(d.first() > b.first());
        let u = encode(&ServerMsg::Upgrade { job: "j".into(), path: "/dl/kiln/x".into(), sha256: "00".into(), size: 1 })?;
        assert!(u.first() > r.first(), "Upgrade must be appended after Retire");
        Ok(())
    }

    /// W27-R05, R06: a leg's signed results and its signature of provenance come after every
    /// older variant, and the server's ask after its own; an older peer never gets them (they go
    /// only to one announcing CAP_LEG_SIGNS).
    #[test]
    fn w27_r05_leg_signing_is_appended_after_every_older_variant() -> anyhow::Result<()> {
        let last = encode(&AgentMsg::LinkUnread { from: "mac".into(), link: "L1".into(), what: String::new(), code: crate::wire::unread::Code::Unknown, why: String::new() })?;
        let results = AgentMsg::LegResults { job: "j".into(), bundles: "[]".into() };
        let signature = AgentMsg::LegSignature { job: "j".into(), nonce: "n".into(), bundle: None, error: Some("no attest report".into()) };
        for (m, after) in [(results, 1u8), (signature, 2)] {
            let b = encode(&m)?;
            assert_eq!(b.first().copied(), last.first().map(|i| i + after), "{m:?}");
            assert_eq!(decode::<AgentMsg>(&b)?, m);
        }
        let freeze = encode(&ServerMsg::Freeze { job: "j".into(), frozen: true })?;
        let ask = ServerMsg::SignAsLeg { job: "j".into(), nonce: "n".into(), payload_type: kiln_ci::attest::PAYLOAD_TYPE.into(), payload: b"{}".to_vec() };
        let b = encode(&ask)?;
        assert_eq!(b.first().copied(), freeze.first().map(|i| i + 1));
        assert_eq!(decode::<ServerMsg>(&b)?, ask);
        assert_eq!((last.first(), b.first()), (Some(&57), Some(&65)), "after main's LinkUnread (57), ReachRefused (63) and Freeze (64)");
        assert!(CAP_LEG_SIGNS.is_power_of_two() && CAP_LEG_SIGNS > CAP_AGENT_GIT && CAP_LEG_SIGNS > CAP_CHANGES_PATCH && CAP_LEG_SIGNS & (CAP_UNREAD | CAP_WORKSPACE_COMMITS | CAP_WORKSPACE_COMPARE | CAP_FREEZE) == 0);
        assert!(CAP_AGENT_GIT.is_power_of_two() && CAP_AGENT_GIT & (CAP_UNREAD | CAP_WORKSPACE_COMMITS | CAP_WORKSPACE_COMPARE | CAP_FREEZE) == 0, "W27's bits are none of main's");
        Ok(())
    }

    #[test]
    fn the_channel_is_appended_after_every_older_variant() -> anyhow::Result<()> {
        use crate::wire::channel::{Frame, Has, Nack, Refusal};
        // AgentMsg had 45 variants (Undeployed last, 44) and ServerMsg 53 (Undeploy last, 52):
        // an older peer skips what comes after.
        let undeployed = encode(&AgentMsg::Undeployed { json: String::new() })?;
        let undeploy = encode(&ServerMsg::Undeploy { json: String::new() })?;
        assert_eq!((undeployed.first(), undeploy.first()), (Some(&44), Some(&52)));
        let frames = [
            Frame::Item { stream: "cmd".into(), seq: 3, low: 2, body: vec![1, 2, 3] },
            Frame::Ack(Has { stream: "cmd".into(), upto: 3, nacks: vec![Nack { seq: 2, code: Refusal::Unknown, why: "gone".into() }] }),
            Frame::Want { stream: "cmd".into(), from: 2 },
            Frame::Have(vec![Has { stream: "s:x#1".into(), upto: 9, nacks: Vec::new() }]),
        ];
        let agent = [(AgentMsg::Caps { caps: CAP_WIRE | u64::from(CAP_UPGRADE) }, 45u8)].into_iter().chain(frames.iter().cloned().map(|f| (AgentMsg::Wire(f), 46)));
        for (m, idx) in agent {
            let b = encode(&m)?;
            assert_eq!(b.first(), Some(&idx), "{m:?} is AgentMsg variant {idx} on the wire");
            assert_eq!(decode::<AgentMsg>(&b)?, m);
            assert!(decode::<AgentMsg>(b.get(..b.len() - 1).unwrap_or_default()).is_err(), "a cut-off frame is an error");
        }
        let kept = ServerMsg::Kept { sessions: vec![KeptSession { session: "s".into(), epoch: 2, seq: 40, from: 1, run: 64, runs: Vec::new(), last: vec![7; 40] }] };
        let server = [(ServerMsg::Caps { caps: CAP_WIRE }, 53u8)].into_iter().chain(frames.into_iter().map(|f| (ServerMsg::Wire(f), 54))).chain([(kept, 56)]);
        for (m, idx) in server {
            let b = encode(&m)?;
            assert_eq!(b.first(), Some(&idx), "{m:?} is ServerMsg variant {idx} on the wire");
            assert_eq!(decode::<ServerMsg>(&b)?, m);
        }
        assert!(CAP_WIRE.is_power_of_two() && CAP_WIRE > u64::from(u32::MAX), "CAP_WIRE is past Build's 32 bits");
        Ok(())
    }

    #[test]
    fn hand_overs_are_appended_after_every_older_variant() -> anyhow::Result<()> {
        // AgentMsg ended with NetDrops (48): an older server never gets these (they go only to a
        // server announcing CAP_HANDOVER), and decodes the rest as before. ServerMsg gains nothing:
        // the slot after Kept is T3's HarnessSend (docs/wire.md).
        let drops = encode(&AgentMsg::NetDrops { dropped: Vec::new() })?;
        assert_eq!(drops.first(), Some(&48));
        let agent = [
            (AgentMsg::HarnessHandOver { session: "s".into(), offset: 3, data: vec![1, 2], done: true }, 49u8),
            (AgentMsg::HarnessAdopted { session: "s".into(), error: Some("no room".into()) }, 50),
        ];
        for (m, idx) in agent {
            let b = encode(&m)?;
            assert_eq!(b.first(), Some(&idx), "{m:?} is AgentMsg variant {idx} on the wire");
            assert_eq!(decode::<AgentMsg>(&b)?, m);
        }
        // Bit 34 is T3's CAP_INBOX.
        assert!(CAP_HANDOVER.is_power_of_two() && CAP_HANDOVER == 1 << 35 && CAP_HANDOVER & (CAP_WIRE | CAP_NET_DROPS) == 0);
        Ok(())
    }

    /// W24-R18: a runner's warm state comes after every older variant, and its bit is a new one.
    #[test]
    fn work_state_is_appended_after_the_hand_overs() -> anyhow::Result<()> {
        let adopted = encode(&AgentMsg::HarnessAdopted { session: "s".into(), error: None })?;
        let m = AgentMsg::WorkState { json: r#"{"lanes":[]}"#.into() };
        let b = encode(&m)?;
        assert_eq!(b.first().copied(), adopted.first().map(|i| i + 1), "AgentMsg::WorkState comes right after HarnessAdopted");
        assert_eq!(decode::<AgentMsg>(&b)?, m);
        // Bit 34 is T3's CAP_INBOX.
        assert!(CAP_WORK.is_power_of_two() && CAP_WORK == 1 << 36 && CAP_WORK & (CAP_WIRE | CAP_NET_DROPS | 1 << 34 | CAP_HANDOVER) == 0);
        Ok(())
    }

    /// A machine's agent limit comes after every older variant both ways (so a peer from before
    /// reads every older frame as it did), and its bit is a new one.
    #[test]
    fn agent_limits_are_appended_after_every_older_variant() -> anyhow::Result<()> {
        let work = encode(&AgentMsg::WorkState { json: "{}".into() })?;
        let held = AgentMsg::AgentLimit { json: r#"{"max_sessions":128,"from":"server","config":100}"#.into() };
        let b = encode(&held)?;
        assert_eq!(b.first().copied(), work.first().map(|i| i + 1), "AgentMsg::AgentLimit comes right after WorkState");
        assert_eq!(b.first(), Some(&52));
        assert_eq!(decode::<AgentMsg>(&b)?, held);
        let send = encode(&ServerMsg::HarnessSend { session: "s".into(), epoch: 1, json: "{}".into() })?;
        let asked = ServerMsg::AgentLimit { json: r#"{"max_sessions":128}"#.into() };
        let b = encode(&asked)?;
        assert_eq!(b.first().copied(), send.first().map(|i| i + 1), "ServerMsg::AgentLimit comes right after HarnessSend");
        assert_eq!(b.first(), Some(&58));
        assert_eq!(decode::<ServerMsg>(&b)?, asked);
        assert!(CAP_AGENT_LIMIT.is_power_of_two() && CAP_AGENT_LIMIT == 1 << 37 && CAP_AGENT_LIMIT & (CAP_WIRE | CAP_NET_DROPS | CAP_INBOX | CAP_HANDOVER | CAP_WORK) == 0);
        Ok(())
    }

    /// W27-R01: identities come after every older variant, and their bit is a new one.
    #[test]
    fn w27_r01_identities_are_appended_last() -> anyhow::Result<()> {
        let limit = encode(&AgentMsg::AgentLimit { json: String::new() })?;
        let asked = encode(&ServerMsg::AgentLimit { json: String::new() })?;
        let (a, s) = (AgentMsg::Identity { json: "{}".into() }, ServerMsg::Identity { json: "{}".into() });
        let (ab, sb) = (encode(&a)?, encode(&s)?);
        assert_eq!(ab.first().copied(), limit.first().map(|i| i + 1), "AgentMsg::Identity comes right after AgentLimit");
        assert_eq!(sb.first().copied(), asked.first().map(|i| i + 1), "ServerMsg::Identity comes right after AgentLimit");
        assert_eq!((decode::<AgentMsg>(&ab)?, decode::<ServerMsg>(&sb)?), (a, s));
        assert!(CAP_IDENTITY.is_power_of_two() && CAP_IDENTITY == 1 << 38 && CAP_IDENTITY & (CAP_WIRE | CAP_NET_DROPS | CAP_INBOX | CAP_HANDOVER | CAP_WORK | CAP_AGENT_LIMIT) == 0);
        Ok(())
    }

    /// Headroom (docs/headroom.md) comes after identities and observe, appended before it, and its
    /// bit is a new one: none reads another's messages as its own.
    #[test]
    fn headroom_is_appended_after_observe() -> anyhow::Result<()> {
        let agent = encode(&AgentMsg::Observe { json: String::new(), bytes: Vec::new() })?;
        let server = encode(&ServerMsg::Observe { json: String::new(), bytes: Vec::new() })?;
        let (a, s) = (AgentMsg::HeadroomStatus { json: "{}".into() }, ServerMsg::Headroom { json: "{}".into() });
        let (ab, sb) = (encode(&a)?, encode(&s)?);
        assert_eq!(ab.first().copied(), agent.first().map(|i| i + 1), "AgentMsg::HeadroomStatus comes right after Observe");
        assert_eq!(sb.first().copied(), server.first().map(|i| i + 1), "ServerMsg::Headroom comes right after Observe");
        assert_eq!((decode::<AgentMsg>(&ab)?, decode::<ServerMsg>(&sb)?), (a, s));
        assert!(CAP_HEADROOM.is_power_of_two() && CAP_HEADROOM == 1 << 39 && CAP_HEADROOM & (CAP_WIRE | CAP_NET_DROPS | CAP_INBOX | CAP_HANDOVER | CAP_WORK | CAP_AGENT_LIMIT | CAP_IDENTITY) == 0);
        Ok(())
    }

    /// A server that takes changesets as patches says so with a bit of its own: a runner never
    /// takes another capability for it and sends a server patches it can't read.
    #[test]
    fn the_changes_patch_bit_is_a_new_one() {
        let before = CAP_WIRE | CAP_NET_DROPS | CAP_INBOX | CAP_HANDOVER | CAP_WORK | CAP_AGENT_LIMIT | CAP_IDENTITY | CAP_HEADROOM;
        assert!(CAP_CHANGES_PATCH.is_power_of_two() && CAP_CHANGES_PATCH == 1 << 40 && CAP_CHANGES_PATCH & before == 0);
    }

    /// W27-R08's relays: their bit is a new one, past custody's (46) and every bit of main's.
    #[test]
    fn w27_r08_relays_bit_is_a_new_one() {
        let before = CAP_WIRE | CAP_NET_DROPS | CAP_INBOX | CAP_HANDOVER | CAP_WORK | CAP_AGENT_LIMIT | CAP_IDENTITY | CAP_HEADROOM | CAP_CHANGES_PATCH | CAP_UNREAD | CAP_WORKSPACE_COMMITS | CAP_WORKSPACE_COMPARE | CAP_AGENT_GIT | CAP_LEG_SIGNS | CAP_CUSTODY | CAP_FREEZE;
        assert!(CAP_RELAYS.is_power_of_two() && CAP_RELAYS == 1 << 47 && CAP_RELAYS & before == 0);
    }

    /// W27-R08: custody records come after every older variant (the legs' signing, W27-R05, last
    /// before them), and their bit is a new one: past main's `CAP_UNREAD`, `CAP_WORKSPACE_COMMITS`
    /// and `CAP_WORKSPACE_COMPARE` (41 to 43), `CAP_AGENT_GIT` (44) and `CAP_LEG_SIGNS` (45).
    #[test]
    fn w27_r08_custody_is_appended_after_headroom() -> anyhow::Result<()> {
        let legs = encode(&AgentMsg::LegSignature { job: "j".into(), nonce: "n".into(), bundle: None, error: None })?;
        let custody = AgentMsg::Custody { json: "{}".into() };
        let b = encode(&custody)?;
        assert_eq!(b.first().copied(), legs.first().map(|i| i + 1), "AgentMsg::Custody comes right after LegSignature");
        assert_eq!(decode::<AgentMsg>(&b)?, custody);
        let before = CAP_WIRE | CAP_NET_DROPS | CAP_INBOX | CAP_HANDOVER | CAP_WORK | CAP_AGENT_LIMIT | CAP_IDENTITY | CAP_HEADROOM | CAP_CHANGES_PATCH | CAP_UNREAD | CAP_WORKSPACE_COMMITS | CAP_WORKSPACE_COMPARE | CAP_AGENT_GIT | CAP_LEG_SIGNS;
        assert!(CAP_CUSTODY.is_power_of_two() && CAP_CUSTODY == 1 << 46 && CAP_CUSTODY & before == 0);
        // The server's ask for a receipt of work handed (step 6), after the legs' SignAsLeg.
        let sign_as_leg = encode(&ServerMsg::SignAsLeg { job: "j".into(), nonce: "n".into(), payload_type: String::new(), payload: Vec::new() })?;
        let asked = ServerMsg::Custody { json: "{}".into() };
        let b = encode(&asked)?;
        assert_eq!(b.first().copied(), sign_as_leg.first().map(|i| i + 1), "ServerMsg::Custody comes right after SignAsLeg");
        assert_eq!(decode::<ServerMsg>(&b)?, asked);
        Ok(())
    }

    /// Attention plan 01a199e1b177752e84dad5dc990e6a15: old runners must never
    /// mistake retention for destructive Close, and every older postcard index stays put:
    /// the archive's two variants come right after main's `Back`.
    #[test]
    fn mc_attention_archive_protocol_is_append_only() -> anyhow::Result<()> {
        let last = encode(&ServerMsg::Back { after_us: 0, width_us: 0 })?;
        let archive = ServerMsg::HarnessArchive { session: "a".into(), restore: false, only_if_quiet: false };
        let archived = encode(&archive)?;
        assert_eq!(archived.first().copied(), last.first().map(|i| i + 1));
        assert_eq!(decode::<ServerMsg>(&archived)?, archive);
        let automatic = ServerMsg::HarnessArchive { session: "a".into(), restore: false, only_if_quiet: true };
        assert_eq!(decode::<ServerMsg>(&encode(&automatic)?)?, automatic);
        let copy = ServerMsg::HarnessRestoreCopy { session: "a".into() };
        let copied = encode(&copy)?;
        assert_eq!(copied.first().copied(), archived.first().map(|i| i + 1));
        assert_eq!(decode::<ServerMsg>(&copied)?, copy);
        assert!(CAP_HARNESS_ARCHIVE.is_power_of_two());
        assert_eq!(CAP_HARNESS_ARCHIVE & ((CAP_ADMISSION << 1) - 1), 0, "above every bit before it");
        Ok(())
    }

    /// Typed messages, step 3: word that a frame couldn't be read is appended last in both, after
    /// the hand-overs', T3's, W24's, the agent limit's, identities', observe's and headroom's, behind
    /// a bit of its own.
    #[test]
    fn word_of_what_couldnt_be_read_is_appended_after_every_older_variant() -> anyhow::Result<()> {
        use crate::wire::unread::{Code, Wire};
        let up = AgentMsg::Unread { wire: Wire::Server, what: "variant 60".into(), code: Code::Unknown, why: "ServerMsg has 60 variants".into(), folded: 0, session: None };
        let down = ServerMsg::Unread { wire: Wire::Runner, what: "variant 54".into(), code: Code::Malformed, why: "cut short".into(), folded: 3 };
        let headroom = encode(&AgentMsg::HeadroomStatus { json: "{}".into() })?;
        assert_eq!(encode(&up)?.first().copied(), headroom.first().map(|i| i + 1), "AgentMsg::Unread comes right after HeadroomStatus");
        assert_eq!(encode(&up)?.first(), Some(&56));
        let headroom = encode(&ServerMsg::Headroom { json: "{}".into() })?;
        assert_eq!(encode(&down)?.first().copied(), headroom.first().map(|i| i + 1), "ServerMsg::Unread comes right after Headroom");
        assert_eq!(encode(&down)?.first(), Some(&62));
        assert_eq!(decode::<AgentMsg>(&encode(&up)?)?, up);
        assert_eq!(decode::<ServerMsg>(&encode(&down)?)?, down);
        // Step 5 appended `LinkUnread` (57) and `ReachRefused` (63) after them, W26-R22 `Freeze` (64),
        // W27 its legs' signing and custody (58 to 60, 65 and 66), docs/machines.md `Machine` (61),
        // docs/resilience.md R5 admission's `Admit` and `Settled` (62, 63), `Later` and `Back` (67, 68), and
        // the attention plan's retained archive and saved-copy restore (`HarnessArchive` 69, `HarnessRestoreCopy` 70);
        // needs-engine its leases (`Renew`, `Refused`, `Fenced` 64 to 66; `Renewed`, `Stop` 71 and 72); named
        // features their own (67 and 73; docs/wire.md's registry); the offers hint 68, and its room passed on to
        // owners 74; an owner's word on a session's start 69, and the ask for it 75; the keeper's rules and ask 76.
        // W20-R01 appended Skills and SkillFile in each direction (70/71 and 77/78), and W20's retained mail its
        // transfer, HarnessMailTransfer, in each (72 and 79); plan 01a1d2c16eb074f19cf7ae7f1025c0be step 5 a history
        // asked for a person, HarnessHistoryFor (80); kiln plan 01a1dd2e… P2.3 a runner's engine, RunnerEngine (81);
        // CP-T3.2 the room a hand-over's spool leaves, AdoptPolicy (82); kiln plan 01a1dd2e… P7.1b a replay, Replay (83);
        // kiln plan 01a1dd2e… P4.5 an Agentfile's build ahead of its sessions, Prebuild (84), and where it is, Prebuilt (73);
        // kiln plan 01a1dd2e… P6.2 an agent's volumes on a runner, Volumes (85); docs/agents.md "Environments" a
        // runner's user's variables, UserEnv (86); docs/agentic.md W10 a runner's certificate reissued in its role and its
        // word it took it, RunnerRole (87 and 74); docs/sends.md "Routed to its session" a routed message a runner doesn't
        // hold the session of, sent on, HarnessForward (75); mail-route-receipt HarnessRouteReceipt (76); CP-T3.2
        // ConvoTransferOwnership (88); agy-t3code A12 to A18 a harness's managed install, read or started,
        // HarnessInstall (89); agy-t3code A26 to A30 a machine's Antigravity account, HarnessAccount (90).
        assert_eq!((crate::wire::agent_classes().len(), crate::wire::server_classes().len()), (77, 91), "each table has every variant once");
        assert!(CAP_UNREAD.is_power_of_two() && CAP_UNREAD == 1 << 41 && CAP_UNREAD & (CAP_WIRE | CAP_NET_DROPS | CAP_INBOX | CAP_HANDOVER | CAP_WORK | CAP_AGENT_LIMIT | CAP_IDENTITY | CAP_HEADROOM | CAP_CHANGES_PATCH) == 0);
        assert!(CAP_WORKSPACE_COMMITS.is_power_of_two() && CAP_WORKSPACE_COMMITS == 1 << 42 && CAP_WORKSPACE_COMMITS & (CAP_WIRE | CAP_NET_DROPS | CAP_INBOX | CAP_HANDOVER | CAP_WORK | CAP_AGENT_LIMIT | CAP_IDENTITY | CAP_HEADROOM | CAP_CHANGES_PATCH | CAP_UNREAD) == 0);
        assert!(CAP_WORKSPACE_COMPARE.is_power_of_two() && CAP_WORKSPACE_COMPARE == 1 << 43 && CAP_WORKSPACE_COMPARE & (CAP_WIRE | CAP_NET_DROPS | CAP_INBOX | CAP_HANDOVER | CAP_WORK | CAP_AGENT_LIMIT | CAP_IDENTITY | CAP_HEADROOM | CAP_CHANGES_PATCH | CAP_UNREAD | CAP_WORKSPACE_COMMITS) == 0);
        Ok(())
    }

    /// docs/machines.md, "One record a machine": the machine a runner says it is, before its
    /// Hello, is appended after every older variant (an older server skips it), and reads back.
    #[test]
    fn machines_the_machine_a_runner_says_it_is_is_appended_last() -> anyhow::Result<()> {
        let said = AgentMsg::Machine { id: "5f2a9c3e0b1d4e6f8a7c9b0d1e2f3a4b".into() };
        let custody = encode(&AgentMsg::Custody { json: String::new() })?;
        assert_eq!(encode(&said)?.first().copied(), custody.first().map(|i| i + 1), "Machine comes right after Custody");
        assert_eq!(encode(&said)?.first(), Some(&61));
        assert_eq!(decode::<AgentMsg>(&encode(&said)?)?, said);
        Ok(())
    }

    /// docs/resilience.md R5: admission's messages are appended after every older variant, both ways (a server from
    /// before skips `Admit`, a runner from before is sent neither `Later` nor `Back`), and read back; its capability is
    /// the next bit, past `CAP_SESSION_STREAMS` (54).
    #[test]
    fn r5_admission_is_appended_after_every_older_variant() -> anyhow::Result<()> {
        let machine = encode(&AgentMsg::Machine { id: String::new() })?;
        assert_eq!(encode(&AgentMsg::Admit)?.first().copied(), machine.first().map(|i| i + 1), "Admit comes right after Machine");
        assert_eq!((encode(&AgentMsg::Admit)?, encode(&AgentMsg::Settled)?), (vec![62], vec![63]));
        let custody = encode(&ServerMsg::Custody { json: String::new() })?;
        let later = ServerMsg::Later { after_us: 8_000, width_us: 2_000 };
        let back = ServerMsg::Back { after_us: 12_000_000, width_us: 2_000 };
        assert_eq!(encode(&later)?.first().copied(), custody.first().map(|i| i + 1), "Later comes right after Custody");
        assert_eq!((encode(&later)?.first().copied(), encode(&back)?.first().copied()), (Some(67), Some(68)));
        for m in [AgentMsg::Admit, AgentMsg::Settled] {
            assert_eq!(decode::<AgentMsg>(&encode(&m)?)?, m);
        }
        for m in [later, back] {
            assert_eq!(decode::<ServerMsg>(&encode(&m)?)?, m);
        }
        assert!(CAP_ADMISSION.is_power_of_two() && CAP_ADMISSION == CAP_SESSION_STREAMS << 1 && CAP_ADMISSION & (CAP_WIRE | CAP_NET_DROPS | CAP_INBOX | CAP_HANDOVER | CAP_WORK | CAP_AGENT_LIMIT | CAP_IDENTITY | CAP_HEADROOM | CAP_CHANGES_PATCH | CAP_UNREAD | CAP_WORKSPACE_COMMITS | CAP_WORKSPACE_COMPARE | CAP_AGENT_GIT | CAP_LEG_SIGNS | CAP_CUSTODY | CAP_RELAYS | CAP_FREEZE | CAP_SESSION_STREAMS) == 0);
        Ok(())
    }

    /// Typed messages, step 5: what reach's links couldn't read, and the relay's typed refusals,
    /// are appended last, after step 3's `Unread`s.
    #[test]
    fn reachs_word_of_what_couldnt_be_read_is_appended_after_every_older_variant() -> anyhow::Result<()> {
        use crate::wire::unread::Code;
        let up = AgentMsg::LinkUnread { from: "mac".into(), link: "L1".into(), what: "variant 99".into(), code: Code::Unknown, why: "Ask has 12 variants".into() };
        let down = ServerMsg::ReachRefused { from: "linux".into(), link: "L1".into(), code: crate::reach::relay::Refusal::NotAccepted, why: "linux does not accept commands from other runners".into() };
        assert_eq!((encode(&up)?.first().copied(), encode(&down)?.first().copied()), (Some(57), Some(63)));
        assert_eq!(decode::<AgentMsg>(&encode(&up)?)?, up);
        assert_eq!(decode::<ServerMsg>(&encode(&down)?)?, down);
        Ok(())
    }

    /// W26-R22: Pause's freezing is appended after every older variant, and its capability is a bit
    /// of its own: a runner from before reads it as a variant it doesn't know, and is sent none.
    #[test]
    fn w26_r22_freeze_is_appended_after_every_older_variant() -> anyhow::Result<()> {
        let down = ServerMsg::Freeze { job: "j".into(), frozen: true };
        let refused = encode(&ServerMsg::ReachRefused { from: "a".into(), link: "L".into(), code: crate::reach::relay::Refusal::Taken, why: String::new() })?;
        assert_eq!(encode(&down)?.first().copied(), refused.first().map(|i| i + 1), "Freeze comes right after ReachRefused");
        assert_eq!(encode(&down)?.first(), Some(&64));
        assert_eq!(decode::<ServerMsg>(&encode(&down)?)?, down);
        let older = CAP_WIRE | CAP_NET_DROPS | CAP_INBOX | CAP_HANDOVER | CAP_WORK | CAP_AGENT_LIMIT | CAP_IDENTITY | CAP_HEADROOM | CAP_CHANGES_PATCH | CAP_UNREAD | CAP_WORKSPACE_COMMITS | CAP_WORKSPACE_COMPARE;
        assert!(CAP_FREEZE.is_power_of_two() && CAP_FREEZE & older == 0 && CAP_FREEZE & u64::from(u32::MAX) == 0);
        Ok(())
    }

    #[test]
    fn w29_r24_dependency_lock_capability_is_appended_without_reusing_any_bit() {
        assert_eq!(CAP_DEPENDENCY_LOCKS, 1u64 << 56);
        assert_eq!(CAP_DEPENDENCY_LOCKS & ((1u64 << 56) - 1), 0);
        assert_eq!(CAP_ADMISSION, 1u64 << 55);
        assert_eq!(CAP_SESSION_STREAMS, 1u64 << 54);
        assert_eq!(CAP_FREEZE, 1u64 << 53);
        assert_eq!(CAP_CUSTODY, 1u64 << 46);
    }

    /// A frame is read whole into its message, or said why not: a variant past the enum's is
    /// unknown (a newer peer's); cut short, or with bytes left over, it's malformed.
    #[test]
    fn a_frame_is_read_whole_or_said_why_not() -> anyhow::Result<()> {
        use crate::wire::unread::Code;
        let hello = encode(&AgentMsg::HarnessAdopted { session: "s".into(), error: None })?;
        assert!(read_agent(&hello).is_ok());
        // A newer runner's variant 200 (two bytes of varint), and one just past.
        let mut newer = vec![0xc8, 0x01];
        newer.extend_from_slice(&[1, 2, 3]);
        let (agents, servers) = (crate::wire::agent_classes().len(), crate::wire::server_classes().len());
        let e = read_agent(&newer).err().ok_or_else(|| anyhow::anyhow!("read"))?;
        assert_eq!((e.code(), e.what(), e.why("AgentMsg")), (Code::Unknown, "variant 200".to_owned(), format!("AgentMsg has {agents} variants")));
        assert_eq!(read_agent(&[u8::try_from(agents)?]).err().map(|e| e.code()), Some(Code::Unknown));
        assert_eq!(read_server(&[u8::try_from(servers)?, 0]).err().map(|e| e.code()), Some(Code::Unknown));
        // Cut short: a known variant whose fields aren't all there.
        let cut = hello.get(..hello.len().saturating_sub(1)).unwrap_or_default();
        let e = read_agent(cut).err().ok_or_else(|| anyhow::anyhow!("read"))?;
        assert_eq!((e.code(), e.why("AgentMsg")), (Code::Malformed, "cut short".to_owned()));
        // Bytes left over after a whole message.
        let mut more = hello.clone();
        more.extend_from_slice(&[7, 7]);
        let e = read_agent(&more).err().ok_or_else(|| anyhow::anyhow!("read"))?;
        assert_eq!((e.code(), e.why("AgentMsg")), (Code::Malformed, "2 bytes left over".to_owned()));
        // Nothing at all, and a message that isn't an enum.
        assert_eq!(read_agent(&[]).err().map(|e| (e.code(), e.what())), Some((Code::Malformed, "a frame".to_owned())));
        let chunk = encode(&LogChunk { job: "j".into(), idx: 1, data: vec![1] })?;
        assert!(read_whole::<LogChunk>(&chunk).is_ok());
        let mut over = chunk.clone();
        over.push(0);
        assert!(read_whole::<LogChunk>(&over).is_err_and(|e| e.code() == Code::Malformed));
        Ok(())
    }

    /// Whatever bytes come, reading them never panics: always a message, or why it isn't one.
    #[test]
    fn any_bytes_read_as_a_message_or_say_why_not() {
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let (mut read, mut refused) = (0u32, 0u32);
        for _ in 0..20_000 {
            let len = usize::try_from(next() % 64).unwrap_or(0);
            let bytes: Vec<u8> = (0..len).map(|_| (next() & 0xff) as u8).collect();
            for ok in [read_agent(&bytes).is_ok(), read_server(&bytes).is_ok()] {
                if ok { read += 1 } else { refused += 1 }
            }
        }
        assert!(refused > 0 && read + refused == 40_000);
    }

    /// W05-R34: leases come after every older variant both ways (AgentMsg ended with main's
    /// Settled, 63; ServerMsg with main's Back, 68), so a peer from before reads every older
    /// frame as it did; a fenced message carries the one it fences whole, and the bit is a new one
    /// (62: needs-engine had 38, which main gave `CAP_IDENTITY`; 63 is `CAP_FEATURES`).
    #[test]
    fn w05_r34_leases_are_appended_after_every_older_variant() -> anyhow::Result<()> {
        let grant = Grant { leg: "leg".into(), attempt: 2, epoch: 7, n: 41 };
        let event = AgentMsg::JobEvent { job: "leg".into(), json: r#"{"seq":3}"#.into() };
        let agent = [
            (AgentMsg::Renew { seq: 9, held: vec![grant.clone()] }, 64u8),
            (AgentMsg::Refused { grant: grant.clone(), reason: "no free slot".into() }, 65),
            (AgentMsg::Fenced { grant: grant.clone(), msg: Box::new(event.clone()) }, 66),
        ];
        for (m, idx) in agent {
            let b = encode(&m)?;
            assert_eq!(b.first(), Some(&idx), "{m:?} is AgentMsg variant {idx} on the wire");
            assert_eq!(decode::<AgentMsg>(&b)?, m);
            assert!(decode::<AgentMsg>(b.get(..b.len() - 1).unwrap_or_default()).is_err(), "a cut-off frame is an error");
        }
        let server = [
            (ServerMsg::Renewed { seq: 9, lease_ms: 60_000, epoch: 7, lost: vec![grant.clone()] }, 71u8),
            (ServerMsg::Stop { grant: grant.clone(), reason: "its grant was lost".into() }, 72),
        ];
        for (m, idx) in server {
            let b = encode(&m)?;
            assert_eq!(b.first(), Some(&idx), "{m:?} is ServerMsg variant {idx} on the wire");
            assert_eq!(decode::<ServerMsg>(&b)?, m);
        }
        let log = FencedLog { grant: grant.clone(), idx: 4, data: b"ok\n".to_vec() };
        assert_eq!(decode::<FencedLog>(&encode(&log)?)?, log);
        assert_eq!(grant.fence(), kiln_ci::sched::Fence { epoch: 7, n: 41 });
        assert_eq!(Grant::of("leg", 2, grant.fence()), grant);
        assert_eq!(lane_name(LANE_FENCED_LOGS), "fenced-logs");
        let before = CAP_WIRE | CAP_NET_DROPS | CAP_INBOX | CAP_HANDOVER | CAP_WORK | CAP_AGENT_LIMIT | CAP_IDENTITY | CAP_HEADROOM | CAP_CHANGES_PATCH | CAP_UNREAD | CAP_WORKSPACE_COMMITS | CAP_WORKSPACE_COMPARE | CAP_AGENT_GIT | CAP_LEG_SIGNS | CAP_CUSTODY | CAP_FREEZE;
        assert!(CAP_LEASES.is_power_of_two() && CAP_LEASES == 1 << 62 && CAP_LEASES & before == 0);
        Ok(())
    }

    /// docs/wire.md's registry, on this branch (docs/needs.md E5, M1 of the balancer's core): every
    /// capability bit is one bit, held by one name, and the registry has its row; the variants
    /// appended after main's last (c9c48f77's `AgentMsg::Settled`, 63, and `ServerMsg::Back`, 68)
    /// are at their indexes, in the order the registry lists them; named features come after the
    /// last bit. A new capability is a name in [`feature`], never a bit: none is left.
    #[test]
    fn wire_registry_holds_every_bit_and_variant_once() -> anyhow::Result<()> {
        let doc = include_str!("../../../docs/wire.md");
        let registry = doc.split("## Registry").nth(1).and_then(|r| r.split("\n## ").next()).unwrap_or_default();
        let caps: [(u32, &str, u64); 55] = [(0, "CAP_UPGRADE", u64::from(CAP_UPGRADE)), (1, "CAP_TAKEOVER", u64::from(CAP_TAKEOVER)), (2, "CAP_DIRS", u64::from(CAP_DIRS)), (3, "CAP_TAKEOVER_STOP", u64::from(CAP_TAKEOVER_STOP)), (4, "CAP_FRONT_DOOR", u64::from(CAP_FRONT_DOOR)), (5, "CAP_OUTPOST", u64::from(CAP_OUTPOST)), (6, "CAP_SYNC", u64::from(CAP_SYNC)), (7, "CAP_OBSERVE", u64::from(CAP_OBSERVE)), (8, "CAP_UPDATES", u64::from(CAP_UPDATES)), (9, "CAP_BLUE_GREEN", u64::from(CAP_BLUE_GREEN)), (10, "CAP_CI2", u64::from(CAP_CI2)), (11, "CAP_ACTIONS", u64::from(CAP_ACTIONS)), (12, "CAP_DOCKER", u64::from(CAP_DOCKER)), (13, "CAP_FIRECRACKER", u64::from(CAP_FIRECRACKER)), (14, "CAP_SHARDS", u64::from(CAP_SHARDS)), (15, "CAP_FACTS", u64::from(CAP_FACTS)), (16, "CAP_JOB_TTY", u64::from(CAP_JOB_TTY)), (17, "CAP_REACH", u64::from(CAP_REACH)), (18, "CAP_REPOS", u64::from(CAP_REPOS)), (19, "CAP_CONVO", u64::from(CAP_CONVO)), (20, "CAP_DOCKER_ROOTLESS", u64::from(CAP_DOCKER_ROOTLESS)), (21, "CAP_DOCTOR", u64::from(CAP_DOCTOR)), (22, "CAP_FILES", u64::from(CAP_FILES)), (23, "CAP_STREAM", u64::from(CAP_STREAM)), (24, "CAP_PREVIEW", u64::from(CAP_PREVIEW)), (25, "CAP_PORTS", u64::from(CAP_PORTS)), (26, "CAP_ENGINES", u64::from(CAP_ENGINES)), (27, "CAP_WORKSPACE", u64::from(CAP_WORKSPACE)), (28, "CAP_POOLS", u64::from(CAP_POOLS)), (29, "CAP_RECEIVED", u64::from(CAP_RECEIVED)), (30, "CAP_UNDEPLOY", u64::from(CAP_UNDEPLOY)), (31, "CAP_CLUSTER", u64::from(CAP_CLUSTER)), (32, "CAP_WIRE", CAP_WIRE), (33, "CAP_NET_DROPS", CAP_NET_DROPS), (34, "CAP_INBOX", CAP_INBOX), (35, "CAP_HANDOVER", CAP_HANDOVER), (36, "CAP_WORK", CAP_WORK), (37, "CAP_AGENT_LIMIT", CAP_AGENT_LIMIT), (38, "CAP_IDENTITY", CAP_IDENTITY), (39, "CAP_HEADROOM", CAP_HEADROOM), (40, "CAP_CHANGES_PATCH", CAP_CHANGES_PATCH), (41, "CAP_UNREAD", CAP_UNREAD), (42, "CAP_WORKSPACE_COMMITS", CAP_WORKSPACE_COMMITS), (43, "CAP_WORKSPACE_COMPARE", CAP_WORKSPACE_COMPARE), (44, "CAP_AGENT_GIT", CAP_AGENT_GIT), (45, "CAP_LEG_SIGNS", CAP_LEG_SIGNS), (46, "CAP_CUSTODY", CAP_CUSTODY), (47, "CAP_RELAYS", CAP_RELAYS), (53, "CAP_FREEZE", CAP_FREEZE), (54, "CAP_SESSION_STREAMS", CAP_SESSION_STREAMS), (55, "CAP_ADMISSION", CAP_ADMISSION), (56, "CAP_DEPENDENCY_LOCKS", CAP_DEPENDENCY_LOCKS), (57, "CAP_HARNESS_ARCHIVE", CAP_HARNESS_ARCHIVE), (62, "CAP_LEASES", CAP_LEASES), (63, "CAP_FEATURES", CAP_FEATURES)];
        let mut seen = 0u64;
        for (bit, name, cap) in caps {
            assert_eq!(cap, 1u64 << bit, "{name} is bit {bit}");
            assert_eq!(seen & cap, 0, "{name}'s bit {bit} is another capability's too");
            seen |= cap;
            if bit >= 32 {
                assert!(doc.contains(&format!("| {bit} | `{name}`")), "docs/wire.md's table of bits has no row for {name} ({bit})");
            }
        }
        // The last bit is taken: there's none for another capability.
        assert_eq!(seen & (1 << 63), CAP_FEATURES);
        assert!(registry.contains("| 63 | `CAP_FEATURES` |") && registry.contains("| 62 | `CAP_LEASES` |") && registry.contains("| 61 | none |"));
        // The appended variants, at their indexes and in order, each with its registry row.
        let grant = Grant { leg: "leg".into(), attempt: 1, epoch: 1, n: 1 };
        let names = feature::all();
        let agent = [
            ("Renew", AgentMsg::Renew { seq: 1, held: vec![grant.clone()] }),
            ("Refused", AgentMsg::Refused { grant: grant.clone(), reason: String::new() }),
            ("Fenced", AgentMsg::Fenced { grant: grant.clone(), msg: Box::new(AgentMsg::Custody { json: String::new() }) }),
            ("Features", AgentMsg::Features { names: names.clone() }),
            ("Offers", AgentMsg::Offers { json: "{}".into() }),
            ("Placed", AgentMsg::Placed { req: 1, json: "{}".into() }),
            ("Skills", AgentMsg::Skills { json: "{}".into() }),
            ("SkillFile", AgentMsg::SkillFile { req: 1, sha256: "00".into(), offset: 0, data: vec![1], done: true }),
            ("HarnessMailTransfer", AgentMsg::HarnessMailTransfer { json: "{}".into() }),
            ("Prebuilt", AgentMsg::Prebuilt { json: "{}".into() }),
            ("RunnerRole", AgentMsg::RunnerRole { serial: "00".into() }),
            ("HarnessForward", AgentMsg::HarnessForward { session: "s1".into(), epoch: 1, json: "{}".into() }),
            ("HarnessRouteReceipt", AgentMsg::HarnessRouteReceipt { session: "s1".into(), request: "r".into(), json: "{}".into() }),
        ];
        let mut last = 63u8;
        for (name, m) in agent {
            let idx = *encode(&m)?.first().unwrap_or(&0);
            assert_eq!(idx, last + 1, "AgentMsg::{name} follows the variant before it");
            assert!(registry.contains(&format!("| `AgentMsg` | {idx} | `{name}` |")), "the registry has no row for AgentMsg::{name} at {idx}");
            assert_eq!(decode::<AgentMsg>(&encode(&m)?)?, m);
            last = idx;
        }
        let server = [
            ("Renewed", ServerMsg::Renewed { seq: 1, lease_ms: 1, epoch: 1, lost: Vec::new() }),
            ("Stop", ServerMsg::Stop { grant: grant.clone(), reason: String::new() }),
            ("Features", ServerMsg::Features { names: names.clone() }),
            ("Offers", ServerMsg::Offers { json: "{}".into() }),
            ("Place", ServerMsg::Place { req: 1, json: "{}".into() }),
            ("Copies", ServerMsg::Copies { json: "{}".into() }),
            ("Skills", ServerMsg::Skills { json: "{}".into() }),
            ("SkillFile", ServerMsg::SkillFile { sha256: "00".into(), offset: 0, data: vec![1], done: true }),
            ("HarnessMailTransfer", ServerMsg::HarnessMailTransfer { json: "{}".into() }),
            ("HarnessHistoryFor", ServerMsg::HarnessHistoryFor { req: 1, json: "{}".into() }),
            ("RunnerEngine", ServerMsg::RunnerEngine { json: "{}".into() }),
            ("AdoptPolicy", ServerMsg::AdoptPolicy { json: "{}".into() }),
            ("Replay", ServerMsg::Replay { req: 1, json: "{}".into() }),
            ("Prebuild", ServerMsg::Prebuild { json: "{}".into() }),
            ("Volumes", ServerMsg::Volumes { req: 1, json: "{}".into() }),
            ("UserEnv", ServerMsg::UserEnv { req: 1, json: "{}".into() }),
            ("RunnerRole", ServerMsg::RunnerRole { cert_pem: String::new() }),
            ("ConvoTransferOwnership", ServerMsg::ConvoTransferOwnership { session: "s".into(), target: "to".into(), epoch: 1, digest: "a".repeat(64) }),
            ("HarnessInstall", ServerMsg::HarnessInstall { req: 1, json: "{}".into() }),
            ("HarnessAccount", ServerMsg::HarnessAccount { req: 1, json: "{}".into() }),
        ];
        // After main's `HarnessArchive` (69) and `HarnessRestoreCopy` (70).
        let mut last = 70u8;
        for (name, m) in server {
            let idx = *encode(&m)?.first().unwrap_or(&0);
            assert_eq!(idx, last + 1, "ServerMsg::{name} follows the variant before it");
            assert!(registry.contains(&format!("| `ServerMsg` | {idx} | `{name}` |")), "the registry has no row for ServerMsg::{name} at {idx}");
            assert_eq!(decode::<ServerMsg>(&encode(&m)?)?, m);
            last = idx;
        }
        // Reach links' own (docs/wire.md, "Named features"): after main's thirteen (12 is `Custody`).
        use crate::reach::wire::{ASK_VARIANTS, Ask, SAY_VARIANTS, Say};
        let links: [(&str, &str, u8, Vec<u8>); 10] = [
            ("Ask", "Features", 13, postcard::to_allocvec(&Ask::Features { names: names.clone() })?),
            ("Ask", "Place", 14, postcard::to_allocvec(&Ask::Place { json: String::new() })?),
            ("Say", "Features", 13, postcard::to_allocvec(&Say::Features { names: names.clone() })?),
            ("Say", "Place", 14, postcard::to_allocvec(&Say::Place { json: String::new() })?),
            // lb/history's, after Place: a run with its sizes, and what a run used.
            ("Ask", "RunWith", 15, postcard::to_allocvec(&Ask::RunWith { spec: Box::default(), with: String::new() })?),
            ("Say", "Used", 15, postcard::to_allocvec(&Say::Used { id: 0, used: String::new() })?),
            // Peer-to-peer routed harness messages directly between runners (`p2p-mail`).
            ("Ask", "HarnessSend", 16, postcard::to_allocvec(&Ask::HarnessSend { id: 0, session: String::new(), epoch: None, json: String::new() })?),
            ("Say", "HarnessSaid", 16, postcard::to_allocvec(&Say::HarnessSaid { id: 0, json: String::new() })?),
            // Per-session conversation Raft replication (`convo-raft`).
            ("Ask", "ConvoRaft", 17, postcard::to_allocvec(&Ask::ConvoRaft { session: String::new(), from: String::new(), bytes: Vec::new() })?),
            ("Say", "ConvoRaft", 17, postcard::to_allocvec(&Say::ConvoRaft { session: String::new(), from: String::new(), bytes: Vec::new() })?),
        ];
        for (side, name, idx, b) in links {
            assert_eq!(b.first(), Some(&idx), "{side}::{name}");
            assert!(registry.contains(&format!("| `reach::wire::{side}` | {idx} | `{name}` |")), "the registry has no row for {side}::{name}");
        }
        assert_eq!((ASK_VARIANTS, SAY_VARIANTS), (18, 18));
        // Every name is said once, each said in the doc's list of names, and a side speaks one
        // only if the other named it.
        let mut all = feature::ALL.to_vec();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), feature::ALL.len(), "a feature named twice");
        let named = doc.split("- **Names.**").nth(1).and_then(|n| n.split("\n\n").next()).unwrap_or_default();
        for name in feature::ALL {
            assert!(named.contains(&format!("`{name}`:")), "docs/wire.md's list of names doesn't say what `{name}` means");
        }
        for name in [feature::OFFERS, feature::TOLD, feature::SIZES, feature::SESSIONS, feature::KEEP, feature::PLACE_TOKENS, feature::P2P_SWIM_DETECTOR_V1, feature::P2P_RAFT_CONTROL_V1] {
            assert!(feature::speaks(&names, name), "this build speaks {name}");
        }
        assert!(feature::speaks(&names, feature::LINK_FEATURES) && !feature::speaks(&[], feature::LINK_FEATURES));
        Ok(())
    }

    #[test]
    fn k0_swim_detector_feature_is_gated_on_detector_flag() {
        let no_detector = feature::for_session_host(false, false);
        assert!(!feature::speaks(&no_detector, feature::CONVO_LIVENESS));
        assert!(!feature::speaks(&no_detector, feature::P2P_SWIM_DETECTOR_V1));
        assert!(feature::speaks(&no_detector, feature::P2P_RAFT_CONTROL_V1));

        let with_detector = feature::for_session_host(false, true);
        assert!(feature::speaks(&with_detector, feature::CONVO_LIVENESS));
        assert!(feature::speaks(&with_detector, feature::P2P_SWIM_DETECTOR_V1));
        assert!(feature::speaks(&with_detector, feature::P2P_RAFT_CONTROL_V1));
    }

    /// W05-R34: what a runner sends about a leg it holds a grant for goes fenced by it (its steps,
    /// events and result wrapped, a refusal naming it); anything else, and a leg it holds no grant
    /// for, as it is.
    #[test]
    fn w05_r34_a_legs_messages_are_fenced_by_its_grant() {
        let grant = Grant { leg: "leg".into(), attempt: 1, epoch: 0, n: 3 };
        let grants = std::collections::HashMap::from([("leg".to_owned(), grant.clone())]);
        let result = JobResult { job: "leg".into(), status: Status::Succeeded, exit_code: Some(0), error: None, peak_rss: None, cpu_seconds: None };
        for m in [
            AgentMsg::StepStarted { job: "leg".into(), idx: 1 },
            AgentMsg::StepFinished { job: "leg".into(), idx: 1, status: Status::Succeeded, exit_code: Some(0) },
            AgentMsg::JobEvent { job: "leg".into(), json: "{}".into() },
            AgentMsg::JobFinished(result),
        ] {
            assert_eq!(fenced(m.clone(), &grants), Some(AgentMsg::Fenced { grant: grant.clone(), msg: Box::new(m) }));
        }
        assert_eq!(fenced(AgentMsg::Reject { job: "leg".into(), reason: "draining".into() }, &grants), Some(AgentMsg::Refused { grant, reason: "draining".into() }));
        assert_eq!(fenced(AgentMsg::JobEvent { job: "other".into(), json: "{}".into() }, &grants), None, "a leg it holds no grant for");
        assert_eq!(fenced(AgentMsg::Heartbeat { free_slots: 1, running: Vec::new() }, &grants), None);
    }

    #[test]
    fn the_cluster_group_is_appended_after_the_channel() -> anyhow::Result<()> {
        // After `Wire` in both (AgentMsg 46, ServerMsg 54), so a peer from before P2 skips it.
        let agent = AgentMsg::Cluster { json: r#"{"kind":"leave"}"#.into(), raft: vec![9, 8, 7] };
        let server = ServerMsg::Cluster { json: r#"{"kind":"raft"}"#.into(), raft: Vec::new() };
        let (a, s) = (encode(&agent)?, encode(&server)?);
        assert_eq!((a.first(), s.first()), (Some(&47), Some(&55)));
        assert_eq!((decode::<AgentMsg>(&a)?, decode::<ServerMsg>(&s)?), (agent, server));
        assert_eq!(CAP_CLUSTER.count_ones(), 1);
        assert_eq!(CAP_CLUSTER & CAP_UNDEPLOY, 0);
        assert_eq!(u64::from(CAP_CLUSTER) & CAP_WIRE, 0);
        Ok(())
    }

    #[test]
    fn what_a_runner_dropped_is_appended_after_the_cluster_group() -> anyhow::Result<()> {
        // After `Cluster` (47), so a server from before skips it; and only to one that takes it.
        let m = AgentMsg::NetDrops { dropped: vec![NetDrop { lane: lane_name(LANE_TERM).into(), reason: "shed".into(), frames: 3 }] };
        let b = encode(&m)?;
        assert_eq!(b.first(), Some(&48));
        assert_eq!(decode::<AgentMsg>(&b)?, m);
        assert!(CAP_NET_DROPS.is_power_of_two() && CAP_NET_DROPS & CAP_WIRE == 0 && CAP_NET_DROPS > u64::from(u32::MAX));
        assert_eq!((lane_name(LANE_CONTROL), lane_name(LANE_PORTS), lane_name(99)), ("control", "ports", "other"));
        Ok(())
    }

    #[test]
    fn dir_list_round_trips_after_every_older_variant() -> anyhow::Result<()> {
        let ask = ServerMsg::DirList { req: 7, path: "~/Projects".into() };
        let a = encode(&ask)?;
        assert_eq!(decode::<ServerMsg>(&a)?, ask);
        let t = encode(&ServerMsg::HarnessTaskOutput { req: 1, session: "s".into(), task: "t".into(), since: None })?;
        assert!(a.first() > t.first(), "ServerMsg::DirList must be appended after HarnessTaskOutput");
        assert_eq!(a.first(), Some(&19), "ServerMsg::DirList is variant 19 on the wire");

        let answer = AgentMsg::DirList { req: 7, json: r#"{"path":"~/Projects"}"#.into() };
        let b = encode(&answer)?;
        assert_eq!(decode::<AgentMsg>(&b)?, answer);
        let o = encode(&AgentMsg::HarnessTaskOutput { req: 1, json: None })?;
        assert!(b.first() > o.first(), "AgentMsg::DirList must be appended after HarnessTaskOutput");
        assert_eq!(b.first(), Some(&23), "AgentMsg::DirList is variant 23 on the wire");

        // A cut-off frame is an error, never a panic.
        assert!(decode::<ServerMsg>(a.get(..a.len() - 1).unwrap_or_default()).is_err());
        assert!(CAP_DIRS.is_power_of_two() && CAP_DIRS & (CAP_UPGRADE | CAP_TAKEOVER) == 0, "CAP_DIRS is a bit of its own");
        assert!(CAP_TAKEOVER_STOP.is_power_of_two() && CAP_TAKEOVER_STOP & (CAP_UPGRADE | CAP_TAKEOVER | CAP_DIRS) == 0, "CAP_TAKEOVER_STOP is a bit of its own");
        Ok(())
    }

    #[test]
    fn front_door_messages_are_appended_after_every_older_variant() -> anyhow::Result<()> {
        // ServerMsg::FrontDoor comes after Sync (variant 21, repo sync): an older runner skips it.
        let push = ServerMsg::FrontDoor { json: r#"{"settings":{"domain":"kiln.home"}}"#.into() };
        let p = encode(&push)?;
        assert_eq!(decode::<ServerMsg>(&p)?, push);
        let h = encode(&ServerMsg::HarnessHistory { req: 1, kind: None, limit: 5 })?;
        let sync = encode(&ServerMsg::Sync { json: String::new(), raft: Vec::new() })?;
        assert_eq!(h.first(), Some(&20), "ServerMsg::HarnessHistory is variant 20 on the wire");
        assert_eq!(sync.first(), Some(&21), "ServerMsg::Sync is variant 21 on the wire");
        assert_eq!(p.first(), Some(&22), "ServerMsg::FrontDoor is variant 22 on the wire, after Sync");

        // AgentMsg::FrontDoorStatus comes after Sync (variant 25): an older server skips it.
        let status = AgentMsg::FrontDoorStatus { json: r#"{"dns":{"state":"on"}}"#.into() };
        let s = encode(&status)?;
        assert_eq!(decode::<AgentMsg>(&s)?, status);
        let ah = encode(&AgentMsg::HarnessHistory { req: 1, json: None })?;
        let async_ = encode(&AgentMsg::Sync { json: String::new(), raft: Vec::new() })?;
        assert_eq!(ah.first(), Some(&24), "AgentMsg::HarnessHistory is variant 24 on the wire");
        assert_eq!(async_.first(), Some(&25), "AgentMsg::Sync is variant 25 on the wire");
        assert_eq!(s.first(), Some(&26), "AgentMsg::FrontDoorStatus is variant 26 on the wire, after Sync");

        // A cut-off frame is an error, never a panic.
        assert!(decode::<AgentMsg>(s.get(..s.len() - 1).unwrap_or_default()).is_err());
        assert!(
            CAP_FRONT_DOOR.is_power_of_two() && CAP_FRONT_DOOR & (CAP_UPGRADE | CAP_TAKEOVER | CAP_DIRS | CAP_TAKEOVER_STOP | CAP_SYNC) == 0,
            "CAP_FRONT_DOOR is a bit of its own"
        );
        assert_eq!(CAP_FRONT_DOOR, 16);
        Ok(())
    }

    #[test]
    fn ci_messages_are_appended_after_every_older_variant() -> anyhow::Result<()> {
        let server = [
            (ServerMsg::AssignV2 { json: "{}".into() }, 23u8),
            (ServerMsg::SecretsFor { job: "j".into(), json: "[]".into() }, 24),
            (ServerMsg::JobTerminalOpen { job: "j".into(), session: "s".into(), cols: 80, rows: 24 }, 25),
            (ServerMsg::KeepRelease { job: "j".into() }, 26),
            (ServerMsg::ProbeFacts, 27),
        ];
        for (m, idx) in server {
            let b = encode(&m)?;
            assert_eq!(b.first(), Some(&idx), "{m:?} is ServerMsg variant {idx} on the wire");
            assert_eq!(decode::<ServerMsg>(&b)?, m);
        }
        let agent = [(AgentMsg::JobEvent { job: "j".into(), json: "{}".into() }, 27u8), (AgentMsg::Facts { json: "{}".into() }, 28)];
        for (m, idx) in agent {
            let b = encode(&m)?;
            assert_eq!(b.first(), Some(&idx), "{m:?} is AgentMsg variant {idx} on the wire");
            assert_eq!(decode::<AgentMsg>(&b)?, m);
        }
        let ci = [CAP_CI2, CAP_ACTIONS, CAP_DOCKER, CAP_FIRECRACKER, CAP_SHARDS, CAP_FACTS, CAP_JOB_TTY];
        let others = CAP_UPGRADE | CAP_TAKEOVER | CAP_DIRS | CAP_TAKEOVER_STOP | CAP_SYNC | CAP_FRONT_DOOR | CAP_REPOS;
        assert!(CAP_REPOS.is_power_of_two() && CAP_REPOS & (CAP_UPGRADE | CAP_TAKEOVER | CAP_DIRS | CAP_TAKEOVER_STOP | CAP_SYNC | CAP_FRONT_DOOR) == 0);
        assert!(
            CAP_OUTPOST.is_power_of_two() && CAP_OUTPOST & (CAP_UPGRADE | CAP_TAKEOVER | CAP_DIRS | CAP_TAKEOVER_STOP | CAP_SYNC | CAP_FRONT_DOOR | CAP_REPOS) == 0,
            "CAP_OUTPOST is a bit of its own"
        );
        let mut seen = 0u32;
        for c in ci {
            assert!(c.is_power_of_two() && c & others == 0 && c & seen == 0, "{c} is a bit of its own");
            seen |= c;
        }
        Ok(())
    }

    #[test]
    fn a_diagnosis_is_appended_after_every_older_variant() -> anyhow::Result<()> {
        let last_server = encode(&ServerMsg::UpdateAvailable { commit: "c".into(), build: "b".into(), from: "f".into() })?;
        for (i, m) in [ServerMsg::Diagnose { req: 7 }, ServerMsg::Repair { req: 8, action: "prune-versions".into() }].into_iter().enumerate() {
            let b = encode(&m)?;
            assert_eq!(b.first().copied(), last_server.first().map(|n| n + 1 + i as u8), "{m:?} comes right after the ones before it");
            assert_eq!(decode::<ServerMsg>(&b)?, m);
        }
        let last_agent = encode(&AgentMsg::Power { json: "{}".into() })?;
        let answer = AgentMsg::Answer { req: 7, json: Some("{}".into()) };
        let b = encode(&answer)?;
        assert_eq!(b.first().copied(), last_agent.first().map(|i| i + 1), "AgentMsg::Answer comes right after Power");
        assert_eq!(decode::<AgentMsg>(&b)?, answer);
        Ok(())
    }

    #[test]
    fn reading_files_is_appended_after_every_older_variant() -> anyhow::Result<()> {
        let last_server = encode(&ServerMsg::UpdateAvailable { commit: "c".into(), build: "b".into(), from: "f".into() })?;
        let ask = ServerMsg::HarnessFileRead { req: 9, session: "s".into(), path: "/tmp/a.png".into(), offset: 1 << 20, len: 1 << 20 };
        let b = encode(&ask)?;
        assert_eq!(b.first().copied(), last_server.first().map(|n| n + 3), "HarnessFileRead comes right after Repair");
        assert_eq!(decode::<ServerMsg>(&b)?, ask);
        let last_agent = encode(&AgentMsg::Power { json: "{}".into() })?;
        let answer = AgentMsg::HarnessFileData { req: 9, json: "{}".into(), data: vec![0x89, b'P', b'N', b'G'] };
        let b = encode(&answer)?;
        assert_eq!(b.first().copied(), last_agent.first().map(|n| n + 2), "HarnessFileData comes right after Answer");
        assert_eq!(decode::<AgentMsg>(&b)?, answer);
        let taken = CAP_UPGRADE
            | CAP_TAKEOVER
            | CAP_DIRS
            | CAP_TAKEOVER_STOP
            | CAP_SYNC
            | CAP_FRONT_DOOR
            | CAP_REPOS
            | CAP_OUTPOST
            | CAP_UPDATES
            | CAP_BLUE_GREEN
            | CAP_CI2
            | CAP_ACTIONS
            | CAP_DOCKER
            | CAP_FIRECRACKER
            | CAP_SHARDS
            | CAP_FACTS
            | CAP_JOB_TTY
            | CAP_DOCKER_ROOTLESS
            | CAP_REACH
            | CAP_CONVO
            | CAP_DOCTOR
            | 128;
        assert!(CAP_FILES.is_power_of_two() && CAP_FILES & taken == 0, "CAP_FILES is a bit of its own");
        let lanes = [LANE_CONTROL, LANE_TERM, LANE_LOGS, LANE_SYNC, LANE_REACH, 5, LANE_CONVO];
        assert!(LANE_FILES < 8 && !lanes.contains(&LANE_FILES), "a lane of its own, within the eight a peer has");
        Ok(())
    }

    #[test]
    fn ports_are_appended_after_previews() -> anyhow::Result<()> {
        let last_server = encode(&ServerMsg::Preview { req: 3, session: "s".into(), json: "{}".into() })?;
        let server = [
            ServerMsg::PortOpen { conn: 1, session: "s".into(), port: 5173 },
            ServerMsg::PortData { conn: 1, session: "s".into(), data: b"GET / HTTP/1.1\r\n".to_vec() },
            ServerMsg::PortAck { conn: 1, session: "s".into(), bytes: 65536 },
            ServerMsg::PortClose { conn: 1, session: "s".into() },
        ];
        for (i, m) in server.into_iter().enumerate() {
            let b = encode(&m)?;
            assert_eq!(b.first().copied(), last_server.first().map(|n| n + 1 + u8::try_from(i).unwrap_or(0)), "{m:?} comes right after the ones before it");
            assert_eq!(decode::<ServerMsg>(&b)?, m);
        }
        let last_agent = encode(&AgentMsg::StreamEvent { stream: "v".into(), json: "{}".into() })?;
        let agent = [
            AgentMsg::PortOpened { conn: 1, error: None },
            AgentMsg::PortData { conn: 1, data: b"HTTP/1.1 200 OK\r\n".to_vec() },
            AgentMsg::PortAck { conn: 1, bytes: 9 },
            AgentMsg::PortClose { conn: 1, error: Some("reset".into()) },
        ];
        for (i, m) in agent.into_iter().enumerate() {
            let b = encode(&m)?;
            assert_eq!(b.first().copied(), last_agent.first().map(|n| n + 1 + u8::try_from(i).unwrap_or(0)), "{m:?} comes right after the ones before it");
            assert_eq!(decode::<AgentMsg>(&b)?, m);
        }
        assert!(CAP_PORTS.is_power_of_two() && CAP_PORTS > CAP_PREVIEW);
        assert!(CAP_ENGINES.is_power_of_two() && CAP_ENGINES > CAP_PORTS);
        assert!(LANE_PORTS == LANE_STREAM + 1 && LANE_PORTS < crate::net::limits(true).lanes_per_peer, "a lane of its own, within what a peer allows");
        Ok(())
    }

    /// CP-T3.2: a message for an epoch goes on the wire after everything there was before it, so a
    /// runner from before reads every older frame as it did.
    #[test]
    fn messages_for_an_epoch_are_appended_after_the_wires() -> anyhow::Result<()> {
        // After the wire's `Caps` (53) and `Wire` (54), the cluster group's `Cluster` (55) and the
        // restarts' `Kept` (56), which landed first.
        let kept = encode(&ServerMsg::Kept { sessions: Vec::new() })?;
        let m = ServerMsg::HarnessSend { session: "s".into(), epoch: 3, json: r#"{"type":"send","id":"m1","text":"hi"}"#.into() };
        let b = encode(&m)?;
        assert_eq!(b.first().copied(), kept.first().map(|n| n + 1), "it comes right after the ones before it");
        assert_eq!(b.first().copied(), Some(57));
        assert_eq!(decode::<ServerMsg>(&b)?, m);
        // Past `Build`'s 32 bits (the last of which is `CAP_CLUSTER`), clear of `CAP_WIRE`.
        assert!(CAP_INBOX.is_power_of_two() && CAP_INBOX > u64::from(u32::MAX) && CAP_INBOX & (CAP_WIRE | CAP_NET_DROPS) == 0);
        Ok(())
    }

    #[test]
    fn workspaces_are_appended_after_ports() -> anyhow::Result<()> {
        let last = encode(&ServerMsg::PortClose { conn: 1, session: "s".into() })?;
        let m = ServerMsg::Workspace { req: 4, session: "s".into(), json: r#"{"op":"git"}"#.into() };
        let b = encode(&m)?;
        assert_eq!(b.first().copied(), last.first().map(|n| n + 1), "it comes right after the ones before it");
        assert_eq!(decode::<ServerMsg>(&b)?, m);
        assert!(CAP_WORKSPACE.is_power_of_two() && CAP_WORKSPACE > CAP_ENGINES && CAP_ENGINES > CAP_PORTS);
        Ok(())
    }

    #[test]
    fn previews_are_appended_after_streams() -> anyhow::Result<()> {
        let last = encode(&ServerMsg::StreamClose { stream: "v".into(), session: "s".into() })?;
        let m = ServerMsg::Preview { req: 3, session: "s".into(), json: "{\"op\":\"look\"}".into() };
        let b = encode(&m)?;
        assert_eq!(b.first().copied(), last.first().map(|n| n + 1), "Preview comes right after StreamClose");
        assert_eq!(decode::<ServerMsg>(&b)?, m);
        assert!(CAP_PREVIEW.is_power_of_two() && CAP_PREVIEW > CAP_STREAM);
        Ok(())
    }

    #[test]
    fn streams_are_appended_after_every_older_variant() -> anyhow::Result<()> {
        let last_server = encode(&ServerMsg::HarnessFileRead { req: 1, session: "s".into(), path: "/p".into(), offset: 0, len: 1 })?;
        let after = [
            ServerMsg::StreamOpen { stream: "v".into(), session: "s".into(), json: "{}".into() },
            ServerMsg::StreamControl { stream: "v".into(), session: "s".into(), json: "{}".into() },
            ServerMsg::StreamInput { stream: "v".into(), session: "s".into(), json: "[]".into() },
            ServerMsg::StreamClose { stream: "v".into(), session: "s".into() },
        ];
        for (i, m) in after.into_iter().enumerate() {
            let b = encode(&m)?;
            assert_eq!(b.first().copied(), last_server.first().map(|n| n + 1 + u8::try_from(i).unwrap_or(0)), "{m:?} comes right after the ones before it");
            assert_eq!(decode::<ServerMsg>(&b)?, m);
        }
        let last_agent = encode(&AgentMsg::HarnessFileData { req: 1, json: "{}".into(), data: vec![] })?;
        for (i, m) in [AgentMsg::StreamFrame { stream: "v".into(), data: vec![b'v', b'k'] }, AgentMsg::StreamEvent { stream: "v".into(), json: "{}".into() }].into_iter().enumerate() {
            let b = encode(&m)?;
            assert_eq!(b.first().copied(), last_agent.first().map(|n| n + 1 + u8::try_from(i).unwrap_or(0)), "{m:?} comes right after the ones before it");
            assert_eq!(decode::<AgentMsg>(&b)?, m);
        }
        assert!(CAP_STREAM.is_power_of_two() && CAP_STREAM > CAP_FILES && CAP_STREAM < 1 << 24);
        assert!(LANE_STREAM == 8 && LANE_STREAM < crate::net::limits(true).lanes_per_peer, "a lane past the first eight, within what a peer allows");
        Ok(())
    }

    #[test]
    fn pool_executors_are_appended_after_every_older_variant() -> anyhow::Result<()> {
        let last_server = encode(&ServerMsg::Workspace { req: 1, session: "s".into(), json: "{}".into() })?;
        let start = ServerMsg::Executor { json: "{}".into() };
        let b = encode(&start)?;
        assert_eq!(b.first().copied(), last_server.first().map(|n| n + 1), "ServerMsg::Executor comes right after Workspace");
        assert_eq!(decode::<ServerMsg>(&b)?, start);
        let last_agent = encode(&AgentMsg::PortClose { conn: 1, error: None })?;
        let said = AgentMsg::Executor { json: "{}".into() };
        let b = encode(&said)?;
        assert_eq!(b.first().copied(), last_agent.first().map(|n| n + 1), "AgentMsg::Executor comes right after PortClose");
        assert_eq!(decode::<AgentMsg>(&b)?, said);
        let others = CAP_WORKSPACE | CAP_ENGINES | CAP_PORTS | CAP_PREVIEW | CAP_STREAM | CAP_FILES | CAP_DOCTOR | CAP_CONVO | CAP_DOCKER_ROOTLESS | CAP_REACH | CAP_REPOS | CAP_JOB_TTY | CAP_FACTS | CAP_SHARDS | CAP_FIRECRACKER | CAP_DOCKER | CAP_ACTIONS | CAP_CI2;
        assert!(CAP_POOLS.is_power_of_two() && CAP_POOLS & others == 0, "CAP_POOLS is a bit of its own");
        Ok(())
    }

    #[test]
    fn receipts_are_appended_after_pool_executors() -> anyhow::Result<()> {
        let last = encode(&ServerMsg::Executor { json: "{}".into() })?;
        let got = ServerMsg::Received { job: "j".into() };
        let b = encode(&got)?;
        assert_eq!(b.first().copied(), last.first().map(|n| n + 1), "ServerMsg::Received comes right after Executor");
        assert_eq!(decode::<ServerMsg>(&b)?, got);
        assert!(CAP_RECEIVED.is_power_of_two() && CAP_RECEIVED > CAP_POOLS);
        Ok(())
    }

    #[test]
    fn undeploys_are_appended_after_receipts_and_executors() -> anyhow::Result<()> {
        let last_server = encode(&ServerMsg::Received { job: "j".into() })?;
        let ask = ServerMsg::Undeploy { json: "{}".into() };
        let b = encode(&ask)?;
        assert_eq!(b.first().copied(), last_server.first().map(|n| n + 1), "ServerMsg::Undeploy comes right after Received");
        assert_eq!(decode::<ServerMsg>(&b)?, ask);
        let last_agent = encode(&AgentMsg::Executor { json: "{}".into() })?;
        let said = AgentMsg::Undeployed { json: "{}".into() };
        let b = encode(&said)?;
        assert_eq!(b.first().copied(), last_agent.first().map(|n| n + 1), "AgentMsg::Undeployed comes right after Executor");
        assert_eq!(decode::<AgentMsg>(&b)?, said);
        assert!(CAP_UNDEPLOY.is_power_of_two() && CAP_UNDEPLOY > CAP_RECEIVED);
        Ok(())
    }

    #[test]
    fn observe_messages_are_appended_after_every_older_variant() -> anyhow::Result<()> {
        // Right after main's last (deployed first): a machine's limit on agents at work, each way.
        let last_server = encode(&ServerMsg::Identity { json: "{}".into() })?;
        let s = ServerMsg::Observe { json: "{}".into(), bytes: vec![1, 2] };
        let b = encode(&s)?;
        assert_eq!(b.first().copied(), last_server.first().map(|n| n + 1), "ServerMsg::Observe comes right after Identity");
        assert_eq!(decode::<ServerMsg>(&b)?, s);
        let last_agent = encode(&AgentMsg::Identity { json: "{}".into() })?;
        let a = AgentMsg::Observe { json: "{}".into(), bytes: vec![3] };
        let b = encode(&a)?;
        assert_eq!(b.first().copied(), last_agent.first().map(|n| n + 1), "AgentMsg::Observe comes right after Identity");
        assert_eq!(decode::<AgentMsg>(&b)?, a);
        let every = [
            CAP_UPGRADE,
            CAP_TAKEOVER,
            CAP_DIRS,
            CAP_TAKEOVER_STOP,
            CAP_SYNC,
            CAP_FRONT_DOOR,
            CAP_OUTPOST,
            CAP_REPOS,
            CAP_UPDATES,
            CAP_BLUE_GREEN,
            CAP_CI2,
            CAP_ACTIONS,
            CAP_DOCKER,
            CAP_FIRECRACKER,
            CAP_SHARDS,
            CAP_FACTS,
            CAP_JOB_TTY,
            CAP_DOCKER_ROOTLESS,
            CAP_REACH,
            CAP_CONVO,
            CAP_DOCTOR,
            CAP_FILES,
            CAP_STREAM,
            CAP_PREVIEW,
            CAP_PORTS,
            CAP_ENGINES,
            CAP_WORKSPACE,
            CAP_POOLS,
            CAP_RECEIVED,
            CAP_UNDEPLOY,
            CAP_CLUSTER,
        ];
        assert!(CAP_OBSERVE.is_power_of_two() && every.iter().all(|c| c & CAP_OBSERVE == 0), "CAP_OBSERVE is a bit of its own");
        const { assert!(LANE_OBSERVE != LANE_CONVO && LANE_OBSERVE != LANE_FILES && LANE_OBSERVE != LANE_STREAM && LANE_OBSERVE != LANE_PORTS) };
        Ok(())
    }

    #[test]
    fn the_conversation_feed_is_appended_after_every_older_variant() -> anyhow::Result<()> {
        let last_server = encode(&ServerMsg::JobExec { job: "j".into(), session: "s".into(), command: "c".into() })?;
        let after = [
            ServerMsg::Convo { json: "{}".into(), data: vec![1, 2] },
            ServerMsg::HarnessPackage { session: "s".into(), offset: 3, data: vec![4], done: true },
            ServerMsg::HarnessRelease { session: "s".into() },
        ];
        for (i, m) in after.into_iter().enumerate() {
            let b = encode(&m)?;
            assert_eq!(b.first().copied(), last_server.first().map(|n| n + 1 + i as u8), "{m:?} comes right after the ones before it");
            assert_eq!(decode::<ServerMsg>(&b)?, m);
        }
        let last_agent = encode(&AgentMsg::ReachAsk { req: 1, json: "{}".into() })?;
        let convo = AgentMsg::Convo { json: "{}".into(), data: Vec::new() };
        let b = encode(&convo)?;
        assert_eq!(b.first().copied(), last_agent.first().map(|i| i + 1), "AgentMsg::Convo comes right after ReachAsk");
        assert_eq!(decode::<AgentMsg>(&b)?, convo);
        let all = [CAP_UPGRADE, CAP_TAKEOVER, CAP_DIRS, CAP_TAKEOVER_STOP, CAP_SYNC, CAP_FRONT_DOOR, CAP_REPOS, CAP_OUTPOST, CAP_CI2, CAP_ACTIONS, CAP_DOCKER, CAP_FIRECRACKER, CAP_SHARDS, CAP_FACTS, CAP_JOB_TTY, CAP_REACH];
        assert!(CAP_CONVO.is_power_of_two() && all.iter().all(|c| c & CAP_CONVO == 0), "CAP_CONVO is a bit of its own");
        assert!(CAP_DOCKER_ROOTLESS.is_power_of_two() && all.iter().chain([&CAP_CONVO]).all(|c| c & CAP_DOCKER_ROOTLESS == 0), "CAP_DOCKER_ROOTLESS is a bit of its own");
        // Observe's and updates' bits, taken elsewhere; a lane of its own, within the eight a peer has.
        const { assert!(CAP_CONVO & (128 | 256 | 512) == 0) };
        const { assert!(LANE_CONVO > LANE_REACH && LANE_CONVO != 5 && LANE_CONVO < 8) };
        Ok(())
    }
}
