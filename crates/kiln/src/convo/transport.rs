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

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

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
/// frames when a peer lacks `p2p-raft-control-v1` or a control frame exceeds `4800 B`.
pub const LANE_RAFT_DATA: LaneId = 2;
/// Persistent QUIC lane for chunked `KRC1` / `MsgSnapshot` transfers (lowest priority so bulk
/// snapshots never starve heartbeats, votes, or interactive session RPCs).
pub const LANE_SNAPSHOT_BULK: LaneId = 3;
/// Dedicated non-lossless rank-0 QUIC lane for per-conversation Raft control-plane frames
/// (`proto::feature::P2P_RAFT_CONTROL_V1`, `<= 4800 B`) so votes, heartbeats, and `ContextControl`
/// probes bypass bulk appends without sharing `LANE_CONTROL`'s 1-frame lossless `PlaneHello` queue.
pub const LANE_RAFT_CONTROL: LaneId = 4;
/// Total persistent unidirectional lanes opened per peer.
pub const LANES_PER_PEER: u32 = 5;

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
    /// `PlaneHello` and transport-level control handshakes (`LANE_CONTROL`, lossless).
    Control = 0,
    /// Dedicated non-lossless rank-0 Raft control-plane frames (`LANE_RAFT_CONTROL`, `<= 4800 B`).
    RaftControl = 1,
    /// Interactive direct P2P session RPCs (`HarnessSend` / `P2pSendReply`).
    SessionRpc = 2,
    /// Ordered per-conversation Raft log appends (and fallback control frames).
    RaftData = 3,
    /// Bulk conversation snapshot transfers (`KRC1` chunks and `MsgSnapshot`).
    SnapshotBulk = 4,
}

/// Wire message kinds carried on the `hyper-transport` endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum P2pKind {
    PlaneHello = 1,
    HarnessSend = 2,
    RaftData = 3,
    SnapshotBulk = 4,
    /// Capability-gated (`proto::feature::P2P_CAS_CHUNKS`) sub-framed FastCDC CAS chunk transfer
    /// carried on [`LANE_SNAPSHOT_BULK`] in `<= 2 MiB` slices (AD-2).
    CasChunk = 5,
    /// Capability-gated (`proto::feature::P2P_RAFT_CONTROL_V1`) Raft control-plane frame carried
    /// on [`LANE_RAFT_CONTROL`] at rank 0 (non-lossless, `<= 4800 B`).
    RaftControl = 6,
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
            P2pClass::Control | P2pClass::RaftControl => 0,
            P2pClass::SessionRpc => 1,
            P2pClass::RaftData => 2,
            P2pClass::SnapshotBulk => 3,
        }
    }

    fn class_of(kind: Self::Kind, _role: Self::Role) -> Option<Self::Class> {
        Some(match kind {
            P2pKind::PlaneHello => P2pClass::Control,
            P2pKind::RaftControl => P2pClass::RaftControl,
            P2pKind::HarnessSend => P2pClass::SessionRpc,
            P2pKind::RaftData => P2pClass::RaftData,
            P2pKind::SnapshotBulk | P2pKind::CasChunk => P2pClass::SnapshotBulk,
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
            // PlaneHello and RaftControl fit well inside 4× MIN_DATAGRAM (4800 B).
            P2pClass::Control | P2pClass::RaftControl => hyper_transport::MIN_DATAGRAM.saturating_mul(4),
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
            P2pKind::CasChunk => 5,
            P2pKind::RaftControl => 6,
        }
    }

    fn kind_of(code: u16) -> Option<Self::Kind> {
        match code {
            1 => Some(P2pKind::PlaneHello),
            2 => Some(P2pKind::HarnessSend),
            3 => Some(P2pKind::RaftData),
            4 => Some(P2pKind::SnapshotBulk),
            5 => Some(P2pKind::CasChunk),
            6 => Some(P2pKind::RaftControl),
            _ => None,
        }
    }

    fn lossless(class: Self::Class) -> bool {
        // Control and interactive session RPCs wait for budget; Raft replication and control
        // frames are retransmitted by Raft itself so one busy lane never head-of-line stalls other
        // groups or wedges `LANE_CONTROL`'s 1-frame `PlaneHello` queue.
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
    /// Peer speaks `proto::feature::P2P_CAS_CHUNKS` (`P2pKind::CasChunk` sub-framed FastCDC chunks).
    pub cas_chunks_v1: bool,
    /// Peer speaks `proto::feature::P2P_SWIM_DETECTOR_V1` (`hyper-swim::Detector` active probing & `SwimFrame::Extend`).
    pub swim_detector_v1: bool,
    /// Peer speaks `proto::feature::P2P_RAFT_CONTROL_V1` (dedicated non-lossless `LANE_RAFT_CONTROL = 4`).
    pub raft_control_v1: bool,
}

impl Default for PeerCaps {
    fn default() -> Self {
        Self {
            transport_v1: true,
            datagram_v1: true,
            redirect_v1: false,
            cas_chunks_v1: false,
            swim_detector_v1: false,
            raft_control_v1: false,
        }
    }
}

// ------------------------------------------------------------------ P2P CAS chunk sub-framing (AD-2)

/// Maximum data bytes per `CasChunkFrame::Slice`: 2 MiB, well below `reach/quic.rs`'s
/// `MAX_STREAM_PAYLOAD` (4 MiB) so an 8 MiB `cdc::MAX` chunk transfers in 4 bounded slices.
pub const CAS_SUBFRAME_MAX: usize = 2 << 20;
/// Maximum encoded wire bytes for any `CasChunkFrame` (2 MiB slice + generous postcard header room,
/// strictly below `reach/quic.rs`'s `MAX_STREAM_PAYLOAD` = 4 MiB).
pub const CAS_FRAME_WIRE_MAX: usize = (2 << 20) + (64 << 10);
/// Maximum sub-frame count for one FastCDC chunk (`cdc::MAX = 8 MiB` needs 4 × 2 MiB).
pub const CAS_CHUNK_MAX_PARTS: u16 = 16;
/// Maximum bounded retransmission rounds before falling back transparently to server `Blobs`.
pub const CAS_MAX_RETRANSMITS: u8 = 3;
/// Stall interval before requesting missing slices over lossy `P2pClass::SnapshotBulk`.
pub const CAS_STALL_RETRANSMIT: Duration = Duration::from_millis(600);
/// Overall transfer deadline before falling back to server `Blobs`.
pub const CAS_TRANSFER_TIMEOUT: Duration = Duration::from_secs(4);

/// Capability-gated (`P2P_CAS_CHUNKS`) wire frames carried on `LANE_SNAPSHOT_BULK` (`P2pKind::CasChunk`).
/// Postcard variant indices are strictly append-only (never renumber!).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CasChunkFrame {
    /// Legacy unscoped chunk request (index 0); receivers reject fail-closed with `NotFound` (P1 #4).
    Request {
        transfer_id: u64,
        digest: String,
        want_parts: Vec<u16>,
    },
    /// One `<= CAS_SUBFRAME_MAX` (2 MiB) slice of the chunk (index 1).
    Slice {
        transfer_id: u64,
        digest: String,
        part: u16,
        total_parts: u16,
        total_bytes: u32,
        data: Vec<u8>,
    },
    /// Peer does not hold (or refuses to serve) the requested chunk locally (index 2).
    NotFound {
        transfer_id: u64,
        digest: String,
    },
    /// Tenant-scoped chunk request carrying the leg's `(repo, scope)` and optional missing slice
    /// indices on retransmit (append-only index 3, P1 #4).
    ScopedRequest {
        transfer_id: u64,
        digest: String,
        repo: String,
        scope: String,
        want_parts: Vec<u16>,
    },
}

