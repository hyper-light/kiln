//! A runner's reach node (`docs/reach.md` §4): its encrypted links to other runners, the runs it
//! follows on them, and the runs it does for them. One task owns all of it; the agent feeds it the
//! server's frames, local tools (`kiln run`, the agents' MCP tools) talk to it through a
//! [`Handle`].
//!
//! Asking side: one session per runner it talks to, carried by one link at a time. A link that
//! drops is replaced (backoff from 200 ms to 5 s) and the session resumed: each run it follows
//! continues from the last byte that arrived. A detached run whose client went is followed on
//! alone: its output taken and let go, its link made again after a drop, until it ends.
//!
//! Doing side: a run outlives its link. Its output waits (up to [`BUFFER`], then the command waits
//! too) until the asker's session comes back on a new link, for as long as the run's linger allows.
//! A detached run ([`wire::DETACHED`]) waits for no one: with [`BUFFER`] held and no link, or nothing
//! taken for [`GIVE_WAY`], its oldest output gives way, counted as lost.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use futures::FutureExt as _;
use futures::channel::oneshot;
use serde::Serialize;
use serde_json::{Value, json};

use super::directory::RunnerInfo;
use super::e2e::{self, Identity, Pins, Tls, Trust};
use super::relay::Announce;
use super::serve;
use super::sync::Mirror;
use super::wire::{self, Ask, Deframer, Host, Resume, RunSpec, Say, Signal, Stream, SyncAsk, SyncSay};
use crate::proto::AgentMsg;

/// Output a run holds for its asker before the command itself is made to wait.
pub const BUFFER: u64 = 16 << 20;
/// Ciphertext per relayed frame.
const FRAME: usize = 256 * 1024;
/// How long a run waits for its asker to come back, unless it says otherwise.
const LINGER: Duration = Duration::from_secs(15 * 60);
/// A detached run's output held at [`BUFFER`] with a link up but none of it taken this long (an
/// asker from before detached runs were followed, or a stalled one) gives way, as with no link.
const GIVE_WAY: Duration = Duration::from_secs(10);
/// A finished run nobody collected is dropped after this long without a link.
const UNCOLLECTED: Duration = Duration::from_secs(10 * 60);
/// A link that has not finished its handshake in this long is given up.
const HANDSHAKE: Duration = Duration::from_secs(15);
/// The directory is asked for again when older than this.
const DIRECTORY_TTL: Duration = Duration::from_secs(30);
/// A question for the directory, and what waits on its answer (a local tool, a peer to link to, a
/// link to take), is given up unanswered after this.
const DIRECTORY_WAIT: Duration = Duration::from_secs(10);
/// A peer with nothing to follow keeps its link this long.
pub(super) const IDLE_LINK: Duration = Duration::from_secs(300);
/// A run told to stop for its timeout is killed if it hasn't ended this long after.
pub(super) const KILL_AFTER: Duration = Duration::from_secs(5);
/// A question for the server an agent's tools asked ([`Handle::query`]) is given up after this
/// (`agents.wait` waits up to 10 minutes).
const QUERY_TIMEOUT: Duration = Duration::from_secs(660);

#[derive(Debug, Clone)]
pub struct Config {
    pub sessions_only: bool,
    pub session_executor: bool,
    /// This runner's name (its certificate's).
    pub name: String,
    /// Where its identity and pins live (`<state>/reach`).
    pub dir: PathBuf,
    /// It takes links from other runners.
    pub accept: bool,
    /// Where copies of other runners' trees live (`~/.kiln/reach`).
    pub mirrors: PathBuf,
    /// Who takes over what another runner hands this one (an agent session moving here); None:
    /// hand-overs are refused. A lock-free queue (`crate::memory::queue`; goal 5, plan 01a1a59c2aae).
    pub adopt: Option<crate::memory::queue::Sender<Adoption>>,
    /// Effective authenticated transfer policy. Unknown refuses storage; Off is an explicit
    /// unset operator reserve, never a guessed free-space allowance.
    pub adopt_policy: crate::harness::moving::stream::StoragePolicy,
    /// The copies' uses, for their keeper (`super::keeper`, docs/reach.md §5.1): each sync and run
    /// holds its copy in use while it's at it.
    pub using: Arc<super::keeper::Using>,
    /// The cache whose objects this runner's peers may ask for (docs/ci.md W24-R27); `None`, the
    /// running cache service's.
    pub objects: Option<Arc<crate::runner::work::store::Store>>,
    /// Placement's admission measures its machine itself on events, its decisions reading the last
    /// measure (`crate::sense::Sensor` on [`Config::mirrors`]' volume, AUDIT L1, L2, W05-R26), not
    /// by the host sampler's readings: a runner's. Off, it admits against the readings it's fed
    /// ([`In::Sampled`]), as tests do.
    pub sense: bool,
    /// What it does with work on battery (`[runner] on_battery`, W05-R26).
    pub on_battery: kiln_ci::pace::power::OnBattery,
    /// What its placement decides by (`[reach]`'s placement settings, `crate::config::Reach::place`:
    /// `overcommit_cpu`, `backfill` (W05-R39), `predicted_order` (W05-R09), `tokens` (LB08)): kiln's
    /// own until the person declares them.
    pub place: kiln_ci::place::runner::Settings,
    /// The highest reach version it speaks ([`wire::VERSION`]; a test's 1 stands in for a build from
    /// before, which carries no custody records).
    pub version: u32,
    /// kiln's root (its CA, DER), which the custody records another runner hands this one chain to
    /// (docs/ci.md W27-R08, `super::custody`).
    pub root: Vec<u8>,
    /// The machine's capacity keeper (`[capacity]`, docs/lb.md "A machine's keeper"): where it's
    /// named, every start here reserves its room through it and starts on its grant alone. None:
    /// it admits on its own room, as ever.
    pub capacity: Option<crate::capacity::KeeperAt>,
    /// Direct P2P / relayed routed harness messages targeting a session owned by this runner.
    pub harness_send: Option<crate::memory::queue::Sender<super::quic::HarnessSendAsk>>,
    /// Per-session conversation Raft messages from peer runners (direct `hyper-quic` or relayed).
    pub convo_raft: Option<crate::memory::queue::Sender<super::quic::ConvoRaftIn>>,
    /// Bind a direct `hyper-quic` UDP endpoint for server-to-server / runner-to-runner forwarding.
    pub direct_quic: bool,
}

/// Something another runner hands this one to take over, whole: `reply` says whether it was.
pub struct Adoption {
    /// The runner it comes from.
    pub from: String,
    pub data: crate::harness::moving::stream::Spool,
    pub reply: oneshot::Sender<Result<(), String>>,
}

impl std::fmt::Debug for Adoption {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Adoption").field("from", &self.from).field("bytes", &self.data.len()).finish()
    }
}

/// The most a hand-over may carry.
pub const ADOPT_MAX: usize = 512 << 20;

/// What begins a runner's refusal of a hand-over it looked at and didn't take (`Host::adopt`, and
/// this node's own refusals of one it never had all of): the session isn't there. Any other refusal
/// (from a runner from before it) can't say so after a try whose answer was lost.
pub const NOT_TAKEN: &str = "not taken: ";
/// A hand-over a runner had all of, dropped before it said how taking it over went (it stopped).
pub const DROPPED: &str = "it was dropped before it was taken over";

/// How handing a session to another runner went, short of its taking it over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotAdopted {
    /// It isn't there: refused, or not all of it went.
    Refused(String),
    /// All of it went and no answer came (the link closed, or the runner took too long): it may run
    /// there now.
    Unknown(String),
}

impl std::fmt::Display for NotAdopted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(why) => f.write_str(why),
            Self::Unknown(why) => write!(f, "no answer came, and it may run there now: {why}"),
        }
    }
}

/// How one try at a hand-over fell short.
enum Missed {
    /// The link closed before all of it went (tried again).
    Interrupted(String),
    /// It couldn't be sent: no link, or the runner stopped taking it on the way.
    Failed(String),
    /// All of it went, and no answer came.
    Unanswered(String),
    /// The runner said why it can't take it.
    Refused(String),
}
/// Bytes of a hand-over per message.
const ADOPT_PIECE: usize = 1 << 20;

impl Config {
    fn link_features(&self, detector: bool) -> Vec<String> {
        use crate::proto::feature as f;
        let mut features = f::for_session_host(self.session_executor, detector);
        if self.sessions_only {
            features.retain(|name| matches!(name.as_str(), f::LINK_FEATURES | f::SESSION_STARTS | f::P2P_MAIL | f::P2P_REDIRECT | f::AUTHORITY_MAIL | f::CONVO_RAFT | f::CONVO_RAFT_V2 | f::CONVO_RAFT_V3 | f::P2P_DATAGRAM_V1 | f::P2P_TRANSPORT_V1 | f::P2P_SWIM_DETECTOR_V1 | f::P2P_RAFT_CONTROL_V1 | f::CONVO_EXECUTOR | f::CONVO_NAME_CHARTER | f::CONVO_LIVENESS));
            features.push(f::SESSION_LINK_ONLY.to_owned());
        }
        features
    }

    fn accepts_word(&self, word: &Ask) -> bool {
        !self.sessions_only || matches!(word, Ask::Hello { .. } | Ask::Features { .. } | Ask::Ping { .. } | Ask::Unread { .. } | Ask::HarnessSend { .. } | Ask::ConvoRaft { .. })
    }

    /// A runner's usual settings: identity under `state`, copies under `~/.kiln/reach`.
    pub fn for_runner(name: &str, state: &std::path::Path, accept: bool) -> Self {
        Self { sessions_only: false, session_executor: false, name: name.to_owned(), dir: state.join("reach"), accept, mirrors: crate::os::home_dir().join(".kiln").join("reach"), adopt: None, adopt_policy: crate::harness::moving::stream::StoragePolicy::Unknown, using: Arc::default(), objects: None, sense: true, on_battery: kiln_ci::pace::power::OnBattery::default(), place: kiln_ci::place::runner::Settings::default(), version: wire::VERSION, root: Vec::new(), capacity: None, harness_send: None, convo_raft: None, direct_quic: true }
    }
}

/// What follows a run on another runner receives: a lock-free queue (`crate::memory::queue`; goal 5, plan
/// 01a1a59c2aae), unbounded as the channel it was, so the node never waits on it (the run's window bounds
/// what's in flight).
pub type Says = crate::memory::queue::Sender<Say>;

/// Messages into the node.
pub enum In {
    /// A frame of a link, relayed by the server ([`crate::proto::ServerMsg::Reach`]).
    Frame { from: String, link: String, open: bool, data: Vec<u8>, close: Option<String> },
    /// The server's answer to a question ([`crate::proto::ServerMsg::ReachAnswer`]).
    Answer { req: u64, answer: Value },
    /// The connection to the server came up (true) or went (false).
    Server(bool),
    /// Whether the server takes word of a message a link couldn't read (it says
    /// [`crate::proto::CAP_UNREAD`]: [`crate::proto::AgentMsg::LinkUnread`]).
    Unread(bool),
    /// Persisted authenticated Offered policy, enqueued before destination Ready. This event
    /// precedes any package the source is then allowed to send, even on a different link.
    AdoptPolicy(crate::harness::moving::stream::StoragePolicy),
    Local(Local),
    /// An event of a run this node does for another runner.
    Ran { key: (String, String), id: u64, ev: serve::Event },
    /// What a sync this node does for another runner says: with its commit, the custody frame that
    /// goes ahead of it and the copy's tree digest (docs/ci.md W27-R08).
    Synced { key: (String, String), say: SyncSay, custody: Option<String>, tree: Option<String> },
    /// Whether this runner took over what another handed it.
    Adopted { key: (String, String), id: u64, error: Option<String> },
    /// Reply from this runner's local session inbox for a relayed `Ask::HarnessSend`.
    HarnessSaid { key: (String, String), id: u64, reply: wire::P2pSendReply },
    /// The time this node's own timer asked for (`Node::tick_timer`): the soonest of its own items'
    /// due times (goal 9: loops wake on what they wait for; a loop sent it each second before).
    Tick,
    /// A reading of this machine's host sampler: placement's room (docs/needs.md E5), or, where
    /// placement measures itself ([`Config::sense`]), a moment to measure again.
    Sampled(crate::metrics::HostSample),
    /// W13-R01: this process's event-driven facts, without a round trip through the directory.
    LocalFacts(Box<kiln_ci::facts::RunnerFacts>),
    /// The time placement's timer asked for (`super::place::Placer::timer`).
    PlaceTick,
    /// Whether the server takes this runner's admission hints (it named
    /// [`crate::proto::feature::OFFERS`]): it's told the whole of them when it does.
    Offers(bool),
    /// Another runner's room as the server passed it on ([`crate::proto::ServerMsg::Offers`]):
    /// this node's owner chooses where to probe by it.
    Hint(String),
    /// kiln's server asks this node to own an agent session's start (AUDIT M4,
    /// [`crate::proto::ServerMsg::Place`], JSON `super::place::SessionAsk`): what placement says
    /// of it goes back as [`AgentMsg::Placed`] under `req`.
    SessionPlace { req: u64, json: String },
    /// This runner takes nothing new (draining: an upgrade pending, or retiring), or does again.
    Drain(bool),
    /// Its pace as sense measured it on an event (W05-R26, `crate::sense::pace`), and whether its
    /// battery drains it, why.
    Paced(kiln_ci::pace::Pace, Option<String>),
    /// The topology's reading at this machine's host sample (LB08): its QUIC round trip to the
    /// server and its interfaces' counters.
    Topo(super::topo::Read),
    /// The OS's events woke this runner's pace (PSI triggers, power and thermal notifications,
    /// W05-R26): its machine is measured again once this input is done, as no decision does.
    Woke,
    /// The time the detector's timer asked for (`kiln_ci::detect`, LB03): an answer a send owed
    /// may be overdue.
    Overdue,
    /// A link to this machine's capacity keeper opened (`crate::capacity::links`; docs/lb.md "A
    /// machine's keeper"): placement's holding says its words on `say`, in order, until it ends.
    KeeperLinked(crate::memory::queue::Sender<kiln_seams::capacity::ToKeeper>),
    /// The keeper's word on that link: an answer to the oldest word said, or a hint.
    KeeperHeard(kiln_seams::capacity::ToHolder),
    /// That link ended: `Died` (its transport found the keeper gone) or `Reset` (the keeper
    /// started again, or reset it).
    KeeperEnded(kiln_ci::place::keeper::WaitEnded),
}

/// What local tools ask of the node.
pub enum Local {
    Directory { missing: Option<String>, reply: oneshot::Sender<anyhow::Result<Vec<RunnerInfo>>> },
    /// A snapshot read from the embedded runner’s own authoritative Hub.
    ServerDirectory { runners: Vec<RunnerInfo>, reply: oneshot::Sender<()> },
    /// A sync of tree `key` to `peer` moved `bytes` in `us` (LB08: the pair's rate, and what the
    /// next sync of the tree is expected to move).
    Transferred { peer: String, key: String, bytes: u64, us: u64 },
    /// What this node's owner is given for each runner (LB08): latency, rate, outages, and the
    /// time a sync of tree `key` there is expected to take, µs.
    Links { key: Option<String>, reply: oneshot::Sender<BTreeMap<String, (kiln_ci::topo::Link, Option<u64>)>> },
    /// Link up to `peer` (if it is not), answering with the machine it is.
    Connect { peer: String, reply: oneshot::Sender<anyhow::Result<Host>> },
    /// Run on `peer`; what the run says goes to `says`. Answers with its id: `spec`'s when it has
    /// one ([`Local::Reserve`]), its custody frames (`custody`, JSON) going ahead of it. `with`:
    /// what the asker knows of it (`super::history::With`, JSON) for a runner that takes it
    /// ([`Ask::RunWith`]). `evidence` (attention plan 01a199e1b177752e84dad5dc990e6a15) is told whether
    /// its exit was the peer's own.
    Run { peer: String, spec: Box<RunSpec>, with: Option<String>, says: Says, evidence: Option<crate::memory::queue::Sender<bool>>, reply: oneshot::Sender<u64>, custody: Vec<String> },
    /// The id the next run on `peer` gets, and the session it's numbered in (what its custody
    /// records name it by, docs/ci.md W27-R08).
    Reserve { peer: String, reply: oneshot::Sender<(u64, String)> },
    /// The version of the link up to `peer` (None: none is up), and the receipt of sync `key`'s
    /// workspace it said, taken.
    Custody { peer: String, key: String, reply: oneshot::Sender<(Option<u32>, Option<String>)> },
    /// Something more for a run (input, a signal, Forget).
    Ask { peer: String, ask: Ask },
    /// Follow a sync of `key` on `peer` (what it says goes to `says`), then send it `asks`.
    Sync { peer: String, key: String, says: crate::memory::queue::Sender<SyncSay> },
    SyncAsk { peer: String, ask: SyncAsk },
    /// Stop following a run or a sync.
    Leave { peer: String, run: Option<u64>, sync: Option<String> },
    /// A detached run's client went: the run is followed on alone ([`Follow::detached`]); `reply`
    /// hears the session it's followed in (what follows it on after a restart names, `super::told`).
    Detach { peer: String, run: u64, reply: Option<oneshot::Sender<String>> },
    /// Follow on detached run `run` of session `session` on `peer`, as a runner process before this
    /// one did (`super::told`, after a restart or upgrade): whether it can be.
    Refollow { peer: String, session: String, run: u64, says: Says, reply: oneshot::Sender<bool> },
    /// A test's: `bytes` as they are, on this node's link to `peer`, as if a message.
    #[cfg(test)]
    Garble { peer: String, bytes: Vec<u8> },
    /// A test's: when this node next has something to do on its own, and what its timer is set for
    /// (goal 9).
    #[cfg(test)]
    Due { reply: oneshot::Sender<(Option<Instant>, Option<Instant>)> },
    /// A test's: placement's records kept in `records` from now on (a store that refuses, then
    /// takes).
    #[cfg(test)]
    KeepIn { records: Arc<dyn kiln_seams::Records> },
    Status { reply: oneshot::Sender<Value> },
    /// Forget a runner's pinned key (it was reinstalled).
    Forget { runner: String, reply: oneshot::Sender<bool> },
    /// Follow a hand-over to `peer` (what it says goes to `says`); answers with its id.
    AdoptFollow { peer: String, says: Says, reply: oneshot::Sender<u64> },
    /// A question for the server (JSON), answered with its answer (JSON).
    Query { json: String, reply: oneshot::Sender<anyhow::Result<String>> },
    /// A run's ask of its server's run-lease broker (JSON), answered with its answer (JSON): words wiped as they're let
    /// go of ([`Handle::lessor`]).
    Lessor { json: crate::secrets::lessor::Words, reply: oneshot::Sender<anyhow::Result<String>> },
    /// Place a run this node owns (docs/needs.md E5): what placement says of it goes to `says`.
    /// Answers whether placement is ready (this machine measured, the directory known); when it
    /// isn't, the run is placed as before.
    Place { ask: Box<kiln_ci::place::ask::Ask>, says: crate::memory::queue::Sender<super::place::Placed>, asker: Option<super::told::Answers>, reply: oneshot::Sender<bool> },
    /// A run of this node's is about to start on `runner` under `fence`: whether it still may.
    PlaceStarting { run: String, runner: String, fence: kiln_ci::sched::Fence, reply: oneshot::Sender<bool> },
    /// Run on `peer` under claim `fence` of run `run`: its start said first, then the spec.
    PlaceRun { peer: String, run: String, fence: kiln_ci::sched::Fence, spec: Box<RunSpec>, says: Says, evidence: Option<crate::memory::queue::Sender<bool>>, reply: oneshot::Sender<u64>, custody: Vec<String> },
    /// A run of this node's that placement started here is up (`ended` None), or ended.
    PlaceLocal { run: String, ended: Option<bool>, pid: Option<u32>, born: Option<u64>, key: Option<String> },
    /// Its asker doesn't want a run any more.
    PlaceCancel { run: String },
    /// A placed run given up before its start was said anywhere (W05-R03): its claim goes.
    PlaceUnsaid { run: String },
    /// CI leg `ask.run`, assigned this runner: admitted against placement's ledger, or refused and
    /// why (AUDIT M4, G1).
    Leg { ask: Box<kiln_ci::place::ask::Ask>, reply: oneshot::Sender<Result<(), String>> },
    /// CI leg `run` ended here.
    LegEnded { run: String, ok: bool },
    /// An agent session placed here under `claim` started (`true` answered: its claim was live).
    SessionStarted { claim: super::place::Claim, at: Option<super::place::Group>, reply: oneshot::Sender<bool> },
    /// An agent session placed here under `claim` ended.
    SessionEnded { claim: super::place::Claim },
    /// A command whose work outlived this node's process before this one ended
    /// (`Placer::take_outlived`): its process exited, what it left running ended with it.
    PlaceOutlived { owner: String, epoch: u64, run: String },
    /// What this runner's admission holds, for a view (JSON).
    PlaceView { reply: oneshot::Sender<Value> },
    /// The box an agent session placed here under `claim` runs as (`Handle::box_of`).
    BoxOf { claim: super::place::Claim, reply: oneshot::Sender<Option<kiln_ci::place::holder::BoxName>> },
    /// An agent session placed here under `claim` reads its use from `at` (`Handle::session_grouped`).
    SessionGrouped { claim: super::place::Claim, at: super::place::Group },
    /// Placement's records (`Handle::records`).
    Records { reply: oneshot::Sender<Option<Arc<dyn kiln_seams::Records>>> },
    /// Forward a routed harness message to `peer` over its reach link (relayed fallback when direct `hyper-quic` is unavailable).
    HarnessSend { peer: String, session: String, epoch: Option<u64>, json: String, reply: oneshot::Sender<anyhow::Result<wire::P2pSendReply>>, room: super::quic::FrameCharge, deadline: Instant },
    CancelHarness(String),
    /// Send a per-session conversation Raft message to `peer` over reach (relayed fallback when direct `hyper-quic` is unavailable).
    ConvoRaft { peer: String, session: String, bytes: Vec<u8>, room: super::quic::FrameCharge },
    /// Connected peer runner names known to this node.
    KnownPeers { reply: oneshot::Sender<Vec<String>> },
}

/// Shared lock-free state carried behind a single `Arc` on [`Handle`] so `Handle` keeps its
/// compact inline footprint (and never trips `large_enum_variant` on `reach::mcp::Link`).
struct HandleState {
    announce: Announce,
    /// Whether the runner's control uplink to the central server is currently connected.
    server_connected: std::sync::atomic::AtomicBool,
    /// Enrolled reach peer name of the central server's local agent (if enabled), learned from
    /// `Question::Directory`'s optional `"server_peer"` field.
    server_peer: arc_swap::ArcSwapOption<String>,
    /// Lock-free view of peer capabilities (`transport_v1`, `datagram_v1`, `redirect_v1`).
    peer_caps: crate::rcu::Rcu<HashMap<String, crate::convo::transport::PeerCaps>>,
}

/// How the agent and local tools reach the node. What the network and the node's own runs say
/// goes in unbounded (the agent never waits on the node: windows bound what is in flight); local
/// tools wait their turn. Both lock-free queues (`crate::memory::queue`; goal 5, plan 01a1a59c2aae, its
/// top goal): an async-channel's wait took event-listener's `Mutex`, the runner's loop sending every
/// frame on its shard and the node waiting on its own.
#[derive(Clone)]
pub struct Handle {
    relay_frames: Arc<super::quic::FrameRoom>,
    net: crate::memory::queue::Sender<In>,
    tx: crate::memory::queue::Sender<In>,
    state: Arc<HandleState>,
    busy: Arc<AtomicU64>,
    name: String,
    /// Where its identity and pins live, and the hashes of the trees it syncs.
    dir: PathBuf,
    /// kiln's root, for what other runners sign (docs/ci.md W27-R08).
    root: Arc<Vec<u8>>,
    fleet_key: Option<Arc<aws_lc_rs::signature::ParsedPublicKey>>,
    /// Placement's numbering of this process's boxes that reserve nothing (`Placer::numbering`).
    boxes: kiln_ci::place::holder::Numbering,
    routes: Arc<crate::fleet::sessions::Routes>,
    pub(crate) starts: Arc<crate::frontdoor::start_outbox::Outbox>,
    /// Direct server-to-server / runner-to-runner `hyper-quic` forwarding endpoint (when bound).
    quic: Option<super::quic::PeerQuic>,
}

static GLOBAL: std::sync::OnceLock<Handle> = std::sync::OnceLock::new();

/// This process's node, for what runs here without a handle passed to it (agent sessions moving).
pub fn set_global(h: Handle) {
    let _ = GLOBAL.set(h);
}

pub fn global() -> Option<&'static Handle> {
    GLOBAL.get()
}

/// Whether `features` advertises both direct P2P transport (`P2P_TRANSPORT_V1`) and kernel-stamped
/// node-pair liveness (`CONVO_LIVENESS`).
pub(crate) fn speaks_p2p_liveness(features: &[String]) -> bool {
    crate::proto::feature::speaks(features, crate::proto::feature::P2P_TRANSPORT_V1)
        && crate::proto::feature::speaks(features, crate::proto::feature::CONVO_LIVENESS)
}

/// Active-monitoring guard (`K1`): whether `peer` is actively monitored over direct P2P +
/// `hyper-liveness`, meaning raw-QUIC control-plane disconnects or directory `connected == false`
/// updates MUST NOT immediately call `mgr.peer_unreachable(peer)`.
///
/// Returns `true` ONLY when ALL of:
/// (a) `peer_speaks_p2p_liveness` (`P2P_TRANSPORT_V1` AND `CONVO_LIVENESS`),
/// (b) local node has direct P2P (`PeerQuic`) matching `local_name` with `has_liveness() == true`,
/// (c) `peer_quic.has_direct(peer)` OR `liveness::Shared::get(node_id(local_name)).monitors(node_id(peer))`.
pub(crate) fn is_actively_monitored_p2p(
    local_name: &str,
    peer: &str,
    peer_speaks_p2p_liveness: bool,
    peer_quic: Option<(&str, &super::quic::PeerQuic)>,
) -> bool {
    if !peer_speaks_p2p_liveness {
        return false;
    }
    let Some((quic_node_name, quic)) = peer_quic else {
        return false;
    };
    if quic_node_name != local_name || !quic.has_liveness() {
        return false;
    }
    quic.has_direct(peer)
        || crate::liveness::Shared::get(crate::convo::raft::node_id(local_name))
            .monitors(crate::convo::raft::node_id(peer))
}

/// Call `mgr.peer_unreachable(peer)` unless `peer` is actively monitored over direct P2P +
/// `hyper-liveness`. Returns `true` when `peer_unreachable` was called, `false` when skipped.
pub(crate) fn mark_peer_unreachable_unless_monitored(
    mgr: &crate::convo::raft::Manager,
    peer: &str,
    peer_features: &[String],
    peer_quic: Option<(&str, &super::quic::PeerQuic)>,
) -> bool {
    if is_actively_monitored_p2p(
        mgr.node_name(),
        peer,
        speaks_p2p_liveness(peer_features),
        peer_quic,
    ) {
        return false;
    }
    mgr.peer_unreachable(peer);
    true
}

fn parse_peer_caps(features: &[String]) -> crate::convo::transport::PeerCaps {
    crate::convo::transport::PeerCaps {
        transport_v1: crate::proto::feature::speaks(features, crate::proto::feature::P2P_TRANSPORT_V1),
        datagram_v1: crate::proto::feature::speaks(features, crate::proto::feature::P2P_DATAGRAM_V1),
        redirect_v1: crate::proto::feature::speaks(features, crate::proto::feature::P2P_REDIRECT),
        cas_chunks_v1: crate::proto::feature::speaks(features, crate::proto::feature::P2P_CAS_CHUNKS),
        swim_detector_v1: crate::proto::feature::speaks(features, crate::proto::feature::P2P_SWIM_DETECTOR_V1),
        raft_control_v1: crate::proto::feature::speaks(features, crate::proto::feature::P2P_RAFT_CONTROL_V1),
    }
}

fn merge_peer_caps(
    parsed: crate::convo::transport::PeerCaps,
    prior: crate::convo::transport::PeerCaps,
) -> crate::convo::transport::PeerCaps {
    crate::convo::transport::PeerCaps {
        transport_v1: parsed.transport_v1 || prior.transport_v1,
        datagram_v1: parsed.datagram_v1 || prior.datagram_v1,
        redirect_v1: parsed.redirect_v1 || prior.redirect_v1,
        cas_chunks_v1: parsed.cas_chunks_v1 || prior.cas_chunks_v1,
        swim_detector_v1: parsed.swim_detector_v1 || prior.swim_detector_v1,
        raft_control_v1: parsed.raft_control_v1 || prior.raft_control_v1,
    }
}

/// Reconcile a directory snapshot into `mgr` (`convo::raft::Manager`): registers eligible connected
/// peers, forgets absent peers on `complete == true`, marks `!eligible` peers unreachable unconditionally,
/// and applies the active-monitoring P2P+liveness guard before marking absent (`complete == false`) or
/// `!r.connected` peers unreachable (`K1`, preserved across Hub restarts via `prior_caps`).
#[allow(clippy::too_many_arguments)]
fn reconcile_convo_raft_directory(
    local_name: &str,
    mgr: &crate::convo::raft::Manager,
    runners: &[RunnerInfo],
    previous: Option<(Instant, Vec<RunnerInfo>)>,
    previous_pins: Option<BTreeMap<String, crate::fleet::sessions::Member>>,
    prior_caps: Option<&HashMap<String, crate::convo::transport::PeerCaps>>,
    complete: bool,
    peer_quic: Option<(&str, &super::quic::PeerQuic)>,
) -> (usize, usize) {
    let mut unreachable_calls = 0usize;
    let mut forgotten_calls = 0usize;
    let is_outpost = |r: &RunnerInfo| r.labels.iter().any(|l| l == crate::proto::OUTPOST_LABEL);
    let eligible = |r: &RunnerInfo| {
        !r.stale
            && crate::proto::feature::speaks(&r.features, crate::proto::feature::CONVO_RAFT)
            && !is_outpost(r)
    };
    let preserved_transport = |r: &RunnerInfo| {
        !r.connected
            && !r.stale
            && !is_outpost(r)
            && prior_caps
                .and_then(|caps| caps.get(&r.name))
                .is_some_and(|c| c.transport_v1)
    };
    mgr.register_members_v3(
        runners
            .iter()
            .filter(|r| r.connected && r.name != local_name && eligible(r))
            .map(|r| {
                (
                    r.name.clone(),
                    crate::proto::feature::speaks(&r.features, crate::proto::feature::CONVO_RAFT_V2),
                    crate::proto::feature::speaks(&r.features, crate::proto::feature::CONVO_RAFT_V3),
                    crate::proto::feature::can_elect(&r.features),
                )
            })
            .collect(),
    );
    mgr.note_enrolled(
        runners
            .iter()
            .filter(|r| !r.connected && (eligible(r) || preserved_transport(r)))
            .map(|r| r.name.as_str()),
    );
    let known: std::collections::HashSet<_> = runners.iter().filter(|r| !r.stale).map(|r| r.name.as_str()).collect();
    let prev_p2p_liveness: std::collections::HashSet<String> = previous
        .as_ref()
        .into_iter()
        .flat_map(|(_, rs)| rs)
        .filter(|r| !r.stale && speaks_p2p_liveness(&r.features))
        .map(|r| r.name.clone())
        .collect();
    let old = previous
        .into_iter()
        .flat_map(|(_, rs)| rs.into_iter().map(|r| r.name))
        .chain(previous_pins.into_iter().flat_map(|ps| ps.into_keys()))
        .collect::<std::collections::HashSet<_>>();
    for name in old.iter().filter(|n| n.as_str() != local_name && !known.contains(n.as_str())) {
        if complete {
            mgr.forget_member(name);
            forgotten_calls = forgotten_calls.saturating_add(1);
            mgr.set_peer_v2(name, false);
            mgr.set_peer_v3(crate::convo::raft::node_id(name), false);
            mgr.set_peer_executor(name, false);
        } else {
            let stale_now = runners.iter().any(|r| r.name == *name && r.stale);
            let speaks_p2p = prev_p2p_liveness.contains(name.as_str())
                || prior_caps
                    .and_then(|caps| caps.get(name.as_str()))
                    .is_some_and(|c| c.transport_v1);
            let monitored = !stale_now
                && is_actively_monitored_p2p(
                    mgr.node_name(),
                    name,
                    speaks_p2p,
                    peer_quic,
                );
            if !monitored {
                mgr.peer_unreachable(name);
                unreachable_calls = unreachable_calls.saturating_add(1);
                mgr.set_peer_v2(name, false);
                mgr.set_peer_v3(crate::convo::raft::node_id(name), false);
                mgr.set_peer_executor(name, false);
            }
        }
    }
    for r in runners.iter().filter(|r| r.name != local_name) {
        let is_eligible = eligible(r);
        if (r.connected || r.stale) && !is_eligible {
            mgr.set_peer_v2(&r.name, false);
            mgr.set_peer_v3(crate::convo::raft::node_id(&r.name), false);
            mgr.set_peer_executor(&r.name, false);
        }
        // `!eligible` peers when `r.connected || r.stale` (or labeled outposts) ALWAYS call
        // `peer_unreachable`; `!r.connected` non-stale peers skip `peer_unreachable` when actively
        // monitored over direct P2P + `hyper-liveness`, checking preserved `prior_caps` alongside
        // `r.features` so Hub restarts with stripped features never poison live P2P peers.
        let p2p_liveness = speaks_p2p_liveness(&r.features) || preserved_transport(r);
        let actively_monitored = is_actively_monitored_p2p(
            mgr.node_name(),
            &r.name,
            p2p_liveness,
            peer_quic,
        );
        let ineligible_now = if r.connected || r.stale || is_outpost(r) {
            !is_eligible
        } else {
            !is_eligible && !actively_monitored
        };
        let unreachable_disconnected = !r.connected && !actively_monitored;
        if ineligible_now || unreachable_disconnected {
            mgr.peer_unreachable(&r.name);
            unreachable_calls = unreachable_calls.saturating_add(1);
        }
    }
    (unreachable_calls, forgotten_calls)
}

