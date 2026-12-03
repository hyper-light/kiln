//! QUIC transport on hyper-raft's `hyper-transport` (mutual TLS, prioritised lanes) driven by
//! `hyper-rt-transport` on hyper-rt.
//!
//! The endpoint is sans-io and single-owner, so each endpoint lives on its own OS thread running a
//! one-shard hyper-rt `LocalRuntime` (packet handling never waits behind the HTTP shards) and
//! talks to the rest of kiln over bounded channels:
//!
//! ```text
//!   app ──Out──▶ [ net thread: Driver<Endpoint> ⇄ UDP ] ──NetEvent──▶ app
//! ```
//!
//! What comes in waits for the owner in order while the loop goes on taking the owner's sends and
//! driving its connections (the owner waiting on the loop while the loop waited on the owner was a
//! deadlock). Past as much as a connection's receive window, the loop holds its peers' lanes
//! (`Endpoint::hold_lane`): what they send waits in QUIC, whose flow control holds them back, until
//! the owner has taken all it holds.
//!
//! Frames refused with `LaneFull` wait in a bounded per-lane outbox and are sent again once the
//! lane says it has room (`Event::LaneRoom`), or as the connection drains. A failure or panic inside the loop ends that
//! incarnation; the thread rebuilds the endpoint on a fresh runtime and an agent re-dials. A dial
//! the owner asks for while connected, or elsewhere than the one in flight, starts over the same way.
//!
//! Every frame the loop lets go before the wire is counted, by lane and reason
//! (`crate::metrics::NetMetrics`, docs/wire.md "Loss below the channel"). A control frame is never
//! shed: a control lane whose queue is full means its peer is stuck, and the connection is closed
//! instead, so the channel's resume repairs what it carried. Other lanes shed their oldest frame.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use futures::FutureExt as _;
use hyper_rt::runtime::LocalRuntime;
use hyper_rt_transport::{Driver, Io};
use hyper_timing::{FailSlowConfig, FailSlowGrade, FailSlowGrader};
use hyper_transport::tls::{CertificateDer, Credentials, PrivateKeyDer, Tls};
use hyper_transport::{
    AdmissionLimits, AskQueue, Authenticated, Classes, Config, Directory, Endpoint, Event, Limits,
    LoadShedder, PeerId, RECEIVE_CHUNK, Refusal, ShedDecision, StreamCredit,
};

use crate::net_budget::Spares;
use crate::pki::Leaf;

/// The server is always peer 1 from an agent's point of view.
pub const SERVER_PEER: PeerId = 1;

/// Dirty Group 7: standard high-throughput TCP listen backlog (`SOMAXCONN` / 1024 on modern
/// Linux/macOS/Windows kernels, up from 128 which dropped SYN bursts under load).
pub const TCP_BACKLOG: u32 = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Class {
    Control,
    Interactive,
    Bulk,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Control,
    Term,
    Log,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Server,
    Agent,
}

pub struct Kiln;

impl Classes for Kiln {
    type Class = Class;
    type Kind = Kind;
    type Role = Role;
    const RANKS: u8 = 3;

    fn rank(class: Class) -> u8 {
        match class {
            Class::Control => 0,
            Class::Interactive => 1,
            Class::Bulk => 2,
        }
    }

    fn class_of(kind: Kind, _role: Role) -> Option<Class> {
        Some(match kind {
            Kind::Control => Class::Control,
            Kind::Term => Class::Interactive,
            Kind::Log => Class::Bulk,
        })
    }

    fn frame_bound(class: Class) -> u64 {
        match class {
            Class::Control | Class::Interactive => 1 << 20,
            Class::Bulk => 4 << 20,
        }
    }

    fn kind_code(kind: Kind) -> u16 {
        match kind {
            Kind::Control => 1,
            Kind::Term => 2,
            Kind::Log => 3,
        }
    }

    fn kind_of(code: u16) -> Option<Kind> {
        match code {
            1 => Some(Kind::Control),
            2 => Some(Kind::Term),
            3 => Some(Kind::Log),
            _ => None,
        }
    }
}

/// Bounded auto-expiry window for outbound overload shedding on the server QUIC link.
/// Refreshed on `overload::strain_changed()` and while strain persists; auto-clears if not renewed.
const OUTBOUND_SHED_WINDOW: Duration = Duration::from_secs(5);

/// Peer-median fail-slow grading parameters for multi-peer QUIC endpoints (server `net.rs` and P2P).
pub(crate) const FAIL_SLOW_CONFIG: FailSlowConfig = FailSlowConfig {
    window: Duration::from_secs(10),
    slow_ratio: (2, 1),
    stay_ratio: (3, 2),
    consecutive_windows: 3,
    min_samples: 5,
    min_peers: 3,
    max_peers: 4096,
};

/// Sampling cadence for `FailSlowGrader` (10 samples per 10 s window, safely above `min_samples = 5`).
const FAIL_SLOW_SAMPLE_INTERVAL: Duration = Duration::from_secs(1);

/// Lock-free telemetry counters updated on the net thread (zero locks on hot path; exported by K4).
static OUTBOUND_SHED_FRAMES: AtomicU64 = AtomicU64::new(0);
static FAIL_SLOW_SUSPECT_PEERS: AtomicU64 = AtomicU64::new(0);
static FAIL_SLOW_DRAIN_PEERS: AtomicU64 = AtomicU64::new(0);
static FAIL_SLOW_TRANSITIONS: AtomicU64 = AtomicU64::new(0);
static PATH_DEGRADED_PEERS: AtomicU64 = AtomicU64::new(0);
static PATH_DEGRADING_EVENTS: AtomicU64 = AtomicU64::new(0);
static PATH_PROGRESSING_EVENTS: AtomicU64 = AtomicU64::new(0);

/// Outbound frames immediately dropped by the two-stage hub QUIC `LoadShedder`.
pub fn outbound_shed_frames() -> u64 {
    OUTBOUND_SHED_FRAMES.load(Ordering::Relaxed)
}

/// Current number of server QUIC peers graded [`FailSlowGrade::Suspect`].
pub fn fail_slow_suspect_peers() -> u64 {
    FAIL_SLOW_SUSPECT_PEERS.load(Ordering::Relaxed)
}

/// Current number of server QUIC peers graded [`FailSlowGrade::Drain`].
pub fn fail_slow_drain_peers() -> u64 {
    FAIL_SLOW_DRAIN_PEERS.load(Ordering::Relaxed)
}

/// Total fail-slow grade transitions observed on the server QUIC endpoint.
pub fn fail_slow_transitions() -> u64 {
    FAIL_SLOW_TRANSITIONS.load(Ordering::Relaxed)
}

/// Current number of QUIC peers whose path reported `Event::Degrading` without `Event::Progressing`.
pub fn path_degraded_peers() -> u64 {
    PATH_DEGRADED_PEERS.load(Ordering::Relaxed)
}

/// Total `Event::Degrading` path signals observed on hub QUIC connections.
pub fn path_degrading_events() -> u64 {
    PATH_DEGRADING_EVENTS.load(Ordering::Relaxed)
}

/// Total `Event::Progressing` path recovery signals observed on hub QUIC connections.
pub fn path_progressing_events() -> u64 {
    PATH_PROGRESSING_EVENTS.load(Ordering::Relaxed)
}

fn atomic_saturating_sub(counter: &AtomicU64, delta: u64) {
    if delta == 0 {
        return;
    }
    let _ = counter.try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| Some(cur.saturating_sub(delta)));
}

/// Single-owner two-stage outbound-only load shedder for the hub QUIC transport.
///
/// Never installed on `Endpoint::set_load_shedder`, so inbound `Reading::Skipping` never discards
/// `LANE_CONVO`, `AgentMsg::Wire(Ack)`, `AgentMsg::Settled`, or `LANE_REACH`.
struct HubOutboundShedder {
    stage: u8,
    shedder: LoadShedder,
}

impl Default for HubOutboundShedder {
    fn default() -> Self {
        Self { stage: 0, shedder: LoadShedder::from_rank(2) }
    }
}

impl HubOutboundShedder {
    fn sync(&mut self, enabled: bool, level: u8, now: Instant) {
        if !enabled || level == 0 {
            if self.stage != 0 || self.shedder.active(now) {
                tracing::info!(
                    prev_stage = self.stage,
                    enabled,
                    level,
                    "hub QUIC outbound load shedding cleared"
                );
                self.stage = 0;
                self.shedder.clear();
            }
            return;
        }
        let target_stage = if level >= 2 { 2 } else { 1 };
        let min_rank = if target_stage >= 2 { 1 } else { 2 };
        if self.stage != target_stage {
            tracing::warn!(
                prev_stage = self.stage,
                stage = target_stage,
                min_rank,
                overload_level = level,
                "hub QUIC outbound load shedding armed (opt-in [server] shed)"
            );
            self.shedder = LoadShedder::from_rank(min_rank);
            self.stage = target_stage;
        }
        self.shedder.shed_for(now, OUTBOUND_SHED_WINDOW);
    }

    fn active(&self, now: Instant) -> bool {
        self.shedder.active(now)
    }

    fn expiry(&self) -> Option<Instant> {
        self.shedder.expiry()
    }

    /// Decide whether an outbound frame on `(lane, kind)` is admitted or shed at `now`.
    ///
    /// - `Kind::Control` (`Class::Control`, rank 0) is unconditionally exempt.
    /// - `LANE_CONTROL`, `LANE_REACH`, `LANE_CONVO`, and `LANE_FILES` are never shed.
    /// - Stage 1 (`from_rank(2)`) sheds outbound `Kind::Log` on sheddable job-log lanes only.
    /// - Stage 2 (`from_rank(1)`) adds outbound `LANE_TERM` interactive terminal output only.
    fn decide(&mut self, lane: u32, kind: Kind, now: Instant) -> ShedDecision {
        if !self.shedder.active(now) {
            self.shedder.expire(now);
            self.stage = 0;
            return ShedDecision::Admit;
        }
        match kind {
            Kind::Control => self.shedder.decide::<Kiln>(Class::Control, now),
            Kind::Log => {
                if matches!(
                    lane,
                    crate::proto::LANE_CONTROL
                        | crate::proto::LANE_REACH
                        | crate::proto::LANE_CONVO
                        | crate::proto::LANE_FILES
                ) {
                    return ShedDecision::Admit;
                }
                self.shedder.decide::<Kiln>(Class::Bulk, now)
            }
            Kind::Term => {
                if lane != crate::proto::LANE_TERM {
                    return ShedDecision::Admit;
                }
                self.shedder.decide::<Kiln>(Class::Interactive, now)
            }
        }
    }
}

/// Single-owner path degradation & peer-median fail-slow tracker for `net::run_loop`.
///
/// `FailSlowGrader` is enabled ONLY on server endpoints (never 1-peer agent links), while
/// `Event::Degrading`/`Event::Progressing` flags track live path degradation without closing
/// healthy connections.
struct ServerPathHealth {
    grader: Option<FailSlowGrader>,
    grades: HashMap<PeerId, FailSlowGrade>,
    names: HashMap<PeerId, Option<String>>,
    degraded: HashSet<PeerId>,
    suspect_count: u64,
    drain_count: u64,
}

impl ServerPathHealth {
    fn new(server: bool, now: Instant) -> Self {
        let grader = server.then(|| FailSlowGrader::new(FAIL_SLOW_CONFIG, now).ok()).flatten();
        Self {
            grader,
            grades: HashMap::new(),
            names: HashMap::new(),
            degraded: HashSet::new(),
            suspect_count: 0,
            drain_count: 0,
        }
    }

    fn on_degrading(&mut self, peer: PeerId, name: Option<&str>, epoch: u64) {
        if self.degraded.insert(peer) {
            PATH_DEGRADING_EVENTS.fetch_add(1, Ordering::Relaxed);
            PATH_DEGRADED_PEERS.fetch_add(1, Ordering::Relaxed);
        }
        tracing::warn!(
            peer,
            agent = ?name,
            epoch,
            "hub QUIC path degrading (4 unacknowledged PTOs); keeping connection open"
        );
    }

    fn on_progressing(&mut self, peer: PeerId, name: Option<&str>, epoch: u64) {
        if self.degraded.remove(&peer) {
            PATH_PROGRESSING_EVENTS.fetch_add(1, Ordering::Relaxed);
            atomic_saturating_sub(&PATH_DEGRADED_PEERS, 1);
        }
        tracing::info!(peer, agent = ?name, epoch, "hub QUIC path progressing again");
    }

    fn on_peer_gone(&mut self, peer: PeerId) {
        if self.degraded.remove(&peer) {
            atomic_saturating_sub(&PATH_DEGRADED_PEERS, 1);
        }
        if let Some(prev) = self.grades.remove(&peer) {
            self.adjust_grade_gauge(prev, FailSlowGrade::Healthy);
        }
        self.names.remove(&peer);
        if let Some(grader) = &mut self.grader {
            grader.remove_peer(peer);
        }
    }

    fn adjust_grade_gauge(&mut self, prev: FailSlowGrade, next: FailSlowGrade) {
        if prev == next {
            return;
        }
        match prev {
            FailSlowGrade::Healthy => {}
            FailSlowGrade::Suspect => {
                self.suspect_count = self.suspect_count.saturating_sub(1);
                atomic_saturating_sub(&FAIL_SLOW_SUSPECT_PEERS, 1);
            }
            FailSlowGrade::Drain => {
                self.drain_count = self.drain_count.saturating_sub(1);
                atomic_saturating_sub(&FAIL_SLOW_DRAIN_PEERS, 1);
            }
        }
        match next {
            FailSlowGrade::Healthy => {}
            FailSlowGrade::Suspect => {
                self.suspect_count = self.suspect_count.saturating_add(1);
                FAIL_SLOW_SUSPECT_PEERS.fetch_add(1, Ordering::Relaxed);
            }
            FailSlowGrade::Drain => {
                self.drain_count = self.drain_count.saturating_add(1);
                FAIL_SLOW_DRAIN_PEERS.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn sample_rtts(&mut self, now: Instant, samples: impl IntoIterator<Item = (PeerId, Option<String>, Duration)>) {
        let Some(grader) = &mut self.grader else {
            return;
        };
        let mut tracked: HashSet<PeerId> = self.grades.keys().copied().collect();
        for (peer, name, rtt) in samples {
            if let Some(n) = name {
                self.names.insert(peer, Some(n));
            } else {
                self.names.entry(peer).or_insert(None);
            }
            tracked.insert(peer);
            if rtt.is_zero() {
                continue;
            }
            let _ = grader.record(peer, rtt, now);
        }
        let _ = grader.evaluate(now);
        let median_ms = grader.last_summary().map_or(0.0, |s| s.peer_median_ns as f64 / 1e6);
        let mut changes = Vec::new();
        for peer in tracked {
            let next = grader.grade(peer).unwrap_or(FailSlowGrade::Healthy);
            let prev = self.grades.insert(peer, next).unwrap_or(FailSlowGrade::Healthy);
            if next != prev {
                let name = self.names.get(&peer).cloned().flatten();
                changes.push((peer, name, prev, next));
            }
        }
        for (peer, name, prev, next) in changes {
            self.adjust_grade_gauge(prev, next);
            FAIL_SLOW_TRANSITIONS.fetch_add(1, Ordering::Relaxed);
            if next > prev {
                tracing::warn!(
                    peer,
                    agent = ?name,
                    ?prev,
                    ?next,
                    median_ms,
                    "hub QUIC peer fail-slow grade degraded"
                );
            } else {
                tracing::info!(
                    peer,
                    agent = ?name,
                    ?prev,
                    ?next,
                    median_ms,
                    "hub QUIC peer fail-slow grade recovered"
                );
            }
        }
    }
}

impl Drop for ServerPathHealth {
    fn drop(&mut self) {
        atomic_saturating_sub(&PATH_DEGRADED_PEERS, u64::try_from(self.degraded.len()).unwrap_or(u64::MAX));
        atomic_saturating_sub(&FAIL_SLOW_SUSPECT_PEERS, self.suspect_count);
        atomic_saturating_sub(&FAIL_SLOW_DRAIN_PEERS, self.drain_count);
    }
}

/// Server-side directory: any certificate the TLS layer accepted was signed by the kiln CA, so it
/// is an enrolled agent. The peer id is derived from the certificate, and its SAN is the agent
/// name the session is bound to.
#[derive(Default)]
pub struct ServerBook {
    names: HashMap<PeerId, String>,
    revoked: std::collections::HashSet<String>,
    /// Each peer's key (its SPKI's SHA-256, hex), and the keys revoked (W27-R01): recorded in the
    /// store, loaded at start, so a restart keeps them and re-enrolling a name doesn't undo them.
    /// Each revoked key maps to its refusal: when, why and by whom (`revoked at ... (why, by who)`).
    keys: HashMap<PeerId, String>,
    revoked_keys: HashMap<String, String>,
    /// Certificates refused by their serial (hex), each with its refusal (W27-R01): a runner's from before machines'
    /// certificates held their role, once the runner took one in its role (docs/agentic.md W10), recorded in the store and
    /// loaded at start as the keys are.
    revoked_serials: HashMap<String, String>,
    /// The certificate each peer connected with, where it serves both sides (`crate::pki::LinkRole::BothSides`) and no
    /// recorded kind refused its key: a runner's from before machines' certificates held their role, which the server
    /// reissues in the runner's role over this link (docs/agentic.md W10).
    dual_usage: HashMap<PeerId, Vec<u8>>,
}

fn cert_name(der: &[u8]) -> Option<String> {
    crate::pki::cert_dns_name(der)
}

fn peer_of(der: &[u8]) -> PeerId {
    let h = crate::util::sha256_hex(der);
    let n = u64::from_str_radix(h.get(..16).unwrap_or("2"), 16).unwrap_or(2);
    n.max(2)
}

impl Directory for ServerBook {
    type Role = Role;

    fn identify(&mut self, a: &Authenticated<'_>) -> Option<(PeerId, Role)> {
        let der = a.certificate?;
        let name = cert_name(der)?;
        let key = crate::pki::key_sha256(der)?;
        if let Some(why) = self.revoked_keys.get(&key) {
            tracing::warn!(agent = %name, key = %key, "refused a revoked certificate: {why}");
            return None;
        }
        // A machine named as the server (a certificate from before machines couldn't be) is none.
        if self.revoked.contains(&name) || crate::pki::reserved(&name) {
            return None;
        }
        let serial = crate::pki::fingerprints_der(der).ok()?.serial;
        if let Some(why) = self.revoked_serials.get(&serial) {
            tracing::warn!(agent = %name, serial = %serial, "refused a superseded certificate: {why}");
            return None;
        }
        // The runner's role (docs/agentic.md W10): clientAuth alone. One serving both sides whose key no recorded kind
        // refused above (a holder's, a keeper's, a Slates fleet node's: `crate::identities::link_refusals`) is a runner's
        // from before machines' certificates held their role, taken until it's superseded and owed a reissue meanwhile.
        let role = crate::pki::link_role(der);
        if role == crate::pki::LinkRole::Neither {
            tracing::warn!(agent = %name, "refused a certificate not in a runner's role: its usages aren't a client's");
            return None;
        }
        let peer = peer_of(der);
        if role == crate::pki::LinkRole::BothSides {
            self.dual_usage.insert(peer, der.to_vec());
        } else {
            self.dual_usage.remove(&peer);
        }
        self.names.insert(peer, name);
        self.keys.insert(peer, key);
        Some((peer, Role::Agent))
    }

    fn server_name(&self, _peer: PeerId) -> Option<&str> {
        None
    }
}

pub struct AgentBook;

impl Directory for AgentBook {
    type Role = Role;

    fn identify(&mut self, a: &Authenticated<'_>) -> Option<(PeerId, Role)> {
        a.certificate.map(|_| (SERVER_PEER, Role::Server))
    }

    fn server_name(&self, peer: PeerId) -> Option<&str> {
        (peer == SERVER_PEER).then_some(crate::pki::SERVER_NAME)
    }
}

/// The TLS exporter label (RFC 8446 §7.5) of a connection's binding ([`NetEvent::Connected`]).
pub const BINDING_LABEL: &[u8] = b"EXPORTER-kiln-transport-binding";

/// What this end of a connection's TLS 1.3 handshake negotiated, as rustls has it (hyper-transport's
/// `Endpoint::negotiated`): its cipher suite and key exchange group, which each end of a link between the server and a
/// runner says on kiln's API (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d, step 34; its provider, `LINK_PROVIDER`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Secured {
    pub suite: hyper_quic::rustls::CipherSuite,
    pub group: hyper_quic::rustls::NamedGroup,
}

impl Secured {
    /// As kiln's API says it, as reach's links say theirs (`crate::reach::e2e::Tls::negotiated`): rustls's names of
    /// its suite and group.
    pub fn said(self) -> kiln_ci::facts::Negotiated {
        kiln_ci::facts::Negotiated { suite: format!("{:?}", self.suite), group: format!("{:?}", self.group) }
    }
}

/// Commands into the net thread.
#[derive(Debug)]
pub enum Out {
    Frame { peer: PeerId, lane: u32, kind: Kind, data: Vec<u8> },
    Disconnect { peer: PeerId },
    Revoke { name: String },
    /// Accept that agent name again (an admin approved a new machine under it).
    Unrevoke { name: String },
    /// Refuse certificates for these keys (SPKI SHA-256, hex) from now on, and drop the peers
    /// connected with them (W27-R01). Never undone: a machine enrolling again has a new key. `why`
    /// is the refusal said for each (`crate::identities::refusal`).
    RevokeKeys { keys: Vec<String>, why: String },
    /// Refuse certificates with these serials (hex) from now on (W27-R01): a runner's from before machines' certificates
    /// held their role, once the runner took one in its role (docs/agentic.md W10). A peer connected with one stays: the
    /// key is the runner's own, and its next connection presents the new certificate. `why` is the refusal said.
    RevokeSerials { serials: Vec<String>, why: String },
    /// Agent side: present `leaf` on every connection made from now on, the endpoint's rebuilds included (a certificate
    /// the server reissued in the runner's role, docs/agentic.md W10); `taken` answers whether the endpoint took it up.
    Leaf { leaf: Leaf, taken: futures::channel::oneshot::Sender<Result<(), String>> },
    /// Agent side: dial the server.
    Connect { addr: SocketAddr },
    /// A test build's fault (`crate::runner::chaos`: `shed=`, `twice=`, `late=`): frames dropped,
    /// sent twice or sent late as [`Shed`] says, from now on, beside the faults said before.
    Shed(Shed),
    /// A test build's seed (`crate::runner::chaos`, `seed=`): the faults said after it pick other
    /// frames than they would without it (each seed its own, the same each run).
    Seed(u64),
    /// What the endpoint measures now, answered on the loop's next turn ([`NetHandle::sample`]).
    Sample {
        reply: std::sync::mpsc::SyncSender<QuicSample>,
    },
    /// A test build's copy (`crate::runner::chaos`, `copy=`): every frame sent from now on is
    /// appended to this file as it's handed below the channel, before any fault (W27-R02).
    Copy(std::path::PathBuf),
    /// A frame that may carry a credential's value or a sign-in's tokens (a run's ask of its server's run-lease broker,
    /// or its answer: `crate::secrets::lessor`), sent as [`Out::Frame`] is, its bytes wiped as the net thread lets go
    /// of them: once the endpoint has taken its copy, shed, or forgotten with its peer ([`Queued`]).
    Wiped { peer: PeerId, lane: u32, kind: Kind, data: Vec<u8> },
}

/// About one frame in `every` of `lane` (of those whose first byte, a message's variant, is
/// `variant`, when it says) done to as `act` says before the wire: what goes wrong below the
/// channel. Which ones is a seeded draw, not every `every`th: a fixed period could fall on the
/// same item of each resend, as no real fault does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shed {
    pub lane: u32,
    pub variant: Option<u8>,
    pub every: u64,
    pub act: Act,
}

impl Shed {
    /// This rule as the sender of an enum of `variants` variants does it: an `unknown` fault's index
    /// one past them (in a byte: a postcard varint below 128).
    pub fn past(mut self, variants: usize) -> Shed {
        if let Act::Unknown(_) = self.act {
            self.act = Act::Unknown(u8::try_from(variants).unwrap_or(u8::MAX).min(127));
        }
        self
    }
}

/// What follows a frame's variant index once [`garble`] mangles it: ten bytes of 0xff. No message
/// of `AgentMsg`'s or `ServerMsg`'s reads as them (no varint ends in them, no bool, option or enum
/// has one as its tag, and one with no fields has them left over), so a mangled frame is always
/// malformed, never another message (`net::tests`).
pub const MANGLED: [u8; 10] = [0xff; 10];

/// `data` made unreadable as `draw` picks: cut short, bytes added after it, or what follows its
/// first byte (its variant index) mangled ([`MANGLED`]). Each can't be read: none is another
/// message its receiver would take.
fn garble(data: &mut Vec<u8>, draw: u64) {
    match draw % 3 {
        0 => data.truncate(data.len() / 2),
        1 => data.extend_from_slice(&[0xde, 0xad, 0xbe]),
        _ => {
            data.truncate(1);
            data.extend_from_slice(&MANGLED);
        }
    }
}

/// A test build's mark on a frame its faults made unreadable ([`Act::Unknown`], [`Act::Garble`]),
/// ahead of it on the wire. Its reader (a test build too, `crate::proto::read`) takes it off and
/// says the frame came, as it reads it, so a lab counts what came against what was refused
/// (`tests/wire_lab.rs`). No frame kiln sends begins with it: postcard never writes 0xff then 0x00.
pub const MARK: [u8; 8] = [0xff, 0x00, b'u', b'n', b'r', b'e', b'a', b'd'];

/// `frame` without its [`MARK`] when it came with one, said: a frame made unreadable, which its
/// reader is about to refuse.
#[cfg(any(test, feature = "chaos"))]
pub fn unmarked(frame: &[u8]) -> &[u8] {
    match frame.strip_prefix(&MARK) {
        Some(rest) => {
            tracing::warn!("chaos: an unreadable frame came");
            rest
        }
        None => frame,
    }
}

/// What a test build's fault does to a frame it picks ([`Shed`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Act {
    /// Dropped, counted as `chaos`: a frame lost below the channel.
    #[default]
    Drop,
    /// Sent twice.
    Twice,
    /// Held back and sent after the next frame on its lane, or once [`LATE_FOR`] passes with
    /// none: frames out of order.
    Late,
    /// Its first byte, its message's variant index, made this one: one past what its sender's enum
    /// has, a kind its receiver doesn't know (docs/wire.md, "What can't be read"). 0 until
    /// [`Shed::past`] says whose enum.
    Unknown(u8),
    /// Cut short, given bytes after it, or what follows its variant index mangled, as the same draw
    /// says: a frame that can't be read.
    Garble,
}