/// Encode a `CasChunkFrame` with postcard, enforcing the `CAS_FRAME_WIRE_MAX` bound (`< 4 MiB`).
pub fn encode_cas_chunk_frame(frame: &CasChunkFrame) -> anyhow::Result<Vec<u8>> {
    let encoded = postcard::to_allocvec(frame).map_err(|e| anyhow::anyhow!("encode CasChunkFrame: {e}"))?;
    anyhow::ensure!(
        encoded.len() <= CAS_FRAME_WIRE_MAX,
        "CasChunkFrame is {} bytes, exceeding limit {CAS_FRAME_WIRE_MAX}",
        encoded.len()
    );
    Ok(encoded)
}

/// Expected exact byte length of slice `part` given `(total_parts, total_bytes)`, or `None` if
/// the metadata violates the strict `CAS_SUBFRAME_MAX` partitioning (preventing 32 MiB memory
/// amplification attacks such as `total_bytes = 1, total_parts = 16`).
fn expected_cas_slice_len(part: u16, total_parts: u16, total_bytes: u32) -> Option<usize> {
    let total = usize::try_from(total_bytes).ok()?;
    if total == 0 || total > kiln_ci::store::cdc::MAX {
        return None;
    }
    let want_parts = u16::try_from(total.div_ceil(CAS_SUBFRAME_MAX)).ok()?;
    if want_parts == 0 || want_parts > CAS_CHUNK_MAX_PARTS || total_parts != want_parts || part >= total_parts {
        return None;
    }
    if part + 1 < total_parts {
        Some(CAS_SUBFRAME_MAX)
    } else {
        let prefix = usize::from(part).checked_mul(CAS_SUBFRAME_MAX)?;
        total.checked_sub(prefix).filter(|&n| n > 0 && n <= CAS_SUBFRAME_MAX)
    }
}

/// Decode a `CasChunkFrame` from postcard bytes, validating digest/part bounds and exact
/// partitioning (`total_parts == total_bytes.div_ceil(CAS_SUBFRAME_MAX)`).
pub fn decode_cas_chunk_frame(bytes: &[u8]) -> anyhow::Result<CasChunkFrame> {
    anyhow::ensure!(bytes.len() <= CAS_FRAME_WIRE_MAX, "CasChunkFrame exceeds {CAS_FRAME_WIRE_MAX} bytes");
    let frame: CasChunkFrame = postcard::from_bytes(bytes).map_err(|e| anyhow::anyhow!("decode CasChunkFrame: {e}"))?;
    match &frame {
        CasChunkFrame::Request { digest, want_parts, .. } => {
            anyhow::ensure!(is_hex_sha256(digest), "invalid chunk digest in request");
            anyhow::ensure!(want_parts.len() <= usize::from(CAS_CHUNK_MAX_PARTS), "too many requested parts");
        }
        CasChunkFrame::Slice { digest, part, total_parts, total_bytes, data, .. } => {
            anyhow::ensure!(is_hex_sha256(digest), "invalid chunk digest in slice");
            let want_len = expected_cas_slice_len(*part, *total_parts, *total_bytes)
                .ok_or_else(|| anyhow::anyhow!("invalid slice geometry {part}/{total_parts} for {total_bytes} bytes"))?;
            anyhow::ensure!(data.len() == want_len, "slice {part}/{total_parts} length {} != expected {want_len}", data.len());
        }
        CasChunkFrame::NotFound { digest, .. } => {
            anyhow::ensure!(is_hex_sha256(digest), "invalid chunk digest in not-found");
        }
        CasChunkFrame::ScopedRequest { digest, repo, scope, want_parts, .. } => {
            anyhow::ensure!(is_hex_sha256(digest), "invalid chunk digest in scoped request");
            anyhow::ensure!(!repo.is_empty() && repo.len() <= 512, "invalid repo in scoped request");
            anyhow::ensure!(!scope.is_empty() && scope.len() <= 512, "invalid scope in scoped request");
            anyhow::ensure!(want_parts.len() <= usize::from(CAS_CHUNK_MAX_PARTS), "too many requested parts");
        }
    }
    Ok(frame)
}

fn is_hex_sha256(d: &str) -> bool {
    d.len() == 64 && d.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Splits a FastCDC chunk (up to `cdc::MAX = 8 MiB`) into `<= CAS_SUBFRAME_MAX` (2 MiB) slices.
/// When `want_parts` is empty, returns all parts; otherwise returns only the requested missing parts.
pub fn split_cas_chunk(transfer_id: u64, digest: &str, data: &[u8], want_parts: &[u16]) -> anyhow::Result<Vec<CasChunkFrame>> {
    anyhow::ensure!(is_hex_sha256(digest), "invalid chunk digest");
    anyhow::ensure!(!data.is_empty() && data.len() <= kiln_ci::store::cdc::MAX, "chunk size {} out of bounds", data.len());
    let total_bytes = u32::try_from(data.len()).map_err(|_| anyhow::anyhow!("chunk length exceeds u32"))?;
    let pieces: Vec<&[u8]> = data.chunks(CAS_SUBFRAME_MAX).collect();
    let total_parts = u16::try_from(pieces.len()).map_err(|_| anyhow::anyhow!("too many chunk parts"))?;
    anyhow::ensure!(total_parts > 0 && total_parts <= CAS_CHUNK_MAX_PARTS, "part count {total_parts} exceeds {CAS_CHUNK_MAX_PARTS}");

    let mut out = Vec::new();
    if want_parts.is_empty() {
        for (idx, slice) in pieces.into_iter().enumerate() {
            let part = u16::try_from(idx).map_err(|_| anyhow::anyhow!("part index overflow"))?;
            out.push(CasChunkFrame::Slice {
                transfer_id,
                digest: digest.to_owned(),
                part,
                total_parts,
                total_bytes,
                data: slice.to_vec(),
            });
        }
    } else {
        let mut seen = Vec::new();
        for &part in want_parts {
            if part < total_parts && !seen.contains(&part) {
                seen.push(part);
                if let Some(slice) = pieces.get(usize::from(part)) {
                    out.push(CasChunkFrame::Slice {
                        transfer_id,
                        digest: digest.to_owned(),
                        part,
                        total_parts,
                        total_bytes,
                        data: slice.to_vec(),
                    });
                }
            }
        }
    }
    Ok(out)
}

/// Outcome of feeding a `CasChunkFrame` into [`CasChunkReassembler`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReassemblyStep {
    /// Frame was accepted and advanced reassembly; more slices are still needed.
    NeedMore,
    /// Frame was ignored (duplicate part, wrong transfer/digest, or unexpected request) — callers
    /// MUST NOT extend stall deadlines on `Ignored`.
    Ignored,
    Complete(Vec<u8>),
    Fallback(String),
}

/// Outcome of polling [`CasChunkReassembler`] for stalled-slice retransmission or timeout fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetransmitAction {
    Retry(CasChunkFrame),
    Fallback(String),
}