impl Handle {
    pub(crate) fn restore_session_members(&self, manager: &crate::convo::raft::Manager) -> anyhow::Result<()> {
        self.routes.restore(manager)
    }

    pub(crate) fn sign_session_operation(&self, body: &str) -> anyhow::Result<String> {
        let state = self.dir.parent().ok_or_else(||anyhow::anyhow!("missing enrollment directory"))?;
        crate::fleet::sessions::sign_start(state,&self.name,body)
    }

    pub(crate) fn verify_cached_session_operation(&self,from:&str,body:&str,proof:&str)->anyhow::Result<()> {
        self.routes.verify_cached(&self.root,from,body,proof)
    }

    pub(crate) fn verify_fleet_statement(&self, statement: &[u8], signature: &[u8]) -> anyhow::Result<()> {
        self.fleet_key.as_ref().ok_or_else(|| anyhow::anyhow!("missing fleet signing key"))?
            .verify_sig(statement, signature).map_err(|_| anyhow::anyhow!("invalid fleet session signature"))
    }

    pub(crate) fn verify_session_operation(&self, from: &str, body: &str, proof: &str, revoked: &crate::identities::Revoked) -> anyhow::Result<()> {
        anyhow::ensure!(self.routes.contains(from), "source is absent from the authenticated fleet directory");
        crate::fleet::sessions::verify_current(&self.root, from, body, proof, revoked)
    }

    pub(crate) fn resolve_session_target(&self, selected: &str) -> anyhow::Result<Option<String>> { self.routes.resolve_alias(selected) }

    pub(crate) fn authority_mail(&self, peer: &str) -> bool { self.routes.authority_mail(peer) }

    pub(crate) fn start_support(&self, peer: &str) -> Option<bool> {
        self.routes.start_support(peer)
    }

    pub(crate) fn cached_members(&self) -> BTreeMap<String,crate::fleet::sessions::Member> { self.routes.members() }

    pub(crate) fn session_peers(&self) -> Vec<String> { self.routes.member_names() }

    /// The frame announcing this runner's reach identity, for every (re)connect.
    /// Refreshes `quic_addrs` dynamically on interface change (LAN before VPN/overlay).
    pub fn hello(&self) -> AgentMsg {
        let mut ann = self.state.announce.clone();
        if let Some(q) = &self.quic {
            ann.quic_addrs = q.advertised_addrs();
        }
        AgentMsg::ReachHello { json: serde_json::to_string(&ann).unwrap_or_default() }
    }

    pub fn fingerprint(&self) -> &str {
        &self.state.announce.fingerprint
    }

    /// This runner's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether the uplink to the central kiln server is currently connected.
    pub fn server_connected(&self) -> bool {
        self.state.server_connected.load(Ordering::Acquire)
    }

    /// Enrolled reach peer id of the central server's local agent (when `local_agent.enabled`),
    /// learned from the server's `Question::Directory` response.
    pub fn server_peer(&self) -> Option<String> {
        self.state.server_peer.load().as_deref().cloned()
    }

    /// Whether `peer` advertises `proto::feature::P2P_REDIRECT` (`p2p-redirect-v1`).
    pub fn speaks_redirect(&self, peer: &str) -> bool {
        self.state.peer_caps.load().get(peer).is_some_and(|c| c.redirect_v1)
    }

    /// Whether `peer` advertises `proto::feature::P2P_CAS_CHUNKS` (`p2p-cas-chunks-v1`).
    pub fn speaks_cas_chunks(&self, peer: &str) -> bool {
        self.state.peer_caps.load().get(peer).is_some_and(|c| c.cas_chunks_v1)
    }

    /// Register a local chunk reader so this runner serves FastCDC chunks to peers speaking `P2P_CAS_CHUNKS`.
    pub fn register_cas_chunk_provider(&self, provider: super::quic::CasChunkProvider) {
        if let Some(q) = &self.quic {
            q.set_cas_chunk_provider(provider);
        }
    }

    /// Fetch a tenant-scoped FastCDC chunk by `(digest, repo, scope)` from the first peer speaking
    /// `P2P_CAS_CHUNKS` that holds it, bounding total wait across up to 3 peers to `timeout`
    /// (transparent `None` fallback to server `Blobs`; P1 #4).
    pub async fn fetch_cas_chunk(&self, digest: &str, repo: &str, scope: &str, timeout: std::time::Duration) -> Option<Vec<u8>> {
        let quic = self.quic.as_ref()?;
        if repo.is_empty() || scope.is_empty() {
            return None;
        }
        let deadline = std::time::Instant::now() + timeout;
        let peers = quic.cas_chunk_peers();
        for peer in peers.into_iter().take(3) {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            if let Some(bytes) = quic.fetch_cas_chunk(&peer, digest, repo, scope, remaining).await {
                return Some(bytes);
            }
        }
        None
    }

    /// Direct `hyper-quic` UDP endpoints advertised by this runner (empty if unbound),
    /// dynamically refreshed so interface/VPN changes propagate without a restart.
    pub fn quic_addrs(&self) -> Vec<String> {
        self.quic.as_ref().map_or_else(|| self.state.announce.quic_addrs.clone(), super::quic::PeerQuic::advertised_addrs)
    }

    /// Direct `hyper-quic` forwarding endpoint handle, if bound.
    pub fn peer_quic(&self) -> Option<&super::quic::PeerQuic> {
        self.quic.as_ref()
    }

    /// Whether `peer` has a direct `hyper-quic` UDP address available (not in firewall cooldown).
    pub fn has_direct(&self, peer: &str) -> bool {
        self.quic.as_ref().is_some_and(|q| q.has_direct(peer))
    }

    /// Whether a direct `hyper-quic` connection to `peer` is already handshaked and ready right now.
    pub fn has_connected_direct(&self, peer: &str) -> bool {
        self.quic.as_ref().is_some_and(|q| q.is_connected(peer))
    }

    /// Start a non-blocking background direct `hyper-quic` handshake to `peer` so subsequent
    /// sends can use direct QUIC without stalling an active WebSocket stream.
    pub fn warm_direct(&self, peer: &str) {
        if let Some(q) = &self.quic {
            q.warm_peer(peer);
        }
    }

    /// A single RPC to one verified destination. The caller resolves an epoch before an
    /// authorized mutation and keeps its request id when the response is uncertain.
    pub(crate) async fn harness_rpc(&self, peer: &str, session: &str, epoch: Option<u64>, json: String) -> anyhow::Result<wire::P2pSendReply> {
        self.begin_harness_rpc(peer, session, epoch, json).await?.await
    }

    /// Begin a harness RPC to `peer`, preferring direct `hyper-quic` when available and
    /// IMMEDIATELY falling back to `LANE_REACH` relay in the same call whenever direct QUIC fails
    /// with [`super::quic::DirectSendErr::PreSend`] (before packet transmission on the wire).
    pub(crate) async fn begin_harness_rpc(&self, peer: &str, session: &str, epoch: Option<u64>, json: String) -> anyhow::Result<futures::future::BoxFuture<'static, anyhow::Result<wire::P2pSendReply>>> {
        if let Some(q) = &self.quic && q.has_direct(peer) {
            match q.begin_harness_message(peer, session, epoch, json.clone()) {
                Ok(fut) => {
                    let handle = self.clone();
                    let peer = peer.to_owned();
                    let session = session.to_owned();
                    return Ok(Box::pin(async move {
                        match fut.await {
                            Ok(reply) => Ok(reply),
                            Err(super::quic::DirectSendErr::PreSend(why)) => {
                                tracing::debug!(peer = %peer, session = %session, %why, "direct QUIC failed pre-send; immediately falling back to reach relay");
                                handle.begin_relay_harness_rpc(&peer, &session, epoch, json).await?.await
                            }
                            Err(err @ super::quic::DirectSendErr::Uncertain(_)) => Err(err.into()),
                        }
                    }));
                }
                Err(super::quic::DirectSendErr::PreSend(why)) => {
                    tracing::debug!(peer = %peer, session = %session, %why, "direct QUIC submit failed pre-send; immediately falling back to reach relay");
                }
                Err(err @ super::quic::DirectSendErr::Uncertain(_)) => return Err(err.into()),
            }
        }
        self.begin_relay_harness_rpc(peer, session, epoch, json).await
    }

    pub(crate) async fn begin_relay_harness_rpc(&self, peer: &str, session: &str, epoch: Option<u64>, json: String) -> anyhow::Result<futures::future::BoxFuture<'static, anyhow::Result<wire::P2pSendReply>>> {
        // Reserve relay frame budget before submitting; if the link is still Connecting/Retry,
        // `Local::HarnessSend` parks the request cleanly up to `DIAL_TIMEOUT` and dispatches on Ready.
        let since = Instant::now();
        let bytes = json.capacity().saturating_add(session.len()).saturating_add(std::mem::size_of::<Local>());
        let room = self.relay_frames.reserve(peer, bytes)?;
        let deadline = since + super::quic::DIAL_TIMEOUT;
        struct Pending { node: Handle, peer: String, rx: Option<oneshot::Receiver<anyhow::Result<wire::P2pSendReply>>> }
        impl Pending {
            async fn wait(mut self, since: Instant) -> anyhow::Result<wire::P2pSendReply> {
                let rx = self.rx.as_mut().context("reply already taken")?;
                let result = crate::rt::timeout(super::quic::REQUEST_WAIT.saturating_sub(since.elapsed()), rx).await?.map_err(|_| anyhow::anyhow!("reach stopped"))?;
                self.rx.take();
                result
            }
        }
        impl Drop for Pending {
            fn drop(&mut self) {
                if self.rx.take().is_some() { let _ = self.node.tx.try_send(In::Local(Local::CancelHarness(self.peer.clone()))); }
            }
        }
        let (reply, rx) = oneshot::channel();
        let cmd = Local::HarnessSend { peer: peer.to_owned(), session: session.to_owned(), epoch, json, reply, room, deadline };
        self.tx.try_send(In::Local(cmd)).map_err(|_| anyhow::anyhow!("relay queue is unavailable"))?;
        let pending = Pending { node: self.clone(), peer: peer.to_owned(), rx: Some(rx) };
        Ok(Box::pin(pending.wait(since)))
    }

    /// Send a per-session conversation Raft message to `peer`: ALWAYS prefers direct `hyper-quic`
    /// when available (including `KRC1` snapshot chunks, so peers replicate directly even when the
    /// central server is offline!), falling back to the relayed reach link only if direct QUIC is
    /// unavailable or saturated. Returns `false` if the frame could not be queued so the caller
    /// reports snapshot failure accurately to Raft.
    pub fn send_convo_raft(&self, peer: &str, session: &str, bytes: Vec<u8>, _is_snapshot: bool) -> bool {
        if let Some(q) = &self.quic
            && q.send_convo_raft(peer, session, &self.name, &bytes)
        {
            return true;
        }
        let retained = bytes.capacity().saturating_add(session.len()).saturating_add(std::mem::size_of::<Local>());
        let Ok(room) = self.relay_frames.reserve(peer, retained) else { return false };
        self.tx.try_send(In::Local(Local::ConvoRaft { peer: peer.to_owned(), session: session.to_owned(), bytes, room })).is_ok()
    }

    /// Known peer runner names (excluding self) from the reach directory and active links.
    pub async fn known_peers(&self) -> Vec<String> {
        self.ask(|reply| Local::KnownPeers { reply }).await.unwrap_or_default()
    }

    /// Runs under way: those this runner does for others and those it follows elsewhere. A
    /// restart or an in-place upgrade loses them, so it waits while there are any.
    pub fn busy(&self) -> usize {
        usize::try_from(self.busy.load(Ordering::Relaxed)).unwrap_or(usize::MAX)
    }

    /// From the agent: a frame, an answer, the server coming or going. Never waits.
    pub async fn feed(&self, m: In) -> bool {
        self.net.try_send(m).is_ok()
    }

    async fn ask<T>(&self, f: impl FnOnce(oneshot::Sender<T>) -> Local) -> anyhow::Result<T> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(In::Local(f(tx))).await.map_err(|_| anyhow::anyhow!("reach is not running"))?;
        rx.await.map_err(|_| anyhow::anyhow!("reach stopped"))
    }

    pub async fn directory(&self) -> anyhow::Result<Vec<RunnerInfo>> {
        self.ask(|reply| Local::Directory { missing: None, reply }).await?
    }

    pub(crate) async fn start_directory(&self, missing: &str) -> anyhow::Result<Vec<RunnerInfo>> {
        self.ask(|reply| Local::Directory { missing: Some(missing.to_owned()), reply }).await?
    }

    pub(crate) async fn server_directory(&self, runners: Vec<RunnerInfo>) -> anyhow::Result<()> {
        self.ask(|reply| Local::ServerDirectory { runners, reply }).await
    }

    /// A sync to `peer` moved `bytes` in `us` (LB08).
    pub async fn transferred(&self, peer: &str, key: &str, bytes: u64, us: u64) {
        let _ = self.tx.send(In::Local(Local::Transferred { peer: peer.to_owned(), key: key.to_owned(), bytes, us })).await;
    }

    /// What this node's owner is given for each runner (LB08), with a sync of tree `key`'s
    /// expected time there.
    pub async fn links(&self, key: Option<String>) -> anyhow::Result<BTreeMap<String, (kiln_ci::topo::Link, Option<u64>)>> {
        self.ask(|reply| Local::Links { key, reply }).await
    }

    pub async fn connect(&self, peer: &str) -> anyhow::Result<Host> {
        self.ask(|reply| Local::Connect { peer: peer.to_owned(), reply }).await?
    }

    /// CI leg `ask.run`, assigned this runner by the CI engine: whether its room is held here, in
    /// the same ledger as the runs placed here (AUDIT M4, G1), or why not.
    pub async fn admit_leg(&self, ask: kiln_ci::place::ask::Ask) -> anyhow::Result<Result<(), String>> {
        self.ask(|reply| Local::Leg { ask: Box::new(ask), reply }).await
    }

    /// CI leg `run` ended here: its room is free.
    pub async fn leg_ended(&self, run: &str, ok: bool) {
        let _ = self.tx.send(In::Local(Local::LegEnded { run: run.to_owned(), ok })).await;
    }

    /// An agent session placed here under `claim` started: whether its claim was live (its room
    /// held from now, AUDIT M4), what it uses read from group `at` (its own, or its microVM's:
    /// `super::place::vm_group`, kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 32).
    pub async fn session_started(&self, claim: super::place::Claim, at: Option<super::place::Group>) -> anyhow::Result<bool> {
        self.ask(|reply| Local::SessionStarted { claim, at, reply }).await
    }

    /// The box an agent session placed here under `claim` runs as, as its machine's keeper pairs it
    /// (`Placer::box_of`: its reservation's, or one numbered for it as it started): None where no keeper is named, or
    /// its start isn't held here (yet).
    pub async fn box_of(&self, claim: super::place::Claim) -> Option<kiln_ci::place::holder::BoxName> {
        self.ask(|reply| Local::BoxOf { claim, reply }).await.ok().flatten()
    }

    /// An agent session placed here under `claim` reads its use from `at` from now on: its microVM's meter once its
    /// harness is launched in one (`Group::Hex`, #73 part 7 slice 3). Its start and its room are as they were: not
    /// `session_started` again, whose `claim_start` would start (and, with a keeper, reserve for) a started session again.
    pub async fn session_grouped(&self, claim: super::place::Claim, at: super::place::Group) {
        let _ = self.tx.send(In::Local(Local::SessionGrouped { claim, at })).await;
    }

    /// Placement's records (`Placer::records`), once the node opened them: where its machine's microVMs keep each
    /// run's charge (`sandbox::hexvm::USE`). None where they couldn't be opened, or the node isn't running.
    pub async fn records(&self) -> Option<Arc<dyn kiln_seams::Records>> {
        self.ask(|reply| Local::Records { reply }).await.ok().flatten()
    }

    /// The next name of a box of this process's that no start here named: placement's own numbering
    /// (`Placer::numbering`), so it's never another box's.
    pub fn unreserved_box(&self) -> kiln_ci::place::holder::BoxName {
        self.boxes.next()
    }

    /// An agent session placed here under `claim` ended: its room is free.
    pub async fn session_ended(&self, claim: super::place::Claim) {
        let _ = self.tx.send(In::Local(Local::SessionEnded { claim })).await;
    }

    /// Place a run this node owns (docs/needs.md E5): `false` when placement isn't ready yet.
    /// `asker`: the agent session that asked, told what it's owed should this node start again
    /// before the run is over (LB03).
    pub async fn place(&self, ask: kiln_ci::place::ask::Ask, says: crate::memory::queue::Sender<super::place::Placed>, asker: Option<super::told::Answers>) -> anyhow::Result<bool> {
        self.ask(|reply| Local::Place { ask: Box::new(ask), says, asker, reply }).await
    }

    /// Whether run `run` may still start on `runner` under `fence` (for this runner: whether its
    /// admission starts it).
    pub async fn place_starting(&self, run: &str, runner: &str, fence: kiln_ci::sched::Fence) -> anyhow::Result<bool> {
        self.ask(|reply| Local::PlaceStarting { run: run.to_owned(), runner: runner.to_owned(), fence, reply }).await
    }

    /// Run on `peer` under the claim placement gave run `run`.
    #[allow(clippy::too_many_arguments)] // a run started under its claim: all of it says what the start is
    pub async fn place_run(&self, peer: &str, run: &str, fence: kiln_ci::sched::Fence, spec: RunSpec, says: Says, custody: Vec<String>, evidence: Option<crate::memory::queue::Sender<bool>>) -> anyhow::Result<u64> {
        self.ask(|reply| Local::PlaceRun { peer: peer.to_owned(), run: run.to_owned(), fence, spec: Box::new(spec), says, evidence, reply, custody }).await
    }

    /// A placed run here is up (`ended` None) or ended.
    pub async fn place_local(&self, run: &str, ended: Option<bool>) {
        let _ = self.tx.send(In::Local(Local::PlaceLocal { run: run.to_owned(), ended, pid: None, born: None, key: None })).await;
    }

    /// A run of this node's that placement started here is up, as process `pid`, which started at
    /// `born`: what it uses is read from its group (room counted once), and its record keeps it.
    pub async fn place_local_up(&self, run: &str, pid: u32, born: Option<u64>, key: String) {
        let _ = self.tx.send(In::Local(Local::PlaceLocal { run: run.to_owned(), ended: None, pid: Some(pid), born, key: Some(key) })).await;
    }

    /// Its asker doesn't want run `run` any more.
    pub async fn place_cancel(&self, run: &str) {
        let _ = self.tx.send(In::Local(Local::PlaceCancel { run: run.to_owned() })).await;
    }

    /// Run `run`, told to go, was given up before its start was said anywhere (its tree couldn't
    /// be copied, its link or custody wouldn't take it): the claim it holds goes, its room free
    /// there at once (W05-R03), rather than held there for good.
    pub async fn place_unsaid(&self, run: &str) {
        let _ = self.tx.send(In::Local(Local::PlaceUnsaid { run: run.to_owned() })).await;
    }

    /// What this runner's admission holds (JSON), for `/api/reach/offers`.
    pub async fn place_view(&self) -> anyhow::Result<Value> {
        self.ask(|reply| Local::PlaceView { reply }).await
    }

    pub async fn run(&self, peer: &str, spec: RunSpec, says: Says) -> anyhow::Result<u64> {
        self.run_with(peer, spec, says, Vec::new()).await
    }

    /// [`Handle::run`], its custody frames (JSON) going ahead of it on the link (docs/ci.md
    /// W27-R08), its id `spec`'s when it has one ([`Handle::reserve`]).
    pub async fn run_with(&self, peer: &str, spec: RunSpec, says: Says, custody: Vec<String>) -> anyhow::Result<u64> {
        self.ask(|reply| Local::Run { peer: peer.to_owned(), spec: Box::new(spec), with: None, says, evidence: None, reply, custody }).await
    }

    /// [`Handle::run_with`], with the internal provenance of its exit report on `evidence`: true
    /// only for the peer's own terminal response, false for a locally synthesized loss of
    /// knowledge (attention plan 01a199e1b177752e84dad5dc990e6a15). No wire change.
    pub(crate) async fn run_observed(&self, peer: &str, spec: RunSpec, says: Says, custody: Vec<String>, evidence: crate::memory::queue::Sender<bool>) -> anyhow::Result<u64> {
        self.ask(|reply| Local::Run { peer: peer.to_owned(), spec: Box::new(spec), with: None, says, evidence: Some(evidence), reply, custody }).await
    }

    /// [`Handle::run_with`] with what this runner knows of it (`with`, JSON: `super::history::With`),
    /// for a runner that says it takes that (docs/reach.md, "Sizes from history").
    pub async fn run_sized(&self, peer: &str, spec: RunSpec, with: String, says: Says, custody: Vec<String>, evidence: Option<crate::memory::queue::Sender<bool>>) -> anyhow::Result<u64> {
        self.ask(|reply| Local::Run { peer: peer.to_owned(), spec: Box::new(spec), with: Some(with), says, evidence, reply, custody }).await
    }

    /// The id the next run on `peer` gets, and the reach session it's numbered in.
    pub async fn reserve(&self, peer: &str) -> anyhow::Result<(u64, String)> {
        self.ask(|reply| Local::Reserve { peer: peer.to_owned(), reply }).await
    }

    /// The version the link up to `peer` runs at (None: none is up), and the receipt of sync `key`'s
    /// workspace `peer` said on it, taken.
    pub async fn custody(&self, peer: &str, key: &str) -> anyhow::Result<(Option<u32>, Option<String>)> {
        self.ask(|reply| Local::Custody { peer: peer.to_owned(), key: key.to_owned(), reply }).await
    }

    /// Where this runner keeps the hashes of a tree it syncs as copy `key` (`super::sync::Hashes`).
    pub fn hashes_of(&self, key: &str) -> PathBuf {
        self.dir.join("trees").join(format!("{key}.json"))
    }

    /// kiln's root, which what other runners sign chains to (empty: none is checked).
    pub fn root(&self) -> &[u8] {
        &self.root
    }

    pub async fn send(&self, peer: &str, ask: Ask) -> bool {
        self.tx.send(In::Local(Local::Ask { peer: peer.to_owned(), ask })).await.is_ok()
    }

    pub async fn sync(&self, peer: &str, key: &str, says: crate::memory::queue::Sender<SyncSay>) -> bool {
        self.tx.send(In::Local(Local::Sync { peer: peer.to_owned(), key: key.to_owned(), says })).await.is_ok()
    }

    pub async fn sync_ask(&self, peer: &str, ask: SyncAsk) -> bool {
        self.tx.send(In::Local(Local::SyncAsk { peer: peer.to_owned(), ask })).await.is_ok()
    }

    pub async fn leave(&self, peer: &str, run: Option<u64>, sync: Option<String>) {
        let _ = self.tx.send(In::Local(Local::Leave { peer: peer.to_owned(), run, sync })).await;
    }

    /// The client of `run`, a detached run on `peer`, went (docs/reach.md §4.2): it's followed on
    /// without one until it ends.
    pub async fn detach(&self, peer: &str, run: u64) {
        let _ = self.tx.send(In::Local(Local::Detach { peer: peer.to_owned(), run, reply: None })).await;
    }

    /// [`Handle::detach`], answering with the session the run is followed in.
    pub async fn detach_in(&self, peer: &str, run: u64) -> Option<String> {
        let (reply, rx) = oneshot::channel();
        self.tx.send(In::Local(Local::Detach { peer: peer.to_owned(), run, reply: Some(reply) })).await.ok()?;
        rx.await.ok()
    }

    /// Follow on detached run `run` of reach session `session` on `peer` (`super::told`: a runner
    /// process before this one followed it, and went): what it says from here on goes to `says`.
    pub async fn refollow(&self, peer: &str, session: &str, run: u64, says: Says) -> bool {
        let (reply, rx) = oneshot::channel();
        let ask = Local::Refollow { peer: peer.to_owned(), session: session.to_owned(), run, says, reply };
        self.tx.send(In::Local(ask)).await.is_ok() && rx.await.unwrap_or(false)
    }

    /// A test's: `bytes` sent as they are on this node's link to `peer`, where a message would go.
    #[cfg(test)]
    pub async fn garble(&self, peer: &str, bytes: Vec<u8>) {
        let _ = self.tx.send(In::Local(Local::Garble { peer: peer.to_owned(), bytes })).await;
    }

    /// A test's: when this node next has something to do on its own, and what its timer is set for
    /// (goal 9: none while nothing is due).
    #[cfg(test)]
    pub async fn due(&self) -> anyhow::Result<(Option<Instant>, Option<Instant>)> {
        self.ask(|reply| Local::Due { reply }).await
    }

    /// A test's: placement's records kept in `records` from now on, taken in order with what's asked
    /// after it.
    #[cfg(test)]
    pub async fn keep_in(&self, records: Arc<dyn kiln_seams::Records>) {
        let _ = self.tx.send(In::Local(Local::KeepIn { records })).await;
    }

    pub async fn status(&self) -> anyhow::Result<Value> {
        self.ask(|reply| Local::Status { reply }).await
    }

    pub async fn forget(&self, runner: &str) -> anyhow::Result<bool> {
        self.ask(|reply| Local::Forget { runner: runner.to_owned(), reply }).await
    }

    /// Ask the kiln server `json` ([`crate::proto::AgentMsg::ReachAsk`]: an agent's MCP server
    /// asking for kiln's operations, `crate::mcp::runner_ask`), and wait for its answer. An agent
    /// session's act goes signed by the session this process holds (docs/ci.md W27-R08).
    pub async fn query(&self, json: String) -> anyhow::Result<String> {
        let json = crate::runner::custody::signed_ask(json);
        let sent = json.clone();
        let answer = match self.ask(|reply| Local::Query { json, reply }).await {
            Ok(a) => a,
            Err(e) => Err(e),
        };
        // Unanswered, a session's act wasn't done: kiln hears of it once it's back.
        if let Err(e) = &answer {
            crate::runner::custody::unanswered(&sent, &format!("{e:#}"));
        }
        answer
    }

    /// A run's ask of its server's run-lease broker (`crate::secrets::lessor::Remote`: `json`, a `lessor` question, as a
    /// [`crate::proto::AgentMsg::ReachAsk`]), and its answer: words wiped as they're let go of, here and on their way,
    /// as they may carry a credential's value or a sign-in's tokens. The runner's own, never an agent's act: custody
    /// neither signs nor keeps it, as it does an agent's ([`Handle::query`]).
    pub async fn lessor(&self, json: crate::secrets::lessor::Words) -> anyhow::Result<crate::secrets::lessor::Words> {
        self.ask(|reply| Local::Lessor { json, reply }).await?.map(crate::secrets::lessor::Words::taken)
    }

    /// Hand `data` to `peer` to take over (an agent session moving there), and wait until it has,
    /// or says why it can't. A link that drops on the way starts it over (a few times), and so does
    /// one that went all the way without an answer: told then that the session runs there already,
    /// the try before took it over. `again`: a hand-over of it went all the way without an answer
    /// before this one (so told it runs there already, it was taken over). Never an answer, it's
    /// [`NotAdopted::Unknown`]: it may run there.
    #[allow(clippy::disallowed_methods)] // (b) adopt retry, linear backoff, picked
    pub async fn adopt(&self, peer: &str, data: &[u8], again: bool) -> Result<(), NotAdopted> {
        if data.len() > ADOPT_MAX {
            return Err(NotAdopted::Refused(format!("{} MB is more than a hand-over carries", data.len() >> 20)));
        }
        let (mut last, mut maybe) = (String::new(), again);
        // Short of an answer, what's known: it's there, or it may be.
        let short = |maybe: bool, why: String| if maybe { NotAdopted::Unknown(why) } else { NotAdopted::Refused(why) };
        for attempt in 0..3u64 {
            if attempt > 0 {
                crate::rt::sleep(Duration::from_millis(500 * attempt)).await;
            }
            match self.adopt_once(peer, data).await {
                Ok(()) => return Ok(()),
                // It looked, and it isn't there (it answers a hand-over it took before as taken,
                // whatever became of the session since).
                Err(Missed::Refused(why)) if why.starts_with(NOT_TAKEN) => return Err(NotAdopted::Refused(why.strip_prefix(NOT_TAKEN).unwrap_or(&why).to_owned())),
                // A runner from before NOT_TAKEN, after a try whose answer was lost: it runs the
                // session, so that try took it over; refused for anything else, it may have too
                // (since gone on, or ended there).
                Err(Missed::Refused(why)) if maybe && why == crate::harness::host::RUNS_HERE => return Ok(()),
                Err(Missed::Refused(why)) if maybe => return Err(NotAdopted::Unknown(why)),
                Err(Missed::Refused(why)) => return Err(NotAdopted::Refused(why)),
                Err(Missed::Unanswered(why)) => {
                    maybe = true;
                    last = why;
                }
                Err(Missed::Interrupted(why)) => last = why,
                Err(Missed::Failed(why)) => return Err(short(maybe, why)),
            }
        }
        Err(short(maybe, last))
    }

    /// `digest` for `repo` from `peer`'s cache (docs/ci.md W24-R27), written to `into`, a window at
    /// a time: whether `peer` had it. What it sent is checked by its digest by the caller.
    pub async fn object(&self, peer: &str, repo: &str, digest: &str, into: &std::path::Path) -> anyhow::Result<bool> {
        use std::io::Write as _;
        self.connect(peer).await?;
        let (tx, rx) = crate::memory::queue::unbounded::<Say>(&crate::memory::owners::CHANNELS);
        let id = self.ask(|reply| Local::AdoptFollow { peer: peer.to_owned(), says: tx, reply }).await?;
        let mut file = std::fs::File::create(into)?;
        let mut offset = 0u64;
        loop {
            self.send(peer, Ask::Object { id, repo: repo.to_owned(), digest: digest.to_owned(), offset }).await;
            let end = offset.saturating_add(wire::WINDOW);
            while offset < end {
                match crate::rt::timeout(Duration::from_secs(60), rx.recv()).await {
                    Ok(Ok(Say::ObjectData { offset: at, data, last, .. })) => {
                        anyhow::ensure!(at == offset, "{peer} sent {digest} out of order");
                        file.write_all(&data)?;
                        offset = offset.saturating_add(data.len() as u64);
                        if last {
                            file.flush()?;
                            return Ok(true);
                        }
                    }
                    Ok(Ok(Say::ObjectMissing { .. })) => return Ok(false),
                    Ok(Ok(_)) => {}
                    Ok(Err(_)) => anyhow::bail!("interrupted: the link to {peer} closed"),
                    Err(_) => anyhow::bail!("{peer} did not answer in 60s"),
                }
            }
        }
    }

    async fn adopt_once(&self, peer: &str, data: &[u8]) -> Result<(), Missed> {
        self.connect(peer).await.map_err(|e| Missed::Failed(format!("{e:#}")))?;
        let (tx, rx) = crate::memory::queue::unbounded::<Say>(&crate::memory::owners::CHANNELS);
        let id = self.ask(|reply| Local::AdoptFollow { peer: peer.to_owned(), says: tx, reply }).await.map_err(|e| Missed::Failed(format!("{e:#}")))?;
        let wait = |d: Duration| {
            let rx = rx.clone();
            async move {
                match crate::rt::timeout(d, rx.recv()).await {
                    Ok(Ok(s)) => Ok(s),
                    Ok(Err(_)) => Err("interrupted: the link closed".to_owned()),
                    Err(_) => Err(format!("{peer} did not answer in {}s", d.as_secs())),
                }
            }
        };
        let pieces: Vec<&[u8]> = if data.is_empty() { vec![&[][..]] } else { data.chunks(ADOPT_PIECE).collect() };
        let n = pieces.len();
        let (mut sent, mut got) = (0u64, 0u64);
        for (i, piece) in pieces.into_iter().enumerate() {
            let last = i + 1 == n;
            self.send(peer, Ask::Adopt { id, offset: sent, data: piece.to_vec(), last }).await;
            sent += piece.len() as u64;
            while !last && sent.saturating_sub(got) > wire::WINDOW {
                let said = wait(Duration::from_secs(60)).await.map_err(|e| if e.starts_with("interrupted") { Missed::Interrupted(e) } else { Missed::Failed(e) })?;
                match said {
                    Say::AdoptGot { bytes, .. } => got = bytes,
                    // The link lost on the way (said as it's lost, `interrupted: ...`).
                    Say::Adopted { error: Some(e), .. } if e.starts_with("interrupted") => return Err(Missed::Interrupted(e)),
                    Say::Adopted { error, .. } => return Err(Missed::Refused(error.unwrap_or_else(|| "taken over before it all arrived".into()))),
                    _ => {}
                }
            }
        }
        // All of it went. Taking it over starts the session over there: give it time.
        loop {
            match wait(Duration::from_secs(180)).await.map_err(Missed::Unanswered)? {
                Say::Adopted { error: None, .. } => return Ok(()),
                // The link lost before the answer came, or the runner stopped before it said.
                Say::Adopted { error: Some(e), .. } if e.starts_with("interrupted") || e == DROPPED => return Err(Missed::Unanswered(e)),
                Say::Adopted { error: Some(e), .. } => return Err(Missed::Refused(e)),
                _ => {}
            }
        }
    }
}

