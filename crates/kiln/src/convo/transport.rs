//! Dual-plane peer-to-peer consensus transport types, framing, byte budgets, and per-peer
//! coalescing outbox for per-conversation Raft (`convo::raft`) over `hyper-datagram` (UDP
//! AES-256-GCM control plane) and `hyper-transport` (QUIC prioritized persistent lanes).
//!
//! Architecture:
//! - **UDP Control Plane (`hyper-datagram::Plane` + `PlaneSocket`)**: Dedicated UDP socket
//!   separate from QUIC's bulk congestion window (RFC 9221 §5), keyed from the peer's QUIC
//!   connection TLS 1.3 exporter (`hyper_datagram::EXPORTER_LABEL`). Packs `hyper-liveness`
//!   node-pair heartbeats, `hyper-swim` peer-address gossip hints, and per-conversation Raft
//!   control/small-append RPCs across all conversations into ONE 41B-overhead AES-256-GCM
//!   datagram per peer per flush.
//! - **QUIC Data & RPC Plane (`hyper-transport::Endpoint` + `Driver`)**: Prioritized persistent
//!   lanes (`Control`, `SessionRpc`, `RaftData`, `SnapshotBulk`) with `Event::LaneRoom`
//!   backpressure and bidirectional `ExchangeId` RPCs for `HarnessSend`.
//! - **`ConvoRaftOutbox`**: Non-blocking per-peer outbox isolating slow peers, coalescing
//!   replaceable Raft control RPCs (`Vote`, `PreVote`, `Heartbeat`, `TimeoutNow`, `AppendResponse`,
//!   empty `Append`) by `(session, RaftMsgClass)`, and routing non-empty appends/snapshots by
//!   exact path-MTU / frame-size byte budgets.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;

use hyper_datagram::{LENGTH_BYTES, OVERHEAD_BYTES, PeerId, Plane, Refusal as DatagramRefusal};
use hyper_raft::wire::{
    CHECKSUM_BYTES, ENTRY_FIXED_BYTES, HEADER_BYTES, MESSAGE_FIXED_BYTES,
    MESSAGE_RECORD_FIXED_BYTES, Record as _, VERSION as RAFT_WIRE_VERSION,
};
use hyper_transport::{Classes, LaneId, Refusal as TransportRefusal};
use serde::{Deserialize, Serialize};

/// ALPN for the prioritized persistent-lane peer-to-peer `hyper-transport` QUIC endpoint
/// (`proto::feature::P2P_TRANSPORT_V1`).
pub const P2P_TRANSPORT_ALPN: &[u8] = b"kiln-p2p-transport/1";

/// TLS 1.3 exporter label (RFC 5705 / RFC 8446 §7.5) binding a `PlaneHello` control frame to its
/// specific QUIC TLS handshake before installing `hyper-datagram` keys.
pub const PLANE_BIND_LABEL: &[u8] = b"EXPORTER-kiln-plane-bind-v1";

/// Persistent QUIC lane for control handshakes (`PlaneHello`).
pub const LANE_CONTROL: LaneId = 0;
/// Persistent QUIC lane reserved for session-scoped control notices (`HarnessSend` uses
/// bidirectional `ExchangeId` exchanges under [`P2pClass::SessionRpc`]).
pub const LANE_SESSION_RPC: LaneId = 1;
/// Persistent QUIC lane for ordered multi-KiB per-conversation Raft appends and fallback control
/// frames when a peer's UDP datagram plane is not keyed yet.
pub const LANE_RAFT_DATA: LaneId = 2;
/// Persistent QUIC lane for chunked `KRC1` / `MsgSnapshot` transfers (lowest priority so bulk
/// snapshots never starve heartbeats, votes, or interactive session RPCs).
pub const LANE_SNAPSHOT_BULK: LaneId = 3;
/// Total persistent unidirectional lanes opened per peer.
pub const LANES_PER_PEER: u32 = 4;

/// Datagram payload tag: `hyper-liveness` node-pair heartbeat (`[tag, to_run_be(8), beat..]`).
pub const DG_TAG_LIVENESS: u8 = 1;
/// Datagram payload tag: `hyper-swim` membership + peer-address gossip hint.
pub const DG_TAG_SWIM: u8 = 2;
/// Datagram payload tag: per-conversation Raft wire message (`[tag, sess_len_le(2), sess.., raft..]`).
pub const DG_TAG_CONVO_RAFT: u8 = 3;

/// Fixed bytes preceding a conversation Raft payload inside a `hyper-datagram` message:
/// 1-byte datagram tag + 2-byte little-endian session name length.
pub const DG_CONVO_HEADER_BYTES: usize = 1 + size_of::<u16>();

/// Maximum conversation session identifier length accepted at the boundary (`convo::inbox::session_ok`).
pub const MAX_SESSION_ID_BYTES: usize = 64;

/// Fixed bytes preceding a conversation Raft payload inside a QUIC lane frame:
/// 2-byte little-endian session name length.
pub const LANE_CONVO_HEADER_BYTES: usize = size_of::<u16>();

/// Fixed bytes preceding a `hyper-liveness` heartbeat inside a `hyper-datagram` message:
/// 1-byte datagram tag + 8-byte big-endian destination `run` fence.
pub const DG_LIVENESS_HEADER_BYTES: usize = 1 + size_of::<u64>();

/// Traffic priority classes for `hyper-transport::Endpoint` (strict priority: rank 0 first).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum P2pClass {
    /// `PlaneHello` and transport-level control handshakes.
    Control = 0,
    /// Interactive direct P2P session RPCs (`HarnessSend` / `P2pSendReply`).
    SessionRpc = 1,
    /// Ordered per-conversation Raft log appends (and fallback control frames).
    RaftData = 2,
    /// Bulk conversation snapshot transfers (`KRC1` chunks and `MsgSnapshot`).
    SnapshotBulk = 3,
}

/// Wire message kinds carried on the `hyper-transport` endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum P2pKind {
    PlaneHello = 1,
    HarnessSend = 2,
    RaftData = 3,
    SnapshotBulk = 4,
}

/// Connection orientation surfaced by `Directory::identify`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PeerRole {
    /// Local endpoint dialed the peer.
    Initiator,
    /// Peer dialed the local endpoint.
    Acceptor,
}

/// Deterministic `hyper_datagram::Role` derived purely from peer identities (`local < peer`),
/// immune to dial direction and simultaneous mutual-dial races.
pub const fn datagram_role_for(local: PeerId, peer: PeerId) -> hyper_datagram::Role {
    if local < peer {
        hyper_datagram::Role::Initiator
    } else {
        hyper_datagram::Role::Acceptor
    }
}