/// How long a frame sent late waits for the next on its lane, at the most.
pub const LATE_FOR: Duration = Duration::from_millis(20);

/// What a node's QUIC endpoint measures now ([`NetHandle::sample`]): its own counts, and each
/// connected peer's path and connection, as hyper-transport and hyper-quic keep them.
#[derive(Clone, Debug, Default)]
pub struct QuicSample {
    /// Connections held, in any state.
    pub connections: u64,
    /// Exchanges (a message each way, each on a stream) open.
    pub exchanges: u64,
    /// Streams a peer opened past a bound, refused, since the endpoint was made.
    pub streams_refused: u64,
    /// Lane frames skipped because their class or the budget could not take them, since then.
    pub frames_dropped: u64,
    /// Endpoint responses dropped at their bound, since then.
    pub responses_dropped: u64,
    /// Frames whose buffer no spare held, allocated or grown on the net thread, since then (goal 11's audit,
    /// row B22: `crate::net_budget::Spares::fresh`).
    pub frames_allocated: u64,
    /// Each peer with a connection: its name, its path now and what its connection counted.
    pub peers: Vec<PeerSample>,
}

/// A connected peer's path now and what its connection counted since it began.
#[derive(Clone, Debug)]
pub struct PeerSample {
    /// Its name: a runner's, or `server` for an agent's one peer.
    pub name: String,
    pub path: hyper_transport::PathFacts,
    pub conn: hyper_quic::ConnectionStats,
}

/// The peers a directory knows by name.
trait Named {
    fn each(&self, f: &mut dyn FnMut(PeerId, &str));
}

impl Named for ServerBook {
    fn each(&self, f: &mut dyn FnMut(PeerId, &str)) {
        for (peer, name) in &self.names {
            f(*peer, name);
        }
    }
}

impl Named for AgentBook {
    fn each(&self, f: &mut dyn FnMut(PeerId, &str)) {
        f(SERVER_PEER, "server");
    }
}

/// What `ep` measures now: its counts, and each named peer it has a connection to.
fn sample<D: Directory<Role = Role> + Named>(ep: &Endpoint<Kiln, Spares, D>) -> QuicSample {
    let st = ep.stats();
    let mut out = QuicSample {
        connections: st.connections as u64,
        exchanges: st.exchanges as u64,
        streams_refused: st.streams_refused,
        frames_dropped: st.frames_dropped,
        responses_dropped: st.responses_dropped,
        frames_allocated: ep.budget().fresh(),
        peers: Vec::new(),
    };
    ep.directory().each(&mut |peer, name| {
        if let (Some(path), Some(conn)) = (ep.path(peer), ep.connection_stats(peer)) {
            out.peers.push(PeerSample { name: name.to_owned(), path, conn });
        }
    });
    out
}

/// Events out of the net thread.
#[derive(Debug)]
pub enum NetEvent {
    /// `binding`: the connection's TLS exporter value under [`BINDING_LABEL`], the same at both
    /// ends of one connection and unknowable to anyone else (see `crate::tunnel`). `secured`: what
    /// this end's TLS negotiated ([`Secured`]), none before its handshake has chosen both. `dual_usage`: the server side's
    /// word that the peer connected with a certificate serving both sides, a runner's from before machines' certificates
    /// held their role, owed a reissue in the runner's role (DER; docs/agentic.md W10).
    Connected { peer: PeerId, name: Option<String>, binding: Option<[u8; 32]>, secured: Option<Secured>, dual_usage: Option<Vec<u8>> },
    Closed { peer: PeerId, reason: String },
    Unreachable { peer: PeerId, reason: String },
    /// `at`: when the network thread took it off the link, so the hub can say how long it waited
    /// before it was handled (`kiln_route_wait_seconds{class="runner"}`, `crate::route_latency`).
    Frame { peer: PeerId, lane: u32, kind: Kind, data: Vec<u8>, at: std::time::Instant },
}

#[derive(Clone)]
pub struct NetHandle {
    tx: crate::memory::queue::Sender<Out>,
}

impl NetHandle {
    /// Queue a frame; waits when the net thread is saturated (back-pressure).
    pub async fn send(&self, peer: PeerId, lane: u32, kind: Kind, data: Vec<u8>) -> bool {
        self.tx.send(Out::Frame { peer, lane, kind, data }).await.is_ok()
    }

    /// Queue without waiting; returns false when full (callers drop or retry).
    pub fn try_send(&self, peer: PeerId, lane: u32, kind: Kind, data: Vec<u8>) -> bool {
        self.tx.try_send(Out::Frame { peer, lane, kind, data }).is_ok()
    }

    /// [`NetHandle::send`] of a frame that may carry a credential's value or a sign-in's tokens ([`Out::Wiped`]): its
    /// bytes wiped as the net thread lets go of them.
    pub async fn send_wiped(&self, peer: PeerId, lane: u32, kind: Kind, data: Vec<u8>) -> bool {
        self.tx.send(Out::Wiped { peer, lane, kind, data }).await.is_ok()
    }

    pub async fn command(&self, out: Out) -> bool {
        self.tx.send(out).await.is_ok()
    }

    /// Agent side: present `leaf` on every connection made from now on, the endpoint's rebuilds included (a certificate the
    /// server reissued in the runner's role, docs/agentic.md W10); the endpoint's word on whether it took it up.
    pub async fn renew_leaf(&self, leaf: Leaf) -> Result<(), String> {
        let (taken, answer) = futures::channel::oneshot::channel();
        if !self.command(Out::Leaf { leaf, taken }).await {
            return Err("the net thread is gone".to_owned());
        }
        answer.await.map_err(|_| "the net thread ended before it answered".to_owned())?
    }

    /// A handle with no net thread behind it, whose commands a test reads off the queue it's given (runner-fan: what a
    /// runner's session loop sends its server).
    #[cfg(test)]
    pub(crate) fn detached() -> (Self, crate::memory::queue::Receiver<Out>) {
        let (tx, rx) = crate::memory::queue::bounded::<Out>(&crate::memory::owners::NET_OUT, OUT_BYTES);
        (Self { tx }, rx)
    }

    /// What the endpoint measures now (its counts, each peer's path and connection), asked of the
    /// net thread and answered on its next turn; none if it does not answer `within`. Blocks: for a
    /// thread of its own, never the runtime's.
    pub fn sample(&self, within: Duration) -> Option<QuicSample> {
        let (reply, answer) = std::sync::mpsc::sync_channel(1);
        self.tx.try_send(Out::Sample { reply }).ok()?;
        answer.recv_timeout(within).ok()
    }
}

/// What making messages' frames takes, a byte a unit ([`send_made`]): learned from this process's own makes, on its shards
/// and on the compute pool, as a runner frame's read is (`kiln_http::turn::Costs`; goal 9, plan 01a1a87b2cec steps 3 and
/// 5). Consts-audit R2: it was rt9's slowest seen, half a mebibyte in 1.4 ms, fixed in code, and a batch was made where it
/// was up to what that made within a slow poll (100 µs): 37,449 bytes; then RFC 6298's smoothing, gains no measurement
/// picked. Making a frame copies a message's bytes as postcard writes them, alike for the cluster group's and observe's:
/// one for both.
pub(crate) static MADE: kiln_http::turn::Costs = kiln_http::turn::Costs::nothing_yet();

/// The messages `out` gives, sent in the order it gives them, each message's frames in theirs (goal 9, plan
/// 01a1a87b2cec step 3): each routed where it comes in (`route`: the peer it goes to and what its frames are made of;
/// none, and it's dropped), its frames made (`make`), and each handed to `send`. A frame is a copy of its message's
/// bytes as postcard writes them, up to half a mebibyte (the cluster group's and observe's lanes), which made on a
/// shard held it 0.3 to 1.4 ms on the CPU in a poll (rt9's lab: the server's cluster and observe loops): a batch of
/// messages is made where it is where that's expected to fit a turn (the shard's quantum) and to cost no more than handing
/// it to the compute pool and back, by what `weigh` says its messages copy at what `costs` learned they cost
/// (`crate::wire::payload::on_shard`, `crate::rt::Sides`), its turn ended first if that wouldn't fit what's left of
/// it (`rt::Turns::before`), else on the compute pool;
/// either way what it took teaches `costs` (goal 9, plan 01a1a87b2cec step 5; consts-audit R2). The messages waiting
/// behind one are taken with it while the loop's turn lasts, and between sends the shard is given up once the turn is
/// over, whether or not other work wants it (`rt::Turns::end`), so each of its polls ends within the quantum. Returns
/// once `out` is closed and empty. `out` is `crate::memory::queue`'s, whose waits take no lock (goal 5, plan
/// 01a1a59c2aae, its top goal: an async-channel's took event-listener's `Mutex`).
pub(crate) async fn send_made<M, X, F, S, Fut>(out: &crate::memory::queue::Receiver<M>, mut route: impl FnMut(M) -> Option<(PeerId, X)>, weigh: impl Fn(&X) -> usize, costs: &kiln_http::turn::Costs, make: F, mut send: S)
where
    X: Send + 'static,
    F: Fn(X) -> Vec<Vec<u8>> + Send + Sync + 'static,
    S: FnMut(PeerId, Vec<u8>) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let make = Arc::new(make);
    let mut turns = crate::rt::Turns::new();
    loop {
        // One waiting already goes on in this turn; one waited for starts a turn afresh, the wait having given the
        // shard to its other work (as `rt::Turns::next` takes a queue's).
        let first = match out.try_recv() {
            Ok(m) => m,
            Err(async_channel::TryRecvError::Closed) => return,
            Err(async_channel::TryRecvError::Empty) => match out.recv().await {
                Ok(m) => {
                    turns = crate::rt::Turns::new();
                    m
                }
                Err(_) => return,
            },
        };
        let mut batch = Vec::new();
        // What making the batch's frames copies.
        let mut bytes = 0usize;
        let mut next = Some(first);
        while let Some(m) = next.take() {
            if let Some((peer, x)) = route(m) {
                bytes = bytes.saturating_add(weigh(&x));
                batch.push((peer, x));
            }
            if !turns.over() {
                next = out.try_recv().ok();
            }
        }
        if !batch.is_empty() {
            let len = u64::try_from(bytes).unwrap_or(u64::MAX);
            let made = match crate::wire::payload::on_shard(costs, len, crate::rt::Sides::here()) {
                // Within a turn and no dearer here than the pool's round trip: made where it is, its turn ended first where it
                // won't fit what's left.
                Some(expected) => {
                    turns.before(expected).await;
                    // Its cost to the thread, as a frame's read is learned (`crate::wire::payload`'s `timed`; goal 9, plan
                    // 01a1a87b2cec step 5): a loaded host's preemptions left out.
                    let (made, spent) = hyper_rt::futures::spent(|| batch.into_iter().map(|(peer, x)| (peer, (*make)(x))).collect::<Vec<_>>());
                    costs.learn(len, spent.compute_cost_ns());
                    Ok(made)
                }
                None => {
                    let make = Arc::clone(&make);
                    // Each message's making timed where it's made, on the pool's thread: the batch's, summed, teaches the
                    // rate as one made here does, its waits for the pool left out.
                    let made = crate::rt::compute_map(batch, move |(peer, x)| {
                        let (frames, spent) = hyper_rt::futures::spent(|| (*make)(x));
                        (peer, frames, spent.compute_cost_ns())
                    })
                    .await;
                    // The wait for the pool ended the poll: the sends start a turn of their own.
                    turns = crate::rt::Turns::new();
                    made.map(|made| {
                        costs.learn(len, made.iter().map(|(_, _, ns)| *ns).fold(0, u64::saturating_add));
                        made.into_iter().map(|(peer, frames, _)| (peer, frames)).collect::<Vec<_>>()
                    })
                }
            };
            match made {
                Ok(made) => {
                    for (peer, frames) in made {
                        for frame in frames {
                            send(peer, frame).await;
                            turns.end().await;
                        }
                    }
                }
                // A job that unwound (a bug where they're made): its messages are lost, as a link that drops them
                // loses them, and their senders' own repair sends what's needed again.
                Err(e) => tracing::warn!(error = %format!("{e:#}"), "messages' frames weren't made: dropped"),
            }
        }
        turns.end().await;
    }
}

/// Per-peer, per-lane frames refused with `LaneFull`, bounded.
const OUTBOX_FRAMES: usize = 8192;

/// A runner's connection's receive window (`Limits::window_ceiling`): the most of the server's bytes its transport lets
/// be unread at once (QUIC's flow control, RFC 9000 §4.1). The net thread's queues are bounded by it ([`EVENTS_BYTES`],
/// [`OUT_BYTES`]). The server's window is a share of what it may hold instead ([`window`]).
pub const WINDOW: u64 = 64 << 20;

/// A connection's receive window (`Limits::window_ceiling`) as the endpoint is made: the server's, a share of what it may
/// hold (`crate::memory::room`; join-burst, item 1: each runner's connection a share, beside a share for each buffer
/// runners' bytes wait in), and never under QUIC's first window (RFC 9002 §7.2), which the transport takes no ceiling
/// below; a runner's, [`WINDOW`]. The endpoint keeps it while it lives: what's past it of a peer's waits with the peer.
pub fn window(server: bool) -> u64 {
    if server { window_of(crate::memory::room::share()) } else { WINDOW }
}

/// The server's receive window for a share of `share` bytes ([`window`]): the share, never under QUIC's first window.
pub fn window_of(share: usize) -> u64 {
    u64::try_from(share).unwrap_or(u64::MAX).max(hyper_transport::initial_window(hyper_transport::MIN_DATAGRAM))
}

pub fn limits(server: bool) -> Limits {
    let window = window(server);
    Limits {
        admission: AdmissionLimits {
            pending: if server { 512 } else { 8 },
            identities: if server { 4096 } else { 4 },
            connections: if server { 4096 } else { 4 },
            per_identity: 2,
        },
        streams_per_connection: 64,
        // kiln opens no exchanges (lanes only): every connection holds its streams from its
        // handshake, and the exchange table alone bounds what would wait for one.
        stream_credit: StreamCredit::Fixed,
        ask_queue: AskQueue::Table,
        // A handshake from an address not yet proven is answered with a Retry once half the
        // pending places are taken (RFC 9000 §8.1.2), as before: kiln's places are a count, not
        // derived from its memory.
        retry_bytes: None,
        exchanges: if server { 4096 } else { 256 },
        // Eight lanes kiln has always had, and `proto::LANE_STREAM` and `proto::LANE_PORTS` past
        // them (a peer opens one only when the other side announced it takes it).
        lanes_per_peer: 16,
        lane_window: 1024,
        max_head: 64 << 10,
        window_ceiling: window,
        serve_period: Duration::from_secs(2),
        idle_timeout: Duration::from_secs(10),
        keep_alive: Some(Duration::from_secs(2)),
        max_responses: 64,
        receive_chunks: usize::try_from(window).unwrap_or(usize::MAX) / RECEIVE_CHUNK + 1,
        // As every connection asked before the choice was its owner's: decimated, as Google QUIC's
        // receivers acknowledge (hyper-raft docs/transport.md §4k, §4ak).
        acknowledgement: hyper_transport::Acknowledgement::Decimated,
        // No forward erasure correction, as before it was offered (§4an).
        fec_window: None,
    }
}

fn credentials(ca_der: &[u8], leaf: &Leaf) -> anyhow::Result<Credentials> {
    use hyper_quic::rustls::pki_types::pem::PemObject as _;
    let chain = CertificateDer::pem_slice_iter(leaf.cert_pem.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| anyhow::anyhow!("leaf pem: {e:?}"))?;
    let key = PrivateKeyDer::from_pem_slice(leaf.key_pem.as_bytes())
        .map_err(|e| anyhow::anyhow!("key pem: {e:?}"))?;
    Ok(Credentials { chain, key, roots: vec![CertificateDer::from(ca_der.to_vec())] })
}

/// The provider of the links between kiln's server and its runners: hyper-quic's node provider, its hybrid
/// post-quantum key exchange groups as they are, narrowed to `TLS13_AES_256_GCM_SHA384` alone (kiln plan
/// 01a1cd8e862e7169a074db3d5fa33f3d, step 34: "all such communications should be AESGCM256 bidirectional
/// encrypted", Ada, 2026-11-11), as reach's links (`crate::reach::e2e`), Hex's and Shards' (its D239) are. A peer
/// that offers no AES-256-GCM, which TLS 1.3 asks every implementation to (RFC 8446 §9.1), finds no suite in common
/// and is refused at its handshake. QUIC's Initial packets keep AES-128-GCM under keys of the connection id (RFC 9001
/// §5), taken from aws-lc-rs's own table (`hyper_quic::crypto::rustls::initial_suite`), not from these suites.
static LINK_PROVIDER: std::sync::LazyLock<hyper_quic::rustls::crypto::CryptoProvider> = std::sync::LazyLock::new(|| hyper_quic::rustls::crypto::CryptoProvider {
    cipher_suites: vec![hyper_quic::rustls::crypto::aws_lc_rs::cipher_suite::TLS13_AES_256_GCM_SHA384],
    ..hyper_quic::crypto::rustls::node_provider().clone()
});