/// The answer a word asks for at once, if it asks for one (LB03's detection on use): the features
/// a link speaks, and the placement and hand-off words, each answered as it's read
/// ([`super::place::owed_key`]), so the link's measured round trip bounds it (RFC 6298's timeout).
/// A run's start waits on its process (its tree, its spawn, a loaded machine) and an object's piece
/// on its bytes: neither is answered as it's read, and timing them by the link's round trip
/// suspected live peers and dropped their links under load (a run's `Started`, said on the dropped
/// link, was lost with it). Their peer's liveness is the link's own.
fn owed_key(a: &Ask) -> Option<String> {
    match a {
        Ask::Place { json } => super::place::owed_key(json),
        _ => None,
    }
}

/// What a word answers, as [`owed_key`] named it (a refusal may answer either of two).
fn answer_keys(s: &Say) -> Vec<String> {
    match s {
        Say::Features { .. } => vec!["features".to_owned()],
        Say::Place { json } => super::place::answer_keys(json),
        _ => Vec::new(),
    }
}

/// Start the node. Returns its handle and what it sends to the server (the agent forwards it on
/// [`crate::proto::LANE_REACH`]).
pub fn start(cfg: Config) -> anyhow::Result<(Handle, crate::memory::queue::Receiver<AgentMsg>)> {
    let identity = Identity::load_or_create(&cfg.dir, &cfg.name)?;
    let pins = Pins::open(&cfg.dir);
    let renew_session_after=cfg.dir.parent().and_then(crate::fleet::sessions::renew_after);
    let routes = Arc::new(crate::fleet::sessions::Routes::open(&cfg.dir, &cfg.name, &cfg.root)?);
    let starts = crate::frontdoor::start_outbox::Outbox::new(crate::frontdoor::start_outbox::path(&cfg.dir,&cfg.name,&cfg.root));
    let quic = if cfg.direct_quic {
        let port_path = cfg.dir.join("session-quic-port");
        let port = match std::fs::read_to_string(&port_path) {
            Ok(s) => s.trim().parse::<u16>()?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            Err(e) => return Err(e.into()),
        };
        let open = |port| super::quic::PeerQuic::start_on_node(
            std::net::SocketAddrV4::new(std::net::Ipv4Addr::UNSPECIFIED,port).into(), &identity,
            cfg.harness_send.clone(),cfg.convo_raft.clone(),Some(&cfg.dir),
        );
        // A blue/green successor can briefly overlap the predecessor on the same machine.
        let endpoint = open(port).or_else(|e| if port != 0 { open(0) } else { Err(e) });
        match endpoint {
            Ok(q) => {
                if port != q.local_addr().port() {
                    crate::util::write_secret(&port_path, q.local_addr().port().to_string().as_bytes(), 0o600)?;
                }
                q.watch_starts(&starts);
                q.update_peers(routes.entries());
                tracing::info!(addr = %q.local_addr(), advertised = ?q.advertised_addrs(), "reach direct hyper-quic forwarding ready");
                Some(q)
            }
            Err(e) => {
                tracing::warn!(error=%e, "reach direct hyper-quic UDP socket unavailable");
                None
            }
        }
    } else { None };
    let quic_addrs = quic.as_ref().map(super::quic::PeerQuic::advertised_addrs).unwrap_or_default();
    let announce = Announce { fingerprint: identity.fingerprint.clone(), accept: cfg.accept, version: cfg.version, features: cfg.link_features(quic.as_ref().is_some_and(|q| q.has_liveness())), quic_addrs };
    let handle_state = Arc::new(HandleState {
        announce,
        server_connected: std::sync::atomic::AtomicBool::new(false),
        server_peer: arc_swap::ArcSwapOption::empty(),
        peer_caps: crate::rcu::Rcu::new(HashMap::new()),
    });
    let (dir, root) = (cfg.dir.clone(), Arc::new(cfg.root.clone()));
    // Each with the bound its channel had: the network's and the node's own unbounded, local tools'
    // 1,024 at most, whatever each carries.
    let (net_tx, net_rx) = crate::memory::queue::unbounded::<In>(&crate::memory::owners::CHANNELS);
    let (tx, rx) = crate::memory::queue::places::<In>(&crate::memory::owners::CHANNELS, 1024);
    // Unbounded too: the node must never wait on the agent while the agent feeds it.
    let (out_tx, out_rx) = crate::memory::queue::unbounded::<AgentMsg>(&crate::memory::owners::CHANNELS);
    let node_name = cfg.name.clone();
    let place_settings = cfg.place.clone();
    // Placement's epoch: one past the last this node used, kept beside its identity, so a claim of a
    // run asked before a restart is never taken for one after (docs/needs.md §8).
    let place_epoch = super::place::next_epoch(&cfg.dir).map_err(|e| anyhow::anyhow!("placement's epoch couldn't be kept in {}: {e:#}", cfg.dir.display()))?;
    let sensor = cfg.sense.then(|| crate::sense::Sensor::new(&cfg.mirrors));
    let sensing = sensor.is_some();
    // Its pace, measured on events from now on, told to placement as it changes; and on each of
    // those events its machine too (W05-R26).
    if sensing {
        let (paced, woke) = (net_tx.clone(), net_tx.clone());
        crate::sense::pace::start(
            &cfg.dir,
            &cfg.mirrors,
            cfg.on_battery,
            Box::new(move |pace, unplugged| {
                let _ = paced.try_send(In::Paced(pace, unplugged));
            }),
            Box::new(move || {
                let _ = woke.try_send(In::Woke);
            }),
        );
    }
    let host = Host {
        name: cfg.name.clone(),
        hostname: crate::config::Config::hostname(),
        os: std::env::consts::OS.to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
        home: crate::os::home_dir().to_string_lossy().into_owned(),
        cpus: u32::try_from(std::thread::available_parallelism().map(std::num::NonZero::get).unwrap_or(1)).unwrap_or(1),
    };
    tracing::info!(fingerprint = %e2e::short(&identity.fingerprint), accept = cfg.accept, "reach ready");
    let node = Node {
        starts: starts.clone(),
        relay_incoming: Arc::new(crate::memory::queue::Room::new(&crate::memory::owners::CHANNELS, super::quic::frame_budget())),
        cfg,
        identity,
        pins,
        host,
        out: out_tx,
        tx: net_tx.clone(),
        dirty: Vec::new(),
        server: false,
        server_unread: false,
        directory: None,
        routes: routes.clone(),
        last_directory_req: 0, renew_session_after, legacy_cursor: None, legacy_names: None,
        directory_tried: None,
        asked: HashMap::new(),
        queries: HashMap::new(),
        next_req: 1,
        waiting: Vec::new(),
        links: HashMap::new(),
        peers: HashMap::new(),
        served: HashMap::new(),
        topo: super::topo::Here::new(&node_name),
        place: super::place::Placer::new(&node_name, place_epoch, kiln_ci::facts::RunnerFacts { os: std::env::consts::OS.to_owned(), arch: std::env::consts::ARCH.to_owned(), ..kiln_ci::facts::RunnerFacts::default() }, Vec::new(), kiln_ci::place::ask::Sample::default(), place_settings, crate::util::now_ms()).sensing(sensor),
        placing: HashMap::new(),
        place_at: None,
        detect: kiln_ci::detect::Detector::new(),
        detect_at: None,
        tick_at: None,
        refusals: None,
        // Placement admits against what it measures itself, at once.
        measured: sensing,
        place_later: Vec::new(),
        hints: false,
        place_touched: false,
        place_held: std::collections::VecDeque::new(),
        session_asks: Vec::new(),
        root: Arc::clone(&root),
        keeper: Keeping::default(),
        quic: quic.clone(),
        handle_state: Arc::clone(&handle_state),
    };
    let boxes = node.place.numbering();
    let busy = Arc::new(AtomicU64::new(0));
    let counted = Arc::clone(&busy);
    // Kept open by the node itself, so local tools going away never ends it.
    let keep = tx.clone();
    crate::rt::spawn(async move {
        let _keep = keep;
        let mut node = node;
        node.place_open().await;
        node.keeper_open().await;
        node.timers();
        let mut last_headroom_seq = crate::headroom::pressure().seq;
        loop {
            let first = if sensing {
                let mut headroom_listen = std::pin::pin!(crate::headroom::pressure_changed().fuse());
                let now_seq = crate::headroom::pressure().seq;
                if now_seq != last_headroom_seq {
                    last_headroom_seq = now_seq;
                    Ok(In::Woke)
                } else {
                    futures::select_biased! {
                        m = net_rx.recv().fuse() => m,
                        m = rx.recv().fuse() => m,
                        () = headroom_listen => {
                            last_headroom_seq = crate::headroom::pressure().seq;
                            Ok(In::Woke)
                        }
                    }
                }
            } else {
                futures::select_biased! {
                    m = net_rx.recv().fuse() => m,
                    m = rx.recv().fuse() => m,
                }
            };
            let Ok(first) = first else { return };
            // Whatever else is waiting, then everything said goes out together: many messages per
            // frame, not a frame per message.
            let mut batch = vec![first];
            while batch.len() < 512 {
                match net_rx.try_recv().or_else(|_| rx.try_recv()) {
                    Ok(m) => batch.push(m),
                    Err(_) => break,
                }
            }
            for m in batch {
                let r = std::panic::AssertUnwindSafe(node.on(m)).catch_unwind().await;
                if r.is_err() {
                    crate::metrics::global().panics_caught.inc();
                    tracing::error!("reach node handler panicked; carrying on");
                }
            }
            node.flush().await;
            node.timers();
            counted.store(node.busy(), Ordering::Relaxed);
        }
    });
    let fleet_key = x509_parser::parse_x509_certificate(&root).ok().and_then(|(_, cert)| {
        aws_lc_rs::signature::ParsedPublicKey::new(&aws_lc_rs::signature::ECDSA_P256_SHA256_ASN1, cert.public_key().subject_public_key.data.as_ref()).ok().map(Arc::new)
    });
    Ok((Handle { fleet_key, relay_frames: Arc::new(super::quic::FrameRoom::new()), net: net_tx, tx, state: handle_state, busy, name: node_name, dir, root, boxes, quic, routes, starts }, out_rx))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    /// This side opened it: it asks.
    Asker,
    /// The other side opened it: this side does the work.
    Doer,
}

struct Link {
    peer: String,
    role: Role,
    tls: Tls,
    de: Deframer,
    fingerprint: String,
    opened: Instant,
    last_rx: Instant,
    /// Its first frame went (the asker's `open`).
    sent_any: bool,
    /// The handshake finished and the key was pinned.
    pinned: bool,
    /// Doer: the session the asker named in Hello.
    session: Option<String>,
    /// The reach version it runs at: the asker's Hello's, once the doer speaks it.
    version: u32,
    /// The asker heard the doer's Welcome.
    welcomed: bool,
    /// Custody frames that came on it (docs/ci.md W27-R08): none ever on a link below
    /// [`wire::CUSTODY`].
    custody: u64,
}

impl Link {
    /// When it's given up, its handshake unfinished: [`HANDSHAKE`] after it opened (goal 9). None
    /// once the handshake is done: a link that's up is never pinged (LB03).
    fn due(&self) -> Option<Instant> {
        if self.tls.ready() { None } else { self.opened.checked_add(HANDSHAKE) }
    }
}

/// A run this side follows on another runner.
struct Follow {
    says: Says,
    evidence: Option<crate::memory::queue::Sender<bool>>,
    /// Output offset received up to.
    got: u64,
    exited: bool,
    /// Its output's SHA-256 so far: each byte once, as it first came (docs/ci.md W27-R08).
    out: sha2::Sha256,
    /// Its custody frames, said just ahead of it on whichever link takes it (one at version 2 or
    /// later).
    frames: Vec<String>,
    /// Its client went and it said `--detach` (docs/reach.md §4.2): its output is taken and let go,
    /// so it never waits on this side, and its peer has work, so a link that drops is made again;
    /// it isn't a run an upgrade waits for.
    detached: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PeerState {
    Idle,
    /// Waiting for the directory (no pinned key yet).
    Resolving,
    Connecting,
    Ready,
    Retry { at: Instant, backoff: Duration },
}

/// A relayed `HarnessSend` parked while its peer's reach link is `Idle`/`Resolving`/`Connecting`/`Retry`,
/// bounded by `FrameRoom` and its remaining `DIAL_TIMEOUT` deadline.
struct ParkedHarnessSend {
    session: String,
    epoch: Option<u64>,
    json: String,
    reply: oneshot::Sender<anyhow::Result<wire::P2pSendReply>>,
    room: super::quic::FrameCharge,
    deadline: Instant,
}

/// A runner this side asks things of.
struct Peer {
    session: String,
    link: Option<String>,
    state: PeerState,
    follows: HashMap<u64, Follow>,
    syncs: HashMap<String, crate::memory::queue::Sender<SyncSay>>,
    /// Hand-overs to this runner being followed, by id.
    adopts: HashMap<u64, Says>,
    /// Relayed P2P harness sends awaiting a `Say::HarnessSaid` reply, by id.
    harness_sends: HashMap<u64, (oneshot::Sender<anyhow::Result<wire::P2pSendReply>>, super::quic::FrameCharge)>,
    /// Relayed P2P harness sends parked while the reach link establishes/recovers.
    parked_harness: VecDeque<ParkedHarnessSend>,
    /// Asks waiting for the link.
    queue: VecDeque<Ask>,
    next_id: u64,
    host: Option<Host>,
    waiters: Vec<oneshot::Sender<anyhow::Result<Host>>>,
    last_used: Instant,
    error: Option<String>,
    /// The features it speaks on this link ([`Say::Features`], docs/wire.md): none until it
    /// answers, and for a runner from before them, none ever.
    features: Vec<String>,
    /// The version it speaks, as its refusal of a later one said (a runner from before).
    speaks: Option<u32>,
    /// The receipts of syncs' workspaces it said, by sync key, for their syncs to take.
    receipts: HashMap<String, String>,
    /// Custody frames that came from it, on any link.
    custody: u64,
}

impl Peer {
    fn new() -> Self {
        Self {
            session: crate::util::new_id(),
            link: None,
            state: PeerState::Idle,
            follows: HashMap::new(),
            syncs: HashMap::new(),
            adopts: HashMap::new(),
            harness_sends: HashMap::new(),
            parked_harness: VecDeque::new(),
            queue: VecDeque::new(),
            next_id: 1,
            host: None,
            waiters: Vec::new(),
            last_used: Instant::now(),
            error: None,
            features: Vec::new(),
            speaks: None,
            receipts: HashMap::new(),
            custody: 0,
        }
    }

    fn busy(&self) -> bool {
        !self.follows.is_empty() || !self.syncs.is_empty() || !self.adopts.is_empty() || !self.harness_sends.is_empty() || !self.parked_harness.is_empty() || !self.queue.is_empty() || !self.waiters.is_empty()
    }

    /// When the node next does something with it on its own (goal 9): with work, its retry once its
    /// backoff is over (or the earliest parked relay deadline); with none, letting it go [`IDLE_LINK`]
    /// after it was last used.
    fn due(&self) -> Option<Instant> {
        if !self.busy() {
            return self.last_used.checked_add(IDLE_LINK);
        }
        let retry_at = match self.state {
            PeerState::Retry { at, .. } => Some(at),
            _ => None,
        };
        let parked_due = self.parked_harness.iter().map(|p| p.deadline).min();
        match (retry_at, parked_due) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}

/// A run this side does for another runner.
struct Served {
    pid: Option<u32>,
    stdin: Option<crate::memory::queue::Sender<Vec<u8>>>,
    /// Output not yet acknowledged: (offset, stream, bytes).
    buf: VecDeque<(u64, Stream, Vec<u8>)>,
    /// Bytes of output so far (the next offset).
    next: u64,
    /// Sent on the current link up to.
    sent: u64,
    acked: u64,
    exit: Option<(Option<i32>, Option<String>)>,
    exit_sent: bool,
    linger: Duration,
    deadline: Option<Instant>,
    /// When it was told to stop for its timeout (then killed if it won't).
    stopping: Option<Instant>,
    /// It was killed for not stopping ([`KILL_AFTER`] after it was told): once, as a kill can't be
    /// refused.
    killed: bool,
    timed_out: bool,
    /// Shared with the run's forwarder: bytes held, and its wake-up when that drops (`crate::rt::Changed`, no
    /// lock; goal 5, plan 01a1a59c2aae, its top goal: it was an event-listener `Event`, its list behind a `Mutex`
    /// the node's loop and the forwarder took on the runner's shards).
    held: Arc<AtomicU64>,
    room: Arc<crate::rt::Changed>,
    /// Its output's SHA-256 so far, each byte as the run said it (docs/ci.md W27-R08).
    out: sha2::Sha256,
    /// What it was taken as (its receipt, whom its output goes to), on a link that carries
    /// custody; and the frame handing its output on, once it's made (sent again with its exit).
    took: Option<super::custody::Took>,
    custody: bool,
    /// The frame with its receipt, said as it's taken and again ahead of each exit said.
    receipt_frame: Option<String>,
    out_frame: Option<String>,
    /// Its asker may never come back for it ([`wire::DETACHED`]): held output gives way rather
    /// than make it wait.
    detached: bool,
    /// When its asker last took output (or its session came back on a link).
    taken: Instant,
    /// Output that gave way unread: what its exit says was lost.
    dropped: u64,
    /// What its asker knew of it, when it asked with [`Ask::RunWith`] (docs/reach.md, "Sizes from
    /// history"): it's told what the run used ([`Say::Used`]).
    doing: Option<super::history::Doing>,
}

impl Served {
    /// A detached run's held output gives way, oldest first, down to half of [`BUFFER`], and its
    /// command goes on: what wasn't taken counts as lost, and an asker that comes back hears of it
    /// by the jump in offsets.
    fn give_way(&mut self) {
        while self.held.load(Ordering::Relaxed) > BUFFER / 2 {
            let Some((off, _, d)) = self.buf.pop_front() else { break };
            let end = off + d.len() as u64;
            self.held.fetch_sub(d.len() as u64, Ordering::Relaxed);
            self.dropped += end.saturating_sub(self.acked.max(off));
            self.acked = self.acked.max(end);
            self.sent = self.sent.max(end);
        }
        self.room.notify();
    }

    /// When it's told to stop for its timeout (goal 9): at its deadline, once its process is up,
    /// while it runs and only once.
    fn stop_at(&self) -> Option<Instant> {
        if self.exit.is_some() || self.pid.is_none() || self.stopping.is_some() {
            return None;
        }
        self.deadline
    }

    /// When it's killed for not having stopped: [`KILL_AFTER`] after it was told to, while it runs,
    /// once (a kill can't be refused: its exit follows).
    fn kill_at(&self) -> Option<Instant> {
        if self.exit.is_some() || self.pid.is_none() || self.killed {
            return None;
        }
        self.stopping?.checked_add(KILL_AFTER)
    }

    /// When a detached run's held output gives way ([`Served::give_way`]), its asker's link gone
    /// since `away` (None: up): once it holds [`BUFFER`], at once with no link, else [`GIVE_WAY`]
    /// after its asker last took any. None for a run its asker comes back for, one that ended, or
    /// one holding less: what passes BUFFER is its output coming, an input, which arms the timer.
    fn give_way_at(&self, away: Option<Instant>) -> Option<Instant> {
        if !self.detached || self.exit.is_some() || self.held.load(Ordering::Relaxed) < BUFFER {
            return None;
        }
        away.into_iter().chain(self.taken.checked_add(GIVE_WAY)).min()
    }

    /// When it's let go of, its asker's link gone since `away` (None: up, never): still running, at
    /// its linger's end (killed then; a detached run's never comes, as it waits for no one); ended,
    /// [`UNCOLLECTED`] after.
    fn forget_at(&self, away: Option<Instant>) -> Option<Instant> {
        let away = away?;
        if self.exit.is_some() {
            return away.checked_add(UNCOLLECTED);
        }
        if self.detached {
            return None;
        }
        away.checked_add(self.linger)
    }

    /// When the node next does something with it on its own: the soonest of those.
    fn due(&self, away: Option<Instant>) -> Option<Instant> {
        [self.stop_at(), self.kill_at(), self.give_way_at(away), self.forget_at(away)].into_iter().flatten().min()
    }
}

/// A session another runner holds with this one.
struct Session {
    link: Option<String>,
    runs: HashMap<u64, Served>,
    /// Syncs, each its own worker (file system work stays off this task).
    syncs: HashMap<String, crate::memory::queue::Sender<(SyncAsk, Option<Commit>)>>,
    /// Hand-overs arriving, by id: the bytes so far.
    adopting: HashMap<u64, crate::harness::moving::stream::Spool>,
    detached: Option<Instant>,
    /// The features its asker speaks on links ([`Ask::Features`], docs/wire.md): none until it
    /// says, and then a link variant past the first twelve goes to it only if it named it.
    features: Vec<String>,
    /// Custody frames the asker sent ahead of what they hand on (docs/ci.md W27-R08), by what for:
    /// `workspace <key>`, `run <id>`.
    custody: HashMap<String, Value>,
    /// Each copy's tree digest as its last sync committed it, by its key: what its runs are of.
    trees: HashMap<String, String>,
    /// Custody frames that came from it.
    frames: u64,
}

impl Session {
    /// When it's forgotten (goal 9): [`UNCOLLECTED`] after its asker's link went, once nothing is
    /// left in it (no run, no sync). None while its link is up or it holds anything.
    fn gone_at(&self) -> Option<Instant> {
        if !self.runs.is_empty() || !self.syncs.is_empty() {
            return None;
        }
        self.detached?.checked_add(UNCOLLECTED)
    }

    /// When the node next does something with it on its own: the soonest of its runs' due times
    /// ([`Served::due`]) and its forgetting.
    fn due(&self) -> Option<Instant> {
        self.runs.values().filter_map(|r| r.due(self.detached)).chain(self.gone_at()).min()
    }
}

/// What a sync's commit takes custody under (docs/ci.md W27-R08): the version of the link it came
/// on, the frame the asker sent ahead of it, and kiln's root.
struct Commit {
    version: u32,
    frame: Option<Value>,
    root: Arc<Vec<u8>>,
}

enum Waiting {
    Directory(oneshot::Sender<anyhow::Result<Vec<RunnerInfo>>>),
    Peer(String),
    Accept { from: String, link: String, frames: Vec<Vec<u8>> },
}

struct Node {
    relay_incoming: Arc<crate::memory::queue::Room>,
    cfg: Config,
    identity: Identity,
    pins: Pins,
    host: Host,
    out: crate::memory::queue::Sender<AgentMsg>,
    tx: crate::memory::queue::Sender<In>,
    /// Links with ciphertext waiting, flushed after each batch.
    dirty: Vec<String>,
    server: bool,
    /// The server takes word of a message a link couldn't read ([`In::Unread`]).
    server_unread: bool,
    directory: Option<(Instant, Vec<RunnerInfo>)>,
    routes: Arc<crate::fleet::sessions::Routes>,
    pub(crate) starts: Arc<crate::frontdoor::start_outbox::Outbox>,
    last_directory_req: u64,
    renew_session_after: Option<i64>,
    legacy_cursor: Option<String>,
    legacy_names: Option<Arc<std::collections::BTreeSet<String>>>,
    directory_tried: Option<Instant>,
    asked: HashMap<u64, Instant>,
    /// Questions local tools asked the server, waiting for its answers.
    queries: HashMap<u64, (Instant, oneshot::Sender<anyhow::Result<String>>)>,
    next_req: u64,
    waiting: Vec<(Instant, Waiting)>,
    links: HashMap<String, Link>,
    peers: HashMap<String, Peer>,
    served: HashMap<(String, String), Session>,
    /// Placement (docs/needs.md E5): this node's owner and its runner's admission.
    place: super::place::Placer,
    /// The topology as this node learns it (LB08).
    topo: super::topo::Here,
    /// Where what placement says of each run this node owns goes.
    placing: HashMap<String, crate::memory::queue::Sender<super::place::Placed>>,
    /// The time placement's timer is set for, if one is.
    place_at: Option<i64>,
    /// What this node owes and is owed on its links, and what it measured of them (LB03, W05:
    /// suspicion on use, no heartbeat), and the time its one timer is set for, if one is.
    detect: kiln_ci::detect::Detector,
    detect_at: Option<i64>,
    /// The time this node's own timer is set for, if one is, and its task (goal 9: the soonest of
    /// its items' due times, [`Node::due`]).
    tick_at: Option<(Instant, crate::rt::JoinHandle<()>)>,
    /// The commits of placement's records the store refused in a row, while the last was refused:
    /// what they gate is held, and tried again at [`Refusals::due`] on this node's timer too.
    refusals: Option<Refusals>,
    /// This machine has been measured: placement admits against that.
    measured: bool,
    /// What placement is to do that came up where doing it at once would loop back (a link
    /// dropping): done once the input is.
    place_later: Vec<super::place::Out>,
    /// The server takes admission hints (`offers`); placement did something in this input, so
    /// its hint may have changed (AUDIT O1: said only then, and only if it changed something
    /// decided by).
    hints: bool,
    place_touched: bool,
    /// What placement said to do that waits for what it changed to be kept (LB03): published, in
    /// order, once it is (at the batch's end, one commit for the batch: [`Host::place_commit`]).
    place_held: std::collections::VecDeque<super::place::Out>,
    /// Agent sessions the server asked this node to place before placement was ready (the
    /// directory not yet come): placed as it comes.
    session_asks: Vec<(u64, Box<kiln_ci::place::ask::Ask>)>,
    /// kiln's root, as `cfg.root` (what other runners' custody records chain to).
    root: Arc<Vec<u8>>,
    /// What waits on this machine's capacity keeper (docs/lb.md "A machine's keeper").
    keeper: Keeping,
    /// Direct runner-to-runner `hyper-quic` endpoint, updated from the reach directory & pins.
    quic: Option<super::quic::PeerQuic>,
    handle_state: Arc<HandleState>,
}

/// What a node with a capacity keeper keeps for it (docs/lb.md "A machine's keeper"): the link its
/// holding's words go on now (placement's number for it, and where they go), and what its server
/// coming back wakes (the link's first steps not done yet); and each start that waits for its
/// reserve's answer: this node's own runs' (`Local::PlaceStarting`), CI legs', agent sessions', and
/// the specs come for runs whose starts wait, each answered once placement decides it, and the steps
/// that decision makes due here ([`Due`]).
#[derive(Default)]
struct Keeping {
    say: Option<(u64, crate::memory::queue::Sender<kiln_seams::capacity::ToKeeper>)>,
    wake: Option<crate::memory::queue::Sender<()>>,
    starting: HashMap<String, Vec<oneshot::Sender<bool>>>,
    legs: HashMap<String, Vec<oneshot::Sender<Result<(), String>>>>,
    sessions: HashMap<(String, u64, String), Vec<oneshot::Sender<bool>>>,
    specs: HashMap<(String, u64), ((String, String), RunSpec, Option<String>)>,
    due: VecDeque<Due>,
}

/// A step placement's decision on a start that waited for its reserve makes due in the node.
enum Due {
    /// Spec `id` of asker `peer`, held, is started or refused now.
    Spec(String, u64),
    /// This node's own run `run` is started (`true`) or not: answered once its start is kept.
    Started(String, bool),
}

impl Node {
    async fn on(&mut self, m: In) {
        match m {
            In::Frame { from, link, open, data, close } => {
                // Each frame kiln's relay passed on, once, as it came: its run's record is answered
                // with it (docs/ci.md W27-R08's relays). Not in on_frame: a link's first frames go
                // through it again as it's accepted.
                crate::runner::custody::reach_frame(&link, &data);
                self.on_frame(from, link, open, data, close).await;
            }
            In::Answer { req, answer } => self.on_answer(req, answer).await,
            In::Unread(takes) => self.server_unread = takes,
            In::AdoptPolicy(policy) => self.cfg.adopt_policy = policy,
            In::Server(up) => {
                if up && !self.server {self.starts.linked("server");}
                self.server = up;
                self.handle_state.server_connected.store(up, Ordering::Release);
                // It says again whether it takes hints once it's back (`Features`).
                self.hints &= up;
                // The calls this process passes on to kiln are numbered afresh for each connection
                // (docs/ci.md W27-R08's relays).
                if up {
                    crate::runner::custody::calls_connected();
                    // The keeper of copies tells the server what's here, and hears its rules.
                    self.cfg.using.connected();
                    // The capacity keeper's link tries again what it couldn't do without the server
                    // (its holder's enrollment).
                    if let Some(wake) = &self.keeper.wake {
                        let _ = wake.try_send(());
                    }
                }
                // It says again what it takes once it's back.
                self.server_unread &= up;
                // Whatever the directory said may have changed while away: ask again.
                self.directory = None;
                self.asked.clear();
                self.directory_tried = None;
                if up && self.cfg.convo_raft.is_some() { self.fetch_directory().await; }
                if !up {
                    self.cfg.adopt_policy = crate::harness::moving::stream::StoragePolicy::Unknown;
                    for p in self.peers.values_mut() {
                        for item in p.parked_harness.drain(..) {
                            let _ = item.reply.send(Err(anyhow::anyhow!("the connection to the kiln server dropped")));
                        }
                    }
                    let ids: Vec<String> = self.links.keys().cloned().collect();
                    for id in ids {
                        self.drop_link(&id, "the connection to the kiln server dropped", false).await;
                    }
                    for (_, w) in std::mem::take(&mut self.waiting) {
                        if let Waiting::Directory(reply) = w {
                            let _ = reply.send(Err(anyhow::anyhow!("not connected to the kiln server")));
                        }
                    }
                    for (_, (_, reply)) in std::mem::take(&mut self.queries) {
                        let _ = reply.send(Err(anyhow::anyhow!("the connection to the kiln server dropped before it answered")));
                    }
                } else {
                    // Back: everyone with something to do reconnects now.
                    let mut names: Vec<String> = self.peers.iter().filter(|(_, p)| p.busy()).map(|(n, _)| n.clone()).collect();
                    // And every runner this node placed on: what it owns there waits for word.
                    for n in self.place.told_to() {
                        if !names.contains(&n) {
                            self.peers.entry(n.clone()).or_insert_with(Peer::new);
                            names.push(n);
                        }
                    }
                    for n in names {
                        if let Some(p) = self.peers.get_mut(&n) {
                            p.state = PeerState::Idle;
                        }
                        self.ensure_link(&n).await;
                    }
                }
            }
            In::Local(l) => self.on_local(l).await,
            In::Ran { key, id, ev } => self.on_ran(key, id, ev).await,
            In::Synced { key, say, custody, tree } => self.on_synced(key, say, custody, tree).await,
            In::Adopted { key, id, error } => {
                if let Some(link) = self.served.get(&key).and_then(|s| s.link.clone()) {
                    self.say_on(&link, &Say::Adopted { id, error }).await;
                }
            }
            In::HarnessSaid { key, id, reply } => {
                if let Some(link) = self.served.get(&key).and_then(|s| s.link.clone()) {
                    let json = serde_json::to_string(&reply).unwrap_or_else(|_| r#"{"t":"error","why":"encode failed"}"#.into());
                    self.say_on(&link, &Say::HarnessSaid { id, json }).await;
                }
            }
            In::Tick => {
                self.tick_at = None;
                self.tick().await;
            }
            In::LocalFacts(facts) => {
                let outs = self.place.refreshed(*facts, crate::util::now_ms());
                self.place_do(outs).await;
            }
            In::Sampled(s) => {
                self.measured = true;
                let outs = self.place.measured(super::place::sample_of(&s), crate::util::now_ms());
                self.place_do(outs).await;
            }
            In::PlaceTick => {
                self.place_at = None;
                let now = crate::util::now_ms();
                let outs = self.place.tick(now);
                self.place_do(outs).await;
                // A strain measured from the pace's stand-ins, a window on (`Placer::follow_up_due`):
                // they're read again, and placement measures once this input's words are out.
                if self.place.follow_up_due(now) {
                    crate::sense::pace::read_again();
                    self.place.machine_changed();
                }
            }
            In::Offers(takes) => {
                if takes && !self.hints {
                    self.place.hints_anew();
                    self.place_touched = true;
                }
                self.hints = takes;
            }
            In::Hint(json) => self.place.hinted(&json),
            In::SessionPlace { req, json } => self.session_place(req, &json).await,
            In::Drain(draining) => {
                let outs = self.place.drain(draining, crate::util::now_ms());
                self.place_do(outs).await;
            }
            In::Paced(pace, unplugged) => {
                let outs = self.place.paced(pace, unplugged, crate::util::now_ms());
                self.place_do(outs).await;
            }
            In::Topo(r) => {
                self.topo.read(r);
                self.topo_to_place();
            }
            In::Woke => self.place.machine_changed(),
            In::Overdue => {
                self.detect_at = None;
                self.overdue().await;
            }
            In::KeeperLinked(say) => {
                let outs = self.place.keeper_linked(crate::util::now_ms());
                self.keeper.say = Some((self.place.keeper_link(), say));
                self.place_do(outs).await;
            }
            In::KeeperHeard(word) => {
                let outs = self.place.keeper_heard(word, crate::util::now_ms());
                self.place_do(outs).await;
            }
            In::KeeperEnded(how) => {
                self.keeper.say = None;
                let outs = self.place.keeper_ended(how, crate::util::now_ms());
                self.place_do(outs).await;
            }
        }
        loop {
            while !self.place_later.is_empty() {
                let outs = std::mem::take(&mut self.place_later);
                self.place_do(outs).await;
            }
            // What placement's decisions on starts that waited for their reserves made due here.
            if !self.keeper.due.is_empty() {
                self.keeper_due().await;
                continue;
            }
            // The measure this input made due (a run's start or end, the OS's events: W05-R26),
            // read once its words are out: no decision waits on a read.
            if !self.place.measure_due() {
                break;
            }
            let outs = self.place.settle(crate::util::now_ms());
            self.place_do(outs).await;
        }
        if std::mem::take(&mut self.place_touched)
            && self.hints
            && let Some(json) = self.place.hint_due(crate::util::now_ms())
        {
            self.send_out(AgentMsg::Offers { json }).await;
        }
        self.place_timer();
        self.detect_timer();
    }

    /// What the topology says, given to placement: its word for the next hint that's due, and
    /// its owner's links (LB08).
    fn topo_to_place(&mut self) {
        self.place.topo = Some(self.topo.word());
        self.place.links = self.topo.links(crate::util::now_ms());
    }
    /// The detector's one timer, set for the answer due soonest (LB03; never a poll): only a send
    /// that owes an answer arms it.
    fn detect_timer(&mut self) {
        let Some(at) = self.detect.timer() else { return };
        if self.detect_at.is_some_and(|t| t <= at) {
            return;
        }
        self.detect_at = Some(at);
        let tx = self.tx.clone();
        let wait = Duration::from_millis(u64::try_from(at.saturating_sub(crate::util::now_ms())).unwrap_or(0));
        let due = kiln_seams::clock::later(Instant::now(), wait);
        crate::rt::spawn(async move {
            crate::rt::sleep_until(due).await;
            let _ = tx.send(In::Overdue).await;
        });
    }

    /// Answers that didn't come in their timeout (LB03, RFC 6298's, from the link's measured round
    /// trip): each a suspicion of its peer. Its link, as this side asked on it, is made again (its
    /// session resumes on the new one); placement's hand-off hears of it.
    async fn overdue(&mut self) {
        let now = crate::util::now_ms();
        for s in self.detect.due(now) {
            let why = s.to_string();
            tracing::debug!(peer = %s.peer, %why, "a reach peer suspected: an answer overdue");
            if let Some(link) = self.peers.get(&s.peer).and_then(|p| p.link.clone()) {
                self.drop_link(&link, &why, true).await;
            }
            let outs = self.place.suspect(&s.peer, &why, now);
            self.place_later.extend(outs);
        }
    }

    /// A round trip measured on a link to `peer`, from an answer a send owed (LB03): the detector
    /// keeps it for the link's timeout, and the fleet's topology (LB08, `reach::topo`) takes it as it
    /// took pings' before the hand-off ended them (less the two legs, the relay's own time). Every
    /// owed answer is said as soon as its ask is read ([`owed_key`]), so each is the link's own.
    fn link_rtt(&mut self, peer: &str, ms: u64) {
        self.topo.pinged(peer, ms);
    }

    /// Placement's timer, set for when it asks to be told the time (never a poll): one at a
    /// time, the soonest.
    fn place_timer(&mut self) {
        let Some(at) = self.place.timer() else { return };
        if self.place_at.is_some_and(|t| t <= at) {
            return;
        }
        self.place_at = Some(at);
        let tx = self.tx.clone();
        let wait = Duration::from_millis(u64::try_from(at.saturating_sub(crate::util::now_ms())).unwrap_or(0));
        let due = kiln_seams::clock::later(Instant::now(), wait);
        crate::rt::spawn(async move {
            crate::rt::sleep_until(due).await;
            let _ = tx.send(In::PlaceTick).await;
        });
    }

    /// This node's own timer, set for the soonest of its items' due times ([`Node::due`]; goal 9:
    /// loops wake on what they wait for, where it was a tick each second): one at a time, the
    /// soonest, armed again as items come and go. One sooner replaces it (its task let go), one
    /// later waits for it (it finds nothing due and arms again), and with nothing due there's none.
    fn tick_timer(&mut self) {
        let Some(at) = self.due(Instant::now()) else {
            if let Some((_, armed)) = self.tick_at.take() {
                armed.abort();
            }
            return;
        };
        if self.tick_at.as_ref().is_some_and(|(t, _)| *t <= at) {
            return;
        }
        if let Some((_, armed)) = self.tick_at.take() {
            armed.abort();
        }
        let tx = self.tx.clone();
        let armed = crate::rt::spawn(async move {
            crate::rt::sleep_until(at).await;
            let _ = tx.send(In::Tick).await;
        });
        self.tick_at = Some((at, armed));
    }

    /// The node's timers, armed for what's due once a batch of inputs is done and its words are out,
    /// before it waits for more (goal 9): its own, and placement's and the detector's, which the
    /// flush can move too (a placement word sent there that owes an answer: the next second's tick
    /// armed them before).
    fn timers(&mut self) {
        self.tick_timer();
        self.place_timer();
        self.detect_timer();
    }

    /// Does what placement says to: its words to runners and owners on their links, its answers
    /// to the local runs that asked.
    /// Placement's outs: published now, or, if what placement changed waits to be kept, once it
    /// is (LB03: nothing is published before its durable point).
    async fn place_do(&mut self, outs: Vec<super::place::Out>) {
        self.place_touched = true;
        if self.place.unkept() || !self.place_held.is_empty() {
            self.place_held.extend(outs);
            return;
        }
        self.place_send(outs).await;
    }

    /// What placement changed is kept in this node's records, in one commit for everything since
    /// the last (the batch's: the store's group commit takes the rest), then what waited on it is
    /// published. A commit refused is tried again with the next (an ambiguous one too: its writes are
    /// rows as they are now, so writing them twice is writing them once), or, with nothing else
    /// coming in, at its back-off's end on the node's own timer ([`Refusals`]; goal 9); what waits
    /// stays held. True once nothing waits to be kept.
    async fn place_commit(&mut self) -> bool {
        if let Some(r) = self.place.records()
            && self.place.unkept()
        {
            let txs = self.place.take_unkept();
            for (i, tx) in txs.iter().enumerate() {
                let asked = Instant::now();
                if let Err(e) = r.commit(tx.clone()).await {
                    // The store's own time to refuse it seeds its retry's back-off.
                    let at = Instant::now();
                    self.refusals = Some(Refusals::after(self.refusals, at, at.saturating_duration_since(asked)));
                    tracing::warn!(error = ?e, "placement's hard state couldn't be kept: what it gates waits for the next try");
                    self.place.unkept_back(txs.into_iter().skip(i).collect());
                    return false;
                }
            }
        }
        // Nothing waits to be kept: no retry is due.
        self.refusals = None;
        let held: Vec<super::place::Out> = self.place_held.drain(..).collect();
        if !held.is_empty() {
            self.place_send(held).await;
        }
        // What publishing it changed (an answer told owes nothing more) goes with the next.
        true
    }

    /// This node's records for placement, opened and read as the node starts (LB03): what its
    /// process before this one owned and started is taken up before any word.
    async fn place_open(&mut self) {
        let path = self.cfg.dir.join(crate::records::FILE);
        let records = match crate::records::open(&path) {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), path = %path.display(), "placement's records couldn't be opened: what it owns isn't kept across a restart");
                return;
            }
        };
        match super::place::load(&*records).await {
            Ok(loaded) => {
                let n = loaded.runs();
                self.place.keep_in(records);
                let outs = self.place.restore(loaded, crate::util::now_ms());
                self.place_do(outs).await;
                self.place_commit().await;
                if n > 0 {
                    tracing::info!(runs = n, "placement took up the runs this node owned before it started again");
                }
                self.follow_outlived();
            }
            Err(e) => tracing::warn!(error = %format!("{e:#}"), "placement's records couldn't be read: what it owned before isn't taken up"),
        }
    }