/// Whether `role` belongs to the canonical connection direction for `(local, peer)`: the peer with
/// the smaller `PeerId` is the canonical dialer (`Initiator`), and the peer with the larger
/// `PeerId` is the canonical acceptor (`Acceptor`), so both ends agree on the exact same boolean.
pub const fn is_canonical_role(local: PeerId, peer: PeerId, role: PeerRole) -> bool {
    if local < peer {
        matches!(role, PeerRole::Initiator)
    } else {
        matches!(role, PeerRole::Acceptor)
    }
}

/// `hyper-transport::Classes` definition for kiln's peer-to-peer consensus & session mesh.
#[derive(Clone, Copy, Debug, Default)]
pub struct P2pClasses;

impl Classes for P2pClasses {
    type Class = P2pClass;
    type Kind = P2pKind;
    type Role = PeerRole;

    const RANKS: u8 = 4;

    fn rank(class: Self::Class) -> u8 {
        match class {
            P2pClass::Control => 0,
            P2pClass::SessionRpc => 1,
            P2pClass::RaftData => 2,
            P2pClass::SnapshotBulk => 3,
        }
    }

    fn class_of(kind: Self::Kind, _role: Self::Role) -> Option<Self::Class> {
        Some(match kind {
            P2pKind::PlaneHello => P2pClass::Control,
            P2pKind::HarnessSend => P2pClass::SessionRpc,
            P2pKind::RaftData => P2pClass::RaftData,
            P2pKind::SnapshotBulk => P2pClass::SnapshotBulk,
        })
    }

    fn frame_bound(class: Self::Class) -> u64 {
        let max_msg = u64::try_from(crate::reach::wire::MAX_MESSAGE).unwrap_or(u64::MAX);
        // Include exact per-frame conversation framing overhead (`LANE_CONVO_HEADER_BYTES` +
        // `MAX_SESSION_ID_BYTES` from `convo::inbox::session_ok`) so a full-sized `MAX_MESSAGE`
        // Raft frame never hits `FrameTooLarge`.
        let lane_overhead =
            u64::try_from(LANE_CONVO_HEADER_BYTES.saturating_add(MAX_SESSION_ID_BYTES))
                .unwrap_or(u64::MAX);
        match class {
            // PlaneHello fits well inside one minimum QUIC datagram (RFC 9000 §14: 1200B);
            // allow 4× MIN_DATAGRAM for future optional fields.
            P2pClass::Control => hyper_transport::MIN_DATAGRAM.saturating_mul(4),
            P2pClass::SessionRpc => max_msg,
            P2pClass::RaftData | P2pClass::SnapshotBulk => max_msg.saturating_add(lane_overhead),
        }
    }

    fn kind_code(kind: Self::Kind) -> u16 {
        match kind {
            P2pKind::PlaneHello => 1,
            P2pKind::HarnessSend => 2,
            P2pKind::RaftData => 3,
            P2pKind::SnapshotBulk => 4,
        }
    }

    fn kind_of(code: u16) -> Option<Self::Kind> {
        match code {
            1 => Some(P2pKind::PlaneHello),
            2 => Some(P2pKind::HarnessSend),
            3 => Some(P2pKind::RaftData),
            4 => Some(P2pKind::SnapshotBulk),
            _ => None,
        }
    }

    fn lossless(class: Self::Class) -> bool {
        // Control and interactive session RPCs wait for budget; Raft replication frames are
        // retransmitted by Raft itself so one busy lane never head-of-line stalls other groups.
        matches!(class, P2pClass::Control | P2pClass::SessionRpc)
    }
}

/// Exchanged on [`LANE_CONTROL`] immediately after `Event::Connected` to agree on the shared
/// `hyper-datagram` epoch, bind the UDP `PlaneSocket` port to this QUIC TLS handshake, and carry
/// the node's current `hyper-liveness` run incarnation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaneHello {
    /// 8-byte TLS exporter tag (`PLANE_BIND_LABEL`) proving this frame belongs to the live QUIC
    /// connection whose TLS secret keys the datagram plane.
    pub conn_tag: [u8; 8],
    /// Local UDP port of this node's dedicated `PlaneSocket`.
    pub plane_port: u16,
    /// Minimum strictly-monotonic `hyper-datagram` epoch this node requires for this peer. Both
    /// ends install `local_min.max(remote_min)` so restarts never collide on an older epoch.
    pub min_epoch: u32,
    /// Current local `hyper-liveness` incarnation run counter (0 when liveness detector is off).
    pub run: u64,
    /// Optional advertised UDP `PlaneSocket` addresses (for peers behind multi-homed interfaces).
    #[serde(default)]
    pub plane_addrs: Vec<SocketAddr>,
    /// Domain-separated TLS exporter rekey generation on this QUIC connection (`0` on initial
    /// connect; incremented for seamless RFC 8446 §7.5 key rotation before `CONFIDENTIALITY_LIMIT`).
    #[serde(default)]
    pub rekey: u32,
}

/// Peer capabilities learned from the authenticated directory (`Announce.features`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerCaps {
    /// Peer speaks `proto::feature::P2P_TRANSPORT_V1` (ALPN `kiln-p2p-transport/1`).
    pub transport_v1: bool,
    /// Peer speaks `proto::feature::P2P_DATAGRAM_V1` (`hyper-datagram` UDP control plane).
    pub datagram_v1: bool,
    /// Peer speaks `proto::feature::P2P_REDIRECT` (`P2pSendReply::Redirect`, `SESSION_OWNER_QUERY`).
    pub redirect_v1: bool,
}

impl Default for PeerCaps {
    fn default() -> Self {
        Self { transport_v1: true, datagram_v1: true, redirect_v1: false }
    }
}

/// Encode a per-conversation Raft message for `hyper-datagram::Plane::queue` into `out`.
/// Returns `false` if `session` exceeds `u16::MAX` bytes.
pub fn encode_dg_convo_raft(session: &str, raft: &[u8], out: &mut Vec<u8>) -> bool {
    let Ok(slen) = u16::try_from(session.len()) else {
        return false;
    };
    out.clear();
    out.reserve(DG_CONVO_HEADER_BYTES.saturating_add(session.len()).saturating_add(raft.len()));
    out.push(DG_TAG_CONVO_RAFT);
    out.extend_from_slice(&slen.to_le_bytes());
    out.extend_from_slice(session.as_bytes());
    out.extend_from_slice(raft);
    true
}