/// Bounded request/retransmit + SHA-256 reassembler for one P2P CAS chunk transfer over lossy
/// `P2pClass::SnapshotBulk`.
#[derive(Debug)]
pub struct CasChunkReassembler {
    transfer_id: u64,
    digest: String,
    repo: String,
    scope: String,
    expected_parts: Option<u16>,
    expected_bytes: Option<u32>,
    buffered_bytes: usize,
    parts: BTreeMap<u16, Vec<u8>>,
    retransmits: u8,
    max_retransmits: u8,
    started_at: Instant,
    last_activity: Instant,
    timeout: Duration,
}

impl CasChunkReassembler {
    pub fn new(transfer_id: u64, digest: String, repo: String, scope: String, now: Instant) -> Self {
        Self::with_limits(transfer_id, digest, repo, scope, now, CAS_MAX_RETRANSMITS, CAS_TRANSFER_TIMEOUT)
    }

    pub fn with_limits(
        transfer_id: u64,
        digest: String,
        repo: String,
        scope: String,
        now: Instant,
        max_retransmits: u8,
        timeout: Duration,
    ) -> Self {
        Self {
            transfer_id,
            digest,
            repo,
            scope,
            expected_parts: None,
            expected_bytes: None,
            buffered_bytes: 0,
            parts: BTreeMap::new(),
            retransmits: 0,
            max_retransmits,
            started_at: now,
            last_activity: now,
            timeout,
        }
    }

    pub fn initial_request(&self) -> CasChunkFrame {
        CasChunkFrame::ScopedRequest {
            transfer_id: self.transfer_id,
            digest: self.digest.clone(),
            repo: self.repo.clone(),
            scope: self.scope.clone(),
            want_parts: Vec::new(),
        }
    }

    pub fn missing_parts(&self) -> Vec<u16> {
        let Some(total) = self.expected_parts else { return Vec::new() };
        (0..total).filter(|p| !self.parts.contains_key(p)).collect()
    }

    pub fn on_frame(&mut self, frame: CasChunkFrame, now: Instant) -> ReassemblyStep {
        match frame {
            CasChunkFrame::NotFound { transfer_id, digest } if transfer_id == self.transfer_id && digest == self.digest => {
                ReassemblyStep::Fallback("peer does not hold chunk".into())
            }
            CasChunkFrame::Slice { transfer_id, digest, part, total_parts, total_bytes, data }
                if transfer_id == self.transfer_id && digest == self.digest =>
            {
                let Some(want_len) = expected_cas_slice_len(part, total_parts, total_bytes) else {
                    return ReassemblyStep::Fallback("malformed slice geometry".into());
                };
                if data.len() != want_len {
                    return ReassemblyStep::Fallback(format!("slice length {} != expected {want_len}", data.len()));
                }
                match (self.expected_parts, self.expected_bytes) {
                    (None, None) => {
                        self.expected_parts = Some(total_parts);
                        self.expected_bytes = Some(total_bytes);
                    }
                    (Some(ep), Some(eb)) if ep == total_parts && eb == total_bytes => {}
                    _ => return ReassemblyStep::Fallback("inconsistent slice metadata".into()),
                }
                if self.parts.contains_key(&part) {
                    return ReassemblyStep::Ignored;
                }
                let expected_len = usize::try_from(total_bytes).unwrap_or(usize::MAX);
                let next_buffered = self.buffered_bytes.saturating_add(data.len());
                if next_buffered > expected_len {
                    return ReassemblyStep::Fallback("cumulative slice bytes exceed declared total_bytes".into());
                }
                self.buffered_bytes = next_buffered;
                self.last_activity = now;
                self.parts.insert(part, data);
                if self.parts.len() == usize::from(total_parts) {
                    let mut out = Vec::with_capacity(expected_len.min(kiln_ci::store::cdc::MAX));
                    for idx in 0..total_parts {
                        let Some(slice) = self.parts.get(&idx) else {
                            return ReassemblyStep::Fallback("missing slice on completion".into());
                        };
                        out.extend_from_slice(slice);
                    }
                    if out.len() != expected_len {
                        return ReassemblyStep::Fallback(format!("reassembled {} bytes, expected {expected_len}", out.len()));
                    }
                    let got = crate::util::sha256_hex(&out);
                    if got != self.digest {
                        return ReassemblyStep::Fallback(format!("reassembled chunk hashes to {got}, expected {}", self.digest));
                    }
                    return ReassemblyStep::Complete(out);
                }
                ReassemblyStep::NeedMore
            }
            _ => ReassemblyStep::Ignored,
        }
    }

    pub fn poll_retransmit(&mut self, now: Instant, stall_after: Duration) -> Option<RetransmitAction> {
        if now.saturating_duration_since(self.started_at) >= self.timeout {
            return Some(RetransmitAction::Fallback("p2p chunk transfer timed out".into()));
        }
        if now.saturating_duration_since(self.last_activity) < stall_after {
            return None;
        }
        if self.retransmits >= self.max_retransmits {
            return Some(RetransmitAction::Fallback("p2p chunk retransmit budget exhausted".into()));
        }
        self.retransmits = self.retransmits.saturating_add(1);
        self.last_activity = now;
        Some(RetransmitAction::Retry(CasChunkFrame::ScopedRequest {
            transfer_id: self.transfer_id,
            digest: self.digest.clone(),
            repo: self.repo.clone(),
            scope: self.scope.clone(),
            want_parts: self.missing_parts(),
        }))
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

/// Exact QUIC lane frame bound for [`P2pClass::RaftControl`] (`4 × MIN_DATAGRAM = 4800 B`).
pub fn raft_control_frame_bound() -> usize {
    usize::try_from(P2pClasses::frame_bound(P2pClass::RaftControl)).unwrap_or(4800)
}

/// Encoded byte length of a persistent QUIC lane frame ([`encode_lane_convo_raft`]).
pub const fn lane_convo_frame_len(session_len: usize, raft_len: usize) -> usize {
    LANE_CONVO_HEADER_BYTES.saturating_add(session_len).saturating_add(raft_len)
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
    /// Dedicated FIFO queue for ordered Raft control frames (`ContextControl` when `!datagram_ready`
    /// and MTU/UnknownPeer-promoted control frames `<= frame_bound(RaftControl)`).
    control_ordered: VecDeque<QueuedRaft>,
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
            control_ordered: VecDeque::new(),
            small_ordered: VecDeque::new(),
            data_lane: VecDeque::new(),
            snapshot_lane: VecDeque::new(),
            data_sessions: HashMap::new(),
            bytes: 0,
        }
    }