    /// The commands this node's process before this one started whose work goes on, each followed to
    /// its end apart from this loop: its process's exit (`crate::os::proc::wait_exit_of`), then what
    /// it left running in its process group ended as that process would have ended it at the run's
    /// end (`serve::end_outlived`), then its end said here ([`Local::PlaceOutlived`]), which frees
    /// its room and gives its reservation back to the machine's keeper.
    fn follow_outlived(&mut self) {
        for ((owner, epoch, run), process) in self.place.take_outlived() {
            tracing::info!(%owner, epoch, %run, pid = process.pid, "a command this node's process before this one started goes on: its room held, and it followed to its end");
            let tx = self.tx.clone();
            crate::rt::spawn(async move {
                crate::os::proc::wait_exit_of(process.pid, process.born).await;
                let _ = crate::rt::blocking(move || serve::end_outlived(process.pid)).await;
                let _ = tx.send(In::Local(Local::PlaceOutlived { owner, epoch, run })).await;
            });
        }
    }

    /// This machine's capacity keeper, where `[capacity]` names it (docs/lb.md "A machine's
    /// keeper"): placement holds through it from now on, its survivors those its records list, and
    /// its link opens apart from this loop (`crate::capacity::hold`), each link said here as it
    /// opens and ends. Before any word: until its first sync is answered nothing new starts here.
    async fn keeper_open(&mut self) {
        let Some(at) = self.cfg.capacity.clone() else { return };
        let outs = self.place.keeper_start(crate::util::now_ms());
        self.place_do(outs).await;
        // A holding that couldn't start leaves the runner taking nothing new, saying why: no link.
        if !self.place.holds() {
            return;
        }
        let (wake, woken) = crate::memory::queue::unbounded::<()>(&crate::memory::owners::CHANNELS);
        self.keeper.wake = Some(wake);
        tracing::info!(keeper = %at.address, name = %at.name, holder = %at.machine_name, "this runner holds its runs' room through its machine's capacity keeper, its holder named as its machine");
        crate::rt::spawn(crate::capacity::hold(at, self.tx.clone(), woken));
    }

    /// What placement's decisions on starts that waited for their reserves made due here: a spec
    /// held for its verdict started or refused now, and this node's own run's start answered once
    /// it's kept (LB03), as an answer at once is ([`Local::PlaceStarting`]).
    async fn keeper_due(&mut self) {
        while let Some(due) = self.keeper.due.pop_front() {
            match due {
                Due::Spec(peer, id) => {
                    let Some((key, spec, with)) = self.keeper.specs.remove(&(peer, id)) else { continue };
                    match with {
                        Some(with) => self.start_run_with(&key, spec, &with).await,
                        None => self.start_run(&key, spec).await,
                    }
                }
                Due::Started(run, ok) => {
                    let replies = self.keeper.starting.remove(&run).unwrap_or_default();
                    let kept = !ok || self.place_commit().await;
                    if !kept {
                        let outs = self.place.unstarted(&run, crate::util::now_ms());
                        self.place_do(outs).await;
                    }
                    for reply in replies {
                        let _ = reply.send(ok && kept);
                    }
                }
            }
        }
    }

    async fn place_send(&mut self, outs: Vec<super::place::Out>) {
        use super::place::{Out, Placed};
        for o in outs {
            match o {
                Out::Tell { peer, json } => {
                    // What an owner gives back under room tokens goes only on a link where the
                    // runner named `place.tokens` (docs/lb.md "Room tokens"; LB08): the word that
                    // asked for it came on one. With no such link it holds nothing there anyway.
                    if !self.peers.get(&peer).is_some_and(|p| crate::proto::feature::speaks(&p.features, crate::proto::feature::PLACE_TOKENS)) && super::place::tokens_word(&json) {
                        tracing::debug!(%peer, "a token given back to a runner whose link didn't name room tokens: not said");
                        continue;
                    }
                    self.peers.entry(peer.clone()).or_insert_with(Peer::new);
                    self.send_or_queue(&peer, Ask::Place { json }).await;
                }
                Out::Say { peer, json } => {
                    use crate::proto::feature::{PLACE, PLACE_HEALTH, PLACE_KEEPER, PLACE_TOKENS, speaks};
                    // To the owner's session that speaks placement, on its link.
                    let link = self.served.iter().filter(|((p, _), s)| *p == peer && speaks(&s.features, PLACE)).find_map(|(_, s)| s.link.clone().map(|l| (l, speaks(&s.features, PLACE_HEALTH), speaks(&s.features, PLACE_TOKENS), speaks(&s.features, PLACE_KEEPER))));
                    match link {
                        // A runner's word to an owner alone under room tokens goes only to an
                        // owner whose link named them (docs/lb.md "Room tokens"; LB08).
                        Some((_, _, false, _)) if super::place::tokens_word(&json) => {
                            tracing::debug!(%peer, "a word of room tokens for an owner whose link didn't name them: not said");
                        }
                        Some((link, health, _, keeper)) => {
                            // An owner from before health's words reads them as draining (L1, L2),
                            // and one from before the keeper's reads its word as one it knows (CV11).
                            let json = super::place::for_owner(json, health, keeper);
                            self.say_on(&link, &Say::Place { json }).await;
                        }
                        None => tracing::debug!(%peer, "a placement word for an owner with no link: it hears where its runs stand when it's back"),
                    }
                }
                Out::Told { asker, answer } => asker.owed(&answer, crate::util::now_ms()),
                Out::Local { run, placed } => {
                    let done = matches!(&placed, Placed::Answer(a) if matches!(a, kiln_ci::place::Answer::Never { .. } | kiln_ci::place::Answer::Ended { .. } | kiln_ci::place::Answer::Lost { .. }));
                    let go = matches!(placed, Placed::Go { .. });
                    let taken = match self.placing.get(&run) {
                        Some(tx) => tx.send(placed).await.is_ok(),
                        None => false,
                    };
                    if !taken || done {
                        self.placing.remove(&run);
                    }
                    // A go nothing took (what asked for the run went away while it waited, or
                    // this process started again since): nothing will start it, so the claim it
                    // was told to go on goes now, rather than held at its runner for good (W05-R03).
                    // What that says goes as every input's does, at this one's end (`place_later`).
                    if go && !taken {
                        let more = self.place.undriven(&run, crate::util::now_ms());
                        self.place_later.extend(more);
                    }
                }
                // Said on the keeper's link it was made for alone: one since ended took its words
                // with it, and its holding knows they went unanswered (CV9).
                Out::KeeperSay { link, word } => {
                    if let Some((at, say)) = &self.keeper.say
                        && *at == link
                    {
                        let _ = say.try_send(word);
                    }
                }
                Out::SpecReady { peer, id } => self.keeper.due.push_back(Due::Spec(peer, id)),
                Out::Started { run, ok } => self.keeper.due.push_back(Due::Started(run, ok)),
                Out::Leg { run, verdict } => {
                    for reply in self.keeper.legs.remove(&run).unwrap_or_default() {
                        let _ = reply.send(verdict.clone());
                    }
                }
                Out::Session { claim, ok } => {
                    for reply in self.keeper.sessions.remove(&(claim.owner, claim.epoch, claim.run)).unwrap_or_default() {
                        let _ = reply.send(ok);
                    }
                }
            }
        }
    }

    /// kiln's server's word on an agent session's start, this node its owner (AUDIT M4): place
    /// it (once placement is ready: the directory asked for if it hasn't come), or let it go.
    async fn session_place(&mut self, req: u64, json: &str) {
        use super::place::SessionAsk;
        match serde_json::from_str::<SessionAsk>(json) {
            Ok(SessionAsk::Ask { ask }) if self.measured && self.directory.is_some() => self.session_ask(req, ask).await,
            Ok(SessionAsk::Ask { ask }) => {
                self.session_asks.push((req, ask));
                self.fetch_directory().await;
            }
            Ok(SessionAsk::Cancel { run }) => {
                self.session_asks.retain(|(_, a)| a.run != run);
                self.placing.remove(&run);
                let outs = self.place.cancel(&run, crate::util::now_ms());
                self.place_do(outs).await;
            }
            Err(e) => tracing::debug!(error = %e, "a session placement this node couldn't read"),
        }
    }

    /// Places agent session `ask` for the server's question `req`: each answer goes back to the
    /// server as it comes; told to go, the claim is checked live here first (`starting`), then
    /// said, and the session's runner holds it once it starts the session. Pushed, never polled.
    async fn session_ask(&mut self, req: u64, ask: Box<kiln_ci::place::ask::Ask>) {
        use super::place::{Claim, Placed, SessionWord};
        let run = ask.run.clone();
        let (tx, rx) = crate::memory::queue::unbounded::<Placed>(&crate::memory::owners::CHANNELS);
        self.placing.insert(run.clone(), tx);
        let outs = self.place.ask(*ask, crate::util::now_ms());
        self.place_do(outs).await;
        let (out, me, (owner, epoch)) = (self.out.clone(), self.tx.clone(), self.place.owner_of_claims());
        crate::rt::spawn(async move {
            let say = |w: SessionWord| AgentMsg::Placed { req, json: serde_json::to_string(&w).unwrap_or_default() };
            while let Ok(p) = rx.recv().await {
                match p {
                    Placed::Answer(answer) => {
                        let done = matches!(answer, kiln_ci::place::Answer::Never { .. });
                        if out.send(say(SessionWord::Answer { answer })).await.is_err() || done {
                            return;
                        }
                    }
                    Placed::Go { runner, fence } => {
                        let (reply, ok) = oneshot::channel();
                        if me.send(In::Local(Local::PlaceStarting { run: run.clone(), runner: runner.clone(), fence, reply })).await.is_err() {
                            return;
                        }
                        // Its claim lapsed meanwhile: it waits on, at the runners probed.
                        if !ok.await.unwrap_or(false) {
                            continue;
                        }
                        let claim = Claim { owner: owner.clone(), epoch, run: run.clone(), fence };
                        let _ = out.send(say(SessionWord::Go { runner, claim })).await;
                        return;
                    }
                    Placed::Fallback { runners } => {
                        let _ = me.send(In::Local(Local::PlaceCancel { run: run.clone() })).await;
                        let _ = out.send(say(SessionWord::Fallback { runners })).await;
                        return;
                    }
                }
            }
        });
    }

    // ------------------------------------------------------------------ the server

    async fn send_out(&self, m: AgentMsg) -> bool {
        self.out.send(m).await.is_ok()
    }

    /// An executing session node keeps authenticated routes for incoming peers even when
    /// nobody has issued a local command. Reuse the directory's own freshness and retry windows.
    fn session_directory_due(&self, now: Instant) -> Option<Instant> {
        if !self.server || self.cfg.convo_raft.is_none() || !self.asked.is_empty() { return None; }
        let valid = self.directory.as_ref().and_then(|(at,_)| at.checked_add(DIRECTORY_TTL));
        let retry = self.directory_tried.and_then(directory_due);
        Some(valid.into_iter().chain(retry).max().unwrap_or(now))
    }

    /// Ask the server for the directory, unless a question is out already.
    async fn fetch_directory(&mut self) {
        if self.asked.values().any(|at| at.elapsed() < Duration::from_secs(5)) {
            return;
        }
        let req = self.next_req;
        self.next_req += 1;
        let now = Instant::now();
        self.directory_tried = Some(now);
        self.asked.insert(req, now);
        let cursor = self.routes.names.cursor();
        let mut request=json!({"op":"directory","session_revocation_stamp":self.routes.bans_since(),"session_names":cursor});
        if self.renew_session_after.is_some_and(|due| crate::util::now_unix()>=due) && let Some(state)=self.cfg.dir.parent() {
            let (dir,name)=(state.to_owned(),self.cfg.name.clone());
            if let Ok(Ok(renew)) = crate::rt::blocking(move || crate::fleet::sessions::renewal_request(&dir, &name)).await
                && let Some(obj) = request.as_object_mut() && let Ok(value) = serde_json::to_value(renew) {
                obj.insert("renew_session_grant".into(), value);
            }
        }
        if let Some(after)=self.legacy_cursor.clone() {
            if self.legacy_names.is_none() {
                let (dir,root,machine)=(self.cfg.dir.clone(),self.cfg.root.clone(),self.cfg.name.clone());
                match crate::rt::blocking(move ||crate::fleet::charter::local_inventory(&dir,&root,&machine)).await {
                    Ok(Ok(names))=>self.legacy_names=Some(names),
                    Ok(Err(e))=>tracing::warn!(error=%e,"legacy session name inventory not yet available"),
                    Err(e)=>tracing::warn!(error=%e,"legacy session name inventory worker unavailable"),
                }
            }
            let room=crate::reach::wire::MAX_MESSAGE.saturating_sub(crate::memory::queue::json_bytes(&request)).saturating_sub(r#","legacy_name_inventory":"#.len());
            if let Some(names)=&self.legacy_names && let Ok(page)=crate::fleet::charter::inventory_page(names,&after,room)
                && let Ok(value)=serde_json::to_value(page) && let Some(obj)=request.as_object_mut() {obj.insert("legacy_name_inventory".into(),value);}
        }
        self.send_out(AgentMsg::ReachAsk { req, json: request.to_string() }).await;
    }

    fn fresh_directory(&self) -> Option<&[RunnerInfo]> {
        self.directory.as_ref().filter(|(at, _)| at.elapsed() < DIRECTORY_TTL).map(|(_, d)| d.as_slice())
    }

    async fn fetch_name_page(&mut self) {
        let cursor = self.routes.names.cursor();
        if !cursor.downloading() || !self.asked.is_empty() { return; }
        let req = self.next_req;
        self.next_req = req.wrapping_add(1);
        let now = Instant::now();
        self.directory_tried = Some(now);
        self.asked.insert(req, now);
        let request = json!({"op":"directory","session_names_only":true,"session_names":cursor});
        self.send_out(AgentMsg::ReachAsk { req, json: request.to_string() }).await;
    }

    async fn take_name_page(&self, answer: &mut Value, history: bool) -> bool {
        let Some(raw) = answer.as_object_mut().and_then(|o| o.remove("session_names")) else { return false; };
        let routes = self.routes.clone();
        let mgr = crate::convo::raft::global().filter(|m| m.node_name() == self.cfg.name);
        match crate::rt::blocking(move || routes.names.accept(serde_json::from_value(raw)?, mgr.as_deref(), history)).await {
            Ok(Ok(next)) => next,
            result => { tracing::warn!(?result, "could not verify fleet session name page"); false }
        }
    }

    async fn on_answer(&mut self, req: u64, mut answer: Value) {
        // A question's answer may carry a run's leased value (`crate::secrets::lessor`), and which one does isn't told
        // apart before here: each one's text made the size it comes to and its tree wiped, and its text where no one
        // is left to take it.
        if let Some((_, reply)) = self.queries.remove(&req) {
            let text = crate::secrets::lessor::Words::of(&answer).map(crate::secrets::lessor::Words::into_text).unwrap_or_else(|_| answer.to_string());
            crate::secrets::lessor::wipe_value(answer);
            if let Err(Ok(mut text)) = reply.send(Ok(text)) {
                crate::secrets::lessor::wipe_text(&mut text);
            }
            return;
        }
        if self.asked.remove(&req).is_none() || req < self.last_directory_req {
            return;
        }
        if answer.get("session_names_only").and_then(Value::as_bool) == Some(true) {
            self.last_directory_req = req;
            if self.take_name_page(&mut answer, true).await { self.fetch_name_page().await; }
            else if !self.waiting.is_empty() { self.fetch_directory().await; }
            return;
        }
        let Some(runners) = answer.get("runners").cloned().and_then(|r| serde_json::from_value::<Vec<RunnerInfo>>(r).ok()) else {
            tracing::warn!("ignored invalid fleet directory response");
            return;
        };
        if let Some(sp) = answer.get("server_peer") {
            match sp.as_str().filter(|s| !s.is_empty()) {
                Some(name) => self.handle_state.server_peer.store(Some(Arc::new(name.to_owned()))),
                None => self.handle_state.server_peer.store(None),
            }
        }
        self.last_directory_req = req;
        let cursor=answer.get("need_legacy_names_after").and_then(Value::as_str);
        let legacy_advanced=cursor.is_some() && self.legacy_cursor.as_deref()!=cursor;
        self.legacy_cursor=cursor.map(str::to_owned);
        if self.legacy_cursor.is_none() {self.legacy_names=None;}
        if let Some(pem)=answer.get("renewed_session_grant").and_then(serde_json::Value::as_str) && let Some(state)=self.cfg.dir.parent() {
            let (dir,name,root,pem)=(state.to_owned(),self.cfg.name.clone(),self.cfg.root.clone(),pem.to_owned());
            match crate::rt::blocking(move ||crate::fleet::sessions::save_renewal(&dir,&name,&root,&pem)).await {
                Ok(Ok(due))=>self.renew_session_after=due,
                other=>tracing::warn!(error=?other,"could not persist the renewed session grant"),
            }
        }
        let server = answer.get("server").cloned().and_then(|s| serde_json::from_value(s).ok());
        self.topo.directory(server, runners.iter().map(|r| (r.name.as_str(), r.topo.as_deref())), crate::util::now_ms());
        self.topo_to_place();
        let previous = self.directory.replace((Instant::now(), runners.clone()));
        let bans:Option<crate::fleet::sessions::BansPage> = answer.get("session_revocations").cloned().and_then(|v| serde_json::from_value(v).ok());
        let next_revocations = bans.as_ref().and_then(crate::fleet::sessions::BansPage::next_cursor);
        let names_pending = self.take_name_page(&mut answer, false).await;
        let complete = answer.get("complete").and_then(Value::as_bool) == Some(true);
        let previous_pins = complete.then(|| self.routes.members());
        self.sync_quic_peers(bans, complete).await;
        let connected: std::collections::HashSet<&str> = previous.as_ref().into_iter().flat_map(|(_,peers)|peers).filter(|r|r.connected && !r.stale).map(|r|r.name.as_str()).collect();
        for r in &runners {
            if r.connected && !r.stale && r.name!=self.cfg.name && !connected.contains(r.name.as_str()) { self.starts.linked(&r.name); }
        }

        // A missing local catalog or a failed cache write cannot advance its cursor.
        // The next scheduled directory refresh retries it without continuously re-reading disk.
        if legacy_advanced || next_revocations.is_some_and(|next| self.routes.bans_since() == next) {
            self.fetch_directory().await;
        } else if names_pending {
            self.fetch_name_page().await;
        }
        // Register all connected fleet runners in this node's per-session conversation Raft manager
        // so conversations led here replicate across every connected peer automatically, and mark
        // explicitly disconnected peers unreachable so closed-session retirement never wedges.
        if let Some(mgr) = crate::convo::raft::global().filter(|m| m.node_name() == self.cfg.name) {
            if self.routes.names.needs_install(&mgr) {
                let (routes, manager) = (self.routes.clone(), mgr.clone());
                if let Err(e) = crate::rt::blocking(move || routes.names.restore(&manager)).await.and_then(|r| r) {
                    tracing::warn!(error=%e,"could not restore verified session name history");
                }
            }
            let peer_quic = self.quic.as_ref().map(|q| (self.cfg.name.as_str(), q));
            let current_caps = self.handle_state.peer_caps.load();
            let _ = reconcile_convo_raft_directory(
                &self.cfg.name,
                &mgr,
                &runners,
                previous,
                previous_pins,
                Some(&*current_caps),
                complete,
                peer_quic,
            );
        }
        let mut outs = self.place.directory(&runners, crate::util::now_ms());
        // The person's budgets come with it (LB08): none from a server before them.
        outs.extend(self.place.budgets(answer.get("budgets"), &runners, crate::util::now_ms()));
        self.place_do(outs).await;
        for (req, ask) in std::mem::take(&mut self.session_asks) {
            self.session_ask(req, ask).await;
        }
        for (_, w) in std::mem::take(&mut self.waiting) {
            match w {
                Waiting::Directory(reply) => {
                    let _ = reply.send(Ok(runners.clone()));
                }
                Waiting::Peer(name) => self.connect_resolved(&name).await,
                Waiting::Accept { from, link, frames } => self.accept(from, link, frames).await,
            }
        }
    }

    /// Push the latest known peer fingerprints and direct `hyper-quic` UDP addresses to [`PeerQuic`].
    async fn sync_quic_peers(&self, bans: Option<crate::fleet::sessions::BansPage>, complete: bool) {
        use crate::fleet::sessions::Member;
        let Some((_, runners)) = self.directory.as_ref() else { return };
        let mut prior = self.routes.members();
        let prior_caps = self.handle_state.peer_caps.load();
        let mut next = BTreeMap::new();
        let mut peer_caps = HashMap::new();
        let mut listed_names = std::collections::HashSet::with_capacity(runners.len());
        for r in runners {
            if r.name == self.cfg.name { continue; }
            listed_names.insert(r.name.as_str());
            if r.stale { continue; }
            let parsed_caps = parse_peer_caps(&r.features);
            if !r.connected {
                // An offline machine stays in the authoritative directory. A removed or stale
                // machine loses its pin here even if its former address still responds.
                // Check `prior` BEFORE updating `peer_caps` so a restarted Hub reporting
                // `!r.connected` with stripped `r.features` preserves live P2P `PeerCaps`.
                if let Some(old) = prior.remove(&r.name)
                    && r.fingerprint.as_ref().is_none_or(|f| f == &old.key)
                    && self.pins.get(&r.name).is_none_or(|p| p.fingerprint == old.key)
                {
                    next.insert(r.name.clone(), old);
                    let merged = prior_caps
                        .get(&r.name)
                        .map_or(parsed_caps, |&prev| merge_peer_caps(parsed_caps, prev));
                    peer_caps.insert(r.name.clone(), merged);
                    continue;
                }
                // This process has not met the offline member yet. The authenticated
                // directory can still carry the reach pin and capabilities observed earlier.
                if r.fingerprint.is_none() || !crate::proto::feature::speaks(&r.features, crate::proto::feature::CONVO_RAFT) { continue; }
            } else if !r.reach && !crate::proto::feature::speaks(&r.features, crate::proto::feature::SESSION_LINK_ONLY) { continue; }
            if r.fingerprint.is_none() { continue; }
            let Ok(key) = self.expected(&r.name) else { continue };
            peer_caps.insert(r.name.clone(), parsed_caps);
            // Preserve the peer's advertised address priority order (LAN before VPN/overlay)
            // while deduplicating.
            let mut addrs: Vec<std::net::SocketAddr> = Vec::new();
            for s in &r.quic_addrs {
                if let Ok(a) = s.parse()
                    && !addrs.contains(&a)
                {
                    addrs.push(a);
                }
            }
            let v2 = crate::proto::feature::speaks(&r.features, crate::proto::feature::CONVO_RAFT_V2);
            let raft = crate::proto::feature::speaks(&r.features, crate::proto::feature::CONVO_RAFT) && !r.labels.iter().any(|l| l == crate::proto::OUTPOST_LABEL);
            let executor = raft && crate::proto::feature::speaks(&r.features, crate::proto::feature::CONVO_EXECUTOR);
            let mut aliases:Vec<_> = r.was.iter().chain(r.label.iter()).chain(std::iter::once(&r.hostname)).filter(|a| !a.is_empty() && *a != &r.name).cloned().collect();
            aliases.sort_unstable();
            aliases.dedup();
            let liveness = crate::proto::feature::speaks(&r.features, crate::proto::feature::CONVO_LIVENESS);
            let charter = executor && crate::proto::feature::speaks(&r.features, crate::proto::feature::CONVO_NAME_CHARTER);
            next.insert(r.name.clone(),Member { aliases, key, addrs, v2, raft, executor, charter, liveness, authority_mail: crate::proto::feature::speaks(&r.features,crate::proto::feature::AUTHORITY_MAIL), starts:crate::proto::feature::speaks(&r.features,crate::proto::feature::SESSION_STARTS) });
        }
        // On a partial directory response (`complete == false`), retain BOTH previously pinned
        // route entries in `next` AND their existing `PeerCaps` so `PeerQuic` + `heartbeat::Plane`
        // direct monitoring stays alive until a complete directory confirms eviction (`K1`).
        if !complete {
            for (name, old) in prior {
                if name == self.cfg.name || listed_names.contains(name.as_str()) {
                    continue;
                }
                if self.pins.get(&name).is_some_and(|p| p.fingerprint != old.key) {
                    continue;
                }
                next.entry(name.clone()).or_insert(old);
                if let Some(&caps) = prior_caps.get(&name) {
                    peer_caps.entry(name).or_insert(caps);
                }
            }
        }
        let routes = Arc::clone(&self.routes);
        if let Err(e) = crate::rt::blocking(move || routes.replace(next,bans)).await.and_then(|r| r) {
            tracing::error!(error=%e,"could not persist fleet membership");
            if let Some(quic)=&self.quic{quic.update_peers(Vec::new());}
            return;
        }
        self.handle_state.peer_caps.set(peer_caps.clone());
        if let Some(quic) = &self.quic {
            quic.update_peer_caps(peer_caps);
            quic.update_peers(self.routes.entries());
        }
    }

    /// The key a runner must present: its pin, else the directory's. An error when the two
    /// disagree (the server says another key than the one met before) or neither knows it.
    fn expected(&self, name: &str) -> Result<String, String> {
        let listed = self.directory.as_ref().and_then(|(_, d)| d.iter().find(|r| r.name == name)).and_then(|r| r.fingerprint.clone());
        match (self.pins.get(name), listed) {
            (Some(pin), Some(l)) if pin.fingerprint != l => Err(format!(
                "{name}'s reach key changed (pinned {}, the server now says {}). If {name} was reinstalled, run `kiln reach forget {name}` on {} to trust its new key.",
                e2e::short(&pin.fingerprint),
                e2e::short(&l),
                self.cfg.name
            )),
            (Some(pin), _) => Ok(pin.fingerprint),
            (None, Some(l)) => Ok(l),
            (None, None) => Err(format!("{name} has no reach identity the server knows of (offline, or an older runner)")),
        }
    }

    // ------------------------------------------------------------------ links

    async fn send_frames(&mut self, id: &str, close: Option<String>) {
        let Some(l) = self.links.get_mut(id) else { return };
        let data = l.tls.outgoing();
        if data.is_empty() && close.is_none() {
            return;
        }
        let open = l.role == Role::Asker && !l.sent_any;
        l.sent_any = true;
        let to = l.peer.clone();
        let mut chunks: Vec<Vec<u8>> = data.chunks(FRAME).map(<[u8]>::to_vec).collect();
        if chunks.is_empty() {
            chunks.push(Vec::new());
        }
        let n = chunks.len();
        for (i, c) in chunks.into_iter().enumerate() {
            let last = i + 1 == n;
            let msg = AgentMsg::Reach { to: to.clone(), link: id.to_owned(), open: open && i == 0, data: c, close: if last { close.clone() } else { None } };
            if !self.send_out(msg).await {
                return;
            }
        }
    }

    /// Send a message on a link.
    async fn say_on<T: Serialize>(&mut self, id: &str, msg: &T) -> bool {
        let bytes = match wire::frame(msg) {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(link = id, error = %format!("{e:#}"), "a reach message could not be encoded");
                return false;
            }
        };
        let Some(l) = self.links.get_mut(id) else { return false };
        if let Err(e) = l.tls.send(&bytes) {
            // Never lose a message quietly: the link goes, and its session resumes on a new one.
            let why = format!("{e:#}");
            tracing::warn!(link = id, error = %why, "reach link could not take a message");
            self.drop_link(id, &why, true).await;
            return false;
        }
        self.mark(id);
        true
    }