/// Decode a `DG_TAG_CONVO_RAFT` message body (after stripping the leading tag byte).
pub fn decode_dg_convo_raft(body: &[u8]) -> Option<(&str, &[u8])> {
    let (len_bytes, rest) = body.split_first_chunk::<2>()?;
    let slen = usize::from(u16::from_le_bytes(*len_bytes));
    let (sess_bytes, raft) = rest.split_at_checked(slen)?;
    let session = std::str::from_utf8(sess_bytes).ok()?;
    Some((session, raft))
}

/// Encode a per-conversation Raft message for a persistent QUIC lane (`LANE_RAFT_DATA` or
/// `LANE_SNAPSHOT_BULK`) into `out`.
pub fn encode_lane_convo_raft(session: &str, raft: &[u8], out: &mut Vec<u8>) -> bool {
    let Ok(slen) = u16::try_from(session.len()) else {
        return false;
    };
    out.clear();
    out.reserve(LANE_CONVO_HEADER_BYTES.saturating_add(session.len()).saturating_add(raft.len()));
    out.extend_from_slice(&slen.to_le_bytes());
    out.extend_from_slice(session.as_bytes());
    out.extend_from_slice(raft);
    true
}

/// Decode a persistent QUIC lane frame for `P2pKind::RaftData` or `P2pKind::SnapshotBulk`.
pub fn decode_lane_convo_raft(frame: &[u8]) -> Option<(&str, &[u8])> {
    decode_dg_convo_raft(frame)
}

/// Exact maximum Raft wire payload bytes that fit inside ONE `hyper-datagram` message on a path
/// carrying `path_max_datagram` UDP payload bytes for a session id of length `session_len`.
pub const fn max_datagram_raft_payload(path_max_datagram: usize, session_len: usize) -> usize {
    path_max_datagram
        .saturating_sub(OVERHEAD_BYTES)
        .saturating_sub(LENGTH_BYTES)
        .saturating_sub(DG_CONVO_HEADER_BYTES)
        .saturating_sub(session_len)
}

/// Exact maximum entry payload bytes that fit inside ONE QUIC lane frame of `max_frame` bytes
/// carrying a single `hyper-raft` `MsgAppend` for a session id of length `session_len`.
/// Derived directly from `hyper_raft::wire` record headers — zero arbitrary constants.
pub const fn max_quic_raft_entry_bytes(max_frame: usize, session_len: usize) -> usize {
    max_frame
        .saturating_sub(LANE_CONVO_HEADER_BYTES)
        .saturating_sub(session_len)
        .saturating_sub(MESSAGE_RECORD_FIXED_BYTES)
        .saturating_sub(ENTRY_FIXED_BYTES)
}

/// Exact number of Raft entries of `entry_payload_bytes` each that fit inside ONE UDP datagram
/// on a path of `path_max_datagram` bytes for a session id of length `session_len`.
pub const fn max_raft_entries_per_datagram(
    path_max_datagram: usize,
    session_len: usize,
    entry_payload_bytes: usize,
) -> usize {
    let available = max_datagram_raft_payload(path_max_datagram, session_len)
        .saturating_sub(MESSAGE_RECORD_FIXED_BYTES);
    let per_entry = ENTRY_FIXED_BYTES.saturating_add(entry_payload_bytes);
    if per_entry == 0 {
        return 0;
    }
    available / per_entry
}

/// O(1) classification of an encoded `hyper_raft::proto::Message` (or `KRC1` chunked snapshot)
/// directly from its wire header without deserializing entries or contexts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RaftMsgClass {
    /// `MsgRequestVote` — coalescable per `(session, Vote)`.
    Vote,
    /// `MsgRequestPreVote` — coalescable independently of `Vote`.
    PreVote,
    /// `MsgRequestVoteResponse` — coalescable per `(session, VoteResponse)`.
    VoteResponse,
    /// `MsgRequestPreVoteResponse` — coalescable independently of `VoteResponse`.
    PreVoteResponse,
    /// `MsgHeartbeat` with empty context — coalescable per `(session, Heartbeat)`.
    Heartbeat,
    /// `MsgHeartbeatResponse` with empty context — coalescable.
    HeartbeatResponse,
    /// `MsgTransferLeader` — coalescable independently of `TimeoutNow`.
    Transfer,
    /// `MsgTimeoutNow` — coalescable independently of `Transfer`.
    TimeoutNow,
    /// `MsgAppendResponse` without context or `request_snapshot` — coalescable.
    AppendResponse,
    /// `MsgAppend` with zero entries, empty context, and `request_snapshot == 0` — coalescable.
    EmptyAppend,
    /// Control frame carrying a non-empty context (e.g. `KPV1`/`KGR1`/`KGW2` witness/probe) or
    /// `request_snapshot > 0` — never coalesced so distinct nonces and repair asks are preserved.
    ContextControl,
    /// `MsgReadIndex` / `MsgReadIndexResp` — ordered, UDP-eligible when fitting path MTU.
    ReadIndex,
    /// `MsgAppend` carrying >= 1 log entry — ordered, never coalesced; rides UDP when it fits
    /// `max_datagram_raft_payload` and no QUIC append backlog exists, else QUIC `LANE_RAFT_DATA`.
    DataAppend,
    /// `MsgSnapshot` or `KRC1` chunked snapshot — ordered, NEVER coalesced, ALWAYS QUIC
    /// `LANE_SNAPSHOT_BULK`.
    Snapshot,
    /// Unrecognized / opaque payload (e.g. direct unit-test frames) — ordered, never coalesced.
    Opaque,
}

impl RaftMsgClass {
    /// Whether a newer message of this class for the same `(peer, session)` safely supersedes an
    /// undelivered older message sitting in the peer's outbox.
    pub const fn is_coalescable(self) -> bool {
        matches!(
            self,
            Self::Vote
                | Self::PreVote
                | Self::VoteResponse
                | Self::PreVoteResponse
                | Self::Heartbeat
                | Self::HeartbeatResponse
                | Self::Transfer
                | Self::TimeoutNow
                | Self::AppendResponse
                | Self::EmptyAppend
        )
    }

    /// Whether this class is eligible to ride the UDP `hyper-datagram` control plane when it fits
    /// the peer's measured path MTU.
    pub const fn udp_eligible(self) -> bool {
        !matches!(self, Self::Snapshot)
    }
}

/// Wire byte indices from `hyper_raft::wire::Message` (`docs/raft.md` §3.1):
/// `[0] = VERSION`, `[1] = Message::KIND (1)`, `[2] = message_kind`, `[3] = flags`,
/// `[4..76] = 9 × u64` (`to, from, term, log_term, index, commit, commit_term, request_snapshot, reject_hint`),
/// `[76..84] = priority (i64)`, `[84..88] = entries.len() (u32 LE)`, `[88..92] = context.len() (u32 LE)`.
const MIN_RAFT_MSG_RECORD_BYTES: usize = HEADER_BYTES + MESSAGE_FIXED_BYTES + CHECKSUM_BYTES;
const MSG_KIND_OFFSET: usize = 2;
const REQUEST_SNAPSHOT_OFFSET: usize = HEADER_BYTES + 1 + 1 + 7 * 8;
const ENTRIES_LEN_OFFSET: usize = HEADER_BYTES + 1 + 1 + 9 * 8 + 8;
const CONTEXT_LEN_OFFSET: usize = ENTRIES_LEN_OFFSET + 4;

