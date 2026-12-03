//! Dual-plane direct peer-to-peer transport over `hyper-transport` (`hyper-rt-transport::Driver`,
//! prioritized persistent QUIC lanes & bidirectional `ExchangeId` RPCs) and `hyper-datagram`
//! (`PlaneSocket`, dedicated 41B-overhead AES-256-GCM UDP control plane keyed via TLS 1.3 exporter).
//!
//! Architecture:
//! - **UDP Control Plane (`hyper-datagram::Plane` + `PlaneSocket`)**: Dedicated batched UDP socket
//!   (RFC 9221 §5 separation from QUIC bulk CWND), keyed via `Endpoint::export_keying_material`
//!   (`EXPORTER_LABEL`) after `PlaneHello` binds the peer's UDP port & shared monotonic epoch to
//!   the live TLS 1.3 handshake. Packs `hyper-liveness` heartbeats, `hyper-swim` peer-address
//!   gossip hints, and per-conversation Raft control/small-append messages across all conversations
//!   into ONE AES-256-GCM UDP datagram per peer per flush.
//! - **QUIC Data & RPC Plane (`hyper-transport::Endpoint` + `Driver`)**:
//!   - `LANE_CONTROL` (`P2pClass::Control`): `PlaneHello` key/epoch/port binding.
//!   - Bidirectional `ExchangeId` (`P2pClass::SessionRpc`): `HarnessSend` / `P2pSendReply`.
//!   - `LANE_RAFT_DATA` (`P2pClass::RaftData`): ordered multi-KiB conversation Raft appends (and
//!     seamless fallback for control frames while a peer's UDP plane is unkeyed or lacks
//!     `p2p-datagram-v1`), driven by `Event::LaneRoom` backpressure.
//!   - `LANE_SNAPSHOT_BULK` (`P2pClass::SnapshotBulk`): lowest-priority `KRC1` / `MsgSnapshot`
//!     transfers so bulk snapshots never starve elections, heartbeats, or interactive RPCs.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::{Future as _, poll_fn};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::Poll;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use futures::channel::oneshot;
use hyper_datagram::{
    CONFIDENTIALITY_LIMIT, DEFAULT_WIDTH, EXPORTER_LABEL, ExporterSecret, Fence,
    Plane as DatagramPlane, PlaneLimits, Refusal as DatagramRefusal, SECRET_BYTES,
    UNMEASURED_DATAGRAM_BYTES,
};
use hyper_quic::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use hyper_quic::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use hyper_quic::rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use hyper_quic::rustls::{self, DigitallySignedStruct, DistinguishedName, SignatureScheme};
use hyper_rt::futures::sleep;
use hyper_rt::runtime::LocalRuntime;
use hyper_rt::udp::Io;
use hyper_rt_transport::{Driver, PlaneSocket, shard_instant};
use hyper_timing::{
    BreakerRefusal, BreakerState, CircuitBreaker, CircuitBreakerConfig, FailSlowGrade,
    FailSlowGrader,
};
use hyper_transport::tls::Tls;
use hyper_transport::{
    Acknowledgement, AdmissionLimits, AskQueue, Authenticated, Classes as _,
    Config as TransportConfig, Directory, Endpoint, Event as TransportEvent, ExchangeId, Fixed,
    Limits, LoadShedder, PeerId, Progress, RECEIVE_CHUNK, Refusal as TransportRefusal,
    ShedDecision, StreamCredit, congestion,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use super::e2e::{self, Identity};
use super::wire::{self, P2pSendReply};
use crate::convo::raft::node_id;
use crate::convo::transport::{
    CAS_STALL_RETRANSMIT, CasChunkFrame, CasChunkReassembler, ConvoRaftOutbox, DG_TAG_CONVO_RAFT,
    DG_TAG_LIVENESS, DG_TAG_SWIM, LANE_CONTROL, LANE_CONVO_HEADER_BYTES, LANE_RAFT_CONTROL,
    LANE_RAFT_DATA, LANE_SNAPSHOT_BULK, LANES_PER_PEER, P2P_TRANSPORT_ALPN, P2pClass, P2pClasses,
    P2pKind, PLANE_BIND_LABEL, PeerCaps, PeerRole, PlaneHello, ReassemblyStep, RetransmitAction,
    datagram_role_for, decode_cas_chunk_frame, decode_dg_convo_raft, decode_lane_convo_raft,
    encode_cas_chunk_frame, is_canonical_role, split_cas_chunk,
};

/// Bounded auto-expiry window for outbound P2P load shedding.
const P2P_OUTBOUND_SHED_WINDOW: Duration = Duration::from_secs(5);
/// Sampling cadence for P2P peer-median fail-slow grading (10 samples per 10 s window).
const P2P_FAIL_SLOW_SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
/// Per-peer direct QUIC dial circuit breaker bounds: one exhausted multi-addr dial cycle trips
/// open with decorrelated jittered backoff in `[DIAL_TIMEOUT, 16 * DIAL_TIMEOUT]`.
const P2P_DIAL_BREAKER_CONFIG: CircuitBreakerConfig = CircuitBreakerConfig {
    failure_threshold: 1,
    half_open_probes: 1,
    recovery_threshold: 1,
    open_base: DIAL_TIMEOUT,
    open_cap: DIAL_TIMEOUT.saturating_mul(16),
};

/// Lock-free telemetry counters for P2P hardening signals (exported by K4).
static P2P_OUTBOUND_SHED_FRAMES: AtomicU64 = AtomicU64::new(0);
static P2P_FAIL_SLOW_SUSPECT_PEERS: AtomicU64 = AtomicU64::new(0);
static P2P_FAIL_SLOW_DRAIN_PEERS: AtomicU64 = AtomicU64::new(0);
static P2P_FAIL_SLOW_TRANSITIONS: AtomicU64 = AtomicU64::new(0);
static P2P_PATH_DEGRADING_EVENTS: AtomicU64 = AtomicU64::new(0);
static P2P_PATH_PROGRESSING_EVENTS: AtomicU64 = AtomicU64::new(0);
static P2P_DISK_SLOW_EVENTS: AtomicU64 = AtomicU64::new(0);
static P2P_DIAL_BREAKER_TRIPS: AtomicU64 = AtomicU64::new(0);

pub fn p2p_outbound_shed_frames() -> u64 {
    P2P_OUTBOUND_SHED_FRAMES.load(Ordering::Relaxed)
}

pub fn p2p_fail_slow_suspect_peers() -> u64 {
    P2P_FAIL_SLOW_SUSPECT_PEERS.load(Ordering::Relaxed)
}

pub fn p2p_fail_slow_drain_peers() -> u64 {
    P2P_FAIL_SLOW_DRAIN_PEERS.load(Ordering::Relaxed)
}

pub fn p2p_fail_slow_transitions() -> u64 {
    P2P_FAIL_SLOW_TRANSITIONS.load(Ordering::Relaxed)
}

pub fn p2p_path_degrading_events() -> u64 {
    P2P_PATH_DEGRADING_EVENTS.load(Ordering::Relaxed)
}

pub fn p2p_path_progressing_events() -> u64 {
    P2P_PATH_PROGRESSING_EVENTS.load(Ordering::Relaxed)
}

pub fn p2p_disk_slow_events() -> u64 {
    P2P_DISK_SLOW_EVENTS.load(Ordering::Relaxed)
}

pub fn p2p_dial_breaker_trips() -> u64 {
    P2P_DIAL_BREAKER_TRIPS.load(Ordering::Relaxed)
}

fn atomic_sub_sat(counter: &AtomicU64, delta: u64) {
    if delta == 0 {
        return;
    }
    let _ = counter.try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| Some(cur.saturating_sub(delta)));
}

/// Compute the active P2P outbound load-shedding stage (`0` off, `1` `SnapshotBulk`/`CasChunk`,
/// `2` adds `RaftData` bulk appends) from opt-in server overload and runner headroom signals.
fn p2p_shed_stage(
    server_enabled: bool,
    overload_level: u8,
    runner_enabled: bool,
    pressure: crate::headroom::Pressure,
) -> u8 {
    let server_stage = if server_enabled { overload_level.min(2) } else { 0 };
    let runner_stage = if runner_enabled {
        if pressure.alarmed {
            2
        } else if pressure.strained() {
            1
        } else {
            0
        }
    } else {
        0
    };
    server_stage.max(runner_stage)
}

/// Single-owner outbound-only two-stage `LoadShedder` for `P2pDriver`.
///
/// Never installed on `Endpoint::set_load_shedder`, so inbound CAS/snapshot frames never trigger
/// silent `Reading::Skipping` drops. Rank 0 (`Control`, `RaftControl`) and rank 1 (`SessionRpc`)
/// stay unconditionally protected across both stages.
struct P2pOutboundShedder {
    stage: u8,
    shedder: LoadShedder,
}

impl Default for P2pOutboundShedder {
    fn default() -> Self {
        Self { stage: 0, shedder: LoadShedder::from_rank(3) }
    }
}

impl P2pOutboundShedder {
    fn sync(&mut self, stage: u8, now: Instant) {
        if stage == 0 {
            if self.stage != 0 || self.shedder.active(now) {
                tracing::info!(prev_stage = self.stage, "direct P2P outbound load shedding cleared");
                self.stage = 0;
                self.shedder.clear();
            }
            return;
        }
        let target_stage = stage.min(2);
        let min_rank = if target_stage >= 2 { 2 } else { 3 };
        if self.stage != target_stage {
            tracing::warn!(
                prev_stage = self.stage,
                stage = target_stage,
                min_rank,
                "direct P2P outbound load shedding armed (opt-in)"
            );
            self.shedder = LoadShedder::from_rank(min_rank);
            self.stage = target_stage;
        }
        self.shedder.shed_for(now, P2P_OUTBOUND_SHED_WINDOW);
    }

    fn expiry(&self) -> Option<Instant> {
        self.shedder.expiry()
    }

    fn decide(&mut self, class: P2pClass, now: Instant) -> ShedDecision {
        if !self.shedder.active(now) {
            self.shedder.expire(now);
            self.stage = 0;
            return ShedDecision::Admit;
        }
        self.shedder.decide::<P2pClasses>(class, now)
    }
}

/// Maximum payload carried on one direct QUIC frame or exchange (matches reach wire ceiling).
const MAX_STREAM_PAYLOAD: usize = wire::MAX_MESSAGE;
const CONNECTION_WINDOW: u32 = 16 << 20;
/// Datagram batch per syscall (`hyper_rt::udp::Io`).
const BATCH: usize = 32;
/// Max concurrent bidirectional exchanges per peer connection.
const MAX_BIDI_STREAMS: u32 = 128;
/// Frames buffered per persistent lane before `Refusal::LaneFull` -> `Event::LaneRoom`.
const LANE_WINDOW: usize = 64;
/// A cold path has no measured RTT; derive dial timeout from initial RTO × 4 probes.
pub(super) const DIAL_TIMEOUT: Duration =
    Duration::from_millis(crate::harness::told::Rto::INITIAL_MS).saturating_mul(4);
/// QUIC NAT keep-alive interval for established direct peer connections.
const KEEP_ALIVE: Duration = Duration::from_secs(15);
/// Idle timeout for direct peer QUIC connections (six keep-alive intervals).
const IDLE_TIMEOUT: Duration = KEEP_ALIVE.saturating_mul(6);
/// An established RPC may await a durable destination receipt for its entire connection idle window.
pub(crate) const REQUEST_WAIT: Duration = IDLE_TIMEOUT;
/// Maximum queued outbound frames per peer for legacy relay `FrameRoom` accounting.
const MAX_PENDING_OUT: usize = 192;
/// Maximum fleet peers tracked by one node's direct `hyper-transport` + `hyper-datagram` mesh.
const MAX_MESH_PEERS: usize = 1024;
/// Epochs retained per peer in `hyper-datagram::Plane` so a fresh connection's datagrams overlap
/// cleanly with the retiring connection's final in-flight datagram across one RTT.
const PLANE_EPOCHS_PER_PEER: usize = 2;
/// Proactive key-rotation threshold derived from RFC 9001 §6.6 `CONFIDENTIALITY_LIMIT` (2^23):
/// rotate at 7/8 of the AEAD confidentiality limit so 2^20 datagrams of overlap remain while the
/// 1-RTT `PlaneHello` rekey completes on `LANE_CONTROL`.
const PLANE_REKEY_THRESHOLD: u64 = CONFIDENTIALITY_LIMIT - (CONFIDENTIALITY_LIMIT >> 3);

/// An inbound routed harness message received over direct `hyper-transport` (or relayed reach link).
pub struct HarnessSendAsk {
    pub from: String,
    pub session: String,
    pub epoch: Option<u64>,
    pub json: String,
    pub reply: oneshot::Sender<P2pSendReply>,
    pub(super) _room: Option<ReadRoom>,
}

#[cfg(test)]
impl HarnessSendAsk {
    pub(crate) fn for_test(
        from: impl Into<String>,
        session: impl Into<String>,
        epoch: Option<u64>,
        json: impl Into<String>,
        reply: oneshot::Sender<P2pSendReply>,
    ) -> Self {
        Self { from: from.into(), session: session.into(), epoch, json: json.into(), reply, _room: None }
    }
}

/// An inbound per-session conversation Raft frame received from a peer node.
pub struct ConvoRaftIn {
    pub from: String,
    pub session: String,
    pub bytes: Vec<u8>,
    pub(super) _room: Option<ReadRoom>,
}

/// Peer addressing metadata learned from the reach directory & TOFU pins.
#[derive(Debug, Clone)]
pub struct PeerEntry {
    pub name: String,
    pub fingerprint: String,
    pub addrs: Vec<SocketAddr>,
}

#[derive(Debug, Serialize, Deserialize)]
struct DirectHarnessSend {
    session: String,
    epoch: Option<u64>,
    json: String,
}

/// Encode a 64-hex SHA-256 SPKI fingerprint into a valid DNS SNI label pair (`<32>.<32>.kiln-p2p`).
fn fp_server_name(fp: &str) -> Option<String> {
    if fp.len() != 64 || !fp.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let a = fp.get(..32)?;
    let b = fp.get(32..64)?;
    Some(format!("{a}.{b}.kiln-p2p"))
}

/// Decode `<32>.<32>.kiln-p2p` back into the expected 64-hex fingerprint.
fn fp_from_server_name(name: &ServerName<'_>) -> Option<String> {
    let ServerName::DnsName(dns) = name else {
        return None;
    };
    let raw = dns.as_ref().strip_suffix(".kiln-p2p")?;
    let (a, b) = raw.split_once('.')?;
    if a.len() == 32 && b.len() == 32 {
        Some(format!("{a}{b}").to_ascii_lowercase())
    } else {
        None
    }
}

/// Server-side TLS 1.3 client verifier: admits any peer whose reach identity SPKI fingerprint is
/// registered in our directory/pin table.
#[derive(Debug)]
struct KnownPeersVerifier {
    by_fp: Arc<Mutex<HashMap<String, String>>>,
}

impl ClientCertVerifier for KnownPeersVerifier {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        let fp = e2e::fingerprint_of_cert(end_entity)
            .ok_or(rustls::Error::InvalidCertificate(rustls::CertificateError::BadEncoding))?;
        if self.by_fp.lock().contains_key(&fp) {
            Ok(ClientCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::PeerIncompatible(rustls::PeerIncompatible::Tls13RequiredForQuic))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &e2e::provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        e2e::provider().signature_verification_algorithms.supported_schemes()
    }
}

/// Client-side TLS 1.3 server verifier: verifies the dialed peer presents the exact pinned SPKI
/// fingerprint encoded in `server_name` (`<32>.<32>.kiln-p2p`).
#[derive(Debug)]
struct PinnedServerVerifier;

impl ServerCertVerifier for PinnedServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let want = fp_from_server_name(server_name).ok_or(rustls::Error::InvalidCertificate(
            rustls::CertificateError::ApplicationVerificationFailure,
        ))?;
        let got = e2e::fingerprint_of_cert(end_entity)
            .ok_or(rustls::Error::InvalidCertificate(rustls::CertificateError::BadEncoding))?;
        if got.eq_ignore_ascii_case(&want) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::PeerIncompatible(rustls::PeerIncompatible::Tls13RequiredForQuic))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &e2e::provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        e2e::provider().signature_verification_algorithms.supported_schemes()
    }
}