    /// The link has ciphertext to send (at the end of the batch).
    fn mark(&mut self, id: &str) {
        if !self.dirty.iter().any(|d| d == id) {
            self.dirty.push(id.to_owned());
        }
    }

    /// Send what every link has waiting.
    async fn flush(&mut self) {
        self.place_commit().await;
        // What publishing it made due (a start that waited for its reserve, decided).
        self.keeper_due().await;
        for id in std::mem::take(&mut self.dirty) {
            self.send_frames(&id, None).await;
        }
    }

    /// A message on link `id` this runner couldn't read: said to the other end (`Unread`: a runner
    /// from before, which can't read that either, ends the link as on any garbage), and the link
    /// ends; the server hears of it, naming the runner that sent it, when it takes word of it.
    async fn unread_on(&mut self, id: &str, role: Role, e: &crate::proto::Unreadable) {
        let of = match role {
            Role::Asker => "Say",
            Role::Doer => "Ask",
        };
        let (what, code, why) = (e.what(), e.code(), e.why(of));
        let from = self.links.get(id).map(|l| l.peer.clone()).unwrap_or_default();
        tracing::warn!(peer = %from, link = id, %what, code = code.name(), %why, "a reach message couldn't be read: the link ends");
        let said = match role {
            Role::Asker => self.say_on(id, &Ask::Unread { what: what.clone(), code, why: why.clone() }).await,
            Role::Doer => self.say_on(id, &Say::Unread { what: what.clone(), code, why: why.clone() }).await,
        };
        if self.server_unread {
            self.send_out(AgentMsg::LinkUnread { from, link: id.to_owned(), what: what.clone(), code, why: why.clone() }).await;
        }
        if said {
            self.drop_link(id, &format!("{of} {what} couldn't be read ({}): {why}", code.name()), true).await;
        }
    }

    async fn drop_link(&mut self, id: &str, why: &str, tell: bool) {
        if tell && self.links.contains_key(id) {
            if let Some(l) = self.links.get_mut(id) {
                l.tls.close();
            }
            self.send_frames(id, Some(why.to_owned())).await;
        }
        let Some(l) = self.links.remove(id) else { return };
        // Nothing owed on it comes now (LB03): its peer's round trip stays for the next link.
        let _ = self.detect.dropped(&l.peer, why);
        crate::runner::custody::reach_closed(id);
        tracing::debug!(peer = %l.peer, link = id, role = ?l.role, why, "reach link closed");
        match l.role {
            Role::Asker => {
                if let Some(p) = self.peers.get_mut(&l.peer)
                    && p.link.as_deref() == Some(id)
                {
                    p.link = None;
                    let backoff = match p.state {
                        PeerState::Retry { backoff, .. } => (backoff * 2).min(Duration::from_secs(5)),
                        _ => Duration::from_millis(200),
                    };
                    p.state = PeerState::Retry { at: Instant::now() + crate::sup::jitter(backoff), backoff };
                    p.error = Some(why.to_owned());
                    // Asks for a run never sent wait for the next link; acks and pings do not matter.
                    p.queue.retain(|a| matches!(a, Ask::Run(_) | Ask::RunWith { .. } | Ask::Stdin { .. } | Ask::StdinEnd { .. } | Ask::Signal { .. } | Ask::Place { .. }));
                    for w in p.waiters.drain(..) {
                        let _ = w.send(Err(anyhow::anyhow!("{why}")));
                    }
                    // A sync can't know which of its pieces arrived: its driver starts it over (it
                    // sends only what still differs).
                    for (key, s) in p.syncs.drain() {
                        let _ = s.try_send(SyncSay::Failed { key, error: format!("interrupted: {why}") });
                    }
                    for (id, s) in p.adopts.drain() {
                        let _ = s.try_send(Say::Adopted { id, error: Some(format!("interrupted: {why}")) });
                    }
                    for (_, (reply, _room)) in p.harness_sends.drain() {
                        let _ = reply.send(Err(anyhow::anyhow!("reach link closed: {why}")));
                    }
                }
            }
            Role::Doer => {
                if let Some(s) = l.session.as_ref().and_then(|s| self.served.get_mut(&(l.peer.clone(), s.clone())))
                    && s.link.as_deref() == Some(id)
                {
                    s.link = None;
                    s.detached = Some(Instant::now());
                }
            }
        }
        // Placement waits for what the link held (docs/needs.md E5): the runs this node owns on
        // that runner, or that owner's runs here, until it's back or gone.
        let now = crate::util::now_ms();
        let outs = match l.role {
            Role::Asker => self.place.runner_link(&l.peer, false, now),
            Role::Doer => self.place.owner_away(&l.peer, now),
        };
        self.place_later.extend(outs);
    }

    async fn on_frame(&mut self, from: String, link: String, open: bool, data: Vec<u8>, close: Option<String>) {
        if open && !self.links.contains_key(&link) {
            if !self.cfg.accept {
                let msg = AgentMsg::Reach { to: from.clone(), link, open: false, data: Vec::new(), close: Some(format!("{} does not accept commands from other runners", self.cfg.name)) };
                self.send_out(msg).await;
                return;
            }
            if self.fresh_directory().is_none() && self.pins.get(&from).is_none() {
                self.waiting.push((Instant::now(), Waiting::Accept { from, link, frames: vec![data] }));
                self.fetch_directory().await;
                return;
            }
            self.accept(from, link, vec![data]).await;
            return;
        }
        // More frames of a link still waiting for the directory.
        if let Some((_, Waiting::Accept { frames, .. })) = self.waiting.iter_mut().find(|(_, w)| matches!(w, Waiting::Accept { link: l, .. } if *l == link)) {
            frames.push(data);
            return;
        }
        let Some(l) = self.links.get_mut(&link) else {
            if close.is_none() {
                let msg = AgentMsg::Reach { to: from, link, open: false, data: Vec::new(), close: Some("no such link".into()) };
                self.send_out(msg).await;
            }
            return;
        };
        if l.peer != from {
            return;
        }
        l.last_rx = Instant::now();
        let mut plain = Vec::new();
        let was_ready = l.tls.ready();
        let role = l.role;
        if let Err(e) = l.tls.receive(&data, &mut plain) {
            let why = format!("{e:#}");
            tracing::warn!(peer = %from, link = %link, error = %why, "reach link failed");
            self.send_frames(&link, None).await;
            self.drop_link(&link, &why, true).await;
            // A handshake that failed (a key that isn't the expected one) won't do better on retry.
            if !was_ready && role == Role::Asker {
                self.fail_peer(&from, &format!("{from}'s reach link was refused: {why}")).await;
            }
            return;
        }
        l.de.push(&plain);
        let ready = l.tls.ready();
        let closed = l.tls.closed();
        // The handshake proved the key: pin it the first time.
        if ready && !l.pinned {
            l.pinned = true;
            let (peer, fp) = (l.peer.clone(), l.fingerprint.clone());
            if matches!(l.role,Role::Doer){self.starts.linked(&peer);}
            if let Trust::First = self.pins.check(&peer, &fp) {
                tracing::info!(runner = %peer, fingerprint = %e2e::short(&fp), "pinned a runner's reach key");
            }
        }
        // Whatever the handshake left to say (its Finished, the held first message) goes with the
        // batch.
        self.mark(&link);
        loop {
            let Some(l) = self.links.get_mut(&link) else { return };
            let role = l.role;
            let next = match role {
                Role::Asker => l.de.read::<Say>(wire::SAY_VARIANTS).map(|m| m.map(Msg::Say)),
                Role::Doer => l.de.read::<Ask>(wire::ASK_VARIANTS).map(|m| m.map(Msg::Ask)),
            };
            match next {
                Ok(Some(Msg::Say(s))) => self.on_say(&link, s).await,
                Ok(Some(Msg::Ask(a))) => self.on_ask(&link, a).await,
                Ok(None) => break,
                Err(e) => {
                    self.unread_on(&link, role, &e).await;
                    return;
                }
            }
        }
        if closed || close.is_some() {
            // Closed by the relay with no word of the other runner's own: its connection ended,
            // the transport's own verdict on data gone unanswered (QUIC's probe and idle timeouts,
            // RFC 9002 §6.2, RFC 9000 §10.1). A suspicion of it (LB03); a close it said itself isn't.
            let lost = close.is_some() && !closed;
            let peer = self.links.get(&link).map(|l| l.peer.clone());
            self.drop_link(&link, close.as_deref().unwrap_or("closed by the other runner"), false).await;
            if lost
                && self.server
                && let Some(peer) = peer
            {
                let why = close.unwrap_or_default();
                let outs = self.place.suspect(&peer, &why, crate::util::now_ms());
                self.place_later.extend(outs);
            }
        }
    }

    // ------------------------------------------------------------------ asking

    async fn ensure_link(&mut self, name: &str) {
        let Some(p) = self.peers.get_mut(name) else { return };
        p.last_used = Instant::now();
        match p.state {
            PeerState::Ready | PeerState::Connecting | PeerState::Resolving => return,
            PeerState::Retry { at, .. } if Instant::now() < at => return,
            _ => {}
        }
        if !self.server {
            self.fail_peer(name, "not connected to the kiln server; waiting for it").await;
            return;
        }
        if self.pins.get(name).is_none() && self.fresh_directory().is_none_or(|d| !d.iter().any(|r| r.name == name)) {
            if let Some(p) = self.peers.get_mut(name) {
                p.state = PeerState::Resolving;
            }
            self.waiting.push((Instant::now(), Waiting::Peer(name.to_owned())));
            self.fetch_directory().await;
            return;
        }
        self.connect_resolved(name).await;
    }

    async fn connect_resolved(&mut self, name: &str) {
        let fp = match self.expected(name) {
            Ok(f) => f,
            Err(why) => {
                self.fail_peer(name, &why).await;
                return;
            }
        };
        let tls = match Tls::client(&self.identity, &fp) {
            Ok(t) => t,
            Err(e) => {
                self.fail_peer(name, &format!("{e:#}")).await;
                return;
            }
        };
        // At the version both speak: the lower of this runner's and what the directory, or the
        // other's refusal of a later one, says it speaks.
        let listed = self.directory.as_ref().and_then(|(_, d)| d.iter().find(|r| r.name == name)).and_then(|r| r.reach_version);
        let Some(p) = self.peers.get_mut(name) else { return };
        let version = [Some(self.cfg.version), listed, p.speaks].into_iter().flatten().min().unwrap_or(wire::MIN_VERSION).max(wire::MIN_VERSION);
        let id = crate::util::new_id();
        let resume: Vec<Resume> = p.follows.iter().map(|(id, f)| Resume { id: *id, from: f.got }).collect();
        let hello = Ask::Hello { version, session: p.session.clone(), resume };
        p.link = Some(id.clone());
        p.state = PeerState::Connecting;
        let now = Instant::now();
        let link = Link { peer: name.to_owned(), role: Role::Asker, tls, de: Deframer::default(), fingerprint: fp, opened: now, last_rx: now, sent_any: false, pinned: false, session: None, version, welcomed: false, custody: 0 };
        self.links.insert(id.clone(), link);
        // Hello rides along: held until the handshake is done, then sent encrypted.
        self.say_on(&id, &hello).await;
    }

    /// Nothing can be done with `name` for now: everyone waiting on it hears why. Runs keep their
    /// place (they resume when a link comes back); a peer that never got a link fails its runs.
    async fn fail_peer(&mut self, name: &str, why: &str) {
        let Some(p) = self.peers.get_mut(name) else { return };
        p.error = Some(why.to_owned());
        let backoff = match p.state {
            PeerState::Retry { backoff, .. } => (backoff * 2).min(Duration::from_secs(5)),
            _ => Duration::from_secs(1),
        };
        p.state = PeerState::Retry { at: Instant::now() + backoff, backoff };
        for w in p.waiters.drain(..) {
            let _ = w.send(Err(anyhow::anyhow!("{why}")));
        }
        // Runs that never started there can't resume: they end here, with why.
        let never: Vec<u64> = p.queue.iter().filter_map(|a| if let Ask::Run(s) | Ask::RunWith { spec: s, .. } = a { Some(s.id) } else { None }).collect();
        if p.host.is_none() || !never.is_empty() {
            p.queue.retain(|a| !matches!(a, Ask::Run(_) | Ask::RunWith { .. }));
            for id in never {
                if let Some(f) = p.follows.remove(&id) {
                    if let Some(evidence)=&f.evidence{let _=evidence.try_send(false);}
                    let _ = f.says.send(Say::Exit { id, code: None, signal: None, error: Some(why.to_owned()), end: f.got, lost: 0 }).await;
                }
            }
            for (key, s) in p.syncs.drain() {
                let _ = s.send(SyncSay::Failed { key, error: why.to_owned() }).await;
            }
            // Said as a link lost: nothing there said no.
            for (id, s) in p.adopts.drain() {
                let _ = s.send(Say::Adopted { id, error: Some(format!("interrupted: {why}")) }).await;
            }
            for (_, (reply, _room)) in p.harness_sends.drain() {
                let _ = reply.send(Err(anyhow::anyhow!("{why}")));
            }
        }
        for item in p.parked_harness.drain(..) {
            let _ = item.reply.send(Err(anyhow::anyhow!("{why}")));
        }
    }

    async fn send_harness_on_link(&mut self, peer: &str, link: &str, item: ParkedHarnessSend) {
        if item.reply.is_canceled() {
            return;
        }
        let Some(p) = self.peers.get_mut(peer) else {
            let _ = item.reply.send(Err(anyhow::anyhow!("relay is unavailable")));
            return;
        };
        let id = p.next_id;
        p.next_id = id.wrapping_add(1);
        p.harness_sends.insert(id, (item.reply, item.room));
        if !self.say_on(link, &Ask::HarnessSend { id, session: item.session, epoch: item.epoch, json: item.json }).await
            && let Some((tx, _room)) = self.peers.get_mut(peer).and_then(|p| p.harness_sends.remove(&id))
        {
            let _ = tx.send(Err(anyhow::anyhow!("relay write was not confirmed")));
        }
    }

    async fn flush_parked_harness(&mut self, name: &str) {
        let now = Instant::now();
        let (link, parked) = match self.peers.get_mut(name) {
            Some(p) if p.state == PeerState::Ready => match p.link.clone() {
                Some(link) => (link, std::mem::take(&mut p.parked_harness)),
                None => return,
            },
            _ => return,
        };
        for item in parked {
            if item.reply.is_canceled() {
                continue;
            }
            if now >= item.deadline {
                let _ = item.reply.send(Err(anyhow::anyhow!("relay dial timed out")));
                continue;
            }
            self.send_harness_on_link(name, &link, item).await;
        }
    }

    async fn flush_queue(&mut self, name: &str) {
        loop {
            let Some(p) = self.peers.get_mut(name) else { return };
            if p.state != PeerState::Ready {
                return;
            }
            let (Some(link), Some(a)) = (p.link.clone(), p.queue.pop_front()) else { return };
            // A link below CUSTODY carries no custody frames: a runner from before would end it. A
            // run's go just ahead of it, so a run asked again on a new link has them too.
            let carries = self.links.get(&link).is_some_and(|l| l.version >= wire::CUSTODY);
            if matches!(a, Ask::Custody { .. }) && !carries {
                continue;
            }
            let frames = match &a {
                Ask::Run(spec) | Ask::RunWith { spec, .. } if carries => p.follows.get(&spec.id).map(|f| f.frames.clone()).unwrap_or_default(),
                _ => Vec::new(),
            };
            for json in frames {
                self.say_on(&link, &Ask::Custody { json }).await;
            }
            if !self.say_on(&link, &a).await {
                if let Some(p) = self.peers.get_mut(name) {
                    p.queue.push_front(a);
                }
                return;
            }
            // One deadline for the answer it owes at once, if it owes one (LB03).
            if let Some(k) = owed_key(&a) {
                self.detect.owe(name, &k, crate::util::now_ms());
            }
        }
    }

    async fn send_or_queue(&mut self, name: &str, a: Ask) {
        let Some(p) = self.peers.get_mut(name) else { return };
        p.last_used = Instant::now();
        p.queue.push_back(a);
        if p.state == PeerState::Ready {
            self.flush_queue(name).await;
        } else {
            self.ensure_link(name).await;
        }
    }

    async fn on_say(&mut self, link: &str, s: Say) {
        if self.cfg.sessions_only && !matches!(s, Say::Welcome { .. } | Say::Refused { .. } | Say::Features { .. } | Say::Unread { .. } | Say::Pong { .. } | Say::HarnessSaid { .. } | Say::ConvoRaft { .. }) {
            self.drop_link(link, "unexpected reply on a session-only fleet link", true).await;
            return;
        }
        let Some(name) = self.links.get(link).map(|l| l.peer.clone()) else { return };
        // An answer owed: its round trip measured, its deadline met (LB03).
        let now = crate::util::now_ms();
        if let Some(ms) = answer_keys(&s).into_iter().find_map(|k| self.detect.answered(&name, &k, now)) {
            self.link_rtt(&name, ms);
        }
        match s {
            Say::Welcome { version, host, resumed, lost } => {
                let asked = self.links.get(link).map_or(wire::VERSION, |l| l.version);
                if version != asked {
                    self.drop_link(link, &format!("{name} answered at reach version {version}, not the {asked} this runner asked at"), true).await;
                    return;
                }
                if let Some(l) = self.links.get_mut(link) {
                    l.welcomed = true;
                }
                let Some(p) = self.peers.get_mut(&name) else { return };
                p.state = PeerState::Ready;
                p.host = Some(host.clone());
                p.error = None;
                for w in p.waiters.drain(..) {
                    let _ = w.send(Ok(host.clone()));
                }
                tracing::debug!(peer = %name, resumed = resumed.len(), lost = lost.len(), "reach link ready");
                // A runner whose announce lists `link-features` is told this one's, and answers
                // with its own (docs/wire.md, "Named features"); one from before is never sent a
                // link variant it doesn't know.
                p.features.clear();
                let negotiates = self.directory.as_ref().and_then(|(_, d)| d.iter().find(|r| r.name == name)).is_some_and(|r| crate::proto::feature::speaks(&r.features, crate::proto::feature::LINK_FEATURES));
                for id in lost {
                    if let Some(f) = p.follows.remove(&id) {
                        if let Some(evidence)=&f.evidence{let _=evidence.try_send(false);}
                        let _ = f.says.send(Say::Exit { id, code: None, signal: None, error: Some(format!("{name} no longer has this run (its runner restarted)")), end: f.got, lost: 0 }).await;
                    }
                }
                if negotiates && self.say_on(link, &Ask::Features { names: self.cfg.link_features(self.quic.as_ref().is_some_and(|q| q.has_liveness())) }).await {
                    self.detect.owe(&name, "features", crate::util::now_ms());
                }
                let outs = self.place.runner_link(&name, true, crate::util::now_ms());
                self.flush_queue(&name).await;
                self.flush_parked_harness(&name).await;
                self.place_do(outs).await;
            }
            Say::Refused { reason } => {
                // A runner from before speaks only an older version, and refuses a Hello at a later
                // one: asked again at its own, on a new link at once (only Hello went on this one).
                let (asked, welcomed) = self.links.get(link).map_or((wire::MIN_VERSION, true), |l| (l.version, l.welcomed));
                if !welcomed && asked > wire::MIN_VERSION {
                    let speaks = spoken(&reason).filter(|v| (wire::MIN_VERSION..asked).contains(v)).unwrap_or(wire::MIN_VERSION);
                    tracing::info!(peer = %name, asked, speaks, "a runner speaks an older reach version: linking again at its own");
                    if let Some(l) = self.links.get_mut(link) {
                        l.tls.close();
                    }
                    self.send_frames(link, Some(reason.clone())).await;
                    self.links.remove(link);
                    crate::runner::custody::reach_closed(link);
                    if let Some(p) = self.peers.get_mut(&name) {
                        p.speaks = Some(speaks);
                        p.link = None;
                        p.state = PeerState::Idle;
                    }
                    self.connect_resolved(&name).await;
                    return;
                }
                self.fail_peer(&name, &reason).await;
                self.drop_link(link, &reason, true).await;
            }
            Say::Custody { json } => {
                if !self.custody_on(link).await {
                    return;
                }
                let Some(p) = self.peers.get_mut(&name) else { return };
                p.custody += 1;
                match super::custody::frame_of(&json) {
                    Some((kind, _, key)) if kind == "workspace" => {
                        p.receipts.insert(key, json);
                    }
                    Some((_, _, id)) => {
                        if let Some(f) = id.parse::<u64>().ok().and_then(|id| p.follows.get(&id)) {
                            let _ = f.says.send(Say::Custody { json }).await;
                        }
                    }
                    None => tracing::debug!(peer = %name, "an unreadable custody frame"),
                }
            }
            Say::Output { id, offset, stream, data } => {
                let Some(p) = self.peers.get_mut(&name) else { return };
                let Some(f) = p.follows.get_mut(&id) else { return };
                let end = offset + data.len() as u64;
                if end <= f.got {
                    return;
                }
                let lost = offset.saturating_sub(f.got);
                // A replay that overlaps what arrived: only the new part.
                let start = offset.max(f.got);
                let data = data.get(usize::try_from(start - offset).unwrap_or(0)..).map(<[u8]>::to_vec).unwrap_or_default();
                f.got = end;
                {
                    use sha2::Digest as _;
                    f.out.update(&data);
                }
                // A detached run followed on alone: taken and let go, to what follows it for its
                // agent if anything does (`super::told`; its channel never waits).
                {
                    let says = f.says.clone();
                    if lost > 0 {
                        let note = format!("\n[kiln reach: {lost} bytes of output were dropped]\n").into_bytes();
                        let _ = says.send(Say::Output { id, offset: start, stream: Stream::Err, data: note }).await;
                    }
                    let _ = says.send(Say::Output { id, offset: start, stream, data }).await;
                }
                self.say_on(link, &Ask::Ack { id, upto: end }).await;
            }
            Say::Exit { id, code, signal, error, end, lost } => {
                let Some(p) = self.peers.get_mut(&name) else { return };
                let Some(f) = p.follows.get_mut(&id) else { return };
                // On one link output always comes before the exit; a shortfall is output lost.
                let lost = lost + end.saturating_sub(f.got);
                f.exited = true;
                // What arrived of its output, by its SHA-256, for its follower's receipt of it
                // (docs/ci.md W27-R08): said just before its exit, on this side only.
                let got = {
                    use sha2::Digest as _;
                    hex::encode(std::mem::take(&mut f.out).finalize())
                };
                let _ = f.says.send(Say::Custody { json: json!({ "output_got": id, "sha256": got }).to_string() }).await;
                // The peer's own terminal response: its exit is observed, not synthesized.
                if let Some(evidence) = &f.evidence {
                    let _ = evidence.try_send(true);
                }
                let _ = f.says.send(Say::Exit { id, code, signal, error, end, lost }).await;
                p.follows.remove(&id);
                self.say_on(link, &Ask::Forget { id }).await;
            }
            Say::Started { id, pid, cwd } => {
                if let Some(f) = self.peers.get(&name).and_then(|p| p.follows.get(&id)) {
                    let _ = f.says.send(Say::Started { id, pid, cwd }).await;
                }
            }
            Say::Sync(s) => {
                let key = match &s {
                    SyncSay::Need { key, .. } | SyncSay::Got { key, .. } | SyncSay::Done { key, .. } | SyncSay::Failed { key, .. } => key.clone(),
                };
                let done = matches!(s, SyncSay::Done { .. } | SyncSay::Failed { .. });
                if let Some(p) = self.peers.get_mut(&name) {
                    if let Some(tx) = p.syncs.get(&key) {
                        let _ = tx.send(s).await;
                    }
                    if done {
                        p.syncs.remove(&key);
                    }
                }
            }
            Say::AdoptGot { id, .. } | Say::Adopted { id, .. } | Say::ObjectData { id, .. } | Say::ObjectMissing { id } => {
                let done = matches!(s, Say::Adopted { .. } | Say::ObjectData { last: true, .. } | Say::ObjectMissing { .. });
                if let Some(p) = self.peers.get_mut(&name) {
                    if let Some(tx) = p.adopts.get(&id) {
                        let _ = tx.send(s).await;
                    }
                    if done {
                        p.adopts.remove(&id);
                    }
                }
            }
            // Its round trip, through the relay: the relay's own time, its legs taken out (LB08).
            Say::Pong { at } => self.topo.pinged(&name, u64::try_from(crate::util::now_ms().saturating_sub(at)).unwrap_or(0)),
            // The features it speaks on this link (docs/wire.md, "Named features").
            Say::Features { names } => {
                if let Some(p) = self.peers.get_mut(&name) {
                    tracing::debug!(peer = %name, ?names, "the other runner speaks these link features");
                    p.features = names;
                }
            }
            // Placement's word from a runner this node probed (docs/needs.md E5): this build sends
            // no probe on a link yet, so none comes, and one that does is noted.
            Say::Place { json } => {
                let outs = self.place.heard(&name, &json, crate::util::now_ms());
                self.place_do(outs).await;
            }
            // What a run asked with what this runner knew of it used, just before its Exit.
            Say::Used { id, used } => {
                if let Some(f) = self.peers.get(&name).and_then(|p| p.follows.get(&id)) {
                    let _ = f.says.send(Say::Used { id, used }).await;
                }
            }
            // The other end couldn't read a message of this one's: it ends the link.
            Say::Unread { what, code, why } => {
                tracing::warn!(peer = %name, link, %what, code = code.name(), %why, "the other runner couldn't read a message of this one's on a reach link");
                self.drop_link(link, &format!("{name} couldn't read {what} ({}): {why}", code.name()), false).await;
            }
            // Reply to a relayed P2P harness message forward (`proto::feature::P2P_MAIL`).
            Say::HarnessSaid { id, json } => {
                if let Some((tx, _room)) = self.peers.get_mut(&name).and_then(|p| p.harness_sends.remove(&id)) {
                    let reply = serde_json::from_str::<wire::P2pSendReply>(&json).unwrap_or_else(|e| wire::P2pSendReply::Error { why: format!("malformed reply: {e}") });
                    let _ = tx.send(Ok(reply));
                }
            }
            // Per-session conversation Raft message from `name` (`proto::feature::CONVO_RAFT`).
            // Always bind sender to the mTLS/pinned authenticated reach peer `name`, never the
            // untrusted `from` string inside `Say::ConvoRaft`.
            Say::ConvoRaft { session, bytes, .. } => {
                if let Some(tx) = &self.cfg.convo_raft
                    && let Some(room) = super::quic::ReadRoom::take(&self.relay_incoming, bytes.capacity().saturating_add(session.capacity()).saturating_add(std::mem::size_of::<super::quic::ConvoRaftIn>()))
                {
                    let _ = tx.try_send(super::quic::ConvoRaftIn { from: name.clone(), session, bytes, _room: Some(room) });
                }
            }
        }
    }

    /// A custody frame came on `link` (docs/ci.md W27-R08): counted, if the link runs at a version
    /// that carries them; else the link ends, as a runner from before ends one that says what it
    /// can't read. Whether it's taken.
    async fn custody_on(&mut self, link: &str) -> bool {
        let Some(version) = self.links.get(link).map(|l| l.version) else { return false };
        if version < wire::CUSTODY {
            self.drop_link(link, &format!("a custody frame on a link at reach version {version}"), true).await;
            return false;
        }
        if let Some(l) = self.links.get_mut(link) {
            l.custody += 1;
        }
        true
    }

    /// The version the link up to session `key`'s asker runs at, while one is up.
    fn served_version(&self, key: &(String, String)) -> Option<u32> {
        let link = self.served.get(key)?.link.as_ref()?;
        self.links.get(link).map(|l| l.version)
    }

    // ------------------------------------------------------------------ doing

    async fn accept(&mut self, from: String, link: String, frames: Vec<Vec<u8>>) {
        let refuse = |why: String| AgentMsg::Reach { to: from.clone(), link: link.clone(), open: false, data: Vec::new(), close: Some(why) };
        let fp = match self.expected(&from) {
            Ok(f) => f,
            Err(why) => {
                tracing::warn!(runner = %from, why = %why, "refused a reach link");
                self.send_out(refuse(why)).await;
                return;
            }
        };
        let tls = match Tls::server(&self.identity, &fp) {
            Ok(t) => t,
            Err(e) => {
                self.send_out(refuse(format!("{e:#}"))).await;
                return;
            }
        };
        let now = Instant::now();
        let l = Link { peer: from.clone(), role: Role::Doer, tls, de: Deframer::default(), fingerprint: fp, opened: now, last_rx: now, sent_any: true, pinned: false, session: None, version: wire::MIN_VERSION, welcomed: false, custody: 0 };
        self.links.insert(link.clone(), l);
        for data in frames {
            Box::pin(self.on_frame(from.clone(), link.clone(), false, data, None)).await;
        }
    }