/// Classify an encoded conversation Raft wire frame in O(1) time with zero allocations.
pub fn classify_raft_wire(bytes: &[u8]) -> RaftMsgClass {
    if bytes.starts_with(b"KRC1") {
        return RaftMsgClass::Snapshot;
    }
    if bytes.len() < MIN_RAFT_MSG_RECORD_BYTES {
        return RaftMsgClass::Opaque;
    }
    let Some(&ver) = bytes.first() else {
        return RaftMsgClass::Opaque;
    };
    let Some(&rec_kind) = bytes.get(1) else {
        return RaftMsgClass::Opaque;
    };
    if ver != RAFT_WIRE_VERSION || rec_kind != hyper_raft::proto::Message::KIND {
        return RaftMsgClass::Opaque;
    }
    let Some(&msg_kind) = bytes.get(MSG_KIND_OFFSET) else {
        return RaftMsgClass::Opaque;
    };
    let request_snapshot = bytes
        .get(REQUEST_SNAPSHOT_OFFSET..REQUEST_SNAPSHOT_OFFSET + 8)
        .and_then(|s| <[u8; 8]>::try_from(s).ok())
        .map_or(0, u64::from_le_bytes);
    let entries_len = bytes
        .get(ENTRIES_LEN_OFFSET..ENTRIES_LEN_OFFSET + 4)
        .and_then(|s| <[u8; 4]>::try_from(s).ok())
        .map_or(0, u32::from_le_bytes);
    let context_len = bytes
        .get(CONTEXT_LEN_OFFSET..CONTEXT_LEN_OFFSET + 4)
        .and_then(|s| <[u8; 4]>::try_from(s).ok())
        .map_or(0, u32::from_le_bytes);

    match msg_kind {
        // MsgAppend (3)
        3 => {
            if entries_len > 0 {
                RaftMsgClass::DataAppend
            } else if context_len > 0 || request_snapshot > 0 {
                RaftMsgClass::ContextControl
            } else {
                RaftMsgClass::EmptyAppend
            }
        }
        // MsgAppendResponse (4)
        4 => {
            if context_len > 0 || request_snapshot > 0 {
                RaftMsgClass::ContextControl
            } else {
                RaftMsgClass::AppendResponse
            }
        }
        // MsgRequestVote (5)
        5 => RaftMsgClass::Vote,
        // MsgRequestVoteResponse (6)
        6 => RaftMsgClass::VoteResponse,
        // MsgSnapshot (7)
        7 => RaftMsgClass::Snapshot,
        // MsgHeartbeat (8)
        8 => {
            if context_len == 0 {
                RaftMsgClass::Heartbeat
            } else {
                RaftMsgClass::ContextControl
            }
        }
        // MsgHeartbeatResponse (9)
        9 => {
            if context_len == 0 {
                RaftMsgClass::HeartbeatResponse
            } else {
                RaftMsgClass::ContextControl
            }
        }
        // MsgTransferLeader (13)
        13 => RaftMsgClass::Transfer,
        // MsgTimeoutNow (14)
        14 => RaftMsgClass::TimeoutNow,
        // MsgReadIndex (15) | MsgReadIndexResp (16)
        15 | 16 => RaftMsgClass::ReadIndex,
        // MsgRequestPreVote (17)
        17 => RaftMsgClass::PreVote,
        // MsgRequestPreVoteResponse (18)
        18 => RaftMsgClass::PreVoteResponse,
        _ => RaftMsgClass::Opaque,
    }
}

/// Which plane a queued Raft message prefers for delivery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoutePlane {
    UdpDatagram,
    QuicRaftData,
    QuicSnapshotBulk,
}

/// Decide the optimal delivery plane from message classification, session id length, payload size,
/// peer's measured path MTU, and whether the peer's UDP datagram plane is currently keyed & enabled.
pub const fn select_route(
    class: RaftMsgClass,
    session_len: usize,
    payload_len: usize,
    path_max_datagram: usize,
    datagram_ready: bool,
    has_quic_data_backlog: bool,
) -> RoutePlane {
    if matches!(class, RaftMsgClass::Snapshot) {
        return RoutePlane::QuicSnapshotBulk;
    }
    if datagram_ready
        && class.udp_eligible()
        && payload_len <= max_datagram_raft_payload(path_max_datagram, session_len)
        && (!matches!(class, RaftMsgClass::DataAppend) || !has_quic_data_backlog)
    {
        return RoutePlane::UdpDatagram;
    }
    RoutePlane::QuicRaftData
}

struct QueuedRaft {
    session: String,
    bytes: Vec<u8>,
    class: RaftMsgClass,
}

impl QueuedRaft {
    fn footprint(&self) -> usize {
        self.session.len().saturating_add(self.bytes.len())
    }
}

/// Per-peer isolated outbox state.
struct PeerOutbox {
    /// Coalesced control RPCs keyed by `(session, class)` — newer replaces older in place.
    control: HashMap<(String, RaftMsgClass), Vec<u8>>,
    /// FIFO fairness order over coalesced control keys.
    control_order: VecDeque<(String, RaftMsgClass)>,
    /// Ordered UDP-eligible non-coalescable frames (small appends, context-carrying probes, opaque).
    small_ordered: VecDeque<QueuedRaft>,
    /// Ordered frames bound for QUIC `LANE_RAFT_DATA`.
    data_lane: VecDeque<QueuedRaft>,
    /// Ordered frames bound for QUIC `LANE_SNAPSHOT_BULK`.
    snapshot_lane: VecDeque<QueuedRaft>,
    /// Sessions currently having >= 1 `DataAppend` queued on `data_lane`, so later appends for the
    /// same session stay ordered behind it on QUIC instead of overtaking via UDP.
    data_sessions: HashMap<String, usize>,
    /// Total queued payload bytes for this peer across all queues.
    bytes: usize,
}

impl PeerOutbox {
    fn new() -> Self {
        Self {
            control: HashMap::new(),
            control_order: VecDeque::new(),
            small_ordered: VecDeque::new(),
            data_lane: VecDeque::new(),
            snapshot_lane: VecDeque::new(),
            data_sessions: HashMap::new(),
            bytes: 0,
        }
    }