    fn is_empty(&self) -> bool {
        self.control.is_empty()
            && self.control_ordered.is_empty()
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
    /// Raft control-plane messages sent on dedicated rank-0 QUIC `LANE_RAFT_CONTROL`.
    pub sent_quic_control: u64,
    /// Messages sent on QUIC `LANE_RAFT_DATA`.
    pub sent_quic_data: u64,
    /// Messages sent on QUIC `LANE_SNAPSHOT_BULK`.
    pub sent_quic_snapshot: u64,
    /// Messages refused because the peer's isolated byte budget was full.
    pub rejected_full: u64,
    /// Lossy outbound frames dropped cleanly on `TransportRefusal::Busy` (load shedding).
    pub shed_busy: u64,
    /// Unexpected `send_frame` errors on persistent QUIC lanes (excluding `LaneFull`/`NotConnected`/`Busy`).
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
    /// True when at least one message exceeded the peer's MTU and was promoted to a QUIC lane.
    pub promoted_to_quic: bool,
}

/// Outcome of draining a persistent QUIC lane (`LANE_RAFT_CONTROL`, `LANE_RAFT_DATA`, or `LANE_SNAPSHOT_BULK`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LaneDrain {
    pub sent: usize,
    /// Frames dropped cleanly on `TransportRefusal::Busy` (load shedding).
    pub shed: usize,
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
                if matches!(item.class, RaftMsgClass::ContextControl)
                    && lane_convo_frame_len(item.session.len(), item.bytes.len()) <= raft_control_frame_bound()
                {
                    box_.bytes = box_.bytes.saturating_add(item.footprint());
                    box_.control_ordered.push_back(item);
                } else {
                    box_.push_data_lane(item);
                }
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
    /// seamlessly to `LANE_RAFT_CONTROL` (for control frames `<= 4800 B`) or `LANE_RAFT_DATA`.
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
        let max_ctrl = raft_control_frame_bound();

        // 1. Coalesced control RPCs first (votes, heartbeats, transfers, append responses).
        while let Some(key) = box_.control_order.pop_front() {
            let Some(payload) = box_.control.remove(&key) else {
                continue;
            };
            let footprint = key.0.len().saturating_add(payload.len());
            if payload.len() > max_datagram_raft_payload(path_max_datagram, key.0.len())
                || !encode_dg_convo_raft(&key.0, &payload, scratch)
            {
                let item = QueuedRaft { session: key.0, bytes: payload, class: key.1 };
                if lane_convo_frame_len(item.session.len(), item.bytes.len()) <= max_ctrl {
                    box_.control_ordered.push_back(item);
                } else {
                    box_.bytes = box_.bytes.saturating_sub(footprint);
                    box_.push_data_lane(item);
                }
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
                Err(DatagramRefusal::TooLarge | DatagramRefusal::UnknownPeer) | Err(_) => {
                    // Path shrank or epoch not installed yet: promote fitting control frames to
                    // `control_ordered` (rank-0 `LANE_RAFT_CONTROL`), oversized to `data_lane`.
                    let item = QueuedRaft { session: key.0, bytes: payload, class: key.1 };
                    if lane_convo_frame_len(item.session.len(), item.bytes.len()) <= max_ctrl {
                        box_.control_ordered.push_back(item);
                    } else {
                        box_.bytes = box_.bytes.saturating_sub(footprint);
                        box_.push_data_lane(item);
                    }
                    outcome.promoted_to_quic = true;
                }
            }
        }