    async fn on_ask(&mut self, link: &str, a: Ask) {
        if !self.cfg.accepts_word(&a) {
            self.drop_link(link, "this fleet endpoint accepts only session traffic", true).await;
            return;
        }
        let Some((peer, session)) = self.links.get(link).map(|l| (l.peer.clone(), l.session.clone())) else { return };
        if let Ask::Hello { version, session, resume } = a {
            // Any version from the oldest up to this runner's: the link runs at the asker's.
            if !(wire::MIN_VERSION..=self.cfg.version).contains(&version) {
                self.say_on(link, &Say::Refused { reason: format!("{} speaks reach version {}, not {version}", self.cfg.name, self.cfg.version) }).await;
                return;
            }
            let key = (peer.clone(), session.clone());
            if let Some(l) = self.links.get_mut(link) {
                l.session = Some(session.clone());
                l.version = version;
            }
            let s = self.served.entry(key.clone()).or_insert_with(|| Session { link: None, runs: HashMap::new(), syncs: HashMap::new(), adopting: HashMap::new(), detached: None, features: Vec::new(), custody: HashMap::new(), trees: HashMap::new(), frames: 0 });
            let old = s.link.replace(link.to_owned());
            s.detached = None;
            let mut resumed = Vec::new();
            let mut lost = Vec::new();
            for r in &resume {
                match s.runs.get_mut(&r.id) {
                    Some(run) => {
                        // Everything up to `from` arrived; the rest is sent again.
                        while run.buf.front().is_some_and(|(o, _, d)| o + d.len() as u64 <= r.from) {
                            if let Some((_, _, d)) = run.buf.pop_front() {
                                run.held.fetch_sub(d.len() as u64, Ordering::Relaxed);
                            }
                        }
                        run.room.notify();
                        run.acked = r.from.max(run.acked);
                        run.sent = run.acked;
                        run.exit_sent = false;
                        run.taken = Instant::now();
                        resumed.push(r.id);
                    }
                    None => lost.push(r.id),
                }
            }
            if let Some(old) = old.filter(|o| o != link) {
                self.drop_link(&old, "replaced by a new link", true).await;
            }
            self.say_on(link, &Say::Welcome { version, host: self.host.clone(), resumed: resumed.clone(), lost }).await;
            for id in resumed {
                self.pump(&key, id).await;
            }
            return;
        }
        let Some(session) = session else {
            self.drop_link(link, "Hello first", true).await;
            return;
        };
        let key = (peer, session);
        match a {
            Ask::Hello { .. } => {}
            Ask::Run(spec) => self.start_run(&key, *spec).await,
            Ask::RunWith { spec, with } => self.start_run_with(&key, *spec, &with).await,
            Ask::Stdin { id, data } => {
                if let Some(tx) = self.served.get(&key).and_then(|s| s.runs.get(&id)).and_then(|r| r.stdin.clone())
                    && !data.is_empty()
                {
                    let _ = tx.send(data).await;
                }
            }
            Ask::StdinEnd { id } => {
                if let Some(r) = self.served.get_mut(&key).and_then(|s| s.runs.get_mut(&id))
                    && let Some(tx) = r.stdin.take()
                {
                    let _ = tx.send(Vec::new()).await;
                }
            }
            Ask::Ack { id, upto } => {
                if let Some(r) = self.served.get_mut(&key).and_then(|s| s.runs.get_mut(&id)) {
                    if upto.min(r.next) > r.acked {
                        r.taken = Instant::now();
                    }
                    r.acked = r.acked.max(upto.min(r.next));
                    while r.buf.front().is_some_and(|(o, _, d)| o + d.len() as u64 <= r.acked) {
                        if let Some((_, _, d)) = r.buf.pop_front() {
                            r.held.fetch_sub(d.len() as u64, Ordering::Relaxed);
                        }
                    }
                    r.room.notify();
                }
                self.pump(&key, id).await;
            }
            Ask::Signal { id, signal } => {
                if let Some(pid) = self.served.get(&key).and_then(|s| s.runs.get(&id)).and_then(|r| r.pid) {
                    serve::signal_group(pid, signal);
                }
            }
            Ask::Forget { id } => {
                if let Some(s) = self.served.get_mut(&key)
                    && s.runs.get(&id).is_some_and(|r| r.exit.is_some())
                {
                    s.runs.remove(&id);
                }
            }
            Ask::Sync(sa) => self.on_sync_ask(&key, sa).await,
            Ask::Adopt { id, offset, data, last } => self.on_adopt(&key, id, offset, data, last).await,
            Ask::Ping { at } => {
                self.say_on(link, &Say::Pong { at }).await;
            }
            Ask::Object { id, repo, digest, offset } => {
                let store = self.cfg.objects.clone().or_else(|| crate::runner::work::service::running().map(|s| Arc::clone(s.store())));
                let (r, d) = (repo.clone(), digest.clone());
                let window = crate::rt::blocking(move || object_window(store.as_deref(), &r, &d, offset)).await;
                match window {
                    Ok(Ok(Some(mut pieces))) => {
                        // This runner's hand-on of the object to the peer that asked, signed as its
                        // first window goes (docs/ci.md W27-R08): who the peer is, kiln says, asked
                        // apart from this loop.
                        if offset == 0 {
                            let to = key.0.clone();
                            crate::rt::spawn(async move {
                                if let Some(uri) = crate::runner::work::peers::custodian_of(&to).await {
                                    crate::runner::custody::peer_object_handed(&uri, &repo, &digest);
                                }
                            });
                            // A test build's `peer_object_changed`: a byte changed after the hand-on.
                            if crate::runner::chaos::get().is_some_and(|c| c.peer_object_changed)
                                && let Some(b) = pieces.first_mut().and_then(|(_, data, _)| data.first_mut())
                            {
                                *b ^= 0x01;
                            }
                        }
                        for (offset, data, last) in pieces {
                            self.say_on(link, &Say::ObjectData { id, offset, data, last }).await;
                        }
                    }
                    _ => {
                        self.say_on(link, &Say::ObjectMissing { id }).await;
                    }
                }
            }
            // The features its asker speaks on links: kept for this session, and this runner's
            // said back (docs/wire.md, "Named features").
            Ask::Features { names } => {
                if let Some(s) = self.served.get_mut(&key) {
                    s.features = names;
                }
                self.say_on(link, &Say::Features { names: self.cfg.link_features(self.quic.as_ref().is_some_and(|q| q.has_liveness())) }).await;
            }
            // An owner's word to this runner's admission (docs/needs.md E5): only from an asker
            // that said `place` on this link, as only it is answered.
            Ask::Place { json } => {
                use crate::proto::feature::{PLACE, PLACE_TOKENS, speaks};
                if let Some(tokens) = self.served.get(&key).filter(|s| speaks(&s.features, PLACE)).map(|s| speaks(&s.features, PLACE_TOKENS)) {
                    // Room tokens (docs/lb.md "Room tokens"; LB08): an owner is told what it holds
                    // here only if its link named them, read off the link each word comes on.
                    self.place.tokens_with(&key.0, tokens);
                    let outs = self.place.told(&key.0, &json, crate::util::now_ms());
                    self.place_do(outs).await;
                } else {
                    tracing::debug!(peer = %key.0, link, "a placement word from an asker that didn't say it places");
                }
            }
            // What the asker hands on ahead of a sync's commit or a run (docs/ci.md W27-R08), kept
            // for it.
            Ask::Custody { json } => {
                if !self.custody_on(link).await {
                    return;
                }
                let Some(s) = self.served.get_mut(&key) else { return };
                s.frames += 1;
                match super::custody::frame_of(&json) {
                    Some((kind, v, of)) if kind == "workspace" || kind == "run" => {
                        s.custody.insert(format!("{kind} {of}"), v);
                    }
                    _ => tracing::debug!(peer = %key.0, "an unreadable custody frame"),
                }
            }
            // The asker couldn't read a message of this one's: it ends the link.
            Ask::Unread { what, code, why } => {
                tracing::warn!(peer = %key.0, link, %what, code = code.name(), %why, "the other runner couldn't read a message of this one's on a reach link");
                self.drop_link(link, &format!("{} couldn't read {what} ({}): {why}", key.0, code.name()), false).await;
            }
            // Relayed P2P routed harness message (`proto::feature::P2P_MAIL`).
            Ask::HarnessSend { id, session, epoch, json } => {
                if let Some(tx) = self.cfg.harness_send.clone() {
                    let (rtx, rrx) = oneshot::channel();
                    let from = key.0.clone();
                    let retained = json.capacity().saturating_add(session.capacity()).saturating_add(from.capacity()).saturating_add(std::mem::size_of::<super::quic::HarnessSendAsk>());
                    if let Some(room) = super::quic::ReadRoom::take(&self.relay_incoming, retained)
                        && tx.try_send(super::quic::HarnessSendAsk { from, session, epoch, json, reply: rtx, _room: Some(room) }).is_ok()
                    {
                        let (node_tx, key) = (self.tx.clone(), key);
                        crate::rt::spawn(async move {
                            let reply = match crate::rt::timeout(super::quic::REQUEST_WAIT, rrx).await {
                                Ok(Ok(reply)) => reply,
                                Ok(Err(_)) => wire::P2pSendReply::Error { why: "target runner dropped send".into() },
                                Err(_) => wire::P2pSendReply::Error { why: "target receipt timed out; retry with the same message id".into() },
                            };
                            let _ = node_tx.send(In::HarnessSaid { key, id, reply }).await;
                        });
                    } else {
                        let json = serde_json::to_string(&wire::P2pSendReply::Error { why: "target runner send queue full".into() }).unwrap_or_default();
                        self.say_on(link, &Say::HarnessSaid { id, json }).await;
                    }
                } else {
                    let json = serde_json::to_string(&wire::P2pSendReply::NoSession).unwrap_or_default();
                    self.say_on(link, &Say::HarnessSaid { id, json }).await;
                }
            }
            // Per-session conversation Raft message (`proto::feature::CONVO_RAFT`).
            // Always bind sender to the mTLS/pinned authenticated reach peer `key.0`, never the
            // untrusted `from` string inside `Ask::ConvoRaft`.
            Ask::ConvoRaft { session, bytes, .. } => {
                if let Some(tx) = &self.cfg.convo_raft
                    && let Some(room) = super::quic::ReadRoom::take(&self.relay_incoming, bytes.capacity().saturating_add(session.capacity()).saturating_add(std::mem::size_of::<super::quic::ConvoRaftIn>()))
                {
                    let _ = tx.try_send(super::quic::ConvoRaftIn { from: key.0, session, bytes, _room: Some(room) });
                }
            }
        }
    }

    async fn start_run(&mut self, key: &(String, String), spec: RunSpec) {
        let id = spec.id;
        let version = self.served_version(key).unwrap_or(wire::MIN_VERSION);
        // What placement changed is kept first: a placed run's record before its process (LB03).
        let kept = self.place_commit().await;
        let Some(s) = self.served.get_mut(key) else { return };
        if s.runs.contains_key(&id) {
            return;
        }
        // A placed run starts only on its admission's word, and never twice (docs/needs.md E5);
        // one its asker didn't place starts as before.
        match self.place.spec(&key.0, id) {
            super::place::Spec::Refuse(why) => {
                self.refuse_run(key, id, why).await;
                return;
            }
            // Its start waits for its reserve's answer from this machine's capacity keeper: held
            // until placement decides it (`Out::SpecReady`), neither started nor refused.
            super::place::Spec::Wait => {
                self.keeper.specs.insert((key.0.clone(), id), (key.clone(), spec, None));
                return;
            }
            // Its record kept before its process starts (LB03): one not kept never starts.
            super::place::Spec::Start { .. } if !kept => {
                let outs = self.place.ended(&key.0, id, false, crate::util::now_ms());
                self.place_do(outs).await;
                self.refuse_run(key, id, "its record here couldn't be kept on disk: it isn't started".to_owned()).await;
                return;
            }
            _ => {}
        }
        // Taken as its asker handed it on (docs/ci.md W27-R08): refused, and recorded, if it isn't
        // what came, or comes without its hand-on on a link that carries them.
        let known = spec.mirror.as_deref().map(|m| s.trees.get(m).cloned());
        let tree = known.clone().flatten().unwrap_or_default();
        let frame = s.custody.remove(&format!("run {id}"));
        // A copy no sync of this session committed (this process took over since): nothing here
        // can say what tree the run is of, so it's refused, to sync again.
        if version >= wire::CUSTODY && known.is_some_and(|t| t.is_none()) {
            let why = "its copy wasn't synced to this process: sync it again";
            super::custody::refused(&format!("run {id}"), &key.0, why);
            self.refuse_run(key, id, format!("refused: {why}")).await;
            return;
        }
        // Its receipt is kept with it and said again ahead of its exit (W27-R08): one said only
        // now is lost to a link that's down or drops before it arrives, and its asker then
        // refuses the run's output for want of it ("sent no receipt of it").
        let (took, receipt_frame) = if version >= wire::CUSTODY {
            match super::custody::take_run(&self.root, &key.0, &key.1, &spec, &tree, frame.as_ref()) {
                Ok((said, took)) => {
                    if let Some(link) = s.link.clone() {
                        self.say_on(&link, &Say::Custody { json: said.clone() }).await;
                    }
                    (took, Some(said))
                }
                Err(why) => {
                    super::custody::refused(&format!("run {id}"), &key.0, &why);
                    self.refuse_run(key, id, format!("refused: {why}")).await;
                    return;
                }
            }
        } else {
            (super::custody::run_from_before(&key.0, &key.1, &spec, &tree), None)
        };
        let Some(s) = self.served.get_mut(key) else { return };
        let mirror = match spec.mirror.as_deref() {
            Some(m) => match Mirror::root_for(&self.cfg.mirrors, &key.0, m) {
                Ok(r) => Some(r),
                Err(e) => {
                    self.refuse_run(key, id, format!("{e:#}")).await;
                    return;
                }
            },
            None => None,
        };
        let cwd = match serve::resolve_cwd(&spec, mirror.as_deref()) {
            Ok(c) => c,
            Err(e) => {
                self.refuse_run(key, id, format!("{e:#}")).await;
                return;
            }
        };
        let shell = spec.shell.as_deref().map(|name| {
            let safe: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') { c } else { '_' }).take(64).collect();
            self.cfg.dir.join("shells").join(&key.0).join(&key.1).join(safe)
        });
        let held = Arc::new(AtomicU64::new(0));
        let room = Arc::new(crate::rt::Changed::new());
        let (ev_tx, ev_rx) = crate::memory::queue::places::<serve::Event>(&crate::memory::owners::CHANNELS, 16);
        let extra = vec![("KILN_REACH_FROM".to_owned(), key.0.clone())];
        // A run in a copy holds it in use until the run's last event, noted as the agent's that
        // asked for it (docs/reach.md §5.1).
        let busy = spec.mirror.as_deref().map(|m| self.cfg.using.busy(&key.0, m, super::keeper::agent_of(&spec.env)));
        // Its kind of work as this runner keys it (sense's), for its asker's key (AUDIT L2).
        self.place.spec_ran_as(&key.0, id, crate::sense::run::command_key(&spec.command, &cwd));
        let stdin = serve::start(spec.clone(), cwd, shell, extra, ev_tx);
        // Forward the run's events into the node, waiting while its asker has too much unread.
        let (tx, k, h, r) = (self.tx.clone(), key.clone(), Arc::clone(&held), Arc::clone(&room));
        crate::rt::spawn(async move {
            let _busy = busy;
            while let Ok(ev) = ev_rx.recv().await {
                if let serve::Event::Output { data, .. } = &ev {
                    while h.load(Ordering::Relaxed) >= BUFFER {
                        let wait = r.listen();
                        if h.load(Ordering::Relaxed) < BUFFER {
                            break;
                        }
                        wait.await;
                    }
                    h.fetch_add(data.len() as u64, Ordering::Relaxed);
                }
                if tx.send(In::Ran { key: k.clone(), id, ev }).await.is_err() {
                    return;
                }
            }
        });
        let now = Instant::now();
        s.runs.insert(
            id,
            Served {
                pid: None,
                stdin: spec.stdin.then_some(stdin),
                buf: VecDeque::new(),
                next: 0,
                sent: 0,
                acked: 0,
                exit: None,
                exit_sent: false,
                linger: spec.linger_ms.map_or(LINGER, Duration::from_millis),
                deadline: spec.timeout_ms.map(|t| now + Duration::from_millis(t)),
                stopping: None,
                killed: false,
                timed_out: false,
                held,
                room,
                out: sha2::Sha256::default(),
                took,
                custody: version >= wire::CUSTODY,
                receipt_frame,
                out_frame: None,
                detached: spec.linger_ms == Some(wire::DETACHED),
                taken: now,
                dropped: 0,
                doing: None,
            },
        );
    }

    /// [`Node::start_run`] for an asker that sent what it knows of the run (`with`, JSON): what it
    /// used is told to the asker and kept under its key (docs/reach.md, "Sizes from history").
    async fn start_run_with(&mut self, key: &(String, String), spec: RunSpec, with: &str) {
        let id = spec.id;
        self.start_run(key, spec).await;
        // Held for its start's verdict: what its asker knew of it held with it.
        if let Some(held) = self.keeper.specs.get_mut(&(key.0.clone(), id)) {
            held.2 = Some(with.to_owned());
            return;
        }
        if let Some(r) = self.served.get_mut(key).and_then(|s| s.runs.get_mut(&id)).filter(|r| r.doing.is_none()) {
            r.doing = super::history::doing(with);
        }
    }

    /// Tell the server `json` (what a run here used), answered to no one.
    async fn tell_server(&mut self, json: String) {
        let (reply, _) = oneshot::channel();
        self.on_local(Local::Query { json, reply }).await;
    }

    async fn refuse_run(&mut self, key: &(String, String), id: u64, why: String) {
        // A placed run refused after its admission's word (its custody, its copy) ends here: its
        // room is free at once, and its owner told.
        let outs = self.place.ended(&key.0, id, false, crate::util::now_ms());
        self.place_do(outs).await;
        let link = self.served.get(key).and_then(|s| s.link.clone());
        if let Some(link) = link {
            self.say_on(&link, &Say::Exit { id, code: None, signal: None, error: Some(why), end: 0, lost: 0 }).await;
        }
    }

    async fn on_ran(&mut self, key: (String, String), id: u64, ev: serve::Event) {
        let Some(s) = self.served.get_mut(&key) else { return };
        let Some(r) = s.runs.get_mut(&id) else { return };
        let link = s.link.clone();
        match ev {
            serve::Event::Started { pid, born, cwd } => {
                r.pid = Some(pid);
                if let Some(link) = link {
                    self.say_on(&link, &Say::Started { id, pid, cwd }).await;
                }
                let outs = self.place.spawned_pid(&key.0, id, Some(pid), born, crate::util::now_ms());
                self.place_do(outs).await;
            }
            serve::Event::Output { stream, data } => {
                let off = r.next;
                r.next += data.len() as u64;
                {
                    use sha2::Digest as _;
                    r.out.update(&data);
                }
                r.buf.push_back((off, stream, data));
                self.pump(&key, id).await;
            }
            serve::Event::Exit { code, error, used } => {
                let error = if r.timed_out { Some(error.unwrap_or_else(|| "timed out".into())) } else { error };
                // Its room is free in the same input (docs/needs.md E5): `ok`, its process exited;
                // and how it ended, judged here as it ends (docs/lb.md "Good places").
                let how = super::place::how(code, error.as_deref(), r.timed_out);
                let outs = self.place.ended_as(&key.0, id, error.is_none(), how, crate::util::now_ms());
                let Some(r) = self.served.get_mut(&key).and_then(|s| s.runs.get_mut(&id)) else {
                    self.place_do(outs).await;
                    return;
                };
                r.exit = Some((code, error));
                r.stdin = None;
                let told = r.doing.as_mut().and_then(|d| d.ended(used.as_deref()));
                self.pump(&key, id).await;
                if let Some(json) = told {
                    self.tell_server(json).await;
                }
                self.place_do(outs).await;
            }
        }
    }

    /// Send what the run has within the window, then its exit once all output went.
    async fn pump(&mut self, key: &(String, String), id: u64) {
        let Some(link) = self.served.get(key).and_then(|s| s.link.clone()) else { return };
        loop {
            let Some(r) = self.served.get_mut(key).and_then(|s| s.runs.get_mut(&id)) else { return };
            if r.sent < r.next && r.sent.saturating_sub(r.acked) < wire::WINDOW {
                let sent = r.sent;
                let Some((off, stream, data)) = r.buf.iter().find(|(o, _, d)| o + d.len() as u64 > sent).map(|(o, s, d)| (*o, *s, d.clone())) else { return };
                let skip = usize::try_from(sent.saturating_sub(off)).unwrap_or(0);
                let piece = data.get(skip..).map(<[u8]>::to_vec).unwrap_or_default();
                r.sent = off + data.len() as u64;
                let msg = Say::Output { id, offset: off + skip as u64, stream, data: piece };
                if !self.say_on(&link, &msg).await {
                    return;
                }
                continue;
            }
            if r.sent >= r.next
                && !r.exit_sent
                && let Some((code, error)) = r.exit.clone()
            {
                r.exit_sent = true;
                let (end, lost, used) = (r.next, r.dropped, r.doing.as_ref().and_then(super::history::Doing::used));
                // Its output handed back ahead of its exit (docs/ci.md W27-R08), made once and said
                // again with an exit said again; to a runner from before, signed but never said.
                if r.custody || r.took.is_some() {
                    let frame = match &r.out_frame {
                        Some(f) => f.clone(),
                        None => {
                            use sha2::Digest as _;
                            let sha = hex::encode(std::mem::take(&mut r.out).finalize());
                            let f = super::custody::output_hand_on(r.took.as_ref(), id, &sha);
                            r.out_frame = Some(f.clone());
                            f
                        }
                    };
                    if r.custody {
                        if let Some(receipt) = r.receipt_frame.clone() {
                            self.say_on(&link, &Say::Custody { json: receipt }).await;
                        }
                        self.say_on(&link, &Say::Custody { json: frame }).await;
                    }
                }
                if let Some(used) = used {
                    self.say_on(&link, &Say::Used { id, used }).await;
                }
                self.say_on(&link, &Say::Exit { id, code, signal: None, error, end, lost }).await;
            }
            return;
        }
    }

    /// A piece of a hand-over: kept until the last, then given whole to whoever takes it over here.
    async fn on_adopt(&mut self, key: &(String, String), id: u64, offset: u64, data: Vec<u8>, last: bool) {
        let Some(s) = self.served.get_mut(key) else { return };
        let Some(link) = s.link.clone() else { return };
        if offset == 0 {
            s.adopting.remove(&id);
            let spool = self.cfg.adopt_policy.floor().and_then(|floor| crate::harness::moving::stream::Spool::create(&self.cfg.dir.join("transfers"), ADOPT_MAX as u64, floor));
            match spool {
                Ok(spool) => { s.adopting.insert(id, spool); },
                Err(_) => {
                    self.say_on(&link, &Say::Adopted { id, error: Some(format!("{NOT_TAKEN}transfer storage policy or volume authority is unavailable")) }).await;
                    return;
                }
            }
        }
        let refusal = match s.adopting.get_mut(&id) {
            None => Some(format!("{NOT_TAKEN}a hand-over that never began")),
            Some(buf) if buf.len() != offset => Some(format!("{NOT_TAKEN}a piece at {offset} where {} was due", buf.len())),
            Some(buf) => {
                let before = buf.len() >> 20;
                if buf.append(offset, &data, last).is_err() {
                    Some(format!("{NOT_TAKEN}the exact transfer piece could not be retained within its storage authority"))
                } else {
                let now = buf.len();
                if !last && now >> 20 > before {
                    self.say_on(&link, &Say::AdoptGot { id, bytes: now }).await;
                }
                None
                }
            }
        };
        if let Some(why) = refusal {
            if let Some(s) = self.served.get_mut(key) {
                s.adopting.remove(&id);
            }
            self.say_on(&link, &Say::Adopted { id, error: Some(why) }).await;
            return;
        }
        if !last {
            return;
        }
        let Some(data) = self.served.get_mut(key).and_then(|s| s.adopting.remove(&id)) else { return };
        let Some(adopt) = self.cfg.adopt.clone() else {
            self.say_on(&link, &Say::Adopted { id, error: Some(format!("{NOT_TAKEN}{} doesn't take over agent sessions", self.cfg.name)) }).await;
            return;
        };
        // Taking it over may take a while (a harness starting): off this task.
        let (reply, answer) = oneshot::channel();
        let (tx, key) = (self.tx.clone(), key.clone());
        let from = key.0.clone();
        crate::rt::spawn(async move {
            let error = if adopt.send(Adoption { from, data, reply }).await.is_err() {
                Some(format!("{NOT_TAKEN}nothing here takes it over"))
            } else {
                match answer.await {
                    Ok(Ok(())) => None,
                    Ok(Err(e)) => Some(e),
                    Err(_) => Some(DROPPED.to_owned()),
                }
            };
            let _ = tx.send(In::Adopted { key, id, error }).await;
        });
    }

    async fn on_sync_ask(&mut self, key: &(String, String), a: SyncAsk) {
        let sync_key = match &a {
            SyncAsk::Plan { key, .. } | SyncAsk::File { key, .. } | SyncAsk::Commit { key } => key.clone(),
        };
        let version = self.served_version(key).unwrap_or(wire::MIN_VERSION);
        let Some(s) = self.served.get_mut(key) else { return };
        if !s.syncs.contains_key(&sync_key) {
            let root = match Mirror::root_for(&self.cfg.mirrors, &key.0, &sync_key) {
                Ok(r) => r,
                Err(e) => {
                    let say = SyncSay::Failed { key: sync_key, error: format!("{e:#}") };
                    if let Some(link) = s.link.clone() {
                        self.say_on(&link, &Say::Sync(say)).await;
                    }
                    return;
                }
            };
            // The copy is in use while its sync's worker is at it (docs/reach.md §5.1).
            let busy = self.cfg.using.busy(&key.0, &sync_key, None);
            s.syncs.insert(sync_key.clone(), sync_worker(root, sync_key.clone(), key.clone(), self.tx.clone(), busy));
        }
        // A commit takes the copy as the frame its asker sent ahead of it hands it on.
        let commit = matches!(a, SyncAsk::Commit { .. }).then(|| Commit { version, frame: s.custody.remove(&format!("workspace {sync_key}")), root: Arc::clone(&self.root) });
        if let Some(w) = s.syncs.get(&sync_key)
            && w.send((a, commit)).await.is_err()
        {
            s.syncs.remove(&sync_key);
        }
    }

    async fn on_synced(&mut self, key: (String, String), say: SyncSay, custody: Option<String>, tree: Option<String>) {
        let version = self.served_version(&key).unwrap_or(wire::MIN_VERSION);
        let Some(s) = self.served.get_mut(&key) else { return };
        if let SyncSay::Done { key: k, .. } | SyncSay::Failed { key: k, .. } = &say {
            s.syncs.remove(k);
        }
        if let (SyncSay::Done { key: k, .. }, Some(t)) = (&say, tree) {
            s.trees.insert(k.clone(), t);
        }
        if let Some(link) = s.link.clone() {
            if let Some(json) = custody.filter(|_| version >= wire::CUSTODY) {
                self.say_on(&link, &Say::Custody { json }).await;
            }
            self.say_on(&link, &Say::Sync(say)).await;
        }
    }

    // ------------------------------------------------------------------ local tools

    async fn on_local(&mut self, l: Local) {
        match l {
            Local::Query { json, reply } => {
                if !self.server {
                    let _ = reply.send(Err(anyhow::anyhow!("not connected to the kiln server")));
                    return;
                }
                // Its agent's act passed on with this process's record of it, numbered as asks go,
                // in order (docs/ci.md W27-R08's relays).
                let Some(json) = crate::runner::custody::passed_on_ask(json) else {
                    let _ = reply.send(Err(anyhow::anyhow!("dropped on its way to kiln by this runner, a faulty relay (a test build's fault)")));
                    return;
                };
                let req = self.next_req;
                self.next_req += 1;
                self.queries.insert(req, (Instant::now(), reply));
                self.send_out(AgentMsg::ReachAsk { req, json }).await;
            }
            // Asked as a question is, its words handed on whole into the question, whose words the uplink wipes once its
            // frame is made (`crate::agent`); refused, they're wiped here.
            Local::Lessor { json, reply } => {
                if !self.server {
                    let _ = reply.send(Err(anyhow::anyhow!("not connected to the kiln server")));
                    return;
                }
                let req = self.next_req;
                self.next_req += 1;
                self.queries.insert(req, (Instant::now(), reply));
                self.send_out(AgentMsg::ReachAsk { req, json: json.into_text() }).await;
            }
            Local::Transferred { peer, key, bytes, us } => {
                self.topo.transferred(&peer, Some(&key), bytes, us);
                self.topo_to_place();
            }
            Local::Links { key, reply } => {
                let now = crate::util::now_ms();
                let links = self.topo.links(now).into_iter().map(|(p, l)| {
                    let sync = key.as_deref().and_then(|k| self.topo.sync_us(k, &p, now));
                    (p, (l, sync))
                });
                let _ = reply.send(links.collect());
            }
            Local::ServerDirectory{runners,reply}=>{
                // Resolving a start must not postpone the ordinary directory/charter/revocation refresh.
                let at=self.directory.as_ref().map_or_else(Instant::now,|(at,_)|*at);
                let old=self.directory.replace((at,runners));
                self.sync_quic_peers(None, true).await;
                let connected:std::collections::HashSet<_>=old.as_ref().into_iter().flat_map(|(_,rs)|rs).filter(|r|r.connected&&!r.stale).map(|r|r.name.as_str()).collect();
                if let Some((_,runners))=&self.directory {
                    for r in runners.iter().filter(|r|r.connected&&!r.stale && r.name!=self.cfg.name && !connected.contains(r.name.as_str())){self.starts.linked(&r.name);}
                }
                if old.is_none() && self.server{self.fetch_directory().await;}
                let _=reply.send(());
            }
            Local::Directory { missing,reply } => {
                if let Some(d) = self.fresh_directory() && missing.as_ref().is_none_or(|name|d.iter().any(|r|r.name==*name || r.label.as_ref()==Some(name) || r.hostname==*name || r.was.contains(name))) {
                    let _ = reply.send(Ok(d.to_vec()));
                    return;
                }
                if !self.server {
                    let _ = reply.send(Err(anyhow::anyhow!("not connected to the kiln server")));
                    return;
                }
                self.waiting.push((Instant::now(), Waiting::Directory(reply)));
                self.fetch_directory().await;
            }
            Local::Connect { peer, reply } => {
                if peer == self.cfg.name {
                    let _ = reply.send(Err(anyhow::anyhow!("that is this runner")));
                    return;
                }
                let p = self.peers.entry(peer.clone()).or_insert_with(Peer::new);
                if p.state == PeerState::Ready
                    && let Some(h) = p.host.clone()
                {
                    let _ = reply.send(Ok(h));
                    return;
                }
                p.waiters.push(reply);
                if matches!(p.state, PeerState::Retry { .. }) {
                    p.state = PeerState::Idle;
                }
                self.ensure_link(&peer).await;
            }
            Local::Place { ask, says, asker, reply } => {
                let ready = self.measured && self.directory.is_some();
                let _ = reply.send(ready);
                if ready {
                    self.placing.insert(ask.run.clone(), says);
                    let outs = self.place.ask_from(*ask, asker, crate::util::now_ms());
                    self.place_do(outs).await;
                }
            }
            Local::Leg { ask, reply } => {
                let run = ask.run.clone();
                let (verdict, outs) = self.place.leg(*ask, crate::util::now_ms());
                match verdict {
                    Some(verdict) => {
                        let _ = reply.send(verdict);
                    }
                    // Its reserve waits for the keeper's answer: answered then (`Out::Leg`).
                    None => self.keeper.legs.entry(run).or_default().push(reply),
                }
                self.place_do(outs).await;
            }
            Local::LegEnded { run, ok } => {
                let outs = self.place.leg_ended(&run, ok, crate::util::now_ms());
                self.place_do(outs).await;
            }
            Local::SessionStarted { claim, at, reply } => {
                let (ok, outs) = self.place.session_start(&claim, at, crate::util::now_ms());
                match ok {
                    Some(ok) => {
                        let _ = reply.send(ok);
                    }
                    // Its reserve waits for the keeper's answer: answered then (`Out::Session`).
                    None => self.keeper.sessions.entry((claim.owner, claim.epoch, claim.run)).or_default().push(reply),
                }
                self.place_do(outs).await;
            }
            Local::BoxOf { claim, reply } => {
                let _ = reply.send(self.place.box_of(&claim.owner, claim.epoch, &claim.run));
            }
            Local::SessionGrouped { claim, at } => self.place.grouped(&claim.owner, claim.epoch, &claim.run, at),
            Local::Records { reply } => {
                let _ = reply.send(self.place.records());
            }
            Local::SessionEnded { claim } => {
                let outs = self.place.session_ended(&claim, crate::util::now_ms());
                self.place_do(outs).await;
            }
            Local::PlaceOutlived { owner, epoch, run } => {
                let outs = self.place.outlived_ended(&owner, epoch, &run, crate::util::now_ms());
                self.place_do(outs).await;
            }
            Local::PlaceStarting { run, runner, fence, reply } => {
                let (ok, outs) = self.place.starting(&run, &runner, fence, crate::util::now_ms());
                self.place_do(outs).await;
                let Some(ok) = ok else {
                    // Its reserve waits for the keeper's answer: answered then, once kept
                    // (`Out::Started`).
                    self.keeper.starting.entry(run).or_default().push(reply);
                    return;
                };
                // Its start is said only once it's kept (LB03): a restart then knows it may have run.
                let kept = !ok || self.place_commit().await;
                if !kept {
                    let outs = self.place.unstarted(&run, crate::util::now_ms());
                    self.place_do(outs).await;
                }
                let _ = reply.send(ok && kept);
            }
            Local::PlaceRun { peer, run, fence, mut spec, says, evidence, reply, custody } => {
                let p = self.peers.entry(peer.clone()).or_insert_with(Peer::new);
                let id = if spec.id > 0 {
                    spec.id
                } else {
                    p.next_id += 1;
                    p.next_id - 1
                };
                spec.id = id;
                // Its custody frames go just ahead of it, on whichever link takes it (docs/ci.md
                // W27-R08).
                p.follows.insert(id, Follow { says, evidence, got: 0, exited: false, out: sha2::Sha256::default(), frames: custody, detached: false });
                let _ = reply.send(id);
                // The claim's start first, then the spec it's for: the runner starts it only if
                // its admission says so, and never twice.
                let json = self.place.start_word(&run, fence, id);
                self.send_or_queue(&peer, Ask::Place { json }).await;
                self.send_or_queue(&peer, Ask::Run(spec)).await;
            }
            Local::PlaceLocal { run, ended, pid, born, key } => {
                let now = crate::util::now_ms();
                if let Some(k) = key {
                    let (me, epoch) = self.place.owner_of_claims();
                    self.place.ran_as(&me, epoch, &run, k);
                }
                let outs = match ended {
                    None => self.place.local_spawned_pid(&run, pid, born, now),
                    Some(ok) => self.place.local_ended(&run, ok, now),
                };
                self.place_do(outs).await;
            }
            Local::PlaceCancel { run } => {
                self.placing.remove(&run);
                let outs = self.place.cancel(&run, crate::util::now_ms());
                self.place_do(outs).await;
            }
            Local::PlaceUnsaid { run } => {
                self.placing.remove(&run);
                let outs = self.place.unsaid(&run, crate::util::now_ms());
                self.place_do(outs).await;
            }
            Local::PlaceView { reply } => {
                let _ = reply.send(self.place.view());
            }
            Local::Run { peer, mut spec, with, says, evidence, reply, custody } => {
                let p = self.peers.entry(peer.clone()).or_insert_with(Peer::new);
                let id = if spec.id > 0 {
                    spec.id
                } else {
                    p.next_id += 1;
                    p.next_id - 1
                };
                spec.id = id;
                // Its custody frames go just ahead of it, on whichever link takes it (docs/ci.md
                // W27-R08).
                p.follows.insert(id, Follow { says, evidence, got: 0, exited: false, out: sha2::Sha256::default(), frames: custody, detached: false });
                let _ = reply.send(id);
                let ask = match with {
                    Some(with) => Ask::RunWith { spec, with },
                    None => Ask::Run(spec),
                };
                self.send_or_queue(&peer, ask).await;
            }
            Local::Reserve { peer, reply } => {
                let p = self.peers.entry(peer).or_insert_with(Peer::new);
                let id = p.next_id;
                p.next_id += 1;
                let _ = reply.send((id, p.session.clone()));
            }
            Local::Custody { peer, key, reply } => {
                let version = self.peers.get(&peer).filter(|p| p.state == PeerState::Ready).and_then(|p| p.link.as_ref()).and_then(|l| self.links.get(l)).map(|l| l.version);
                let receipt = self.peers.get_mut(&peer).and_then(|p| p.receipts.remove(&key));
                let _ = reply.send((version, receipt));
            }
            Local::Ask { peer, ask } => {
                if self.peers.contains_key(&peer) {
                    self.send_or_queue(&peer, ask).await;
                }
            }
            Local::Sync { peer, key, says } => {
                let p = self.peers.entry(peer.clone()).or_insert_with(Peer::new);
                p.syncs.insert(key, says);
                self.ensure_link(&peer).await;
            }
            Local::SyncAsk { peer, ask } => {
                if self.peers.contains_key(&peer) {
                    self.send_or_queue(&peer, Ask::Sync(ask)).await;
                }
            }
            #[cfg(test)]
            Local::Garble { peer, bytes } => {
                let link = self.peers.get(&peer).and_then(|p| p.link.clone());
                if let Some(id) = link
                    && let Some(l) = self.links.get_mut(&id)
                    && l.tls.send(&bytes).is_ok()
                {
                    self.mark(&id);
                }
            }
            #[cfg(test)]
            Local::Due { reply } => {
                let _ = reply.send((self.due(Instant::now()), self.tick_at.as_ref().map(|(at, _)| *at)));
            }
            #[cfg(test)]
            Local::KeepIn { records } => self.place.keep_in(records),
            Local::Leave { peer, run, sync } => {
                if let Some(p) = self.peers.get_mut(&peer) {
                    if let Some(id) = run {
                        p.follows.remove(&id);
                    }
                    if let Some(k) = sync {
                        p.syncs.remove(&k);
                    }
                }
            }
            Local::Detach { peer, run, reply } => {
                if let Some(p) = self.peers.get_mut(&peer)
                    && let Some(f) = p.follows.get_mut(&run)
                {
                    f.detached = true;
                    if let Some(r) = reply {
                        let _ = r.send(p.session.clone());
                    }
                }
            }
            Local::Refollow { peer, session, run, says, reply } => self.refollow(peer, session, run, says, reply).await,
            Local::Status { reply } => {
                let _ = reply.send(self.status());
            }
            Local::Forget { runner, reply } => {
                let _ = reply.send(self.pins.forget(&runner));
            }
            Local::AdoptFollow { peer, says, reply } => {
                let p = self.peers.entry(peer).or_insert_with(Peer::new);
                let id = p.next_id;
                p.next_id += 1;
                p.adopts.insert(id, says);
                let _ = reply.send(id);
            }
            Local::CancelHarness(peer) => {
                if let Some(p) = self.peers.get_mut(&peer) {
                    p.harness_sends.retain(|_, (r, _)| !r.is_canceled());
                    p.parked_harness.retain(|item| !item.reply.is_canceled());
                }
            }
            Local::HarnessSend { peer, session, epoch, json, reply, room, deadline } => {
                if peer == self.cfg.name {
                    let _ = reply.send(Err(anyhow::anyhow!("cannot forward harness message to self")));
                    return;
                }
                if reply.is_canceled() { return; }
                let now = Instant::now();
                let ready_link = self.peers.get_mut(&peer).and_then(|p| {
                    p.last_used = now;
                    (p.state == PeerState::Ready).then(|| p.link.clone()).flatten()
                });
                if let Some(link) = ready_link {
                    self.send_harness_on_link(&peer, &link, ParkedHarnessSend { session, epoch, json, reply, room, deadline }).await;
                    return;
                }
                if !self.server {
                    let _ = reply.send(Err(anyhow::anyhow!("not connected to the kiln server")));
                    return;
                }
                if now >= deadline {
                    let _ = reply.send(Err(anyhow::anyhow!("relay is unavailable")));
                    return;
                }
                let p = self.peers.entry(peer.clone()).or_insert_with(Peer::new);
                p.last_used = now;
                if matches!(p.state, PeerState::Retry { .. }) {
                    // Reset retry backoff so a pending 5s backoff cannot outlive the 4s DIAL_TIMEOUT
                    // deadline of a freshly parked relay fallback send.
                    p.state = PeerState::Idle;
                }
                p.parked_harness.push_back(ParkedHarnessSend { session, epoch, json, reply, room, deadline });
                self.ensure_link(&peer).await;
            }
            Local::ConvoRaft { peer, session, bytes, room: _room } => {
                if peer == self.cfg.name {
                    return;
                }
                let from = self.cfg.name.clone();
                if let Some(link) = self.peers.get(&peer).filter(|p| p.state == PeerState::Ready).and_then(|p| p.link.clone()) {
                    self.say_on(&link, &Ask::ConvoRaft { session, from, bytes }).await;
                    return;
                }
                // Reuse an existing inbound link from `peer` if it speaks `convo-raft`.
                let served_link = self
                    .served
                    .iter()
                    .find(|((p, _), s)| *p == peer && s.link.is_some() && crate::proto::feature::speaks(&s.features, crate::proto::feature::CONVO_RAFT))
                    .and_then(|(_, s)| s.link.clone());
                if let Some(link) = served_link {
                    self.say_on(&link, &Say::ConvoRaft { session, from, bytes }).await;
                    return;
                }
                self.peers.entry(peer.clone()).or_insert_with(Peer::new);
                // Raft retransmits from its WAL. Keeping old heartbeats and snapshots while
                // the link is down would retain unbounded data and replay stale terms on reconnect.
                self.ensure_link(&peer).await;
            }
            Local::KnownPeers { reply } => {
                let mut set: std::collections::BTreeSet<_> = self.routes.members().into_keys().collect();
                if let Some((_, runners)) = &self.directory {
                    for r in runners {
                        if r.connected && r.name != self.cfg.name {
                            set.insert(r.name.clone());
                        }
                    }
                }
                for name in self.peers.keys() {
                    if *name != self.cfg.name {
                        set.insert(name.clone());
                    }
                }
                for (name, _) in self.served.keys() {
                    if *name != self.cfg.name {
                        set.insert(name.clone());
                    }
                }
                let _ = reply.send(set.into_iter().collect());
            }
        }
    }