    fn is_empty(&self) -> bool {
        self.control.is_empty()
            && self.small_ordered.is_empty()
            && self.data_lane.is_empty()
            && self.snapshot_lane.is_empty()
    }

    fn push_data_lane(&mut self, item: QueuedRaft) {
        self.bytes = self.bytes.saturating_add(item.footprint());
        if matches!(item.class, RaftMsgClass::DataAppend) {
            *self.data_sessions.entry(item.session.clone()).or_default() += 1;
        }
        self.data_lane.push_back(item);
    }

    fn pop_data_lane(&mut self) -> Option<QueuedRaft> {
        let item = self.data_lane.pop_front()?;
        self.bytes = self.bytes.saturating_sub(item.footprint());
        if matches!(item.class, RaftMsgClass::DataAppend)
            && let Some(count) = self.data_sessions.get_mut(&item.session)
        {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.data_sessions.remove(&item.session);
            }
        }
        Some(item)
    }

    fn push_front_data_lane(&mut self, item: QueuedRaft) {
        self.bytes = self.bytes.saturating_add(item.footprint());
        if matches!(item.class, RaftMsgClass::DataAppend) {
            *self.data_sessions.entry(item.session.clone()).or_default() += 1;
        }
        self.data_lane.push_front(item);
    }
}

/// Telemetry counters for [`ConvoRaftOutbox`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OutboxStats {
    /// Control RPCs superseded in place by a newer RPC of the same `(peer, session, class)`.
    pub coalesced: u64,
    /// Messages packed into the UDP `hyper-datagram` plane.
    pub packed_udp: u64,
    /// Messages sent on QUIC `LANE_RAFT_DATA`.
    pub sent_quic_data: u64,
    /// Messages sent on QUIC `LANE_SNAPSHOT_BULK`.
    pub sent_quic_snapshot: u64,
    /// Messages refused because the peer's isolated byte budget was full.
    pub rejected_full: u64,
    /// Unexpected `send_frame` errors on persistent QUIC lanes (excluding `LaneFull`/`NotConnected`).
    pub send_errors: u64,
}

/// Outcome of draining a peer's UDP-eligible messages into `hyper_datagram::Plane`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DatagramDrain {
    /// Messages queued into the peer's current `hyper-datagram` packet.
    pub queued: usize,
    /// True when the peer's current datagram hit `Refusal::Busy` and more UDP-eligible messages
    /// remain pending for the next flush.
    pub datagram_full: bool,
    /// True when at least one message exceeded the peer's MTU and was promoted to `LANE_RAFT_DATA`.
    pub promoted_to_quic: bool,
}

/// Outcome of draining a persistent QUIC lane (`LANE_RAFT_DATA` or `LANE_SNAPSHOT_BULK`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LaneDrain {
    pub sent: usize,
    /// True when the lane returned `Refusal::LaneFull` and waits for `Event::LaneRoom`.
    pub lane_full: bool,
}

/// Non-blocking, per-peer coalescing Raft outbox modeled on Hyperscale's `RaftPeerOutbox`.
///
/// Guarantees:
/// - **Per-peer isolation:** a stalled peer fills only its own byte cap (`per_peer_bytes`) and
///   never blocks or evicts healthy peers.
/// - **Bounded control memory:** replaceable control RPCs coalesce in place by `(session, class)`
///   so memory stays `O(peers × active_sessions)` even during floods or slow links, and control
///   supersedes even when the peer's bulk/data queue is full.
/// - **Zero-copy routing:** routes control and small appends onto the UDP AES-256-GCM datagram
///   plane and multi-KiB appends/snapshots onto prioritized QUIC lanes.
pub struct ConvoRaftOutbox {
    peers: HashMap<PeerId, PeerOutbox>,
    per_peer_bytes: usize,
    stats: OutboxStats,
}

impl ConvoRaftOutbox {
    /// Create an outbox whose per-peer byte cap is derived from the transport window budget.
    pub fn new(per_peer_bytes: usize) -> Self {
        Self {
            peers: HashMap::new(),
            per_peer_bytes: per_peer_bytes.max(crate::reach::wire::MAX_MESSAGE),
            stats: OutboxStats::default(),
        }
    }

    pub fn stats(&self) -> OutboxStats {
        self.stats
    }

    pub fn queued_bytes(&self, peer: PeerId) -> usize {
        self.peers.get(&peer).map_or(0, |p| p.bytes)
    }

    pub fn has_pending(&self, peer: PeerId) -> bool {
        self.peers.get(&peer).is_some_and(|p| !p.is_empty())
    }

    pub fn peers_with_pending(&self, out: &mut Vec<PeerId>) {
        out.clear();
        for (&peer, box_) in &self.peers {
            if !box_.is_empty() {
                out.push(peer);
            }
        }
        out.sort_unstable();
    }

    /// Discard all queued messages for a removed/revoked peer.
    pub fn forget_peer(&mut self, peer: PeerId) {
        self.peers.remove(&peer);
    }

    /// Enqueue a per-conversation Raft message for `peer`. Returns `false` only if `peer`'s
    /// isolated byte cap is full for a non-coalescable data/snapshot frame (coalescable control
    /// replacements always succeed so heartbeats/votes are never starved by bulk transfers).
    pub fn enqueue(
        &mut self,
        peer: PeerId,
        session: String,
        bytes: Vec<u8>,
        path_max_datagram: usize,
        datagram_ready: bool,
    ) -> bool {
        let class = classify_raft_wire(&bytes);
        let box_ = self.peers.entry(peer).or_insert_with(PeerOutbox::new);

        if class.is_coalescable() {
            let key = (session, class);
            if let Some(existing) = box_.control.get_mut(&key) {
                let old_len = existing.len();
                let new_len = bytes.len();
                *existing = bytes;
                box_.bytes = box_.bytes.saturating_sub(old_len).saturating_add(new_len);
                self.stats.coalesced = self.stats.coalesced.saturating_add(1);
                return true;
            }
            // Admit fresh control RPC even if bulk/data queues are at budget so elections and
            // heartbeats stay unstarved under snapshot load (bounded by O(active_sessions)).
            let add = key.0.len().saturating_add(bytes.len());
            box_.bytes = box_.bytes.saturating_add(add);
            box_.control_order.push_back(key.clone());
            box_.control.insert(key, bytes);
            return true;
        }

        let add = session.len().saturating_add(bytes.len());
        if box_.bytes.saturating_add(add) > self.per_peer_bytes {
            self.stats.rejected_full = self.stats.rejected_full.saturating_add(1);
            return false;
        }

        let has_backlog = box_.data_sessions.contains_key(&session);
        let route = select_route(
            class,
            session.len(),
            bytes.len(),
            path_max_datagram,
            datagram_ready,
            has_backlog,
        );
        let item = QueuedRaft { session, bytes, class };
        match route {
            RoutePlane::UdpDatagram => {
                box_.bytes = box_.bytes.saturating_add(item.footprint());
                box_.small_ordered.push_back(item);
            }
            RoutePlane::QuicRaftData => {
                box_.push_data_lane(item);
            }
            RoutePlane::QuicSnapshotBulk => {
                box_.bytes = box_.bytes.saturating_add(item.footprint());
                box_.snapshot_lane.push_back(item);
            }
        }
        true
    }