/// Mutual TLS from `credentials` as `hyper_transport::tls::Tls::mutual` makes it (TLS 1.3 alone; each side presents
/// its chain and takes only a certificate under the authority's roots; `hyper_transport::tls::ALPN`; the server side
/// only when `listen`), on [`LINK_PROVIDER`]. hyper-transport takes configurations a project builds and holds them to
/// its rules (early data off, a protocol named: its `tls` module).
fn link_tls(credentials: &Credentials, listen: bool) -> anyhow::Result<Tls> {
    use hyper_quic::rustls;
    let roots = || -> anyhow::Result<rustls::RootCertStore> {
        let mut roots = rustls::RootCertStore::empty();
        for root in &credentials.roots {
            roots.add(root.clone()).map_err(|e| anyhow::anyhow!("a root: {e}"))?;
        }
        anyhow::ensure!(!roots.is_empty(), "no roots to take a peer's certificate under");
        Ok(roots)
    };
    let server = if listen {
        let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(roots()?, &LINK_PROVIDER)
            .build()
            .map_err(|e| anyhow::anyhow!("client verifier: {e}"))?;
        let mut tls = rustls::ServerConfig::builder_with_provider(&LINK_PROVIDER)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| anyhow::anyhow!("TLS versions: {e}"))?
            .with_client_cert_verifier(verifier)
            .with_single_cert(credentials.chain.clone(), credentials.key.clone_key())
            .map_err(|e| anyhow::anyhow!("server identity: {e}"))?;
        tls.alpn_protocols = vec![hyper_transport::tls::ALPN.to_vec()];
        Some(tls)
    } else {
        None
    };
    let mut client = rustls::ClientConfig::builder_with_provider(&LINK_PROVIDER)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| anyhow::anyhow!("TLS versions: {e}"))?
        .with_root_certificates(roots()?)
        .with_client_auth_cert(credentials.chain.clone(), credentials.key.clone_key())
        .map_err(|e| anyhow::anyhow!("client identity: {e}"))?;
    client.alpn_protocols = vec![hyper_transport::tls::ALPN.to_vec()];
    Ok(Tls { server, client })
}

pub struct Spec {
    pub bind: SocketAddr,
    pub ca_der: Vec<u8>,
    pub leaf: Leaf,
    pub server: bool,
    /// Agent side: a dial with no answer in this long is abandoned and reported `Unreachable`.
    pub dial_deadline: Duration,
    /// Server side: the keys (SPKI SHA-256, hex) whose certificates are refused from the start
    /// (W27-R01, `crate::identities::revoked_keys`), each with its refusal.
    pub revoked_keys: Vec<(String, String)>,
    /// Server side: the certificates (serials, hex) refused from the start, each with its refusal: a runner's superseded
    /// in its role among them (docs/agentic.md W10, `crate::identities::link_refusals`).
    pub revoked_serials: Vec<(String, String)>,
}

/// How long an agent's dial may go unanswered (a server that is down, or not routable yet at
/// boot, drops the handshake silently; QUIC alone would keep the dial pending).
pub const DIAL_DEADLINE: Duration = Duration::from_secs(15);

/// The bytes of transport events a runner's net thread hands its owner (its loops, `crate::wire::fan`) at most
/// before it holds them itself (goal 11, plan 01a1a87b2e56 step 3): one connection's receive window ([`WINDOW`]),
/// what the net thread then holds itself before it holds its peer's lanes (`held_most`), so the owner's queue and
/// the net thread's together never hold more than two windows of what was sent. The server's net thread hands its
/// hub loops a share of what it may hold, and holds a share itself (`crate::memory::room`; join-burst, item 1).
/// Counted in bytes
/// ([`weight`]), never in events: 16,384 places of an event, made as the queue was, held 1.3 MB of an idle
/// server's heap (research 01a1a87b2e57, f10) and bounded nothing of the frames they carried.
pub const EVENTS_BYTES: usize = WINDOW as usize;

/// The bytes of commands (frames to send, mostly) waiting for the net thread, at most (goal 11, plan
/// 01a1a87b2e56 step 3): one connection's receive window ([`WINDOW`]), the most a peer takes unread, past
/// which whoever sends waits ([`NetHandle::send`]) or is told it's full ([`NetHandle::try_send`]). Its
/// 16,384 places took 0.9 MB of an idle server's heap made up front (research 01a1a87b2e57, f10).
pub const OUT_BYTES: usize = WINDOW as usize;

/// Starts a net thread, what comes in handed to `hand`: the loops that take it, one a shard (`crate::wire::fan`; goal 10,
/// plan 01a1a87b2dae step 4): the server's hub loops, a runner's (runner-fan: its one queue and loop went). Its commands
/// bounded at `out` bytes. Returns its command handle.
pub fn start_with(spec: Spec, out: usize, hand: Box<dyn Hand>) -> anyhow::Result<NetHandle> {
    // Validate the TLS material up front so misconfiguration fails loudly at startup.
    let _ = link_tls(&credentials(&spec.ca_der, &spec.leaf)?, spec.server).map_err(|e| anyhow::anyhow!("tls config: {e:#}"))?;
    let (tx, rx) = crate::memory::queue::bounded::<Out>(&crate::memory::owners::NET_OUT, out);
    let name = if spec.server { "kiln-net-server" } else { "kiln-net-agent" };
    std::thread::Builder::new().name(name.into()).spawn(move || thread_main(spec, rx, hand))?;
    Ok(NetHandle { tx })
}

/// An event being handed to the loop's owner: kept across turns of the loop, as a send dropped
/// before it's done loses what it carried. True once taken; false when the owner is gone.
pub type Handing = std::pin::Pin<Box<dyn std::future::Future<Output = bool>>>;

/// Who takes what the net thread hands over: the loops of its owner's that take it, each event to the loop that takes it
/// (`crate::wire::fan`; goal 10, plan 01a1a87b2dae step 4), the server's hub loops or a runner's (runner-fan).
pub trait Hand: Send {
    /// `ev`, handed over now if there's room for it; else its handing once there is, or none when
    /// whoever takes it is gone.
    fn hand(&mut self, ev: NetEvent) -> Result<(), Option<Handing>>;
}

/// What the net thread hands its events to, kept across its loop's incarnations: the thread's alone.
type Owner = std::rc::Rc<std::cell::RefCell<Box<dyn Hand>>>;

/// What an event takes of memory: its place and, a frame, its bytes.
fn weight(ev: &NetEvent) -> usize {
    std::mem::size_of::<NetEvent>().saturating_add(match ev {
        NetEvent::Frame { data, .. } => data.len(),
        NetEvent::Connected { name, dual_usage, .. } => name.as_ref().map_or(0, String::len).saturating_add(dual_usage.as_ref().map_or(0, Vec::len)),
        NetEvent::Closed { reason, .. } | NetEvent::Unreachable { reason, .. } => reason.len(),
    })
}

impl crate::memory::queue::Weigh for NetEvent {
    fn weight(&self) -> usize {
        weight(self)
    }
}

impl crate::memory::queue::Weigh for Out {
    /// Its place and what it carries: a frame's bytes, the names and keys it says.
    fn weight(&self) -> usize {
        std::mem::size_of::<Out>().saturating_add(match self {
            Out::Frame { data, .. } | Out::Wiped { data, .. } => data.len(),
            Out::Revoke { name } | Out::Unrevoke { name } => name.len(),
            Out::RevokeKeys { keys, why } => keys.iter().map(String::len).sum::<usize>().saturating_add(why.len()),
            Out::RevokeSerials { serials, why } => serials.iter().map(String::len).sum::<usize>().saturating_add(why.len()),
            Out::Leaf { leaf, .. } => leaf.cert_pem.len().saturating_add(leaf.key_pem.len()),
            Out::Copy(path) => path.as_os_str().len(),
            Out::Disconnect { .. } | Out::Connect { .. } | Out::Shed(_) | Out::Seed(_) | Out::Sample { .. } => 0,
        })
    }
}

/// What a net thread did, in its order, as a test reads it back (goal 10, plan 01a1a87b2dae step 5), with the
/// datagrams its driver had sent where a step says so.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// A receive turn's start, as its driver hands out the turn's first event.
    Turn(u64),
    /// The events it took off its driver.
    Received(usize),
    /// Events handed to the owner, at a hand-over that handed any.
    Handed(usize),
    /// A receive turn's sends starting.
    Sends(u64),
    /// A receive turn's sends made.
    Sent(u64),
}

/// The net threads whose steps a test reads, by the address their socket is bound to, named before they start.
#[cfg(test)]
static WATCHED: Mutex<Vec<SocketAddr>> = Mutex::new(Vec::new());

/// The watched net threads' steps, each with its address.
#[cfg(test)]
static STEPS: Mutex<Vec<(SocketAddr, Step)>> = Mutex::new(Vec::new());

/// Notes `step` of the net thread bound to `at` (none: not watched).
#[cfg(test)]
fn stamp(at: Option<SocketAddr>, step: Step) {
    if let Some(at) = at {
        STEPS.lock().unwrap_or_else(PoisonError::into_inner).push((at, step));
    }
}

/// Hands `held` to the owner in order: as many as it has room for, the next one waiting in
/// `handing` when it has no more. False when the owner is gone.
fn hand_over(owner: &Owner, held: &mut VecDeque<NetEvent>, held_bytes: &mut usize, handing: &mut Option<Handing>) -> bool {
    // Taken here alone, on this thread, and never across an await: what's held waits a turn should it be.
    let Ok(mut hand) = owner.try_borrow_mut() else { return true };
    while handing.is_none() {
        let Some(ev) = held.pop_front() else { break };
        *held_bytes = held_bytes.saturating_sub(weight(&ev));
        match hand.hand(ev) {
            Ok(()) => {}
            Err(Some(h)) => *handing = Some(h),
            Err(None) => return false,
        }
    }
    true
}

/// Holds lanes `first..lanes` for each of `peers`, or lets them go ([`Endpoint::hold_lane`]).
fn hold_lanes<B, D>(ep: &mut Endpoint<Kiln, B, D>, peers: impl Iterator<Item = PeerId>, first: u32, lanes: u32, hold: bool)
where
    B: hyper_transport::Budget<Class>,
    D: Directory<Role = Role>,
{
    for peer in peers {
        for lane in first..lanes {
            let _ = if hold { ep.hold_lane(peer, lane) } else { ep.release_lane(peer, lane) };
        }
    }
}

/// How one incarnation of the loop ended.
enum Exit {
    /// The command channel closed: the owner is gone.
    Closed,
    /// Start over on a fresh endpoint; `redial`: an agent dials its last address at once. `carry`:
    /// what the owner hasn't taken yet, for the next incarnation to hand it.
    Rebuild { redial: bool, carry: Carry },
}

/// What one incarnation of the loop hands the next (goal 3, plan 01a1a59c2a8e step 5): the events
/// the owner had no room for yet, in order, and the one being handed to it. A rebuild used to drop
/// them, and the dial's deadline waited for room to say it went unanswered: the loop took no command
/// while it waited (perf/api-pass's deadlock, in its last place).
#[derive(Default)]
struct Carry {
    held: VecDeque<NetEvent>,
    held_bytes: usize,
    handing: Option<Handing>,
}

impl Carry {
    /// `held` and `handing` as they stand, with `events` (this turn's, not yet held) after them.
    fn of(mut held: VecDeque<NetEvent>, mut held_bytes: usize, handing: Option<Handing>, events: &mut Vec<NetEvent>) -> Carry {
        for ev in events.drain(..) {
            held_bytes = held_bytes.saturating_add(weight(&ev));
            held.push_back(ev);
        }
        Carry { held, held_bytes, handing }
    }
}

fn thread_main(spec: Spec, rx: crate::memory::queue::Receiver<Out>, hand: Box<dyn Hand>) {
    let spec = Arc::new(spec);
    let owner: Owner = std::rc::Rc::new(std::cell::RefCell::new(hand));
    let last_dial: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));
    // The leaf it presents: the spec's, until the server reissues it in the runner's role (`Out::Leaf`); every
    // incarnation's endpoint is built with it.
    let leaf: Arc<Mutex<Leaf>> = Arc::new(Mutex::new(spec.leaf.clone()));
    // One shard: the loop, plus helpers for any wait polled under a foreign waker.
    let config = crate::rt::runtime_config(1, 1024);
    let mut backoff = Duration::from_millis(200);
    // What the last incarnation hadn't handed the owner yet: the next hands it first.
    let mut carry = Carry::default();
    loop {
        let started = Instant::now();
        // A fresh runtime per incarnation: whatever a failed loop left behind goes with it.
        let outcome = match LocalRuntime::new(&config) {
            Ok(mut local) => local
                .block_on(run_loop(Arc::clone(&spec), rx.clone(), std::rc::Rc::clone(&owner), Arc::clone(&last_dial), Arc::clone(&leaf), std::mem::take(&mut carry)))
                .map_err(|e| format!("{e}")),
            Err(e) => Err(format!("cannot start the net runtime: {e}")),
        };
        match outcome {
            Ok(Ok(Exit::Closed)) => return,
            Ok(Ok(Exit::Rebuild { redial, carry: next })) => {
                carry = next;
                if !redial {
                    *last_dial.lock().unwrap_or_else(PoisonError::into_inner) = None;
                }
                tracing::info!(redial, "rebuilding the QUIC endpoint");
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            Ok(Err(e)) => tracing::error!(error = %format!("{e:#}"), "net loop failed; rebuilding endpoint"),
            Err(e) => {
                // RootUnwound: the loop panicked (contained by hyper-rt).
                crate::metrics::global().panics_caught.inc();
                tracing::error!(error = %e, "net loop panicked; rebuilding endpoint");
            }
        }
        if started.elapsed() > Duration::from_secs(60) {
            backoff = Duration::from_millis(200);
        }
        std::thread::sleep(crate::sup::jitter(backoff));
        backoff = (backoff * 2).min(Duration::from_secs(10));
    }
}

/// An agent's dial to the server.
#[derive(Clone, Copy)]
enum Dial {
    Idle,
    Dialing { addr: SocketAddr, since: Instant },
    Connected,
}

type ServerDriver = Driver<Kiln, Spares, ServerBook>;
type AgentDriver = Driver<Kiln, Spares, AgentBook>;

enum AnyDriver {
    // Both boxed: each driver is kilobytes, and a server's book outgrew an agent's (clippy's `large_enum_variant`).
    Server(Box<ServerDriver>),
    Agent(Box<AgentDriver>),
}

macro_rules! with_driver {
    ($d:expr, $x:ident => $body:expr) => {
        match $d {
            AnyDriver::Server($x) => $body,
            AnyDriver::Agent($x) => $body,
        }
    };
}

/// The datagrams `driver` has sent, on its listener and its peers' sockets (a test's [`Step`]s).
#[cfg(test)]
fn sent_by(driver: &AnyDriver) -> u64 {
    with_driver!(driver, d => d.stats().sent.saturating_add(d.peer_stats().sent))
}

/// Builds the endpoint, presenting `leaf`, and binds its socket; must run on the net thread's shard.
fn build(spec: &Spec, leaf: &Leaf) -> anyhow::Result<AnyDriver> {
    let tls = link_tls(&credentials(&spec.ca_der, leaf)?, spec.server).map_err(|e| anyhow::anyhow!("tls: {e:#}"))?;
    // Its spares as many and as large as its frames have had out at once (goal 11's audit, row B22: `crate::net_budget`).
    let budget = Spares::new(if spec.server { 1 << 30 } else { 256 << 20 });
    let io = Io { batch: 64 };
    let now = Instant::now();
    if spec.server {
        let cfg = Config { tls, role: Role::Server, limits: limits(true), congestion: Default::default() };
        let book = ServerBook {
            revoked_keys: spec.revoked_keys.iter().cloned().collect(),
            revoked_serials: spec.revoked_serials.iter().cloned().collect(),
            ..ServerBook::default()
        };
        let ep = Endpoint::<Kiln, _, _>::new(cfg, budget, book, now)
            .map_err(|r| anyhow::anyhow!("endpoint: {r}"))?;
        let d = Driver::bind(ep, spec.bind, io).map_err(|e| anyhow::anyhow!("bind {}: {e}", spec.bind))?;
        Ok(AnyDriver::Server(Box::new(d)))
    } else {
        let cfg = Config { tls, role: Role::Agent, limits: limits(false), congestion: Default::default() };
        let ep = Endpoint::<Kiln, _, _>::new(cfg, budget, AgentBook, now)
            .map_err(|r| anyhow::anyhow!("endpoint: {r}"))?;
        let d = Driver::bind(ep, spec.bind, io).map_err(|e| anyhow::anyhow!("bind {}: {e}", spec.bind))?;
        Ok(AnyDriver::Agent(Box::new(d)))
    }
}

/// "Now" for endpoint calls: the driver's clock (anchored to the shard clock).
macro_rules! clock {
    ($d:expr) => {
        $d.clock().unwrap_or_else(|_| Instant::now())
    };
}

#[derive(Default)]
struct Outbox {
    queues: HashMap<(PeerId, u32), VecDeque<(Kind, Queued)>>,
    /// A test build's faults, each with its draw's state, and the seed they draw from.
    faults: Vec<(Shed, u64)>,
    seed: u64,
    /// A frame each lane holds back to send late (`Act::Late`), and since when.
    late: HashMap<(PeerId, u32), (Kind, Queued, Instant)>,
    /// A test build's copy of every frame handed to it (`Out::Copy`).
    copy: Option<std::fs::File>,
}

/// A frame the outbox holds: its bytes, wiped as it lets go of them (sent, shed, forgotten, or ended with it) where it
/// was handed over as one that may carry a credential's value ([`Out::Wiped`]; hex_api's `wipe`, zeroize's writes).
#[derive(Clone)]
struct Queued {
    data: Vec<u8>,
    wiped: bool,
}

impl Queued {
    fn new(data: Vec<u8>, wiped: bool) -> Queued {
        Queued { data, wiped }
    }
}

/// An [`Out::Frame`]'s bytes, let go of as they always were.
impl From<Vec<u8>> for Queued {
    fn from(data: Vec<u8>) -> Queued {
        Queued::new(data, false)
    }
}

impl std::ops::Deref for Queued {
    type Target = Vec<u8>;

    fn deref(&self) -> &Vec<u8> {
        &self.data
    }
}

impl std::ops::DerefMut for Queued {
    fn deref_mut(&mut self) -> &mut Vec<u8> {
        &mut self.data
    }
}

impl Drop for Queued {
    fn drop(&mut self) {
        if self.wiped {
            hex_api::lease::wipe(&mut self.data);
        }
    }
}

/// What became of a frame handed to the outbox.
#[derive(Debug, PartialEq, Eq)]
enum Push {
    Queued,
    /// Its lane is a control lane whose queue is full: its peer is stuck. Not queued: the caller
    /// closes the connection.
    Stuck,
}

impl Outbox {
    fn push(&mut self, peer: PeerId, lane: u32, kind: Kind, data: Vec<u8>) -> Push {
        self.push_queued(peer, lane, kind, Queued::from(data))
    }

    /// [`Outbox::push`] of a frame as the net thread holds it, one to wipe among them ([`Queued`]).
    fn push_queued(&mut self, peer: PeerId, lane: u32, kind: Kind, mut data: Queued) -> Push {
        if let Some(f) = &mut self.copy {
            use std::io::Write as _;
            let len = u64::try_from(data.len()).unwrap_or(u64::MAX);
            if let Err(e) = f.write_all(&lane.to_le_bytes()).and_then(|()| f.write_all(&len.to_le_bytes())).and_then(|()| f.write_all(&data)) {
                tracing::warn!(error = %e, "chaos: can't copy a frame");
            }
        }
        let (mut twice, mut late, mut unreadable) = (false, false, false);
        for (rule, draw) in &mut self.faults {
            if rule.lane != lane || !rule.variant.is_none_or(|v| data.first() == Some(&v)) {
                continue;
            }
            // xorshift64*: the same frames each run, at no fixed period.
            *draw ^= *draw << 13;
            *draw ^= *draw >> 7;
            *draw ^= *draw << 17;
            if draw.wrapping_mul(0x2545_f491_4f6c_dd1d).checked_rem(rule.every.max(1)) != Some(0) {
                continue;
            }
            match rule.act {
                Act::Drop => {
                    crate::metrics::net().dropped(peer, lane, "chaos", 1);
                    return Push::Queued;
                }
                Act::Twice => twice = true,
                Act::Late => late = true,
                Act::Unknown(index) => {
                    if let Some(first) = data.first_mut() {
                        *first = index;
                    }
                    unreadable = true;
                }
                Act::Garble => {
                    garble(&mut data, *draw);
                    unreadable = true;
                }
            }
        }
        // Made unreadable: marked for its receiver to say it came, and said here, with how many
        // copies go.
        if unreadable {
            let mut marked = MARK.to_vec();
            marked.append(&mut data);
            data = Queued::new(marked, data.wiped);
            tracing::warn!(lane = crate::proto::lane_name(lane), copies = if twice { 2 } else { 1 }, "chaos: frames made unreadable");
        }
        // One held back goes after this one; this one waits for the next, when it's to be late.
        let held = self.late.remove(&(peer, lane));
        if late && held.is_none() {
            self.late.insert((peer, lane), (kind, data, Instant::now()));
            return Push::Queued;
        }
        let mut pushed = self.queue(peer, lane, kind, data.clone());
        if twice && pushed == Push::Queued {
            pushed = self.queue(peer, lane, kind, data);
        }
        if let Some((kind, data, _)) = held
            && pushed == Push::Queued
        {
            pushed = self.queue(peer, lane, kind, data);
        }
        pushed
    }

    /// Frames held back to send late whose next never came within [`LATE_FOR`]: sent now.
    fn release_late(&mut self, now: Instant) {
        let due: Vec<(PeerId, u32)> = self.late.iter().filter(|(_, (_, _, at))| now.saturating_duration_since(*at) >= LATE_FOR).map(|(k, _)| *k).collect();
        for (peer, lane) in due {
            if let Some((kind, data, _)) = self.late.remove(&(peer, lane)) {
                let _ = self.queue(peer, lane, kind, data);
            }
        }
    }

    fn queue(&mut self, peer: PeerId, lane: u32, kind: Kind, data: Queued) -> Push {
        let q = self.queues.entry((peer, lane)).or_default();
        if q.len() >= OUTBOX_FRAMES {
            if kind == Kind::Control {
                return Push::Stuck;
            }
            q.pop_front();
            crate::metrics::net().dropped(peer, lane, "shed", 1);
        }
        q.push_back((kind, data));
        Push::Queued
    }

    fn is_empty(&self) -> bool {
        self.late.is_empty() && self.queues.values().all(VecDeque::is_empty)
    }