        // 2. Small ordered frames (small appends, context-bearing heartbeats, ReadIndex).
        // Collect promoted data/opaque items in FIFO order and prepend them to `data_lane` so
        // earlier `DataAppend` frames never invert behind later large appends already queued on QUIC!
        let mut promoted_front = Vec::new();
        while let Some(item) = box_.small_ordered.pop_front() {
            let footprint = item.footprint();
            let blocked_by_quic = matches!(item.class, RaftMsgClass::DataAppend)
                && box_.data_sessions.contains_key(&item.session);
            if blocked_by_quic
                || item.bytes.len() > max_datagram_raft_payload(path_max_datagram, item.session.len())
                || !encode_dg_convo_raft(&item.session, &item.bytes, scratch)
            {
                if matches!(item.class, RaftMsgClass::ContextControl)
                    && lane_convo_frame_len(item.session.len(), item.bytes.len()) <= max_ctrl
                {
                    box_.control_ordered.push_back(item);
                } else {
                    box_.bytes = box_.bytes.saturating_sub(footprint);
                    promoted_front.push(item);
                }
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
                    if matches!(item.class, RaftMsgClass::ContextControl)
                        && lane_convo_frame_len(item.session.len(), item.bytes.len()) <= max_ctrl
                    {
                        box_.control_ordered.push_back(item);
                    } else {
                        box_.bytes = box_.bytes.saturating_sub(footprint);
                        promoted_front.push(item);
                    }
                    outcome.promoted_to_quic = true;
                }
            }
        }
        for item in promoted_front.into_iter().rev() {
            box_.push_front_data_lane(item);
        }

        outcome
    }

    /// Drain Raft control-plane frames (`box_.control` then `box_.control_ordered`) for `peer`
    /// onto dedicated rank-0 non-lossless QUIC `LANE_RAFT_CONTROL` (`P2pKind::RaftControl`).
    ///
    /// Strictly gated on `raft_control_v1 == true` AND `encoded.len() <= frame_bound(RaftControl)`.
    /// Oversized frames (`> 4800 B`) are demoted cleanly to `data_lane` (`LANE_RAFT_DATA`), and
    /// peers with `!raft_control_v1` skip this lane completely so `drain_raft_data_lane` handles
    /// backward-compatible fallback on `LANE_RAFT_DATA`.
    pub fn drain_raft_control_lane<F>(
        &mut self,
        peer: PeerId,
        datagram_ready: bool,
        raft_control_v1: bool,
        scratch: &mut Vec<u8>,
        mut send: F,
    ) -> LaneDrain
    where
        F: FnMut(&[u8]) -> Result<(), TransportRefusal>,
    {
        let mut drain = LaneDrain::default();
        if !raft_control_v1 {
            return drain;
        }
        let Some(box_) = self.peers.get_mut(&peer) else {
            return drain;
        };
        let max_ctrl = raft_control_frame_bound();

        // If the UDP plane became unready after a fitting `ContextControl` entered `small_ordered`,
        // extract it into `control_ordered` while keeping `DataAppend`/`Opaque` strictly FIFO.
        if !datagram_ready && !box_.small_ordered.is_empty() {
            let mut kept = VecDeque::with_capacity(box_.small_ordered.len());
            while let Some(item) = box_.small_ordered.pop_front() {
                if matches!(item.class, RaftMsgClass::ContextControl)
                    && lane_convo_frame_len(item.session.len(), item.bytes.len()) <= max_ctrl
                {
                    box_.control_ordered.push_back(item);
                } else {
                    kept.push_back(item);
                }
            }
            box_.small_ordered = kept;
        }

        if !datagram_ready {
            while let Some(key) = box_.control_order.pop_front() {
                let Some(payload) = box_.control.remove(&key) else {
                    continue;
                };
                let footprint = key.0.len().saturating_add(payload.len());
                if !encode_lane_convo_raft(&key.0, &payload, scratch) {
                    box_.bytes = box_.bytes.saturating_sub(footprint);
                    continue;
                }
                if scratch.len() > max_ctrl {
                    box_.bytes = box_.bytes.saturating_sub(footprint);
                    box_.push_data_lane(QueuedRaft { session: key.0, bytes: payload, class: key.1 });
                    continue;
                }
                match send(scratch) {
                    Ok(()) => {
                        box_.bytes = box_.bytes.saturating_sub(footprint);
                        drain.sent = drain.sent.saturating_add(1);
                        self.stats.sent_quic_control = self.stats.sent_quic_control.saturating_add(1);
                    }
                    Err(TransportRefusal::LaneFull | TransportRefusal::NotConnected) => {
                        box_.control_order.push_front(key.clone());
                        box_.control.insert(key, payload);
                        drain.lane_full = true;
                        return drain;
                    }
                    Err(TransportRefusal::Busy) => {
                        // Rank-0 Raft control is never shed; retain without warning spam.
                        box_.control_order.push_front(key.clone());
                        box_.control.insert(key, payload);
                        return drain;
                    }
                    Err(err) => {
                        box_.bytes = box_.bytes.saturating_sub(footprint);
                        self.stats.send_errors = self.stats.send_errors.saturating_add(1);
                        tracing::warn!(peer, session = %key.0, ?err, bytes = scratch.len(), "direct QUIC LANE_RAFT_CONTROL send_frame failed");
                    }
                }
            }
        }

        while let Some(item) = box_.control_ordered.pop_front() {
            let footprint = item.footprint();
            if !encode_lane_convo_raft(&item.session, &item.bytes, scratch) {
                box_.bytes = box_.bytes.saturating_sub(footprint);
                continue;
            }
            if scratch.len() > max_ctrl {
                box_.bytes = box_.bytes.saturating_sub(footprint);
                box_.push_data_lane(item);
                continue;
            }
            match send(scratch) {
                Ok(()) => {
                    box_.bytes = box_.bytes.saturating_sub(footprint);
                    drain.sent = drain.sent.saturating_add(1);
                    self.stats.sent_quic_control = self.stats.sent_quic_control.saturating_add(1);
                }
                Err(TransportRefusal::LaneFull | TransportRefusal::NotConnected) => {
                    box_.control_ordered.push_front(item);
                    drain.lane_full = true;
                    return drain;
                }
                Err(TransportRefusal::Busy) => {
                    box_.control_ordered.push_front(item);
                    return drain;
                }
                Err(err) => {
                    box_.bytes = box_.bytes.saturating_sub(footprint);
                    self.stats.send_errors = self.stats.send_errors.saturating_add(1);
                    tracing::warn!(peer, session = %item.session, ?err, bytes = scratch.len(), "direct QUIC LANE_RAFT_CONTROL ordered send_frame failed");
                }
            }
        }

        drain
    }

    /// Drain frames for `peer` onto QUIC `LANE_RAFT_DATA`.
    ///
    /// When `raft_control_v1 == false`, fallback control frames (`box_.control` when `!datagram_ready`
    /// and `box_.control_ordered`) also drain seamlessly here (`is_control_fallback == true`).
    /// `TransportRefusal::Busy` drops shed bulk appends cleanly without warning spam while keeping
    /// control fallback frames protected.
    pub fn drain_raft_data_lane<F>(
        &mut self,
        peer: PeerId,
        datagram_ready: bool,
        raft_control_v1: bool,
        scratch: &mut Vec<u8>,
        mut send: F,
    ) -> LaneDrain
    where
        F: FnMut(&[u8], bool) -> Result<(), TransportRefusal>,
    {
        let mut drain = LaneDrain::default();
        let Some(box_) = self.peers.get_mut(&peer) else {
            return drain;
        };

        if !raft_control_v1 {
            if !datagram_ready {
                while let Some(key) = box_.control_order.pop_front() {
                    let Some(payload) = box_.control.remove(&key) else {
                        continue;
                    };
                    let footprint = key.0.len().saturating_add(payload.len());
                    if !encode_lane_convo_raft(&key.0, &payload, scratch) {
                        box_.bytes = box_.bytes.saturating_sub(footprint);
                        continue;
                    }
                    match send(scratch, true) {
                        Ok(()) => {
                            box_.bytes = box_.bytes.saturating_sub(footprint);
                            drain.sent = drain.sent.saturating_add(1);
                            self.stats.sent_quic_data = self.stats.sent_quic_data.saturating_add(1);
                        }
                        Err(TransportRefusal::LaneFull | TransportRefusal::NotConnected) => {
                            box_.control_order.push_front(key.clone());
                            box_.control.insert(key, payload);
                            drain.lane_full = true;
                            return drain;
                        }
                        Err(TransportRefusal::Busy) => {
                            box_.control_order.push_front(key.clone());
                            box_.control.insert(key, payload);
                            return drain;
                        }
                        Err(err) => {
                            box_.bytes = box_.bytes.saturating_sub(footprint);
                            self.stats.send_errors = self.stats.send_errors.saturating_add(1);
                            tracing::warn!(peer, session = %key.0, ?err, bytes = scratch.len(), "direct QUIC control fallback send_frame failed");
                        }
                    }
                }
            }
            while let Some(item) = box_.control_ordered.pop_front() {
                let footprint = item.footprint();
                if !encode_lane_convo_raft(&item.session, &item.bytes, scratch) {
                    box_.bytes = box_.bytes.saturating_sub(footprint);
                    continue;
                }
                match send(scratch, true) {
                    Ok(()) => {
                        box_.bytes = box_.bytes.saturating_sub(footprint);
                        drain.sent = drain.sent.saturating_add(1);
                        self.stats.sent_quic_data = self.stats.sent_quic_data.saturating_add(1);
                    }
                    Err(TransportRefusal::LaneFull | TransportRefusal::NotConnected) => {
                        box_.control_ordered.push_front(item);
                        drain.lane_full = true;
                        return drain;
                    }
                    Err(TransportRefusal::Busy) => {
                        box_.control_ordered.push_front(item);
                        return drain;
                    }
                    Err(err) => {
                        box_.bytes = box_.bytes.saturating_sub(footprint);
                        self.stats.send_errors = self.stats.send_errors.saturating_add(1);
                        tracing::warn!(peer, session = %item.session, ?err, bytes = scratch.len(), "direct QUIC ordered control fallback send_frame failed");
                    }
                }
            }
        }

        if !datagram_ready {
            while let Some(item) = box_.small_ordered.pop_front() {
                let footprint = item.footprint();
                if !encode_lane_convo_raft(&item.session, &item.bytes, scratch) {
                    box_.bytes = box_.bytes.saturating_sub(footprint);
                    continue;
                }
                let is_control = matches!(item.class, RaftMsgClass::ContextControl);
                match send(scratch, is_control) {
                    Ok(()) => {
                        box_.bytes = box_.bytes.saturating_sub(footprint);
                        drain.sent = drain.sent.saturating_add(1);
                        self.stats.sent_quic_data = self.stats.sent_quic_data.saturating_add(1);
                    }
                    Err(TransportRefusal::LaneFull | TransportRefusal::NotConnected) => {
                        box_.small_ordered.push_front(item);
                        drain.lane_full = true;
                        return drain;
                    }
                    Err(TransportRefusal::Busy) => {
                        if is_control {
                            box_.small_ordered.push_front(item);
                            return drain;
                        }
                        box_.bytes = box_.bytes.saturating_sub(footprint);
                        drain.shed = drain.shed.saturating_add(1);
                        self.stats.shed_busy = self.stats.shed_busy.saturating_add(1);
                    }
                    Err(err) => {
                        box_.bytes = box_.bytes.saturating_sub(footprint);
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
            let is_control = item.class.is_coalescable() || matches!(item.class, RaftMsgClass::ContextControl);
            match send(scratch, is_control) {
                Ok(()) => {
                    drain.sent = drain.sent.saturating_add(1);
                    self.stats.sent_quic_data = self.stats.sent_quic_data.saturating_add(1);
                }
                Err(TransportRefusal::LaneFull | TransportRefusal::NotConnected) => {
                    box_.push_front_data_lane(item);
                    drain.lane_full = true;
                    return drain;
                }
                Err(TransportRefusal::Busy) => {
                    if is_control {
                        box_.push_front_data_lane(item);
                        return drain;
                    }
                    // Lossy RaftData frame shed cleanly under Stage-2 overload; Raft retransmits.
                    drain.shed = drain.shed.saturating_add(1);
                    self.stats.shed_busy = self.stats.shed_busy.saturating_add(1);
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
    /// `TransportRefusal::Busy` drops shed frames cleanly without warning spam.
    pub fn drain_snapshot_lane<F>(&mut self, peer: PeerId, scratch: &mut Vec<u8>, mut send: F) -> LaneDrain
    where
        F: FnMut(&[u8]) -> Result<(), TransportRefusal>,
    {
        let mut drain = LaneDrain::default();
        let Some(box_) = self.peers.get_mut(&peer) else {
            return drain;
        };
        while let Some(item) = box_.snapshot_lane.pop_front() {
            let footprint = item.footprint();
            if !encode_lane_convo_raft(&item.session, &item.bytes, scratch) {
                box_.bytes = box_.bytes.saturating_sub(footprint);
                continue;
            }
            match send(scratch) {
                Ok(()) => {
                    box_.bytes = box_.bytes.saturating_sub(footprint);
                    drain.sent = drain.sent.saturating_add(1);
                    self.stats.sent_quic_snapshot = self.stats.sent_quic_snapshot.saturating_add(1);
                }
                Err(TransportRefusal::LaneFull | TransportRefusal::NotConnected) => {
                    box_.snapshot_lane.push_front(item);
                    drain.lane_full = true;
                    return drain;
                }
                Err(TransportRefusal::Busy) => {
                    // Lossy SnapshotBulk frame shed cleanly under Stage-1/2 overload.
                    box_.bytes = box_.bytes.saturating_sub(footprint);
                    drain.shed = drain.shed.saturating_add(1);
                    self.stats.shed_busy = self.stats.shed_busy.saturating_add(1);
                }
                Err(err) => {
                    box_.bytes = box_.bytes.saturating_sub(footprint);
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
        outbox.drain_raft_data_lane(2, true, false, &mut scratch, |frame, _| {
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
        let d = outbox.drain_raft_data_lane(2, true, false, &mut scratch, |_, _| {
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

    /// AD-2: Sub-framed (`<= 2 MiB`) transfer + reassembly + drop/retransmit recovery for an 8 MiB
    /// FastCDC chunk (`cdc::MAX`) under `P2P_CAS_CHUNKS`, plus bounded fallback on timeout/corruption.
    #[test]
    fn ad2_p2p_cas_chunk_subframes_8mib_reassembles_and_recovers_dropped_slices() -> anyhow::Result<()> {
        // Capability gates default off so legacy peers never receive unknown frames or lanes.
        assert!(!PeerCaps::default().cas_chunks_v1);
        assert!(!PeerCaps::default().swim_detector_v1);
        assert!(!PeerCaps::default().raft_control_v1);
        assert_eq!(P2pClasses::kind_of(P2pClasses::kind_code(P2pKind::CasChunk)), Some(P2pKind::CasChunk));
        assert_eq!(P2pClasses::class_of(P2pKind::CasChunk, PeerRole::Initiator), Some(P2pClass::SnapshotBulk));

        // Full 8 MiB FastCDC max chunk (`cdc::MAX = 8 << 20`).
        let payload = kiln_seams::blobs::noise(kiln_ci::store::cdc::MAX, 42);
        let digest = crate::util::sha256_hex(&payload);
        let t0 = Instant::now();
        let mut rx = CasChunkReassembler::new(77, digest.clone(), "repo-a".into(), "refs/heads/main".into(), t0);
        let req = rx.initial_request();
        let req_wire = encode_cas_chunk_frame(&req)?;
        assert!(req_wire.len() < crate::reach::wire::MAX_MESSAGE);
        assert_eq!(req_wire.first(), Some(&3u8), "ScopedRequest must occupy append-only postcard index 3");
        assert_eq!(decode_cas_chunk_frame(&req_wire)?, req);
        // Empty repo or scope MUST be rejected on decode.
        let empty_repo = encode_cas_chunk_frame(&CasChunkFrame::ScopedRequest {
            transfer_id: 1,
            digest: digest.clone(),
            repo: String::new(),
            scope: "repo".into(),
            want_parts: Vec::new(),
        })?;
        assert!(decode_cas_chunk_frame(&empty_repo).is_err());

        // Sender splits 8 MiB into 4 slices of <= 2 MiB each, every encoded frame strictly < 4 MiB.
        let slices = split_cas_chunk(77, &digest, &payload, &[])?;
        assert_eq!(slices.len(), 4, "8 MiB chunk must split into 4 x 2 MiB slices");
        let mut wire_slices = Vec::new();
        for f in &slices {
            let encoded = encode_cas_chunk_frame(f)?;
            assert!(encoded.len() <= CAS_FRAME_WIRE_MAX);
            assert!(encoded.len() < crate::reach::wire::MAX_MESSAGE, "each sub-frame strictly under MAX_STREAM_PAYLOAD (4 MiB)");
            wire_slices.push(encoded);
        }

        // Simulate lossy `SnapshotBulk`: deliver parts 0 and 2, drop parts 1 and 3!
        for idx in [0usize, 2] {
            let raw = wire_slices.get(idx).ok_or_else(|| anyhow::anyhow!("missing wire slice {idx}"))?;
            let decoded = decode_cas_chunk_frame(raw)?;
            assert_eq!(rx.on_frame(decoded, t0 + Duration::from_millis(50)), ReassemblyStep::NeedMore);
        }
        assert_eq!(rx.missing_parts(), vec![1, 3]);

        // Advance past stall interval: reassembler requests ONLY missing parts [1, 3] with repo/scope.
        let retry = rx.poll_retransmit(t0 + Duration::from_millis(700), CAS_STALL_RETRANSMIT);
        let Some(RetransmitAction::Retry(CasChunkFrame::ScopedRequest { transfer_id: 77, digest: d, repo, scope, want_parts })) = retry else {
            anyhow::bail!("expected targeted ScopedRequest retransmit, got {retry:?}");
        };
        assert_eq!((d, repo, scope), (digest.clone(), "repo-a".to_owned(), "refs/heads/main".to_owned()));
        assert_eq!(want_parts, vec![1, 3]);

        // Sender retransmits ONLY parts 1 and 3.
        let resent = split_cas_chunk(77, &digest, &payload, &want_parts)?;
        assert_eq!(resent.len(), 2);
        let mut completed = None;
        for f in resent {
            let wire = encode_cas_chunk_frame(&f)?;
            let decoded = decode_cas_chunk_frame(&wire)?;
            match rx.on_frame(decoded, t0 + Duration::from_millis(750)) {
                ReassemblyStep::NeedMore | ReassemblyStep::Ignored => {}
                ReassemblyStep::Complete(bytes) => completed = Some(bytes),
                ReassemblyStep::Fallback(why) => anyhow::bail!("unexpected fallback: {why}"),
            }
        }
        assert_eq!(completed.as_deref(), Some(payload.as_slice()), "8 MiB chunk reassembled byte-for-byte");

        // Exhausting retransmit budget or hitting transfer deadline triggers transparent fallback to server Blobs.
        let mut stalled = CasChunkReassembler::with_limits(88, digest.clone(), "repo-a".into(), "repo".into(), t0, 2, Duration::from_secs(3));
        assert!(matches!(stalled.poll_retransmit(t0 + Duration::from_millis(700), CAS_STALL_RETRANSMIT), Some(RetransmitAction::Retry(_))));
        assert!(matches!(stalled.poll_retransmit(t0 + Duration::from_millis(1400), CAS_STALL_RETRANSMIT), Some(RetransmitAction::Retry(_))));
        assert!(matches!(stalled.poll_retransmit(t0 + Duration::from_millis(2100), CAS_STALL_RETRANSMIT), Some(RetransmitAction::Fallback(_))));

        // Corrupted payload triggers immediate fallback on SHA-256 verification.
        let mut corrupt_rx = CasChunkReassembler::new(99, digest.clone(), "repo-a".into(), "repo".into(), t0);
        let mut bad_payload = vec![0xAAu8; 4096];
        let mut bad_slices = split_cas_chunk(99, &digest, &bad_payload, &[])?;
        bad_payload.clear();
        let bad = bad_slices.pop().ok_or_else(|| anyhow::anyhow!("expected 1 slice"))?;
        assert!(matches!(corrupt_rx.on_frame(bad, t0), ReassemblyStep::Fallback(_)));
        Ok(())
    }

    /// AD-2 Blocker #5: Rejects 32 MiB amplification (`total_bytes = 1, total_parts = 16`),
    /// mismatched slice lengths, and ignores duplicate/foreign-transfer frames without resetting
    /// stall deadlines.
    #[test]
    fn ad2_p2p_cas_chunk_rejects_amplification_and_duplicate_deadline_resets() -> anyhow::Result<()> {
        let digest = crate::util::sha256_hex(b"target");
        let amp = CasChunkFrame::Slice {
            transfer_id: 5,
            digest: digest.clone(),
            part: 0,
            total_parts: 16,
            total_bytes: 1,
            data: vec![0x55u8; CAS_SUBFRAME_MAX],
        };
        let wire = encode_cas_chunk_frame(&amp)?;
        assert!(decode_cas_chunk_frame(&wire).is_err(), "decoder must reject total_parts != ceil(total_bytes / 2MiB)");

        let t0 = Instant::now();
        let mut rx = CasChunkReassembler::new(5, digest.clone(), "repo-a".into(), "repo".into(), t0);
        assert!(matches!(rx.on_frame(amp, t0), ReassemblyStep::Fallback(_)), "reassembler must reject amplification");

        // Duplicate slice or mismatched transfer_id returns Ignored (never NeedMore).
        let payload = kiln_seams::blobs::noise(CAS_SUBFRAME_MAX + 512, 9);
        let d2 = crate::util::sha256_hex(&payload);
        let slices = split_cas_chunk(6, &d2, &payload, &[])?;
        let mut rx2 = CasChunkReassembler::new(6, d2, "repo-a".into(), "repo".into(), t0);
        let s0 = slices.first().cloned().ok_or_else(|| anyhow::anyhow!("missing slice 0"))?;
        assert_eq!(rx2.on_frame(s0.clone(), t0 + Duration::from_millis(10)), ReassemblyStep::NeedMore);
        assert_eq!(rx2.on_frame(s0, t0 + Duration::from_millis(20)), ReassemblyStep::Ignored, "duplicate slice must return Ignored");
        assert_eq!(
            rx2.on_frame(CasChunkFrame::NotFound { transfer_id: 999, digest: digest.clone() }, t0 + Duration::from_millis(30)),
            ReassemblyStep::Ignored,
            "foreign transfer_id must return Ignored"
        );
        Ok(())
    }

    /// K2 deliverable 2 & 5(b): `LANE_RAFT_CONTROL = 4`, `LANES_PER_PEER = 5`, `P2pClass::RaftControl`
    /// is rank 0, non-lossless (full `LANE_WINDOW`), with 4800 B frame bound (`MIN_DATAGRAM * 4`),
    /// and `P2pKind::RaftControl = 6` round-trips cleanly while `P2pClasses::RANKS` stays 4.
    #[test]
    fn k2_p2p_classes_raft_control_rank0_non_lossless_and_bound() {
        use hyper_transport::Classes as _;

        assert_eq!(LANE_RAFT_CONTROL, 4);
        assert_eq!(LANES_PER_PEER, 5);
        assert_eq!(P2pClasses::RANKS, 4);

        assert_eq!(P2pClasses::rank(P2pClass::Control), 0);
        assert_eq!(P2pClasses::rank(P2pClass::RaftControl), 0);
        assert_eq!(P2pClasses::rank(P2pClass::SessionRpc), 1);
        assert_eq!(P2pClasses::rank(P2pClass::RaftData), 2);
        assert_eq!(P2pClasses::rank(P2pClass::SnapshotBulk), 3);

        assert!(P2pClasses::lossless(P2pClass::Control));
        assert!(!P2pClasses::lossless(P2pClass::RaftControl));
        assert_eq!(P2pClasses::frame_bound(P2pClass::RaftControl), 4800);
        assert_eq!(raft_control_frame_bound(), 4800);

        assert_eq!(P2pClasses::kind_code(P2pKind::RaftControl), 6);
        assert_eq!(P2pClasses::kind_of(6), Some(P2pKind::RaftControl));
        assert_eq!(
            P2pClasses::class_of(P2pKind::RaftControl, PeerRole::Initiator),
            Some(P2pClass::RaftControl)
        );
        assert_eq!(
            P2pClasses::class_of(P2pKind::RaftControl, PeerRole::Acceptor),
            Some(P2pClass::RaftControl)
        );
    }

    /// K2 deliverable 2 & 5(b): `drain_raft_control_lane` delivers `box_.control` and
    /// `ContextControl` (including MTU/UnknownPeer-promoted control frames <= 4800 B) over
    /// `LANE_RAFT_CONTROL`, while NEVER routing `DataAppend` or `Opaque` off `LANE_RAFT_DATA`.
    #[test]
    fn k2_raft_control_lane_delivers_control_and_keeps_data_and_opaque_on_data_lane() -> anyhow::Result<()> {
        let mut outbox = ConvoRaftOutbox::new(1 << 20);
        let peer: PeerId = 42;
        let hb = make_msg(MessageType::MsgHeartbeat, vec![], vec![]);
        let ctx_ctrl = make_msg(MessageType::MsgHeartbeat, vec![], b"KPV1-witness-nonce".to_vec());
        let append = make_msg(
            MessageType::MsgAppend,
            vec![Entry { data: vec![0x11; 64], ..Default::default() }],
            vec![],
        );
        let opaque = vec![0xDE, 0xAD, 0xBE, 0xEF];

        // When !datagram_ready: Heartbeat -> box_.control, ContextControl -> control_ordered,
        // DataAppend & Opaque -> data_lane.
        assert!(outbox.enqueue(peer, "s1".into(), hb.clone(), 1200, false));
        assert!(outbox.enqueue(peer, "s1".into(), ctx_ctrl.clone(), 1200, false));
        assert!(outbox.enqueue(peer, "s1".into(), append.clone(), 1200, false));
        assert!(outbox.enqueue(peer, "s1".into(), opaque.clone(), 1200, false));

        let mut scratch = Vec::new();
        let mut ctrl_frames = Vec::new();
        let ctrl_drain = outbox.drain_raft_control_lane(peer, false, true, &mut scratch, |frame| {
            let (s, payload) = decode_lane_convo_raft(frame).ok_or(TransportRefusal::Kind)?;
            ctrl_frames.push((s.to_owned(), payload.to_vec()));
            Ok(())
        });
        assert_eq!(ctrl_drain.sent, 2);
        assert_eq!(ctrl_frames, vec![("s1".into(), hb), ("s1".into(), ctx_ctrl)]);
        assert_eq!(outbox.stats().sent_quic_control, 2);

        // DataAppend and Opaque stayed strictly on LANE_RAFT_DATA.
        let mut data_frames = Vec::new();
        let data_drain = outbox.drain_raft_data_lane(peer, false, true, &mut scratch, |frame, is_ctrl| {
            assert!(!is_ctrl, "DataAppend/Opaque must not be flagged as control fallback");
            let (s, payload) = decode_lane_convo_raft(frame).ok_or(TransportRefusal::Kind)?;
            data_frames.push((s.to_owned(), payload.to_vec()));
            Ok(())
        });
        assert_eq!(data_drain.sent, 2);
        assert_eq!(data_frames, vec![("s1".into(), append), ("s1".into(), opaque)]);

        // MTU-promoted control frame (2000 B context <= 4800 B) from drain_for_plane lands in
        // control_ordered and drains over LANE_RAFT_CONTROL.
        let medium_ctx = make_msg(MessageType::MsgHeartbeat, vec![], vec![0x77; 2000]);
        assert!(outbox.enqueue(peer, "s2".into(), medium_ctx.clone(), 1200, true));
        let mut plane = Plane::new(
            1,
            PlaneLimits { max_peers: 4, epochs_per_peer: 2, window_limit: 64 },
        )?;
        let dg = outbox.drain_for_plane(peer, &mut plane, 1200, &mut scratch);
        assert_eq!(dg.queued, 0);
        assert!(outbox.has_pending(peer));
        ctrl_frames.clear();
        let ctrl_drain2 = outbox.drain_raft_control_lane(peer, true, true, &mut scratch, |frame| {
            let (s, payload) = decode_lane_convo_raft(frame).ok_or(TransportRefusal::Kind)?;
            ctrl_frames.push((s.to_owned(), payload.to_vec()));
            Ok(())
        });
        assert_eq!(ctrl_drain2.sent, 1);
        assert_eq!(ctrl_frames, vec![("s2".into(), medium_ctx)]);
        assert!(!outbox.has_pending(peer));
        Ok(())
    }

    /// K2 deliverable 2 & 5(b): legacy peers (`!raft_control_v1`) and oversized control frames
    /// (`> 4800 B`) fall back cleanly to `LANE_RAFT_DATA` with `is_control_fallback == true`,
    /// and Stage 1 / Stage 2 `TransportRefusal::Busy` shedding drops bulk frames cleanly while
    /// keeping control frames protected with zero `send_errors`.
    #[test]
    fn k2_raft_control_fallback_and_shedding_busy_handling() {
        let mut outbox = ConvoRaftOutbox::new(1 << 20);
        let peer: PeerId = 77;
        let hb = make_msg(MessageType::MsgHeartbeat, vec![], vec![]);
        let ctx_small = make_msg(MessageType::MsgHeartbeat, vec![], b"KPV1-ok".to_vec());
        let ctx_oversized = make_msg(MessageType::MsgHeartbeat, vec![], vec![0xAB; 5000]);
        let append = make_msg(
            MessageType::MsgAppend,
            vec![
                Entry { data: vec![0x22; 64], ..Default::default() },
                Entry { data: vec![0x23; 64], ..Default::default() },
            ],
            vec![],
        );
        let snap = b"KRC1-bulk-snapshot".to_vec();

        // 1. Legacy peer (`raft_control_v1 == false`): drain_raft_control_lane is a no-op and
        //    control frames drain on LANE_RAFT_DATA with is_control == true even under Stage-2 Busy.
        assert!(outbox.enqueue(peer, "legacy".into(), hb.clone(), 1200, false));
        assert!(outbox.enqueue(peer, "legacy".into(), ctx_small.clone(), 1200, false));
        assert!(outbox.enqueue(peer, "legacy".into(), append.clone(), 1200, false));
        assert!(outbox.enqueue(peer, "legacy".into(), snap.clone(), 1200, false));

        let mut scratch = Vec::new();
        let ctrl_noop = outbox.drain_raft_control_lane(peer, false, false, &mut scratch, |_| Ok(()));
        assert_eq!(ctrl_noop.sent, 0);

        let mut delivered_ctrl = 0usize;
        let data_drain = outbox.drain_raft_data_lane(peer, false, false, &mut scratch, |_frame, is_ctrl| {
            if is_ctrl {
                delivered_ctrl += 1;
                Ok(())
            } else {
                // Stage-2 sheds bulk RaftData via TransportRefusal::Busy.
                Err(TransportRefusal::Busy)
            }
        });
        assert_eq!(delivered_ctrl, 2, "legacy control fallback frames must survive Stage-2 shedding");
        assert_eq!(data_drain.sent, 2);
        assert_eq!(data_drain.shed, 1, "bulk DataAppend shed cleanly on Busy");

        let snap_drain = outbox.drain_snapshot_lane(peer, &mut scratch, |_| Err(TransportRefusal::Busy));
        assert_eq!(snap_drain.shed, 1, "SnapshotBulk shed cleanly on Busy");
        assert_eq!(outbox.stats().send_errors, 0, "shed Busy must never count as send_errors");
        assert_eq!(outbox.stats().shed_busy, 2);
        assert!(!outbox.has_pending(peer));

        // 2. Oversized control frame (> 4800 B) for a raft_control_v1 peer demotes cleanly to
        //    LANE_RAFT_DATA with is_control == true (protected from Stage-2 shedding).
        assert!(outbox.enqueue(peer, "big-ctx".into(), ctx_oversized.clone(), 1200, false));
        let ctrl_over = outbox.drain_raft_control_lane(peer, false, true, &mut scratch, |_| Ok(()));
        assert_eq!(ctrl_over.sent, 0, "oversized >4800B control frame must not go on LANE_RAFT_CONTROL");
        let mut saw_oversized_ctrl = false;
        let data_over = outbox.drain_raft_data_lane(peer, false, true, &mut scratch, |frame, is_ctrl| {
            let (s, payload) = decode_lane_convo_raft(frame).ok_or(TransportRefusal::Kind)?;
            if s == "big-ctx" {
                assert!(is_ctrl, "demoted oversized control frame stays protected from Stage-2 shedding");
                assert_eq!(payload, ctx_oversized.as_slice());
                saw_oversized_ctrl = true;
            }
            Ok(())
        });
        assert_eq!(data_over.sent, 1);
        assert!(saw_oversized_ctrl);
        assert!(!outbox.has_pending(peer));
    }
}