    /// Pack pending UDP-eligible messages for `peer` into `plane` (control RPCs first, then
    /// small ordered appends/probes) until the peer's current datagram fills (`Refusal::Busy`) or
    /// queues empty. Messages exceeding the peer's path MTU (`Refusal::TooLarge`) are promoted
    /// seamlessly to `LANE_RAFT_DATA`.
    pub fn drain_for_plane(
        &mut self,
        peer: PeerId,
        plane: &mut Plane,
        path_max_datagram: usize,
        scratch: &mut Vec<u8>,
    ) -> DatagramDrain {
        let mut outcome = DatagramDrain::default();
        let Some(box_) = self.peers.get_mut(&peer) else {
            return outcome;
        };

        // 1. Coalesced control RPCs first (votes, heartbeats, transfers, append responses).
        while let Some(key) = box_.control_order.pop_front() {
            let Some(payload) = box_.control.remove(&key) else {
                continue;
            };
            let footprint = key.0.len().saturating_add(payload.len());
            if payload.len() > max_datagram_raft_payload(path_max_datagram, key.0.len())
                || !encode_dg_convo_raft(&key.0, &payload, scratch)
            {
                box_.bytes = box_.bytes.saturating_sub(footprint);
                box_.push_data_lane(QueuedRaft { session: key.0, bytes: payload, class: key.1 });
                outcome.promoted_to_quic = true;
                continue;
            }
            match plane.queue(peer, scratch) {
                Ok(()) => {
                    box_.bytes = box_.bytes.saturating_sub(footprint);
                    outcome.queued = outcome.queued.saturating_add(1);
                    self.stats.packed_udp = self.stats.packed_udp.saturating_add(1);
                }
                Err(DatagramRefusal::Busy) => {
                    // Put back at front for the next flush; preserve fairness order.
                    box_.control_order.push_front(key.clone());
                    box_.control.insert(key, payload);
                    outcome.datagram_full = true;
                    return outcome;
                }
                Err(DatagramRefusal::TooLarge | DatagramRefusal::UnknownPeer) => {
                    // Path shrank or epoch not installed yet: promote seamlessly to QUIC lane.
                    box_.bytes = box_.bytes.saturating_sub(footprint);
                    box_.push_data_lane(QueuedRaft { session: key.0, bytes: payload, class: key.1 });
                    outcome.promoted_to_quic = true;
                }
                Err(_) => {
                    box_.bytes = box_.bytes.saturating_sub(footprint);
                    box_.push_data_lane(QueuedRaft { session: key.0, bytes: payload, class: key.1 });
                    outcome.promoted_to_quic = true;
                }
            }
        }

        // 2. Small ordered frames (small appends, context-bearing heartbeats, ReadIndex).
        // Collect promoted items in FIFO order and prepend them to `data_lane` so earlier
        // `DataAppend` frames never invert behind later large appends already queued on QUIC!
        let mut promoted_front = Vec::new();
        while let Some(item) = box_.small_ordered.pop_front() {
            let footprint = item.footprint();
            let blocked_by_quic = matches!(item.class, RaftMsgClass::DataAppend)
                && box_.data_sessions.contains_key(&item.session);
            if blocked_by_quic
                || item.bytes.len() > max_datagram_raft_payload(path_max_datagram, item.session.len())
                || !encode_dg_convo_raft(&item.session, &item.bytes, scratch)
            {
                box_.bytes = box_.bytes.saturating_sub(footprint);
                promoted_front.push(item);
                outcome.promoted_to_quic = true;
                continue;
            }
            match plane.queue(peer, scratch) {
                Ok(()) => {
                    box_.bytes = box_.bytes.saturating_sub(footprint);
                    outcome.queued = outcome.queued.saturating_add(1);
                    self.stats.packed_udp = self.stats.packed_udp.saturating_add(1);
                }
                Err(DatagramRefusal::Busy) => {
                    box_.small_ordered.push_front(item);
                    outcome.datagram_full = true;
                    break;
                }
                Err(_) => {
                    box_.bytes = box_.bytes.saturating_sub(footprint);
                    promoted_front.push(item);
                    outcome.promoted_to_quic = true;
                }
            }
        }
        for item in promoted_front.into_iter().rev() {
            box_.push_front_data_lane(item);
        }

        outcome
    }