    /// What fills `peer`'s `lane`: each message variant there (a frame's first byte) and how many
    /// of its frames, the most first, at most four.
    fn filled_with(&self, peer: PeerId, lane: u32) -> String {
        let mut n: HashMap<u8, usize> = HashMap::new();
        for (_, data) in self.queues.get(&(peer, lane)).into_iter().flatten() {
            *n.entry(data.first().copied().unwrap_or(0)).or_default() += 1;
        }
        let mut most: Vec<(u8, usize)> = n.into_iter().collect();
        most.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        most.iter().take(4).map(|(v, c)| format!("{v}×{c}")).collect::<Vec<_>>().join(", ")
    }

    /// Lets go of what's queued for `peer`, counted as dropped for `reason`.
    fn forget(&mut self, peer: PeerId, reason: &'static str) {
        self.late.retain(|(p, _), _| *p != peer);
        self.queues.retain(|(p, lane), q| {
            if *p != peer {
                return true;
            }
            crate::metrics::net().dropped(*p, *lane, reason, u64::try_from(q.len()).unwrap_or(u64::MAX));
            false
        });
    }
}

/// What's still queued when the loop ends (a rebuild, or the end) goes with it, counted.
impl Drop for Outbox {
    fn drop(&mut self) {
        for ((peer, lane), q) in &self.queues {
            crate::metrics::net().dropped(*peer, *lane, "ended", u64::try_from(q.len()).unwrap_or(u64::MAX));
        }
    }
}