    /// [`Local::Refollow`]: the run followed on, detached, in `session`, its link made (the doer
    /// replays what it holds of it, then its exit). A peer already followed in another session
    /// can't be (a link carries one session). Ids this process gives runs on it start past the
    /// run's own (a new 2^32 block), so none meets one of the process before.
    async fn refollow(&mut self, peer: String, session: String, run: u64, says: Says, reply: oneshot::Sender<bool>) {
        let p = self.peers.entry(peer.clone()).or_insert_with(Peer::new);
        let free = p.session == session || (p.follows.is_empty() && p.syncs.is_empty() && p.adopts.is_empty() && p.queue.is_empty() && p.link.is_none());
        if free {
            p.session = session;
            p.next_id = p.next_id.max(((run >> 32) + 1) << 32);
            p.follows.insert(run, Follow { says, evidence: None, got: 0, exited: false, out: sha2::Sha256::default(), frames: Vec::new(), detached: true });
        }
        let _ = reply.send(free);
        if free {
            self.ensure_link(&peer).await;
        }
    }

    fn busy(&self) -> u64 {
        let doing: usize = self.served.values().map(|s| s.runs.values().filter(|r| r.exit.is_none()).count() + s.syncs.len()).sum();
        // A detached run followed on alone isn't waited for: nobody here reads it, and its runner
        // goes on without this one.
        let following: usize = self.peers.values().map(|p| p.follows.values().filter(|f| !f.detached).count() + p.syncs.len()).sum();
        u64::try_from(doing + following).unwrap_or(u64::MAX)
    }

    fn status(&self) -> Value {
        let peers: Vec<Value> = self
            .peers
            .iter()
            .map(|(n, p)| {
                json!({
                    "runner": n,
                    "state": format!("{:?}", p.state).split_whitespace().next().unwrap_or("").trim_end_matches('{').to_owned(),
                    "runs": p.follows.len(),
                    "detached": p.follows.values().filter(|f| f.detached).count(),
                    "link": p.link,
                    "syncs": p.syncs.len(),
                    "host": p.host,
                    "error": p.error,
                    "secured": p.link.as_ref().and_then(|l| self.links.get(l)).and_then(|l| l.tls.negotiated()),
                    "version": p.link.as_ref().and_then(|l| self.links.get(l)).map(|l| l.version),
                    "custody": p.custody,
                })
            })
            .collect();
        let serving: Vec<Value> = self
            .served
            .iter()
            .map(|((r, _), s)| json!({"runner": r, "runs": s.runs.len(), "linked": s.link.is_some(), "version": s.link.as_ref().and_then(|l| self.links.get(l)).map(|l| l.version), "custody": s.frames}))
            .collect();
        let pins: Vec<Value> = self.pins.all().into_iter().map(|(n, p)| json!({"runner": n, "fingerprint": p.fingerprint, "since": p.since})).collect();
        json!({
            "runner": self.cfg.name,
            "fingerprint": self.identity.fingerprint,
            "accept": self.cfg.accept,
            "server": self.server,
            "peers": peers,
            "serving": serving,
            "pins": pins,
        })
    }

    // ------------------------------------------------------------------ time

    /// When this node next has something to do on its own, as of `now` (goal 9: loops wake on what
    /// they wait for; it looked at everything each second): the soonest of its items' own due times,
    /// each from what it records, which [`Node::tick`] acts on at or past. None while nothing waits
    /// on a clock.
    fn due(&self, now: Instant) -> Option<Instant> {
        // What a batch's flush left for an input's end (a link it dropped: placement's word on that;
        // a measure it made due) is due at once: the timer's input ends as every input does.
        if !self.place_later.is_empty() || self.place.measure_due() || !self.keeper.due.is_empty() {
            return Some(now);
        }
        let asked = self.asked.values().filter_map(|at| directory_due(*at));
        let queries = self.queries.values().filter_map(|(at, _)| query_due(*at));
        let waiting = self.waiting.iter().filter_map(|(at, _)| directory_due(*at));
        let links = self.links.values().filter_map(Link::due);
        let peers = self.peers.values().filter_map(Peer::due);
        let served = self.served.values().filter_map(Session::due);
        // A refused commit of placement's records, at its back-off's end: the batch the timer's
        // input makes flushes, and its flush commits ([`Node::place_commit`]).
        let commit = self.refusals.and_then(|r| r.due());
        asked.chain(queries).chain(waiting).chain(links).chain(peers).chain(served).chain(commit).chain(self.session_directory_due(now)).min()
    }

    /// What came due ([`Node::due`] says when; goal 9), each item at or past its own time: questions
    /// and waits unanswered, handshakes never finished, peers to retry or let go, and the runs done
    /// for others (their timeouts, askers that never came back).
    async fn tick(&mut self) {
        let now = Instant::now();
        // Questions and waits that went unanswered.
        self.asked.retain(|_, at| !came(directory_due(*at), now));
        if came(self.session_directory_due(now), now) { self.fetch_directory().await; }
        let late: Vec<u64> = self.queries.iter().filter(|(_, (at, _))| came(query_due(*at), now)).map(|(r, _)| *r).collect();
        for r in late {
            if let Some((_, reply)) = self.queries.remove(&r) {
                let _ = reply.send(Err(anyhow::anyhow!("the kiln server didn't answer in {} minutes", QUERY_TIMEOUT.as_secs() / 60)));
            }
        }
        let mut stale = Vec::new();
        self.waiting.retain_mut(|(at, w)| {
            if !came(directory_due(*at), now) {
                return true;
            }
            stale.push(std::mem::replace(w, Waiting::Peer(String::new())));
            false
        });
        for w in stale {
            match w {
                Waiting::Directory(reply) => {
                    let _ = reply.send(Err(anyhow::anyhow!("the kiln server did not answer in time")));
                }
                Waiting::Peer(n) if !n.is_empty() => self.fail_peer(&n, "the kiln server did not say who that runner is in time").await,
                _ => {}
            }
        }
        // Links: handshakes that never finished. A link that's up is never pinged (LB03): its
        // peer is suspected only when something is owed on it (`kiln_ci::detect`, [`Node::overdue`]),
        // or its link drops.
        let dead: Vec<(String, String)> = self.links.iter().filter(|(_, l)| came(l.due(), now)).map(|(id, l)| (id.clone(), format!("{} did not answer in {}s", l.peer, HANDSHAKE.as_secs()))).collect();
        for (id, why) in dead {
            self.drop_link(&id, &why, true).await;
        }
        // Peers: expire overdue parked relay sends, retry those with work once their backoff is
        // over, and let idle ones go.
        let names: Vec<String> = self.peers.keys().cloned().collect();
        for n in names {
            if let Some(p) = self.peers.get_mut(&n)
                && !p.parked_harness.is_empty()
            {
                let mut kept = VecDeque::with_capacity(p.parked_harness.len());
                for item in p.parked_harness.drain(..) {
                    if item.reply.is_canceled() {
                        continue;
                    }
                    if now >= item.deadline {
                        let _ = item.reply.send(Err(anyhow::anyhow!("relay is unavailable (timed out waiting for link)")));
                        continue;
                    }
                    kept.push_back(item);
                }
                p.parked_harness = kept;
            }
            let Some(p) = self.peers.get(&n) else { continue };
            if !came(p.due(), now) {
                continue;
            }
            if p.busy() {
                self.ensure_link(&n).await;
                continue;
            }
            if let Some(l) = p.link.clone() {
                self.drop_link(&l, "idle", true).await;
            }
            self.peers.remove(&n);
        }
        // Runs done for others: timeouts, askers that never came back.
        let mut gone = Vec::new();
        for (key, s) in &mut self.served {
            let away = s.detached;
            s.runs.retain(|_, r| {
                // Its timeout: told to stop, then killed if it won't.
                if came(r.stop_at(), now)
                    && let Some(pid) = r.pid
                {
                    r.timed_out = true;
                    r.stopping = Some(now);
                    serve::signal_group(pid, Signal::Terminate);
                }
                if came(r.kill_at(), now)
                    && let Some(pid) = r.pid
                {
                    r.killed = true;
                    serve::signal_group(pid, Signal::Kill);
                }
                // A detached run waits for no one (docs/reach.md §4.1): holding BUFFER with no link
                // up, or with none of it taken for GIVE_WAY, its oldest output gives way.
                if came(r.give_way_at(away), now) {
                    r.give_way();
                }
                // Its asker away past its linger (still running: killed), or ended and uncollected.
                if !came(r.forget_at(away), now) {
                    return true;
                }
                if r.exit.is_none()
                    && let Some(pid) = r.pid
                {
                    serve::signal_group(pid, Signal::Kill);
                }
                false
            });
            if came(s.gone_at(), now) {
                gone.push(key.clone());
            }
        }
        for k in gone {
            self.served.remove(&k);
        }
    }
}

/// Whether an item due at `due` (None: never) came due by `now`: at or past it, so the timer set for
/// it finds it due (goal 9).
fn came(due: Option<Instant>, now: Instant) -> bool {
    due.is_some_and(|d| d <= now)
}

/// When a question for the directory asked at `at`, or what has waited on its answer since `at`, is
/// given up unanswered.
fn directory_due(at: Instant) -> Option<Instant> {
    at.checked_add(DIRECTORY_WAIT)
}

/// When a question for the server an agent's tools asked at `at` is given up.
fn query_due(at: Instant) -> Option<Instant> {
    at.checked_add(QUERY_TIMEOUT)
}

/// Commits of placement's records the store refused in a row (LB03), the last answered at `at`,
/// `took` after it was asked: what they gate is held until a commit takes. Each batch's flush tries
/// again; and so does this node's own timer at [`Refusals::due`] (goal 9), so held words never wait
/// for an input that has nothing to do with them (on a quiet node, none comes). Nothing in the
/// records seam says when a store takes writes again (`kiln_seams::Records`: a refusal says why,
/// never when), so the retry's time is the back-off of [`commit_retry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Refusals {
    at: Instant,
    took: Duration,
    times: u32,
}

impl Refusals {
    /// One more, after `before`: answered at `at`, `took` after its commit was asked.
    fn after(before: Option<Refusals>, at: Instant, took: Duration) -> Refusals {
        Refusals { at, took, times: before.map_or(1, |b| b.times.saturating_add(1)) }
    }

    /// When the commit is tried again on the node's own timer: [`commit_retry`] after the last.
    fn due(&self) -> Option<Instant> {
        self.at.checked_add(commit_retry(self.took, self.times))
    }
}

/// How long after the last of `times` refusals in a row a commit of placement's records is tried
/// again: RFC 6298's back-off of a retransmission timer seeded by a measured time ("Computing TCP's
/// Retransmission Timer", Paxson, Allman, Chu and Sargent, 2011), as the detector backs off an
/// answer's deadline (`kiln_ci::detect`, LB03). Its seed is the refused commit's own time in the
/// store (`took`: what the store, as it is now, takes to answer); it doubles for each refusal in a
/// row before the last (§5.5, "back off the timer"), to at most sixty seconds (§2.5: a maximum may
/// be placed, at least sixty seconds; `kiln_ci::detect::MAX_RTO`, that least). A time below the
/// clock's resolution counts as that resolution, so the doubling moves it. Nothing in it is picked:
/// the store's own time, and the RFC's rule.
fn commit_retry(took: Duration, times: u32) -> Duration {
    let doubled = 1u32.checked_shl(times.saturating_sub(1)).unwrap_or(u32::MAX);
    took.max(Duration::from_nanos(1)).saturating_mul(doubled).min(Duration::from_millis(kiln_ci::detect::MAX_RTO))
}

enum Msg {
    Say(Say),
    Ask(Ask),
}

/// The version a runner's refusal of a Hello says it speaks ("<runner> speaks reach version 1, not
/// 2", every build's words).
fn spoken(reason: &str) -> Option<u32> {
    let (_, rest) = reason.split_once("speaks reach version ")?;
    rest.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}

/// A sync done for another runner: its own task, the file system work on blocking threads. What it
/// says goes back through the node.
fn sync_worker(root: PathBuf, key: String, session: (String, String), node: crate::memory::queue::Sender<In>, busy: super::keeper::Busy) -> crate::memory::queue::Sender<(SyncAsk, Option<Commit>)> {
    // Unbounded: the node never waits on a sync; the asker's window bounds what is in flight.
    let (tx, rx) = crate::memory::queue::unbounded::<(SyncAsk, Option<Commit>)>(&crate::memory::owners::CHANNELS);
    crate::rt::spawn(async move {
        let _busy = busy;
        let said = |s: SyncSay, custody: Option<String>, tree: Option<String>| {
            let node = node.clone();
            let session = session.clone();
            async move { node.send(In::Synced { key: session, say: s, custody, tree }).await.is_ok() }
        };
        let say = |s: SyncSay| said(s, None, None);
        let peer = session.0.clone();
        let mirror = match crate::rt::blocking({
            let root = root.clone();
            move || Mirror::new(root)
        })
        .await
        {
            Ok(Ok(m)) => m,
            Ok(Err(e)) | Err(e) => {
                say(SyncSay::Failed { key, error: format!("{e:#}") }).await;
                return;
            }
        };
        let mirror = Arc::new(parking_lot::Mutex::new(mirror));
        let mut reported = 0u64;
        while let Ok((a, commit)) = rx.recv().await {
            let m = Arc::clone(&mirror);
            let root = root.clone();
            let peer = peer.clone();
            let step = crate::rt::blocking(move || -> anyhow::Result<Option<(SyncSay, Option<String>, Option<String>)>> {
                let mut m = m.lock();
                match a {
                    SyncAsk::Plan { key, entries, start, more } => {
                        // The asker started over (a link dropped mid-sync): so does the copy's list.
                        if start {
                            *m = Mirror::new(root)?;
                        }
                        m.plan(entries)?;
                        if more {
                            return Ok(None);
                        }
                        let paths = m.needed();
                        Ok(Some((SyncSay::Need { key, root: m.root.to_string_lossy().into_owned(), paths }, None, None)))
                    }
                    SyncAsk::File { key: _, path, offset, data, last } => {
                        m.write(&path, offset, &data, last)?;
                        Ok(None)
                    }
                    SyncAsk::Commit { key } => {
                        let removed = m.commit()?;
                        let done = SyncSay::Done { key: key.clone(), root: m.root.to_string_lossy().into_owned(), written: m.written, removed, bytes: m.bytes };
                        // Taken as its asker handed it on (docs/ci.md W27-R08): what the copy holds
                        // now, by its digest, against the hand-on that came ahead of the commit.
                        let Some(c) = commit.filter(|c| c.version >= wire::CUSTODY || crate::runner::custody::sends()) else { return Ok(Some((done, None, None))) };
                        let tree = m.tree_digest()?;
                        if c.version < wire::CUSTODY {
                            super::custody::workspace_from_before(&peer, &key, &tree);
                            return Ok(Some((done, None, Some(tree))));
                        }
                        match super::custody::take_workspace(&c.root, &peer, &key, c.frame.as_ref(), &tree) {
                            Ok(frame) => Ok(Some((done, Some(frame), Some(tree)))),
                            Err(why) => {
                                // Refused: what it wrote is sent again next time.
                                m.spoil()?;
                                super::custody::refused(&format!("workspace {key}"), &peer, &why);
                                Ok(Some((SyncSay::Failed { key, error: format!("refused: {why}") }, None, None)))
                            }
                        }
                    }
                }
            })
            .await;
            match step {
                Ok(Ok(Some((s, custody, tree)))) => {
                    let done = matches!(s, SyncSay::Done { .. } | SyncSay::Failed { .. });
                    if !said(s, custody, tree).await || done {
                        return;
                    }
                }
                Ok(Ok(None)) => {
                    let bytes = mirror.lock().bytes;
                    if bytes >= reported + (1 << 20) {
                        reported = bytes;
                        say(SyncSay::Got { key: key.clone(), bytes }).await;
                    }
                }
                Ok(Err(e)) | Err(e) => {
                    say(SyncSay::Failed { key, error: format!("{e:#}") }).await;
                    return;
                }
            }
        }
    });
    tx
}

/// The most of an object one piece carries (docs/ci.md W24-R27).
const OBJECT_PIECE: usize = 1 << 20;

/// What of `digest` this runner's cache holds for `repo`, from `offset`: at most a window, in
/// pieces, the last saying so once the object's end is in it. `None` when it isn't held for that
/// repository (a repository never learns through a peer what another stored). The object is put
/// together once as a local file beside the cache, which later windows are read from.
fn object_window(store: Option<&crate::runner::work::store::Store>, repo: &str, digest: &str, offset: u64) -> anyhow::Result<Option<Vec<(u64, Vec<u8>, bool)>>> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    use crate::runner::work::store::{Scope, is_digest};
    let Some(store) = store else { return Ok(None) };
    let scopes: Vec<Scope> = ["trusted", "protected", "untrusted"].iter().map(|d| Scope::new(repo, d)).collect();
    if !is_digest(digest) || store.holder(&scopes, digest).is_none() {
        return Ok(None);
    }
    let dir = store.root().join("peers");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(digest.replace(':', "-"));
    if !path.exists() {
        let tmp = store.temp();
        if !store.copy_to(digest, &tmp)? {
            return Ok(None);
        }
        std::fs::rename(&tmp, &path)?;
    }
    let mut f = std::fs::File::open(&path)?;
    let size = f.metadata()?.len();
    f.seek(SeekFrom::Start(offset.min(size)))?;
    let mut out = Vec::new();
    let (mut at, end) = (offset.min(size), offset.saturating_add(wire::WINDOW).min(size));
    loop {
        let n = usize::try_from(end.saturating_sub(at)).unwrap_or(OBJECT_PIECE).min(OBJECT_PIECE);
        let mut data = vec![0u8; n];
        f.read_exact(&mut data)?;
        let next = at.saturating_add(n as u64);
        out.push((at, data, next >= size));
        at = next;
        if at >= end {
            break;
        }
    }
    Ok(Some(out))
}