    /// Drain frames for `peer` onto QUIC `LANE_RAFT_DATA`. When `datagram_ready` is `false` (e.g.
    /// peer lacks `p2p-datagram-v1` or `PlaneHello` has not completed yet), queued control and
    /// small-ordered frames also drain seamlessly over `LANE_RAFT_DATA` so consensus never stalls.
    pub fn drain_raft_data_lane<F>(
        &mut self,
        peer: PeerId,
        datagram_ready: bool,
        scratch: &mut Vec<u8>,
        mut send: F,
    ) -> LaneDrain
    where
        F: FnMut(&[u8]) -> Result<(), TransportRefusal>,
    {
        let mut drain = LaneDrain::default();
        let Some(box_) = self.peers.get_mut(&peer) else {
            return drain;
        };

        if !datagram_ready {
            while let Some(key) = box_.control_order.pop_front() {
                let Some(payload) = box_.control.remove(&key) else {
                    continue;
                };
                if !encode_lane_convo_raft(&key.0, &payload, scratch) {
                    box_.bytes = box_.bytes.saturating_sub(key.0.len().saturating_add(payload.len()));
                    continue;
                }
                match send(scratch) {
                    Ok(()) => {
                        box_.bytes = box_.bytes.saturating_sub(key.0.len().saturating_add(payload.len()));
                        drain.sent = drain.sent.saturating_add(1);
                        self.stats.sent_quic_data = self.stats.sent_quic_data.saturating_add(1);
                    }
                    Err(TransportRefusal::LaneFull | TransportRefusal::NotConnected) => {
                        box_.control_order.push_front(key.clone());
                        box_.control.insert(key, payload);
                        drain.lane_full = true;
                        return drain;
                    }
                    Err(err) => {
                        box_.bytes = box_.bytes.saturating_sub(key.0.len().saturating_add(payload.len()));
                        self.stats.send_errors = self.stats.send_errors.saturating_add(1);
                        tracing::warn!(peer, session = %key.0, ?err, bytes = scratch.len(), "direct QUIC control fallback send_frame failed");
                    }
                }
            }
            while let Some(item) = box_.small_ordered.pop_front() {
                if !encode_lane_convo_raft(&item.session, &item.bytes, scratch) {
                    box_.bytes = box_.bytes.saturating_sub(item.footprint());
                    continue;
                }
                match send(scratch) {
                    Ok(()) => {
                        box_.bytes = box_.bytes.saturating_sub(item.footprint());
                        drain.sent = drain.sent.saturating_add(1);
                        self.stats.sent_quic_data = self.stats.sent_quic_data.saturating_add(1);
                    }
                    Err(TransportRefusal::LaneFull | TransportRefusal::NotConnected) => {
                        box_.small_ordered.push_front(item);
                        drain.lane_full = true;
                        return drain;
                    }
                    Err(err) => {
                        box_.bytes = box_.bytes.saturating_sub(item.footprint());
                        self.stats.send_errors = self.stats.send_errors.saturating_add(1);
                        tracing::warn!(peer, session = %item.session, ?err, bytes = scratch.len(), "direct QUIC small-ordered fallback send_frame failed");
                    }
                }
            }
        }

        while let Some(item) = box_.pop_data_lane() {
            if !encode_lane_convo_raft(&item.session, &item.bytes, scratch) {
                continue;
            }
            match send(scratch) {
                Ok(()) => {
                    drain.sent = drain.sent.saturating_add(1);
                    self.stats.sent_quic_data = self.stats.sent_quic_data.saturating_add(1);
                }
                Err(TransportRefusal::LaneFull | TransportRefusal::NotConnected) => {
                    box_.push_front_data_lane(item);
                    drain.lane_full = true;
                    return drain;
                }
                Err(err) => {
                    self.stats.send_errors = self.stats.send_errors.saturating_add(1);
                    tracing::warn!(peer, session = %item.session, ?err, bytes = scratch.len(), "direct QUIC LANE_RAFT_DATA send_frame failed");
                }
            }
        }

        drain
    }