fn build_p2p_tls(
    identity: &Identity,
    by_fp: Arc<Mutex<HashMap<String, String>>>,
) -> anyhow::Result<Tls> {
    let verifier = Box::new(KnownPeersVerifier { by_fp });
    let mut server = rustls::ServerConfig::builder_with_provider(e2e::provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .context("p2p transport server TLS versions")?
        .with_client_cert_verifier(verifier)
        .with_single_cert(identity.chain(), identity.key())
        .context("p2p transport server identity")?;
    server.alpn_protocols = vec![P2P_TRANSPORT_ALPN.to_vec()];
    server.max_early_data_size = 0;
    server.send_tls13_tickets = 0;

    let mut client = rustls::ClientConfig::builder_with_provider(e2e::provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .context("p2p transport client TLS versions")?
        .dangerous()
        .with_custom_certificate_verifier(Box::new(PinnedServerVerifier))
        .with_client_auth_cert(identity.chain(), identity.key())
        .context("p2p transport client identity")?;
    client.alpn_protocols = vec![P2P_TRANSPORT_ALPN.to_vec()];
    client.resumption = rustls::client::Resumption::disabled();
    client.enable_early_data = false;

    Ok(Tls { server: Some(server), client })
}

/// Directory binding pinned SPKI fingerprints to stable `PeerId`s (`convo::raft::node_id`) and
/// connection roles (`Initiator` vs `Acceptor`) for `hyper-transport::Endpoint`.
struct P2pBook {
    by_fp: Arc<Mutex<HashMap<String, String>>>,
    id_to_name: HashMap<PeerId, String>,
    id_to_sni: HashMap<PeerId, String>,
}

impl P2pBook {
    fn new(by_fp: Arc<Mutex<HashMap<String, String>>>) -> Self {
        Self { by_fp, id_to_name: HashMap::new(), id_to_sni: HashMap::new() }
    }

    fn update(&mut self, peers: &[PeerEntry]) {
        let mut by_fp = self.by_fp.lock();
        by_fp.clear();
        self.id_to_name.clear();
        self.id_to_sni.clear();
        for p in peers {
            let fp = p.fingerprint.to_ascii_lowercase();
            let Some(sni) = fp_server_name(&fp) else {
                continue;
            };
            let id = node_id(&p.name);
            by_fp.insert(fp, p.name.clone());
            self.id_to_name.insert(id, p.name.clone());
            self.id_to_sni.insert(id, sni);
        }
    }

    fn name_of(&self, peer: PeerId) -> Option<&str> {
        self.id_to_name.get(&peer).map(String::as_str)
    }
}

impl Directory for P2pBook {
    type Role = PeerRole;

    fn identify(&mut self, authenticated: &Authenticated<'_>) -> Option<(PeerId, Self::Role)> {
        if authenticated.protocol != P2P_TRANSPORT_ALPN {
            return None;
        }
        let cert_bytes = authenticated.certificate?;
        let cert = CertificateDer::from(cert_bytes);
        let fp = e2e::fingerprint_of_cert(&cert)?;
        let name = self.by_fp.lock().get(&fp)?.clone();
        let id = node_id(&name);
        if authenticated.dialed.is_some_and(|want| want != id) {
            return None;
        }
        let role = if authenticated.dialed.is_some() {
            PeerRole::Initiator
        } else {
            PeerRole::Acceptor
        };
        self.id_to_name.insert(id, name);
        Some((id, role))
    }

    fn server_name(&self, peer: PeerId) -> Option<&str> {
        self.id_to_sni.get(&peer).map(String::as_str)
    }
}

/// Epoch fence for `hyper-datagram::Plane::open`: admits only installed epochs >= each peer's
/// active minimum epoch so retired connections cannot inject stale packets.
#[derive(Default)]
struct PeerEpochFence {
    min_admitted: HashMap<PeerId, u32>,
}

impl Fence for PeerEpochFence {
    fn admits(&self, sender: PeerId, epoch: u32) -> bool {
        self.min_admitted.get(&sender).is_some_and(|&min| epoch >= min)
    }
}

/// Typed error returned by direct QUIC harness RPCs (`PeerQuic::begin_harness_message`),
/// separating safe pre-wire failures (where immediate fallback to `LANE_REACH` relay cannot
/// duplicate execution) from uncertain post-wire failures (where the packet may already have
/// reached the destination).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectSendErr {
    /// Failed before opening/transmitting the request on the wire (unknown peer, `!transport_v1`,
    /// empty addresses, dial timeout across all addresses, `Unreachable`, `connect()`/`open()`
    /// refusal, driver stopped). Safe for immediate relay fallback in the same call.
    PreSend(String),
    /// Request was already submitted on a live QUIC exchange and may have reached the destination.
    Uncertain(String),
}

impl std::fmt::Display for DirectSendErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PreSend(msg) | Self::Uncertain(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for DirectSendErr {}

/// Discover advertised UDP `ip:port` endpoints for a direct `hyper-transport` listener bound to
/// `local`, prioritizing LAN addresses ahead of unicast VPN/overlay interfaces (`utun*`,
/// `tailscale*`, `wg*`, Windows Wintun/Tailscale/WireGuard) across Linux, macOS, and Windows.
pub fn p2p_advertised_addrs(local: SocketAddr) -> Vec<String> {
    let port = local.port();
    if port == 0 {
        return Vec::new();
    }
    let mut addrs = Vec::new();
    if local.ip().is_unspecified() {
        for ip in crate::discovery::p2p_addrs() {
            if ip.is_ipv4() == local.is_ipv4() {
                let s = SocketAddr::new(ip, port).to_string();
                if !addrs.contains(&s) {
                    addrs.push(s);
                }
            }
        }
        if addrs.is_empty() {
            let lo = if local.is_ipv4() { IpAddr::V4(Ipv4Addr::LOCALHOST) } else { IpAddr::V6(std::net::Ipv6Addr::LOCALHOST) };
            addrs.push(SocketAddr::new(lo, port).to_string());
        }
    } else {
        addrs.push(local.to_string());
    }
    addrs
}

/// Alias for [`p2p_advertised_addrs`].
pub fn advertised_addrs(local: SocketAddr) -> Vec<String> {
    p2p_advertised_addrs(local)
}

enum Cmd {
    UpdatePeers(Vec<PeerEntry>),
    UpdateCaps(HashMap<String, PeerCaps>),
    WarmPeer(String),
    ReapCanceled(String),
    SendHarness {
        peer: String,
        head: Vec<u8>,
        reply: oneshot::Sender<Result<P2pSendReply, DirectSendErr>>,
    },
    SendConvoRaft {
        peer: String,
        session: String,
        bytes: Vec<u8>,
    },
    ExchangeReply {
        exchange: ExchangeId,
        reply_json: Vec<u8>,
    },
    /// Capability-gated (`P2P_CAS_CHUNKS`) tenant-scoped sub-framed CAS chunk fetch over `LANE_SNAPSHOT_BULK`.
    FetchCasChunk {
        peer: String,
        digest: String,
        repo: String,
        scope: String,
        reply: oneshot::Sender<Option<Vec<u8>>>,
    },
    /// Encoded sub-framed CAS response slices produced off `kiln-p2p-net` by a blocking worker.
    CasChunkReady {
        peer: PeerId,
        frames: Vec<Vec<u8>>,
    },
    /// Node-pair liveness disk-slow signal (`hyper_liveness::Change::DiskSlow` / `DiskCaughtUp`).
    PeerDiskSlow {
        peer: PeerId,
        slow: bool,
    },
}

/// Hard caps on P2P CAS transfer and outbound slice queues (AD-2 Blocker #5; P1 #4 sized so
/// `CHUNK_CONCURRENCY = 6` concurrent 8 MiB chunks fit cleanly without mid-chunk slice drops).
const MAX_CAS_TRANSFERS: usize = 64;
const MAX_CAS_OUTBOUND_SLICES: usize = 192;
const MAX_CAS_OUTBOUND_BYTES: usize = 128 << 20;
const MAX_CAS_OUTBOUND_PEER_SLICES: usize = 96;
const MAX_CAS_OUTBOUND_PEER_BYTES: usize = 64 << 20;
const MAX_CAS_CONCURRENT_READS: usize = 8;
const CAS_BUDGET_RETRY_DELAY: Duration = Duration::from_millis(5);

/// Callback reading a verified, tenant-authorized FastCDC chunk from the runner's local cache by
/// `(digest, repo, scope)` (P1 #4).
pub type CasChunkProvider = Arc<dyn Fn(&str, &str, &str) -> Option<Vec<u8>> + Send + Sync>;

struct ActiveCasTransfer {
    peer: PeerId,
    reassembler: CasChunkReassembler,
    reply: oneshot::Sender<Option<Vec<u8>>>,
    next_check: Instant,
}

/// Handle to this runner's direct dual-plane `hyper-transport` + `hyper-datagram` endpoint.
#[derive(Clone)]
pub struct PeerQuic(Arc<PeerQuicInner>);

/// The reply receiver is dropped first, so even cancellation by the caller can wake the driver
/// to withdraw work still waiting for a connection or exchange slot.
struct CancelRequest {
    quic: PeerQuic,
    peer: String,
    reply: Option<oneshot::Receiver<Result<P2pSendReply, DirectSendErr>>>,
}

impl CancelRequest {
    async fn wait(mut self, since: Instant) -> Result<P2pSendReply, DirectSendErr> {
        let rx = self.reply.as_mut().ok_or_else(|| DirectSendErr::Uncertain("reply already taken".into()))?;
        let result = crate::rt::timeout(REQUEST_WAIT.saturating_sub(since.elapsed()), rx)
            .await
            .map_err(|_| DirectSendErr::Uncertain(format!("direct QUIC request to {} timed out", self.peer)))?
            .map_err(|_| DirectSendErr::Uncertain(format!("direct QUIC request to {} dropped", self.peer)))?;
        self.reply.take();
        result
    }
}

impl Drop for CancelRequest {
    fn drop(&mut self) {
        if self.reply.take().is_some() {
            let _ = self.quic.0.tx.try_send(Cmd::ReapCanceled(self.peer.to_owned()));
            self.quic.0.wake.notify();
        }
    }
}

impl Drop for PeerQuicInner {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        self.wake.notify();
    }
}

#[cfg(test)]
#[derive(Default)]
struct P2pTestCounters {
    driver_turns: AtomicU64,
    raft_control_rx: AtomicU64,
    swim_detector_rx: AtomicU64,
    swim_extend_rx: AtomicU64,
}

struct PeerQuicInner {
    local_name: String,
    detector: Option<(std::sync::Weak<crate::liveness::Shared>, u64)>,
    start_liveness: std::sync::OnceLock<crate::liveness::Subscription>,
    start_waits: Mutex<HashMap<u64, std::sync::Weak<crate::rt::Changed>>>,
    stopping: Arc<AtomicBool>,
    tx: crate::memory::queue::Sender<Cmd>,
    wake: Arc<crate::rt::Notify>,
    local_addr: SocketAddr,
    plane_addr: SocketAddr,
    known_peers: Arc<Mutex<HashMap<String, Vec<SocketAddr>>>>,
    peer_caps: Arc<Mutex<HashMap<String, PeerCaps>>>,
    connected_peers: Arc<Mutex<HashSet<String>>>,
    plane_ready_peers: Arc<Mutex<HashSet<String>>>,
    starts: Arc<std::sync::OnceLock<std::sync::Weak<crate::frontdoor::start_outbox::Outbox>>>,
    failed_until: Arc<Mutex<HashMap<String, Instant>>>,
    degraded_peers: Arc<Mutex<HashSet<String>>>,
    peer_path_degraded: Arc<Mutex<HashSet<String>>>,
    peer_disk_slow: Arc<Mutex<HashSet<String>>>,
    load_shedding_enabled: Arc<AtomicBool>,
    cas_provider: Arc<Mutex<Option<CasChunkProvider>>>,
    plane_sent_datagrams: Arc<AtomicU64>,
    #[cfg(test)]
    test_counters: Arc<P2pTestCounters>,
}

impl PeerQuic {
    /// Start a dual-plane `hyper-transport` + `hyper-datagram` listener on `bind` (`0.0.0.0:0` or
    /// `127.0.0.1:0` in tests).
    pub fn start(
        bind: SocketAddr,
        identity: &Identity,
        harness_send: Option<crate::memory::queue::Sender<HarnessSendAsk>>,
        convo_raft: Option<crate::memory::queue::Sender<ConvoRaftIn>>,
    ) -> anyhow::Result<Self> {
        Self::start_on_node(bind, identity, harness_send, convo_raft, None)
    }

    pub(super) fn start_on_node(
        bind: SocketAddr,
        identity: &Identity,
        harness_send: Option<crate::memory::queue::Sender<HarnessSendAsk>>,
        convo_raft: Option<crate::memory::queue::Sender<ConvoRaftIn>>,
        state_dir: Option<&std::path::Path>,
    ) -> anyhow::Result<Self> {
        let local_name = identity.name.clone();
        let local_id = node_id(&local_name);
        let by_fp: Arc<Mutex<HashMap<String, String>>> = Arc::default();
        let tls = build_p2p_tls(identity, Arc::clone(&by_fp))?;
        let (tx, rx) = crate::memory::queue::unbounded::<Cmd>(&crate::memory::owners::CHANNELS);
        let wake = Arc::new(crate::rt::Notify::new());
        let known_peers: Arc<Mutex<HashMap<String, Vec<SocketAddr>>>> = Arc::default();
        let peer_caps: Arc<Mutex<HashMap<String, PeerCaps>>> = Arc::default();
        let connected_peers: Arc<Mutex<HashSet<String>>> = Arc::default();
        let plane_ready_peers: Arc<Mutex<HashSet<String>>> = Arc::default();
        let starts = Arc::new(std::sync::OnceLock::new());
        let failed_until: Arc<Mutex<HashMap<String, Instant>>> = Arc::default();
        let degraded_peers: Arc<Mutex<HashSet<String>>> = Arc::default();
        let peer_path_degraded: Arc<Mutex<HashSet<String>>> = Arc::default();
        let peer_disk_slow: Arc<Mutex<HashSet<String>>> = Arc::default();
        let load_shedding_enabled = Arc::new(AtomicBool::new(false));
        let cas_provider: Arc<Mutex<Option<CasChunkProvider>>> = Arc::default();
        let stopping = Arc::new(AtomicBool::new(false));
        let plane_sent_datagrams = Arc::new(AtomicU64::new(0));
        #[cfg(test)]
        let test_counters = Arc::new(P2pTestCounters::default());
        let incoming = Arc::new(crate::memory::queue::Room::new(
            &crate::memory::owners::CHANNELS,
            frame_budget(),
        ));

        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<
            anyhow::Result<(
                SocketAddr,
                SocketAddr,
                Option<(std::sync::Weak<crate::liveness::Shared>, u64)>,
            )>,
        >(1);

        let local_name_for_thread = local_name.clone();
        let state_dir_owned: Option<PathBuf> = state_dir.map(PathBuf::from);
        let wake_t = Arc::clone(&wake);
        let stopping_t = Arc::clone(&stopping);
        let connected_t = Arc::clone(&connected_peers);
        let plane_ready_t = Arc::clone(&plane_ready_peers);
        let starts_t = Arc::clone(&starts);
        let failed_t = Arc::clone(&failed_until);
        let degraded_t = Arc::clone(&degraded_peers);
        let path_degraded_t = Arc::clone(&peer_path_degraded);
        let disk_slow_t = Arc::clone(&peer_disk_slow);
        let shed_enabled_t = Arc::clone(&load_shedding_enabled);
        let cas_provider_t = Arc::clone(&cas_provider);
        let plane_sent_t = Arc::clone(&plane_sent_datagrams);
        #[cfg(test)]
        let test_counters_t = Arc::clone(&test_counters);
        let cmd_tx = tx.clone();

        std::thread::Builder::new()
            .name("kiln-p2p-net".into())
            .spawn(move || {
                let config = crate::rt::runtime_config(1, 256);
                let Ok(mut local_rt) = LocalRuntime::new(&config) else {
                    let _ = ready_tx.send(Err(anyhow::anyhow!("cannot start p2p net LocalRuntime")));
                    return;
                };
                let _ = local_rt.block_on(async move {
                    let init = init_driver(
                        bind,
                        local_id,
                        tls,
                        by_fp,
                        &local_name_for_thread,
                        state_dir_owned.as_deref(),
                        Arc::clone(&wake_t),
                        Arc::clone(&stopping_t),
                        connected_t,
                        plane_ready_t,
                        starts_t,
                        failed_t,
                        degraded_t,
                        path_degraded_t,
                        disk_slow_t,
                        shed_enabled_t,
                        cas_provider_t,
                        incoming,
                        plane_sent_t,
                        #[cfg(test)]
                        test_counters_t,
                        rx,
                        cmd_tx,
                        harness_send,
                        convo_raft,
                    );
                    match init {
                        Ok(mut state) => {
                            let local_addr = state.local_addr;
                            let plane_addr = state.plane_addr;
                            let detector =
                                state.liveness.as_ref().map(super::heartbeat::Plane::incarnation);
                            let _ = ready_tx.send(Ok((local_addr, plane_addr, detector)));
                            state.run().await;
                        }
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                        }
                    }
                });
            })
            .context("spawn kiln-p2p-net thread")?;

        let (local_addr, plane_addr, detector) = ready_rx
            .recv()
            .map_err(|_| anyhow::anyhow!("p2p net thread exited before bind"))??;

        Ok(Self(Arc::new(PeerQuicInner {
            local_name,
            detector,
            start_liveness: Default::default(),
            start_waits: Default::default(),
            stopping,
            tx,
            wake,
            local_addr,
            plane_addr,
            known_peers,
            peer_caps,
            connected_peers,
            plane_ready_peers,
            starts,
            failed_until,
            degraded_peers,
            peer_path_degraded,
            peer_disk_slow,
            load_shedding_enabled,
            cas_provider,
            plane_sent_datagrams,
            #[cfg(test)]
            test_counters,
        })))
    }

    /// Opt-in toggle for outbound P2P load shedding driven by runner headroom pressure (default `false`).
    /// On servers, `[server] shed` (`crate::overload::enabled()`) also enables outbound shedding.
    pub fn set_load_shedding_enabled(&self, enabled: bool) {
        self.0.load_shedding_enabled.store(enabled, Ordering::Release);
        self.0.wake.notify();
    }

    /// Whether explicit outbound P2P load shedding is enabled on this endpoint.
    pub fn load_shedding_enabled(&self) -> bool {
        self.0.load_shedding_enabled.load(Ordering::Acquire)
    }

    /// Whether `peer` is currently marked degraded by path degradation, disk-slow, or fail-slow Drain.
    pub fn is_peer_degraded(&self, peer: &str) -> bool {
        self.0.degraded_peers.lock().contains(peer)
    }

    /// Whether `peer`'s direct QUIC path is currently reporting `Event::Degrading`.
    pub fn is_peer_path_degraded(&self, peer: &str) -> bool {
        self.0.peer_path_degraded.lock().contains(peer)
    }

    /// Whether `peer` is currently reporting `hyper_liveness::Change::DiskSlow`.
    pub fn is_peer_disk_slow(&self, peer: &str) -> bool {
        self.0.peer_disk_slow.lock().contains(peer)
    }

    #[cfg(test)]
    pub(crate) fn driver_turns(&self) -> u64 {
        self.0.test_counters.driver_turns.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn raft_control_rx(&self) -> u64 {
        self.0.test_counters.raft_control_rx.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn swim_detector_rx(&self) -> u64 {
        self.0.test_counters.swim_detector_rx.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn swim_extend_rx(&self) -> u64 {
        self.0.test_counters.swim_extend_rx.load(Ordering::Relaxed)
    }

    pub(crate) fn has_liveness(&self) -> bool {
        self.0.detector.as_ref().is_some_and(|(service, generation)| {
            service.upgrade().is_some_and(|s| s.with_generation(*generation, |_| ()).is_some())
        })
    }

    pub(crate) fn watch_starts(&self, outbox: &Arc<crate::frontdoor::start_outbox::Outbox>) {
        if self.0.starts.set(Arc::downgrade(outbox)).is_err() {
            return;
        }
        let Some((shared, _)) = &self.0.detector else {
            return;
        };
        let Some(shared) = shared.upgrade() else {
            return;
        };
        let endpoint = Arc::downgrade(&self.0);
        let watch = shared.subscribe(Arc::new(move |event| {
            let Some(endpoint) = endpoint.upgrade() else {
                return;
            };
            let crate::liveness::Event::Change(change) = event else {
                return;
            };
            let peer = match change {
                hyper_liveness::Change::Trusted { peer, .. }
                | hyper_liveness::Change::Restarted { peer, .. } => peer,
                hyper_liveness::Change::Suspected(_) | hyper_liveness::Change::Stopped { .. } => {
                    if let Some(signal) = endpoint
                        .start_waits
                        .lock()
                        .remove(&change.peer())
                        .and_then(|weak| weak.upgrade())
                    {
                        signal.notify();
                    }
                    return;
                }
                _ => return,
            };
            let name = endpoint
                .known_peers
                .lock()
                .keys()
                .find(|name| crate::convo::raft::node_id(name) == peer)
                .cloned();
            if let Some(name) = name
                && let Some(outbox) = endpoint.starts.get().and_then(std::sync::Weak::upgrade)
            {
                outbox.linked(&name);
            }
        }));
        let _ = self.0.start_liveness.set(watch);
    }

    /// Stop waiting for an established dead connection when the shared node-pair detector
    /// has evidence for this peer. A live runner may take longer to commit a founding record.
    pub(crate) async fn forward_start(
        &self,
        peer: &str,
        body: String,
    ) -> anyhow::Result<P2pSendReply> {
        let Some((shared, generation)) = &self.0.detector else {
            return Ok(self.begin_harness_message(peer, "", None, body)?.await?);
        };
        let Some(shared) = shared.upgrade() else {
            return Ok(self.begin_harness_message(peer, "", None, body)?.await?);
        };
        let id = crate::convo::raft::node_id(peer);
        let signal = {
            let mut peers = self.0.start_waits.lock();
            if let Some(active) = peers.get(&id).and_then(std::sync::Weak::upgrade) {
                active
            } else {
                let changed = Arc::new(crate::rt::Changed::new());
                peers.insert(id, Arc::downgrade(&changed));
                changed
            }
        };
        let wait = signal.listen();
        if shared.with_generation(*generation, |l| {
            l.stopped(id) || l.trust(id) == Some(hyper_timing::Trust::Suspected)
        }) == Some(true)
        {
            anyhow::bail!("the selected runner is unreachable");
        }
        match futures::future::select(self.begin_harness_message(peer, "", None, body)?, wait).await
        {
            futures::future::Either::Left((answer, _)) => Ok(answer?),
            futures::future::Either::Right(_) => {
                anyhow::bail!("the selected runner's link went down before its receipt")
            }
        }
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.0.local_addr
    }

    pub fn plane_addr(&self) -> SocketAddr {
        self.0.plane_addr
    }

    /// Dynamically refreshed list of advertised UDP endpoints (LAN first, then VPN/overlay).
    pub fn advertised_addrs(&self) -> Vec<String> {
        p2p_advertised_addrs(self.0.local_addr)
    }

    /// Count of encrypted `hyper-datagram` UDP control-plane datagrams sent by this peer.
    pub fn plane_datagrams_sent(&self) -> u64 {
        self.0.plane_sent_datagrams.load(Ordering::Acquire)
    }

    /// Update the peer directory (fingerprint + direct UDP `quic_addrs`).
    pub fn update_peers(&self, mut peers: Vec<PeerEntry>) {
        let mut by_name = HashMap::new();
        let mut by_key = HashMap::new();
        let mut bad_names = HashSet::new();
        let mut bad_keys = HashSet::new();
        for entry in &mut peers {
            entry.fingerprint.make_ascii_lowercase();
        }
        for entry in &peers {
            if by_name
                .insert(&entry.name, &entry.fingerprint)
                .is_some_and(|previous| previous != &entry.fingerprint)
            {
                bad_names.insert(entry.name.clone());
            }
            if by_key
                .insert(&entry.fingerprint, &entry.name)
                .is_some_and(|previous| previous != &entry.name)
            {
                bad_keys.insert(entry.fingerprint.clone());
            }
        }
        peers.retain(|p| !bad_names.contains(&p.name) && !bad_keys.contains(&p.fingerprint));
        let mut cleared_cooldown = Vec::new();
        {
            let mut k = self.0.known_peers.lock();
            let prev = std::mem::take(&mut *k);
            for p in &peers {
                if !p.addrs.is_empty() {
                    if prev.get(&p.name) != Some(&p.addrs) {
                        cleared_cooldown.push(p.name.clone());
                    }
                    k.insert(p.name.clone(), p.addrs.clone());
                }
            }
        }
        if !cleared_cooldown.is_empty() {
            let mut failed = self.0.failed_until.lock();
            for name in cleared_cooldown {
                failed.remove(&name);
            }
        }
        let _ = self.0.tx.try_send(Cmd::UpdatePeers(peers));
        self.0.wake.notify();
    }

    /// Update advertised transport/datagram feature flags per peer for rolling-upgrade
    /// interoperability. Peers lacking `p2p-transport-v1` fall back directly to `LANE_REACH` relay
    /// without wasting a QUIC dial timeout.
    pub(crate) fn update_peer_caps(&self, caps: HashMap<String, PeerCaps>) {
        *self.0.peer_caps.lock() = caps.clone();
        let _ = self.0.tx.try_send(Cmd::UpdateCaps(caps));
        self.0.wake.notify();
    }

    pub(crate) fn knows_peer(&self, peer: &str) -> bool {
        self.0.known_peers.lock().contains_key(peer)
    }

    /// Whether `peer` currently advertises at least one direct UDP endpoint, supports
    /// `p2p-transport-v1` (unless unknown/unlisted in caps), and is not in post-timeout cooldown.
    pub fn has_direct(&self, peer: &str) -> bool {
        if self.0.peer_caps.lock().get(peer).is_some_and(|c| !c.transport_v1) {
            return false;
        }
        if self.0.failed_until.lock().get(peer).is_some_and(|until| shard_instant() < *until) {
            return false;
        }
        self.0.known_peers.lock().get(peer).is_some_and(|a| !a.is_empty())
    }

    /// Whether a direct `hyper-transport` connection to `peer` is already handshaked and ready.
    pub fn is_connected(&self, peer: &str) -> bool {
        self.0.connected_peers.lock().contains(peer)
    }

    /// Whether the peer's AES-256-GCM UDP `PlaneSocket` keys and endpoint address are installed.
    pub fn is_plane_ready(&self, peer: &str) -> bool {
        self.0.plane_ready_peers.lock().contains(peer)
    }

    /// Initiate a non-blocking background direct handshake to `peer`.
    pub fn warm_peer(&self, peer: &str) {
        if self.has_direct(peer) && !self.is_connected(peer) {
            let _ = self.0.tx.try_send(Cmd::WarmPeer(peer.to_owned()));
            self.0.wake.notify();
        }
    }

    /// Forward a routed harness message directly to `peer` over a bidirectional `ExchangeId` RPC.
    /// Returns [`DirectSendErr::PreSend`] if the attempt failed before transmission (safe to
    /// immediately fall back to `LANE_REACH` relay), or [`DirectSendErr::Uncertain`] once an
    /// exchange was opened on the wire.
    pub(crate) fn begin_harness_message(
        &self,
        peer: &str,
        session: &str,
        epoch: Option<u64>,
        json: String,
    ) -> Result<futures::future::BoxFuture<'static, Result<P2pSendReply, DirectSendErr>>, DirectSendErr> {
        let head = postcard::to_allocvec(&DirectHarnessSend {
            session: session.to_owned(),
            epoch,
            json,
        })
        .map_err(|e| DirectSendErr::PreSend(format!("encode direct QUIC payload: {e}")))?;
        if head.len() > MAX_STREAM_PAYLOAD {
            return Err(DirectSendErr::PreSend("direct QUIC payload exceeds limit".into()));
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        self.0
            .tx
            .try_send(Cmd::SendHarness { peer: peer.to_owned(), head, reply: reply_tx })
            .map_err(|_| DirectSendErr::PreSend("direct QUIC driver stopped".into()))?;
        self.0.wake.notify();
        let cancel =
            CancelRequest { quic: self.clone(), peer: peer.to_owned(), reply: Some(reply_rx) };
        Ok(Box::pin(cancel.wait(Instant::now())))
    }

    #[cfg(test)]
    async fn send_harness_message(
        &self,
        peer: &str,
        session: &str,
        epoch: Option<u64>,
        json: String,
    ) -> anyhow::Result<P2pSendReply> {
        Ok(self.begin_harness_message(peer, session, epoch, json)?.await?)
    }

    /// Send a per-session conversation Raft message directly to `peer` via the dual-plane
    /// `ConvoRaftOutbox` (UDP `PlaneSocket` for control & small appends, QUIC `LANE_RAFT_DATA` /
    /// `LANE_SNAPSHOT_BULK` for large appends & snapshots).
    ///
    /// Returns `false` if `peer` lacks `p2p-transport-v1`, has no direct address, or is in
    /// cooldown (so callers fall back transparently to `LANE_REACH` relay).
    pub fn send_convo_raft(&self, peer: &str, session: &str, from: &str, bytes: &[u8]) -> bool {
        if !self.has_direct(peer) {
            return false;
        }
        // Reject local sender spoofing at the source; receivers also derive `from` exclusively
        // from the mutual-TLS-authenticated `PeerId`.
        if from != self.0.local_name {
            return true;
        }
        let max_lane_frame =
            usize::try_from(P2pClasses::frame_bound(P2pClass::RaftData)).unwrap_or(MAX_STREAM_PAYLOAD);
        if LANE_CONVO_HEADER_BYTES.saturating_add(session.len()).saturating_add(bytes.len()) > max_lane_frame {
            return false;
        }
        let sent = self
            .0
            .tx
            .try_send(Cmd::SendConvoRaft {
                peer: peer.to_owned(),
                session: session.to_owned(),
                bytes: bytes.to_vec(),
            })
            .is_ok();
        if sent {
            self.0.wake.notify();
        }
        sent
    }

    /// Register a local chunk reader used to serve inbound `P2P_CAS_CHUNKS` requests from peers.
    pub fn set_cas_chunk_provider(&self, provider: CasChunkProvider) {
        *self.0.cas_provider.lock() = Some(provider);
    }

    /// Whether `peer` explicitly advertises `proto::feature::P2P_CAS_CHUNKS` AND has a direct QUIC
    /// route. Legacy peers lacking `P2P_CAS_CHUNKS` return `false` and never receive `P2pKind::CasChunk`.
    pub fn speaks_cas_chunks(&self, peer: &str) -> bool {
        if !self.has_direct(peer) {
            return false;
        }
        self.0.peer_caps.lock().get(peer).is_some_and(|c| c.cas_chunks_v1)
    }

    /// Peers eligible for `P2P_CAS_CHUNKS` chunk fetch (healthy connected peers first; degraded
    /// path/disk/fail-slow peers deprioritized without tearing down live connections).
    pub fn cas_chunk_peers(&self) -> Vec<String> {
        let caps: Vec<String> = {
            let guard = self.0.peer_caps.lock();
            guard.iter().filter(|(_, c)| c.transport_v1 && c.cas_chunks_v1).map(|(n, _)| n.clone()).collect()
        };
        let connected: HashSet<String> = self.0.connected_peers.lock().clone();
        let degraded: HashSet<String> = self.0.degraded_peers.lock().clone();
        let mut out: Vec<String> = caps.into_iter().filter(|p| self.has_direct(p)).collect();
        out.sort_by(|a, b| {
            degraded
                .contains(a)
                .cmp(&degraded.contains(b))
                .then_with(|| connected.contains(b).cmp(&connected.contains(a)))
                .then_with(|| a.cmp(b))
        });
        out
    }

    /// Fetch a tenant-scoped FastCDC chunk (up to `cdc::MAX = 8 MiB`, sub-framed in `<= 2 MiB`
    /// slices) from a peer speaking `P2P_CAS_CHUNKS`. Returns `None` on capability mismatch, empty
    /// scope, miss, retransmit exhaustion, or timeout so callers fall back transparently to server
    /// `Blobs` (P1 #4).
    pub async fn fetch_cas_chunk(&self, peer: &str, digest: &str, repo: &str, scope: &str, timeout: Duration) -> Option<Vec<u8>> {
        if repo.is_empty() || scope.is_empty() || !self.speaks_cas_chunks(peer) {
            return None;
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .0
            .tx
            .try_send(Cmd::FetchCasChunk {
                peer: peer.to_owned(),
                digest: digest.to_owned(),
                repo: repo.to_owned(),
                scope: scope.to_owned(),
                reply: reply_tx,
            })
            .is_err()
        {
            return None;
        }
        self.0.wake.notify();
        crate::rt::timeout(timeout, reply_rx).await.ok().and_then(Result::ok).flatten()
    }
}

/// Outbound relay frame budget (`reach/node.rs` uses `FrameRoom` for relayed `LANE_REACH` sends).
pub(super) fn frame_budget() -> usize {
    crate::memory::room::share().clamp(MAX_STREAM_PAYLOAD + 5, CONNECTION_WINDOW as usize)
}

pub(super) struct FrameRoom {
    bytes: crate::memory::queue::Room,
    counts: Mutex<HashMap<String, usize>>,
}

impl FrameRoom {
    pub(super) fn new() -> Self {
        Self {
            bytes: crate::memory::queue::Room::new(&crate::memory::owners::CHANNELS, frame_budget()),
            counts: Mutex::default(),
        }
    }

    pub(super) fn reserve(self: &Arc<Self>, peer: &str, bytes: usize) -> anyhow::Result<FrameCharge> {
        {
            let mut counts = self.counts.lock();
            anyhow::ensure!(
                counts.get(peer).copied().unwrap_or_default() < MAX_PENDING_OUT
                    && self.bytes.try_take(bytes),
                "direct QUIC send budget is full"
            );
            *counts.entry(peer.to_owned()).or_default() += 1;
        }
        Ok(FrameCharge { room: Arc::clone(self), peer: peer.to_owned(), bytes })
    }
}

pub struct FrameCharge {
    room: Arc<FrameRoom>,
    peer: String,
    bytes: usize,
}

impl Drop for FrameCharge {
    fn drop(&mut self) {
        if self.bytes != 0 {
            self.room.bytes.give(std::mem::take(&mut self.bytes));
        }
        let mut counts = self.room.counts.lock();
        if let Some(n) = counts.get_mut(&self.peer) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                counts.remove(&self.peer);
            }
        }
    }
}

pub(super) struct ReadRoom {
    room: Arc<crate::memory::queue::Room>,
    bytes: usize,
}

impl ReadRoom {
    pub(super) fn take(room: &Arc<crate::memory::queue::Room>, bytes: usize) -> Option<Self> {
        room.try_take(bytes).then(|| Self { room: Arc::clone(room), bytes })
    }
}

impl Drop for ReadRoom {
    fn drop(&mut self) {
        if self.bytes != 0 {
            self.room.give(std::mem::take(&mut self.bytes));
        }
    }
}

struct PendingHarness {
    head: Vec<u8>,
    reply: oneshot::Sender<Result<P2pSendReply, DirectSendErr>>,
}

/// Cap addresses attempted per dial cycle so all slices complete within `DIAL_TIMEOUT`.
const MAX_DIAL_ADDRS_PER_CYCLE: usize = 6;

/// Compute the bounded per-address dial slice across a peer's advertised addresses.
fn per_addr_dial_timeout(addr_count: usize, total: Duration) -> Duration {
    let n = addr_count.clamp(1, MAX_DIAL_ADDRS_PER_CYCLE);
    if n <= 1 {
        return total;
    }
    let slice_ms = (total.as_millis() / u128::try_from(n).unwrap_or(1)).max(400);
    Duration::from_millis(u64::try_from(slice_ms).unwrap_or(400)).min(total)
}

/// Resolve the monotonic receive timestamp in nanoseconds (on the host monotonic
/// `hyper_rt::machine::clock::shard_clock_ns()` domain shared with `liveness::Shared::now_ns()`)
/// for a datagram arriving on `PlaneSocket`.
///
/// When `kernel_stamps` is true (Linux / macOS real UDP sockets with kernel receive timestamps)
/// and `arrival_at_ns != 0`, lifts the shard-relative kernel stamp onto `shard_clock_ns` via
/// `offset = shard_clock_ns.saturating_sub(shard_now_ns)` so the exact kernel arrival age is
/// preserved in the same clock domain as `liveness::Shared::now_ns()`. Otherwise (Windows or
/// virtual/simulated sockets without kernel stamps), substitutes monotonic `shard_clock_ns`
/// clamped against `last_rx_ns`.
fn resolve_rx_stamp(
    kernel_stamps: bool,
    arrival_at_ns: u64,
    shard_now_ns: u64,
    shard_clock_ns: u64,
    last_rx_ns: &mut u64,
) -> u64 {
    let raw = if kernel_stamps && arrival_at_ns != 0 {
        let offset = shard_clock_ns.saturating_sub(shard_now_ns);
        arrival_at_ns.saturating_add(offset)
    } else {
        shard_clock_ns
    };
    let stamped = raw.max(*last_rx_ns);
    *last_rx_ns = stamped;
    stamped
}

struct LiveConn {
    quic_epoch: u64,
    conn_tag: [u8; 8],
    secret: [u8; SECRET_BYTES],
    sent_min_epoch: u32,
    canonical: bool,
    remote_addr: Option<SocketAddr>,
    rekey: u32,
    pending_rekey: Option<(u32, u32)>,
}

struct PeerState {
    name: String,
    addrs: Vec<SocketAddr>,
    addr_cursor: usize,
    /// Number of addresses already dialed in the current dial cycle (resets on connect,
    /// directory address change, or cooldown).
    dial_attempts: usize,
    /// Per-peer dial circuit breaker replacing flat `DIAL_TIMEOUT` cooldown.
    dial_breaker: CircuitBreaker,
    /// True while a dial cycle admitted by `dial_breaker.allow(now)` is in flight.
    dial_probe_inflight: bool,
    caps: PeerCaps,
    connected_epoch: Option<u64>,
    /// Exported TLS secrets & tags for active QUIC connections to this peer (bounded to
    /// `per_identity = 2` so simultaneous mutual dials never overwrite each other's secret).
    live_conns: Vec<LiveConn>,
    /// Minimum strictly-monotonic `hyper-datagram` base epoch advertised in our `PlaneHello`.
    local_min_epoch: u32,
    /// Active installed `hyper-datagram` epoch (once peer's `PlaneHello` matched a live `conn_tag`).
    installed_epoch: Option<u32>,
    /// Datagrams sealed under the current `installed_epoch` (drives proactive RFC 9001 §6.6 rekey).
    epoch_sent: u64,
    /// Peer's dedicated UDP `PlaneSocket` destination address.
    plane_addr: Option<SocketAddr>,
    /// Peer's measured path max datagram payload bytes.
    path_mtu: usize,
    /// True while a dial attempt is in progress.
    dialing_until: Option<Instant>,
    /// Pending `HarnessSend` asks awaiting connection establishment.
    pending_harness: VecDeque<PendingHarness>,
    /// True when `LANE_RAFT_CONTROL`, `LANE_RAFT_DATA`, or `LANE_SNAPSHOT_BULK` hit `LaneFull`.
    raft_control_lane_full: bool,
    data_lane_full: bool,
    snap_lane_full: bool,
    /// Immediate path/disk/fail-slow degradation flags (deprioritized without closing live links).
    path_degraded: bool,
    disk_slow: bool,
    fail_slow_grade: FailSlowGrade,
}

impl PeerState {
    fn new(name: String, addrs: Vec<SocketAddr>, caps: PeerCaps, dial_breaker: CircuitBreaker) -> Self {
        Self {
            name,
            addrs,
            addr_cursor: 0,
            dial_attempts: 0,
            dial_breaker,
            dial_probe_inflight: false,
            caps,
            connected_epoch: None,
            live_conns: Vec::new(),
            local_min_epoch: 1,
            installed_epoch: None,
            epoch_sent: 0,
            plane_addr: None,
            path_mtu: UNMEASURED_DATAGRAM_BYTES,
            dialing_until: None,
            pending_harness: VecDeque::new(),
            raft_control_lane_full: false,
            data_lane_full: false,
            snap_lane_full: false,
            path_degraded: false,
            disk_slow: false,
            fail_slow_grade: FailSlowGrade::Healthy,
        }
    }

    fn is_degraded(&self) -> bool {
        self.path_degraded || self.disk_slow || self.fail_slow_grade == FailSlowGrade::Drain
    }

    fn cancel_dial_probe(&mut self) {
        if self.dial_probe_inflight {
            self.dial_probe_inflight = false;
            self.dial_breaker.on_cancel();
        }
    }

    fn datagram_ready(&self) -> bool {
        self.caps.datagram_v1 && self.installed_epoch.is_some() && self.plane_addr.is_some()
    }

    fn fail_pending_harness(&mut self, reason: &str) {
        for p in self.pending_harness.drain(..) {
            let _ = p.reply.send(Err(DirectSendErr::PreSend(reason.to_owned())));
        }
    }

    fn max_dial_attempts(&self) -> usize {
        self.addrs.len().min(MAX_DIAL_ADDRS_PER_CYCLE)
    }

    fn has_more_dial_addrs(&self) -> bool {
        self.dial_attempts < self.max_dial_attempts()
    }

    fn next_dial_addr(&mut self) -> Option<SocketAddr> {
        if self.addrs.is_empty() {
            return None;
        }
        let idx = self.addr_cursor % self.addrs.len();
        self.addr_cursor = self.addr_cursor.wrapping_add(1);
        self.addrs.get(idx).copied()
    }
}

struct P2pDriver {
    local_id: PeerId,
    local_addr: SocketAddr,
    plane_addr: SocketAddr,
    plane_advertised: Vec<SocketAddr>,
    last_rx_ns: u64,
    driver: Driver<P2pClasses, Fixed, P2pBook>,
    plane_socket: PlaneSocket,
    plane: DatagramPlane,
    fence: PeerEpochFence,
    outbox: ConvoRaftOutbox,
    outbound_shedder: P2pOutboundShedder,
    load_shedding_enabled: Arc<AtomicBool>,
    last_pressure_seq: u64,
    last_overload_level: u8,
    dial_breaker_template: CircuitBreaker,
    fail_slow: FailSlowGrader,
    fail_slow_suspect: u64,
    fail_slow_drain: u64,
    next_fail_slow_sample: Option<Instant>,
    liveness: Option<super::heartbeat::Plane>,
    _liveness_disk_sub: Option<crate::liveness::Subscription>,
    peers: HashMap<PeerId, PeerState>,
    name_to_id: HashMap<String, PeerId>,
    caps_by_name: HashMap<String, PeerCaps>,
    /// Outbound `HarnessSend` exchanges awaiting `Event::Reply` / `Event::Refused`.
    outbound_exchanges: HashMap<ExchangeId, oneshot::Sender<Result<P2pSendReply, DirectSendErr>>>,
    stopping: Arc<AtomicBool>,
    connected_peers: Arc<Mutex<HashSet<String>>>,
    plane_ready_peers: Arc<Mutex<HashSet<String>>>,
    starts: Arc<std::sync::OnceLock<std::sync::Weak<crate::frontdoor::start_outbox::Outbox>>>,
    failed_until: Arc<Mutex<HashMap<String, Instant>>>,
    degraded_peers: Arc<Mutex<HashSet<String>>>,
    peer_path_degraded: Arc<Mutex<HashSet<String>>>,
    peer_disk_slow: Arc<Mutex<HashSet<String>>>,
    cas_provider: Arc<Mutex<Option<CasChunkProvider>>>,
    cas_transfers: HashMap<u64, ActiveCasTransfer>,
    next_cas_transfer_id: u64,
    cas_outbound_slices: VecDeque<(PeerId, Vec<u8>)>,
    cas_outbound_bytes: usize,
    cas_reads_inflight: Arc<std::sync::atomic::AtomicUsize>,
    cas_budget_retry: Option<Instant>,
    incoming: Arc<crate::memory::queue::Room>,
    plane_sent_datagrams: Arc<AtomicU64>,
    #[cfg(test)]
    test_counters: Arc<P2pTestCounters>,
    cmd_rx: crate::memory::queue::Receiver<Cmd>,
    cmd_tx: crate::memory::queue::Sender<Cmd>,
    wake: Arc<crate::rt::Notify>,
    harness_send: Option<crate::memory::queue::Sender<HarnessSendAsk>>,
    convo_raft: Option<crate::memory::queue::Sender<ConvoRaftIn>>,
    scratch: Vec<u8>,
    established_buf: Vec<(PeerId, SocketAddr)>,
    pending_peers_buf: Vec<PeerId>,
    sealed_buf: Vec<PeerId>,
    refused_buf: Vec<(PeerId, Option<DatagramRefusal>)>,
}

impl Drop for P2pDriver {
    fn drop(&mut self) {
        atomic_sub_sat(&P2P_FAIL_SLOW_SUSPECT_PEERS, self.fail_slow_suspect);
        atomic_sub_sat(&P2P_FAIL_SLOW_DRAIN_PEERS, self.fail_slow_drain);
    }
}

#[allow(clippy::too_many_arguments)]
fn init_driver(
    bind: SocketAddr,
    local_id: PeerId,
    tls: Tls,
    by_fp: Arc<Mutex<HashMap<String, String>>>,
    local_name: &str,
    state_dir: Option<&std::path::Path>,
    wake: Arc<crate::rt::Notify>,
    stopping: Arc<AtomicBool>,
    connected_peers: Arc<Mutex<HashSet<String>>>,
    plane_ready_peers: Arc<Mutex<HashSet<String>>>,
    starts: Arc<std::sync::OnceLock<std::sync::Weak<crate::frontdoor::start_outbox::Outbox>>>,
    failed_until: Arc<Mutex<HashMap<String, Instant>>>,
    degraded_peers: Arc<Mutex<HashSet<String>>>,
    peer_path_degraded: Arc<Mutex<HashSet<String>>>,
    peer_disk_slow: Arc<Mutex<HashSet<String>>>,
    load_shedding_enabled: Arc<AtomicBool>,
    cas_provider: Arc<Mutex<Option<CasChunkProvider>>>,
    incoming: Arc<crate::memory::queue::Room>,
    plane_sent_datagrams: Arc<AtomicU64>,
    #[cfg(test)]
    test_counters: Arc<P2pTestCounters>,
    cmd_rx: crate::memory::queue::Receiver<Cmd>,
    cmd_tx: crate::memory::queue::Sender<Cmd>,
    harness_send: Option<crate::memory::queue::Sender<HarnessSendAsk>>,
    convo_raft: Option<crate::memory::queue::Sender<ConvoRaftIn>>,
) -> anyhow::Result<P2pDriver> {
    let window_ceiling = u64::from(CONNECTION_WINDOW);
    let max_head = u32::try_from(MAX_STREAM_PAYLOAD).unwrap_or(u32::MAX);
    let budget_bytes = u64::try_from(frame_budget())
        .unwrap_or(window_ceiling)
        .max(window_ceiling.saturating_mul(4));
    let receive_chunks = (usize::try_from(window_ceiling).unwrap_or(16 << 20) / RECEIVE_CHUNK).max(32);

    let limits = Limits {
        admission: AdmissionLimits {
            pending: 128,
            identities: MAX_MESH_PEERS,
            connections: MAX_MESH_PEERS.saturating_mul(2),
            per_identity: 2,
        },
        streams_per_connection: MAX_BIDI_STREAMS,
        stream_credit: StreamCredit::Fixed,
        ask_queue: AskQueue::Table,
        exchanges: 512,
        lanes_per_peer: LANES_PER_PEER,
        lane_window: LANE_WINDOW,
        max_head,
        window_ceiling,
        serve_period: REQUEST_WAIT,
        idle_timeout: IDLE_TIMEOUT,
        keep_alive: Some(KEEP_ALIVE),
        max_responses: 128,
        receive_chunks,
        retry_bytes: None,
        acknowledgement: Acknowledgement::Replies,
        fec_window: None,
    };

    let config = TransportConfig {
        tls,
        role: PeerRole::Initiator,
        limits,
        congestion: congestion::Congestion::default(),
    };
    let book = P2pBook::new(by_fp);
    let now = shard_instant();
    let dial_breaker_template = CircuitBreaker::new(P2P_DIAL_BREAKER_CONFIG)
        .map_err(|e| anyhow::anyhow!("create p2p dial circuit breaker: {e}"))?;
    let fail_slow = FailSlowGrader::new(crate::net::FAIL_SLOW_CONFIG, now)
        .map_err(|e| anyhow::anyhow!("create p2p fail-slow grader: {e}"))?;
    let endpoint = Endpoint::<P2pClasses, Fixed, P2pBook>::new(
        config,
        Fixed::new(budget_bytes, 64),
        book,
        now,
    )
    .map_err(|e| anyhow::anyhow!("create p2p hyper-transport endpoint: {e:?}"))?;

    let io = Io { batch: BATCH };
    let driver = Driver::bind(endpoint, bind, io)
        .map_err(|e| anyhow::anyhow!("bind p2p hyper-transport socket {bind}: {e}"))?;
    let local_addr = driver
        .local_addr()
        .map_err(|e| anyhow::anyhow!("p2p hyper-transport local_addr: {e}"))?;

    let plane_bind = SocketAddr::new(bind.ip(), 0);
    let plane_socket = PlaneSocket::bind(plane_bind, io)
        .map_err(|e| anyhow::anyhow!("bind p2p hyper-datagram plane socket {plane_bind}: {e}"))?;
    let plane_addr = plane_socket
        .local_addr()
        .map_err(|e| anyhow::anyhow!("p2p hyper-datagram plane local_addr: {e}"))?;
    let plane_advertised: Vec<SocketAddr> =
        p2p_advertised_addrs(plane_addr).into_iter().filter_map(|s| s.parse().ok()).collect();

    let plane = DatagramPlane::new(
        local_id,
        PlaneLimits {
            max_peers: MAX_MESH_PEERS,
            epochs_per_peer: PLANE_EPOCHS_PER_PEER,
            window_limit: DEFAULT_WIDTH,
        },
    )
    .map_err(|e| anyhow::anyhow!("create hyper-datagram Plane: {e:?}"))?;

    // Open `heartbeat::Plane` on all platforms (Linux, macOS, Windows): uses kernel receive
    // timestamps when available (Linux/macOS real UDP sockets) lifted onto `shard_clock_ns()`,
    // and monotonic `shard_clock_ns()` software timestamps otherwise (Windows / virtual sockets)
    // so dead-peer detection stays responsive without stalling for 90s.
    let liveness = state_dir
        .map(|dir| super::heartbeat::Plane::open(dir, local_name, &wake))
        .transpose()?;
    let liveness_disk_sub = liveness.as_ref().and_then(|lp| {
        let (shared_weak, _) = lp.incarnation();
        let shared = shared_weak.upgrade()?;
        let sub_tx = cmd_tx.clone();
        let sub_wake = Arc::clone(&wake);
        Some(shared.subscribe(Arc::new(move |ev| {
            let crate::liveness::Event::Change(change) = ev else {
                return;
            };
            match change {
                hyper_liveness::Change::DiskSlow { peer, .. } => {
                    let _ = sub_tx.try_send(Cmd::PeerDiskSlow { peer, slow: true });
                    sub_wake.notify();
                }
                hyper_liveness::Change::DiskCaughtUp { peer, .. } => {
                    let _ = sub_tx.try_send(Cmd::PeerDiskSlow { peer, slow: false });
                    sub_wake.notify();
                }
                _ => {}
            }
        })))
    });

    Ok(P2pDriver {
        local_id,
        local_addr,
        plane_addr,
        plane_advertised,
        last_rx_ns: 0,
        driver,
        plane_socket,
        plane,
        fence: PeerEpochFence::default(),
        outbox: ConvoRaftOutbox::new(usize::try_from(window_ceiling).unwrap_or(16 << 20)),
        outbound_shedder: P2pOutboundShedder::default(),
        load_shedding_enabled,
        last_pressure_seq: crate::headroom::pressure().seq,
        last_overload_level: crate::overload::max_level(),
        dial_breaker_template,
        fail_slow,
        fail_slow_suspect: 0,
        fail_slow_drain: 0,
        next_fail_slow_sample: None,
        liveness,
        _liveness_disk_sub: liveness_disk_sub,
        peers: HashMap::new(),
        name_to_id: HashMap::new(),
        caps_by_name: HashMap::new(),
        outbound_exchanges: HashMap::new(),
        stopping,
        connected_peers,
        plane_ready_peers,
        starts,
        failed_until,
        degraded_peers,
        peer_path_degraded,
        peer_disk_slow,
        cas_provider,
        cas_transfers: HashMap::new(),
        next_cas_transfer_id: 1,
        cas_outbound_slices: VecDeque::new(),
        cas_outbound_bytes: 0,
        cas_reads_inflight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        cas_budget_retry: None,
        incoming,
        plane_sent_datagrams,
        #[cfg(test)]
        test_counters,
        cmd_rx,
        cmd_tx,
        wake,
        harness_send,
        convo_raft,
        scratch: Vec::with_capacity(2048),
        established_buf: Vec::new(),
        pending_peers_buf: Vec::new(),
        sealed_buf: Vec::new(),
        refused_buf: Vec::new(),
    })
}

enum StepWake {
    Transport(TransportEvent<P2pClasses>),
    Plane(Vec<(PeerId, SocketAddr, u64, Vec<u8>)>),
    Cmd,
    Timer,
    Stopped,
}

impl P2pDriver {
    /// Unified host monotonic clock matching `crate::liveness::Shared::now_ns()` so
    /// `heartbeat::Plane::drive` deadlines never diverge from `self.shared.now_ns()`.
    fn now_ns(&self) -> u64 {
        hyper_rt::machine::clock::shard_clock_ns()
    }

    async fn run(&mut self) {
        loop {
            #[cfg(test)]
            self.test_counters.driver_turns.fetch_add(1, Ordering::Relaxed);
            if self.stopping.load(Ordering::Acquire) {
                let now_ns = self.now_ns();
                if let Some(lp) = &mut self.liveness {
                    lp.drive(now_ns, true);
                    let _ = lp.queue_into_plane(&mut self.plane);
                    self.flush_plane(shard_instant());
                }
                let _ = self.driver.flush();
                break;
            }

            let now = shard_instant();
            self.sync_outbound_shedder(now);
            self.drain_cmds(now);
            self.check_dial_timeouts(now);
            self.poll_fail_slow(now);
            // Flush liveness heartbeats and `ConvoRaftOutbox` BEFORE bulk P2P CAS so consensus
            // traffic NEVER starves behind bulk chunk transfers (P1 #4).
            self.drive_liveness_and_flush(now);
            self.poll_cas_transfers(now);
            self.drain_cas_outbound(now);
            let _ = self.driver.flush();

            if self.stopping.load(Ordering::Acquire) {
                continue;
            }

            let woke = self.next_wake(now).await;
            match woke {
                StepWake::Stopped => {
                    if self.stopping.load(Ordering::Acquire) {
                        continue;
                    }
                    break;
                }
                StepWake::Transport(first) => {
                    let now = shard_instant();
                    self.handle_transport_event(first, now);
                    while let Some(ev) = self.driver.endpoint().poll_event() {
                        self.handle_transport_event(ev, now);
                    }
                }
                StepWake::Plane(messages) => {
                    for (sender, from_addr, stamp, msg) in messages {
                        self.handle_plane_message(sender, from_addr, stamp, &msg);
                    }
                }
                StepWake::Cmd | StepWake::Timer => {}
            }
        }
    }

    async fn next_wake(&mut self, now: Instant) -> StepWake {
        let due = self.next_deadline();
        let wait_ns = due.map(|d| u64::try_from(d.saturating_duration_since(now).as_nanos()).unwrap_or(u64::MAX));

        let P2pDriver {
            driver,
            plane_socket,
            plane,
            fence,
            wake,
            stopping,
            last_rx_ns,
            last_pressure_seq,
            last_overload_level,
            ..
        } = self;
        let seen_pressure_seq = *last_pressure_seq;
        let seen_overload_level = *last_overload_level;
        let kernel_stamps = plane_socket.stats().kernel_stamps;
        let mut arrived: Vec<(PeerId, SocketAddr, u64, Vec<u8>)> = Vec::new();
        let outcome = {
            let mut ev_fut = pin!(driver.event());
            let mut plane_fut = pin!(plane_socket.receive(plane, fence, |arrival, result| {
                if let Ok(opened) = result {
                    let shard_now_ns = hyper_rt::registry::with_current(|ctx| ctx.now_ns()).unwrap_or(0);
                    let host_clock_ns = hyper_rt::machine::clock::shard_clock_ns();
                    let stamp = resolve_rx_stamp(kernel_stamps, arrival.at_ns, shard_now_ns, host_clock_ns, last_rx_ns);
                    for msg in opened.messages() {
                        arrived.push((opened.sender, arrival.from, stamp, msg.to_vec()));
                    }
                }
            }));
            let mut wake_fut = pin!(wake.notified());
            let mut strain_fut = pin!(crate::overload::strain_changed().listen());
            let mut pressure_fut = pin!(crate::headroom::pressure_changed());
            let mut timer_fut = wait_ns.map(sleep);

            poll_fn(|cx| {
                if stopping.load(Ordering::Acquire) {
                    return Poll::Ready(Some(StepWake::Stopped));
                }
                if crate::overload::max_level() != seen_overload_level
                    || crate::headroom::pressure().seq != seen_pressure_seq
                {
                    return Poll::Ready(Some(StepWake::Cmd));
                }
                if wake_fut.as_mut().poll(cx).is_ready()
                    || strain_fut.as_mut().poll(cx).is_ready()
                    || pressure_fut.as_mut().poll(cx).is_ready()
                {
                    return Poll::Ready(Some(StepWake::Cmd));
                }
                if let Poll::Ready(res) = ev_fut.as_mut().poll(cx) {
                    return match res {
                        Ok(ev) => Poll::Ready(Some(StepWake::Transport(ev))),
                        Err(_) => Poll::Ready(Some(StepWake::Stopped)),
                    };
                }
                if let Poll::Ready(res) = plane_fut.as_mut().poll(cx) {
                    return match res {
                        Ok(_) => Poll::Ready(None),
                        Err(_) => Poll::Ready(Some(StepWake::Stopped)),
                    };
                }
                if let Some(t) = timer_fut.as_mut()
                    && std::pin::Pin::new(t).poll(cx).is_ready()
                {
                    return Poll::Ready(Some(StepWake::Timer));
                }
                Poll::Pending
            })
            .await
        };
        outcome.unwrap_or(StepWake::Plane(arrived))
    }

    fn next_deadline(&self) -> Option<Instant> {
        let liveness_due = self.liveness.as_ref().and_then(super::heartbeat::Plane::deadline);
        let dial_due = self.peers.values().filter_map(|p| p.dialing_until).min();
        let cas_due = self.cas_transfers.values().map(|t| t.next_check).min();
        [
            liveness_due,
            dial_due,
            cas_due,
            self.cas_budget_retry,
            self.next_fail_slow_sample,
            self.outbound_shedder.expiry(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn sync_outbound_shedder(&mut self, now: Instant) {
        let overload_level = crate::overload::max_level();
        let pressure = crate::headroom::pressure();
        self.last_overload_level = overload_level;
        self.last_pressure_seq = pressure.seq;
        let stage = p2p_shed_stage(
            crate::overload::enabled(),
            overload_level,
            self.load_shedding_enabled.load(Ordering::Acquire),
            pressure,
        );
        self.outbound_shedder.sync(stage, now);
    }

    fn sync_peer_degraded_flags(&self, name: &str, path_degraded: bool, disk_slow: bool, degraded: bool) {
        {
            let mut set = self.peer_path_degraded.lock();
            if path_degraded {
                set.insert(name.to_owned());
            } else {
                set.remove(name);
            }
        }
        {
            let mut set = self.peer_disk_slow.lock();
            if disk_slow {
                set.insert(name.to_owned());
            } else {
                set.remove(name);
            }
        }
        {
            let mut set = self.degraded_peers.lock();
            if degraded {
                set.insert(name.to_owned());
            } else {
                set.remove(name);
            }
        }
    }

    fn apply_fail_slow_grade(&mut self, peer: PeerId, new_grade: FailSlowGrade) {
        let transition = {
            let Some(state) = self.peers.get_mut(&peer) else {
                return;
            };
            let prev = state.fail_slow_grade;
            if prev == new_grade {
                return;
            }
            state.fail_slow_grade = new_grade;
            (prev, state.name.clone(), state.path_degraded, state.disk_slow, state.is_degraded())
        };
        let (prev, name, path_degraded, disk_slow, degraded) = transition;
        match prev {
            FailSlowGrade::Suspect => {
                self.fail_slow_suspect = self.fail_slow_suspect.saturating_sub(1);
                atomic_sub_sat(&P2P_FAIL_SLOW_SUSPECT_PEERS, 1);
            }
            FailSlowGrade::Drain => {
                self.fail_slow_drain = self.fail_slow_drain.saturating_sub(1);
                atomic_sub_sat(&P2P_FAIL_SLOW_DRAIN_PEERS, 1);
            }
            FailSlowGrade::Healthy => {}
        }
        match new_grade {
            FailSlowGrade::Suspect => {
                self.fail_slow_suspect = self.fail_slow_suspect.saturating_add(1);
                P2P_FAIL_SLOW_SUSPECT_PEERS.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(peer = %name, ?prev, grade = ?new_grade, "direct P2P peer graded fail-slow suspect");
            }
            FailSlowGrade::Drain => {
                self.fail_slow_drain = self.fail_slow_drain.saturating_add(1);
                P2P_FAIL_SLOW_DRAIN_PEERS.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(peer = %name, ?prev, grade = ?new_grade, "direct P2P peer graded fail-slow drain; deprioritizing");
            }
            FailSlowGrade::Healthy => {
                tracing::info!(peer = %name, ?prev, "direct P2P peer recovered from fail-slow");
            }
        }
        P2P_FAIL_SLOW_TRANSITIONS.fetch_add(1, Ordering::Relaxed);
        self.sync_peer_degraded_flags(&name, path_degraded, disk_slow, degraded);
    }

    fn poll_fail_slow(&mut self, now: Instant) {
        let any_connected = self.peers.values().any(|p| p.connected_epoch.is_some());
        if !any_connected {
            self.next_fail_slow_sample = None;
            return;
        }
        if self.next_fail_slow_sample.is_some_and(|due| now < due) {
            return;
        }
        self.next_fail_slow_sample = Some(now + P2P_FAIL_SLOW_SAMPLE_INTERVAL);

        let samples: Vec<(PeerId, Duration)> = self
            .peers
            .iter()
            .filter(|(_, st)| st.connected_epoch.is_some())
            .filter_map(|(&id, _)| self.driver.endpoint().path(id).map(|p| (id, p.rtt)))
            .filter(|(_, rtt)| !rtt.is_zero())
            .collect();
        for &(id, rtt) in &samples {
            let _ = self.fail_slow.record(id, rtt, now);
        }
        let _ = self.fail_slow.evaluate(now);

        let peer_ids: Vec<PeerId> = self.peers.keys().copied().collect();
        for id in peer_ids {
            let grade = self.fail_slow.grade(id).unwrap_or(FailSlowGrade::Healthy);
            self.apply_fail_slow_grade(id, grade);
        }
    }

    fn drain_cmds(&mut self, now: Instant) {
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            self.on_cmd(cmd, now);
        }
    }

    fn on_cmd(&mut self, cmd: Cmd, now: Instant) {
        match cmd {
            Cmd::UpdatePeers(entries) => {
                if let Some(lp) = &mut self.liveness {
                    lp.directory(&entries);
                    lp.set_peer_caps(&self.caps_by_name);
                }
                self.driver.endpoint().directory_mut().update(&entries);
                let mut seen_ids = HashSet::with_capacity(entries.len());
                self.name_to_id.clear();
                let dial_breaker_template = self.dial_breaker_template;
                for entry in entries {
                    let id = node_id(&entry.name);
                    seen_ids.insert(id);
                    self.name_to_id.insert(entry.name.clone(), id);
                    let caps = self.caps_by_name.get(&entry.name).copied().unwrap_or_default();
                    let state = self.peers.entry(id).or_insert_with(|| {
                        PeerState::new(entry.name.clone(), Vec::new(), caps, dial_breaker_template)
                    });
                    state.name = entry.name;
                    state.caps = caps;
                    if state.addrs != entry.addrs {
                        state.addrs = entry.addrs;
                        state.addr_cursor = 0;
                        state.dial_attempts = 0;
                        state.dial_breaker.reset();
                        state.dial_probe_inflight = false;
                        self.failed_until.lock().remove(&state.name);
                    }
                    if state.connected_epoch.is_none() && (state.addrs.is_empty() || !state.caps.transport_v1) {
                        state.cancel_dial_probe();
                        let name = state.name.clone();
                        state.fail_pending_harness(&format!("direct QUIC peer {name} has no eligible direct transport"));
                    }
                }
                let removed: Vec<PeerId> =
                    self.peers.keys().copied().filter(|id| !seen_ids.contains(id)).collect();
                for id in removed {
                    self.remove_peer(id, now);
                }
            }
            Cmd::UpdateCaps(caps) => {
                self.caps_by_name = caps;
                if let Some(lp) = &mut self.liveness {
                    lp.set_peer_caps(&self.caps_by_name);
                }
                let mut ready_updates = Vec::with_capacity(self.peers.len());
                {
                    let mut ready = self.plane_ready_peers.lock();
                    for (&id, state) in &mut self.peers {
                        state.caps = self.caps_by_name.get(&state.name).copied().unwrap_or_default();
                        let is_ready = state.datagram_ready();
                        if !is_ready {
                            ready.remove(&state.name);
                        } else {
                            ready.insert(state.name.clone());
                        }
                        ready_updates.push((id, is_ready));
                        if !state.caps.transport_v1 && state.connected_epoch.is_none() {
                            state.cancel_dial_probe();
                            let name = state.name.clone();
                            state.fail_pending_harness(&format!("direct QUIC peer {name} does not support p2p-transport-v1"));
                        }
                    }
                }
                if let Some(lp) = &mut self.liveness {
                    for (id, is_ready) in ready_updates {
                        lp.set_peer_plane_ready(id, is_ready);
                    }
                }
            }
            Cmd::WarmPeer(peer) => {
                self.ensure_connected(&peer, now);
            }
            Cmd::ReapCanceled(peer) => {
                if let Some(&id) = self.name_to_id.get(&peer)
                    && let Some(state) = self.peers.get_mut(&id)
                {
                    state.pending_harness.retain(|p| !p.reply.is_canceled());
                }
            }
            Cmd::SendHarness { peer, head, reply } => {
                let Some(&id) = self.name_to_id.get(&peer) else {
                    let _ = reply.send(Err(DirectSendErr::PreSend(format!("unknown direct QUIC peer {peer}"))));
                    return;
                };
                let (connected, can_dial, reason) = match self.peers.get(&id) {
                    Some(p) if p.connected_epoch.is_some() => (true, false, ""),
                    Some(p) if !p.caps.transport_v1 => (false, false, "peer does not support p2p-transport-v1"),
                    Some(p) if p.addrs.is_empty() => (false, false, "peer has no direct QUIC addresses"),
                    Some(_) => (false, true, ""),
                    None => (false, false, "unknown direct QUIC peer"),
                };
                if connected {
                    self.open_harness_exchange(id, head, reply, now);
                } else if !can_dial {
                    let _ = reply.send(Err(DirectSendErr::PreSend(format!(
                        "direct QUIC send to {peer} refused: {reason}"
                    ))));
                } else {
                    if let Some(state) = self.peers.get_mut(&id) {
                        state.pending_harness.push_back(PendingHarness { head, reply });
                    }
                    self.ensure_connected(&peer, now);
                }
            }
            Cmd::SendConvoRaft { peer, session, bytes } => {
                let Some(&id) = self.name_to_id.get(&peer) else {
                    return;
                };
                let (mtu, dg_ready, connected) = match self.peers.get(&id) {
                    Some(p) => (p.path_mtu, p.datagram_ready(), p.connected_epoch.is_some()),
                    None => return,
                };
                let _ = self.outbox.enqueue(id, session, bytes, mtu, dg_ready);
                if !connected {
                    self.ensure_connected(&peer, now);
                }
            }
            Cmd::ExchangeReply { exchange, reply_json } => {
                let ep = self.driver.endpoint();
                if ep.reply(exchange, &reply_json, None).is_ok() {
                    ep.end(exchange);
                } else {
                    ep.refuse_exchange(exchange, TransportRefusal::Closed);
                }
            }
            Cmd::FetchCasChunk { peer, digest, repo, scope, reply } => {
                if repo.is_empty() || scope.is_empty() || self.cas_transfers.len() >= MAX_CAS_TRANSFERS {
                    let _ = reply.send(None);
                    return;
                }
                let Some(&id) = self.name_to_id.get(&peer) else {
                    let _ = reply.send(None);
                    return;
                };
                let (speaks, connected) = match self.peers.get(&id) {
                    Some(p) => (p.caps.transport_v1 && p.caps.cas_chunks_v1, p.connected_epoch.is_some()),
                    None => (false, false),
                };
                if !speaks {
                    let _ = reply.send(None);
                    return;
                }
                if !connected {
                    // Warm the direct link in the background; caller falls back to server Blobs immediately.
                    self.ensure_connected(&peer, now);
                    let _ = reply.send(None);
                    return;
                }
                let transfer_id = self.next_cas_transfer_id;
                self.next_cas_transfer_id = self.next_cas_transfer_id.wrapping_add(1).max(1);
                let reassembler = CasChunkReassembler::new(transfer_id, digest, repo, scope, now);
                let Ok(encoded) = encode_cas_chunk_frame(&reassembler.initial_request()) else {
                    let _ = reply.send(None);
                    return;
                };
                if !self.enqueue_cas_outbound(id, encoded) {
                    let _ = reply.send(None);
                    return;
                }
                self.cas_transfers.insert(
                    transfer_id,
                    ActiveCasTransfer { peer: id, reassembler, reply, next_check: now + CAS_STALL_RETRANSMIT },
                );
            }
            Cmd::CasChunkReady { peer, frames } => {
                if !self.peers.get(&peer).is_some_and(|p| p.caps.cas_chunks_v1 && p.connected_epoch.is_some()) {
                    return;
                }
                // Admit all slices of a response atomically (never partially drop mid-chunk slices).
                let total_bytes: usize = frames.iter().map(Vec::len).fold(0usize, usize::saturating_add);
                if !self.can_fit_cas_outbound(peer, frames.len(), total_bytes) {
                    return;
                }
                for frame in frames {
                    if !self.enqueue_cas_outbound(peer, frame) {
                        break;
                    }
                }
            }
            Cmd::PeerDiskSlow { peer, slow } => {
                let updated = self.peers.get_mut(&peer).and_then(|state| {
                    if state.disk_slow == slow {
                        return None;
                    }
                    state.disk_slow = slow;
                    Some((state.name.clone(), state.path_degraded, state.disk_slow, state.is_degraded()))
                });
                if let Some((name, path_degraded, disk_slow, degraded)) = updated {
                    if slow {
                        P2P_DISK_SLOW_EVENTS.fetch_add(1, Ordering::Relaxed);
                        tracing::warn!(
                            peer = %name,
                            "direct P2P peer reported DiskSlow; deprioritizing without dropping live connection"
                        );
                    } else {
                        tracing::info!(peer = %name, "direct P2P peer disk caught up");
                    }
                    self.sync_peer_degraded_flags(&name, path_degraded, disk_slow, degraded);
                }
            }
        }
    }

    fn peer_cas_outbound_usage(&self, peer: PeerId) -> (usize, usize) {
        let mut peer_slices = 0usize;
        let mut peer_bytes = 0usize;
        for (p, f) in &self.cas_outbound_slices {
            if *p == peer {
                peer_slices = peer_slices.saturating_add(1);
                peer_bytes = peer_bytes.saturating_add(f.len());
            }
        }
        (peer_slices, peer_bytes)
    }

    /// Backpressure inbound chunk reads once a peer's or global outbound queue is over half full so
    /// in-flight `CHUNK_CONCURRENCY = 6` responses finish without mid-chunk slice drops (P1 #4).
    fn has_cas_read_headroom(&self, peer: PeerId) -> bool {
        let (peer_slices, peer_bytes) = self.peer_cas_outbound_usage(peer);
        peer_slices < MAX_CAS_OUTBOUND_PEER_SLICES / 2
            && peer_bytes < MAX_CAS_OUTBOUND_PEER_BYTES / 2
            && self.cas_outbound_slices.len() < MAX_CAS_OUTBOUND_SLICES / 2
            && self.cas_outbound_bytes < MAX_CAS_OUTBOUND_BYTES / 2
    }

    fn can_fit_cas_outbound(&self, peer: PeerId, add_slices: usize, add_bytes: usize) -> bool {
        if self.cas_outbound_slices.len().saturating_add(add_slices) > MAX_CAS_OUTBOUND_SLICES
            || self.cas_outbound_bytes.saturating_add(add_bytes) > MAX_CAS_OUTBOUND_BYTES
        {
            return false;
        }
        let (peer_slices, peer_bytes) = self.peer_cas_outbound_usage(peer);
        peer_slices.saturating_add(add_slices) <= MAX_CAS_OUTBOUND_PEER_SLICES
            && peer_bytes.saturating_add(add_bytes) <= MAX_CAS_OUTBOUND_PEER_BYTES
    }

    fn enqueue_cas_outbound(&mut self, peer: PeerId, frame: Vec<u8>) -> bool {
        let len = frame.len();
        if !self.can_fit_cas_outbound(peer, 1, len) {
            return false;
        }
        self.cas_outbound_bytes = self.cas_outbound_bytes.saturating_add(len);
        self.cas_outbound_slices.push_back((peer, frame));
        true
    }

    fn drop_cas_peer(&mut self, id: PeerId) {
        self.cas_outbound_slices.retain(|(p, f)| {
            if *p == id {
                self.cas_outbound_bytes = self.cas_outbound_bytes.saturating_sub(f.len());
                false
            } else {
                true
            }
        });
        let dropped_cas: Vec<u64> = self.cas_transfers.iter().filter_map(|(&tid, t)| (t.peer == id).then_some(tid)).collect();
        for tid in dropped_cas {
            if let Some(t) = self.cas_transfers.remove(&tid) {
                let _ = t.reply.send(None);
            }
        }
    }

    fn poll_cas_transfers(&mut self, now: Instant) {
        let mut finish: Vec<(u64, Option<Vec<u8>>)> = Vec::new();
        let mut retry_frames: Vec<(PeerId, Vec<u8>)> = Vec::new();
        for (&tid, transfer) in &mut self.cas_transfers {
            if transfer.reply.is_canceled() {
                finish.push((tid, None));
                continue;
            }
            if now < transfer.next_check {
                continue;
            }
            match transfer.reassembler.poll_retransmit(now, CAS_STALL_RETRANSMIT) {
                Some(RetransmitAction::Retry(req)) => {
                    if let Ok(encoded) = encode_cas_chunk_frame(&req) {
                        retry_frames.push((transfer.peer, encoded));
                        transfer.next_check = now + CAS_STALL_RETRANSMIT;
                    } else {
                        finish.push((tid, None));
                    }
                }
                Some(RetransmitAction::Fallback(_)) => {
                    finish.push((tid, None));
                }
                None => {
                    transfer.next_check = now + CAS_STALL_RETRANSMIT;
                }
            }
        }
        for (peer, frame) in retry_frames {
            let _ = self.enqueue_cas_outbound(peer, frame);
        }
        for (tid, out) in finish {
            if let Some(t) = self.cas_transfers.remove(&tid) {
                let _ = t.reply.send(out);
            }
        }
    }

    fn drain_cas_outbound(&mut self, now: Instant) {
        self.cas_budget_retry = None;
        let count = self.cas_outbound_slices.len();
        let mut hit_budget = false;
        let shed_bulk = self.outbound_shedder.decide(P2pClass::SnapshotBulk, now) == ShedDecision::Shed;
        for _ in 0..count {
            let Some((peer, frame)) = self.cas_outbound_slices.pop_front() else {
                break;
            };
            let len = frame.len();
            self.cas_outbound_bytes = self.cas_outbound_bytes.saturating_sub(len);
            let (speaks, snap_full, connected) = match self.peers.get(&peer) {
                Some(p) => (p.caps.cas_chunks_v1, p.snap_lane_full, p.connected_epoch.is_some()),
                None => continue,
            };
            if !speaks || !connected {
                continue;
            }
            if shed_bulk {
                // Outbound-only Stage-1 shedding drops bulk CAS chunks immediately without
                // requeue spin; callers fall back cleanly via stall/retransmit timeout.
                P2P_OUTBOUND_SHED_FRAMES.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            if snap_full {
                self.cas_outbound_bytes = self.cas_outbound_bytes.saturating_add(len);
                self.cas_outbound_slices.push_back((peer, frame));
                continue;
            }
            match self.driver.endpoint().send_frame_at(now, peer, LANE_SNAPSHOT_BULK, P2pKind::CasChunk, &frame) {
                Ok(()) => {}
                Err(TransportRefusal::LaneFull) => {
                    if let Some(state) = self.peers.get_mut(&peer) {
                        state.snap_lane_full = true;
                    }
                    self.cas_outbound_bytes = self.cas_outbound_bytes.saturating_add(len);
                    self.cas_outbound_slices.push_back((peer, frame));
                    continue;
                }
                Err(TransportRefusal::Budget) => {
                    // Budget is transient pacing, NOT a lane-full latch (no `Event::LaneRoom`
                    // wakes it). Re-queue for a short retry tick and keep draining other peers.
                    hit_budget = true;
                    self.cas_outbound_bytes = self.cas_outbound_bytes.saturating_add(len);
                    self.cas_outbound_slices.push_back((peer, frame));
                    continue;
                }
                Err(TransportRefusal::Busy) => {
                    // Shed cleanly on explicit transport Busy refusal without warning spam.
                    P2P_OUTBOUND_SHED_FRAMES.fetch_add(1, Ordering::Relaxed);
                }
                Err(_) => {}
            }
        }
        if hit_budget {
            self.cas_budget_retry = Some(now + CAS_BUDGET_RETRY_DELAY);
        }
    }

    fn remove_peer(&mut self, id: PeerId, now: Instant) {
        if let Some(mut state) = self.peers.remove(&id) {
            state.cancel_dial_probe();
            match state.fail_slow_grade {
                FailSlowGrade::Suspect => {
                    self.fail_slow_suspect = self.fail_slow_suspect.saturating_sub(1);
                    atomic_sub_sat(&P2P_FAIL_SLOW_SUSPECT_PEERS, 1);
                }
                FailSlowGrade::Drain => {
                    self.fail_slow_drain = self.fail_slow_drain.saturating_sub(1);
                    atomic_sub_sat(&P2P_FAIL_SLOW_DRAIN_PEERS, 1);
                }
                FailSlowGrade::Healthy => {}
            }
            self.connected_peers.lock().remove(&state.name);
            self.plane_ready_peers.lock().remove(&state.name);
            self.failed_until.lock().remove(&state.name);
            self.degraded_peers.lock().remove(&state.name);
            self.peer_path_degraded.lock().remove(&state.name);
            self.peer_disk_slow.lock().remove(&state.name);
            let name = state.name.clone();
            state.fail_pending_harness(&format!("peer {name} removed from directory"));
        }
        self.fail_slow.remove_peer(id);
        if let Some(lp) = &mut self.liveness {
            lp.set_peer_plane_ready(id, false);
        }
        self.plane.remove_peer(id);
        self.fence.min_admitted.remove(&id);
        self.outbox.forget_peer(id);
        self.drop_cas_peer(id);
        self.driver.endpoint().disconnect(now, id);
    }

    fn ensure_connected(&mut self, peer: &str, now: Instant) {
        let Some(&id) = self.name_to_id.get(peer) else {
            return;
        };
        {
            let Some(state) = self.peers.get_mut(&id) else {
                return;
            };
            if state.connected_epoch.is_some() || state.dialing_until.is_some() {
                return;
            }
            if !state.caps.transport_v1 {
                state.fail_pending_harness(&format!("direct QUIC peer {peer} does not support p2p-transport-v1"));
                return;
            }
            if state.addrs.is_empty() {
                state.fail_pending_harness(&format!("direct QUIC peer {peer} has no direct addresses"));
                return;
            }
            match state.dial_breaker.allow(now) {
                Ok(()) => {
                    state.dial_probe_inflight = true;
                    state.dial_attempts = 0;
                }
                Err(BreakerRefusal::Open { retry_at, .. }) => {
                    self.failed_until.lock().insert(state.name.clone(), retry_at);
                    state.fail_pending_harness(&format!("direct QUIC peer {peer} dial circuit breaker open"));
                    return;
                }
                Err(BreakerRefusal::ProbeLimitReached { .. }) => {
                    state.fail_pending_harness(&format!("direct QUIC peer {peer} dial probe already in flight"));
                    return;
                }
            }
        }
        self.dial_next_addr(id, now, &format!("direct QUIC dial to {peer} failed"));
    }

    /// Step across advertised addresses for `id` with a bounded per-address dial slice, entering
    /// jittered circuit-breaker cooldown and failing pending requests with [`DirectSendErr::PreSend`]
    /// only once every candidate address in this cycle has failed.
    fn dial_next_addr(&mut self, id: PeerId, now: Instant, last_reason: &str) {
        let mut reason = last_reason.to_owned();
        loop {
            let next = {
                let Some(state) = self.peers.get_mut(&id) else {
                    return;
                };
                if state.connected_epoch.is_some() {
                    state.dialing_until = None;
                    state.dial_attempts = 0;
                    state.cancel_dial_probe();
                    return;
                }
                if !state.caps.transport_v1 || !state.has_more_dial_addrs() {
                    None
                } else if let Some(addr) = state.next_dial_addr() {
                    let max_attempts = state.max_dial_attempts();
                    state.dial_attempts = state.dial_attempts.saturating_add(1);
                    let slice = per_addr_dial_timeout(max_attempts, DIAL_TIMEOUT);
                    state.dialing_until = Some(now + slice);
                    Some((addr, state.name.clone()))
                } else {
                    None
                }
            };
            let Some((addr, peer_name)) = next else {
                if let Some(state) = self.peers.get_mut(&id) {
                    state.dialing_until = None;
                    state.dial_attempts = 0;
                    state.dial_probe_inflight = false;
                    state.dial_breaker.on_failure_jittered(now, rand::random::<u64>());
                    P2P_DIAL_BREAKER_TRIPS.fetch_add(1, Ordering::Relaxed);
                    let until = match state.dial_breaker.state(now) {
                        BreakerState::Open { until } => until,
                        BreakerState::Closed | BreakerState::HalfOpen { .. } => now + DIAL_TIMEOUT,
                    };
                    self.failed_until.lock().insert(state.name.clone(), until);
                    state.fail_pending_harness(&reason);
                }
                return;
            };
            match self.driver.endpoint().connect(now, id, addr) {
                Ok(()) => return,
                Err(err) => {
                    reason = format!("direct QUIC dial {peer_name} ({addr}) refused: {err:?}");
                    if let Some(state) = self.peers.get_mut(&id) {
                        state.dialing_until = None;
                    }
                }
            }
        }
    }

    /// Drain any queued endpoint events right after an intentional `disconnect(now, id)` while
    /// stepping across multi-homed addresses, discarding the synthetic `Unreachable` emitted for
    /// the abandoned address so it cannot immediately abort the next address dial.
    fn disconnect_for_addr_step(&mut self, peer: PeerId, now: Instant) {
        self.driver.endpoint().disconnect(now, peer);
        while let Some(ev) = self.driver.endpoint().poll_event() {
            if matches!(ev, TransportEvent::Unreachable { peer: p, .. } if p == peer) {
                continue;
            }
            self.handle_transport_event(ev, now);
        }
    }

    fn check_dial_timeouts(&mut self, now: Instant) {
        let mut expired = Vec::new();
        for (&id, state) in &self.peers {
            if let Some(due) = state.dialing_until
                && now >= due
                && state.connected_epoch.is_none()
            {
                expired.push(id);
            }
        }
        for id in expired {
            let reason = if let Some(state) = self.peers.get_mut(&id) {
                state.dialing_until = None;
                format!("direct QUIC dial to {} timed out", state.name)
            } else {
                continue;
            };
            self.disconnect_for_addr_step(id, now);
            self.dial_next_addr(id, now, &reason);
        }
    }

    fn open_harness_exchange(
        &mut self,
        peer: PeerId,
        head: Vec<u8>,
        reply: oneshot::Sender<Result<P2pSendReply, DirectSendErr>>,
        now: Instant,
    ) {
        if reply.is_canceled() {
            return;
        }
        let Ok(deadline) = Progress::new(REQUEST_WAIT) else {
            let _ = reply.send(Err(DirectSendErr::PreSend("invalid progress deadline".into())));
            return;
        };
        match self.driver.endpoint().open(now, peer, P2pKind::HarnessSend, &head, None, deadline) {
            Ok(exchange) => {
                self.outbound_exchanges.insert(exchange, reply);
            }
            Err(err) => {
                let _ = reply.send(Err(DirectSendErr::PreSend(format!(
                    "direct QUIC open exchange refused: {err:?}"
                ))));
            }
        }
    }

    fn handle_transport_event(&mut self, event: TransportEvent<P2pClasses>, now: Instant) {
        match event {
            TransportEvent::Connected { peer, role, epoch } => {
                self.on_connected(peer, role, epoch, now);
            }
            TransportEvent::Frame { peer, lane, kind, frame } => {
                let data = frame.bytes().to_vec();
                self.driver.endpoint().release(frame);
                self.on_lane_frame(peer, lane, kind, &data, now);
            }
            TransportEvent::LaneRoom { peer, lane, .. } => {
                if let Some(state) = self.peers.get_mut(&peer) {
                    if lane == LANE_RAFT_CONTROL {
                        state.raft_control_lane_full = false;
                    } else if lane == LANE_RAFT_DATA {
                        state.data_lane_full = false;
                    } else if lane == LANE_SNAPSHOT_BULK {
                        state.snap_lane_full = false;
                    }
                }
            }
            TransportEvent::Request { exchange, peer, kind: P2pKind::HarnessSend, .. } => {
                self.on_harness_request(exchange, peer);
            }
            TransportEvent::Request { exchange, .. } => {
                self.driver.endpoint().refuse_exchange(exchange, TransportRefusal::Kind);
            }
            TransportEvent::Reply { exchange, .. } => {
                let parsed = self
                    .driver
                    .endpoint()
                    .head(exchange)
                    .ok_or_else(|| DirectSendErr::Uncertain("missing direct QUIC reply header".into()))
                    .and_then(|head| {
                        serde_json::from_slice::<P2pSendReply>(head).map_err(|e| {
                            DirectSendErr::Uncertain(format!("decode direct QUIC P2pSendReply: {e}"))
                        })
                    });
                self.driver.endpoint().end(exchange);
                if let Some(tx) = self.outbound_exchanges.remove(&exchange) {
                    let _ = tx.send(parsed);
                }
            }
            TransportEvent::Refused { exchange, refusal, by_peer } => {
                if let Some(tx) = self.outbound_exchanges.remove(&exchange) {
                    let _ = tx.send(Err(DirectSendErr::Uncertain(format!(
                        "direct QUIC exchange refused ({refusal:?}, by_peer={by_peer})"
                    ))));
                }
            }
            TransportEvent::Closed { peer, epoch, .. } => {
                let mut closed_active = false;
                let mut sync_flags: Option<(String, bool, bool, bool)> = None;
                if let Some(state) = self.peers.get_mut(&peer) {
                    state.live_conns.retain(|c| c.quic_epoch != epoch);
                    if state.connected_epoch == Some(epoch) {
                        closed_active = true;
                        state.connected_epoch = None;
                        state.installed_epoch = None;
                        state.epoch_sent = 0;
                        state.plane_addr = None;
                        state.raft_control_lane_full = false;
                        state.data_lane_full = false;
                        state.snap_lane_full = false;
                        state.path_degraded = false;
                        if state.dialing_until.is_none() {
                            state.cancel_dial_probe();
                        }
                        self.connected_peers.lock().remove(&state.name);
                        self.plane_ready_peers.lock().remove(&state.name);
                        sync_flags = Some((
                            state.name.clone(),
                            state.path_degraded,
                            state.disk_slow,
                            state.is_degraded(),
                        ));
                    } else if state.connected_epoch.is_none() && state.dialing_until.is_none() {
                        state.cancel_dial_probe();
                    }
                }
                if let Some((name, path_degraded, disk_slow, degraded)) = sync_flags {
                    self.sync_peer_degraded_flags(&name, path_degraded, disk_slow, degraded);
                }
                if closed_active {
                    self.fail_slow.remove_peer(peer);
                    self.apply_fail_slow_grade(peer, FailSlowGrade::Healthy);
                    if let Some(lp) = &mut self.liveness {
                        lp.set_peer_plane_ready(peer, false);
                    }
                    self.drop_cas_peer(peer);
                }
            }
            TransportEvent::Unreachable { peer, refusal } => {
                let reason = if let Some(state) = self.peers.get_mut(&peer) {
                    state.dialing_until = None;
                    if state.connected_epoch.is_none() {
                        Some(format!("direct QUIC peer {} unreachable ({refusal:?})", state.name))
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(reason) = reason {
                    self.disconnect_for_addr_step(peer, now);
                    self.dial_next_addr(peer, now, &reason);
                }
            }
            TransportEvent::Degrading { peer, epoch } => {
                let updated = self.peers.get_mut(&peer).and_then(|state| {
                    if state.connected_epoch != Some(epoch) || state.path_degraded {
                        return None;
                    }
                    state.path_degraded = true;
                    Some((state.name.clone(), state.path_degraded, state.disk_slow, state.is_degraded()))
                });
                if let Some((name, path_degraded, disk_slow, degraded)) = updated {
                    P2P_PATH_DEGRADING_EVENTS.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(
                        peer = %name,
                        epoch,
                        "direct P2P QUIC path degrading; deprioritizing without dropping live connection"
                    );
                    self.sync_peer_degraded_flags(&name, path_degraded, disk_slow, degraded);
                }
            }
            TransportEvent::Progressing { peer, epoch } => {
                let updated = self.peers.get_mut(&peer).and_then(|state| {
                    if state.connected_epoch != Some(epoch) || !state.path_degraded {
                        return None;
                    }
                    state.path_degraded = false;
                    Some((state.name.clone(), state.path_degraded, state.disk_slow, state.is_degraded()))
                });
                if let Some((name, path_degraded, disk_slow, degraded)) = updated {
                    P2P_PATH_PROGRESSING_EVENTS.fetch_add(1, Ordering::Relaxed);
                    tracing::info!(peer = %name, epoch, "direct P2P QUIC path progressing again");
                    self.sync_peer_degraded_flags(&name, path_degraded, disk_slow, degraded);
                }
            }
            TransportEvent::BodyReady { .. } | TransportEvent::Writable { .. } => {}
        }
    }

    fn on_connected(&mut self, peer: PeerId, role: PeerRole, epoch: u64, now: Instant) {
        let Some(peer_name) = self.driver.endpoint().directory().name_of(peer).map(str::to_owned) else {
            return;
        };
        let mut secret = [0u8; SECRET_BYTES];
        let mut conn_tag = [0u8; 8];
        let secret_ok = self
            .driver
            .endpoint()
            .export_keying_material(peer, EXPORTER_LABEL, b"", &mut secret)
            .is_ok();
        let tag_ok = self
            .driver
            .endpoint()
            .export_keying_material(peer, PLANE_BIND_LABEL, b"", &mut conn_tag)
            .is_ok();
        let path_mtu = self
            .driver
            .endpoint()
            .path(peer)
            .map_or(UNMEASURED_DATAGRAM_BYTES, |p| usize::from(p.max_datagram));
        self.established_buf.clear();
        self.driver.endpoint().established(&mut self.established_buf);

        let caps = self.caps_by_name.get(&peer_name).copied().unwrap_or_default();
        self.name_to_id.insert(peer_name.clone(), peer);
        let canonical = is_canonical_role(self.local_id, peer, role);
        let dial_breaker_template = self.dial_breaker_template;
        let ep = self.driver.endpoint();
        let state = self.peers.entry(peer).or_insert_with(|| {
            PeerState::new(peer_name.clone(), Vec::new(), caps, dial_breaker_template)
        });
        state.live_conns.retain(|c| c.quic_epoch != epoch && ep.connection_live(peer, c.quic_epoch));
        // Resolve the exact remote SocketAddr belonging to this newly established connection rather
        // than picking an arbitrary slot from `established_buf` when 2 connections coexist.
        let remote_addr = self
            .established_buf
            .iter()
            .filter(|(id, _)| *id == peer)
            .map(|(_, addr)| *addr)
            .find(|addr| !state.live_conns.iter().any(|c| c.remote_addr == Some(*addr)))
            .or_else(|| self.established_buf.iter().rev().find(|(id, _)| *id == peer).map(|(_, a)| *a));

        state.connected_epoch = Some(epoch);
        state.dialing_until = None;
        state.dial_attempts = 0;
        state.dial_probe_inflight = false;
        if matches!(state.dial_breaker.state(now), BreakerState::Open { .. }) {
            state.dial_breaker.reset();
        } else {
            state.dial_breaker.on_success();
        }
        state.path_mtu = path_mtu;
        state.raft_control_lane_full = false;
        state.data_lane_full = false;
        state.snap_lane_full = false;
        state.path_degraded = false;
        // Re-bind the datagram plane on every new QUIC epoch so a restarted peer immediately
        // switches to its new UDP port and fresh exporter keys (frames during the 1-RTT bind ride
        // QUIC LANE_RAFT_CONTROL / LANE_RAFT_DATA seamlessly onto the new connection). Keep all
        // live connections' secrets in `live_conns` so simultaneous mutual dials converge
        // deterministically.
        state.installed_epoch = None;
        state.epoch_sent = 0;
        state.plane_addr = None;
        let min_epoch = state.local_min_epoch;
        if secret_ok && tag_ok {
            state.live_conns.retain(|c| c.conn_tag != conn_tag);
            state.live_conns.push(LiveConn {
                quic_epoch: epoch,
                conn_tag,
                secret,
                sent_min_epoch: min_epoch,
                canonical,
                remote_addr,
                rekey: 0,
                pending_rekey: None,
            });
            while state.live_conns.len() > 2 {
                state.live_conns.remove(0);
            }
        }
        let degraded_snapshot = (state.path_degraded, state.disk_slow, state.is_degraded());
        let pending: Vec<PendingHarness> = state.pending_harness.drain(..).collect();

        self.sync_peer_degraded_flags(&peer_name, degraded_snapshot.0, degraded_snapshot.1, degraded_snapshot.2);
        self.connected_peers.lock().insert(peer_name.clone());
        self.plane_ready_peers.lock().remove(&peer_name);
        if let Some(lp) = &mut self.liveness {
            lp.set_peer_plane_ready(peer, false);
        }
        self.failed_until.lock().remove(&peer_name);
        if let Some(outbox) = self.starts.get().and_then(std::sync::Weak::upgrade) {
            outbox.linked(&peer_name);
        }

        // Send PlaneHello over LANE_CONTROL so both ends install the exact same shared epoch and
        // learn each other's dedicated UDP PlaneSocket port.
        if secret_ok && tag_ok {
            self.send_plane_hello(now, peer, conn_tag, min_epoch, 0);
        }

        for item in pending {
            self.open_harness_exchange(peer, item.head, item.reply, now);
        }
    }

    fn send_plane_hello(&mut self, now: Instant, peer: PeerId, conn_tag: [u8; 8], min_epoch: u32, rekey: u32) -> bool {
        self.plane_advertised =
            p2p_advertised_addrs(self.plane_addr).into_iter().filter_map(|s| s.parse().ok()).collect();
        let hello = PlaneHello {
            conn_tag,
            plane_port: self.plane_addr.port(),
            min_epoch,
            run: self.liveness.as_ref().map_or(0, super::heartbeat::Plane::local_run),
            plane_addrs: self.plane_advertised.clone(),
            rekey,
        };
        let Ok(encoded) = postcard::to_allocvec(&hello) else {
            return false;
        };
        self.driver
            .endpoint()
            .send_frame_at(now, peer, LANE_CONTROL, P2pKind::PlaneHello, &encoded)
            .is_ok()
    }

    fn on_lane_frame(&mut self, peer: PeerId, lane: u32, kind: P2pKind, data: &[u8], now: Instant) {
        match (lane, kind) {
            (LANE_CONTROL, P2pKind::PlaneHello) => {
                let Ok(hello) = postcard::from_bytes::<PlaneHello>(data) else {
                    return;
                };
                self.on_plane_hello(peer, hello, now);
            }
            (LANE_RAFT_CONTROL, P2pKind::RaftControl)
            | (LANE_RAFT_DATA, P2pKind::RaftData)
            | (LANE_SNAPSHOT_BULK, P2pKind::SnapshotBulk) => {
                #[cfg(test)]
                if lane == LANE_RAFT_CONTROL && kind == P2pKind::RaftControl {
                    self.test_counters.raft_control_rx.fetch_add(1, Ordering::Relaxed);
                }
                let Some(from) = self.peers.get(&peer).map(|p| p.name.clone()) else {
                    return;
                };
                let Some((session, raft)) = decode_lane_convo_raft(data) else {
                    return;
                };
                self.deliver_convo_raft(from, session, raft);
            }
            (LANE_SNAPSHOT_BULK, P2pKind::CasChunk) => {
                if !self.peers.get(&peer).is_some_and(|p| p.caps.cas_chunks_v1) {
                    return;
                }
                let Ok(frame) = decode_cas_chunk_frame(data) else {
                    return;
                };
                match frame {
                    CasChunkFrame::Request { transfer_id, digest, .. } => {
                        // Fail closed on legacy unscoped requests so cross-tenant chunks can never
                        // be served without verified `(repo, scope)` isolation (P1 #4).
                        if let Ok(encoded) = encode_cas_chunk_frame(&CasChunkFrame::NotFound { transfer_id, digest }) {
                            let _ = self.enqueue_cas_outbound(peer, encoded);
                        }
                    }
                    CasChunkFrame::ScopedRequest { transfer_id, digest, repo, scope, want_parts } => {
                        let Some(provider) = self.cas_provider.lock().clone() else {
                            if let Ok(encoded) = encode_cas_chunk_frame(&CasChunkFrame::NotFound { transfer_id, digest }) {
                                let _ = self.enqueue_cas_outbound(peer, encoded);
                            }
                            return;
                        };
                        // Gate dispatching new disk reads on peer & global outbound headroom so
                        // `Cmd::CasChunkReady` does not silently drop mid-chunk slices under load.
                        if !self.has_cas_read_headroom(peer) {
                            return;
                        }
                        // Bound concurrent disk reads and offload `provider(&digest, &repo, &scope)`
                        // + framing completely off the `kiln-p2p-net` event loop (AD-2 Blocker #5).
                        let inflight = Arc::clone(&self.cas_reads_inflight);
                        if inflight
                            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| (n < MAX_CAS_CONCURRENT_READS).then_some(n + 1))
                            .is_err()
                        {
                            return;
                        }
                        let tx = self.cmd_tx.clone();
                        let wake = Arc::clone(&self.wake);
                        crate::rt::spawn(async move {
                            struct InflightGuard(Arc<std::sync::atomic::AtomicUsize>);
                            impl Drop for InflightGuard {
                                fn drop(&mut self) {
                                    self.0.fetch_sub(1, Ordering::AcqRel);
                                }
                            }
                            let _guard = InflightGuard(inflight);
                            let frames = crate::rt::blocking(move || -> Vec<Vec<u8>> {
                                match provider(&digest, &repo, &scope) {
                                    Some(bytes) => split_cas_chunk(transfer_id, &digest, &bytes, &want_parts)
                                        .unwrap_or_default()
                                        .into_iter()
                                        .filter_map(|s| encode_cas_chunk_frame(&s).ok())
                                        .collect(),
                                    None => encode_cas_chunk_frame(&CasChunkFrame::NotFound { transfer_id, digest }).into_iter().collect(),
                                }
                            })
                            .await
                            .unwrap_or_default();
                            if !frames.is_empty() {
                                let _ = tx.try_send(Cmd::CasChunkReady { peer, frames });
                                wake.notify();
                            }
                        });
                    }
                    CasChunkFrame::Slice { transfer_id, .. } | CasChunkFrame::NotFound { transfer_id, .. } => {
                        let step = self.cas_transfers.get_mut(&transfer_id).and_then(|t| {
                            // Enforce sender identity so an unrelated peer cannot spoof or reset
                            // another peer's active CAS chunk transfer (AD-2 Blocker #5).
                            if t.peer != peer {
                                return None;
                            }
                            let step = t.reassembler.on_frame(frame, now);
                            if matches!(step, ReassemblyStep::NeedMore) {
                                t.next_check = now + CAS_STALL_RETRANSMIT;
                            }
                            Some(step)
                        });
                        match step {
                            Some(ReassemblyStep::Complete(bytes)) => {
                                if let Some(t) = self.cas_transfers.remove(&transfer_id) {
                                    let _ = t.reply.send(Some(bytes));
                                }
                            }
                            Some(ReassemblyStep::Fallback(_)) => {
                                if let Some(t) = self.cas_transfers.remove(&transfer_id) {
                                    let _ = t.reply.send(None);
                                }
                            }
                            Some(ReassemblyStep::NeedMore | ReassemblyStep::Ignored) | None => {}
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn on_plane_hello(&mut self, peer: PeerId, hello: PlaneHello, now: Instant) {
        let (conn_idx, current_connected_epoch, unkeyed) = match self.peers.get(&peer) {
            Some(state) => (
                state.live_conns.iter().position(|c| c.conn_tag == hello.conn_tag),
                state.connected_epoch,
                state.installed_epoch.is_none(),
            ),
            None => return,
        };
        let Some(conn_idx) = conn_idx else {
            // If both ends coalesced their first simultaneous-dial `Event::Connected` in the same
            // poll turn, neither has the other's `conn_tag`. Have the non-canonical side reset so
            // the canonical dialer (`local_id < peer`) converges cleanly on a single connection.
            if unkeyed && self.local_id > peer {
                self.driver.endpoint().disconnect(now, peer);
            }
            return;
        };

        let mut rekey_secret = [0u8; SECRET_BYTES];
        if hello.rekey > 0 {
            let matches_current = self
                .peers
                .get(&peer)
                .and_then(|s| s.live_conns.get(conn_idx))
                .is_some_and(|c| current_connected_epoch == Some(c.quic_epoch) && hello.rekey >= c.rekey);
            if !matches_current {
                return;
            }
            if self
                .driver
                .endpoint()
                .export_keying_material(peer, EXPORTER_LABEL, &hello.rekey.to_be_bytes(), &mut rekey_secret)
                .is_err()
            {
                return;
            }
        }

        let dg_role = datagram_role_for(self.local_id, peer);
        let mut echo: Option<(u32, u32)> = None;
        let (peer_name, target_addr, is_ready) = {
            let Some(state) = self.peers.get_mut(&peer) else {
                return;
            };
            let local_min = state.local_min_epoch;
            let Some(conn) = state.live_conns.get_mut(conn_idx) else {
                return;
            };
            let (secret, agreed_min) = if hello.rekey == 0 {
                (conn.secret, conn.sent_min_epoch.max(hello.min_epoch).max(1))
            } else {
                let agreed = match conn.pending_rekey {
                    Some((rekey_gen, sent_min)) if rekey_gen == hello.rekey => sent_min.max(hello.min_epoch).max(1),
                    _ => {
                        let agreed = local_min.max(hello.min_epoch).max(1);
                        echo = Some((agreed, hello.rekey));
                        agreed
                    }
                };
                (rekey_secret, agreed)
            };
            // Canonical connections occupy odd epochs (`2k + 1`) and non-canonical connections
            // occupy even epochs (`2k`), so simultaneous mutual dials never tie and both ends
            // always converge to the exact same `(secret, shared_epoch)` regardless of message order.
            let shared_epoch = agreed_min.saturating_mul(2).saturating_add(u32::from(conn.canonical));
            if state.installed_epoch.is_some_and(|cur| shared_epoch <= cur) {
                return;
            }
            if self
                .plane
                .install_epoch(peer, shared_epoch, &ExporterSecret::new(secret), dg_role)
                .is_err()
            {
                return;
            }
            let _ = self.plane.set_path(peer, state.path_mtu);
            self.fence.min_admitted.insert(peer, shared_epoch);
            let conn_remote_ip = conn.remote_addr.map(|a| a.ip());
            if hello.rekey > 0 {
                conn.rekey = hello.rekey;
                conn.pending_rekey = None;
            }
            state.installed_epoch = Some(shared_epoch);
            state.epoch_sent = 0;
            state.local_min_epoch = (shared_epoch / 2).saturating_add(1);

            let target_addr = conn_remote_ip
                .filter(|ip| !ip.is_unspecified())
                .map(|ip| SocketAddr::new(ip, hello.plane_port))
                .or_else(|| hello.plane_addrs.first().copied())
                .or_else(|| state.addrs.first().map(|a| SocketAddr::new(a.ip(), hello.plane_port)));
            state.plane_addr = target_addr;
            (state.name.clone(), target_addr, state.datagram_ready())
        };

        if is_ready {
            self.plane_ready_peers.lock().insert(peer_name);
        } else {
            self.plane_ready_peers.lock().remove(&peer_name);
        }

        if let Some((agreed_min, rekey)) = echo {
            let _ = self.send_plane_hello(now, peer, hello.conn_tag, agreed_min, rekey);
        }

        if let Some(lp) = &mut self.liveness {
            lp.set_peer_plane_ready(peer, is_ready);
            lp.note_peer_run(peer, hello.run);
            if let Some(addr) = target_addr {
                lp.note_peer_plane_addr(peer, addr);
            }
        }
    }

    fn initiate_rekey(&mut self, peer: PeerId, now: Instant, exhausted: bool) {
        let live_attempt = self.peers.get_mut(&peer).and_then(|state| {
            let cur_epoch = state.connected_epoch?;
            let min_epoch = state.local_min_epoch;
            let conn = state.live_conns.iter_mut().find(|c| c.quic_epoch == cur_epoch)?;
            if conn.pending_rekey.is_some() && !exhausted {
                return None;
            }
            let next_rekey = conn.rekey.saturating_add(1);
            if next_rekey == conn.rekey {
                return None;
            }
            conn.pending_rekey = Some((next_rekey, min_epoch));
            Some((conn.conn_tag, min_epoch, next_rekey))
        });

        if let Some((conn_tag, min_epoch, next_rekey)) = live_attempt {
            if self.send_plane_hello(now, peer, conn_tag, min_epoch, next_rekey) {
                return;
            }
            if let Some(state) = self.peers.get_mut(&peer)
                && let Some(conn) = state.live_conns.iter_mut().find(|c| c.conn_tag == conn_tag)
            {
                conn.pending_rekey = None;
            }
        }

        if exhausted {
            let peer_info = self.peers.get_mut(&peer).map(|state| {
                state.connected_epoch = None;
                state.live_conns.clear();
                state.installed_epoch = None;
                state.epoch_sent = 0;
                state.plane_addr = None;
                state.raft_control_lane_full = false;
                state.data_lane_full = false;
                state.snap_lane_full = false;
                state.path_degraded = false;
                state.cancel_dial_probe();
                (state.name.clone(), state.path_degraded, state.disk_slow, state.is_degraded())
            });
            self.plane.remove_peer(peer);
            self.driver.endpoint().disconnect(now, peer);
            if let Some(lp) = &mut self.liveness {
                lp.set_peer_plane_ready(peer, false);
            }
            if let Some((name, path_degraded, disk_slow, degraded)) = peer_info {
                self.sync_peer_degraded_flags(&name, path_degraded, disk_slow, degraded);
                self.connected_peers.lock().remove(&name);
                self.plane_ready_peers.lock().remove(&name);
                self.ensure_connected(&name, now);
            }
        }
    }

    fn on_harness_request(&mut self, exchange: ExchangeId, peer: PeerId) {
        let Some(from) = self.peers.get(&peer).map(|p| p.name.clone()) else {
            self.driver.endpoint().refuse_exchange(exchange, TransportRefusal::Identity);
            return;
        };
        let Some(head) = self.driver.endpoint().head(exchange) else {
            self.driver.endpoint().refuse_exchange(exchange, TransportRefusal::Closed);
            return;
        };
        let parsed = postcard::from_bytes::<DirectHarnessSend>(head);
        let reply_immediate = |ep: &mut Endpoint<P2pClasses, Fixed, P2pBook>, reply: &P2pSendReply| {
            if let Ok(json) = serde_json::to_vec(reply)
                && ep.reply(exchange, &json, None).is_ok()
            {
                ep.end(exchange);
            } else {
                ep.refuse_exchange(exchange, TransportRefusal::Closed);
            }
        };
        match (parsed, &self.harness_send) {
            (Ok(ask), Some(tx)) => {
                let retained = ask
                    .json
                    .capacity()
                    .saturating_add(ask.session.capacity())
                    .saturating_add(from.capacity())
                    .saturating_add(size_of::<HarnessSendAsk>());
                let Some(room) = ReadRoom::take(&self.incoming, retained) else {
                    reply_immediate(
                        self.driver.endpoint(),
                        &P2pSendReply::Error { why: "target runner receive budget full".into() },
                    );
                    return;
                };
                let (rtx, rrx) = oneshot::channel();
                let sent = tx
                    .try_send(HarnessSendAsk {
                        from,
                        session: ask.session,
                        epoch: ask.epoch,
                        json: ask.json,
                        reply: rtx,
                        _room: Some(room),
                    })
                    .is_ok();
                if sent {
                    let cmd_tx = self.cmd_tx.clone();
                    let wake = Arc::clone(&self.wake);
                    crate::rt::spawn(async move {
                        let reply = match crate::rt::timeout(REQUEST_WAIT, rrx).await {
                            Ok(Ok(r)) => r,
                            Ok(Err(_)) => {
                                P2pSendReply::Error { why: "target runner dropped send".into() }
                            }
                            Err(_) => P2pSendReply::Error {
                                why: "timed out waiting for target receipt; retry with the same message id".into(),
                            },
                        };
                        let reply_json = serde_json::to_vec(&reply).unwrap_or_default();
                        let _ = cmd_tx.try_send(Cmd::ExchangeReply { exchange, reply_json });
                        wake.notify();
                    });
                } else {
                    reply_immediate(
                        self.driver.endpoint(),
                        &P2pSendReply::Error { why: "target runner queue full".into() },
                    );
                }
            }
            (Ok(_), None) => reply_immediate(self.driver.endpoint(), &P2pSendReply::NoSession),
            (Err(e), _) => reply_immediate(
                self.driver.endpoint(),
                &P2pSendReply::Error { why: format!("malformed direct QUIC send: {e}") },
            ),
        }
    }

    fn handle_plane_message(
        &mut self,
        sender: PeerId,
        from_addr: SocketAddr,
        stamp: u64,
        msg: &[u8],
    ) {
        let Some((&tag, body)) = msg.split_first() else {
            return;
        };
        // Update peer's observed PlaneSocket source address on any authenticated datagram (NAT
        // traversal / port rebinding).
        if let Some(state) = self.peers.get_mut(&sender)
            && state.plane_addr != Some(from_addr)
        {
            state.plane_addr = Some(from_addr);
        }

        match tag {
            DG_TAG_LIVENESS => {
                if let Some(lp) = &mut self.liveness {
                    lp.receive_liveness(sender, from_addr, stamp, body);
                }
            }
            DG_TAG_SWIM => {
                #[cfg(test)]
                if let Some((len_bytes, rest)) = body.split_first_chunk::<2>()
                    && let Some((swim_raw, _)) =
                        rest.split_at_checked(usize::from(u16::from_le_bytes(*len_bytes)))
                    && let Ok(frame) = hyper_swim::codec::SwimFrame::decode(swim_raw)
                {
                    match frame {
                        hyper_swim::codec::SwimFrame::Extend(_) => {
                            self.test_counters.swim_extend_rx.fetch_add(1, Ordering::Relaxed);
                        }
                        hyper_swim::codec::SwimFrame::Core(
                            hyper_swim::codec::SwimMessage::Ping { .. }
                            | hyper_swim::codec::SwimMessage::Ack { .. }
                            | hyper_swim::codec::SwimMessage::PingReq { .. }
                            | hyper_swim::codec::SwimMessage::IndirectAck { .. }
                            | hyper_swim::codec::SwimMessage::Nack { .. },
                        ) => {
                            self.test_counters.swim_detector_rx.fetch_add(1, Ordering::Relaxed);
                        }
                        _ => {}
                    }
                }
                if let Some(lp) = &mut self.liveness {
                    for (hint_peer, hint_addr) in lp.receive_swim(sender, stamp, body) {
                        if let Some(p) = self.peers.get_mut(&hint_peer)
                            && p.plane_addr.is_none()
                        {
                            p.plane_addr = Some(hint_addr);
                        }
                    }
                }
            }
            DG_TAG_CONVO_RAFT => {
                let Some(from) = self.peers.get(&sender).map(|p| p.name.clone()) else {
                    return;
                };
                let Some((session, raft)) = decode_dg_convo_raft(body) else {
                    return;
                };
                self.deliver_convo_raft(from, session, raft);
            }
            _ => {}
        }
    }

    fn deliver_convo_raft(&self, from: String, session: &str, raft: &[u8]) {
        let Some(tx) = &self.convo_raft else {
            return;
        };
        let retained = raft
            .len()
            .saturating_add(session.len())
            .saturating_add(from.len())
            .saturating_add(size_of::<ConvoRaftIn>());
        let Some(room) = ReadRoom::take(&self.incoming, retained) else {
            return;
        };
        let _ = tx.try_send(ConvoRaftIn {
            from,
            session: session.to_owned(),
            bytes: raft.to_vec(),
            _room: Some(room),
        });
    }

    fn drive_liveness_and_flush(&mut self, now: Instant) {
        let now_ns = self.now_ns();
        let mut more_work = false;
        if let Some(lp) = &mut self.liveness {
            lp.drive(now_ns, false);
            more_work |= lp.queue_into_plane(&mut self.plane);
        }

        // Refresh measured path MTUs from hyper-transport and pack pending Raft control/small
        // appends into `hyper_datagram::Plane`, flushing packed AES-256-GCM datagrams via
        // `PlaneSocket` (up to BATCH datagrams per peer per turn so 100+ sessions drain fast).
        self.outbox.peers_with_pending(&mut self.pending_peers_buf);
        let peer_ids = std::mem::take(&mut self.pending_peers_buf);

        for &peer in &peer_ids {
            let (connected, dg_ready, mtu, raft_control_v1, ctrl_full, data_full, snap_full) = {
                let path_mtu = self.driver.endpoint().path(peer).map(|p| usize::from(p.max_datagram));
                let Some(state) = self.peers.get_mut(&peer) else {
                    continue;
                };
                if let Some(m) = path_mtu
                    && m != state.path_mtu
                {
                    state.path_mtu = m;
                    let _ = self.plane.set_path(peer, m);
                }
                (
                    state.connected_epoch.is_some(),
                    state.datagram_ready(),
                    state.path_mtu,
                    state.caps.raft_control_v1,
                    state.raft_control_lane_full,
                    state.data_lane_full,
                    state.snap_lane_full,
                )
            };

            if dg_ready {
                let mut hit_batch_cap = false;
                for _ in 0..BATCH {
                    let d = self.outbox.drain_for_plane(peer, &mut self.plane, mtu, &mut self.scratch);
                    if d.queued > 0 {
                        self.flush_plane(now);
                    }
                    if !d.datagram_full {
                        hit_batch_cap = false;
                        break;
                    }
                    hit_batch_cap = true;
                }
                more_work |= hit_batch_cap;
            }

            // Re-read `dg_ready` after `flush_plane` in case `CounterExhausted` cleared
            // `installed_epoch` so pending frames fall back onto QUIC immediately!
            let dg_ready = self.peers.get(&peer).is_some_and(PeerState::datagram_ready);
            if connected {
                // 1. Dedicated rank-0 `LANE_RAFT_CONTROL` (unconditionally exempt from shedding).
                if raft_control_v1 && !ctrl_full {
                    let ep = self.driver.endpoint();
                    let drain = self.outbox.drain_raft_control_lane(
                        peer,
                        dg_ready,
                        raft_control_v1,
                        &mut self.scratch,
                        |frame| ep.send_frame_at(now, peer, LANE_RAFT_CONTROL, P2pKind::RaftControl, frame),
                    );
                    if drain.lane_full
                        && let Some(state) = self.peers.get_mut(&peer)
                    {
                        state.raft_control_lane_full = true;
                    }
                }
                // 2. `LANE_RAFT_DATA`: Stage-2 sheds bulk appends; control fallback frames stay exempt.
                if !data_full {
                    let shed_raft_data = self.outbound_shedder.decide(P2pClass::RaftData, now) == ShedDecision::Shed;
                    let ep = self.driver.endpoint();
                    let drain = self.outbox.drain_raft_data_lane(
                        peer,
                        dg_ready,
                        raft_control_v1,
                        &mut self.scratch,
                        |frame, is_control_fallback| {
                            if !is_control_fallback && shed_raft_data {
                                return Err(TransportRefusal::Busy);
                            }
                            ep.send_frame_at(now, peer, LANE_RAFT_DATA, P2pKind::RaftData, frame)
                        },
                    );
                    if drain.shed > 0 {
                        P2P_OUTBOUND_SHED_FRAMES.fetch_add(drain.shed as u64, Ordering::Relaxed);
                    }
                    if drain.lane_full
                        && let Some(state) = self.peers.get_mut(&peer)
                    {
                        state.data_lane_full = true;
                    }
                }
                // 3. `LANE_SNAPSHOT_BULK`: Stage-1 sheds outbound bulk snapshots cleanly.
                if !snap_full {
                    let shed_snapshot = self.outbound_shedder.decide(P2pClass::SnapshotBulk, now) == ShedDecision::Shed;
                    let ep = self.driver.endpoint();
                    let drain = self.outbox.drain_snapshot_lane(peer, &mut self.scratch, |frame| {
                        if shed_snapshot {
                            return Err(TransportRefusal::Busy);
                        }
                        ep.send_frame_at(now, peer, LANE_SNAPSHOT_BULK, P2pKind::SnapshotBulk, frame)
                    });
                    if drain.shed > 0 {
                        P2P_OUTBOUND_SHED_FRAMES.fetch_add(drain.shed as u64, Ordering::Relaxed);
                    }
                    if drain.lane_full
                        && let Some(state) = self.peers.get_mut(&peer)
                    {
                        state.snap_lane_full = true;
                    }
                }
            }
        }
        self.pending_peers_buf = peer_ids;

        // Flush any liveness/SWIM datagrams even if no Raft traffic was queued.
        self.flush_plane(now);
        if more_work {
            self.wake.notify();
        }
    }

    fn flush_plane(&mut self, now: Instant) {
        self.sealed_buf.clear();
        self.refused_buf.clear();
        {
            let peers = &self.peers;
            let sent_counter = &self.plane_sent_datagrams;
            let sealed_buf = &mut self.sealed_buf;
            let refused_buf = &mut self.refused_buf;
            self.plane_socket.flush(
                &mut self.plane,
                |peer| {
                    let addr = peers.get(&peer).and_then(|p| p.plane_addr);
                    if addr.is_some() {
                        sent_counter.fetch_add(1, Ordering::Relaxed);
                        sealed_buf.push(peer);
                    }
                    addr
                },
                |peer, reason| {
                    refused_buf.push((peer, reason));
                },
            );
        }
        let mut to_rekey: Vec<(PeerId, bool)> = Vec::new();
        for &peer in &self.sealed_buf {
            if let Some(state) = self.peers.get_mut(&peer) {
                state.epoch_sent = state.epoch_sent.saturating_add(1);
                if state.epoch_sent >= PLANE_REKEY_THRESHOLD
                    && !to_rekey.iter().any(|(id, _)| *id == peer)
                {
                    to_rekey.push((peer, false));
                }
            }
        }
        for &(peer, reason) in &self.refused_buf {
            if matches!(
                reason,
                Some(DatagramRefusal::CounterExhausted | DatagramRefusal::IntegrityExhausted)
            ) {
                if let Some(state) = self.peers.get_mut(&peer) {
                    tracing::warn!(
                        peer = %state.name,
                        ?reason,
                        "UDP datagram plane reached AEAD limit; falling back to QUIC LANE_RAFT_DATA and rotating epoch"
                    );
                    state.installed_epoch = None;
                    state.epoch_sent = 0;
                    self.plane_ready_peers.lock().remove(&state.name);
                    if let Some(lp) = &mut self.liveness {
                        lp.set_peer_plane_ready(peer, false);
                    }
                }
                if let Some(entry) = to_rekey.iter_mut().find(|(id, _)| *id == peer) {
                    entry.1 = true;
                } else {
                    to_rekey.push((peer, true));
                }
            }
        }
        for (peer, exhausted) in to_rekey {
            self.initiate_rekey(peer, now, exhausted);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::inbox::Answer;
    use hyper_raft::proto::{Entry, Message, MessageType};
    use hyper_raft::wire::Record as _;

    #[test]
    fn cp_t3_2_frames_hold_the_byte_and_peer_budgets_until_release() -> anyhow::Result<()> {
        let room = Arc::new(FrameRoom::new());
        let mut held = Vec::new();
        for _ in 0..MAX_PENDING_OUT {
            held.push(room.reserve("p", 32)?);
        }
        anyhow::ensure!(room.reserve("p", 32).is_err() && room.reserve("q", 32).is_ok());
        drop(held);
        anyhow::ensure!(room.counts.lock().is_empty());
        let replies = Arc::new(crate::memory::queue::Room::new(&crate::memory::owners::CHANNELS, 128));
        let taken = ReadRoom::take(&replies, 128).context("take room")?;
        anyhow::ensure!(ReadRoom::take(&replies, 1).is_none());
        drop(taken);
        anyhow::ensure!(replies.try_take(128));
        replies.give(128);
        Ok(())
    }

    #[test]
    fn cp_t3_2_restarted_peer_uses_its_new_authenticated_connection() -> anyhow::Result<()> {
        use crate::memory::{owners, queue};
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let a = Identity::load_or_create(&dir.path().join("a"), "a")?;
            let b = Identity::load_or_create(&dir.path().join("b"), "b")?;
            let open = |id: &Identity| -> anyhow::Result<_> {
                let (tx, rx) = queue::unbounded::<ConvoRaftIn>(&owners::CHANNELS);
                Ok((PeerQuic::start("127.0.0.1:0".parse()?, id, None, Some(tx))?, rx))
            };
            let peer = |name: &str, id: &Identity, quic: &PeerQuic| PeerEntry {
                name: name.into(),
                fingerprint: id.fingerprint.clone(),
                addrs: vec![quic.local_addr()],
            };
            let (source, source_rx) = open(&a)?;
            let (old, old_rx) = open(&b)?;
            source.update_peers(vec![peer("b", &b, &old)]);
            old.update_peers(vec![peer("a", &a, &source)]);
            anyhow::ensure!(source.send_convo_raft("b", "before", "a", &[1]));
            anyhow::ensure!(crate::rt::timeout(DIAL_TIMEOUT, old_rx.recv()).await??.session == "before");

            // B reopens with its original key and contacts A before A's old connection expires.
            let (new, new_rx) = open(&b)?;
            new.update_peers(vec![peer("a", &a, &source)]);
            anyhow::ensure!(new.send_convo_raft("a", "reconnected", "b", &[2]));
            anyhow::ensure!(
                crate::rt::timeout(DIAL_TIMEOUT, source_rx.recv()).await??.session == "reconnected"
            );
            anyhow::ensure!(source.send_convo_raft("b", "after", "a", &[3]));
            let frame = futures::future::select(Box::pin(new_rx.recv()), Box::pin(old_rx.recv()));
            match crate::rt::timeout(DIAL_TIMEOUT, frame).await? {
                futures::future::Either::Left((frame, _)) => anyhow::ensure!(frame?.session == "after"),
                futures::future::Either::Right((frame, _)) => anyhow::bail!(
                    "sent {} to the retired connection after replacement handshake",
                    frame?.session
                ),
            }
            Ok(())
        })
    }

    #[test]
    fn direct_hyper_quic_forwards_harness_message_and_raft_between_two_runners() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir_a = tempfile::tempdir()?;
            let dir_b = tempfile::tempdir()?;
            let id_a = Identity::load_or_create(dir_a.path(), "laptop-a")?;
            let id_b = Identity::load_or_create(dir_b.path(), "laptop-b")?;

            let (b_send_tx, b_send_rx) =
                crate::memory::queue::unbounded::<HarnessSendAsk>(&crate::memory::owners::CHANNELS);
            let (a_raft_tx, a_raft_rx) =
                crate::memory::queue::unbounded::<ConvoRaftIn>(&crate::memory::owners::CHANNELS);

            let quic_a = PeerQuic::start("127.0.0.1:0".parse()?, &id_a, None, Some(a_raft_tx))?;
            let quic_b = PeerQuic::start("127.0.0.1:0".parse()?, &id_b, Some(b_send_tx), None)?;

            quic_a.update_peers(vec![PeerEntry {
                name: "laptop-b".into(),
                fingerprint: id_b.fingerprint.clone(),
                addrs: vec![quic_b.local_addr()],
            }]);
            quic_b.update_peers(vec![PeerEntry {
                name: "laptop-a".into(),
                fingerprint: id_a.fingerprint.clone(),
                addrs: vec![quic_a.local_addr()],
            }]);

            crate::rt::spawn(async move {
                while let Ok(ask) = b_send_rx.recv().await {
                    let reply = if ask.session == "sess-1" {
                        P2pSendReply::Accepted {
                            answer: Answer {
                                session: ask.session,
                                message: "m1".into(),
                                epoch: ask.epoch.unwrap_or(1),
                                at: 100,
                                seq: 1,
                                repeat: false,
                            },
                        }
                    } else {
                        P2pSendReply::NoSession
                    };
                    let _ = ask.reply.send(reply);
                }
            });

            // 1. Bidirectional ExchangeId RPC on P2pClass::SessionRpc
            let r1 = quic_a
                .send_harness_message(
                    "laptop-b",
                    "sess-1",
                    Some(1),
                    r#"{"type":"send","id":"m1","text":"hi"}"#.into(),
                )
                .await?;
            anyhow::ensure!(
                matches!(r1, P2pSendReply::Accepted { ref answer } if answer.session == "sess-1" && answer.message == "m1"),
                "expected Accepted over direct hyper-transport: {r1:?}"
            );

            // 2. Non-owning session -> NoSession
            let r2 = quic_a
                .send_harness_message(
                    "laptop-b",
                    "sess-other",
                    Some(1),
                    r#"{"type":"send","id":"m2","text":"hi"}"#.into(),
                )
                .await?;
            anyhow::ensure!(matches!(r2, P2pSendReply::NoSession), "expected NoSession: {r2:?}");

            // 3. Per-session conversation Raft frame (forged sender rejected, authentic delivered)
            anyhow::ensure!(quic_b.send_convo_raft("laptop-a", "forged", "different-runner", &[0]));
            anyhow::ensure!(quic_b.send_convo_raft("laptop-a", "sess-1", "laptop-b", &[1, 2, 3, 4]));
            let got = crate::rt::timeout(Duration::from_secs(3), a_raft_rx.recv()).await??;
            anyhow::ensure!(
                got.from == "laptop-b" && got.session == "sess-1" && got.bytes == vec![1, 2, 3, 4],
                "unexpected raft frame: {} {} {:?}",
                got.from,
                got.session,
                got.bytes
            );

            let addr = quic_a.local_addr();
            drop(quic_a);
            crate::rt::timeout(Duration::from_secs(3), async {
                while std::net::UdpSocket::bind(addr).is_err() {
                    crate::rt::sleep(Duration::from_millis(1)).await;
                }
            })
            .await?;
            Ok(())
        })
    }

    /// W1-E: 120 concurrent conversation Raft groups pack control RPCs over the AES-256-GCM UDP
    /// `PlaneSocket` while large multi-KiB appends and `KRC1` snapshots ride prioritized QUIC lanes.
    #[test]
    fn w1e_dual_plane_packs_120_conversations_over_plane_socket_and_quic_lanes() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir_a = tempfile::tempdir()?;
            let dir_b = tempfile::tempdir()?;
            let id_a = Identity::load_or_create(dir_a.path(), "node-a")?;
            let id_b = Identity::load_or_create(dir_b.path(), "node-b")?;

            let (a_tx, _a_rx) =
                crate::memory::queue::unbounded::<ConvoRaftIn>(&crate::memory::owners::CHANNELS);
            let (b_tx, b_rx) =
                crate::memory::queue::unbounded::<ConvoRaftIn>(&crate::memory::owners::CHANNELS);

            let quic_a = PeerQuic::start("127.0.0.1:0".parse()?, &id_a, None, Some(a_tx))?;
            let quic_b = PeerQuic::start("127.0.0.1:0".parse()?, &id_b, None, Some(b_tx))?;

            quic_a.update_peers(vec![PeerEntry {
                name: "node-b".into(),
                fingerprint: id_b.fingerprint.clone(),
                addrs: vec![quic_b.local_addr()],
            }]);
            quic_b.update_peers(vec![PeerEntry {
                name: "node-a".into(),
                fingerprint: id_a.fingerprint.clone(),
                addrs: vec![quic_a.local_addr()],
            }]);

            // Warm connection + PlaneHello key exchange before measuring UDP plane traffic.
            quic_a.warm_peer("node-b");
            crate::rt::timeout(DIAL_TIMEOUT, async {
                while !quic_a.is_plane_ready("node-b") || !quic_b.is_plane_ready("node-a") {
                    crate::rt::sleep(Duration::from_millis(5)).await;
                }
            })
            .await?;

            let before_dg = quic_a.plane_datagrams_sent();

            // Send 120 concurrent conversation heartbeats (UDP PlaneSocket) + 1 large 8 KiB
            // append (QUIC LANE_RAFT_DATA) + 1 KRC1 snapshot chunk (QUIC LANE_SNAPSHOT_BULK).
            let hb = Message {
                msg_type: MessageType::MsgHeartbeat,
                to: node_id("node-b"),
                from: node_id("node-a"),
                term: 5,
                ..Default::default()
            };
            let hb_wire = hb.encode_to_vec();

            for i in 0..120 {
                anyhow::ensure!(quic_a.send_convo_raft("node-b", &format!("sess-{i:03}"), "node-a", &hb_wire));
            }
            let big_entry = Entry { data: vec![0x5A; 8192], ..Default::default() };
            let big_msg = Message {
                msg_type: MessageType::MsgAppend,
                to: node_id("node-b"),
                from: node_id("node-a"),
                term: 5,
                entries: vec![big_entry],
                ..Default::default()
            };
            let big_wire = big_msg.encode_to_vec();
            anyhow::ensure!(quic_a.send_convo_raft("node-b", "big-append", "node-a", &big_wire));
            let snap_wire = b"KRC1snapshot-payload-bytes".to_vec();
            anyhow::ensure!(quic_a.send_convo_raft("node-b", "big-snap", "node-a", &snap_wire));

            let mut got_sessions = HashSet::new();
            let mut got_big = false;
            let mut got_snap = false;
            crate::rt::timeout(Duration::from_secs(5), async {
                while got_sessions.len() < 120 || !got_big || !got_snap {
                    let frame = b_rx.recv().await?;
                    if frame.session == "big-append" {
                        anyhow::ensure!(frame.bytes == big_wire);
                        got_big = true;
                    } else if frame.session == "big-snap" {
                        anyhow::ensure!(frame.bytes == snap_wire);
                        got_snap = true;
                    } else if frame.session.starts_with("sess-") {
                        got_sessions.insert(frame.session);
                    }
                }
                anyhow::Ok(())
            })
            .await??;

            let sent_dg = quic_a.plane_datagrams_sent().saturating_sub(before_dg);
            anyhow::ensure!(
                sent_dg > 0 && sent_dg < 120,
                "expected 120 sessions packed into <120 AES-256-GCM UDP datagrams, got {sent_dg}"
            );
            Ok(())
        })
    }

    /// W1-E: rolling upgrade fallback — marking a peer without `p2p-transport-v1` immediately
    /// disables direct QUIC so `reach::node::Handle` falls back to `LANE_REACH` relay cleanly.
    #[test]
    fn w1e_legacy_peer_without_p2p_transport_v1_reports_no_direct() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let id_a = Identity::load_or_create(&dir.path().join("a"), "node-a")?;
            let id_b = Identity::load_or_create(&dir.path().join("b"), "legacy-b")?;
            let quic = PeerQuic::start("127.0.0.1:0".parse()?, &id_a, None, None)?;
            quic.update_peers(vec![PeerEntry {
                name: "legacy-b".into(),
                fingerprint: id_b.fingerprint.clone(),
                addrs: vec!["127.0.0.1:19999".parse()?],
            }]);
            anyhow::ensure!(quic.has_direct("legacy-b"));
            quic.update_peer_caps(HashMap::from([(
                "legacy-b".into(),
                PeerCaps {
                    transport_v1: false,
                    datagram_v1: false,
                    redirect_v1: false,
                    cas_chunks_v1: false,
                    swim_detector_v1: false,
                    raft_control_v1: false,
                },
            )]));
            anyhow::ensure!(!quic.has_direct("legacy-b"));
            anyhow::ensure!(!quic.send_convo_raft("legacy-b", "s1", "node-a", &[1, 2, 3]));
            // SendHarness to a legacy peer without p2p-transport-v1 MUST fail immediately (never hang 90s).
            let res = crate::rt::timeout(
                Duration::from_secs(2),
                quic.send_harness_message("legacy-b", "s1", Some(1), "{}".into()),
            )
            .await
            .map_err(|_| anyhow::anyhow!("SendHarness to legacy peer hung instead of failing immediately"))?;
            anyhow::ensure!(res.is_err(), "SendHarness to legacy peer must fail immediately: {res:?}");
            Ok(())
        })
    }

    /// W1-E P0: simultaneous mutual dial (`A` dials `B` AND `B` dials `A` concurrently) must
    /// converge both ends onto the exact same AES-256-GCM UDP plane key and opposite `Role`s so
    /// bidirectional Raft datagrams deliver cleanly with zero `BadSeal` blackholing.
    #[test]
    fn w1e_simultaneous_mutual_dial_converges_on_matching_udp_plane_keys() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let id_a = Identity::load_or_create(&dir.path().join("a"), "sim-dial-a")?;
            let id_b = Identity::load_or_create(&dir.path().join("b"), "sim-dial-b")?;

            let (a_tx, a_rx) =
                crate::memory::queue::unbounded::<ConvoRaftIn>(&crate::memory::owners::CHANNELS);
            let (b_tx, b_rx) =
                crate::memory::queue::unbounded::<ConvoRaftIn>(&crate::memory::owners::CHANNELS);

            let quic_a = PeerQuic::start("127.0.0.1:0".parse()?, &id_a, None, Some(a_tx))?;
            let quic_b = PeerQuic::start("127.0.0.1:0".parse()?, &id_b, None, Some(b_tx))?;

            quic_a.update_peers(vec![PeerEntry {
                name: "sim-dial-b".into(),
                fingerprint: id_b.fingerprint.clone(),
                addrs: vec![quic_b.local_addr()],
            }]);
            quic_b.update_peers(vec![PeerEntry {
                name: "sim-dial-a".into(),
                fingerprint: id_a.fingerprint.clone(),
                addrs: vec![quic_a.local_addr()],
            }]);

            // Trigger simultaneous mutual dial in both directions!
            quic_a.warm_peer("sim-dial-b");
            quic_b.warm_peer("sim-dial-a");

            crate::rt::timeout(DIAL_TIMEOUT, async {
                while !quic_a.is_plane_ready("sim-dial-b") || !quic_b.is_plane_ready("sim-dial-a") {
                    crate::rt::sleep(Duration::from_millis(5)).await;
                }
            })
            .await?;

            let before_a = quic_a.plane_datagrams_sent();
            let before_b = quic_b.plane_datagrams_sent();

            let hb_ab = Message {
                msg_type: MessageType::MsgHeartbeat,
                to: node_id("sim-dial-b"),
                from: node_id("sim-dial-a"),
                term: 7,
                ..Default::default()
            }
            .encode_to_vec();
            let hb_ba = Message {
                msg_type: MessageType::MsgHeartbeat,
                to: node_id("sim-dial-a"),
                from: node_id("sim-dial-b"),
                term: 7,
                ..Default::default()
            }
            .encode_to_vec();

            anyhow::ensure!(quic_a.send_convo_raft("sim-dial-b", "sess-ab", "sim-dial-a", &hb_ab));
            anyhow::ensure!(quic_b.send_convo_raft("sim-dial-a", "sess-ba", "sim-dial-b", &hb_ba));

            let got_b = crate::rt::timeout(Duration::from_secs(3), b_rx.recv()).await??;
            let got_a = crate::rt::timeout(Duration::from_secs(3), a_rx.recv()).await??;
            anyhow::ensure!(got_b.from == "sim-dial-a" && got_b.session == "sess-ab" && got_b.bytes == hb_ab);
            anyhow::ensure!(got_a.from == "sim-dial-b" && got_a.session == "sess-ba" && got_a.bytes == hb_ba);
            anyhow::ensure!(
                quic_a.plane_datagrams_sent() > before_a && quic_b.plane_datagrams_sent() > before_b,
                "both ends must deliver heartbeats over matching UDP plane keys"
            );
            Ok(())
        })
    }

    /// Deterministic verification (runs without sockets) that `datagram_role_for` and
    /// `is_canonical_role` converge both peers onto identical `(secret, epoch)` and opposite
    /// `hyper_datagram::Role`s across every simultaneous-dial arrival ordering.
    #[test]
    fn w1e_simultaneous_dial_epoch_and_role_math_is_order_invariant() -> anyhow::Result<()> {
        let a = node_id("peer-alpha");
        let b = node_id("peer-beta");
        anyhow::ensure!(a != b);
        let role_a = datagram_role_for(a, b);
        let role_b = datagram_role_for(b, a);
        anyhow::ensure!(role_a != role_b, "peers must derive opposite datagram roles");

        // C1: A dialed B (Initiator on A, Acceptor on B). Both agree on canonical bit!
        let c1_canon_a = is_canonical_role(a, b, PeerRole::Initiator);
        let c1_canon_b = is_canonical_role(b, a, PeerRole::Acceptor);
        anyhow::ensure!(c1_canon_a == c1_canon_b);
        // C2: B dialed A (Acceptor on A, Initiator on B). Opposite canonical bit to C1!
        let c2_canon_a = is_canonical_role(a, b, PeerRole::Acceptor);
        let c2_canon_b = is_canonical_role(b, a, PeerRole::Initiator);
        anyhow::ensure!(c2_canon_a == c2_canon_b && c1_canon_a != c2_canon_a);

        // Shared epochs for C1 vs C2 are strictly disjoint (odd vs even) so both peers pick the
        // exact same winner regardless of whether C1 or C2 arrives first.
        let s1 = ExporterSecret::new([0x11; SECRET_BYTES]);
        let s2 = ExporterSecret::new([0x22; SECRET_BYTES]);
        let e1 = 2u32 + u32::from(c1_canon_a);
        let e2 = 2u32 + u32::from(c2_canon_a);
        anyhow::ensure!(e1 != e2);

        let mut plane_a = DatagramPlane::new(a, PlaneLimits { max_peers: 4, epochs_per_peer: 2, window_limit: 64 })?;
        let mut plane_b = DatagramPlane::new(b, PlaneLimits { max_peers: 4, epochs_per_peer: 2, window_limit: 64 })?;
        // Peer A sees loser first then winner; Peer B sees winner first then ignores loser.
        let ((win_e, win_s), (lose_e, lose_s)) = if e1 > e2 { ((e1, &s1), (e2, &s2)) } else { ((e2, &s2), (e1, &s1)) };
        plane_a.install_epoch(b, lose_e, lose_s, role_a)?;
        plane_a.install_epoch(b, win_e, win_s, role_a)?;
        plane_b.install_epoch(a, win_e, win_s, role_b)?;

        // Seal from A and open on B, and vice versa!
        plane_a.queue(b, b"from-a")?;
        let mut wire_ab = Vec::new();
        plane_a.flush(|_, res| { if let Ok(bytes) = res { wire_ab = bytes.to_vec(); } });
        let opened_b = plane_b.open(&mut wire_ab, &hyper_datagram::AdmitAll)?;
        anyhow::ensure!(opened_b.messages().next() == Some(b"from-a".as_slice()));

        plane_b.queue(a, b"from-b")?;
        let mut wire_ba = Vec::new();
        plane_b.flush(|_, res| { if let Ok(bytes) = res { wire_ba = bytes.to_vec(); } });
        let opened_a = plane_a.open(&mut wire_ba, &hyper_datagram::AdmitAll)?;
        anyhow::ensure!(opened_a.messages().next() == Some(b"from-b".as_slice()));
        Ok(())
    }

    /// Cross-Runner-Route-Fix (Test 8a): direct QUIC failures before wire transmission return
    /// typed `DirectSendErr::PreSend` (unknown peer, `!transport_v1`, blocked UDP dial timeout) so
    /// `reach::node::Handle::begin_harness_rpc` can fall back immediately to relay in the same call.
    #[test]
    fn cross_route_08_direct_send_err_presend_on_blocked_udp_and_legacy_peer() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let id_a = Identity::load_or_create(&dir.path().join("a"), "presend-a")?;
            let id_b = Identity::load_or_create(&dir.path().join("b"), "presend-b")?;
            let quic_a = PeerQuic::start("127.0.0.1:0".parse()?, &id_a, None, None)?;

            // Unknown peer -> DirectSendErr::PreSend immediately.
            let res_unknown = quic_a.begin_harness_message("missing", "s1", Some(1), "{}".into())?.await;
            anyhow::ensure!(
                matches!(res_unknown, Err(DirectSendErr::PreSend(_))),
                "unknown peer must yield DirectSendErr::PreSend, got: {res_unknown:?}"
            );

            // Legacy peer (`!transport_v1`) -> DirectSendErr::PreSend immediately.
            quic_a.update_peers(vec![PeerEntry {
                name: "presend-b".into(),
                fingerprint: id_b.fingerprint.clone(),
                addrs: vec!["127.0.0.1:19998".parse()?],
            }]);
            quic_a.update_peer_caps(HashMap::from([(
                "presend-b".into(),
                PeerCaps {
                    transport_v1: false,
                    datagram_v1: false,
                    redirect_v1: false,
                    cas_chunks_v1: false,
                    swim_detector_v1: false,
                    raft_control_v1: false,
                },
            )]));
            let res_legacy = quic_a.begin_harness_message("presend-b", "s1", Some(1), "{}".into())?.await;
            anyhow::ensure!(
                matches!(res_legacy, Err(DirectSendErr::PreSend(_))),
                "legacy peer without transport_v1 must yield DirectSendErr::PreSend, got: {res_legacy:?}"
            );
            Ok(())
        })
    }

    /// Cross-Runner-Route-Fix (Test 11): multi-homed address stepping tries a dead first address
    /// with a bounded per-address slice and connects on the live second address without failing or
    /// entering cooldown; `heartbeat::Plane` opens on all platforms and uses monotonic software
    /// `now_ns` timestamps whenever `kernel_stamps` is false (Windows/macOS).
    #[test]
    fn cross_route_11_multihomed_addr_stepping_and_software_timestamp_heartbeat_plane() -> anyhow::Result<()> {
        // Pure unit verification of bounded per-address dial slice & monotonic software timestamp fallback.
        anyhow::ensure!(per_addr_dial_timeout(1, DIAL_TIMEOUT) == DIAL_TIMEOUT);
        anyhow::ensure!(per_addr_dial_timeout(2, DIAL_TIMEOUT) == DIAL_TIMEOUT / 2);
        anyhow::ensure!(per_addr_dial_timeout(4, DIAL_TIMEOUT) == DIAL_TIMEOUT / 4);
        anyhow::ensure!(per_addr_dial_timeout(10, DIAL_TIMEOUT) >= Duration::from_millis(400));

        let mut last = 0u64;
        // kernel_stamps == false -> substitutes monotonic host shard_clock_ns even if arrival_at_ns is 0 or jittered.
        let s1 = resolve_rx_stamp(false, 0, 500, 1_000_000, &mut last);
        let s2 = resolve_rx_stamp(false, 999_999, 600, 999_500, &mut last);
        let s3 = resolve_rx_stamp(false, 0, 700, 1_002_500, &mut last);
        anyhow::ensure!(
            s1 == 1_000_000 && s2 == 1_000_000 && s3 == 1_002_500,
            "software rx timestamps must be monotonic on host shard_clock_ns: {:?}",
            (s1, s2, s3)
        );
        // kernel_stamps == true with non-zero arrival lifts shard-relative arrival_at_ns onto host
        // shard_clock_ns preserving kernel arrival age; arrival_at_ns == 0 falls back to host shard_clock_ns.
        let s4 = resolve_rx_stamp(true, 4_000, 5_000, 2_005_000, &mut last);
        let s5 = resolve_rx_stamp(true, 0, 6_000, 2_006_000, &mut last);
        anyhow::ensure!(
            s4 == 2_004_000 && s5 == 2_006_000,
            "kernel stamp must lift onto host shard_clock_ns preserving arrival age: {:?}",
            (s4, s5)
        );

        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let id_a = Identity::load_or_create(&dir.path().join("a"), "mh-a")?;
            let id_b = Identity::load_or_create(&dir.path().join("b"), "mh-b")?;

            let (b_tx, b_rx) =
                crate::memory::queue::unbounded::<HarnessSendAsk>(&crate::memory::owners::CHANNELS);
            // Open with state_dir: `heartbeat::Plane` MUST be active on ALL platforms (even without kernel stamps!).
            let quic_a = PeerQuic::start_on_node(
                "127.0.0.1:0".parse()?,
                &id_a,
                None,
                None,
                Some(&dir.path().join("state-a")),
            )?;
            let quic_b = PeerQuic::start_on_node(
                "127.0.0.1:0".parse()?,
                &id_b,
                Some(b_tx),
                None,
                Some(&dir.path().join("state-b")),
            )?;
            anyhow::ensure!(
                quic_a.has_liveness() && quic_b.has_liveness(),
                "heartbeat::Plane must be enabled on all platforms including software-timestamped Windows/macOS"
            );

            // Bind a silent blackhole UDP socket as addr[0], followed by live quic_b.local_addr() as addr[1].
            let blackhole = std::net::UdpSocket::bind("127.0.0.1:0")?;
            let dead_addr = blackhole.local_addr()?;
            quic_a.update_peers(vec![PeerEntry {
                name: "mh-b".into(),
                fingerprint: id_b.fingerprint.clone(),
                addrs: vec![dead_addr, quic_b.local_addr()],
            }]);
            quic_b.update_peers(vec![PeerEntry {
                name: "mh-a".into(),
                fingerprint: id_a.fingerprint.clone(),
                addrs: vec![quic_a.local_addr()],
            }]);

            let responder = crate::rt::spawn(async move {
                if let Ok(ask) = b_rx.recv().await {
                    let _ = ask.reply.send(P2pSendReply::Epoch { epoch: 7 });
                }
            });

            let reply = crate::rt::timeout(
                Duration::from_secs(6),
                quic_a.send_harness_message("mh-b", "sess-mh", None, crate::reach::wire::SESSION_OWNER_QUERY.into()),
            )
            .await??;
            anyhow::ensure!(
                reply == P2pSendReply::Epoch { epoch: 7 },
                "multi-homed peer must step past blackhole addr[0] to live addr[1]: {reply:?}"
            );
            let _ = responder.await;
            drop(blackhole);
            Ok(())
        })
    }

    /// Cross-Runner-Route-Fix (Blocker #1 regression): `P2pDriver::now_ns()` and `resolve_rx_stamp`
    /// operate on the same host monotonic clock domain (`shard_clock_ns()`) as `liveness::Shared`,
    /// so attaching a live peer to `Liveness` produces bounded driver wakes (no 100% CPU busy-spin)
    /// and transitions cleanly to `Change::Trusted` over the UDP datagram plane.
    #[test]
    fn cross_route_11b_liveness_unified_clock_domain_no_busyspin_and_live_trust() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let name_a = format!("live-clock-a-{}", crate::util::new_id());
            let name_b = format!("live-clock-b-{}", crate::util::new_id());
            let id_a = Identity::load_or_create(&dir.path().join("a"), &name_a)?;
            let id_b = Identity::load_or_create(&dir.path().join("b"), &name_b)?;

            let quic_a = PeerQuic::start_on_node(
                "127.0.0.1:0".parse()?,
                &id_a,
                None,
                None,
                Some(&dir.path().join("state-a")),
            )?;
            let quic_b = PeerQuic::start_on_node(
                "127.0.0.1:0".parse()?,
                &id_b,
                None,
                None,
                Some(&dir.path().join("state-b")),
            )?;
            anyhow::ensure!(quic_a.has_liveness() && quic_b.has_liveness());

            let shared_a = crate::liveness::Shared::get(node_id(&name_a));
            let shared_b = crate::liveness::Shared::get(node_id(&name_b));
            let peer_b_id = node_id(&name_b);
            let peer_a_id = node_id(&name_a);

            let (stopped_tx, stopped_rx) = async_channel::bounded::<u64>(4);
            let _sub_a = shared_a.subscribe(Arc::new(move |ev| {
                if let crate::liveness::Event::Change(hyper_liveness::Change::Stopped { peer, .. }) = ev {
                    let _ = stopped_tx.try_send(peer);
                }
            }));

            quic_a.update_peers(vec![PeerEntry {
                name: name_b.clone(),
                fingerprint: id_b.fingerprint.clone(),
                addrs: vec![quic_b.local_addr()],
            }]);
            quic_b.update_peers(vec![PeerEntry {
                name: name_a.clone(),
                fingerprint: id_a.fingerprint.clone(),
                addrs: vec![quic_a.local_addr()],
            }]);

            // Warm QUIC + PlaneHello exchange so both peers know each other's UDP PlaneSocket port & run.
            quic_a.warm_peer(&name_b);
            crate::rt::timeout(DIAL_TIMEOUT, async {
                while !quic_a.is_plane_ready(&name_b) || !quic_b.is_plane_ready(&name_a) {
                    crate::rt::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .context("timed out waiting for PlaneHello ready")?;

            // Attach peers to both detectors on the unified host monotonic clock domain (`shard_clock_ns()`),
            // and feed initial disk-flush + election evidence so `hyper-liveness` configures its margin
            // and transitions from `Trust::Unconfigured` to live `Trust::Trusted`.
            shared_a.with(|l| l.attach(peer_b_id)).ok_or_else(|| anyhow::anyhow!("missing liveness A"))??;
            shared_b.with(|l| l.attach(peer_a_id)).ok_or_else(|| anyhow::anyhow!("missing liveness B"))??;
            let t0 = shared_a.now_ns();
            shared_a.report_io(1, Some((t0.saturating_sub(1_000_000), t0)), None);
            shared_a.set_group_election(1, peer_b_id, Some(Duration::from_millis(200)));
            let t1 = shared_b.now_ns();
            shared_b.report_io(1, Some((t1.saturating_sub(1_000_000), t1)), None);
            shared_b.set_group_election(1, peer_a_id, Some(Duration::from_millis(200)));
            shared_a.changed();
            shared_b.changed();

            // Live heartbeats MUST flow over the UDP datagram plane, measure RTT samples, and reach
            // `Trust::Trusted` on the unified `shard_clock_ns()` clock domain.
            crate::rt::timeout(Duration::from_secs(5), async {
                loop {
                    let live = shared_a.with(|l| {
                        matches!(l.trust(peer_b_id), Some(hyper_timing::Trust::Trusted { .. }))
                            && l.round_trip(peer_b_id).is_some_and(|r| r.samples() > 0)
                    });
                    if live == Some(true) {
                        return anyhow::Ok(());
                    }
                    crate::rt::sleep(Duration::from_millis(15)).await;
                }
            })
            .await
            .context("timed out waiting for live Trust::Trusted + RTT samples")??;

            // Measure steady-state driver loop iterations over 250ms: with unified clocks,
            // `heartbeat::Plane::drive` sleeps cleanly between heartbeat intervals instead of spinning.
            let before_a = quic_a.driver_turns();
            let before_b = quic_b.driver_turns();
            crate::rt::sleep(Duration::from_millis(250)).await;
            let delta_a = quic_a.driver_turns().saturating_sub(before_a);
            let delta_b = quic_b.driver_turns().saturating_sub(before_b);
            anyhow::ensure!(
                delta_a < 250 && delta_b < 250,
                "kiln-p2p-net driver busy-spun on liveness clock mismatch: delta_a={delta_a} delta_b={delta_b}"
            );

            // Stopping `quic_b` flushes a `Stopped` heartbeat over the UDP plane and transitions
            // `shared_a` via `Change::Stopped` (and `Trust::Suspected`).
            drop(quic_b);
            let stopped_peer = crate::rt::timeout(Duration::from_secs(5), async {
                loop {
                    let peer = stopped_rx.recv().await?;
                    if peer == peer_b_id {
                        return anyhow::Ok(peer);
                    }
                }
            })
            .await
            .context("timed out waiting for Change::Stopped after dropping peer B")??;
            anyhow::ensure!(stopped_peer == peer_b_id);
            Ok(())
        })
    }

    /// P1 #4: Scoped P2P CAS chunk transfer over direct QUIC enforces `(repo, scope)` isolation:
    /// cross-repo and untrusted-vs-trusted requests return `None` (`NotFound`), while same-repo
    /// matching requests return the full verified chunk bytes.
    #[test]
    fn ad2_p2p_cas_scoped_tenant_isolation_over_quic() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let id_a = Identity::load_or_create(&dir.path().join("a"), "cas-peer-a")?;
            let id_b = Identity::load_or_create(&dir.path().join("b"), "cas-peer-b")?;

            let quic_a = PeerQuic::start("127.0.0.1:0".parse()?, &id_a, None, None)?;
            let quic_b = PeerQuic::start("127.0.0.1:0".parse()?, &id_b, None, None)?;

            let cas_caps = PeerCaps {
                transport_v1: true,
                datagram_v1: true,
                redirect_v1: false,
                cas_chunks_v1: true,
                swim_detector_v1: false,
                raft_control_v1: false,
            };
            quic_a.update_peers(vec![PeerEntry {
                name: "cas-peer-b".into(),
                fingerprint: id_b.fingerprint.clone(),
                addrs: vec![quic_b.local_addr()],
            }]);
            quic_b.update_peers(vec![PeerEntry {
                name: "cas-peer-a".into(),
                fingerprint: id_a.fingerprint.clone(),
                addrs: vec![quic_a.local_addr()],
            }]);
            quic_a.update_peer_caps(HashMap::from([("cas-peer-b".into(), cas_caps)]));
            quic_b.update_peer_caps(HashMap::from([("cas-peer-a".into(), cas_caps)]));

            let trusted_bytes = b"repo-a-trusted-main-chunk-data".to_vec();
            let trusted_digest = crate::util::sha256_hex(&trusted_bytes);
            let td_for_provider = trusted_digest.clone();
            let tb_for_provider = trusted_bytes.clone();
            quic_b.set_cas_chunk_provider(Arc::new(move |digest: &str, repo: &str, scope: &str| {
                let allowed = digest == td_for_provider
                    && repo == "repo-a"
                    && (scope == "refs/heads/main" || !scope.starts_with("untrusted/"));
                allowed.then(|| tb_for_provider.clone())
            }));

            quic_a.warm_peer("cas-peer-b");
            crate::rt::timeout(DIAL_TIMEOUT, async {
                while !quic_a.is_connected("cas-peer-b") || !quic_b.is_connected("cas-peer-a") {
                    crate::rt::sleep(Duration::from_millis(5)).await;
                }
            })
            .await?;

            // Cross-repo request MUST fail closed with None (`NotFound`).
            let cross_repo = quic_a.fetch_cas_chunk("cas-peer-b", &trusted_digest, "repo-b", "refs/heads/main", Duration::from_secs(2)).await;
            anyhow::ensure!(cross_repo.is_none(), "cross-repo P2P request must return None");

            // Untrusted PR request for trusted chunk MUST fail closed with None (`NotFound`).
            let untrusted = quic_a
                .fetch_cas_chunk("cas-peer-b", &trusted_digest, "repo-a", "untrusted/refs/pull/42/merge", Duration::from_secs(2))
                .await;
            anyhow::ensure!(untrusted.is_none(), "untrusted request for trusted P2P chunk must return None");

            // Same-repo trusted request MUST succeed and return exact chunk bytes!
            let ok = quic_a
                .fetch_cas_chunk("cas-peer-b", &trusted_digest, "repo-a", "refs/heads/feature", Duration::from_secs(2))
                .await;
            anyhow::ensure!(ok.as_deref() == Some(trusted_bytes.as_slice()), "same-repo trusted P2P request must succeed");
            Ok(())
        })
    }

    /// K2 deliverable 2 & 5(b): outbound-only two-stage `P2pOutboundShedder` is opt-in (off by
    /// default), Stage 1 sheds `SnapshotBulk` only, Stage 2 adds `RaftData`, while rank-0
    /// `Control`/`RaftControl` and rank-1 `SessionRpc` stay unconditionally protected.
    #[test]
    fn k2_p2p_outbound_shedder_opt_in_and_two_stage_protects_control_and_rpc() {
        let calm = crate::headroom::Pressure::default();
        let strained = crate::headroom::Pressure { write_pressure_pm: 1_200, ..Default::default() };
        let alarmed = crate::headroom::Pressure { alarmed: true, ..Default::default() };

        // Disabled (default opt-in): stage stays 0 regardless of overload/pressure.
        assert_eq!(p2p_shed_stage(false, 2, false, alarmed), 0);
        // Server opt-in drives Stage 1 and Stage 2.
        assert_eq!(p2p_shed_stage(true, 1, false, calm), 1);
        assert_eq!(p2p_shed_stage(true, 2, false, calm), 2);
        // Runner opt-in drives Stage 1 (strained) and Stage 2 (alarmed).
        assert_eq!(p2p_shed_stage(false, 0, true, calm), 0);
        assert_eq!(p2p_shed_stage(false, 0, true, strained), 1);
        assert_eq!(p2p_shed_stage(false, 0, true, alarmed), 2);

        let t0 = Instant::now();
        let mut shedder = P2pOutboundShedder::default();
        assert_eq!(shedder.decide(P2pClass::SnapshotBulk, t0), ShedDecision::Admit);

        // Stage 1: sheds SnapshotBulk only.
        shedder.sync(1, t0);
        assert_eq!(shedder.decide(P2pClass::Control, t0), ShedDecision::Admit);
        assert_eq!(shedder.decide(P2pClass::RaftControl, t0), ShedDecision::Admit);
        assert_eq!(shedder.decide(P2pClass::SessionRpc, t0), ShedDecision::Admit);
        assert_eq!(shedder.decide(P2pClass::RaftData, t0), ShedDecision::Admit);
        assert_eq!(shedder.decide(P2pClass::SnapshotBulk, t0), ShedDecision::Shed);

        // Stage 2: sheds SnapshotBulk + RaftData, unconditionally protecting rank 0 & rank 1.
        let t1 = t0 + Duration::from_secs(1);
        shedder.sync(2, t1);
        assert_eq!(shedder.decide(P2pClass::Control, t1), ShedDecision::Admit);
        assert_eq!(shedder.decide(P2pClass::RaftControl, t1), ShedDecision::Admit);
        assert_eq!(shedder.decide(P2pClass::SessionRpc, t1), ShedDecision::Admit);
        assert_eq!(shedder.decide(P2pClass::RaftData, t1), ShedDecision::Shed);
        assert_eq!(shedder.decide(P2pClass::SnapshotBulk, t1), ShedDecision::Shed);

        // Auto-expires cleanly after P2P_OUTBOUND_SHED_WINDOW.
        let expired = t1 + P2P_OUTBOUND_SHED_WINDOW + Duration::from_millis(1);
        assert_eq!(shedder.decide(P2pClass::SnapshotBulk, expired), ShedDecision::Admit);
        assert_eq!(shedder.decide(P2pClass::RaftData, expired), ShedDecision::Admit);
    }

    /// K2 deliverable 2 & 5(b): live loopback direct QUIC delivers Raft control + `ContextControl`
    /// over dedicated rank-0 `LANE_RAFT_CONTROL` when `raft_control_v1 == true` (without touching
    /// `LANE_CONTROL`'s `PlaneHello`), and falls back cleanly to `LANE_RAFT_DATA` when
    /// `raft_control_v1 == false` or a control frame exceeds `4800 B`.
    #[test]
    fn k2_raft_control_lane_e2e_delivery_and_legacy_fallback_over_direct_quic() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let id_a = Identity::load_or_create(&dir.path().join("a"), "rc-peer-a")?;
            let id_b = Identity::load_or_create(&dir.path().join("b"), "rc-peer-b")?;

            let (a_tx, _a_rx) =
                crate::memory::queue::unbounded::<ConvoRaftIn>(&crate::memory::owners::CHANNELS);
            let (b_tx, b_rx) =
                crate::memory::queue::unbounded::<ConvoRaftIn>(&crate::memory::owners::CHANNELS);

            let quic_a = PeerQuic::start("127.0.0.1:0".parse()?, &id_a, None, Some(a_tx))?;
            let quic_b = PeerQuic::start("127.0.0.1:0".parse()?, &id_b, None, Some(b_tx))?;

            // Opt-in runner load-shedding flag defaults to false and toggles lock-free.
            anyhow::ensure!(!quic_a.load_shedding_enabled());
            quic_a.set_load_shedding_enabled(true);
            anyhow::ensure!(quic_a.load_shedding_enabled());
            quic_a.set_load_shedding_enabled(false);

            // Disable UDP datagram plane so all Raft control rides QUIC lanes (`LANE_RAFT_CONTROL` vs fallback).
            let rc_caps = PeerCaps {
                transport_v1: true,
                datagram_v1: false,
                redirect_v1: false,
                cas_chunks_v1: false,
                swim_detector_v1: false,
                raft_control_v1: true,
            };
            quic_a.update_peers(vec![PeerEntry {
                name: "rc-peer-b".into(),
                fingerprint: id_b.fingerprint.clone(),
                addrs: vec![quic_b.local_addr()],
            }]);
            quic_b.update_peers(vec![PeerEntry {
                name: "rc-peer-a".into(),
                fingerprint: id_a.fingerprint.clone(),
                addrs: vec![quic_a.local_addr()],
            }]);
            quic_a.update_peer_caps(HashMap::from([("rc-peer-b".into(), rc_caps)]));
            quic_b.update_peer_caps(HashMap::from([("rc-peer-a".into(), rc_caps)]));

            quic_a.warm_peer("rc-peer-b");
            crate::rt::timeout(DIAL_TIMEOUT, async {
                while !quic_a.is_connected("rc-peer-b") || !quic_b.is_connected("rc-peer-a") {
                    crate::rt::sleep(Duration::from_millis(5)).await;
                }
            })
            .await?;

            // 1. raft_control_v1 == true: Heartbeat + ContextControl ride LANE_RAFT_CONTROL;
            //    oversized >4800B ContextControl & DataAppend ride LANE_RAFT_DATA.
            let hb = Message {
                msg_type: MessageType::MsgHeartbeat,
                to: node_id("rc-peer-b"),
                from: node_id("rc-peer-a"),
                term: 9,
                ..Default::default()
            }
            .encode_to_vec();
            let ctx_ctrl = Message {
                msg_type: MessageType::MsgHeartbeat,
                to: node_id("rc-peer-b"),
                from: node_id("rc-peer-a"),
                term: 9,
                context: b"KPV1-probe-1".to_vec(),
                ..Default::default()
            }
            .encode_to_vec();
            let oversized_ctx = Message {
                msg_type: MessageType::MsgHeartbeat,
                to: node_id("rc-peer-b"),
                from: node_id("rc-peer-a"),
                term: 9,
                context: vec![0x42; 5000],
                ..Default::default()
            }
            .encode_to_vec();
            let data_append = Message {
                msg_type: MessageType::MsgAppend,
                to: node_id("rc-peer-b"),
                from: node_id("rc-peer-a"),
                term: 9,
                entries: vec![Entry { data: vec![0x33; 2048], ..Default::default() }],
                ..Default::default()
            }
            .encode_to_vec();

            anyhow::ensure!(quic_a.send_convo_raft("rc-peer-b", "rc-hb", "rc-peer-a", &hb));
            anyhow::ensure!(quic_a.send_convo_raft("rc-peer-b", "rc-ctx", "rc-peer-a", &ctx_ctrl));
            anyhow::ensure!(quic_a.send_convo_raft("rc-peer-b", "rc-big-ctx", "rc-peer-a", &oversized_ctx));
            anyhow::ensure!(quic_a.send_convo_raft("rc-peer-b", "rc-data", "rc-peer-a", &data_append));

            let mut received = HashMap::new();
            crate::rt::timeout(Duration::from_secs(5), async {
                while received.len() < 4 {
                    let frame = b_rx.recv().await?;
                    received.insert(frame.session, frame.bytes);
                }
                anyhow::Ok(())
            })
            .await??;
            anyhow::ensure!(received.get("rc-hb") == Some(&hb));
            anyhow::ensure!(received.get("rc-ctx") == Some(&ctx_ctrl));
            anyhow::ensure!(received.get("rc-big-ctx") == Some(&oversized_ctx));
            anyhow::ensure!(received.get("rc-data") == Some(&data_append));

            // 2. Flip peer caps to legacy `!raft_control_v1`: control falls back to LANE_RAFT_DATA cleanly.
            let legacy_caps = PeerCaps { raft_control_v1: false, ..rc_caps };
            quic_a.update_peer_caps(HashMap::from([("rc-peer-b".into(), legacy_caps)]));
            anyhow::ensure!(quic_a.send_convo_raft("rc-peer-b", "legacy-hb", "rc-peer-a", &hb));
            let legacy = crate::rt::timeout(Duration::from_secs(3), b_rx.recv()).await??;
            anyhow::ensure!(legacy.session == "legacy-hb" && legacy.bytes == hb);
            Ok(())
        })
    }

    /// K2 deliverable 3 & 5(c): P2P `FailSlowGrader` grades a slow peer across >= 3 peers, and
    /// `DiskSlow`/`DiskCaughtUp` updates degraded flags and `cas_chunk_peers` preference order
    /// without dropping live connections.
    #[test]
    fn k2_p2p_fail_slow_and_disk_slow_deprioritize_cas_peers_without_disconnect() -> anyhow::Result<()> {
        // 1. Deterministic FailSlowGrader check across 4 peers (3 healthy @ 10ms, 1 slow @ 100ms).
        let t0 = Instant::now();
        let mut grader = FailSlowGrader::new(crate::net::FAIL_SLOW_CONFIG, t0)?;
        let mut cursor = t0;
        for _window in 0..4 {
            for step in 1..=6 {
                let at = cursor + Duration::from_millis(step * 1500);
                let _ = grader.record(1, Duration::from_millis(10), at);
                let _ = grader.record(2, Duration::from_millis(10), at);
                let _ = grader.record(3, Duration::from_millis(10), at);
                let _ = grader.record(4, Duration::from_millis(100), at);
            }
            cursor += crate::net::FAIL_SLOW_CONFIG.window;
            let _ = grader.evaluate(cursor);
        }
        anyhow::ensure!(grader.grade(1) == Some(FailSlowGrade::Healthy));
        anyhow::ensure!(grader.grade(4) == Some(FailSlowGrade::Drain));

        // 2. Live PeerQuic DiskSlow deprioritizes degraded peer in `cas_chunk_peers` without closing.
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let id_a = Identity::load_or_create(&dir.path().join("a"), "fs-a")?;
            let id_b = Identity::load_or_create(&dir.path().join("b"), "fs-b")?;
            let id_c = Identity::load_or_create(&dir.path().join("c"), "fs-c")?;

            let quic_a = PeerQuic::start("127.0.0.1:0".parse()?, &id_a, None, None)?;
            let quic_b = PeerQuic::start("127.0.0.1:0".parse()?, &id_b, None, None)?;
            let quic_c = PeerQuic::start("127.0.0.1:0".parse()?, &id_c, None, None)?;

            let caps = PeerCaps {
                transport_v1: true,
                datagram_v1: true,
                redirect_v1: false,
                cas_chunks_v1: true,
                swim_detector_v1: false,
                raft_control_v1: true,
            };
            quic_a.update_peers(vec![
                PeerEntry { name: "fs-b".into(), fingerprint: id_b.fingerprint.clone(), addrs: vec![quic_b.local_addr()] },
                PeerEntry { name: "fs-c".into(), fingerprint: id_c.fingerprint.clone(), addrs: vec![quic_c.local_addr()] },
            ]);
            quic_b.update_peers(vec![PeerEntry { name: "fs-a".into(), fingerprint: id_a.fingerprint.clone(), addrs: vec![quic_a.local_addr()] }]);
            quic_c.update_peers(vec![PeerEntry { name: "fs-a".into(), fingerprint: id_a.fingerprint.clone(), addrs: vec![quic_a.local_addr()] }]);
            quic_a.update_peer_caps(HashMap::from([("fs-b".into(), caps), ("fs-c".into(), caps)]));

            quic_a.warm_peer("fs-b");
            quic_a.warm_peer("fs-c");
            crate::rt::timeout(DIAL_TIMEOUT, async {
                while !quic_a.is_connected("fs-b") || !quic_a.is_connected("fs-c") {
                    crate::rt::sleep(Duration::from_millis(5)).await;
                }
            })
            .await?;
            anyhow::ensure!(quic_a.cas_chunk_peers() == vec!["fs-b".to_owned(), "fs-c".to_owned()]);

            // Deliver DiskSlow for fs-b: fs-b stays connected, marked degraded, and moves behind fs-c.
            let before_disk_events = p2p_disk_slow_events();
            let _ = quic_a.0.tx.try_send(Cmd::PeerDiskSlow { peer: node_id("fs-b"), slow: true });
            quic_a.0.wake.notify();
            crate::rt::timeout(Duration::from_secs(2), async {
                while !quic_a.is_peer_disk_slow("fs-b") {
                    crate::rt::sleep(Duration::from_millis(5)).await;
                }
            })
            .await?;
            anyhow::ensure!(quic_a.is_connected("fs-b"), "DiskSlow must NEVER drop a live connection");
            anyhow::ensure!(quic_a.is_peer_degraded("fs-b"));
            anyhow::ensure!(p2p_disk_slow_events() > before_disk_events);
            anyhow::ensure!(quic_a.cas_chunk_peers() == vec!["fs-c".to_owned(), "fs-b".to_owned()]);

            // DiskCaughtUp restores healthy ordering cleanly.
            let _ = quic_a.0.tx.try_send(Cmd::PeerDiskSlow { peer: node_id("fs-b"), slow: false });
            quic_a.0.wake.notify();
            crate::rt::timeout(Duration::from_secs(2), async {
                while quic_a.is_peer_disk_slow("fs-b") {
                    crate::rt::sleep(Duration::from_millis(5)).await;
                }
            })
            .await?;
            anyhow::ensure!(!quic_a.is_peer_degraded("fs-b"));
            anyhow::ensure!(quic_a.cas_chunk_peers() == vec!["fs-b".to_owned(), "fs-c".to_owned()]);
            Ok(())
        })
    }

    /// K2 deliverable 4 & 5(d): per-peer P2P dial `CircuitBreaker` syncs jittered `Open { until }`
    /// into `failed_until`, resets cleanly when `UpdatePeers` changes `addrs`, and cancels an
    /// interrupted `HalfOpen` dial probe via `on_cancel()` without wedging `ProbeLimitReached`.
    #[test]
    fn k2_p2p_dial_circuit_breaker_syncs_failed_until_resets_and_cancels_half_open() -> anyhow::Result<()> {
        // 1. Deterministic state machine check for jittered open, reset, and HalfOpen cancel.
        let t0 = Instant::now();
        let cb = CircuitBreaker::new(P2P_DIAL_BREAKER_CONFIG)?;
        let mut st = PeerState::new("dead".into(), vec!["127.0.0.1:19991".parse()?], PeerCaps::default(), cb);
        anyhow::ensure!(st.dial_breaker.allow(t0).is_ok());
        st.dial_probe_inflight = true;
        st.dial_probe_inflight = false;
        st.dial_breaker.on_failure_jittered(t0, 0x1234_5678);
        let open_until = match st.dial_breaker.state(t0) {
            BreakerState::Open { until } => until,
            other => anyhow::bail!("expected Open state after dial failure, got {other:?}"),
        };
        anyhow::ensure!(open_until >= t0 + DIAL_TIMEOUT, "jittered open must stay >= DIAL_TIMEOUT");
        anyhow::ensure!(matches!(st.dial_breaker.allow(t0), Err(BreakerRefusal::Open { .. })));

        // Advance past open_until -> enter HalfOpen probe, then interrupt via cancel_dial_probe().
        let t_probe = open_until + Duration::from_millis(1);
        anyhow::ensure!(st.dial_breaker.allow(t_probe).is_ok());
        st.dial_probe_inflight = true;
        // While in-flight, a second probe is refused with ProbeLimitReached.
        anyhow::ensure!(matches!(
            st.dial_breaker.allow(t_probe),
            Err(BreakerRefusal::ProbeLimitReached { .. })
        ));
        // Canceling on disconnect/remove_peer frees the HalfOpen slot immediately.
        st.cancel_dial_probe();
        anyhow::ensure!(
            st.dial_breaker.allow(t_probe).is_ok(),
            "cancel_dial_probe must release HalfOpen slot instead of wedging ProbeLimitReached"
        );
        // Reset on address change closes the breaker cleanly.
        st.dial_breaker.reset();
        st.dial_probe_inflight = false;
        anyhow::ensure!(matches!(st.dial_breaker.state(t_probe), BreakerState::Closed));

        // 2. Live PeerQuic dial breaker trips on silent blackhole, syncs `failed_until`
        //    (`has_direct == false`), and clears immediately on `UpdatePeers` with new `addrs`.
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let id_a = Identity::load_or_create(&dir.path().join("a"), "cb-a")?;
            let id_dead = Identity::load_or_create(&dir.path().join("dead"), "cb-dead")?;
            let quic_a = PeerQuic::start("127.0.0.1:0".parse()?, &id_a, None, None)?;
            let blackhole = std::net::UdpSocket::bind("127.0.0.1:0")?;
            let dead_addr = blackhole.local_addr()?;

            quic_a.update_peers(vec![PeerEntry {
                name: "cb-dead".into(),
                fingerprint: id_dead.fingerprint.clone(),
                addrs: vec![dead_addr],
            }]);
            anyhow::ensure!(quic_a.has_direct("cb-dead"));
            let trips_before = p2p_dial_breaker_trips();
            let res = quic_a.begin_harness_message("cb-dead", "s1", Some(1), "{}".into())?.await;
            anyhow::ensure!(matches!(res, Err(DirectSendErr::PreSend(_))));
            anyhow::ensure!(p2p_dial_breaker_trips() > trips_before);
            anyhow::ensure!(!quic_a.has_direct("cb-dead"), "open dial breaker must sync failed_until");

            // Changing peer addrs resets dial_breaker and restores `has_direct == true` immediately.
            let blackhole2 = std::net::UdpSocket::bind("127.0.0.1:0")?;
            quic_a.update_peers(vec![PeerEntry {
                name: "cb-dead".into(),
                fingerprint: id_dead.fingerprint.clone(),
                addrs: vec![blackhole2.local_addr()?],
            }]);
            anyhow::ensure!(quic_a.has_direct("cb-dead"), "addr change must clear dial breaker cooldown");
            drop(blackhole);
            drop(blackhole2);
            Ok(())
        })
    }

    /// K4 cross-subsystem E2E integration test across K0 + K1 + K2 + K3 + K4:
    /// - K0: negotiates `P2P_SWIM_DETECTOR_V1 + P2P_RAFT_CONTROL_V1` via `proto::feature::for_session_host`
    ///   into `PeerCaps` (and verifies `detector == false` gates SWIM/liveness off).
    /// - K1: two live `PeerQuic` endpoints exchange real UDP `heartbeat::Plane` liveness + SWIM `Detector`
    ///   `Ping`/`Ack` + busy-healthy `SwimFrame::Extend` frames triggered by `note_local_progress()`.
    /// - K2: delivers `LANE_RAFT_CONTROL` (`P2pKind::RaftControl`, rank `0`) unstarved while opt-in
    ///   `P2pOutboundShedder` (`set_load_shedding_enabled(true)`) actively sheds outbound bulk
    ///   `SnapshotBulk` and `RaftData` traffic and increments lock-free telemetry exported on `/metrics`.
    /// - K3: live 3-voter Raft group wired to `shared_a` + `Membership` (`GroupHealth`, `FlappingDetector`)
    ///   and `QuorumGuard` commits proposals over live `PeerQuic` and stays strictly healthy and unbroken
    ///   (`3 -> 2` even-quorum shrink forbidden, zero wedged peers, `Trust::Trusted` preserved).
    #[test]
    fn k4_e2e_swim_detector_extend_raft_control_under_shedding_and_quorum_group_health() -> anyhow::Result<()> {
        use hyper_durable::{
            EntryRef, EvictionDecision, Fatal, Output as DurableOutput, Point, RamStore, Replica,
            ShrinkDecision, StateMachine, Unbounded,
        };
        use hyper_raft::proto::{ConfChangeV2, ConfState};
        use std::task::Waker;

        struct K4Machine {
            applied: Point,
            conf: ConfState,
        }
        impl K4Machine {
            fn new(voters: Vec<u64>) -> Self {
                Self {
                    applied: Point { index: 0, term: 0 },
                    conf: ConfState { voters, ..ConfState::default() },
                }
            }
        }
        impl StateMachine for K4Machine {
            type Answer = ();
            fn apply(&mut self, entry: &EntryRef<'_>, _answers: &mut Vec<()>) -> Result<(), Fatal> {
                self.applied = Point { index: entry.index, term: entry.term };
                Ok(())
            }
            fn apply_change(
                &mut self,
                at: Point,
                _change: &ConfChangeV2,
                configuration: &ConfState,
            ) -> Result<(), Fatal> {
                self.applied = at;
                self.conf = configuration.clone();
                Ok(())
            }
            fn durable(&self) -> Point {
                self.applied
            }
            fn configuration(&self) -> &ConfState {
                &self.conf
            }
            fn acts_at_start(&self, _entry: &EntryRef<'_>) -> bool {
                false
            }
            fn image(&mut self, _into: &mut Vec<u8>) -> Result<(Point, ConfState), Fatal> {
                Ok((self.applied, self.conf.clone()))
            }
            fn image_bytes(&self) -> Option<u64> {
                Some(0)
            }
            fn install(
                &mut self,
                _image: &[u8],
                at: Point,
                configuration: &ConfState,
            ) -> Result<(), Fatal> {
                self.applied = at;
                self.conf = configuration.clone();
                Ok(())
            }
            fn install_configuration(
                &mut self,
                at: Point,
                configuration: &ConfState,
            ) -> Result<(), Fatal> {
                self.applied = at;
                self.conf = configuration.clone();
                Ok(())
            }
            fn persist(&mut self) -> Result<(), Fatal> {
                Ok(())
            }
        }

        let _pressure_guard = crate::headroom::pressure_test_guard();
        crate::rt::block_on(async {
            // 0. K0 feature negotiation -> PeerCaps (and non-detector gating).
            let negotiated = crate::proto::feature::for_session_host(true, true);
            let no_detector = crate::proto::feature::for_session_host(true, false);
            anyhow::ensure!(negotiated.iter().any(|f| f == crate::proto::feature::P2P_SWIM_DETECTOR_V1));
            anyhow::ensure!(negotiated.iter().any(|f| f == crate::proto::feature::P2P_RAFT_CONTROL_V1));
            anyhow::ensure!(negotiated.iter().any(|f| f == crate::proto::feature::CONVO_LIVENESS));
            anyhow::ensure!(!no_detector.iter().any(|f| f == crate::proto::feature::P2P_SWIM_DETECTOR_V1));
            anyhow::ensure!(!no_detector.iter().any(|f| f == crate::proto::feature::CONVO_LIVENESS));
            anyhow::ensure!(no_detector.iter().any(|f| f == crate::proto::feature::P2P_RAFT_CONTROL_V1));
            let has = |feat: &str| negotiated.iter().any(|f| f == feat);
            let full_caps = PeerCaps {
                transport_v1: has(crate::proto::feature::P2P_TRANSPORT_V1),
                datagram_v1: has(crate::proto::feature::P2P_DATAGRAM_V1),
                redirect_v1: has(crate::proto::feature::P2P_REDIRECT),
                cas_chunks_v1: has(crate::proto::feature::P2P_CAS_CHUNKS),
                swim_detector_v1: has(crate::proto::feature::P2P_SWIM_DETECTOR_V1),
                raft_control_v1: has(crate::proto::feature::P2P_RAFT_CONTROL_V1),
            };
            anyhow::ensure!(
                full_caps.transport_v1
                    && full_caps.datagram_v1
                    && full_caps.swim_detector_v1
                    && full_caps.raft_control_v1
            );

            // 1. Two live PeerQuic endpoints with live UDP heartbeat::Plane + liveness::Shared.
            let dir = tempfile::tempdir()?;
            let suffix = crate::util::new_id();
            let name_a = format!("k4-e2e-a-{suffix}");
            let name_b = format!("k4-e2e-b-{suffix}");
            let name_c = format!("k4-e2e-c-{suffix}");
            let id_a = Identity::load_or_create(&dir.path().join("a"), &name_a)?;
            let id_b = Identity::load_or_create(&dir.path().join("b"), &name_b)?;
            let peer_a_id = node_id(&name_a);
            let peer_b_id = node_id(&name_b);
            let peer_c_id = node_id(&name_c);

            let (a_tx, a_rx) =
                crate::memory::queue::unbounded::<ConvoRaftIn>(&crate::memory::owners::CHANNELS);
            let (b_tx, b_rx) =
                crate::memory::queue::unbounded::<ConvoRaftIn>(&crate::memory::owners::CHANNELS);
            let quic_a = PeerQuic::start_on_node(
                "127.0.0.1:0".parse()?,
                &id_a,
                None,
                Some(a_tx),
                Some(&dir.path().join("state-a")),
            )?;
            let quic_b = PeerQuic::start_on_node(
                "127.0.0.1:0".parse()?,
                &id_b,
                None,
                Some(b_tx),
                Some(&dir.path().join("state-b")),
            )?;
            anyhow::ensure!(quic_a.has_liveness() && quic_b.has_liveness());

            quic_a.update_peers(vec![PeerEntry {
                name: name_b.clone(),
                fingerprint: id_b.fingerprint.clone(),
                addrs: vec![quic_b.local_addr()],
            }]);
            quic_b.update_peers(vec![PeerEntry {
                name: name_a.clone(),
                fingerprint: id_a.fingerprint.clone(),
                addrs: vec![quic_a.local_addr()],
            }]);
            quic_a.update_peer_caps(HashMap::from([(name_b.clone(), full_caps)]));
            quic_b.update_peer_caps(HashMap::from([(name_a.clone(), full_caps)]));

            quic_a.warm_peer(&name_b);
            crate::rt::timeout(DIAL_TIMEOUT, async {
                while !quic_a.is_plane_ready(&name_b) || !quic_b.is_plane_ready(&name_a) {
                    crate::rt::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .context("timed out waiting for PlaneHello ready on both live endpoints")?;

            // 2. Live 3-voter Raft group (A <-> B over live PeerQuic, C local) + Membership + QuorumGuard.
            let voters = vec![peer_a_id, peer_b_id, peer_c_id];
            let open_replica = |id: u64| -> anyhow::Result<Replica<RamStore, K4Machine, Unbounded>> {
                let s = crate::convo::raft::raft_settings(id, 4)?;
                anyhow::ensure!(s.core.forbid_even_quorum_shrink, "K3 must enable forbid_even_quorum_shrink");
                Replica::open(&s, RamStore::new(), K4Machine::new(voters.clone()), Unbounded)
                    .map_err(|e| anyhow::anyhow!("open replica {id}: {e:?}"))
            };
            let mut r_a = open_replica(peer_a_id)?;
            let mut r_b = open_replica(peer_b_id)?;
            let mut r_c = open_replica(peer_c_id)?;
            let session = "k4-e2e-raft-session";
            let shared_a = crate::liveness::Shared::get(peer_a_id);
            let shared_b = crate::liveness::Shared::get(peer_b_id);

            // Helper pumping live Raft frames between r_a and r_b over real PeerQuic, and r_c in-process.
            #[allow(clippy::too_many_arguments)]
            async fn pump_group(
                r_a: &mut Replica<RamStore, K4Machine, Unbounded>,
                r_b: &mut Replica<RamStore, K4Machine, Unbounded>,
                r_c: &mut Replica<RamStore, K4Machine, Unbounded>,
                peer_a_id: u64,
                peer_b_id: u64,
                peer_c_id: u64,
                quic_a: &PeerQuic,
                quic_b: &PeerQuic,
                name_a: &str,
                name_b: &str,
                session: &str,
                a_rx: &crate::memory::queue::Receiver<ConvoRaftIn>,
                b_rx: &crate::memory::queue::Receiver<ConvoRaftIn>,
                shared_a: &crate::liveness::Shared,
                target_applied: u64,
            ) -> anyhow::Result<()> {
                let waker = Waker::noop();
                let mut out = DurableOutput::default();
                let mut per_node = Vec::new();
                let mut outbound = Vec::new();
                for _ in 0..80 {
                    let now_ns = shared_a.now_ns();
                    while let Ok(frame) = a_rx.try_recv() {
                        if frame.session == session
                            && let Ok(m) = Message::decode(&frame.bytes)
                        {
                            let _ = r_a.step(m);
                        }
                    }
                    while let Ok(frame) = b_rx.try_recv() {
                        if frame.session == session
                            && let Ok(m) = Message::decode(&frame.bytes)
                        {
                            let _ = r_b.step(m);
                        }
                    }
                    outbound.clear();
                    for (src_id, r) in [
                        (peer_a_id, &mut *r_a),
                        (peer_b_id, &mut *r_b),
                        (peer_c_id, &mut *r_c),
                    ] {
                        per_node.clear();
                        crate::sync::group::pump(r, now_ns, waker, &mut out, &mut per_node)
                            .map_err(|e| anyhow::anyhow!("pump {src_id}: {e:?}"))?;
                        for m in per_node.drain(..) {
                            outbound.push((src_id, m));
                        }
                    }
                    for (src_id, m) in outbound.drain(..) {
                        match (src_id, m.to) {
                            (s, t) if s == peer_a_id && t == peer_b_id => {
                                let encoded = m.encode_to_vec();
                                anyhow::ensure!(quic_a.send_convo_raft(name_b, session, name_a, &encoded));
                            }
                            (s, t) if s == peer_b_id && t == peer_a_id => {
                                let encoded = m.encode_to_vec();
                                anyhow::ensure!(quic_b.send_convo_raft(name_a, session, name_b, &encoded));
                            }
                            (_, t) if t == peer_a_id => {
                                let _ = r_a.step(m);
                            }
                            (_, t) if t == peer_b_id => {
                                let _ = r_b.step(m);
                            }
                            (_, t) if t == peer_c_id => {
                                let _ = r_c.step(m);
                            }
                            _ => {}
                        }
                    }
                    let leader_idx = r_a.applied().index;
                    if r_a.is_leader()
                        && leader_idx >= target_applied
                        && r_b.applied().index == leader_idx
                        && r_c.applied().index == leader_idx
                        && r_a.in_flight() == 0
                        && r_b.in_flight() == 0
                    {
                        break;
                    }
                    crate::rt::sleep(Duration::from_millis(10)).await;
                }
                Ok(())
            }

            // Elect r_a over live PeerQuic and commit baseline entry before attaching Membership.
            r_a.campaign().map_err(|e| anyhow::anyhow!("campaign: {e:?}"))?;
            pump_group(
                &mut r_a, &mut r_b, &mut r_c, peer_a_id, peer_b_id, peer_c_id, &quic_a, &quic_b,
                &name_a, &name_b, session, &a_rx, &b_rx, &shared_a, 1,
            )
            .await?;
            anyhow::ensure!(r_a.is_leader(), "node A must win election over live PeerQuic");
            let before_baseline = r_a.applied().index;
            r_a.propose(Vec::new(), b"k4-baseline".to_vec())
                .map_err(|e| anyhow::anyhow!("propose baseline: {e:?}"))?;
            pump_group(
                &mut r_a, &mut r_b, &mut r_c, peer_a_id, peer_b_id, peer_c_id, &quic_a, &quic_b,
                &name_a, &name_b, session, &a_rx, &b_rx, &shared_a,
                before_baseline.saturating_add(1),
            )
            .await?;
            anyhow::ensure!(
                r_b.applied().index == r_a.applied().index && r_b.applied().index > before_baseline,
                "follower B must durably apply baseline entry via live PeerQuic: a={} b={}",
                r_a.applied().index,
                r_b.applied().index
            );

            // Attach K3 Membership (`GroupHealth`, `FlappingDetector`) & `QuorumGuard` to live `shared_a`.
            let gid = u128::from(peer_a_id) ^ (u128::from(peer_b_id) << 64);
            let mut m_a = crate::convo::liveness::Membership::new(shared_a.clone(), gid, None, true);
            let guard = crate::convo::liveness::default_quorum_guard();
            m_a.reconcile(&mut r_a, true)?;
            shared_b
                .with(|l| l.attach(peer_a_id))
                .ok_or_else(|| anyhow::anyhow!("missing liveness B"))??;
            let t0 = shared_a.now_ns();
            shared_a.report_io(gid, Some((t0.saturating_sub(1_000_000), t0)), None);
            shared_a.set_group_election(gid, peer_b_id, Some(Duration::from_millis(200)));
            let t1 = shared_b.now_ns();
            shared_b.report_io(gid, Some((t1.saturating_sub(1_000_000), t1)), None);
            shared_b.set_group_election(gid, peer_a_id, Some(Duration::from_millis(200)));
            shared_a.changed();
            shared_b.changed();

            // Wait for live UDP heartbeats -> Trust::Trusted + RTT samples AND live SWIM Detector Ping/Ack!
            crate::rt::timeout(Duration::from_secs(5), async {
                loop {
                    let a_live = shared_a.with(|l| {
                        matches!(l.trust(peer_b_id), Some(hyper_timing::Trust::Trusted { .. }))
                            && l.round_trip(peer_b_id).is_some_and(|r| r.samples() > 0)
                    }) == Some(true);
                    let b_live = shared_b.with(|l| {
                        matches!(l.trust(peer_a_id), Some(hyper_timing::Trust::Trusted { .. }))
                            && l.round_trip(peer_a_id).is_some_and(|r| r.samples() > 0)
                    }) == Some(true);
                    let swim_live = quic_a.swim_detector_rx() > 0 && quic_b.swim_detector_rx() > 0;
                    if a_live && b_live && swim_live {
                        return anyhow::Ok(());
                    }
                    crate::rt::sleep(Duration::from_millis(15)).await;
                }
            })
            .await
            .context("timed out waiting for live UDP liveness + SWIM Detector Ping/Ack")??;
            anyhow::ensure!(shared_a.monitors(peer_b_id) && shared_b.monitors(peer_a_id));
            let _ = m_a.measure(&mut r_a);
            anyhow::ensure!(m_a.poll_group_health(&r_a).iter().all(|c| c.state != hyper_liveness::GroupState::Wedged));
            anyhow::ensure!(m_a.wedged_peers().is_empty());

            // 3. Arm opt-in P2pOutboundShedder (Stage 2) + headroom strain -> live SWIM Extend +
            //    bulk shedding while rank-0 LANE_RAFT_CONTROL delivers unstarved!
            quic_a.set_load_shedding_enabled(true);
            let shed_before = p2p_outbound_shed_frames();
            let rc_rx_before = quic_b.raft_control_rx();
            let extend_rx_before = quic_b.swim_extend_rx();
            crate::liveness::note_local_progress();
            crate::headroom::set_pressure_for_tests(crate::headroom::Pressure {
                alarmed: true,
                write_pressure_pm: 1_500,
                ..crate::headroom::Pressure::default()
            });

            // Wait until peer B actually receives a live UDP SwimFrame::Extend from peer A
            // (also confirming quic_a's P2pDriver woke on pressure_changed and armed Stage 2!).
            crate::rt::timeout(Duration::from_secs(5), async {
                while quic_b.swim_extend_rx() <= extend_rx_before {
                    crate::liveness::note_local_progress();
                    shared_a.changed();
                    crate::rt::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .context("timed out waiting for live UDP SwimFrame::Extend under headroom strain")?;

            // Flood bulk SnapshotBulk (`KRC1`) + oversized `DataAppend` (> 65_527 B max UDP payload ->
            // guaranteed `LANE_RAFT_DATA`) while Stage-2 shedding is active AND `datagram_v1 == true`,
            // then switch to `datagram_v1 == false, raft_control_v1 == true` (UDP-plane fallback window)
            // to prove rank-0 `LANE_RAFT_CONTROL` (`P2pKind::RaftControl`) delivers unstarved alongside
            // Stage-2 bulk shedding regardless of OS loopback MTU!
            let bulk_snap = [b"KRC1".as_slice(), &[0xAAu8; 4096]].concat();
            let bulk_append = Message {
                msg_type: MessageType::MsgAppend,
                to: peer_b_id,
                from: peer_a_id,
                term: r_a.term(),
                entries: vec![Entry { data: vec![0xBBu8; 70_000], ..Default::default() }],
                ..Default::default()
            }
            .encode_to_vec();
            let ctrl_1 = Message {
                msg_type: MessageType::MsgHeartbeat,
                to: peer_b_id,
                from: peer_a_id,
                term: r_a.term(),
                context: [b"K4RC-1".as_slice(), &[0x11u8; 2048]].concat(),
                ..Default::default()
            }
            .encode_to_vec();
            let ctrl_2 = Message {
                msg_type: MessageType::MsgHeartbeat,
                to: peer_b_id,
                from: peer_a_id,
                term: r_a.term(),
                context: [b"K4RC-2".as_slice(), &[0x22u8; 2048]].concat(),
                ..Default::default()
            }
            .encode_to_vec();

            // 3a. Shed bulk SnapshotBulk + RaftData while UDP datagram plane is active.
            for _ in 0..2 {
                anyhow::ensure!(quic_a.send_convo_raft(&name_b, "k4-bulk-snap", &name_a, &bulk_snap));
                anyhow::ensure!(quic_a.send_convo_raft(&name_b, "k4-bulk-data", &name_a, &bulk_append));
            }
            // 3b. Exercise rank-0 QUIC `LANE_RAFT_CONTROL` (`P2pKind::RaftControl`) directly under
            //     active Stage-2 bulk shedding (simulating UDP-plane fallback/rekey window).
            let quic_ctrl_caps = PeerCaps { datagram_v1: false, ..full_caps };
            quic_a.update_peer_caps(HashMap::from([(name_b.clone(), quic_ctrl_caps)]));
            for _ in 0..2 {
                anyhow::ensure!(quic_a.send_convo_raft(&name_b, "k4-bulk-snap", &name_a, &bulk_snap));
                anyhow::ensure!(quic_a.send_convo_raft(&name_b, "k4-bulk-data", &name_a, &bulk_append));
            }
            anyhow::ensure!(quic_a.send_convo_raft(&name_b, "k4-raft-ctrl-1", &name_a, &ctrl_1));
            anyhow::ensure!(quic_a.send_convo_raft(&name_b, "k4-raft-ctrl-2", &name_a, &ctrl_2));

            let mut got_ctrl = HashMap::new();
            let mut got_bulk = 0usize;
            crate::rt::timeout(Duration::from_secs(5), async {
                while got_ctrl.len() < 2 {
                    let frame = b_rx.recv().await?;
                    match frame.session.as_str() {
                        "k4-raft-ctrl-1" | "k4-raft-ctrl-2" => {
                            got_ctrl.insert(frame.session, frame.bytes);
                        }
                        "k4-bulk-snap" | "k4-bulk-data" => {
                            got_bulk = got_bulk.saturating_add(1);
                        }
                        _ => {}
                    }
                }
                anyhow::Ok(())
            })
            .await
            .context("timed out waiting for rank-0 LANE_RAFT_CONTROL frames under Stage-2 shedding")??;
            // Restore full dual-plane caps immediately so UDP heartbeat::Plane continues uninterrupted.
            quic_a.update_peer_caps(HashMap::from([(name_b.clone(), full_caps)]));
            anyhow::ensure!(got_ctrl.get("k4-raft-ctrl-1") == Some(&ctrl_1));
            anyhow::ensure!(got_ctrl.get("k4-raft-ctrl-2") == Some(&ctrl_2));
            anyhow::ensure!(
                quic_b.raft_control_rx() >= rc_rx_before.saturating_add(2),
                "ContextControl frames must arrive on rank-0 LANE_RAFT_CONTROL: before={rc_rx_before} after={}",
                quic_b.raft_control_rx()
            );
            anyhow::ensure!(
                got_bulk == 0,
                "Stage-2 P2pOutboundShedder must shed bulk SnapshotBulk and RaftData frames, delivered={got_bulk}"
            );
            let shed_after = p2p_outbound_shed_frames();
            anyhow::ensure!(
                shed_after >= shed_before.saturating_add(8),
                "expected >= 8 outbound frames shed, before={shed_before} after={shed_after}"
            );

            // Verify K4 lock-free Prometheus exposition exports the live shed counter cleanly.
            let prom = crate::metrics::render();
            let rendered_shed = prom
                .lines()
                .find_map(|l| l.strip_prefix("kiln_p2p_outbound_shed_frames_total "))
                .and_then(|v| v.parse::<u64>().ok())
                .context("missing kiln_p2p_outbound_shed_frames_total in metrics::render()")?;
            anyhow::ensure!(rendered_shed >= shed_after);

            // 4. Relieve pressure & verify K3 QuorumGuard + GroupHealth + live Raft commit continuity!
            crate::headroom::set_pressure_for_tests(crate::headroom::Pressure::default());
            quic_a.set_load_shedding_enabled(false);
            crate::rt::sleep(Duration::from_millis(30)).await;

            let before_post = r_a.applied().index;
            r_a.propose(Vec::new(), b"k4-after-shed".to_vec())
                .map_err(|e| anyhow::anyhow!("propose after shed: {e:?}"))?;
            pump_group(
                &mut r_a, &mut r_b, &mut r_c, peer_a_id, peer_b_id, peer_c_id, &quic_a, &quic_b,
                &name_a, &name_b, session, &a_rx, &b_rx, &shared_a,
                before_post.saturating_add(1),
            )
            .await?;
            anyhow::ensure!(
                r_b.applied().index == r_a.applied().index && r_b.applied().index > before_post,
                "follower B must stay in quorum and apply post-shedding entries over live PeerQuic: a={} b={}",
                r_a.applied().index,
                r_b.applied().index
            );

            // Verify node liveness, GroupHealth, FlappingDetector, and QuorumGuard all stay unbroken.
            anyhow::ensure!(
                shared_a.with(|l| matches!(l.trust(peer_b_id), Some(hyper_timing::Trust::Trusted { .. })))
                    == Some(true),
                "peer B must remain Trust::Trusted through shedding and SWIM Extend"
            );
            let health_changes: Vec<_> = m_a.poll_group_health(&r_a).to_vec();
            anyhow::ensure!(
                health_changes.iter().all(|c| c.state != hyper_liveness::GroupState::Wedged)
                    && m_a.wedged_peers().is_empty(),
                "GroupHealth must stay strictly healthy on live group: changes={health_changes:?} wedged={:?}",
                m_a.wedged_peers()
            );
            // Live peer B has zero suspicion; in the 3-voter group `[A, B, C]`, only the local
            // non-heartbeating member C can be suspected (`<= 1`), so `QuorumGuard` permits single-fault
            // atomic swap while strictly forbidding `3 -> 2` shrink and freezing on systemic suspects.
            let (live_b_suspect, _) =
                m_a.suspect_counts([peer_a_id, peer_b_id], peer_a_id, [peer_b_id]);
            anyhow::ensure!(live_b_suspect == 0, "live PeerQuic peer B must have 0 suspicion");
            let (suspect_voters, suspect_peers) = m_a.suspect_counts(
                r_a.configuration().voters.iter().copied(),
                peer_a_id,
                [peer_b_id, peer_c_id],
            );
            anyhow::ensure!(
                suspect_voters <= 1 && suspect_peers <= 1,
                "at most local non-networked voter C may be suspected: voters={suspect_voters} peers={suspect_peers}"
            );
            anyhow::ensure!(
                guard.check_shrink(3, 2, false) == ShrinkDecision::EvenQuorumCliff { before: 3, after: 2 },
                "QuorumGuard must forbid 3 -> 2 even-quorum shrink"
            );
            anyhow::ensure!(
                guard.check_eviction(shared_a.now_ns(), 3, suspect_voters, suspect_peers)
                    == EvictionDecision::Allow
            );
            anyhow::ensure!(
                guard.check_eviction(shared_a.now_ns(), 3, 2, 2) == EvictionDecision::FrozenSystemic
            );
            let flap = m_a
                .observe_flapping(r_a.term(), r_a.id())
                .context("FlappingDetector must be active")?;
            anyhow::ensure!(!flap.flapping, "healthy live leader must not report flapping: {flap:?}");
            Ok(())
        })
    }
}