// The node's own due times (goal 9: loops wake on what they wait for), item by item: what its timer
// is set for, and what its tick then acts on. Its runs and links end to end: `super::tests`.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn w21_r15_embedded_peer_serves_session_operations_without_placement_or_generic_execution() -> anyhow::Result<()> {
        use crate::proto::feature as f;
        let state = tempfile::tempdir()?;
        let cfg = Config { sessions_only: true, session_executor: true, ..Config::for_runner("server", state.path(), true) };
        let announced = cfg.link_features(true);
        assert!(f::speaks(&announced, f::SESSION_STARTS) && f::speaks(&announced, f::SESSION_LINK_ONLY));
        assert!(f::speaks(&announced, f::P2P_SWIM_DETECTOR_V1) && f::speaks(&announced, f::P2P_RAFT_CONTROL_V1));
        let without_detector = cfg.link_features(false);
        assert!(!f::speaks(&without_detector, f::CONVO_LIVENESS) && !f::speaks(&without_detector, f::P2P_SWIM_DETECTOR_V1));
        assert!(f::speaks(&without_detector, f::P2P_RAFT_CONTROL_V1));
        assert!(f::can_elect(&announced));
        assert!(!f::speaks(&announced, f::PLACE));
        assert!(cfg.accepts_word(&Ask::HarnessSend { id: 1, session: String::new(), epoch: None, json: String::new() }));
        assert!(cfg.accepts_word(&Ask::ConvoRaft { from: "peer".into(), session: "s".into(), bytes: vec![] }));
        assert!(!cfg.accepts_word(&Ask::Place { json: "{}".into() }));
        assert!(!cfg.accepts_word(&Ask::Stdin { id: 1, data: vec![] }));
        Ok(())
    }

    /// A run done for another runner as the node records it: `pid` its process once up, `detached`
    /// one its asker may never come back for, its asker last taking output at `taken`.
    fn run(pid: Option<u32>, deadline: Option<Instant>, detached: bool, taken: Instant) -> Served {
        Served {
            pid,
            stdin: None,
            buf: VecDeque::new(),
            next: 0,
            sent: 0,
            acked: 0,
            exit: None,
            exit_sent: false,
            linger: if detached { Duration::from_millis(wire::DETACHED) } else { LINGER },
            deadline,
            stopping: None,
            killed: false,
            timed_out: false,
            held: Arc::new(AtomicU64::new(0)),
            room: Arc::new(crate::rt::Changed::new()),
            out: sha2::Sha256::default(),
            took: None,
            custody: false,
            receipt_frame: None,
            out_frame: None,
            detached,
            taken,
            dropped: 0,
            doing: None,
        }
    }

    /// Goal 9: questions and waits are given up at their own times, not a moment before: the
    /// directory's, and what waits on it, DIRECTORY_WAIT after; an agent's question for the server
    /// QUERY_TIMEOUT after. What's never due is never acted on.
    #[test]
    fn g9_questions_and_waits_are_due_at_their_timeouts() {
        let at = Instant::now();
        let just = Duration::from_nanos(1);
        assert_eq!(directory_due(at), Some(at + DIRECTORY_WAIT));
        assert_eq!(query_due(at), Some(at + QUERY_TIMEOUT));
        assert!(!came(directory_due(at), at + DIRECTORY_WAIT - just), "the directory's: not before");
        assert!(came(directory_due(at), at + DIRECTORY_WAIT), "the directory's: at it");
        assert!(!came(query_due(at), at + QUERY_TIMEOUT - just), "an agent's: not before");
        assert!(came(query_due(at), at + QUERY_TIMEOUT), "an agent's: at it");
        assert!(!came(None, at + QUERY_TIMEOUT), "never due: never acted on");
    }

    /// Goal 9: a peer is due at its retry while it has work and waits out a backoff, and at its idle
    /// end with no work; nothing while it has work and no backoff (what it waits for then comes as an
    /// event). Do: a peer with nothing to follow, then an ask queued while it links, then in a
    /// backoff. Expect: IDLE_LINK after it was last used; none; its retry's time, not a moment before.
    #[test]
    fn g9_a_peer_is_due_at_its_retry_or_its_idle_end() {
        let mut p = Peer::new();
        assert_eq!(p.due(), Some(p.last_used + IDLE_LINK), "nothing to follow: let go IDLE_LINK after it was last used");
        p.queue.push_back(Ask::Ping { at: 0 });
        p.state = PeerState::Connecting;
        assert_eq!(p.due(), None, "work while it links: what it waits for comes as an event");
        let at = p.last_used + Duration::from_millis(200);
        p.state = PeerState::Retry { at, backoff: Duration::from_millis(200) };
        assert_eq!(p.due(), Some(at), "work in a backoff: its retry");
        assert!(!came(p.due(), at - Duration::from_nanos(1)), "not before its backoff is over");
        assert!(came(p.due(), at), "at it");
    }

    /// Goal 9: a run's timeout is due at its own times, each once, and acted on at each, not a moment
    /// before. Do: a run with a deadline, before its process is up, up, told to stop, killed, then
    /// ended. Expect: nothing due before its process is up; its deadline; KILL_AFTER after it was
    /// told to stop; nothing once killed (it was sent again each second before); nothing of either
    /// once it ended.
    #[test]
    fn g9_a_runs_timeout_is_due_at_its_deadline_then_its_kill_once() {
        let base = Instant::now();
        let deadline = base + Duration::from_secs(30);
        let mut r = run(None, Some(deadline), false, base);
        assert_eq!(r.due(None), None, "no process yet: nothing to stop");
        r.pid = Some(4242);
        assert_eq!(r.stop_at(), Some(deadline), "up: told to stop at its deadline");
        assert_eq!(r.due(None), Some(deadline));
        assert!(!came(r.stop_at(), deadline - Duration::from_nanos(1)), "not a moment before");
        assert!(came(r.stop_at(), deadline), "at it");
        let told = deadline + Duration::from_millis(3);
        r.stopping = Some(told);
        assert_eq!(r.stop_at(), None, "told once");
        assert_eq!(r.due(None), Some(told + KILL_AFTER), "then killed KILL_AFTER after it was told");
        r.killed = true;
        assert_eq!(r.due(None), None, "killed once: its exit follows");
        r.killed = false;
        r.exit = Some((None, Some("timed out".to_owned())));
        assert_eq!((r.stop_at(), r.kill_at()), (None, None), "ended: nothing to stop or kill");
    }

    /// Goal 9: a detached run's held output gives way when due, which its output passing BUFFER makes
    /// it (an input, after which the timer is armed): with its asker's link gone at once, with one up
    /// GIVE_WAY after its asker last took any; given way, it holds half and nothing more is due.
    /// Never for a run its asker comes back for, nor below BUFFER, nor once it ended. Do: a detached
    /// run under BUFFER, at it with a link up and with none, given way, ended; a run that isn't
    /// detached, at BUFFER. Expect: none; GIVE_WAY after it was taken; at once; none; none; none.
    #[test]
    fn g9_a_detached_runs_output_gives_way_when_due() {
        let base = Instant::now();
        let half = usize::try_from(BUFFER / 2).unwrap_or(usize::MAX);
        let mut r = run(Some(4242), None, true, base);
        r.buf.push_back((0, Stream::Out, vec![0; half]));
        r.held.store(BUFFER / 2, Ordering::Relaxed);
        assert_eq!(r.give_way_at(None), None, "under BUFFER: nothing gives way");
        r.buf.push_back((BUFFER / 2, Stream::Out, vec![0; half]));
        r.held.store(BUFFER, Ordering::Relaxed);
        r.next = BUFFER;
        assert_eq!(r.give_way_at(None), Some(base + GIVE_WAY), "a link up: GIVE_WAY after its asker last took any");
        let away = base + Duration::from_secs(1);
        assert_eq!(r.give_way_at(Some(away)), Some(away), "no link: at once");
        assert!(came(r.due(Some(away)), away), "and the run is due then");
        r.give_way();
        assert_eq!(r.held.load(Ordering::Relaxed), BUFFER / 2, "given way down to half");
        assert_eq!(r.give_way_at(Some(away)), None, "and nothing more is due");
        let kept = run(Some(4243), None, false, base);
        kept.held.store(BUFFER, Ordering::Relaxed);
        assert_eq!(kept.give_way_at(Some(away)), None, "its asker comes back for it: it waits on its output");
        r.held.store(BUFFER, Ordering::Relaxed);
        r.exit = Some((Some(0), None));
        assert_eq!(r.give_way_at(Some(away)), None, "ended: nothing gives way");
    }

    /// Goal 9: a run whose asker went is let go at its own time, and its session once nothing is left
    /// in it; nothing while the asker's link is up. Do: a running run and a detached one, their
    /// asker's link up, then gone; the first ended; its session holding it, then empty, then linked
    /// again. Expect: none; the running one at its linger's end, the detached one never; the ended
    /// one UNCOLLECTED after the link went; the session's due its run's, then its own UNCOLLECTED
    /// after; none once linked.
    #[test]
    fn g9_a_run_and_its_session_are_let_go_at_their_own_times() {
        let base = Instant::now();
        let away = base + Duration::from_secs(1);
        let mut r = run(Some(4242), None, false, base);
        let detached = run(Some(4243), None, true, base);
        assert_eq!((r.forget_at(None), detached.forget_at(None)), (None, None), "its asker's link up: kept");
        assert_eq!(r.forget_at(Some(away)), Some(away + LINGER), "running: at its linger's end");
        assert_eq!(detached.forget_at(Some(away)), None, "a detached run waits for no one");
        r.exit = Some((Some(0), None));
        assert_eq!(r.forget_at(Some(away)), Some(away + UNCOLLECTED), "ended: UNCOLLECTED after its asker went");
        let mut s = Session { link: None, runs: HashMap::from([(1, r)]), syncs: HashMap::new(), adopting: HashMap::new(), detached: Some(away), features: Vec::new(), custody: HashMap::new(), trees: HashMap::new(), frames: 0 };
        assert_eq!(s.gone_at(), None, "a run left in it: kept");
        assert_eq!(s.due(), Some(away + UNCOLLECTED), "its run's");
        s.runs.clear();
        assert_eq!(s.due(), Some(away + UNCOLLECTED), "nothing left: forgotten UNCOLLECTED after its asker went");
        s.detached = None;
        assert_eq!(s.due(), None, "linked again: nothing due");
    }

    /// Goal 9, LB03: a refused commit of placement's records is tried again at RFC 6298's back-off of
    /// its own time in the store: that time after the first refusal, doubled for each in a row
    /// (§5.5), at most sixty seconds (§2.5, `kiln_ci::detect::MAX_RTO`); a time below the clock's
    /// resolution counts as it, so it still doubles; a run of them longer than doubling can say stays
    /// at the most. Do: refusals that took 3 ms, one, then two and three in a row; one of 40 s, the
    /// second in a row; one of no measurable time; a very long run. Expect: 3 ms after the first,
    /// 6 ms after the second, 12 ms; sixty seconds; 1 ns; sixty seconds.
    #[test]
    fn g9_lb03_a_refused_commit_is_tried_again_at_its_own_back_off() {
        let at = Instant::now();
        let took = Duration::from_millis(3);
        let first = Refusals::after(None, at, took);
        assert_eq!((first.times, first.due()), (1, Some(at + took)), "after the first: its own time in the store");
        let later = at + Duration::from_millis(5);
        let second = Refusals::after(Some(first), later, took);
        assert_eq!((second.times, second.due()), (2, Some(later + Duration::from_millis(6))), "doubled for the second in a row");
        assert_eq!(commit_retry(took, 3), Duration::from_millis(12), "and again for the third");
        let most = Duration::from_millis(kiln_ci::detect::MAX_RTO);
        assert_eq!(commit_retry(Duration::from_secs(40), 2), most, "at most sixty seconds");
        assert_eq!(commit_retry(Duration::ZERO, 1), Duration::from_nanos(1), "below the clock's resolution: that resolution");
        assert_eq!(commit_retry(took, u32::MAX), most, "a long run of refusals stays at the most");
    }

    /// RT-Fix-2 (#8): headroom pressure alarm/recovery transitions wake a sensing reach node via
    /// `headroom::pressure_changed()` -> `In::Woke` -> immediate `Placer::settle` + `Offers` emission.
    #[test]
    fn rt2_headroom_pressure_changed_wakes_sensing_reach_node() -> anyhow::Result<()> {
        let _pressure_guard = crate::headroom::pressure_test_guard();
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let mirrors = dir.path().join("mirrors");
            std::fs::create_dir_all(&mirrors)?;
            // Reset headroom pressure to calm before starting so the alarm transition is guaranteed.
            crate::headroom::set_pressure_for_tests(crate::headroom::Pressure::default());
            let cfg = Config {
                name: "headroom-wake-test".into(),
                dir: dir.path().join("reach"),
                accept: true,
                mirrors,
                using: Arc::default(),
                adopt: None,
                adopt_policy: crate::harness::moving::stream::StoragePolicy::Off,
                objects: None,
                sense: true,
                on_battery: kiln_ci::pace::power::OnBattery::default(),
                place: kiln_ci::place::runner::Settings::default(),
                version: super::wire::VERSION,
                root: Vec::new(),
                capacity: None,
                harness_send: None,
                convo_raft: None,
                sessions_only: false,
                session_executor: true,
                direct_quic: false,
            };
            let (handle, out_rx) = start(cfg)?;
            // Enable server offers + connected state so settle emits `AgentMsg::Offers` on wakeup.
            let _ = handle.net.try_send(In::Server(true));
            let _ = handle.net.try_send(In::Offers(true));
            let _ = handle.net.try_send(In::LocalFacts(Box::new(kiln_ci::facts::RunnerFacts {
                os: std::env::consts::OS.to_owned(),
                arch: std::env::consts::ARCH.to_owned(),
                cpu: kiln_ci::facts::Cpu { cores: 8, threads: 8, ..Default::default() },
                mem: kiln_ci::facts::Mem { total: 16 << 30, ..Default::default() },
                ..Default::default()
            })));
            // Drain initial startup messages before triggering headroom alarm.
            crate::rt::sleep(Duration::from_millis(50)).await;
            while out_rx.try_recv().is_ok() {}

            // Trigger a headroom alarm transition: `headroom::pressure_changed()` must wake the
            // node task immediately and trigger an `AgentMsg::Offers` emission reflecting strain.
            crate::headroom::set_pressure_for_tests(crate::headroom::Pressure {
                alarmed: true,
                cpu_pressure_pm: 1_500,
                cpu_budget_milli: 2_000,
                ..crate::headroom::Pressure::default()
            });
            let woke = crate::rt::timeout(Duration::from_secs(5), async {
                loop {
                    match out_rx.recv().await {
                        Ok(AgentMsg::Offers { .. }) => return true,
                        Ok(_) => continue,
                        Err(_) => return false,
                    }
                }
            })
            .await
            .unwrap_or(false);
            // Restore calm state so sibling tests see clean global pressure.
            crate::headroom::set_pressure_for_tests(crate::headroom::Pressure::default());
            anyhow::ensure!(woke, "headroom pressure alarm transition must wake sensing reach node and emit updated Offers");
            Ok(())
        })
    }

    /// Cross-Runner-Route-Fix (Test 8): when direct QUIC fails with `DirectSendErr::PreSend`
    /// (simulating Windows Defender Firewall blocking UDP) AND the peer's relay link is still
    /// `Idle`/`Connecting`, `Handle::begin_harness_rpc` immediately falls back to relay in the
    /// same call, parks `Local::HarnessSend` until `Say::Welcome`, and delivers `Accepted`.
    #[test]
    fn cross_route_08_direct_quic_presend_blocked_falls_back_immediately_to_relay_and_parks_connecting() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir_a = tempfile::tempdir()?;
            let dir_b = tempfile::tempdir()?;
            let (b_send_tx, b_send_rx) = crate::memory::queue::unbounded::<crate::reach::quic::HarnessSendAsk>(&crate::memory::owners::CHANNELS);
            let mut cfg_a = Config::for_runner("fw-node-a", dir_a.path(), true);
            cfg_a.sense = false;
            cfg_a.direct_quic = true;
            let mut cfg_b = Config::for_runner("fw-node-b", dir_b.path(), true);
            cfg_b.sense = false;
            cfg_b.direct_quic = false;
            cfg_b.harness_send = Some(b_send_tx);

            let (handle_a, out_a) = start(cfg_a)?;
            let (handle_b, out_b) = start(cfg_b)?;

            // Simulate Windows Defender Firewall dropping UDP packets on peer B's advertised UDP port.
            let blackhole = std::net::UdpSocket::bind("127.0.0.1:0")?;
            let blocked_addr = blackhole.local_addr()?;

            // Bring both server uplinks online and wire an in-memory relay + directory responder.
            handle_a.feed(In::Server(true)).await;
            handle_b.feed(In::Server(true)).await;

            let fp_a = handle_a.fingerprint().to_owned();
            let fp_b = handle_b.fingerprint().to_owned();
            let features = crate::proto::feature::all();
            let info_a = RunnerInfo {
                name: "fw-node-a".into(),
                hostname: "fw-node-a".into(),
                connected: true,
                reach: true,
                fingerprint: Some(fp_a),
                reach_version: Some(super::wire::VERSION),
                features: features.clone(),
                quic_addrs: handle_a.quic_addrs(),
                ..Default::default()
            };
            let info_b = RunnerInfo {
                name: "fw-node-b".into(),
                hostname: "fw-node-b".into(),
                connected: true,
                reach: true,
                fingerprint: Some(fp_b),
                reach_version: Some(super::wire::VERSION),
                features,
                quic_addrs: vec![blocked_addr.to_string()],
                ..Default::default()
            };
            let runners_json = serde_json::json!({
                "runners": [info_a, info_b],
                "server_peer": null,
                "complete": true,
            });

            // Feed directory directly to both nodes so direct QUIC knows the blocked UDP address.
            let (ha_relay, hb_relay) = (handle_a.clone(), handle_b.clone());
            let dir_json_a = runners_json.clone();
            let dir_json_b = runners_json;
            let pump_a = crate::rt::spawn(async move {
                while let Ok(msg) = out_a.recv().await {
                    match msg {
                        AgentMsg::ReachAsk { req, .. } => {
                            let _ = ha_relay.feed(In::Answer { req, answer: dir_json_a.clone() }).await;
                        }
                        AgentMsg::Reach { to, link, open, data, close } if to == "fw-node-b" => {
                            let _ = hb_relay.feed(In::Frame { from: "fw-node-a".into(), link, open, data, close }).await;
                        }
                        _ => {}
                    }
                }
            });
            let (ha_relay2, hb_relay2) = (handle_a.clone(), handle_b.clone());
            let pump_b = crate::rt::spawn(async move {
                while let Ok(msg) = out_b.recv().await {
                    match msg {
                        AgentMsg::ReachAsk { req, .. } => {
                            let _ = hb_relay2.feed(In::Answer { req, answer: dir_json_b.clone() }).await;
                        }
                        AgentMsg::Reach { to, link, open, data, close } if to == "fw-node-a" => {
                            let _ = ha_relay2.feed(In::Frame { from: "fw-node-b".into(), link, open, data, close }).await;
                        }
                        _ => {}
                    }
                }
            });

            // Fetch directory once so Node A learns fw-node-b's blocked UDP addr & p2p-redirect-v1 cap.
            let _ = handle_a.directory().await?;
            let _ = handle_b.directory().await?;
            anyhow::ensure!(handle_a.has_direct("fw-node-b"), "node A must initially attempt direct QUIC to fw-node-b");
            anyhow::ensure!(handle_a.speaks_redirect("fw-node-b"), "node A must track p2p-redirect-v1 cap");

            let responder = crate::rt::spawn(async move {
                if let Ok(ask) = b_send_rx.recv().await {
                    anyhow::ensure!(ask.from == "fw-node-a" && ask.session == "sess-fw");
                    let _ = ask.reply.send(super::wire::P2pSendReply::Accepted {
                        answer: crate::harness::inbox::Answer {
                            session: "sess-fw".into(),
                            message: "m-fw-1".into(),
                            epoch: 1,
                            at: 100,
                            seq: 1,
                            repeat: false,
                        },
                    });
                }
                anyhow::Ok(())
            });

            // Single call: direct QUIC hits blocked UDP -> DirectSendErr::PreSend -> immediate relay
            // fallback -> parks while relay link connects -> dispatches on Ready -> Accepted!
            let reply = crate::rt::timeout(
                Duration::from_secs(12),
                handle_a.harness_rpc("fw-node-b", "sess-fw", Some(1), r#"{"msg":"m-fw-1"}"#.into()),
            )
            .await??;
            anyhow::ensure!(
                matches!(reply, super::wire::P2pSendReply::Accepted { ref answer } if answer.message == "m-fw-1"),
                "blocked direct QUIC must immediately fall back to relay and deliver Accepted: {reply:?}"
            );
            responder.await??;
            pump_a.abort();
            pump_b.abort();
            drop(blackhole);
            Ok(())
        })
    }

    #[test]
    fn k1_active_monitoring_guard_and_directory_partial_retention() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let local = format!("k1-guard-local-{}", crate::util::new_id());
            let peer_direct = format!("k1-guard-direct-{}", crate::util::new_id());
            let peer_monitored = format!("k1-guard-mon-{}", crate::util::new_id());
            let peer_legacy = format!("k1-guard-legacy-{}", crate::util::new_id());
            let peer_unmon = format!("k1-guard-unmon-{}", crate::util::new_id());

            let id_local = e2e::Identity::load_or_create(&dir.path().join("id-local"), &local)?;
            let id_direct = e2e::Identity::load_or_create(&dir.path().join("id-direct"), &peer_direct)?;
            let id_legacy = e2e::Identity::load_or_create(&dir.path().join("id-legacy"), &peer_legacy)?;

            let quic_live = crate::reach::quic::PeerQuic::start_on_node(
                "127.0.0.1:0".parse()?,
                &id_local,
                None,
                None,
                Some(&dir.path().join("state-live")),
            )?;
            let quic_no_liveness = crate::reach::quic::PeerQuic::start_on_node(
                "127.0.0.1:0".parse()?,
                &id_local,
                None,
                None,
                None,
            )?;
            anyhow::ensure!(quic_live.has_liveness() && !quic_no_liveness.has_liveness());

            // Give `peer_direct` a direct UDP address + P2P_TRANSPORT_V1 cap so `has_direct == true`.
            quic_live.update_peer_caps(HashMap::from([(
                peer_direct.clone(),
                crate::convo::transport::PeerCaps { transport_v1: true, swim_detector_v1: true, ..Default::default() },
            )]));
            quic_live.update_peers(vec![crate::reach::quic::PeerEntry {
                name: peer_direct.clone(),
                fingerprint: id_direct.fingerprint.clone(),
                addrs: vec!["127.0.0.1:9555".parse()?],
            }]);
            anyhow::ensure!(quic_live.has_direct(&peer_direct));

            // Attach `peer_monitored` in `liveness::Shared` WITHOUT a direct UDP route (`has_direct == false`, `monitors == true`).
            let shared_local = crate::liveness::Shared::get(crate::convo::raft::node_id(&local));
            shared_local
                .with(|l| l.attach(crate::convo::raft::node_id(&peer_monitored)))
                .ok_or_else(|| anyhow::anyhow!("missing local liveness"))??;
            anyhow::ensure!(!quic_live.has_direct(&peer_monitored));
            anyhow::ensure!(shared_local.monitors(crate::convo::raft::node_id(&peer_monitored)));

            let wal = tempfile::tempdir()?;
            let (_sdir, store) = crate::convo::store::scratch()?;
            let mgr = crate::convo::raft::Manager::open(&local, wal.path(), Some(store))?;

            let p2p_features = vec![
                crate::proto::feature::CONVO_RAFT.to_owned(),
                crate::proto::feature::P2P_TRANSPORT_V1.to_owned(),
                crate::proto::feature::CONVO_LIVENESS.to_owned(),
            ];
            let no_p2p = vec![
                crate::proto::feature::CONVO_RAFT.to_owned(),
                crate::proto::feature::CONVO_LIVENESS.to_owned(),
            ];
            let no_live = vec![
                crate::proto::feature::CONVO_RAFT.to_owned(),
                crate::proto::feature::P2P_TRANSPORT_V1.to_owned(),
            ];

            // 1. Active monitoring guard matrix:
            anyhow::ensure!(
                !mark_peer_unreachable_unless_monitored(&mgr, &peer_direct, &p2p_features, Some((&local, &quic_live))),
                "direct P2P + liveness peer must skip raw-QUIC peer_unreachable"
            );
            anyhow::ensure!(
                !mark_peer_unreachable_unless_monitored(&mgr, &peer_monitored, &p2p_features, Some((&local, &quic_live))),
                "liveness::Shared::monitors peer must skip raw-QUIC peer_unreachable"
            );
            anyhow::ensure!(
                mark_peer_unreachable_unless_monitored(&mgr, &peer_direct, &no_p2p, Some((&local, &quic_live))),
                "peer missing P2P_TRANSPORT_V1 must still call peer_unreachable"
            );
            anyhow::ensure!(
                mark_peer_unreachable_unless_monitored(&mgr, &peer_direct, &no_live, Some((&local, &quic_live))),
                "peer missing CONVO_LIVENESS must still call peer_unreachable"
            );
            anyhow::ensure!(
                mark_peer_unreachable_unless_monitored(&mgr, &peer_direct, &p2p_features, Some(("other-node", &quic_live))),
                "mismatched PeerQuic node_name must still call peer_unreachable"
            );
            anyhow::ensure!(
                mark_peer_unreachable_unless_monitored(&mgr, &peer_direct, &p2p_features, Some((&local, &quic_no_liveness))),
                "PeerQuic without liveness must still call peer_unreachable"
            );
            anyhow::ensure!(
                mark_peer_unreachable_unless_monitored(&mgr, &peer_unmon, &p2p_features, Some((&local, &quic_live))),
                "unmonitored peer (!has_direct && !monitors) must still call peer_unreachable"
            );

            // 2. Directory reconciliation (`reconcile_convo_raft_directory`):
            //    - `!r.connected` skips `peer_unreachable` for actively monitored P2P+liveness peers,
            //      and STILL calls it for legacy peers;
            //    - `!eligible(r)` (outpost / stale / missing CONVO_RAFT) ALWAYS calls `peer_unreachable`
            //      even if actively monitored!
            //    - `complete == false` skips `peer_unreachable` for absent actively monitored peer;
            //      `complete == true` calls `forget_member`.
            let direct_info = RunnerInfo {
                name: peer_direct.clone(),
                connected: true,
                reach: true,
                fingerprint: Some(id_direct.fingerprint.clone()),
                features: p2p_features.clone(),
                ..Default::default()
            };
            let legacy_info = RunnerInfo {
                name: peer_legacy.clone(),
                connected: true,
                reach: true,
                fingerprint: Some(id_legacy.fingerprint.clone()),
                features: no_live.clone(),
                ..Default::default()
            };
            let prev = Some((Instant::now(), vec![direct_info.clone(), legacy_info.clone()]));

            // Case A: partial directory (`complete == false`) omitting `peer_direct` (monitored) and `peer_legacy` (legacy):
            let (unreach_a, forgot_a) = reconcile_convo_raft_directory(
                &local,
                &mgr,
                &[],
                prev.clone(),
                None,
                None,
                false,
                Some((&local, &quic_live)),
            );
            anyhow::ensure!(
                unreach_a == 1 && forgot_a == 0,
                "partial directory must skip peer_unreachable for monitored peer_direct and call it only for legacy: ({unreach_a}, {forgot_a})"
            );

            // Case B: complete directory (`complete == true`) omitting both -> calls `forget_member` for both!
            let (_, forgot_b) = reconcile_convo_raft_directory(
                &local,
                &mgr,
                &[],
                prev,
                None,
                None,
                true,
                Some((&local, &quic_live)),
            );
            anyhow::ensure!(forgot_b == 2, "complete directory must forget both absent peers: {forgot_b}");

            // Case C: `!r.connected` (eligible monitored) vs `!eligible` (outpost monitored) vs `!r.connected` (legacy):
            let mut disc_monitored = direct_info.clone();
            disc_monitored.connected = false;
            let mut inelig_monitored = direct_info;
            inelig_monitored.labels = vec![crate::proto::OUTPOST_LABEL.to_owned()];
            let mut disc_legacy = legacy_info;
            disc_legacy.connected = false;
            let (unreach_c1, _) = reconcile_convo_raft_directory(
                &local,
                &mgr,
                &[disc_monitored],
                None,
                None,
                None,
                false,
                Some((&local, &quic_live)),
            );
            anyhow::ensure!(unreach_c1 == 0, "disconnected actively monitored peer must skip peer_unreachable: {unreach_c1}");
            let (unreach_c2, _) = reconcile_convo_raft_directory(
                &local,
                &mgr,
                &[inelig_monitored, disc_legacy],
                None,
                None,
                None,
                false,
                Some((&local, &quic_live)),
            );
            anyhow::ensure!(
                unreach_c2 == 2,
                "!eligible monitored peer and disconnected legacy peer must both call peer_unreachable: {unreach_c2}"
            );

            // 3. Full `reach::node::start` test verifying `sync_quic_peers` retains BOTH `routes`
            //    AND `PeerCaps` on `complete == false`, and evicts both on `complete == true`!
            let node_dir = tempfile::tempdir()?;
            let mut cfg = Config::for_runner(&format!("k1-sync-a-{}", crate::util::new_id()), node_dir.path(), true);
            cfg.sense = false;
            cfg.direct_quic = true;
            let (handle, out_rx) = start(cfg)?;
            handle.feed(In::Server(true)).await;

            let peer_b_name = "k1-sync-b".to_owned();
            let id_b = e2e::Identity::load_or_create(&node_dir.path().join("id-b"), &peer_b_name)?;
            let full_features = crate::proto::feature::all();
            let info_b = RunnerInfo {
                name: peer_b_name.clone(),
                hostname: peer_b_name.clone(),
                connected: true,
                reach: true,
                fingerprint: Some(id_b.fingerprint.clone()),
                reach_version: Some(super::wire::VERSION),
                features: full_features,
                quic_addrs: vec!["127.0.0.1:9566".to_owned()],
                ..Default::default()
            };
            let reply_queue = Arc::new(parking_lot::Mutex::new(std::collections::VecDeque::from([
                serde_json::json!({ "runners": [info_b], "server_peer": null, "complete": true }),
                serde_json::json!({ "runners": [], "server_peer": null, "complete": false }),
                serde_json::json!({ "runners": [], "server_peer": null, "complete": true }),
            ])));
            let rq = Arc::clone(&reply_queue);
            let h_pump = handle.clone();
            let pump = crate::rt::spawn(async move {
                while let Ok(msg) = out_rx.recv().await {
                    if let AgentMsg::ReachAsk { req, .. } = msg {
                        let answer = rq.lock().pop_front();
                        if let Some(answer) = answer {
                            let _ = h_pump.feed(In::Answer { req, answer }).await;
                        }
                    }
                }
            });

            // Snapshot 1 (`complete: true`): pins `k1-sync-b` route and PeerCaps.
            let _ = handle.directory().await?;
            anyhow::ensure!(handle.cached_members().contains_key(&peer_b_name));
            anyhow::ensure!(handle.has_direct(&peer_b_name));
            anyhow::ensure!(
                handle.state.peer_caps.load().get(&peer_b_name).is_some_and(|c| c.swim_detector_v1 && c.transport_v1),
                "initial directory must install PeerCaps for k1-sync-b"
            );

            // Snapshot 2 (`complete: false`, missing `k1-sync-b`): MUST retain BOTH route and PeerCaps!
            let _ = handle.start_directory("trigger-partial-refresh").await?;
            anyhow::ensure!(
                handle.cached_members().contains_key(&peer_b_name),
                "complete == false must retain prior route entry for absent pinned peer"
            );
            anyhow::ensure!(
                handle.state.peer_caps.load().get(&peer_b_name).is_some_and(|c| c.swim_detector_v1 && c.transport_v1),
                "complete == false must retain existing PeerCaps for absent pinned peer"
            );
            anyhow::ensure!(
                handle.has_direct(&peer_b_name),
                "complete == false must keep direct P2P monitoring alive in PeerQuic"
            );

            // Snapshot 3 (`complete: true`, missing `k1-sync-b`): MUST evict route and PeerCaps!
            let _ = handle.start_directory("trigger-complete-evict").await?;
            anyhow::ensure!(
                !handle.cached_members().contains_key(&peer_b_name),
                "complete == true must evict absent peer route"
            );
            anyhow::ensure!(
                !handle.state.peer_caps.load().contains_key(&peer_b_name),
                "complete == true must evict absent peer caps"
            );

            pump.abort();
            mgr.shutdown();
            Ok(())
        })
    }

    #[test]
    fn k4_fix_hub_restart_preserves_peer_caps_and_skips_peer_unreachable_on_live_p2p() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let node_dir = tempfile::tempdir()?;
            let local_name = format!("k4-restart-a-{}", crate::util::new_id());
            let mut cfg = Config::for_runner(&local_name, node_dir.path(), true);
            cfg.sense = false;
            cfg.direct_quic = true;
            let (handle, out_rx) = start(cfg)?;
            handle.feed(In::Server(true)).await;

            let peer_b = format!("k4-restart-b-{}", crate::util::new_id());
            let peer_stale = format!("k4-restart-stale-{}", crate::util::new_id());
            let id_b = e2e::Identity::load_or_create(&node_dir.path().join("id-b"), &peer_b)?;
            let id_stale = e2e::Identity::load_or_create(&node_dir.path().join("id-s"), &peer_stale)?;
            let full_features = crate::proto::feature::all();

            let b_connected = RunnerInfo {
                name: peer_b.clone(),
                hostname: peer_b.clone(),
                connected: true,
                reach: true,
                fingerprint: Some(id_b.fingerprint.clone()),
                reach_version: Some(super::wire::VERSION),
                features: full_features.clone(),
                quic_addrs: vec!["127.0.0.1:9577".to_owned()],
                ..Default::default()
            };
            // Simulated Hub restart: B hasn't reconnected to Hub yet (`connected: false`), so Hub
            // reports stripped/empty features and no `quic_addrs` (and stale peer marked stale).
            let b_restarted_hub_empty = RunnerInfo {
                name: peer_b.clone(),
                hostname: peer_b.clone(),
                connected: false,
                reach: false,
                fingerprint: Some(id_b.fingerprint.clone()),
                features: Vec::new(),
                quic_addrs: Vec::new(),
                ..Default::default()
            };
            let b_restarted_hub_partial = RunnerInfo {
                name: peer_b.clone(),
                hostname: peer_b.clone(),
                connected: false,
                reach: false,
                fingerprint: Some(id_b.fingerprint.clone()),
                features: vec![
                    crate::proto::feature::CONVO_RAFT.to_owned(),
                    crate::proto::feature::P2P_TRANSPORT_V1.to_owned(),
                    crate::proto::feature::P2P_DATAGRAM_V1.to_owned(),
                ],
                quic_addrs: Vec::new(),
                ..Default::default()
            };
            let stale_connected = RunnerInfo {
                name: peer_stale.clone(),
                hostname: peer_stale.clone(),
                connected: true,
                reach: true,
                fingerprint: Some(id_stale.fingerprint.clone()),
                features: full_features,
                quic_addrs: vec!["127.0.0.1:9578".to_owned()],
                ..Default::default()
            };
            let mut stale_now = stale_connected.clone();
            stale_now.stale = true;
            stale_now.connected = false;

            let reply_queue = Arc::new(parking_lot::Mutex::new(std::collections::VecDeque::from([
                serde_json::json!({ "runners": [b_connected, stale_connected], "server_peer": null, "complete": true }),
                serde_json::json!({ "runners": [b_restarted_hub_empty.clone(), stale_now.clone()], "server_peer": null, "complete": true }),
                serde_json::json!({ "runners": [b_restarted_hub_partial.clone()], "server_peer": null, "complete": true }),
                serde_json::json!({ "runners": [], "server_peer": null, "complete": true }),
            ])));
            let rq = Arc::clone(&reply_queue);
            let h_pump = handle.clone();
            let pump = crate::rt::spawn(async move {
                while let Ok(msg) = out_rx.recv().await {
                    if let AgentMsg::ReachAsk { req, .. } = msg {
                        let answer = rq.lock().pop_front();
                        if let Some(answer) = answer {
                            let _ = h_pump.feed(In::Answer { req, answer }).await;
                        }
                    }
                }
            });

            // 1. Initial complete directory pins `peer_b` and `peer_stale` with full PeerCaps.
            let _ = handle.directory().await?;
            let caps_1 = handle.state.peer_caps.load();
            anyhow::ensure!(
                caps_1.get(&peer_b).is_some_and(|c| c.transport_v1
                    && c.datagram_v1
                    && c.redirect_v1
                    && c.cas_chunks_v1
                    && c.swim_detector_v1
                    && c.raft_control_v1),
                "expected full PeerCaps after initial connect: {:?}",
                caps_1.get(&peer_b)
            );
            anyhow::ensure!(caps_1.contains_key(&peer_stale));
            anyhow::ensure!(handle.has_direct(&peer_b));

            // 2. Hub restart snapshot (`connected: false`, `features: []`, `complete: true`):
            //    `peer_b` MUST preserve ALL PeerCaps and direct route; `peer_stale` MUST purge!
            let _ = handle.start_directory("hub-restart-empty-features").await?;
            let caps_2 = handle.state.peer_caps.load();
            anyhow::ensure!(
                caps_2.get(&peer_b).is_some_and(|c| c.transport_v1
                    && c.datagram_v1
                    && c.redirect_v1
                    && c.cas_chunks_v1
                    && c.swim_detector_v1
                    && c.raft_control_v1),
                "Hub restart with !connected + empty features MUST preserve prior PeerCaps: {:?}",
                caps_2.get(&peer_b)
            );
            anyhow::ensure!(!caps_2.contains_key(&peer_stale), "stale peer must purge PeerCaps");
            anyhow::ensure!(handle.cached_members().contains_key(&peer_b));
            anyhow::ensure!(!handle.cached_members().contains_key(&peer_stale));
            anyhow::ensure!(handle.has_direct(&peer_b));

            // Verify `reconcile_convo_raft_directory` with preserved `PeerCaps` skips `peer_unreachable`
            // for `peer_b` even when Hub announces `!connected` with empty `features` (while `stale_now`
            // and `connected` `!eligible` outpost still call `peer_unreachable`).
            let wal = tempfile::tempdir()?;
            let (_sdir, store) = crate::convo::store::scratch()?;
            let mgr = crate::convo::raft::Manager::open(&local_name, wal.path(), Some(store))?;
            let quic = handle.quic.as_ref().ok_or_else(|| anyhow::anyhow!("missing PeerQuic"))?;
            anyhow::ensure!(quic.has_liveness() && quic.has_direct(&peer_b));

            let (unreach_b_empty, _) = reconcile_convo_raft_directory(
                &local_name,
                &mgr,
                &[b_restarted_hub_empty],
                None,
                None,
                Some(&*caps_2),
                true,
                Some((&local_name, quic)),
            );
            anyhow::ensure!(
                unreach_b_empty == 0,
                "live direct P2P peer with preserved PeerCaps must NEVER trigger peer_unreachable on Hub restart: {unreach_b_empty}"
            );

            // 3. Partial features from restarted Hub (`complete_reach_directory` synthesis): also preserves all bools!
            let _ = handle.start_directory("hub-restart-partial-features").await?;
            let caps_3 = handle.state.peer_caps.load();
            anyhow::ensure!(
                caps_3.get(&peer_b).is_some_and(|c| c.transport_v1
                    && c.datagram_v1
                    && c.swim_detector_v1
                    && c.raft_control_v1),
                "Hub restart with partial features MUST preserve swim_detector_v1/raft_control_v1: {:?}",
                caps_3.get(&peer_b)
            );
            let (unreach_b_partial, _) = reconcile_convo_raft_directory(
                &local_name,
                &mgr,
                &[b_restarted_hub_partial],
                None,
                None,
                Some(&*caps_3),
                true,
                Some((&local_name, quic)),
            );
            anyhow::ensure!(unreach_b_partial == 0);

            // Stale peer (even if in `prior_caps`) and connected outpost MUST still call `peer_unreachable`.
            let mut outpost_connected = RunnerInfo {
                name: peer_b.clone(),
                connected: true,
                reach: true,
                features: crate::proto::feature::all(),
                labels: vec![crate::proto::OUTPOST_LABEL.to_owned()],
                ..Default::default()
            };
            let (unreach_stale, _) = reconcile_convo_raft_directory(
                &local_name,
                &mgr,
                &[stale_now],
                None,
                None,
                Some(&*caps_3),
                false,
                Some((&local_name, quic)),
            );
            anyhow::ensure!(unreach_stale == 1, "stale peer must call peer_unreachable: {unreach_stale}");
            let (unreach_outpost, _) = reconcile_convo_raft_directory(
                &local_name,
                &mgr,
                std::slice::from_mut(&mut outpost_connected),
                None,
                None,
                Some(&*caps_3),
                false,
                Some((&local_name, quic)),
            );
            anyhow::ensure!(unreach_outpost == 1, "connected outpost must call peer_unreachable: {unreach_outpost}");

            // 4. Complete directory omitting `peer_b` evicts BOTH route and PeerCaps cleanly.
            let _ = handle.start_directory("hub-complete-evict").await?;
            anyhow::ensure!(!handle.cached_members().contains_key(&peer_b));
            anyhow::ensure!(!handle.state.peer_caps.load().contains_key(&peer_b));

            pump.abort();
            mgr.shutdown();
            Ok(())
        })
    }
}