    /// Drain bulk snapshots for `peer` onto QUIC `LANE_SNAPSHOT_BULK`.
    pub fn drain_snapshot_lane<F>(&mut self, peer: PeerId, scratch: &mut Vec<u8>, mut send: F) -> LaneDrain
    where
        F: FnMut(&[u8]) -> Result<(), TransportRefusal>,
    {
        let mut drain = LaneDrain::default();
        let Some(box_) = self.peers.get_mut(&peer) else {
            return drain;
        };
        while let Some(item) = box_.snapshot_lane.pop_front() {
            if !encode_lane_convo_raft(&item.session, &item.bytes, scratch) {
                box_.bytes = box_.bytes.saturating_sub(item.footprint());
                continue;
            }
            match send(scratch) {
                Ok(()) => {
                    box_.bytes = box_.bytes.saturating_sub(item.footprint());
                    drain.sent = drain.sent.saturating_add(1);
                    self.stats.sent_quic_snapshot = self.stats.sent_quic_snapshot.saturating_add(1);
                }
                Err(TransportRefusal::LaneFull | TransportRefusal::NotConnected) => {
                    box_.snapshot_lane.push_front(item);
                    drain.lane_full = true;
                    return drain;
                }
                Err(err) => {
                    box_.bytes = box_.bytes.saturating_sub(item.footprint());
                    self.stats.send_errors = self.stats.send_errors.saturating_add(1);
                    tracing::warn!(peer, session = %item.session, ?err, bytes = scratch.len(), "direct QUIC LANE_SNAPSHOT_BULK send_frame failed");
                }
            }
        }
        drain
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyper_datagram::{ExporterSecret, PlaneLimits, Role, SECRET_BYTES};
    use hyper_raft::proto::{Entry, Message, MessageType};

    fn make_msg(kind: MessageType, entries: Vec<Entry>, context: Vec<u8>) -> Vec<u8> {
        let msg = Message {
            msg_type: kind,
            to: 2,
            from: 1,
            term: 3,
            entries,
            context,
            ..Default::default()
        };
        msg.encode_to_vec()
    }

    #[test]
    fn classify_matches_hyper_raft_wire_records() {
        assert_eq!(classify_raft_wire(&make_msg(MessageType::MsgRequestVote, vec![], vec![])), RaftMsgClass::Vote);
        assert_eq!(classify_raft_wire(&make_msg(MessageType::MsgRequestPreVote, vec![], vec![])), RaftMsgClass::PreVote);
        assert_eq!(classify_raft_wire(&make_msg(MessageType::MsgRequestVoteResponse, vec![], vec![])), RaftMsgClass::VoteResponse);
        assert_eq!(classify_raft_wire(&make_msg(MessageType::MsgRequestPreVoteResponse, vec![], vec![])), RaftMsgClass::PreVoteResponse);
        assert_eq!(classify_raft_wire(&make_msg(MessageType::MsgHeartbeat, vec![], vec![])), RaftMsgClass::Heartbeat);
        assert_eq!(classify_raft_wire(&make_msg(MessageType::MsgHeartbeat, vec![], b"KPV1nonce".to_vec())), RaftMsgClass::ContextControl);
        assert_eq!(classify_raft_wire(&make_msg(MessageType::MsgHeartbeatResponse, vec![], vec![])), RaftMsgClass::HeartbeatResponse);
        assert_eq!(classify_raft_wire(&make_msg(MessageType::MsgTimeoutNow, vec![], vec![])), RaftMsgClass::TimeoutNow);
        assert_eq!(classify_raft_wire(&make_msg(MessageType::MsgTransferLeader, vec![], vec![])), RaftMsgClass::Transfer);
        assert_eq!(classify_raft_wire(&make_msg(MessageType::MsgAppendResponse, vec![], vec![])), RaftMsgClass::AppendResponse);
        assert_eq!(classify_raft_wire(&make_msg(MessageType::MsgAppendResponse, vec![], b"KGW2digest".to_vec())), RaftMsgClass::ContextControl);
        let req_snap = Message {
            msg_type: MessageType::MsgAppendResponse,
            to: 2,
            from: 1,
            term: 3,
            request_snapshot: 42,
            ..Default::default()
        };
        assert_eq!(classify_raft_wire(&req_snap.encode_to_vec()), RaftMsgClass::ContextControl);
        assert_eq!(classify_raft_wire(&make_msg(MessageType::MsgAppend, vec![], vec![])), RaftMsgClass::EmptyAppend);
        assert_eq!(classify_raft_wire(&make_msg(MessageType::MsgAppend, vec![], b"KGR1digest".to_vec())), RaftMsgClass::ContextControl);
        let e = Entry { data: b"hello".to_vec(), ..Default::default() };
        assert_eq!(classify_raft_wire(&make_msg(MessageType::MsgAppend, vec![e], vec![])), RaftMsgClass::DataAppend);
        assert_eq!(classify_raft_wire(&make_msg(MessageType::MsgSnapshot, vec![], vec![])), RaftMsgClass::Snapshot);
        assert_eq!(classify_raft_wire(b"KRC1chunkpayload"), RaftMsgClass::Snapshot);
        assert_eq!(classify_raft_wire(&[1, 2, 3, 4]), RaftMsgClass::Opaque);
    }

    #[test]
    fn promoted_small_data_append_preserves_fifo_order_ahead_of_quic_backlog() -> anyhow::Result<()> {
        let mut sender = Plane::new(1, PlaneLimits { max_peers: 4, epochs_per_peer: 2, window_limit: 64 })?;
        sender.install_epoch(2, 1, &ExporterSecret::new([3u8; SECRET_BYTES]), Role::Initiator)?;
        let mtu = 1200;
        sender.set_path(2, mtu)?;

        let mut outbox = ConvoRaftOutbox::new(1 << 20);
        let mk_append = |index: u64, size: usize| {
            let entry = Entry { index, term: 1, data: vec![u8::try_from(index).unwrap_or(0); size], ..Default::default() };
            Message { msg_type: MessageType::MsgAppend, to: 2, from: 1, term: 1, index, entries: vec![entry], ..Default::default() }.encode_to_vec()
        };

        // Enqueue small appends A1, A2 (enter small_ordered), then large append A3 (enters data_lane).
        assert!(outbox.enqueue(2, "sess-fifo".into(), mk_append(1, 32), mtu, true));
        assert!(outbox.enqueue(2, "sess-fifo".into(), mk_append(2, 32), mtu, true));
        assert!(outbox.enqueue(2, "sess-fifo".into(), mk_append(3, 4096), mtu, true));

        let mut scratch = Vec::new();
        let d = outbox.drain_for_plane(2, &mut sender, mtu, &mut scratch);
        assert!(d.promoted_to_quic && d.queued == 0);

        let mut delivered = Vec::new();
        outbox.drain_raft_data_lane(2, true, &mut scratch, |frame| {
            if let Some((_, raw)) = decode_lane_convo_raft(frame)
                && let Ok(msg) = Message::decode(raw)
            {
                delivered.push(msg.index);
            }
            Ok(())
        });
        assert_eq!(delivered, vec![1, 2, 3], "promoted small appends must stay strictly FIFO before large QUIC append");
        Ok(())
    }

    #[test]
    fn outbox_coalesces_control_packs_100_sessions_and_isolates_slow_peer() -> anyhow::Result<()> {
        let mut sender = Plane::new(1, PlaneLimits { max_peers: 4, epochs_per_peer: 2, window_limit: 256 })?;
        let mut receiver = Plane::new(2, PlaneLimits { max_peers: 4, epochs_per_peer: 2, window_limit: 256 })?;
        let secret = ExporterSecret::new([7u8; SECRET_BYTES]);
        sender.install_epoch(2, 1, &secret, Role::Initiator)?;
        receiver.install_epoch(1, 1, &secret, Role::Acceptor)?;
        let mtu = 1200;
        sender.set_path(2, mtu)?;
        receiver.set_path(1, mtu)?;

        let mut outbox = ConvoRaftOutbox::new(1 << 20);
        // Enqueue 3 heartbeats for each of 120 sessions -> 240 coalesced, 120 unique delivered!
        for round in 1u64..=3 {
            for s in 0..120 {
                let m = Message {
                    msg_type: MessageType::MsgHeartbeat,
                    to: 2,
                    from: 1,
                    term: round,
                    commit: round,
                    ..Default::default()
                };
                assert!(outbox.enqueue(2, format!("s-{s:03}"), m.encode_to_vec(), mtu, true));
            }
        }
        assert_eq!(outbox.stats().coalesced, 240);

        let mut scratch = Vec::new();
        let mut datagrams = 0usize;
        let mut received_sessions = Vec::new();
        loop {
            let d = outbox.drain_for_plane(2, &mut sender, mtu, &mut scratch);
            if d.queued == 0 {
                break;
            }
            sender.flush(|peer, sealed| {
                assert_eq!(peer, 2);
                if let Ok(raw) = sealed {
                    datagrams += 1;
                    let mut copy = raw.to_vec();
                    if let Ok(opened) = receiver.open(&mut copy, &hyper_datagram::AdmitAll) {
                        for msg in opened.messages() {
                            if let Some((&DG_TAG_CONVO_RAFT, rest)) = msg.split_first()
                                && let Some((sess, wire)) = decode_dg_convo_raft(rest)
                                && let Ok(parsed) = Message::decode(wire)
                            {
                                // Must be latest coalesced round (term == 3)!
                                assert_eq!(parsed.term, 3);
                                received_sessions.push(sess.to_owned());
                            }
                        }
                    }
                }
            });
            if !d.datagram_full {
                break;
            }
        }
        assert_eq!(received_sessions.len(), 120);
        // 120 heartbeats packed into ~12 AES-256-GCM datagrams (far fewer than 120!)
        assert!(datagrams <= 20, "expected heavy packing across conversations, got {datagrams} datagrams");
        assert!(outbox.stats().packed_udp == 120);

        // Large append routes to QUIC LANE_RAFT_DATA; snapshot routes to LANE_SNAPSHOT_BULK.
        let big = Entry { data: vec![0xAB; 4096], ..Default::default() };
        let big_append = make_msg(MessageType::MsgAppend, vec![big], vec![]);
        assert!(outbox.enqueue(2, "big-s".into(), big_append, mtu, true));
        assert!(outbox.enqueue(2, "snap-s".into(), b"KRC1snapshotbytes".to_vec(), mtu, true));
        let mut data_seen = 0;
        let d = outbox.drain_raft_data_lane(2, true, &mut scratch, |_| {
            data_seen += 1;
            Ok(())
        });
        assert_eq!(d.sent, 1);
        assert_eq!(data_seen, 1);
        let mut snap_seen = 0;
        let s = outbox.drain_snapshot_lane(2, &mut scratch, |_| {
            snap_seen += 1;
            Ok(())
        });
        assert_eq!(s.sent, 1);
        assert_eq!(snap_seen, 1);
        Ok(())
    }
}