fn flush_outbox<C, B, D>(
    ep: &mut Endpoint<C, B, D>,
    now: Instant,
    outbox: &mut Outbox,
    shedder: &mut HubOutboundShedder,
) -> bool
where
    C: Classes<Kind = Kind>,
    B: hyper_transport::Budget<C::Class>,
    D: Directory<Role = C::Role>,
{
    // A test build's frames held back to go late whose next never came: they go now.
    outbox.release_late(Instant::now());
    let mut sent_any = false;
    let mut dead = Vec::new();
    // Flush control & interactive terminal lanes ahead of bulk CI log/convo/file lanes so stops,
    // interrupts, effort changes, and agent messages are never delayed behind noisy bulk traffic.
    let mut keys: Vec<(PeerId, u32)> = outbox.queues.keys().copied().collect();
    keys.sort_by_key(|(peer, lane)| {
        let prio: u8 = match *lane {
            crate::proto::LANE_CONTROL => 0,
            crate::proto::LANE_TERM => 1,
            _ => 2,
        };
        (prio, *lane, *peer)
    });
    for key @ (peer, lane) in keys {
        let Some(q) = outbox.queues.get_mut(&key) else { continue };
        while let Some((kind, data)) = q.front() {
            if shedder.decide(lane, *kind, now) == ShedDecision::Shed {
                q.pop_front();
                crate::metrics::net().dropped(peer, lane, "shed", 1);
                OUTBOUND_SHED_FRAMES.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            match ep.send_frame_at(now, peer, lane, *kind, data) {
                Ok(()) => {
                    q.pop_front();
                    sent_any = true;
                }
                Err(Refusal::Busy) => {
                    q.pop_front();
                    crate::metrics::net().dropped(peer, lane, "shed", 1);
                    OUTBOUND_SHED_FRAMES.fetch_add(1, Ordering::Relaxed);
                }
                Err(Refusal::LaneFull | Refusal::Budget) => break,
                Err(Refusal::NotConnected | Refusal::Closed) => {
                    dead.push(peer);
                    break;
                }
                Err(r) => {
                    tracing::warn!(peer, lane, refusal = %r, "frame refused; dropping");
                    q.pop_front();
                    crate::metrics::net().dropped(peer, lane, "refused", 1);
                }
            }
        }
    }
    for p in dead {
        outbox.forget(p, "closed");
    }
    outbox.queues.retain(|_, q| !q.is_empty());
    sent_any
}

#[allow(clippy::disallowed_methods)] // (e) a send refused for room retried after 2 ms; the room's return could tell
async fn run_loop(
    spec: Arc<Spec>,
    rx: crate::memory::queue::Receiver<Out>,
    owner: Owner,
    last_dial: Arc<Mutex<Option<SocketAddr>>>,
    leaf: Arc<Mutex<Leaf>>,
    carry: Carry,
) -> anyhow::Result<Exit> {
    let presented = leaf.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let mut driver = build(&spec, &presented)?;
    if let AnyDriver::Server(d) = &driver {
        tracing::info!(addr = ?d.local_addr(), "QUIC listening (hyper-transport on hyper-rt, mTLS)");
    }
    #[cfg(test)]
    let me = with_driver!(&driver, d => d.local_addr().ok()).filter(|at| WATCHED.lock().unwrap_or_else(PoisonError::into_inner).contains(at));
    // An agent's dial to the server: hyper-transport keeps at most one per peer and ignores a
    // second `connect` while one is pending, so the loop tracks it to replace or abandon it.
    let mut dial = Dial::Idle;
    // After a rebuild, an agent re-dials where it was connected.
    let redial = *last_dial.lock().unwrap_or_else(PoisonError::into_inner);
    if let (AnyDriver::Agent(d), Some(addr)) = (&mut driver, redial) {
        let now = clock!(d);
        match d.endpoint().connect(now, SERVER_PEER, addr) {
            Ok(()) => dial = Dial::Dialing { addr, since: Instant::now() },
            Err(r) => tracing::warn!(refusal = %r, "redial failed"),
        }
        if let Err(e) = d.flush() {
            tracing::debug!(error = %e, "flush after redial");
        }
    }
    let mut outbox = Outbox::default();
    let mut events: Vec<NetEvent> = Vec::with_capacity(64);
    // What the owner has no room for yet, in order, and the one being handed to it now. The loop
    // goes on meanwhile, taking commands (the owner's sends wait for this loop to take them: the
    // owner waiting on this loop while this loop waited on the owner was a deadlock, and every
    // connection went quiet as it lasted) and driving its connections, its sends among them. Once
    // it holds as much for the owner as it lets any one peer have unread (a connection's receive
    // window, `Limits::window_ceiling`), it holds its peers' lanes: what they send waits in QUIC,
    // whose flow control holds them back (RFC 9000 §4.1), until the owner has taken all of it.
    // An incarnation after a rebuild starts with what the last hadn't handed over.
    let Carry { mut held, mut held_bytes, mut handing } = carry;
    // The server holds its runners' lanes past a share of what it may hold, as it's measured then (join-burst, item 1); a
    // runner past its window.
    let held_most = || if spec.server { crate::memory::room::share() } else { EVENTS_BYTES };
    let lanes = limits(spec.server).lanes_per_peer;
    let interactive_lanes = 2u32.min(lanes);
    let mut peers: HashSet<PeerId> = HashSet::new();
    // Two-tier receive backpressure: hold bulk lanes (logs, convo feed, files) at 1x share while
    // keeping LANE_CONTROL (0) and LANE_TERM (1) open so messages, session opens, and command ACKs
    // keep flowing under bulk bursts; only hold interactive lanes too if held_bytes hits 2x share.
    let mut holding_bulk = false;
    let mut holding_interactive = false;
    // This turn took what came in: it goes to the owner before the turn's sends.
    let mut received = false;
    let init_now = with_driver!(&mut driver, d => clock!(d));
    let mut outbound_shedder = HubOutboundShedder::default();
    let mut path_health = ServerPathHealth::new(spec.server, init_now);
    let mut strain_wait = spec.server.then(|| crate::overload::strain_changed().listen());
    if spec.server {
        outbound_shedder.sync(crate::overload::enabled(), crate::overload::max_level(), init_now);
    }
    let mut next_maintain: Option<Instant> = None;

    enum Ev {
        Cmd(Option<Out>),
        Driver(Result<Event<Kiln>, hyper_rt::RtError>),
        Retry,
        DialDeadline,
        Handed(bool),
        Strain,
        Maintain,
    }

    loop {
        #[cfg(test)]
        let before = held.len();
        if !hand_over(&owner, &mut held, &mut held_bytes, &mut handing) {
            return Ok(Exit::Closed);
        }
        #[cfg(test)]
        if held.len() < before {
            stamp(me, Step::Handed(before.saturating_sub(held.len())));
        }
        let limit_bytes = held_most();
        let hold_bulk = if holding_bulk { handing.is_some() || !held.is_empty() } else { held_bytes >= limit_bytes };
        if hold_bulk != holding_bulk {
            with_driver!(&mut driver, d => hold_lanes(d.endpoint(), peers.iter().copied(), interactive_lanes, lanes, hold_bulk));
            holding_bulk = hold_bulk;
        }
        let hold_interactive = if holding_interactive { handing.is_some() || !held.is_empty() } else { held_bytes >= limit_bytes.saturating_mul(2) };
        if hold_interactive != holding_interactive {
            with_driver!(&mut driver, d => hold_lanes(d.endpoint(), peers.iter().copied(), 0, interactive_lanes, hold_interactive));
            holding_interactive = hold_interactive;
        }
        if spec.server && (!peers.is_empty() || outbound_shedder.expiry().is_some()) {
            if next_maintain.is_none() {
                next_maintain = Some(Instant::now() + FAIL_SLOW_SAMPLE_INTERVAL);
            }
        } else {
            next_maintain = None;
        }
        let pending = !outbox.is_empty();
        let ev = {
            let cmd = rx.recv().fuse();
            // `received()` is cancel-safe: dropping it when another branch wins loses nothing. The event it hands
            // out comes before its turn's sends, which this loop makes once it has handed the turn's events over.
            let drv = async { with_driver!(&mut driver, d => d.received().await) }.fuse();
            let handed = async {
                match handing.as_mut() {
                    Some(h) => h.await,
                    None => futures::future::pending::<bool>().await,
                }
            }
            .fuse();
            let retry = async {
                if pending {
                    crate::rt::sleep(Duration::from_millis(2)).await;
                } else {
                    futures::future::pending::<()>().await;
                }
            }
            .fuse();
            let deadline = match dial {
                Dial::Dialing { since, .. } => Some(since + spec.dial_deadline),
                _ => None,
            };
            let dial_timer = async {
                match deadline {
                    Some(at) => crate::rt::sleep_until(at).await,
                    None => futures::future::pending::<()>().await,
                }
            }
            .fuse();
            let strain = async {
                match strain_wait.as_mut() {
                    Some(w) => w.await,
                    None => futures::future::pending::<()>().await,
                }
            }
            .fuse();
            let maintain = async {
                match next_maintain {
                    Some(at) => crate::rt::sleep_until(at).await,
                    None => futures::future::pending::<()>().await,
                }
            }
            .fuse();
            futures::pin_mut!(cmd, drv, retry, dial_timer, handed, strain, maintain);
            futures::select_biased! {
                h = handed => Ev::Handed(h),
                c = cmd => Ev::Cmd(c.ok()),
                e = drv => Ev::Driver(e),
                () = strain => Ev::Strain,
                () = dial_timer => Ev::DialDeadline,
                () = maintain => Ev::Maintain,
                () = retry => Ev::Retry,
            }
        };
        match ev {
            Ev::Handed(taken) => {
                handing = None;
                if !taken {
                    return Ok(Exit::Closed);
                }
            }
            Ev::Cmd(None) => return Ok(Exit::Closed),
            Ev::Cmd(Some(first)) => {
                let mut cmds = vec![first];
                while cmds.len() < 512 {
                    match rx.try_recv() {
                        Ok(c) => cmds.push(c),
                        Err(_) => break,
                    }
                }
                for cmd in cmds {
                    match cmd {
                        // A frame to wipe is held so as it waits, and let go of so ([`Queued`]).
                        frame @ (Out::Frame { .. } | Out::Wiped { .. }) => {
                            let (peer, lane, pushed) = match frame {
                                Out::Frame { peer, lane, kind, data } => (peer, lane, outbox.push(peer, lane, kind, data)),
                                Out::Wiped { peer, lane, kind, data } => (peer, lane, outbox.push_queued(peer, lane, kind, Queued::new(data, true))),
                                _ => continue,
                            };
                            if pushed == Push::Stuck {
                                // Its control lane's queue is full: rather than lose control
                                // frames, the connection closes, and the channel's resume repairs
                                // what it carried.
                                tracing::warn!(peer, lane, frames = OUTBOX_FRAMES, filled_with = %outbox.filled_with(peer, lane), "a control lane's queue is full, its peer stuck: its connection closes");
                                crate::metrics::net().dropped(peer, lane, "stuck", 1);
                                outbox.forget(peer, "stuck");
                                with_driver!(&mut driver, d => {
                                    let now = clock!(d);
                                    d.endpoint().disconnect(now, peer);
                                });
                            }
                        }
                        Out::Shed(rule) => {
                            tracing::warn!(?rule, seed = outbox.seed, "chaos: frames go wrong below the channel");
                            // Each fault draws on its own, from a seed of its own (never 0, which
                            // xorshift never leaves).
                            let seed = (0x9e37_79b9_7f4a_7c15_u64 ^ outbox.seed.wrapping_mul(0x94d0_49bb_1331_11eb) ^ (outbox.faults.len() as u64).wrapping_mul(0xbf58_476d_1ce4_e5b9)).max(1);
                            outbox.faults.push((rule, seed));
                        }
                        Out::Seed(seed) => outbox.seed = seed,
                        Out::Copy(path) => {
                            tracing::warn!(path = %path.display(), "chaos: every frame sent is copied");
                            outbox.copy = std::fs::OpenOptions::new()
                                .create(true)
                                .append(true)
                                .open(&path)
                                .map_err(|e| tracing::warn!(error = %e, path = %path.display(), "chaos: can't copy frames"))
                                .ok();
                        }
                        Out::Disconnect { peer } => {
                            outbox.forget(peer, "closed");
                            with_driver!(&mut driver, d => {
                                let now = clock!(d);
                                d.endpoint().disconnect(now, peer);
                            });
                        }
                        Out::Revoke { name } => {
                            if let AnyDriver::Server(d) = &mut driver {
                                let now = clock!(d);
                                let book = d.endpoint().directory_mut();
                                book.revoked.insert(name.clone());
                                let peers: Vec<PeerId> =
                                    book.names.iter().filter(|(_, n)| **n == name).map(|(p, _)| *p).collect();
                                for p in peers {
                                    d.endpoint().disconnect(now, p);
                                }
                            }
                        }
                        Out::Unrevoke { name } => {
                            if let AnyDriver::Server(d) = &mut driver {
                                d.endpoint().directory_mut().revoked.remove(&name);
                            }
                        }
                        Out::Sample { reply } => {
                            let now = with_driver!(&mut driver, d => sample(d.endpoint()));
                            let _ = reply.try_send(now);
                        }
                        Out::RevokeKeys { keys, why } => {
                            if let AnyDriver::Server(d) = &mut driver {
                                let now = clock!(d);
                                let book = d.endpoint().directory_mut();
                                let peers: Vec<PeerId> = book.keys.iter().filter(|(_, k)| keys.contains(k)).map(|(p, _)| *p).collect();
                                // The first revocation of a key is the one it's refused for.
                                for k in keys {
                                    book.revoked_keys.entry(k).or_insert_with(|| why.clone());
                                }
                                for p in peers {
                                    d.endpoint().disconnect(now, p);
                                }
                            }
                        }
                        Out::RevokeSerials { serials, why } => {
                            if let AnyDriver::Server(d) = &mut driver {
                                let book = d.endpoint().directory_mut();
                                // The first refusal of a certificate is the one it's refused for.
                                for serial in serials {
                                    book.revoked_serials.entry(serial).or_insert_with(|| why.clone());
                                }
                            }
                        }
                        Out::Leaf { leaf: renewed, taken } => {
                            let answer = match &mut driver {
                                AnyDriver::Agent(d) => credentials(&spec.ca_der, &renewed)
                                    .and_then(|c| link_tls(&c, false))
                                    .map_err(|e| format!("{e:#}"))
                                    .and_then(|tls| d.endpoint().set_tls(tls).map_err(|r| r.to_string())),
                                AnyDriver::Server(_) => Err("a server's leaf isn't reissued over its own link".to_owned()),
                            };
                            if answer.is_ok() {
                                *leaf.lock().unwrap_or_else(PoisonError::into_inner) = renewed;
                            }
                            let _ = taken.send(answer);
                        }
                        Out::Connect { addr } => {
                            *last_dial.lock().unwrap_or_else(PoisonError::into_inner) = Some(addr);
                            if let AnyDriver::Agent(d) = &mut driver {
                                match dial {
                                    // Already dialing there: let that dial finish.
                                    Dial::Dialing { addr: pending, .. } if pending == addr => {}
                                    // Dialing elsewhere, or the owner believes the connection is
                                    // gone: a fresh endpoint dials the new address at once.
                                    Dial::Dialing { .. } | Dial::Connected => return Ok(Exit::Rebuild { redial: true, carry: Carry::of(held, held_bytes, handing, &mut events) }),
                                    Dial::Idle => {
                                        let now = clock!(d);
                                        match d.endpoint().connect(now, SERVER_PEER, addr) {
                                            Ok(()) => dial = Dial::Dialing { addr, since: Instant::now() },
                                            Err(r) => events.push(NetEvent::Unreachable { peer: SERVER_PEER, reason: r.to_string() }),
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                with_driver!(&mut driver, d => {
                    let now = clock!(d);
                    flush_outbox(d.endpoint(), now, &mut outbox, &mut outbound_shedder);
                    if let Err(e) = d.flush() {
                        tracing::debug!(error = %e, "flush");
                    }
                });
            }
            Ev::Driver(ev) => {
                let ev = ev.map_err(|e| anyhow::anyhow!("driver: {e}"))?;
                #[cfg(test)]
                stamp(me, Step::Turn(sent_by(&driver)));
                with_driver!(&mut driver, d => {
                    on_event(d.endpoint(), ev, &mut events, &mut outbox, &mut path_health);
                    while let Some(ev) = d.endpoint().poll_event() {
                        on_event(d.endpoint(), ev, &mut events, &mut outbox, &mut path_health);
                    }
                });
                #[cfg(test)]
                stamp(me, Step::Received(events.len()));
                // Its sends, the driver's own among them, wait for what came to go to the owner, below.
                received = true;
            }
            Ev::Strain => {
                strain_wait = spec.server.then(|| crate::overload::strain_changed().listen());
                with_driver!(&mut driver, d => {
                    let now = clock!(d);
                    if spec.server {
                        outbound_shedder.sync(crate::overload::enabled(), crate::overload::max_level(), now);
                    }
                    if !outbox.is_empty()
                        && outbound_shedder.active(now)
                        && flush_outbox(d.endpoint(), now, &mut outbox, &mut outbound_shedder)
                        && let Err(e) = d.flush()
                    {
                        tracing::debug!(error = %e, "flush");
                    }
                });
            }
            Ev::Maintain => {
                next_maintain = Some(Instant::now() + FAIL_SLOW_SAMPLE_INTERVAL);
                with_driver!(&mut driver, d => {
                    let now = clock!(d);
                    if spec.server {
                        outbound_shedder.sync(crate::overload::enabled(), crate::overload::max_level(), now);
                        if !peers.is_empty() {
                            let ep = d.endpoint();
                            let samples: Vec<(PeerId, Option<String>, Duration)> = peers
                                .iter()
                                .filter_map(|&peer| ep.path(peer).map(|path| (peer, ep.directory().name_of(peer), path.rtt)))
                                .collect();
                            path_health.sample_rtts(now, samples);
                        }
                    }
                });
            }
            Ev::DialDeadline => {
                if let Dial::Dialing { addr, .. } = dial {
                    tracing::warn!(%addr, after = ?spec.dial_deadline, "no answer to the dial; abandoning it");
                    // Said after what the owner hasn't taken yet, and carried: the next incarnation
                    // hands it over as the owner makes room, going on meanwhile (it used to wait here
                    // for room, taking no command). Then start over clean: the owner re-dials with
                    // its backoff.
                    events.push(NetEvent::Unreachable {
                        peer: SERVER_PEER,
                        reason: format!("no answer from {addr} in {}s", spec.dial_deadline.as_secs()),
                    });
                    return Ok(Exit::Rebuild { redial: false, carry: Carry::of(held, held_bytes, handing, &mut events) });
                }
            }
            Ev::Retry => {
                with_driver!(&mut driver, d => {
                    let now = clock!(d);
                    if flush_outbox(d.endpoint(), now, &mut outbox, &mut outbound_shedder)
                        && let Err(e) = d.flush()
                    {
                        tracing::debug!(error = %e, "flush");
                    }
                });
            }
        }
        for ev in events.drain(..) {
            match &ev {
                // One that connects while the others' lanes are held is held too.
                NetEvent::Connected { peer, .. } => {
                    peers.insert(*peer);
                    if holding_bulk {
                        with_driver!(&mut driver, d => hold_lanes(d.endpoint(), std::iter::once(*peer), interactive_lanes, lanes, true));
                    }
                    if holding_interactive {
                        with_driver!(&mut driver, d => hold_lanes(d.endpoint(), std::iter::once(*peer), 0, interactive_lanes, true));
                    }
                    // The server's room cut again for the runners connected now (join-burst, item 1).
                    if spec.server {
                        crate::memory::room::runners(peers.len());
                    }
                }
                NetEvent::Closed { peer, .. } | NetEvent::Unreachable { peer, .. } => {
                    if holding_bulk {
                        with_driver!(&mut driver, d => hold_lanes(d.endpoint(), std::iter::once(*peer), interactive_lanes, lanes, false));
                    }
                    if holding_interactive {
                        with_driver!(&mut driver, d => hold_lanes(d.endpoint(), std::iter::once(*peer), 0, interactive_lanes, false));
                    }
                    if peers.remove(peer) && spec.server {
                        crate::memory::room::runners(peers.len());
                    }
                }
                _ => {}
            }
            if !spec.server {
                match &ev {
                    NetEvent::Connected { peer, .. } if *peer == SERVER_PEER => dial = Dial::Connected,
                    NetEvent::Closed { peer, .. } | NetEvent::Unreachable { peer, .. } if *peer == SERVER_PEER => {
                        dial = Dial::Idle;
                    }
                    _ => {}
                }
            }
            held_bytes = held_bytes.saturating_add(weight(&ev));
            held.push_back(ev);
        }
        // What came in this turn goes to the owner before the turn's sends (goal 10, plan 01a1a87b2dae step 5): its frames
        // are on their loops' queues, the shards they wake already on their way, while this thread sends. The turn's sends
        // are the driver's own, which `received` left to this loop (the acknowledgements and retransmissions its receives
        // and timers made, the data they let go: `hyper_rt_transport::Driver::poll_received`, kiln's change to the
        // vendored driver), and its outbox's, which waited for a lane's room (a peer not reading what it was sent, a bulk
        // lane's window) and may then copy and send a great deal. They went to the owner only after both: the driver sent
        // before it handed out the turn's first event, and this loop flushed its outbox before it handed any over, part of
        // the `net` leg of a runner's wait (`crate::route_latency::RunnerLeg::Net`) and of every frame's way to its viewer.
        // The hand-over is this loop's top's, made here first; what it couldn't hand (the owner's queue full) waits there,
        // as before. The sends are made here, in the same turn, every time: until they are none of them leaves.
        if std::mem::take(&mut received) {
            #[cfg(test)]
            let before = held.len();
            if !hand_over(&owner, &mut held, &mut held_bytes, &mut handing) {
                return Ok(Exit::Closed);
            }
            #[cfg(test)]
            if held.len() < before {
                stamp(me, Step::Handed(before.saturating_sub(held.len())));
            }
            #[cfg(test)]
            stamp(me, Step::Sends(sent_by(&driver)));
            with_driver!(&mut driver, d => {
                if !outbox.is_empty() {
                    let now = clock!(d);
                    flush_outbox(d.endpoint(), now, &mut outbox, &mut outbound_shedder);
                }
                if let Err(e) = d.flush() {
                    tracing::debug!(error = %e, "flush");
                }
            });
            #[cfg(test)]
            stamp(me, Step::Sent(sent_by(&driver)));
        }
    }
}

trait PeerNames {
    fn name_of(&self, peer: PeerId) -> Option<String>;
    /// The certificate `peer` connected with, where it serves both sides and is owed a reissue in the runner's role
    /// (docs/agentic.md W10).
    fn dual_usage_of(&self, peer: PeerId) -> Option<Vec<u8>>;
}

impl PeerNames for ServerBook {
    fn name_of(&self, peer: PeerId) -> Option<String> {
        self.names.get(&peer).cloned()
    }

    fn dual_usage_of(&self, peer: PeerId) -> Option<Vec<u8>> {
        self.dual_usage.get(&peer).cloned()
    }
}

impl PeerNames for AgentBook {
    fn name_of(&self, _peer: PeerId) -> Option<String> {
        Some(crate::pki::SERVER_NAME.to_owned())
    }

    fn dual_usage_of(&self, _peer: PeerId) -> Option<Vec<u8>> {
        None
    }
}

fn on_event<B, D>(
    ep: &mut Endpoint<Kiln, B, D>,
    ev: Event<Kiln>,
    out: &mut Vec<NetEvent>,
    outbox: &mut Outbox,
    path_health: &mut ServerPathHealth,
) where
    B: hyper_transport::Budget<Class>,
    D: Directory<Role = Role> + PeerNames,
{
    match ev {
        Event::Connected { peer, .. } => {
            let mut binding = [0u8; 32];
            let binding = ep.export_keying_material(peer, BINDING_LABEL, b"", &mut binding).ok().map(|_| binding);
            let secured = ep.negotiated(peer).and_then(|(suite, group)| Some(Secured { suite, group: group? }));
            out.push(NetEvent::Connected { peer, name: ep.directory().name_of(peer), binding, secured, dual_usage: ep.directory().dual_usage_of(peer) });
        }
        Event::Frame { peer, lane, kind, frame } => {
            crate::metrics::global().quic_streams.inc();
            out.push(NetEvent::Frame { peer, lane, kind, data: frame.bytes().to_vec(), at: std::time::Instant::now() });
            ep.release(frame);
        }
        Event::Closed { peer, refusal, .. } => {
            outbox.forget(peer, "closed");
            path_health.on_peer_gone(peer);
            out.push(NetEvent::Closed {
                peer,
                reason: refusal.map_or_else(|| "closed".to_owned(), |r| r.to_string()),
            });
        }
        Event::Unreachable { peer, refusal } => {
            outbox.forget(peer, "closed");
            path_health.on_peer_gone(peer);
            out.push(NetEvent::Unreachable {
                peer,
                reason: refusal.map_or_else(|| "unreachable".to_owned(), |r| r.to_string()),
            });
        }
        // kiln uses lanes only; refuse any exchange a peer tries to open.
        Event::Request { exchange, .. } => ep.refuse_exchange(exchange, Refusal::Kind),
        Event::Reply { exchange, .. } | Event::Refused { exchange, .. } => ep.end(exchange),
        Event::Degrading { peer, epoch } => {
            let name = ep.directory().name_of(peer);
            path_health.on_degrading(peer, name.as_deref(), epoch);
        }
        Event::Progressing { peer, epoch } => {
            let name = ep.directory().name_of(peer);
            path_health.on_progressing(peer, name.as_deref(), epoch);
        }
        // A lane that found a frame too full has room again: the loop flushes the outbox after
        // every event it handles.
        Event::BodyReady { .. } | Event::Writable { .. } | Event::LaneRoom { .. } => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Goal 9, plan 01a1a87b2cec step 3: what `send_made` sends is what came, in the order it came and each message's
    /// frames in theirs, less what had nowhere to go; the frames of messages long to make are made off the shards (on
    /// the compute pool); and no poll of it runs more sends than its turn has room for, though nothing else asks for its
    /// shard: each send here takes at least `SEND`, so `quantum / SEND` of them, rounded up, less one (the host holding
    /// the thread only makes sends longer, and turns shorter).
    #[test]
    fn g9_s3_frames_are_made_off_the_shards_and_sent_in_order_in_turns() -> anyhow::Result<()> {
        use std::future::Future as _;
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        crate::rt::block_on(async {
            const SEND: Duration = Duration::from_micros(20);
            let send_ns = u64::try_from(SEND.as_nanos()).unwrap_or(u64::MAX);
            let quantum_ns = hyper_rt::futures::step_budget_ns().unwrap_or(0);
            anyhow::ensure!(quantum_ns > 0, "a shard has a quantum");
            // Sends for several turns: two frames a message, a third of the messages with nowhere to go.
            let n = u32::try_from(quantum_ns.saturating_mul(8) / send_ns).unwrap_or(u32::MAX).max(64);
            let (tx, rx) = crate::memory::queue::unbounded::<u32>(&crate::memory::owners::CHANNELS);
            for m in 0..n {
                tx.try_send(m).map_err(|_| anyhow::anyhow!("the queue refused one"))?;
            }
            drop(tx);
            let route = |m: u32| (!m.is_multiple_of(3)).then_some((u64::from(m % 5), m));
            let made_on_a_shard = Arc::new(AtomicBool::new(false));
            let make = {
                let on = Arc::clone(&made_on_a_shard);
                move |m: u32| {
                    if crate::rt::on_shard() {
                        on.store(true, Ordering::SeqCst);
                    }
                    vec![m.to_be_bytes().to_vec(), vec![0xff]]
                }
            };
            let (sends, most_quantum_ns) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(quantum_ns)));
            let mut sent: Vec<(PeerId, Vec<u8>)> = Vec::new();
            let (mut polls, mut most_in_a_poll) = (0u64, 0u64);
            {
                let (counted, quantum) = (Arc::clone(&sends), Arc::clone(&most_quantum_ns));
                let send = |peer: PeerId, frame: Vec<u8>| {
                    let until = Instant::now() + SEND;
                    while Instant::now() < until {
                        std::hint::spin_loop();
                    }
                    // The quantum as the turn reads it (the shard's online estimate may move).
                    quantum.fetch_max(hyper_rt::futures::step_budget_ns().unwrap_or(0), Ordering::SeqCst);
                    counted.fetch_add(1, Ordering::SeqCst);
                    sent.push((peer, frame));
                    async { true }
                };
                // Making taught dearer than any round trip to the pool (a byte's in a thousand seconds): every batch goes
                // there, each teaching its own cost, which leaves the window's mean dearer still (consts-audit R2).
                let dear = kiln_http::turn::Costs::nothing_yet();
                dear.learn(1, 1_000_000_000_000);
                let mut work = std::pin::pin!(send_made(&rx, route, |_: &u32| 1, &dear, make, send));
                std::future::poll_fn(|cx| {
                    let before = sends.load(Ordering::SeqCst);
                    let polled = work.as_mut().poll(cx);
                    polls += 1;
                    most_in_a_poll = most_in_a_poll.max(sends.load(Ordering::SeqCst).saturating_sub(before));
                    polled
                })
                .await;
            }
            let expected: Vec<(PeerId, Vec<u8>)> = (0..n).filter(|m| !m.is_multiple_of(3)).flat_map(|m| [(u64::from(m % 5), m.to_be_bytes().to_vec()), (u64::from(m % 5), vec![0xff])]).collect();
            anyhow::ensure!(sent == expected, "sent {} frames, not the {} that came, in their order", sent.len(), expected.len());
            anyhow::ensure!(!made_on_a_shard.load(Ordering::SeqCst), "frames were made on a shard");
            let bound = most_quantum_ns.load(Ordering::SeqCst).div_ceil(send_ns).saturating_sub(1).max(1);
            anyhow::ensure!(most_in_a_poll <= bound, "a poll ran {most_in_a_poll} sends of at least {SEND:?}, past its turn's {bound}");
            anyhow::ensure!(polls > 1, "{} sends in one poll", sent.len());
            Ok(())
        })
    }

    /// Goal 9, plan 01a1a87b2cec step 5; consts-audit R2: a batch is made on its shard where it fits a turn and is cheaper
    /// there, by what making frames is learned to take in this process (it was rt9's slowest seen, fixed in code), against the
    /// shard's quantum and the compute pool's round trip as the process learned it. Do: hand a job to the pool from the shard, so the round trip is learned; then send 16 messages of 512
    /// bytes each three times: with nothing learned of making them, with making learned fast (a mebibyte in a microsecond),
    /// and learned slow (a byte in a millisecond). Expect: with nothing learned, the first goes to the pool and teaches what
    /// making takes; learned fast, every one is made on the shard, no hand-off; learned slow, every one goes to the pool;
    /// each time, what's sent is what came, in the order it came, each message's frames in theirs.
    #[test]
    fn g9_s5_r2_a_batch_is_made_where_its_cheaper_by_what_making_is_learned_to_take() -> anyhow::Result<()> {
        use kiln_http::turn::Costs;
        crate::rt::block_on(async {
            const MESSAGES: u32 = 16;
            const EACH: usize = 512;
            crate::rt::compute(|| ()).await?;
            anyhow::ensure!(crate::rt::POOL_TRIP.mean().is_some(), "the pool's round trip learned");
            let (fresh, fast, slow) = (Costs::nothing_yet(), Costs::nothing_yet(), Costs::nothing_yet());
            fast.learn(1 << 20, 1_000);
            slow.learn(1, 1_000_000);
            for (costs, learned) in [(&fresh, "nothing learned"), (&fast, "learned fast"), (&slow, "learned slow")] {
                let (tx, rx) = crate::memory::queue::unbounded::<u32>(&crate::memory::owners::CHANNELS);
                for m in 0..MESSAGES {
                    tx.try_send(m).map_err(|_| anyhow::anyhow!("the queue refused one"))?;
                }
                drop(tx);
                // Where each message was made, in the order made.
                let made_on = Arc::new(std::sync::Mutex::new(Vec::new()));
                let make = {
                    let made_on = Arc::clone(&made_on);
                    move |m: u32| {
                        made_on.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(crate::rt::on_shard());
                        vec![m.to_be_bytes().to_vec(), vec![0xff]]
                    }
                };
                let mut sent: Vec<(PeerId, Vec<u8>)> = Vec::new();
                let send = |peer: PeerId, frame: Vec<u8>| {
                    sent.push((peer, frame));
                    async { true }
                };
                send_made(&rx, |m: u32| Some((u64::from(m % 3), m)), |_: &u32| EACH, costs, make, send).await;
                let expected: Vec<(PeerId, Vec<u8>)> = (0..MESSAGES).flat_map(|m| [(u64::from(m % 3), m.to_be_bytes().to_vec()), (u64::from(m % 3), vec![0xff])]).collect();
                anyhow::ensure!(sent == expected, "{learned}: sent {} frames, not the {} that came, in their order", sent.len(), expected.len());
                let made_on = made_on.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
                let here = made_on.iter().filter(|on| **on).count();
                match learned {
                    "learned fast" => anyhow::ensure!(here == made_on.len(), "{learned}: {here} of {} made on the shard, where each is cheaper there", made_on.len()),
                    "learned slow" => anyhow::ensure!(here == 0, "{learned}: {here} of {} made on the shard, where each is cheaper on the pool", made_on.len()),
                    _ => anyhow::ensure!(made_on.first() == Some(&false), "{learned}: the first made on the shard, with nothing learned of what making takes"),
                }
            }
            anyhow::ensure!(fresh.mean().is_some(), "the first batch, made on the pool, taught what making takes");
            Ok(())
        })
    }

    /// A frame garbled for a test can't be read: cut short, given bytes after it, or what follows
    /// its variant index mangled (its index stays).
    #[test]
    fn a_garbled_frame_is_cut_short_given_more_or_mangled_past_its_index() -> anyhow::Result<()> {
        let frame = crate::proto::encode(&crate::proto::AgentMsg::HarnessAdopted { session: "session".into(), error: Some("no room".into()) })?;
        let mut cut = frame.clone();
        garble(&mut cut, 3);
        assert!(cut.len() < frame.len() && crate::proto::read_agent(&cut).is_err());
        let mut more = frame.clone();
        garble(&mut more, 4);
        assert!(more.len() == frame.len() + 3 && crate::proto::read_agent(&more).is_err());
        for draw in [5, 8, 11, 302] {
            let mut mangled = frame.clone();
            garble(&mut mangled, draw);
            assert_eq!(mangled.first(), frame.first(), "its index stays");
            assert_eq!(mangled.get(1..), Some(&MANGLED[..]));
            assert!(crate::proto::read_agent(&mangled).is_err());
        }
        Ok(())
    }

    /// No message of either side's reads as a mangled frame of its variant: every one is refused,
    /// as `malformed`, so a lab's faults are never taken for a message (`tests/wire_lab.rs`).
    #[test]
    fn a_mangled_frame_of_any_variant_is_malformed() {
        use crate::wire::unread::Code;
        let read = |of: &str, n: usize, read: &dyn Fn(&[u8]) -> Result<(), crate::proto::Unreadable>| -> Vec<String> {
            (0..n)
                .filter_map(|index| {
                    let mut frame = vec![u8::try_from(index).unwrap_or(u8::MAX)];
                    frame.extend_from_slice(&MANGLED);
                    match read(&frame) {
                        Err(e) if e.code() == Code::Malformed => None,
                        Err(e) => Some(format!("{of} variant {index}: {e:?}")),
                        Ok(()) => Some(format!("{of} variant {index} read as a message")),
                    }
                })
                .collect()
        };
        let mut wrong = read("AgentMsg", crate::wire::agent_classes().len(), &|b| crate::proto::read_agent(b).map(drop));
        wrong.extend(read("ServerMsg", crate::wire::server_classes().len(), &|b| crate::proto::read_server(b).map(drop)));
        assert!(wrong.is_empty(), "{wrong:?}");
    }

    /// A frame a fault made unreadable goes marked, and its reader reads it as it was made: the
    /// mark comes off.
    #[test]
    fn a_frame_made_unreadable_goes_marked_and_is_read_unmarked() {
        let mut o = Outbox::default();
        let (peer, lane) = (7, crate::proto::LANE_TERM);
        // One past the runner's last message, as many as there are (W27's came after main's 60).
        let past = u8::try_from(crate::wire::agent_classes().len()).unwrap_or(u8::MAX);
        o.faults = vec![(Shed { lane, variant: Some(46), every: 1, act: Act::Unknown(past) }, 0x9e37_79b9_7f4a_7c15)];
        let frame = vec![46u8, 1, 2, 3];
        assert_eq!(o.push(peer, lane, Kind::Term, frame.clone()), Push::Queued);
        let sent = o.queues.get(&(peer, lane)).and_then(|q| q.front()).map(|(_, d)| d.to_vec()).unwrap_or_default();
        assert!(sent.starts_with(&MARK), "{sent:?}");
        assert_eq!(unmarked(&sent), [past, 1, 2, 3], "its index one past, the mark off");
        assert_eq!(unmarked(&frame), frame, "one not made unreadable is read as it went");
        assert!(matches!(crate::proto::read_agent(&sent), Err(crate::proto::Unreadable::Unknown { index, .. }) if index == u64::from(past)), "read as it was made");
    }

    /// A net thread whose events its owner takes in the order they came, from one queue bounded at `events` bytes: the fan's
    /// control loop, nothing routed past it (`crate::wire::fan::InOrder`; runner-fan: the single queue went).
    fn start_in_order(spec: Spec, events: usize) -> anyhow::Result<(NetHandle, crate::memory::queue::Receiver<crate::wire::fan::Routed>)> {
        let (fan, loops) = crate::wire::fan::Fan::with(crate::wire::fan::InOrder, 1, events);
        let net = start_with(spec, OUT_BYTES, Box::new(fan))?;
        let rx = loops.queues.into_iter().next().ok_or_else(|| anyhow::anyhow!("the fan made no control loop"))?;
        Ok((net, rx))
    }

    /// [`start_in_order`], its queue bounded as a runner's or the server's is ([`EVENTS_BYTES`]).
    fn in_order(spec: Spec) -> anyhow::Result<(NetHandle, crate::memory::queue::Receiver<crate::wire::fan::Routed>)> {
        start_in_order(spec, EVENTS_BYTES)
    }

    async fn next_event(rx: &crate::memory::queue::Receiver<crate::wire::fan::Routed>, deadline: Instant) -> anyhow::Result<NetEvent> {
        crate::rt::timeout(deadline.saturating_duration_since(Instant::now()), rx.recv())
            .await
            .map_err(|_| anyhow::anyhow!("timed out"))?
            .map(|r| r.ev)
            .map_err(|_| anyhow::anyhow!("event stream closed"))
    }

    /// The server's next `Connected`, skipping other events; `None` once `within` passes.
    async fn connected_within(rx: &crate::memory::queue::Receiver<crate::wire::fan::Routed>, within: Duration) -> Option<PeerId> {
        let deadline = Instant::now() + within;
        loop {
            match next_event(rx, deadline).await {
                Ok(NetEvent::Connected { peer, .. }) => return Some(peer),
                Ok(_) => {}
                Err(_) => return None,
            }
        }
    }

    /// W27-R01: a revoked key's certificate is dropped at once and refused when it comes back,
    /// and a server started with it revoked refuses it from the first handshake; another key of
    /// the same machine name (enrolled again) is welcome.
    #[test]
    fn w27_r01_revoked_keys_are_refused_from_the_moment_and_after_a_restart() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let pki = crate::pki::Pki::open_scratch(dir.path())?;
            let (old, new) = (pki.issue_local("fedora-2")?, pki.issue_local("fedora-2")?);
            let old_key = crate::pki::fingerprints(&old.cert_pem)?.key;
            let addr = |s: std::net::UdpSocket| s.local_addr();
            let a1 = addr(std::net::UdpSocket::bind("127.0.0.1:0")?)?;
            let (srv, srv_ev) = in_order(Spec { bind: a1, ca_der: pki.ca_der.clone(), leaf: pki.server_leaf(&[])?, server: true, dial_deadline: DIAL_DEADLINE, revoked_keys: Vec::new(), revoked_serials: Vec::new() })?;
            let (agent, _agent_ev) = in_order(Spec { bind: "127.0.0.1:0".parse()?, ca_der: pki.ca_der.clone(), leaf: old.clone(), server: false, dial_deadline: Duration::from_secs(2), revoked_keys: Vec::new(), revoked_serials: Vec::new() })?;
            agent.command(Out::Connect { addr: a1 }).await;
            let peer = connected_within(&srv_ev, Duration::from_secs(10)).await.ok_or_else(|| anyhow::anyhow!("never connected"))?;
            srv.command(Out::RevokeKeys { keys: vec![old_key.clone()], why: "revoked at 2026-10-26T21:00:00Z (runner forgotten, by ada)".into() }).await;
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                match next_event(&srv_ev, deadline).await? {
                    NetEvent::Closed { peer: p, .. } if p == peer => break,
                    _ => {}
                }
            }
            agent.command(Out::Connect { addr: a1 }).await;
            assert_eq!(connected_within(&srv_ev, Duration::from_secs(3)).await, None, "a revoked key comes back: refused");
            // A server started with the key revoked (a restart reading the store).
            let a2 = addr(std::net::UdpSocket::bind("127.0.0.1:0")?)?;
            let (_srv2, srv2_ev) = in_order(Spec { bind: a2, ca_der: pki.ca_der.clone(), leaf: pki.server_leaf(&[])?, server: true, dial_deadline: DIAL_DEADLINE, revoked_keys: vec![(old_key, "revoked at 2026-10-26T21:00:00Z (runner forgotten, by ada)".into())], revoked_serials: Vec::new() })?;
            agent.command(Out::Connect { addr: a2 }).await;
            assert_eq!(connected_within(&srv2_ev, Duration::from_secs(3)).await, None, "refused from the first handshake");
            let (agent2, _ev2) = in_order(Spec { bind: "127.0.0.1:0".parse()?, ca_der: pki.ca_der.clone(), leaf: new, server: false, dial_deadline: Duration::from_secs(2), revoked_keys: Vec::new(), revoked_serials: Vec::new() })?;
            agent2.command(Out::Connect { addr: a2 }).await;
            assert!(connected_within(&srv2_ev, Duration::from_secs(10)).await.is_some(), "the same name with a new key connects");
            Ok(())
        })
    }

    /// The server's next `Connected` with the dual-usage certificate it was made with (one owed a reissue in the runner's
    /// role), skipping other events; `None` once `within` passes.
    async fn connected_owing_within(rx: &crate::memory::queue::Receiver<crate::wire::fan::Routed>, within: Duration) -> Option<(PeerId, Option<Vec<u8>>)> {
        let deadline = Instant::now() + within;
        loop {
            match next_event(rx, deadline).await {
                Ok(NetEvent::Connected { peer, dual_usage, .. }) => return Some((peer, dual_usage)),
                Ok(_) => {}
                Err(_) => return None,
            }
        }
    }

    /// What kiln's CA issues for the runner `name` that may be presented on the link: the runner's own certificate, a Slates
    /// fleet node's listed at its name (`Pki::sign_slates_node`) and a capacity holder's named as it (`Pki::sign_holder`),
    /// each with its own key.
    fn issued_for(pki: &crate::pki::Pki, name: &str) -> anyhow::Result<(Leaf, Leaf, Leaf)> {
        let request = || -> anyhow::Result<(Vec<u8>, String)> {
            let key = rcgen::KeyPair::generate()?;
            let csr = rcgen::CertificateParams::new(Vec::<String>::new())?.serialize_request(&key)?;
            Ok((csr.der().to_vec(), key.serialize_pem()))
        };
        let (csr, key_pem) = request()?;
        let node = Leaf { cert_pem: crate::pki::cert_pem(&pki.sign_slates_node(&csr, "slates.kiln", 7, Some(name))?), key_pem };
        let (csr, key_pem) = request()?;
        let holder = Leaf { cert_pem: crate::pki::cert_pem(&pki.sign_holder(&csr, name)?), key_pem };
        Ok((pki.issue_local(name)?, node, holder))
    }

    /// A net thread's spec, the server's when `server`, refusing what `refused` says.
    fn link_spec(pki: &crate::pki::Pki, bind: SocketAddr, leaf: Leaf, server: bool, refused: crate::identities::LinkRefusals) -> Spec {
        Spec { bind, ca_der: pki.ca_der.clone(), leaf, server, dial_deadline: if server { DIAL_DEADLINE } else { Duration::from_secs(2) }, revoked_keys: refused.keys, revoked_serials: refused.serials }
    }

    /// docs/agentic.md W10, the runner's role on the link: kiln's CA signs a Slates fleet node's and a capacity holder's
    /// certificates for a runner's own name, and each serves both sides of its own links (serverAuth and clientAuth), so a
    /// link that took any certificate under the CA would take either as that runner. Do: record each as the server does
    /// when it issues it, start the server with what its store refuses on the link (`identities::link_refusals`), and
    /// connect with the node's, the holder's, then the runner's own. Expect the node's and the holder's refused, by the kind
    /// recorded, and the runner's taken.
    #[test]
    fn w10_a_node_or_holder_certificate_presented_as_a_runner_is_refused() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let pki = crate::pki::Pki::open_scratch(dir.path())?;
            let store = crate::store::Store::in_memory()?;
            let (runner, node, holder) = issued_for(&pki, "bench-a")?;
            crate::identities::record(&store, "slates-node", "bench-a", &node.cert_pem).await?;
            crate::identities::record(&store, "holder", "bench-a", &holder.cert_pem).await?;
            let at = std::net::UdpSocket::bind("127.0.0.1:0")?.local_addr()?;
            let (_srv, srv_ev) = in_order(link_spec(&pki, at, pki.server_leaf(&[])?, true, crate::identities::link_refusals(&store).await?))?;
            let mut agents = Vec::new();
            for (kind, leaf) in [("node", node), ("holder", holder)] {
                let (agent, agent_ev) = in_order(link_spec(&pki, "127.0.0.1:0".parse()?, leaf, false, crate::identities::LinkRefusals::default()))?;
                agent.command(Out::Connect { addr: at }).await;
                assert_eq!(connected_within(&srv_ev, Duration::from_secs(3)).await, None, "a {kind}'s certificate presented as the runner: refused");
                agents.push((agent, agent_ev));
            }
            let (agent, _agent_ev) = in_order(link_spec(&pki, "127.0.0.1:0".parse()?, runner, false, crate::identities::LinkRefusals::default()))?;
            agent.command(Out::Connect { addr: at }).await;
            assert!(connected_within(&srv_ev, Duration::from_secs(10)).await.is_some(), "the runner's own certificate connects");
            Ok(())
        })
    }

    /// docs/agentic.md W10: a runner enrolled before machines' certificates held their role (ba0ecd654, 2026-10-17) holds
    /// one serving both sides, which no record holds (kiln records what it issues since 2026-10-26). Do: connect with it;
    /// reissue it in the runner's role for its key, as the server does over that link (`identities::reissue_runner_role`);
    /// have the runner take it up on its link (`Out::Leaf`, which its next connection presents) and its word recorded
    /// (`identities::runner_role_taken`, the link told); connect again with the old one, and again from the runner that took
    /// the new one; start a server from the store and connect with the old one; reissue the old one again. Expect the old
    /// one taken until then, its connection owed a reissue; the new one for the same key and name, in the runner's role, and
    /// owed nothing; the old one refused once the record exists, and after a restart; and no second reissue.
    #[test]
    fn w10_a_dual_usage_runner_is_reissued_once_then_refused_on_its_old_certificate() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let pki = crate::pki::Pki::open_scratch(dir.path())?;
            let store = crate::store::Store::in_memory()?;
            let old = pki.issue_dual_usage_runner("bench-a")?;
            let at = std::net::UdpSocket::bind("127.0.0.1:0")?.local_addr()?;
            let (srv, srv_ev) = in_order(link_spec(&pki, at, pki.server_leaf(&[])?, true, crate::identities::link_refusals(&store).await?))?;
            let (agent, _agent_ev) = in_order(link_spec(&pki, "127.0.0.1:0".parse()?, old.clone(), false, crate::identities::LinkRefusals::default()))?;
            agent.command(Out::Connect { addr: at }).await;
            let (_, owed) = connected_owing_within(&srv_ev, Duration::from_secs(10)).await.ok_or_else(|| anyhow::anyhow!("the old certificate is taken until it's superseded"))?;
            let owed = owed.ok_or_else(|| anyhow::anyhow!("a connection with the old certificate is owed a reissue"))?;
            assert_eq!(owed, crate::pki::der_of(&old.cert_pem)?);
            let reissued = crate::identities::reissue_runner_role(&store, &pki, &owed).await?;
            let (was, now) = (crate::pki::fingerprints(&old.cert_pem)?, crate::pki::fingerprints(&reissued.cert_pem)?);
            assert_eq!(now.key, was.key, "for the runner's own key");
            assert_eq!(crate::pki::link_role(&crate::pki::der_of(&reissued.cert_pem)?), crate::pki::LinkRole::Runner);
            let new = Leaf { cert_pem: reissued.cert_pem.clone(), key_pem: old.key_pem.clone() };
            assert_eq!(crate::pki::leaf_name(&new).as_deref(), Some("bench-a"));
            agent.renew_leaf(new.clone()).await.map_err(|e| anyhow::anyhow!("the runner takes up its new certificate: {e}"))?;
            let why = crate::identities::runner_role_taken(&store, &reissued).await?;
            srv.command(Out::RevokeSerials { serials: vec![reissued.superseded.clone()], why }).await;
            let (old_again, _old_ev) = in_order(link_spec(&pki, "127.0.0.1:0".parse()?, old.clone(), false, crate::identities::LinkRefusals::default()))?;
            old_again.command(Out::Connect { addr: at }).await;
            assert_eq!(connected_within(&srv_ev, Duration::from_secs(3)).await, None, "the old certificate, superseded: refused");
            agent.command(Out::Disconnect { peer: SERVER_PEER }).await;
            agent.command(Out::Connect { addr: at }).await;
            let (_, owed) = connected_owing_within(&srv_ev, Duration::from_secs(10)).await.ok_or_else(|| anyhow::anyhow!("the runner connects with its new certificate"))?;
            assert_eq!(owed, None, "in the runner's role: nothing owed");
            let restarted = std::net::UdpSocket::bind("127.0.0.1:0")?.local_addr()?;
            let (_srv2, srv2_ev) = in_order(link_spec(&pki, restarted, pki.server_leaf(&[])?, true, crate::identities::link_refusals(&store).await?))?;
            old_again.command(Out::Connect { addr: restarted }).await;
            assert_eq!(connected_within(&srv2_ev, Duration::from_secs(3)).await, None, "refused from a restarted server's first handshake");
            assert!(crate::identities::reissue_runner_role(&store, &pki, &owed_der(&old)?).await.is_err(), "superseded: never reissued again");
            Ok(())
        })
    }

    /// The DER of `leaf`'s certificate.
    fn owed_der(leaf: &Leaf) -> anyhow::Result<Vec<u8>> {
        crate::pki::der_of(&leaf.cert_pem)
    }

    /// A test build's fault sends the frames it picks twice, or late: after the next frame on its
    /// lane, or once `LATE_FOR` passes with none.
    #[test]
    fn a_fault_sends_frames_twice_or_late() {
        let (peer, bulk): (PeerId, u32) = (0xdead_0009, 13);
        let queued = |o: &Outbox| -> Vec<Vec<u8>> { o.queues.get(&(peer, bulk)).into_iter().flatten().map(|(_, d)| d.to_vec()).collect() };
        // Let go of uncounted: the lane is "other" to the metric, which the test after this one
        // counts on alone.
        let done = |mut o: Outbox| o.queues.clear();
        let seed = 0x9e37_79b9_7f4a_7c15;
        let mut o = Outbox::default();
        o.faults = vec![(Shed { lane: bulk, variant: Some(9), every: 1, act: Act::Twice }, seed)];
        o.push(peer, bulk, Kind::Log, vec![9, 1]);
        o.push(peer, bulk, Kind::Log, vec![8, 2]);
        assert_eq!(queued(&o), [vec![9, 1], vec![9, 1], vec![8, 2]], "a 9 twice, the 8 once");
        done(o);
        let mut o = Outbox::default();
        o.faults = vec![(Shed { lane: bulk, variant: Some(9), every: 1, act: Act::Late }, seed)];
        o.push(peer, bulk, Kind::Log, vec![9, 1]);
        assert!(queued(&o).is_empty() && !o.is_empty(), "held back, and the outbox not empty for it");
        o.push(peer, bulk, Kind::Log, vec![8, 2]);
        assert_eq!(queued(&o), [vec![8, 2], vec![9, 1]], "after the next");
        o.push(peer, bulk, Kind::Log, vec![9, 3]);
        o.release_late(Instant::now());
        assert_eq!(queued(&o).len(), 2, "not yet: its next may still come");
        o.release_late(Instant::now() + LATE_FOR);
        assert_eq!(queued(&o).last(), Some(&vec![9, 3]), "none came: it goes");
        done(o);
        // Both faults on one lane: drawn each on its own.
        let mut o = Outbox::default();
        o.faults = vec![(Shed { lane: bulk, variant: None, every: 2, act: Act::Twice }, seed), (Shed { lane: bulk, variant: None, every: 2, act: Act::Late }, seed ^ 0xbf58_476d_1ce4_e5b9)];
        for n in 0..200u8 {
            o.push(peer, bulk, Kind::Log, vec![n]);
        }
        o.release_late(Instant::now() + LATE_FOR);
        let got = queued(&o);
        let mut seen: Vec<u8> = got.iter().filter_map(|d| d.first().copied()).collect();
        let in_order = seen.windows(2).all(|w| w.first() <= w.get(1));
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), 200, "none lost");
        assert!(got.len() > 200 && !in_order, "some twice ({}), some late", got.len());
        done(o);
    }

    /// What the outbox lets go is counted by lane and reason, and a control frame is never shed:
    /// a control lane whose queue is full is its peer stuck, for the caller to close.
    #[test]
    fn the_outbox_counts_what_it_lets_go_and_never_sheds_a_control_frame() {
        let m = crate::metrics::net();
        // A peer and lanes of their own ("other" to the metric), so no other test counts with them.
        let (peer, bulk, control): (PeerId, u32, u32) = (0xdead_0008, 13, 12);
        let count = |reason: &str| m.frames_dropped.get(&["other", reason]);
        let before: Vec<u64> = ["shed", "closed", "chaos", "ended"].iter().map(|r| count(r)).collect();
        let grew = |i: usize, reason: &str| count(reason) - before.get(i).copied().unwrap_or(0);
        let mut o = Outbox::default();
        for _ in 0..=OUTBOX_FRAMES {
            assert_eq!(o.push(peer, bulk, Kind::Log, vec![1]), Push::Queued);
        }
        assert_eq!(grew(0, "shed"), 1, "a full lane that may lose frames sheds its oldest, counted");
        for i in 0..OUTBOX_FRAMES {
            assert_eq!(o.push(peer, control, Kind::Control, vec![if i == 0 { 5 } else { 2 }]), Push::Queued);
        }
        assert_eq!(o.push(peer, control, Kind::Control, vec![3]), Push::Stuck, "a full control lane sheds nothing");
        assert_eq!(o.filled_with(peer, control), format!("2×{}, 5×1", OUTBOX_FRAMES - 1), "what filled it, said by message variant");
        assert_eq!(grew(0, "shed"), 1);
        o.forget(peer, "closed");
        assert_eq!(grew(1, "closed"), 2 * OUTBOX_FRAMES as u64, "what a closed connection had queued, counted");
        // A test build's fault: every one of the bulk lane's frames whose first byte is 9.
        o.faults = vec![(Shed { lane: bulk, variant: Some(9), every: 1, act: Act::Drop }, 0x9e37_79b9_7f4a_7c15)];
        for b in [9, 8, 9, 9, 9, 9] {
            assert_eq!(o.push(peer, bulk, Kind::Log, vec![b]), Push::Queued);
        }
        assert_eq!(grew(2, "chaos"), 5);
        // One in three: some, not all, of 300.
        o.faults = vec![(Shed { lane: bulk, variant: None, every: 3, act: Act::Drop }, 0x9e37_79b9_7f4a_7c15)];
        for _ in 0..300 {
            o.push(peer, bulk, Kind::Log, vec![7]);
        }
        let some = grew(2, "chaos") - 5;
        assert!((50..150).contains(&some), "about one in three dropped: {some} of 300");
        drop(o);
        assert_eq!(grew(3, "ended"), 1 + 300 - some, "what the loop still held when it ended, counted");
        let toward: u64 = m.toward(peer).iter().map(|d| d.frames).sum();
        assert_eq!(toward, 1 + 2 * OUTBOX_FRAMES as u64 + 5 + 300 + 1, "and counted by peer, for its runner's page");
    }

    /// Sends `N` updates up and `N` commands down kiln's real QUIC layer between a runner and a
    /// server, the runner's channel frames gone wrong as `agent_faults` say and the server's as
    /// `server_faults` do, the channel making up for it (a receiver's `Want`, a sender's patience):
    /// how many times each update and each command was taken, and in what order.
    fn through_faults(name: &str, agent_faults: &[Shed], server_faults: &[Shed]) -> anyhow::Result<Taken> {
        use crate::proto::{AgentMsg, LANE_CONTROL, LANE_TERM, ServerMsg};
        use crate::wire::channel::{Arrival, Event as Said, Frame, Outcome, Receiver, Sender};
        let (name, agent_faults, server_faults) = (name.to_owned(), agent_faults.to_vec(), server_faults.to_vec());
        crate::rt::block_on(async move {
            let dir = tempfile::tempdir()?;
            let pki = crate::pki::Pki::open(dir.path())?;
            let probe = std::net::UdpSocket::bind("127.0.0.1:0")?;
            let addr = probe.local_addr()?;
            drop(probe);
            let (srv, srv_ev) = in_order(Spec { bind: addr, ca_der: pki.ca_der.clone(), leaf: pki.server_leaf(&[])?, server: true, dial_deadline: DIAL_DEADLINE, revoked_keys: Vec::new(), revoked_serials: Vec::new() })?;
            let (agent, agent_ev) = in_order(Spec { bind: "127.0.0.1:0".parse()?, ca_der: pki.ca_der.clone(), leaf: pki.issue_local(&name)?, server: false, dial_deadline: DIAL_DEADLINE, revoked_keys: Vec::new(), revoked_serials: Vec::new() })?;
            for f in agent_faults {
                agent.command(Out::Shed(f)).await;
            }
            for f in server_faults {
                srv.command(Out::Shed(f)).await;
            }
            agent.command(Out::Connect { addr }).await;
            let patience = Duration::from_millis(300);
            // Updates up (the runner's sender, the server's receiver); commands down.
            let (mut up, mut up_in) = (Sender::new(1 << 20, patience), Receiver::new());
            // The runner's of the server's commands asks for a gap again on time, as a runner does.
            let (mut down, mut down_in) = (Sender::new(1 << 20, patience), Receiver::timed());
            for n in 0..N {
                up.push("s:x", n.to_be_bytes().to_vec()).map_err(|_| anyhow::anyhow!("full"))?;
                down.push("cmd", n.to_be_bytes().to_vec()).map_err(|_| anyhow::anyhow!("full"))?;
            }
            let index = |body: &[u8]| body.try_into().ok().map(u64::from_be_bytes).and_then(|n| usize::try_from(n).ok());
            let (mut took_up, mut took_down) = (vec![0u32; N as usize], vec![0u32; N as usize]);
            let (mut order_up, mut order_down) = (Vec::new(), Vec::new());
            let (mut answered_up, mut answered_down) = (0u64, 0u64);
            let mut peer = None;
            let mut reconnects = 0;
            // What the channel guarantees is that each item is taken and answered, not how fast a loaded machine
            // gets there: the bound ends a stall (nothing more taken or answered for 200 of the senders' patience,
            // a minute), never a slow run.
            let stall = patience * 200;
            let (mut moved, mut stalled_at) = ((0, 0, 0, 0), Instant::now() + stall);
            while answered_up < N || answered_down < N {
                let now = (answered_up, answered_down, order_up.len(), order_down.len());
                if now != moved {
                    (moved, stalled_at) = (now, Instant::now() + stall);
                }
                anyhow::ensure!(Instant::now() < stalled_at, "answered {answered_up} of {N} updates and {answered_down} of {N} commands, over {reconnects} reconnects, then nothing for {stall:?}");
                if let Some(p) = peer {
                    for f in down.poll(Instant::now()) {
                        srv.send(p, LANE_CONTROL, Kind::Control, crate::proto::encode(&ServerMsg::Wire(f))?).await;
                    }
                }
                for f in up.poll(Instant::now()) {
                    agent.send(SERVER_PEER, LANE_TERM, Kind::Term, crate::proto::encode(&AgentMsg::Wire(f))?).await;
                }
                // Every event that came: the first waited for (or a tick), then all the others.
                let mut evs: Vec<(bool, NetEvent)> = Vec::new();
                evs.extend(futures::select_biased! {
                    ev = srv_ev.recv().fuse() => ev.ok().map(|e| (true, e.ev)),
                    ev = agent_ev.recv().fuse() => ev.ok().map(|e| (false, e.ev)),
                    () = crate::rt::sleep(Duration::from_millis(50)).fuse() => None,
                });
                evs.extend(std::iter::from_fn(|| srv_ev.try_recv().ok()).map(|e| (true, e.ev)));
                evs.extend(std::iter::from_fn(|| agent_ev.try_recv().ok()).map(|e| (false, e.ev)));
                // Each side's frames to the other, and what it takes of the other's.
                let mut answers: Vec<(bool, Frame)> = Vec::new();
                for ev in evs {
                    match ev {
                        (true, NetEvent::Connected { peer: p, .. }) => {
                            peer = Some(p);
                            answers.push((true, up_in.have()));
                        }
                        (false, NetEvent::Connected { .. }) => answers.push((false, down_in.have())),
                        // A connection closed (a stuck lane, say): each side's sends go again once
                        // the other says what it has, on the next one.
                        (true, NetEvent::Closed { .. } | NetEvent::Unreachable { .. }) => down.down(),
                        (false, NetEvent::Closed { .. } | NetEvent::Unreachable { .. }) => {
                            up.down();
                            reconnects += 1;
                            agent.command(Out::Connect { addr }).await;
                        }
                        (server, NetEvent::Frame { data, .. }) => {
                            let frame = if server {
                                match crate::proto::read_agent(&data).map_err(|e| anyhow::anyhow!("the runner's frame: {}: {}", e.what(), e.why("AgentMsg")))? {
                                    AgentMsg::Wire(f) => f,
                                    other => anyhow::bail!("the runner sent {other:?}"),
                                }
                            } else {
                                match crate::proto::read_server(&data).map_err(|e| anyhow::anyhow!("the server's frame: {}: {}", e.what(), e.why("ServerMsg")))? {
                                    ServerMsg::Wire(f) => f,
                                    other => anyhow::bail!("the server sent {other:?}"),
                                }
                            };
                            let (rx, took, tx, answered) = if server { (&mut up_in, &mut took_up, &mut down, &mut answered_down) } else { (&mut down_in, &mut took_down, &mut up, &mut answered_up) };
                            match frame {
                                Frame::Item { stream, seq, low, body } => match rx.on_item(&stream, seq, low, Instant::now()) {
                                    Arrival::Take(_) => {
                                        if let Some(i) = index(&body) {
                                            if let Some(t) = took.get_mut(i) {
                                                *t += 1;
                                            }
                                            if server { order_up.push(i) } else { order_down.push(i) }
                                        }
                                        answers.push((server, rx.took(&stream, seq)));
                                    }
                                    Arrival::Answered(Some(a)) | Arrival::Gap(a) => answers.push((server, a)),
                                    Arrival::Answered(None) => {}
                                },
                                other => {
                                    for said in tx.on_frame(other) {
                                        if let Said::Answered { outcome, .. } = said {
                                            anyhow::ensure!(outcome == Outcome::Taken, "refused: {outcome:?}");
                                            *answered += 1;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                // The gaps the runner still lacks of the server's commands, asked for again on its
                // own clock.
                answers.extend(down_in.wants(Instant::now()).into_iter().map(|f| (false, f)));
                for (server, f) in answers {
                    match (server, peer) {
                        (true, Some(p)) => {
                            srv.send(p, LANE_CONTROL, Kind::Control, crate::proto::encode(&ServerMsg::Wire(f))?).await;
                        }
                        (false, _) => {
                            agent.send(SERVER_PEER, LANE_TERM, Kind::Term, crate::proto::encode(&AgentMsg::Wire(f))?).await;
                        }
                        (true, None) => {}
                    }
                }
            }
            Ok(Taken { up: took_up, down: took_down, order_up, order_down })
        })
    }

    /// What [`through_faults`] took: how many times each item, and in what order.
    struct Taken {
        up: Vec<u32>,
        down: Vec<u32>,
        order_up: Vec<usize>,
        order_down: Vec<usize>,
    }

    impl Taken {
        /// Each item taken once, in its order.
        fn once_in_order(&self) -> anyhow::Result<()> {
            anyhow::ensure!(self.up.iter().all(|n| *n == 1), "updates taken: {:?}", self.up);
            anyhow::ensure!(self.down.iter().all(|n| *n == 1), "commands taken: {:?}", self.down);
            let all: Vec<usize> = (0..self.up.len()).collect();
            anyhow::ensure!(self.order_up == all && self.order_down == all, "out of order: {:?} {:?}", self.order_up, self.order_down);
            Ok(())
        }
    }

    const N: u64 = 60;

    /// Plan step 8 of "Nothing kiln sends between its processes is fire-and-forget": frames lost
    /// below the channel inside a live connection, kiln's real QUIC layer between a runner and a
    /// server. The runner drops about one in 5 of its channel frames and the server one in 4 of its,
    /// while a stream of updates goes up and a stream of commands down. The channel makes up for
    /// each (a receiver's `Want`, a sender's patience): every item is taken once and answered, in
    /// its order, and each side counted what it dropped.
    #[test]
    fn what_is_lost_below_the_channel_is_sent_again_and_taken_once() -> anyhow::Result<()> {
        use crate::proto::{LANE_CONTROL, LANE_TERM};
        let chaos = |lane: u32| crate::metrics::net().frames_dropped.get(&[crate::proto::lane_name(lane), "chaos"]);
        let (term0, control0) = (chaos(LANE_TERM), chaos(LANE_CONTROL));
        let taken = through_faults(
            "shed-1",
            &[Shed { lane: LANE_TERM, variant: Some(46), every: 5, act: Act::Drop }],
            &[Shed { lane: LANE_CONTROL, variant: Some(54), every: 4, act: Act::Drop }],
        )?;
        taken.once_in_order()?;
        anyhow::ensure!(chaos(LANE_TERM) > term0 && chaos(LANE_CONTROL) > control0, "each side counted what it dropped");
        Ok(())
    }

    /// Plan step 9 of "Nothing kiln sends between its processes is fire-and-forget": frames sent
    /// twice and out of order below the channel, beside frames lost, each side's. Every item is
    /// still taken once, in its order, and answered.
    #[test]
    fn what_comes_twice_or_late_below_the_channel_is_taken_once_in_order() -> anyhow::Result<()> {
        use crate::proto::{LANE_CONTROL, LANE_TERM};
        let faults = |lane: u32, variant: u8| {
            [
                Shed { lane, variant: Some(variant), every: 3, act: Act::Twice },
                Shed { lane, variant: Some(variant), every: 4, act: Act::Late },
                Shed { lane, variant: Some(variant), every: 7, act: Act::Drop },
            ]
        };
        through_faults("twice-1", &faults(LANE_TERM, 46), &faults(LANE_CONTROL, 54))?.once_in_order()
    }

    /// A server's owner slow to take what comes in (a hub behind its runners) goes on sending all
    /// the same: the net thread takes its sends while it holds what the owner hasn't taken, where
    /// it once waited on the owner to take one while the owner waited on it to take a send, each
    /// for good (and every connection went quiet as it lasted); then every frame that came in is
    /// the owner's, once each and each lane's in order.
    #[test]
    fn an_owner_slow_to_take_what_comes_in_goes_on_sending_and_misses_none() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let pki = crate::pki::Pki::open(dir.path())?;
            let probe = std::net::UdpSocket::bind("127.0.0.1:0")?;
            let addr = probe.local_addr()?;
            drop(probe);
            let (srv, srv_ev) = in_order(Spec { bind: addr, ca_der: pki.ca_der.clone(), leaf: pki.server_leaf(&[])?, server: true, dial_deadline: DIAL_DEADLINE, revoked_keys: Vec::new(), revoked_serials: Vec::new() })?;
            let (agent, agent_ev) = in_order(Spec { bind: "127.0.0.1:0".parse()?, ca_der: pki.ca_der.clone(), leaf: pki.issue_local("slow-owner")?, server: false, dial_deadline: Duration::from_secs(5), revoked_keys: Vec::new(), revoked_serials: Vec::new() })?;
            agent.command(Out::Connect { addr }).await;
            let deadline = Instant::now() + Duration::from_secs(60);
            let peer = connected_within(&srv_ev, Duration::from_secs(15)).await.ok_or_else(|| anyhow::anyhow!("the agent didn't connect"))?;
            loop {
                if let NetEvent::Connected { .. } = next_event(&agent_ev, deadline).await? {
                    break;
                }
            }
            // More than the owner's queue and the thread's command queue hold (16,384 each), over
            // four lanes (no lane's queue past its bound), the owner taking none of it.
            const N: u32 = 20_000;
            const LANES: u32 = 4;
            let frame = |i: u32| [(i % LANES).to_le_bytes(), i.to_le_bytes()].concat();
            for i in 0..N {
                anyhow::ensure!(agent.send(SERVER_PEER, i % LANES, Kind::Control, frame(i)).await, "the agent's thread is gone");
            }
            // Taking none still, as many go the other way (spread as well: no lane's queue past
            // its bound): no send waits for good.
            let sent = crate::rt::timeout(Duration::from_secs(30), async {
                for i in 0..N {
                    srv.send(peer, i % LANES, Kind::Control, frame(i)).await;
                }
            })
            .await;
            anyhow::ensure!(sent.is_ok(), "the server's sends waited for its owner to take what came in");
            // Then all that came in, once each, each lane's in order.
            let mut next = [0u32; LANES as usize];
            let mut taken = 0u32;
            while taken < N {
                let ev = next_event(&srv_ev, deadline).await.map_err(|e| anyhow::anyhow!("{taken} of {N} frames came in: {e}"))?;
                if let NetEvent::Frame { lane, data, .. } = ev {
                    let at = next.get_mut(lane as usize).ok_or_else(|| anyhow::anyhow!("a frame on lane {lane}"))?;
                    let i = data.get(4..8).and_then(|b| <[u8; 4]>::try_from(b).ok()).map(u32::from_le_bytes).ok_or_else(|| anyhow::anyhow!("a frame of {} bytes", data.len()))?;
                    anyhow::ensure!(i == *at * LANES + lane, "lane {lane}: {i} where {} was next", *at * LANES + lane);
                    *at += 1;
                    taken += 1;
                }
            }
            Ok(())
        })
    }

    /// A receive turn of a net thread's, read off its steps (`STEPS`).
    #[derive(Debug, Default)]
    struct TurnSeen {
        /// The datagrams its driver had sent as it handed out the turn's first event, as the turn's sends began, and
        /// once they were made.
        at_event: u64,
        at_sends: Option<u64>,
        after: Option<u64>,
        /// The events it took, and how many events had gone to the owner when its sends began.
        took: usize,
        handed: usize,
    }

    /// `steps`' receive turns, in order.
    fn turns_of(steps: &[Step]) -> Vec<TurnSeen> {
        let mut turns: Vec<TurnSeen> = Vec::new();
        for step in steps {
            match (*step, turns.last_mut()) {
                (Step::Turn(sent), _) => turns.push(TurnSeen { at_event: sent, ..TurnSeen::default() }),
                (Step::Received(n), Some(t)) => t.took = n,
                (Step::Handed(n), Some(t)) if t.at_sends.is_none() => t.handed = t.handed.saturating_add(n),
                (Step::Sends(sent), Some(t)) => t.at_sends = Some(sent),
                (Step::Sent(sent), Some(t)) => t.after = Some(sent),
                _ => {}
            }
        }
        turns
    }

    /// Goal 10, plan 01a1a87b2dae step 5: what a receive turn takes goes to the owner before any of the turn's sends,
    /// the driver's own among them (`hyper_rt_transport::Driver::received`, kiln's change to the vendored driver), read
    /// off the server's own steps. Every event a turn took was handed over when its sends began, and nothing was sent
    /// between its driver handing out the turn's first event and those sends. The turn that took the agent's connection,
    /// whose receives made the server's next flight (the handshake's end, its acknowledgement of the agent's), handed
    /// the event over with that flight still to go, and sent it after: its driver had sent none of it as it handed the
    /// event out. Before, the driver sent it first (`Driver::event`), and the loop flushed its outbox before it handed
    /// the turn's events over. Every frame still reaches the owner, in order.
    #[test]
    fn g10_s5_a_turn_hands_what_came_in_to_its_owner_before_its_first_send() -> anyhow::Result<()> {
        /// Shape: frames the agent sends once connected.
        const FRAMES: u32 = 16;
        /// Shape: how often the test reads the server's steps while its last turn's sends are being made.
        const READ_EVERY: Duration = Duration::from_millis(1);
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let pki = crate::pki::Pki::open(dir.path())?;
            let probe = std::net::UdpSocket::bind("127.0.0.1:0")?;
            let addr = probe.local_addr()?;
            drop(probe);
            WATCHED.lock().unwrap_or_else(PoisonError::into_inner).push(addr);
            let (_srv, srv_ev) = in_order(Spec { bind: addr, ca_der: pki.ca_der.clone(), leaf: pki.server_leaf(&[])?, server: true, dial_deadline: DIAL_DEADLINE, revoked_keys: Vec::new(), revoked_serials: Vec::new() })?;
            let (agent, agent_ev) = in_order(Spec { bind: "127.0.0.1:0".parse()?, ca_der: pki.ca_der.clone(), leaf: pki.issue_local("turn-order")?, server: false, dial_deadline: Duration::from_secs(5), revoked_keys: Vec::new(), revoked_serials: Vec::new() })?;
            agent.command(Out::Connect { addr }).await;
            let deadline = Instant::now() + Duration::from_secs(60);
            connected_within(&srv_ev, Duration::from_secs(15)).await.ok_or_else(|| anyhow::anyhow!("the agent didn't connect"))?;
            loop {
                if let NetEvent::Connected { .. } = next_event(&agent_ev, deadline).await? {
                    break;
                }
            }
            for i in 0..FRAMES {
                anyhow::ensure!(agent.send(SERVER_PEER, 0, Kind::Control, i.to_le_bytes().to_vec()).await, "the agent's thread is gone");
            }
            for i in 0..FRAMES {
                loop {
                    if let NetEvent::Frame { lane: 0, data, .. } = next_event(&srv_ev, deadline).await? {
                        anyhow::ensure!(data == i.to_le_bytes(), "frame {:?} where {i} was next", data);
                        break;
                    }
                }
            }
            // The turns that took them, each with its sends made: those come after the hand-over the test saw.
            let turns = loop {
                let steps: Vec<Step> = STEPS.lock().unwrap_or_else(PoisonError::into_inner).iter().filter(|(at, _)| *at == addr).map(|(_, s)| *s).collect();
                let turns: Vec<TurnSeen> = turns_of(&steps).into_iter().filter(|t| t.after.is_some()).collect();
                if turns.iter().map(|t| t.took).sum::<usize>() > usize::try_from(FRAMES)? {
                    break turns;
                }
                anyhow::ensure!(Instant::now() < deadline, "the server's turns never took the connection and every frame: {:?}", turns_of(&steps));
                crate::rt::sleep(READ_EVERY).await;
            };
            for t in &turns {
                anyhow::ensure!(t.handed >= t.took, "a turn took {} events and began its sends with {} handed over: {turns:?}", t.took, t.handed);
                anyhow::ensure!(t.at_sends == Some(t.at_event), "a turn sent between its driver handing out its first event and its sends: {turns:?}");
            }
            let connection = turns.iter().find(|t| t.took > 0).ok_or_else(|| anyhow::anyhow!("no turn took anything: {turns:?}"))?;
            anyhow::ensure!(connection.after > connection.at_sends, "the turn that took the agent's connection had nothing left to send as it handed it over: its driver sent first: {turns:?}");
            Ok(())
        })
    }

    /// Goal 3, plan 01a1a59c2a8e step 5 (perf/api-pass's leftover): an agent's dial that goes
    /// unanswered while its owner has no room for what came in waits on nothing and loses nothing.
    /// The owner takes none of what the server sends it (more than its queue holds), then asks for a
    /// dial to an address that never answers: past the dial's deadline the loop still takes commands
    /// (a sample is answered), and once the owner takes what came in, every frame is there in order,
    /// then the dial's `Unreachable`. The loop used to wait at the deadline for room to say so, taking
    /// no command meanwhile, and a rebuild dropped what it held for the owner.
    #[test]
    fn g3_s5_a_dial_unanswered_while_the_owner_has_no_room_waits_on_nothing_and_loses_nothing() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let pki = crate::pki::Pki::open(dir.path())?;
            let probe = std::net::UdpSocket::bind("127.0.0.1:0")?;
            let addr = probe.local_addr()?;
            drop(probe);
            let (srv, srv_ev) = in_order(Spec { bind: addr, ca_der: pki.ca_der.clone(), leaf: pki.server_leaf(&[])?, server: true, dial_deadline: DIAL_DEADLINE, revoked_keys: Vec::new(), revoked_serials: Vec::new() })?;
            // The owner's queue bounded at a mebibyte (goal 11, plan 01a1a87b2e56 step 3: in bytes, not
            // events), so what's sent below fills it and leaves the net thread more to hold.
            const ROOM: usize = 1 << 20;
            let (agent, agent_ev) = start_in_order(Spec { bind: "127.0.0.1:0".parse()?, ca_der: pki.ca_der.clone(), leaf: pki.issue_local("full-owner")?, server: false, dial_deadline: Duration::from_secs(1), revoked_keys: Vec::new(), revoked_serials: Vec::new() }, ROOM)?;
            // Full: no room for one more of the frames below (each eight bytes, counted with its place and what the fan
            // hands with it).
            let routed = crate::wire::fan::Routed { ev: NetEvent::Frame { peer: SERVER_PEER, lane: 0, kind: Kind::Control, data: vec![0; 8], at: Instant::now() }, n: 0, after: Vec::new(), handed: Instant::now() };
            let one = crate::memory::queue::Weigh::weight(&routed).saturating_add(crate::memory::queue::PLACE);
            let full = |rx: &crate::memory::queue::Receiver<crate::wire::fan::Routed>| rx.held().saturating_add(one) > rx.bound();
            agent.command(Out::Connect { addr }).await;
            let deadline = Instant::now() + Duration::from_secs(60);
            let peer = connected_within(&srv_ev, Duration::from_secs(15)).await.ok_or_else(|| anyhow::anyhow!("the agent didn't connect"))?;
            loop {
                if let NetEvent::Connected { .. } = next_event(&agent_ev, deadline).await? {
                    break;
                }
            }
            // More than the owner's queue holds (about 10,000 of these), the owner taking none of it, over
            // four lanes (no lane's queue past its bound).
            const N: u32 = 17_000;
            const LANES: u32 = 4;
            for i in 0..N {
                srv.send(peer, i % LANES, Kind::Control, [(i % LANES).to_le_bytes(), i.to_le_bytes()].concat()).await;
            }
            let filled = Instant::now() + Duration::from_secs(30);
            while !full(&agent_ev) && Instant::now() < filled {
                crate::rt::sleep(Duration::from_millis(10)).await;
            }
            anyhow::ensure!(full(&agent_ev), "the owner's queue never filled: {} of {} bytes", agent_ev.held(), agent_ev.bound());
            let queued = u32::try_from(agent_ev.len()).unwrap_or(u32::MAX);
            // A dial to an address that takes the handshake and never answers, past its deadline.
            let silent = std::net::UdpSocket::bind("127.0.0.1:0")?;
            agent.command(Out::Connect { addr: silent.local_addr()? }).await;
            crate::rt::sleep(Duration::from_millis(2500)).await;
            let asking = agent.clone();
            let sampled = crate::rt::on_thread("sample", move || asking.sample(Duration::from_secs(10))).await?;
            anyhow::ensure!(sampled.is_some(), "the net thread took no command past the dial's deadline: it waited for the owner");
            // Then what came in, each lane's frames in order, and after them the dial's Unreachable.
            let mut next = [0u32; LANES as usize];
            loop {
                match next_event(&agent_ev, deadline).await? {
                    NetEvent::Frame { lane, data, .. } => {
                        let at = next.get_mut(lane as usize).ok_or_else(|| anyhow::anyhow!("a frame on lane {lane}"))?;
                        let i = data.get(4..8).and_then(|b| <[u8; 4]>::try_from(b).ok()).map(u32::from_le_bytes).ok_or_else(|| anyhow::anyhow!("a frame of {} bytes", data.len()))?;
                        anyhow::ensure!(i == *at * LANES + lane, "lane {lane}: {i} where {} was next", *at * LANES + lane);
                        *at += 1;
                    }
                    NetEvent::Unreachable { peer, reason } if peer == SERVER_PEER => {
                        let taken: u32 = next.iter().sum();
                        anyhow::ensure!(taken >= queued, "the Unreachable came after {taken} frames, fewer than the owner's queue held ({queued}): {reason}");
                        break;
                    }
                    _ => {}
                }
            }
            drop(silent);
            Ok(())
        })
    }

    #[test]
    fn agent_and_server_exchange_frames_and_survive_rebuilds() -> anyhow::Result<()> {
        let _ = tracing_subscriber::fmt().with_env_filter("debug").with_test_writer().try_init();
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let pki = crate::pki::Pki::open(dir.path())?;
            let server_leaf = pki.server_leaf(&[])?;
            let probe = std::net::UdpSocket::bind("127.0.0.1:0")?;
            let addr = probe.local_addr()?;
            drop(probe);
            let (srv, srv_ev) = in_order(Spec { bind: addr, ca_der: pki.ca_der.clone(), leaf: server_leaf, server: true, dial_deadline: DIAL_DEADLINE, revoked_keys: Vec::new(), revoked_serials: Vec::new() })?;
            let agent_leaf = pki.issue_local("bench-1")?;
            let (agent, agent_ev) = in_order(Spec {
                bind: "127.0.0.1:0".parse()?,
                ca_der: pki.ca_der.clone(),
                leaf: agent_leaf,
                server: false,
                dial_deadline: Duration::from_secs(2),
                revoked_keys: Vec::new(),
                revoked_serials: Vec::new(),
            })?;

            // A dial into the void (nothing listens there) is abandoned at the deadline and
            // reported, instead of pending forever: reported as its deadline's, never before it. How
            // soon after it a loaded machine gets to say so is its pace, not the deadline's: the
            // bounds here and below only end a hang (a minute with nothing said).
            let hang = Duration::from_secs(60);
            let dead = std::net::UdpSocket::bind("127.0.0.1:0")?.local_addr()?;
            agent.command(Out::Connect { addr: dead }).await;
            let t = Instant::now();
            match next_event(&agent_ev, Instant::now() + hang).await? {
                NetEvent::Unreachable { reason, .. } => assert!(reason.contains("no answer") && reason.ends_with("in 2s"), "{reason}"),
                other => anyhow::bail!("expected Unreachable, got {other:?}"),
            }
            assert!(t.elapsed() >= Duration::from_secs(2), "abandoned before its deadline: {:?}", t.elapsed());

            // Dialing the void again, then the real server: the pending dial is replaced at once.
            agent.command(Out::Connect { addr: dead }).await;
            crate::rt::sleep(Duration::from_millis(300)).await;

            agent.command(Out::Connect { addr }).await;
            let mut deadline = Instant::now() + hang;
            let mut agent_peer = None;
            // Each connection's binding, as the server and the agent computed it.
            let (mut srv_binding, mut agent_binding) = (None, None);
            let mut rebuilt = false;
            let mut logs = 0;
            let mut replies = 0;
            loop {
                let ev = futures::select_biased! {
                    ev = next_event(&srv_ev, deadline).fuse() => (true, ev?),
                    ev = next_event(&agent_ev, deadline).fuse() => (false, ev?),
                };
                deadline = Instant::now() + hang;
                match ev {
                    (true, NetEvent::Connected { peer, name, binding, .. }) => {
                        assert_eq!(name.as_deref(), Some("bench-1"));
                        assert!(binding.is_some());
                        assert_ne!(binding, srv_binding, "a new connection has a new binding");
                        srv_binding = binding;
                        agent_peer = Some(peer);
                    }
                    (true, NetEvent::Frame { kind: Kind::Log, data, .. }) => {
                        assert_eq!(data.len(), 1 << 20);
                        logs += 1;
                    }
                    (true, NetEvent::Frame { peer, data, .. }) => {
                        assert_eq!(data, b"hello server");
                        srv.send(peer, 0, Kind::Control, b"hello agent".to_vec()).await;
                    }
                    (false, NetEvent::Connected { binding, .. }) => {
                        assert!(binding.is_some());
                        agent_binding = binding;
                        // Big log frame through the bulk lane, then a control frame.
                        agent.send(SERVER_PEER, 2, Kind::Log, vec![7u8; 1 << 20]).await;
                        agent.send(SERVER_PEER, 0, Kind::Control, b"hello server".to_vec()).await;
                    }
                    (false, NetEvent::Frame { data, .. }) => {
                        assert_eq!(data, b"hello agent");
                        assert!(agent_peer.is_some());
                        // Both ends derived the same binding for the connection that carried this.
                        assert_eq!(srv_binding, agent_binding);
                        replies += 1;
                    }
                    _ => {}
                }
                // Once the first connection carried both frames, a dial while connected rebuilds:
                // the agent must come back on its own (in-flight frames die with the old connection).
                if !rebuilt && replies >= 1 && logs >= 1 {
                    rebuilt = true;
                    agent.command(Out::Connect { addr }).await;
                }
                // Both connections delivered the control round trip and the 1 MiB bulk frame.
                if replies >= 2 && logs >= 2 {
                    return Ok(());
                }
            }
        })
    }

    /// A client configuration as [`link_tls`] makes one, on `provider`: a peer of another provider.
    fn client_on(provider: &'static hyper_quic::rustls::crypto::CryptoProvider, c: &Credentials) -> anyhow::Result<hyper_quic::rustls::ClientConfig> {
        use hyper_quic::rustls;
        let mut roots = rustls::RootCertStore::empty();
        for root in &c.roots {
            roots.add(root.clone())?;
        }
        let mut client = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_root_certificates(roots)
            .with_client_auth_cert(c.chain.clone(), c.key.clone_key())?;
        client.alpn_protocols = vec![hyper_transport::tls::ALPN.to_vec()];
        Ok(client)
    }

    /// A server configuration as [`link_tls`] makes one, on `provider`.
    fn server_on(provider: &'static hyper_quic::rustls::crypto::CryptoProvider, c: &Credentials) -> anyhow::Result<hyper_quic::rustls::ServerConfig> {
        use hyper_quic::rustls;
        let mut roots = rustls::RootCertStore::empty();
        for root in &c.roots {
            roots.add(root.clone())?;
        }
        let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(roots, provider).build()?;
        let mut server = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_client_cert_verifier(verifier)
            .with_single_cert(c.chain.clone(), c.key.clone_key())?;
        server.alpn_protocols = vec![hyper_transport::tls::ALPN.to_vec()];
        Ok(server)
    }

    /// Runs a TLS handshake between `client` and `server` in memory: Ok with each end's negotiated suite, or the
    /// first refusal, by the side that refused.
    fn handshake(mut client: hyper_quic::rustls::ClientConfig, mut server: hyper_quic::rustls::ServerConfig) -> anyhow::Result<Result<(hyper_quic::rustls::CipherSuite, hyper_quic::rustls::CipherSuite), (&'static str, hyper_quic::rustls::Error)>> {
        use hyper_quic::rustls;
        let name = rustls::pki_types::ServerName::try_from("localhost")?;
        // hyper-tls keeps a connection's configuration with its owner, taken again by each call that may advance the
        // handshake (as `crate::reach::e2e`'s `Conn` holds it).
        let mut c = rustls::ClientConnection::new(&mut client, name)?;
        let mut s = rustls::ServerConnection::new(&server)?;
        // A TLS 1.3 handshake is two flights each way: a bound on a test's loop, not on any handshake.
        for _ in 0..4 {
            let mut to_server = Vec::new();
            while c.wants_write() {
                c.write_tls(&mut to_server)?;
            }
            let mut rd = to_server.as_slice();
            while !rd.is_empty() {
                s.read_tls(&mut rd)?;
                if let Err(e) = s.process_new_packets(&mut server) {
                    return Ok(Err(("server", e)));
                }
            }
            let mut to_client = Vec::new();
            while s.wants_write() {
                s.write_tls(&mut to_client)?;
            }
            let mut rd = to_client.as_slice();
            while !rd.is_empty() {
                c.read_tls(&mut rd)?;
                if let Err(e) = c.process_new_packets(&mut client) {
                    return Ok(Err(("client", e)));
                }
            }
            if !c.is_handshaking() && !s.is_handshaking() {
                let suite = |n: Option<rustls::SupportedCipherSuite>| n.map(|n| n.suite()).ok_or_else(|| anyhow::anyhow!("no suite negotiated"));
                return Ok(Ok((suite(c.negotiated_cipher_suite())?, suite(s.negotiated_cipher_suite())?)));
            }
        }
        anyhow::bail!("the handshake never settled")
    }

    /// kiln plan 01a1cd8e862e7169a074db3d5fa33f3d, step 34: the server's and a runner's links settle on
    /// TLS13_AES_256_GCM_SHA384 at both ends, even with a peer that prefers ChaCha20-Poly1305 (red on hyper-quic's
    /// node provider, which takes its peer's order); and a peer offering ChaCha20-Poly1305 or AES-128-GCM alone finds
    /// no suite in common either way and is refused at its handshake, typed (re-allowing ChaCha20-Poly1305 in
    /// [`LINK_PROVIDER`] lets that peer through, failing this).
    #[test]
    fn s34_server_runner_links_take_aes_256_gcm_alone_at_both_ends() -> anyhow::Result<()> {
        use hyper_quic::rustls::{self, CipherSuite, Error, PeerIncompatible, crypto::CryptoProvider, crypto::aws_lc_rs::cipher_suite as suites};
        static CHACHA_FIRST: std::sync::LazyLock<CryptoProvider> = std::sync::LazyLock::new(|| CryptoProvider {
            cipher_suites: vec![suites::TLS13_CHACHA20_POLY1305_SHA256, suites::TLS13_AES_256_GCM_SHA384],
            ..hyper_quic::crypto::rustls::node_provider().clone()
        });
        static CHACHA_ONLY: std::sync::LazyLock<CryptoProvider> = std::sync::LazyLock::new(|| CryptoProvider {
            cipher_suites: vec![suites::TLS13_CHACHA20_POLY1305_SHA256],
            ..hyper_quic::crypto::rustls::node_provider().clone()
        });
        static AES_128_ONLY: std::sync::LazyLock<CryptoProvider> = std::sync::LazyLock::new(|| CryptoProvider {
            cipher_suites: vec![suites::TLS13_AES_128_GCM_SHA256],
            ..hyper_quic::crypto::rustls::node_provider().clone()
        });
        let dir = tempfile::tempdir()?;
        let pki = crate::pki::Pki::open_scratch(dir.path())?;
        let server_creds = credentials(&pki.ca_der, &pki.server_leaf(&[])?)?;
        let runner_creds = credentials(&pki.ca_der, &pki.issue_local("box")?)?;
        let server = || -> anyhow::Result<rustls::ServerConfig> { link_tls(&server_creds, true)?.server.ok_or_else(|| anyhow::anyhow!("no server side")) };
        let runner = || -> anyhow::Result<rustls::ClientConfig> { Ok(link_tls(&runner_creds, false)?.client) };
        assert!(link_tls(&runner_creds, false)?.server.is_none(), "a runner listens for no one");

        let aes = CipherSuite::TLS13_AES_256_GCM_SHA384;
        assert_eq!(handshake(runner()?, server()?)?.ok(), Some((aes, aes)), "both ends say AES-256-GCM");
        assert_eq!(handshake(client_on(&CHACHA_FIRST, &runner_creds)?, server()?)?.ok(), Some((aes, aes)), "a peer preferring ChaCha20-Poly1305 still gets AES-256-GCM");
        assert_eq!(handshake(runner()?, server_on(&CHACHA_FIRST, &server_creds)?)?.ok(), Some((aes, aes)));
        for (bad, provider) in [("ChaCha20-Poly1305", &CHACHA_ONLY), ("AES-128-GCM", &AES_128_ONLY)] {
            let refused = |r: Result<(CipherSuite, CipherSuite), (&'static str, Error)>| matches!(r, Err(("server", Error::PeerIncompatible(PeerIncompatible::NoCipherSuitesInCommon))));
            assert!(refused(handshake(client_on(provider, &runner_creds)?, server()?)?), "a runner offering {bad} alone is refused by the server");
            assert!(refused(handshake(runner()?, server_on(provider, &server_creds)?)?), "a server taking {bad} alone refuses the runner");
        }
        Ok(())
    }

    /// What the next connection of `rx`'s endpoint said its own TLS negotiated ([`NetEvent::Connected`]), skipping other
    /// events.
    async fn secured_of(rx: &crate::memory::queue::Receiver<crate::wire::fan::Routed>, deadline: Instant) -> anyhow::Result<Option<Secured>> {
        loop {
            if let NetEvent::Connected { secured, .. } = next_event(rx, deadline).await? {
                return Ok(secured);
            }
        }
    }

    /// kiln plan 01a1cd8e862e7169a074db3d5fa33f3d, step 34: each end of a link between the server and a runner (their
    /// endpoints on loopback) says what its own TLS negotiated as the link comes up: `TLS13_AES_256_GCM_SHA384` under
    /// [`LINK_PROVIDER`]'s first key exchange group, a hybrid post-quantum one, at both ends, named as kiln's API says
    /// them. An end that says none fails this.
    #[test]
    fn s34_both_ends_of_a_server_runner_link_say_aes_256_gcm_under_the_hybrid_group() -> anyhow::Result<()> {
        use hyper_quic::rustls::{CipherSuite, NamedGroup};
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let pki = crate::pki::Pki::open_scratch(dir.path())?;
            let addr = std::net::UdpSocket::bind("127.0.0.1:0")?.local_addr()?;
            let (_srv, srv_ev) = in_order(Spec { bind: addr, ca_der: pki.ca_der.clone(), leaf: pki.server_leaf(&[])?, server: true, dial_deadline: DIAL_DEADLINE, revoked_keys: Vec::new(), revoked_serials: Vec::new() })?;
            let (agent, agent_ev) = in_order(Spec { bind: "127.0.0.1:0".parse()?, ca_der: pki.ca_der.clone(), leaf: pki.issue_local("box")?, server: false, dial_deadline: Duration::from_secs(2), revoked_keys: Vec::new(), revoked_serials: Vec::new() })?;
            agent.command(Out::Connect { addr }).await;
            // Only ends a hang, as the other loopback tests' bounds do.
            let deadline = Instant::now() + Duration::from_secs(60);
            let server_end = secured_of(&srv_ev, deadline).await?;
            let runner_end = secured_of(&agent_ev, deadline).await?;
            let group = LINK_PROVIDER.kx_groups.first().map(|g| g.name()).ok_or_else(|| anyhow::anyhow!("the links' provider has no group"))?;
            assert!(matches!(group, NamedGroup::secp384r1MLKEM1024 | NamedGroup::X25519MLKEM768 | NamedGroup::secp256r1MLKEM768), "{group:?} is a hybrid post-quantum group");
            let want = Secured { suite: CipherSuite::TLS13_AES_256_GCM_SHA384, group };
            assert_eq!(server_end, Some(want), "the server's end");
            assert_eq!(runner_end, Some(want), "the runner's end");
            let said = want.said();
            assert_eq!((said.suite.as_str(), said.group.as_str()), ("TLS13_AES_256_GCM_SHA384", "secp384r1MLKEM1024"), "named as kiln's API says them");
            Ok(())
        })
    }

    /// K2 deliverable 1 & 5(a): `Kiln::RANKS == 3` (`Control=0, Interactive=1, Bulk=2`) while
    /// keeping `kind_code` wire-invariant (`Control => 1, Term => 2, Log => 3`).
    #[test]
    fn k2_kiln_class_ranks_and_wire_kind_code_invariance() {
        use hyper_transport::Classes as _;

        assert_eq!(Kiln::RANKS, 3);
        assert_eq!(Kiln::rank(Class::Control), 0);
        assert_eq!(Kiln::rank(Class::Interactive), 1);
        assert_eq!(Kiln::rank(Class::Bulk), 2);

        assert_eq!(Kiln::kind_code(Kind::Control), 1);
        assert_eq!(Kiln::kind_code(Kind::Term), 2);
        assert_eq!(Kiln::kind_code(Kind::Log), 3);
        assert_eq!(Kiln::kind_of(0), None);
        assert_eq!(Kiln::kind_of(1), Some(Kind::Control));
        assert_eq!(Kiln::kind_of(2), Some(Kind::Term));
        assert_eq!(Kiln::kind_of(3), Some(Kind::Log));
        assert_eq!(Kiln::kind_of(4), None);

        assert_eq!(Kiln::class_of(Kind::Control, Role::Server), Some(Class::Control));
        assert_eq!(Kiln::class_of(Kind::Term, Role::Server), Some(Class::Interactive));
        assert_eq!(Kiln::class_of(Kind::Log, Role::Server), Some(Class::Bulk));
        assert_eq!(Kiln::class_of(Kind::Control, Role::Agent), Some(Class::Control));
        assert_eq!(Kiln::class_of(Kind::Term, Role::Agent), Some(Class::Interactive));
        assert_eq!(Kiln::class_of(Kind::Log, Role::Agent), Some(Class::Bulk));

        assert_eq!(Kiln::frame_bound(Class::Control), 1 << 20);
        assert_eq!(Kiln::frame_bound(Class::Interactive), 1 << 20);
        assert_eq!(Kiln::frame_bound(Class::Bulk), 4 << 20);
    }

    /// K2 deliverable 1 & 5(a): opt-in two-stage outbound hub `LoadShedder` stays off when
    /// `!overload::enabled()`, sheds only job logs in Stage 1 (`LANE_LOGS`/`LANE_FENCED_LOGS`),
    /// adds `LANE_TERM` in Stage 2, unconditionally exempts `Class::Control`, `LANE_CONTROL`,
    /// `LANE_REACH`, `LANE_CONVO`, `LANE_FILES`, and auto-expires past `OUTBOUND_SHED_WINDOW`.
    #[test]
    fn k2_hub_outbound_shedder_opt_in_two_stage_exemptions_and_auto_expiry() {
        use crate::proto::{
            LANE_CONTROL, LANE_CONVO, LANE_FENCED_LOGS, LANE_FILES, LANE_LOGS, LANE_PORTS,
            LANE_REACH, LANE_STREAM, LANE_TERM,
        };
        let t0 = Instant::now();
        let mut shedder = HubOutboundShedder::default();

        // Opt-in gate: disabled overload never sheds even at level 2.
        shedder.sync(false, 2, t0);
        assert!(!shedder.active(t0));
        assert_eq!(shedder.decide(LANE_LOGS, Kind::Log, t0), ShedDecision::Admit);
        assert_eq!(shedder.decide(LANE_TERM, Kind::Term, t0), ShedDecision::Admit);

        // Stage 1 (max_level == 1): sheds outbound Kind::Log ONLY on sheddable job-log lanes.
        shedder.sync(true, 1, t0);
        assert!(shedder.active(t0));
        assert_eq!(shedder.decide(LANE_LOGS, Kind::Log, t0), ShedDecision::Shed);
        assert_eq!(shedder.decide(LANE_FENCED_LOGS, Kind::Log, t0), ShedDecision::Shed);
        assert_eq!(shedder.decide(LANE_TERM, Kind::Term, t0), ShedDecision::Admit);
        assert_eq!(shedder.decide(LANE_CONTROL, Kind::Control, t0), ShedDecision::Admit);
        assert_eq!(shedder.decide(LANE_CONVO, Kind::Log, t0), ShedDecision::Admit);
        assert_eq!(shedder.decide(LANE_FILES, Kind::Log, t0), ShedDecision::Admit);
        assert_eq!(shedder.decide(LANE_REACH, Kind::Term, t0), ShedDecision::Admit);
        assert_eq!(shedder.decide(LANE_REACH, Kind::Log, t0), ShedDecision::Admit);

        // Stage 2 (max_level >= 2): adds outbound LANE_TERM while keeping critical lanes exempt.
        let t1 = t0 + Duration::from_secs(1);
        shedder.sync(true, 2, t1);
        assert_eq!(shedder.decide(LANE_LOGS, Kind::Log, t1), ShedDecision::Shed);
        assert_eq!(shedder.decide(LANE_FENCED_LOGS, Kind::Log, t1), ShedDecision::Shed);
        assert_eq!(shedder.decide(LANE_TERM, Kind::Term, t1), ShedDecision::Shed);
        assert_eq!(shedder.decide(LANE_CONTROL, Kind::Control, t1), ShedDecision::Admit);
        assert_eq!(shedder.decide(LANE_CONVO, Kind::Log, t1), ShedDecision::Admit);
        assert_eq!(shedder.decide(LANE_FILES, Kind::Log, t1), ShedDecision::Admit);
        assert_eq!(shedder.decide(LANE_REACH, Kind::Term, t1), ShedDecision::Admit);
        assert_eq!(shedder.decide(LANE_PORTS, Kind::Term, t1), ShedDecision::Admit);
        assert_eq!(shedder.decide(LANE_STREAM, Kind::Term, t1), ShedDecision::Admit);

        // Bounded auto-expiry clears shedding once OUTBOUND_SHED_WINDOW passes without refresh.
        let expired = t1 + OUTBOUND_SHED_WINDOW + Duration::from_millis(1);
        assert!(!shedder.active(expired));
        assert_eq!(shedder.decide(LANE_LOGS, Kind::Log, expired), ShedDecision::Admit);
        assert_eq!(shedder.decide(LANE_TERM, Kind::Term, expired), ShedDecision::Admit);

        // Explicit clear on level == 0 restores Admit immediately.
        shedder.sync(true, 2, expired);
        assert_eq!(shedder.decide(LANE_LOGS, Kind::Log, expired), ShedDecision::Shed);
        shedder.sync(true, 0, expired);
        assert!(!shedder.active(expired));
        assert_eq!(shedder.decide(LANE_LOGS, Kind::Log, expired), ShedDecision::Admit);
    }

    /// K2 deliverable 3 & 5(c): server `ServerPathHealth` instantiates `FailSlowGrader` (never on
    /// 1-peer agent `net.rs`), grades a persistently slow peer across >= 3 peers while staying
    /// healthy on uniform slowdown, and tracks `Degrading`/`Progressing` flags without closing
    /// live connections.
    #[test]
    fn k2_server_path_health_fail_slow_and_degrading_progressing_signals() {
        let t0 = Instant::now();

        // Agent side (`server == false`): FailSlowGrader is NOT instantiated.
        let mut agent_health = ServerPathHealth::new(false, t0);
        assert!(agent_health.grader.is_none());
        agent_health.sample_rtts(t0 + Duration::from_secs(1), [(1, Some("hub".into()), Duration::from_millis(200))]);
        assert_eq!(agent_health.suspect_count, 0);
        assert_eq!(agent_health.drain_count, 0);

        // Server side (`server == true`): grades peer 4 slow across 4 peers over consecutive 10s windows.
        let transitions_before = fail_slow_transitions();
        let degrading_before = path_degrading_events();
        let progressing_before = path_progressing_events();
        {
            let mut srv_health = ServerPathHealth::new(true, t0);
            assert!(srv_health.grader.is_some());

            // 4 windows (each 10s, 6 samples per window): peer 4 is 10x slower than median (10ms vs 100ms).
            let mut cursor = t0;
            for _window in 0..4 {
                for step in 1..=6 {
                    let at = cursor + Duration::from_millis(step * 1500);
                    srv_health.sample_rtts(
                        at,
                        [
                            (1, Some("r1".into()), Duration::from_millis(10)),
                            (2, Some("r2".into()), Duration::from_millis(10)),
                            (3, Some("r3".into()), Duration::from_millis(10)),
                            (4, Some("r4-slow".into()), Duration::from_millis(100)),
                        ],
                    );
                }
                cursor += FAIL_SLOW_CONFIG.window;
                srv_health.sample_rtts(
                    cursor,
                    [
                        (1, Some("r1".into()), Duration::from_millis(10)),
                        (2, Some("r2".into()), Duration::from_millis(10)),
                        (3, Some("r3".into()), Duration::from_millis(10)),
                        (4, Some("r4-slow".into()), Duration::from_millis(100)),
                    ],
                );
            }
            assert_eq!(srv_health.grades.get(&1).copied(), Some(FailSlowGrade::Healthy));
            assert_eq!(srv_health.grades.get(&2).copied(), Some(FailSlowGrade::Healthy));
            assert_eq!(srv_health.grades.get(&3).copied(), Some(FailSlowGrade::Healthy));
            assert_eq!(srv_health.grades.get(&4).copied(), Some(FailSlowGrade::Drain));
            assert_eq!(srv_health.drain_count, 1);
            assert!(fail_slow_transitions() > transitions_before);

            // Even if peer 4 is omitted on the window-boundary evaluation tick itself, updating grades
            // across ALL tracked peers captures its recovery to Healthy in `srv_health.grades`!
            // (Run 4 windows because the last boundary tick above recorded one 100ms sample in the new window.)
            for _window in 0..4 {
                for step in 1..=6 {
                    let at = cursor + Duration::from_millis(step * 1500);
                    srv_health.sample_rtts(
                        at,
                        [
                            (1, Some("r1".into()), Duration::from_millis(10)),
                            (2, Some("r2".into()), Duration::from_millis(10)),
                            (3, Some("r3".into()), Duration::from_millis(10)),
                            (4, Some("r4-slow".into()), Duration::from_millis(10)),
                        ],
                    );
                }
                cursor += FAIL_SLOW_CONFIG.window;
                srv_health.sample_rtts(
                    cursor,
                    [
                        (1, Some("r1".into()), Duration::from_millis(10)),
                        (2, Some("r2".into()), Duration::from_millis(10)),
                        (3, Some("r3".into()), Duration::from_millis(10)),
                    ],
                );
            }
            assert_eq!(srv_health.grades.get(&4).copied(), Some(FailSlowGrade::Healthy));
            assert_eq!(srv_health.drain_count, 0);

            // Restore peer 4 to Drain (omitting peer 4 on boundary ticks too) to verify on_peer_gone cleanup.
            for _window in 0..4 {
                for step in 1..=6 {
                    let at = cursor + Duration::from_millis(step * 1500);
                    srv_health.sample_rtts(
                        at,
                        [
                            (1, Some("r1".into()), Duration::from_millis(10)),
                            (2, Some("r2".into()), Duration::from_millis(10)),
                            (3, Some("r3".into()), Duration::from_millis(10)),
                            (4, Some("r4-slow".into()), Duration::from_millis(100)),
                        ],
                    );
                }
                cursor += FAIL_SLOW_CONFIG.window;
                srv_health.sample_rtts(
                    cursor,
                    [
                        (1, Some("r1".into()), Duration::from_millis(10)),
                        (2, Some("r2".into()), Duration::from_millis(10)),
                        (3, Some("r3".into()), Duration::from_millis(10)),
                    ],
                );
            }
            assert_eq!(srv_health.grades.get(&4).copied(), Some(FailSlowGrade::Drain));
            assert_eq!(srv_health.drain_count, 1);

            // Degrading / Progressing flags update without closing live connections.
            srv_health.on_degrading(2, Some("r2"), 1);
            assert!(srv_health.degraded.contains(&2));
            assert!(path_degrading_events() > degrading_before);
            srv_health.on_progressing(2, Some("r2"), 1);
            assert!(!srv_health.degraded.contains(&2));
            assert!(path_progressing_events() > progressing_before);

            // Peer departure removes it from both degraded set and fail-slow gauges cleanly.
            srv_health.on_degrading(4, Some("r4-slow"), 1);
            srv_health.on_peer_gone(4);
            assert!(!srv_health.degraded.contains(&4));
            assert_eq!(srv_health.drain_count, 0);
        }
    }
}

