//! AD-1 + W1-E. Node-pair liveness heartbeats and SWIM peer-address gossip hints ride the
//! dedicated AES-256-GCM UDP datagram plane (`hyper-datagram::Plane` + `PlaneSocket`), keyed from
//! each peer's mutual-TLS-1.3 SPKI-pinned QUIC connection exporter (`EXPORTER_LABEL`).
//!
//! Replacing per-beat 222B ECDSA-P384 signing with the shared 41B-overhead AES-256-GCM datagram
//! plane packs liveness heartbeats, SWIM address hints, and per-conversation Raft control RPCs
//! into ONE datagram per peer per flush with kernel receive timestamps (`Arrival::at_ns`).

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use hyper_datagram::{PeerId, Plane as DatagramPlane, Refusal as DatagramRefusal};
#[cfg(test)]
use hyper_datagram::{LENGTH_BYTES, OVERHEAD_BYTES};
use hyper_liveness::{Change, CorroborationKind, Output};
use hyper_swim::HostId;
use hyper_swim::codec::{Coordinate, ExtendMessage, GossipBatch, SwimFrame, SwimMessage};
use hyper_swim::detector::{Detector, OUTSTANDING as RELAY_OUTSTANDING, PingReq};
use hyper_swim::membership::{Change as SwimChange, Liveness as SwimLiveness, MemberState, Membership};
use hyper_timing::{Exposure, PathEstimate};
use serde::{Deserialize, Serialize};

use crate::convo::raft::node_id;
use crate::convo::transport::{DG_LIVENESS_HEADER_BYTES, DG_TAG_LIVENESS, DG_TAG_SWIM, PeerCaps};
use crate::liveness::{Disk, Event, Shared};
use crate::reach::quic::PeerEntry;

/// Worst-case per-heartbeat wire overhead on the `hyper-datagram` UDP control plane:
/// 41B AES-256-GCM datagram envelope (`OVERHEAD_BYTES`) + 2B message length prefix
/// (`LENGTH_BYTES`) + 1B tag + 8B `to_run` restart fence (`DG_LIVENESS_HEADER_BYTES`) = 52B
/// (down from 222B ECDSA-P384 per beat; only 11B incremental when packed beside Raft control RPCs).
#[cfg(test)]
pub(crate) const ENVELOPE_BYTES: usize = OVERHEAD_BYTES + LENGTH_BYTES + DG_LIVENESS_HEADER_BYTES;

/// Bound on SWIM membership entries held in one node's gossip view (matches fleet node bound).
const SWIM_CAPACITY: usize = 4096;
/// Maximum peer-address hints piggybacked on a single SWIM gossip frame so a hint never crowds out
/// liveness heartbeats inside an unmeasured 576B RFC 8085 datagram.
const MAX_ADDR_HINTS_PER_FRAME: usize = 4;
/// Maximum SWIM membership gossip entries piggybacked on a single `Detector` frame.
const MAX_SWIM_GOSSIP_PER_FRAME: usize = 8;
/// Upper bound on queued outbound `SwimFrame` datagrams awaiting `datagram_plane.queue`.
const MAX_OUTBOUND_SWIM_FRAMES: usize = 256;
/// Upper bound on recently issued outbound `PingReq`s retained to verify inbound `IndirectAck`s.
const MAX_SENT_PING_REQS: usize = 32;
/// Base suspicion window in told probes for `hyper_swim::Detector` witnessed extensions (`K1`).
const SWIM_EXTENSION_BASE: u32 = 4;
/// Bounded unmeasured election floor (`3 * BEAT * TICK` = 3s from `sync::group::settings`), used
/// as `hyper_swim::Detector`'s fallback `detection_budget` before `hyper-liveness` calibrates a
/// measured suspect window / path floor (NEVER `Duration::ZERO`).
const UNMEASURED_DETECTION_BUDGET: Duration = Duration::from_secs(3);
/// Minimum wake lateness (5 ms) above `2 * G` treated as local loop/wait jitter for Late Homework.
const MIN_WAIT_JITTER_NS: u64 = 5_000_000;

/// One pending relayed `Ping` issued on behalf of `asker` toward `target`.
/// Bounded to `hyper_swim::detector::OUTSTANDING` (`3`) entries per `(target, asker)`.
#[derive(Clone, Copy, Debug)]
struct PendingRelay {
    asker: HostId,
    target: HostId,
    asker_nonce: u64,
    relay_nonce: u64,
    due_ns: u64,
    nacked: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct AddrHint {
    peer: u64,
    /// Subject peer's own authenticated `hyper-liveness` run incarnation (`Peer::run`).
    run: u64,
    /// Monotonic address epoch within `run` (advanced only on observed address migration, never on
    /// observer-local suspicion transitions).
    addr_epoch: u64,
    addr: SocketAddr,
}

struct Peer {
    pin: [u8; 32],
    run: u64,
    listed: bool,
    addresses: Vec<SocketAddr>,
    last: Option<SocketAddr>,
    /// Freshness `(run, addr_epoch)` of `last`, tied to the subject peer's authenticated `run`.
    addr_freshness: (u64, u64),
    /// Negotiated capabilities from the authenticated directory.
    caps: PeerCaps,
    /// Whether this peer currently has a live keyed UDP datagram plane.
    plane_ready: bool,
    /// Monotonic `now_ns` when this node last emitted `SwimFrame::Extend` to this peer.
    last_extend_sent_ns: Option<u64>,
    /// Highest authenticated monotonic `ExtendMessage::witness` received from this peer in `run`.
    last_extend_witness: Option<u64>,
}

impl Peer {
    fn new(pin: [u8; 32]) -> Self {
        Self {
            pin,
            run: 0,
            listed: true,
            addresses: Vec::new(),
            last: None,
            addr_freshness: (0, 0),
            caps: PeerCaps::default(),
            plane_ready: false,
            last_extend_sent_ns: None,
            last_extend_witness: None,
        }
    }

    fn update_addresses(&mut self, addresses: &[SocketAddr]) {
        if self.addresses == addresses {
            return;
        }
        if self
            .last
            .is_some_and(|addr| self.addresses.contains(&addr) && !addresses.contains(&addr))
        {
            self.last = None;
        }
        self.addresses.clear();
        self.addresses.extend_from_slice(addresses);
    }

    /// Enforce AD-1 monotonicity and receiver restart fencing on an authenticated heartbeat:
    /// a sender's incarnation `beat.run` never moves backwards, and only a beat addressed to this
    /// receiver's current `local_run` may supply evidence to the live detector.
    fn accepts(&mut self, local_run: u64, to_run: u64, message: &[u8]) -> bool {
        let Ok(beat) = hyper_liveness::Heartbeat::decode(message) else {
            return false;
        };
        if beat.run == 0 || beat.run < self.run {
            return false;
        }
        if beat.run > self.run {
            self.run = beat.run;
            self.last_extend_witness = None;
        }
        to_run == local_run
    }
}

struct PendingBeat {
    bytes: [u8; hyper_liveness::MAX_BYTES],
    len: usize,
}

#[derive(Default)]
struct Sent {
    changes: Vec<Change>,
    flush: bool,
    // One latest heartbeat per attached peer. Backpressure preserves each peer's turn.
    pending: HashMap<u64, PendingBeat>,
    order: VecDeque<u64>,
}

impl Output for Sent {
    fn heartbeat(&mut self, peer: u64, msg: &[u8]) {
        if msg.len() > hyper_liveness::MAX_BYTES {
            return;
        }
        let packet = self.pending.entry(peer).or_insert_with(|| {
            self.order.push_back(peer);
            PendingBeat { bytes: [0; hyper_liveness::MAX_BYTES], len: 0 }
        });
        if let Some(dst) = packet.bytes.get_mut(..msg.len()) {
            dst.copy_from_slice(msg);
            packet.len = msg.len();
        }
    }

    fn change(&mut self, c: Change) {
        self.changes.push(c);
    }

    fn flush(&mut self) {
        self.flush = true;
    }
}

/// Encode a `DG_TAG_LIVENESS` message (`[tag, to_run_be(8), beat..]`) into `buf`.
fn encode_liveness_msg<'a>(
    to_run: u64,
    beat: &[u8],
    buf: &'a mut [u8; DG_LIVENESS_HEADER_BYTES + hyper_liveness::MAX_BYTES],
) -> Option<&'a [u8]> {
    let total = DG_LIVENESS_HEADER_BYTES.checked_add(beat.len())?;
    let out = buf.get_mut(..total)?;
    if let Some(tag) = out.first_mut() {
        *tag = DG_TAG_LIVENESS;
    }
    out.get_mut(1..DG_LIVENESS_HEADER_BYTES)?.copy_from_slice(&to_run.to_be_bytes());
    out.get_mut(DG_LIVENESS_HEADER_BYTES..total)?.copy_from_slice(beat);
    Some(out)
}

/// Decode a `DG_TAG_LIVENESS` payload (after the leading tag byte has been stripped).
fn decode_liveness_body(body: &[u8]) -> Option<(u64, &[u8])> {
    let (to_run, beat) = body.split_first_chunk::<8>()?;
    if beat.len() > hyper_liveness::MAX_BYTES {
        return None;
    }
    Some((u64::from_be_bytes(*to_run), beat))
}

/// Encode a `DG_TAG_SWIM` frame:
/// `[DG_TAG_SWIM, swim_len_le(2), SwimFrame.., postcard(Vec<AddrHint>)..]`.
///
/// `SwimFrame::Extend` ALWAYS writes zero trailing hint bytes so legacy/modern framing never
/// collides with `ExtendMessage::decode_body`.
fn encode_swim_frame(frame: &SwimFrame<'_>, hints: &[AddrHint], out: &mut Vec<u8>) -> bool {
    let mut swim_buf = Vec::new();
    frame.encode_into(&mut swim_buf);
    let Ok(swim_len) = u16::try_from(swim_buf.len()) else {
        return false;
    };
    let hint_bytes = if matches!(frame, SwimFrame::Extend(_)) || hints.is_empty() {
        Vec::new()
    } else {
        let Ok(bytes) = postcard::to_allocvec(hints) else {
            return false;
        };
        bytes
    };
    out.clear();
    out.reserve(1 + 2 + swim_buf.len() + hint_bytes.len());
    out.push(DG_TAG_SWIM);
    out.extend_from_slice(&swim_len.to_le_bytes());
    out.extend_from_slice(&swim_buf);
    out.extend_from_slice(&hint_bytes);
    true
}

/// Encode a legacy `DG_TAG_SWIM` `SwimMessage::Sync` + `AddrHint` frame.
fn encode_swim_msg(
    local: u64,
    run: u64,
    digest: u64,
    entries: &[(HostId, MemberState)],
    hints: &[AddrHint],
    out: &mut Vec<u8>,
) -> bool {
    let frame = SwimFrame::Core(SwimMessage::Sync {
        from: HostId(local),
        boot_nonce: run,
        digest,
        pull: false,
        gossip: GossipBatch::Entries(entries),
    });
    encode_swim_frame(&frame, hints, out)
}

/// Decode a `DG_TAG_SWIM` payload (after the leading tag byte has been stripped).
/// Slices `swim_raw` by `swim_len_le(2)` BEFORE decoding `SwimFrame::decode(swim_raw)` so legacy
/// `Sync` + `AddrHint` frames decode seamlessly alongside `SwimFrame::Extend`.
fn decode_swim_body(body: &[u8]) -> Option<(SwimFrame<'_>, Vec<AddrHint>)> {
    let (len_bytes, rest) = body.split_first_chunk::<2>()?;
    let swim_len = usize::from(u16::from_le_bytes(*len_bytes));
    let (swim_raw, hints_raw) = rest.split_at_checked(swim_len)?;
    let frame = SwimFrame::decode(swim_raw).ok()?;
    let hints = if hints_raw.is_empty() || matches!(frame, SwimFrame::Extend(_)) {
        Vec::new()
    } else {
        postcard::from_bytes::<Vec<AddrHint>>(hints_raw).ok()?
    };
    Some((frame, hints))
}

/// Lock-free monotonic progress witness for SWIM Late Homework (`ExtendMessage.witness`),
/// combining server shard/pool/WAL progress with runner event-loop progress (`K1`).
fn current_witness() -> u64 {
    crate::shard_health::total_runs()
        .wrapping_add(crate::convo::wal::global_flushes())
        .wrapping_add(crate::pool_health::store_committed_calls())
        .wrapping_add(crate::liveness::local_progress())
}

/// Derive `hyper_swim::Detector`'s `detection_budget` from `hyper-liveness`'s measured suspect
/// window (`PairReport::freshness`) and node stability floor (`Liveness::floor`), falling back to
/// `UNMEASURED_DETECTION_BUDGET` when uncalibrated (NEVER `Duration::ZERO`).
fn derive_detection_budget(l: &hyper_liveness::Liveness, peers: &HashMap<u64, Peer>) -> Duration {
    let suspect_window = peers
        .keys()
        .filter_map(|&id| l.report(id).and_then(|r| r.freshness))
        .max();
    let path_floor = l.floor();
    match (suspect_window, path_floor) {
        (Some(w), Some(f)) => w.max(f).max(Duration::from_millis(1)),
        (Some(w), None) => w.max(Duration::from_millis(1)),
        (None, Some(f)) => f.max(UNMEASURED_DETECTION_BUDGET),
        (None, None) => UNMEASURED_DETECTION_BUDGET,
    }
}

fn detector_resolution() -> Duration {
    Duration::from_nanos(hyper_rt::machine::clock::shard_clock_step_ns().max(1))
}

fn new_detector(me: u64, exposure: Exposure, budget: Duration) -> Detector {
    let cap = NonZeroUsize::new(SWIM_CAPACITY).unwrap_or(NonZeroUsize::MIN);
    let mut detector = Detector::new(HostId(me), exposure, cap, detector_resolution(), budget);
    detector.set_extension_base(SWIM_EXTENSION_BASE);
    detector
}

/// Liveness + SWIM `Detector` + peer-address gossip state feeding `hyper-datagram::Plane`.
pub(super) struct Plane {
    me: u64,
    shared: Arc<Shared>,
    peers: HashMap<u64, Peer>,
    disk: Disk,
    state: Sent,
    /// Active SWIM failure detector (`hyper-swim::Detector`) for `swim_detector_v1 && plane_ready` peers.
    detector: Detector,
    /// Legacy `hyper-swim::Membership` view used exclusively for `!swim_detector_v1` `Sync` gossip.
    legacy_swim: Membership,
    /// Current `detection_budget` installed on `detector` (never `Duration::ZERO`).
    detection_budget: Duration,
    /// Pending legacy SWIM `(member, state)` changes to piggyback on legacy `Sync` frames.
    swim_dirty: Vec<(HostId, MemberState)>,
    /// Pending peer UDP address hints to piggyback on outgoing peer datagrams.
    addr_hints: Vec<AddrHint>,
    /// Peers that still need the current legacy SWIM gossip / `AddrHint` batch.
    swim_targets: VecDeque<u64>,
    /// Bounded outbound queue of encoded `DG_TAG_SWIM` `Detector` / relay / `Extend` frames.
    swim_outbox: VecDeque<(u64, Vec<u8>)>,
    /// Bounded `PingReq` relay table (`<= RELAY_OUTSTANDING` per `(target, asker)`).
    relays: HashMap<(HostId, HostId), VecDeque<PendingRelay>>,
    /// Fast lookup from relay `Ping::nonce` -> `(target, asker)` to intercept relayed `Ack`s.
    relay_by_nonce: HashMap<u64, (HostId, HostId)>,
    /// Bounded record of recently issued outbound `(relay, target, nonce)` `PingReq`s so inbound
    /// `IndirectAck`s are verified before corroborating `hyper-liveness`.
    sent_ping_reqs: VecDeque<(HostId, HostId, u64)>,
    /// Reusable scratch buffer for `Detector::poll` indirect probe requests.
    ping_reqs_buf: Vec<PingReq>,
    /// True when incoming SWIM traffic or enrollment requires a `Detector::poll` pass.
    swim_dirty_drive: bool,
    /// True when self-refutation (`Change::Refuted`) was observed and Late Homework should fire.
    self_suspected_seen: bool,
    /// Cached `hyper_liveness::Liveness::own_disk_slow()` from the latest liveness poll.
    own_disk_slow: bool,
    /// True when the latest wake observed local loop/wait jitter past `max(2 * G, 5 ms)`.
    wait_jitter: bool,
    /// Latest measured timer granularity `G` from `hyper-liveness`.
    last_granularity: Option<Duration>,
    /// Witness value last emitted via `SwimFrame::Extend` (initialized at open).
    last_extend_sent_witness: Option<u64>,
    saved: Option<Exposure>,
    measured_floor: Option<Duration>,
    observed_revision: Option<u64>,
    received: bool,
    wake: Option<(u64, Instant)>,
    swim_wake: Option<(u64, Instant)>,
    relay_wake: Option<(u64, Instant)>,
}

impl Plane {
    pub(super) fn open(dir: &Path, name: &str, wake: &Arc<crate::rt::Notify>) -> Result<Self> {
        let me = node_id(name);
        let shared = Shared::get(me);
        let disk = Disk::open(dir, &shared, wake)?;
        let cap = NonZeroUsize::new(SWIM_CAPACITY).unwrap_or(NonZeroUsize::MIN);
        let initial_history = shared.with(|l| l.history()).unwrap_or_default();
        let detector = new_detector(me, initial_history, UNMEASURED_DETECTION_BUDGET);
        let legacy_swim = Membership::new(HostId(me), cap);
        Ok(Self {
            me,
            shared,
            peers: HashMap::new(),
            disk,
            state: Sent::default(),
            detector,
            legacy_swim,
            detection_budget: UNMEASURED_DETECTION_BUDGET,
            swim_dirty: Vec::new(),
            addr_hints: Vec::new(),
            swim_targets: VecDeque::new(),
            swim_outbox: VecDeque::new(),
            relays: HashMap::new(),
            relay_by_nonce: HashMap::new(),
            sent_ping_reqs: VecDeque::new(),
            ping_reqs_buf: Vec::new(),
            swim_dirty_drive: false,
            self_suspected_seen: false,
            own_disk_slow: false,
            wait_jitter: false,
            last_granularity: None,
            last_extend_sent_witness: Some(current_witness()),
            saved: None,
            measured_floor: None,
            observed_revision: None,
            received: false,
            wake: None,
            swim_wake: None,
            relay_wake: None,
        })
    }

    pub(super) fn incarnation(&self) -> (std::sync::Weak<Shared>, u64) {
        (Arc::downgrade(&self.shared), self.disk.generation)
    }

    pub(super) fn local_run(&self) -> u64 {
        self.disk.run
    }

    fn is_swim_eligible(&self, peer_id: u64) -> bool {
        self.peers
            .get(&peer_id)
            .is_some_and(|p| p.caps.swim_detector_v1 && p.plane_ready)
    }

    fn has_detector_peers(&self) -> bool {
        self.peers.values().any(|p| p.caps.swim_detector_v1 && p.plane_ready)
    }

    fn detector_allows_member(&self, peer_id: u64) -> bool {
        self.is_swim_eligible(peer_id)
    }

    fn measured_rtt_for(&self, peer_id: u64) -> Option<Duration> {
        self.shared
            .with_generation(self.disk.generation, |l| {
                l.round_trip(peer_id)
                    .filter(|r| r.samples() > 0)
                    .map(|r| Duration::from_nanos(r.mean_ns()))
            })
            .flatten()
            .filter(|rtt| !rtt.is_zero())
    }

    fn detector_has_ineligible_members(&self) -> bool {
        self.detector
            .membership()
            .after(None)
            .any(|(host, _)| host.0 != self.me && !self.is_swim_eligible(host.0))
    }

    /// Rebuild `self.detector` so any peer that became `!is_swim_eligible` is evicted without
    /// faulting `Exposure` (`on_failure`), while preserving self-incarnation monotonicity,
    /// eligible peers' `Alive`/`Suspect` states, calibrated RTTs, and pruning stale relays/outbox.
    fn rebuild_detector(&mut self) {
        let old_exposure = self.detector.exposure();
        let old_self = self.detector.membership().state(HostId(self.me));
        let mut eligible_peers: Vec<(u64, Option<MemberState>)> = self
            .peers
            .keys()
            .copied()
            .filter(|&id| id != self.me && self.is_swim_eligible(id))
            .map(|id| {
                let prev = self
                    .detector
                    .membership()
                    .state(HostId(id))
                    .filter(|s| s.liveness != SwimLiveness::Dead);
                (id, prev)
            })
            .collect();
        eligible_peers.sort_unstable_by_key(|(id, _)| *id);

        let mut new_det = new_detector(self.me, old_exposure, self.detection_budget);
        if let Some(state) = old_self.filter(|s| s.incarnation > 0) {
            let _ = new_det.apply(
                HostId(self.me),
                MemberState { liveness: SwimLiveness::Alive, incarnation: state.incarnation },
            );
            let new_inc = new_det.membership().local_incarnation();
            if new_inc > 0 {
                let _ = self.legacy_swim.advance_incarnation_past(new_inc.saturating_sub(1));
            }
        }
        for &(id, prev_state) in &eligible_peers {
            let host = HostId(id);
            let enrolled = match self.measured_rtt_for(id) {
                Some(rtt) => new_det.join_measured(host, rtt).is_ok(),
                None => new_det.join(host).is_ok(),
            };
            if enrolled
                && let Some(state) = prev_state
                && !(state.liveness == SwimLiveness::Alive && state.incarnation == 0)
            {
                let _ = new_det.apply(host, state);
            }
        }
        self.detector = new_det;

        let peers = &self.peers;
        let eligible = |id: u64| {
            peers
                .get(&id)
                .is_some_and(|p| p.caps.swim_detector_v1 && p.plane_ready)
        };
        let relay_by_nonce = &mut self.relay_by_nonce;
        self.relays.retain(|(target, asker), queue| {
            let keep = eligible(target.0) && eligible(asker.0);
            if !keep {
                for entry in queue.iter() {
                    relay_by_nonce.remove(&entry.relay_nonce);
                }
            }
            keep
        });
        self.sent_ping_reqs
            .retain(|(relay, target, _)| eligible(relay.0) && eligible(target.0));
        self.swim_outbox.retain(|(target, _)| eligible(*target));
        self.ping_reqs_buf.clear();
        self.swim_dirty_drive = !eligible_peers.is_empty();
        self.swim_wake = None;
        let earliest = self.earliest_relay_deadline();
        self.relay_wake = match (earliest, self.relay_wake) {
            (None, _) => None,
            (Some(due), Some((old_due, old_inst))) if due == old_due => Some((due, old_inst)),
            (Some(due), Some((old_due, old_inst))) if due > old_due => {
                old_inst.checked_add(Duration::from_nanos(due - old_due)).map(|i| (due, i))
            }
            (Some(due), _) => Self::wake_from_ns(Some(due), self.shared.now_ns(), self.relay_wake),
        };
    }

    fn ensure_detector_enrolled(&mut self, peer_id: u64) {
        if peer_id == self.me || !self.is_swim_eligible(peer_id) {
            return;
        }
        let host = HostId(peer_id);
        if self.detector.membership().state(host).is_some() {
            return;
        }
        let enrolled = match self.measured_rtt_for(peer_id) {
            Some(rtt) => self.detector.join_measured(host, rtt).is_ok(),
            None => self.detector.join(host).is_ok(),
        };
        if enrolled {
            self.swim_dirty_drive = true;
        }
    }

    pub(super) fn directory(&mut self, entries: &[PeerEntry]) {
        for peer in self.peers.values_mut() {
            peer.listed = false;
        }
        for e in entries {
            let id = node_id(&e.name);
            let mut pin = [0; 32];
            if hex::decode_to_slice(&e.fingerprint, &mut pin).is_err() {
                continue;
            }
            let peer = self.peers.entry(id).or_insert_with(|| Peer::new(pin));
            if peer.pin != pin {
                *peer = Peer::new(pin);
            }
            peer.listed = true;
            peer.update_addresses(&e.addrs);
        }
        self.peers.retain(|_, peer| peer.listed);
        if self.detector_has_ineligible_members() {
            self.rebuild_detector();
        }
        // Prune pending relays whose asker or target left the directory.
        let peers = &self.peers;
        let relay_by_nonce = &mut self.relay_by_nonce;
        self.relays.retain(|(target, asker), queue| {
            let keep = peers.contains_key(&target.0) && peers.contains_key(&asker.0);
            if !keep {
                for entry in queue.iter() {
                    relay_by_nonce.remove(&entry.relay_nonce);
                }
            }
            keep
        });
        if self.earliest_relay_deadline().is_none() {
            self.relay_wake = None;
        }
    }

    /// Update per-peer negotiated capabilities (`PeerCaps`) from the authenticated directory.
    pub(super) fn set_peer_caps(&mut self, caps: &HashMap<String, PeerCaps>) {
        for peer in self.peers.values_mut() {
            peer.caps = PeerCaps::default();
        }
        let mut eligible_ids = Vec::new();
        for (name, &peer_caps) in caps {
            let id = node_id(name);
            if let Some(peer) = self.peers.get_mut(&id) {
                peer.caps = peer_caps;
                if peer.caps.swim_detector_v1 && peer.plane_ready {
                    eligible_ids.push(id);
                }
            }
        }
        if self.detector_has_ineligible_members() {
            self.rebuild_detector();
        }
        for id in eligible_ids {
            self.ensure_detector_enrolled(id);
        }
        if !self.has_detector_peers() {
            self.swim_wake = None;
        }
    }

    /// Record whether `peer` currently has an active keyed UDP datagram plane (`PlaneHello`
    /// installed and `datagram_v1` enabled) so SWIM probing only targets connected peers.
    pub(super) fn set_peer_plane_ready(&mut self, peer: PeerId, ready: bool) {
        let should_enroll = if let Some(p) = self.peers.get_mut(&peer) {
            p.plane_ready = ready;
            ready && p.caps.swim_detector_v1
        } else {
            false
        };
        if should_enroll {
            self.ensure_detector_enrolled(peer);
        } else {
            if self.detector_has_ineligible_members() {
                self.rebuild_detector();
            }
            if !self.has_detector_peers() {
                self.swim_wake = None;
            }
        }
    }

    /// Record a peer's advertised `run` incarnation learned via an authenticated `PlaneHello`.
    pub(super) fn note_peer_run(&mut self, peer_id: u64, run: u64) {
        if run == 0 {
            return;
        }
        if let Some(p) = self.peers.get_mut(&peer_id)
            && run > p.run
        {
            p.run = run;
            p.last_extend_witness = None;
        }
    }

    /// Record an authenticated peer's UDP `PlaneSocket` address and queue a SWIM gossip hint so
    /// other fleet peers learn migrated NAT/LAN endpoints rapidly.
    pub(super) fn note_peer_plane_addr(&mut self, peer_id: u64, addr: SocketAddr) {
        let Some(peer) = self.peers.get_mut(&peer_id) else {
            return;
        };
        if peer.last == Some(addr) {
            return;
        }
        peer.last = Some(addr);
        let next_epoch = if peer.run > peer.addr_freshness.0 {
            1
        } else {
            peer.addr_freshness.1.saturating_add(1)
        };
        let hint_run = peer.run.max(peer.addr_freshness.0);
        peer.addr_freshness = (hint_run, next_epoch);
        let hint = AddrHint { peer: peer_id, run: hint_run, addr_epoch: next_epoch, addr };
        if let Some(slot) = self.addr_hints.iter_mut().find(|h| h.peer == peer_id) {
            *slot = hint;
        } else if self.addr_hints.len() < MAX_ADDR_HINTS_PER_FRAME {
            self.addr_hints.push(hint);
        }
        // Schedule peer targets for the queued `AddrHint` directly without fabricating any
        // observer-local SWIM incarnation.
        self.enqueue_swim_targets(peer_id);
    }

    /// Deliver an already-authenticated `DG_TAG_LIVENESS` payload opened by
    /// `hyper_datagram::Plane::open`, stamped with the kernel receive timestamp `stamp`.
    pub(super) fn receive_liveness(
        &mut self,
        from: u64,
        from_addr: SocketAddr,
        stamp: u64,
        body: &[u8],
    ) {
        let Some((to_run, message)) = decode_liveness_body(body) else {
            return;
        };
        if !self
            .peers
            .get_mut(&from)
            .is_some_and(|p| p.accepts(self.disk.run, to_run, message))
        {
            return;
        }
        self.received = true;
        let result = self.shared.with_generation(self.disk.generation, |l| {
            let unmeasured = l.round_trip(from).is_none_or(|r| r.samples() == 0);
            let old = l.report(from).map(|r| r.configurations);
            let accepted = l.on_heartbeat(from, message, stamp, &mut self.state).is_ok();
            (
                accepted,
                accepted
                    && (unmeasured && l.round_trip(from).filter(|r| r.samples() > 0).is_some()
                        || old != l.report(from).map(|r| r.configurations)),
            )
        });
        if let Some((true, timing)) = result {
            self.note_peer_plane_addr(from, from_addr);
            if timing {
                self.shared.publish(self.disk.generation, Event::Timing(from));
            }
        }
    }

    /// Deliver an already-authenticated `DG_TAG_SWIM` payload opened by
    /// `hyper_datagram::Plane::open`. Drives `hyper_swim::Detector`, `PingReq` relaying,
    /// Late Homework (`SwimFrame::Extend`), `hyper-liveness` corroboration, legacy `Sync`
    /// self-refutation, and validated peer-address hints for already-pinned peers.
    pub(super) fn receive_swim(&mut self, from: u64, stamp: u64, body: &[u8]) -> Vec<(u64, SocketAddr)> {
        if !self.peers.contains_key(&from) {
            return Vec::new();
        }
        let Some((frame, hints)) = decode_swim_body(body) else {
            return Vec::new();
        };
        if frame.from() != HostId(from) {
            return Vec::new();
        }
        let sender_supports_detector = self
            .peers
            .get(&from)
            .is_some_and(|p| p.caps.swim_detector_v1);
        match frame {
            SwimFrame::Extend(msg) => {
                if self.is_swim_eligible(from) {
                    self.ensure_detector_enrolled(from);
                }
                let decision = self.detector.on_extend(msg);
                tracing::debug!(
                    target: "kiln.liveness",
                    node = self.me,
                    peer = from,
                    witness = msg.witness,
                    overloaded = msg.overloaded,
                    ?decision,
                    "processed SWIM ExtendMessage"
                );
                let witness_advanced = self.peers.get_mut(&from).is_some_and(|peer| {
                    let advanced = peer
                        .last_extend_witness
                        .map_or(msg.witness > 0, |prev| msg.witness > prev);
                    if advanced {
                        peer.last_extend_witness = Some(msg.witness);
                    }
                    advanced
                });
                if !msg.overloaded && witness_advanced {
                    let _ = self.shared.with_generation(self.disk.generation, |l| {
                        let _ = l.note_corroboration(from, stamp, CorroborationKind::BusyProgress);
                    });
                    self.shared.changed();
                }
            }
            SwimFrame::Core(SwimMessage::Ping { from: sender, nonce, gossip, .. }) => {
                if self.is_swim_eligible(from) {
                    self.ensure_detector_enrolled(from);
                }
                self.apply_incoming_gossip(gossip);
                let ack = self.detector.on_ping(sender);
                let coord = *self.detector.coordinate();
                let mut gossip_buf = Vec::new();
                self.detector
                    .ack_gossip_into(sender, MAX_SWIM_GOSSIP_PER_FRAME, &mut gossip_buf);
                let reply = SwimFrame::Core(SwimMessage::Ack {
                    from: HostId(self.me),
                    nonce,
                    boot_nonce: self.disk.run,
                    configuration_version: 0,
                    standing: None,
                    promise_ns: 0,
                    relay_within_ns: ack.relay_within_ns,
                    gossip: GossipBatch::Entries(&gossip_buf),
                    coordinate: Coordinate::Held(&coord),
                });
                self.enqueue_swim_frame(from, &reply, &[]);
                self.swim_dirty_drive = true;
            }
            SwimFrame::Core(SwimMessage::Ack {
                from: sender,
                nonce,
                relay_within_ns,
                gossip,
                coordinate,
                ..
            }) => {
                self.apply_incoming_gossip(gossip);
                if let Some(relay_entry) = self.take_pending_relay(sender, nonce) {
                    // Relayed `Ack` answers a `PingReq` we forwarded: emit `IndirectAck` back to
                    // `asker` and NEVER feed this relayed `Ack` into `detector.on_ack`!
                    let mut gossip_buf = Vec::new();
                    self.detector.gossip_into(MAX_SWIM_GOSSIP_PER_FRAME, &mut gossip_buf);
                    let reply = SwimFrame::Core(SwimMessage::IndirectAck {
                        from: HostId(self.me),
                        target: sender,
                        nonce: relay_entry.asker_nonce,
                        boot_nonce: self.disk.run,
                        gossip: GossipBatch::Entries(&gossip_buf),
                    });
                    self.enqueue_swim_frame(relay_entry.asker.0, &reply, &[]);
                    self.refresh_relay_wake(stamp);
                } else if !self.relay_by_nonce.contains_key(&nonce) {
                    self.detector.on_ack(sender, nonce, stamp, relay_within_ns);
                    self.detector.learn_coordinate(sender, coordinate);
                    self.swim_dirty_drive = true;
                }
            }
            SwimFrame::Core(SwimMessage::PingReq { from: asker, target, nonce: asker_nonce, gossip }) => {
                self.apply_incoming_gossip(gossip);
                if target.0 != self.me && target.0 != from {
                    if !self.is_swim_eligible(target.0) {
                        let mut gossip_buf = Vec::new();
                        self.detector.gossip_into(MAX_SWIM_GOSSIP_PER_FRAME, &mut gossip_buf);
                        let nack = SwimFrame::Core(SwimMessage::Nack {
                            from: HostId(self.me),
                            target,
                            nonce: asker_nonce,
                            boot_nonce: self.disk.run,
                            gossip: GossipBatch::Entries(&gossip_buf),
                        });
                        self.enqueue_swim_frame(asker.0, &nack, &[]);
                    } else if self.is_swim_eligible(asker.0) {
                        self.ensure_detector_enrolled(target.0);
                        let ping = self.detector.on_ping_req(asker, target, stamp);
                        self.record_pending_relay(PendingRelay {
                            asker,
                            target,
                            asker_nonce,
                            relay_nonce: ping.nonce,
                            due_ns: ping.due_ns,
                            nacked: false,
                        });
                        self.refresh_relay_wake(stamp);
                        let mut gossip_buf = Vec::new();
                        self.detector
                            .ping_gossip_into(target, MAX_SWIM_GOSSIP_PER_FRAME, &mut gossip_buf);
                        let relayed_ping = SwimFrame::Core(SwimMessage::Ping {
                            from: HostId(self.me),
                            nonce: ping.nonce,
                            boot_nonce: self.disk.run,
                            configuration_version: 0,
                            gossip: GossipBatch::Entries(&gossip_buf),
                        });
                        self.enqueue_swim_frame(target.0, &relayed_ping, &[]);
                    }
                }
            }
            SwimFrame::Core(SwimMessage::IndirectAck { from: relay, target, nonce, gossip, .. }) => {
                self.apply_incoming_gossip(gossip);
                self.detector.on_indirect_ack_from(relay, target, nonce, stamp);
                if self.take_sent_ping_req(relay, target, nonce) {
                    let _ = self.shared.with_generation(self.disk.generation, |l| {
                        let _ = l.note_corroboration(
                            target.0,
                            stamp,
                            CorroborationKind::IndirectReachable,
                        );
                    });
                    self.shared.changed();
                }
                self.swim_dirty_drive = true;
            }
            SwimFrame::Core(SwimMessage::Nack { from: relay, target, nonce, gossip, .. }) => {
                self.apply_incoming_gossip(gossip);
                self.detector.on_indirect_nack(relay, target, nonce, stamp);
                self.swim_dirty_drive = true;
            }
            SwimFrame::Core(SwimMessage::Sync { from: sender, digest, pull, gossip, .. }) => {
                let empty = gossip.is_empty();
                self.apply_incoming_gossip(gossip);
                if sender_supports_detector && pull {
                    if empty {
                        self.detector.on_sync(sender, digest, true, std::iter::empty());
                    } else {
                        let own = MemberState {
                            liveness: SwimLiveness::Alive,
                            incarnation: self.detector.membership().local_incarnation(),
                        };
                        self.detector
                            .on_sync(sender, digest, true, std::iter::once((HostId(self.me), own)));
                    }
                    self.swim_dirty_drive = true;
                }
            }
        }
        if self.has_detector_peers() {
            self.refresh_swim_wake(stamp);
        }
        let mut learned = Vec::new();
        for hint in hints {
            if hint.peer == self.me {
                continue;
            }
            if let Some(peer) = self.peers.get_mut(&hint.peer)
                && hint.run >= peer.run
                && (hint.run, hint.addr_epoch) > peer.addr_freshness
            {
                peer.addr_freshness = (hint.run, hint.addr_epoch);
                peer.last = Some(hint.addr);
                learned.push((hint.peer, hint.addr));
            }
        }
        learned
    }

    fn apply_incoming_gossip(&mut self, gossip: GossipBatch<'_>) {
        for (member, state) in gossip {
            if member.0 == self.me {
                if let Ok(Some(SwimChange::Refuted { incarnation })) =
                    self.detector.apply(member, state)
                {
                    self.self_suspected_seen = true;
                    self.swim_dirty_drive = true;
                    let _ = self.legacy_swim.advance_incarnation_past(incarnation.saturating_sub(1));
                    self.queue_swim_gossip(
                        HostId(self.me),
                        MemberState { liveness: SwimLiveness::Alive, incarnation },
                    );
                } else if let Ok(Some(SwimChange::Refuted { incarnation })) =
                    self.legacy_swim.apply(member, state)
                {
                    let _ = self.detector.rejoin_past(incarnation.saturating_sub(1));
                    self.self_suspected_seen = true;
                    self.swim_dirty_drive = true;
                    self.queue_swim_gossip(
                        HostId(self.me),
                        MemberState { liveness: SwimLiveness::Alive, incarnation },
                    );
                }
                continue;
            }
            if !self.peers.contains_key(&member.0) {
                continue;
            }
            if self.detector_allows_member(member.0) {
                let _ = self.detector.apply(member, state);
            }
            self.record_legacy_swim_state(member, state);
        }
    }

    fn record_legacy_swim_state(&mut self, member: HostId, state: MemberState) {
        if let Ok(Some(change)) = self.legacy_swim.apply(member, state) {
            match change {
                SwimChange::Adopted { member, state } => self.queue_swim_gossip(member, state),
                SwimChange::Refuted { incarnation } => self.queue_swim_gossip(
                    HostId(self.me),
                    MemberState { liveness: SwimLiveness::Alive, incarnation },
                ),
            }
        }
    }

    fn record_pending_relay(&mut self, entry: PendingRelay) {
        let key = (entry.target, entry.asker);
        let queue = self.relays.entry(key).or_default();
        while queue.len() >= RELAY_OUTSTANDING {
            if let Some(evicted) = queue.pop_front() {
                self.relay_by_nonce.remove(&evicted.relay_nonce);
            }
        }
        self.relay_by_nonce.insert(entry.relay_nonce, key);
        queue.push_back(entry);
    }

    fn take_pending_relay(&mut self, sender: HostId, nonce: u64) -> Option<PendingRelay> {
        let &(target, asker) = self.relay_by_nonce.get(&nonce)?;
        if target != sender {
            return None;
        }
        self.relay_by_nonce.remove(&nonce);
        let key = (target, asker);
        if let Some(queue) = self.relays.get_mut(&key) {
            let pos = queue.iter().position(|e| e.relay_nonce == nonce);
            let removed = pos.and_then(|idx| queue.remove(idx));
            if queue.is_empty() {
                self.relays.remove(&key);
            }
            removed
        } else {
            None
        }
    }

    fn earliest_relay_deadline(&self) -> Option<u64> {
        self.relays
            .values()
            .flat_map(|q| q.iter())
            .filter(|entry| !entry.nacked)
            .map(|entry| entry.due_ns)
            .min()
    }

    fn record_sent_ping_req(&mut self, req: PingReq) {
        let key = (req.relay, req.target, req.nonce);
        if self.sent_ping_reqs.contains(&key) {
            return;
        }
        while self.sent_ping_reqs.len() >= MAX_SENT_PING_REQS {
            self.sent_ping_reqs.pop_front();
        }
        self.sent_ping_reqs.push_back(key);
    }

    fn take_sent_ping_req(&mut self, relay: HostId, target: HostId, nonce: u64) -> bool {
        let key = (relay, target, nonce);
        if let Some(pos) = self.sent_ping_reqs.iter().position(|e| *e == key) {
            self.sent_ping_reqs.remove(pos);
            true
        } else {
            false
        }
    }

    fn enqueue_swim_frame(&mut self, target: u64, frame: &SwimFrame<'_>, hints: &[AddrHint]) {
        if !self.is_swim_eligible(target) {
            return;
        }
        let mut buf = Vec::new();
        if !encode_swim_frame(frame, hints, &mut buf) {
            return;
        }
        while self.swim_outbox.len() >= MAX_OUTBOUND_SWIM_FRAMES {
            self.swim_outbox.pop_front();
        }
        self.swim_outbox.push_back((target, buf));
    }

    fn probe_period_ns(&self) -> u64 {
        if let Some(mean) = self.detector.mean_period() {
            let ns = u64::try_from(mean.as_nanos()).unwrap_or(u64::MAX);
            if ns > 0 {
                return ns;
            }
        }
        let watched = u64::try_from(
            self.peers
                .values()
                .filter(|p| p.caps.swim_detector_v1 && p.plane_ready)
                .count(),
        )
        .unwrap_or(u64::MAX)
        .max(1);
        let spacing = watched.saturating_mul(2).saturating_sub(1);
        let probes = u64::from(SWIM_EXTENSION_BASE.max(1)).saturating_add(1);
        let periods = spacing.saturating_mul(probes).saturating_add(1);
        let budget_ns = u64::try_from(self.detection_budget.as_nanos()).unwrap_or(u64::MAX);
        budget_ns.checked_div(periods).unwrap_or(1_000_000).max(1_000_000)
    }

    fn expire_pending_relays(&mut self, now: u64) {
        let mut expired: Vec<(HostId, HostId, u64)> = Vec::new();
        for queue in self.relays.values_mut() {
            for entry in queue.iter_mut() {
                if !entry.nacked && now >= entry.due_ns {
                    entry.nacked = true;
                    expired.push((entry.asker, entry.target, entry.asker_nonce));
                }
            }
        }
        if expired.is_empty() {
            return;
        }
        let mut gossip_buf = Vec::new();
        for (asker, target, asker_nonce) in expired {
            self.detector.gossip_into(MAX_SWIM_GOSSIP_PER_FRAME, &mut gossip_buf);
            let nack = SwimFrame::Core(SwimMessage::Nack {
                from: HostId(self.me),
                target,
                nonce: asker_nonce,
                boot_nonce: self.disk.run,
                gossip: GossipBatch::Entries(&gossip_buf),
            });
            self.enqueue_swim_frame(asker.0, &nack, &[]);
        }
    }

    fn maybe_send_extend(&mut self, now: u64) {
        let witness = current_witness();
        let overloaded = crate::overload::is_strained() || self.own_disk_slow;
        let witness_advanced = self.last_extend_sent_witness != Some(witness);
        let local_stress =
            crate::headroom::pressure().strained() || overloaded || self.wait_jitter;
        self.wait_jitter = false;
        let triggered = self.self_suspected_seen || (witness_advanced && local_stress);
        if !triggered {
            return;
        }
        let period_ns = self.probe_period_ns();
        let mut targets: Vec<u64> = Vec::new();
        for (&id, peer) in &mut self.peers {
            if !peer.caps.swim_detector_v1 || !peer.plane_ready {
                continue;
            }
            if peer
                .last_extend_sent_ns
                .is_some_and(|last| now.saturating_sub(last) < period_ns)
            {
                continue;
            }
            peer.last_extend_sent_ns = Some(now);
            targets.push(id);
        }
        let frame = SwimFrame::Extend(ExtendMessage {
            from: HostId(self.me),
            nonce: 0,
            witness,
            overloaded,
        });
        for id in &targets {
            self.enqueue_swim_frame(*id, &frame, &[]);
        }
        if !targets.is_empty() {
            self.last_extend_sent_witness = Some(witness);
            self.self_suspected_seen = false;
        } else if self.self_suspected_seen {
            // Avoid spinning when all eligible peers are within their rate-limit window or absent.
            self.self_suspected_seen = false;
        }
    }

    fn wake_from_ns(due: Option<u64>, base_ns: u64, current: Option<(u64, Instant)>) -> Option<(u64, Instant)> {
        if current.map(|(w, _)| w) == due {
            return current;
        }
        due.and_then(|w| {
            Instant::now()
                .checked_add(Duration::from_nanos(w.saturating_sub(base_ns)))
                .map(|i| (w, i))
        })
    }

    fn refresh_swim_wake(&mut self, base_ns: u64) {
        let due = if self.has_detector_peers() { self.detector.wake() } else { None };
        self.swim_wake = Self::wake_from_ns(due, base_ns, self.swim_wake);
    }

    fn refresh_relay_wake(&mut self, base_ns: u64) {
        let due = self.earliest_relay_deadline();
        self.relay_wake = Self::wake_from_ns(due, base_ns, self.relay_wake);
    }

    fn enqueue_swim_targets(&mut self, exclude: u64) {
        for &peer_id in self.peers.keys() {
            if peer_id != exclude && !self.swim_targets.contains(&peer_id) {
                self.swim_targets.push_back(peer_id);
            }
        }
    }

    fn queue_swim_gossip(&mut self, member: HostId, state: MemberState) {
        if let Some(existing) = self.swim_dirty.iter_mut().find(|(m, _)| *m == member) {
            existing.1 = state;
        } else if self.swim_dirty.len() < MAX_ADDR_HINTS_PER_FRAME {
            self.swim_dirty.push((member, state));
        } else if member.0 == self.me {
            // Self-refutation MUST never be dropped: evict a non-self entry to make room.
            if let Some(pos) = self.swim_dirty.iter().position(|(m, _)| m.0 != self.me) {
                self.swim_dirty.remove(pos);
                self.swim_dirty.push((member, state));
            }
        }
        self.enqueue_swim_targets(member.0);
    }

    pub(super) fn drive(&mut self, now: u64, stop: bool) {
        let revision = self.shared.revision();
        let liveness_due = stop
            || self.received
            || self.observed_revision != Some(revision)
            || self.wake.is_none_or(|(deadline, _)| now >= deadline);

        let jitter_threshold_ns = self.last_granularity.map_or(MIN_WAIT_JITTER_NS, |g| {
            u64::try_from(g.saturating_mul(2).as_nanos())
                .unwrap_or(u64::MAX)
                .max(MIN_WAIT_JITTER_NS)
        });
        if self
            .wake
            .is_some_and(|(asked, _)| now.saturating_sub(asked) > jitter_threshold_ns)
            || self
                .swim_wake
                .is_some_and(|(asked, _)| now.saturating_sub(asked) > jitter_threshold_ns)
        {
            self.wait_jitter = true;
        }

        if liveness_due {
            self.received = false;
            self.observed_revision = Some(revision);
            let peers_ref = &self.peers;
            if let Some((due, history, disk_changed, own_disk_slow, granularity, new_budget, timing)) =
                self.shared.with_generation(self.disk.generation, |l| {
                    if let Some((asked, _)) = self.wake
                        && now >= asked
                    {
                        l.on_wait(asked, now);
                    }
                    let disk = l.own_disk_slow();
                    if stop {
                        l.stop(now, &mut self.state);
                    } else {
                        l.poll(now, &mut self.state);
                    }
                    let timing = l.granularity().zip(l.flush_mean()).and_then(|(grain, flush)| {
                        let floor = grain.saturating_add(flush);
                        self.measured_floor
                            .is_none_or(|old| old.abs_diff(floor) >= grain)
                            .then_some(floor)
                    });
                    let now_disk_slow = l.own_disk_slow();
                    let budget = derive_detection_budget(l, peers_ref);
                    (
                        l.wake(),
                        l.history(),
                        now_disk_slow != disk,
                        now_disk_slow,
                        l.granularity(),
                        budget,
                        timing,
                    )
                })
            {
                self.own_disk_slow = own_disk_slow;
                self.last_granularity = granularity;
                if new_budget != self.detection_budget {
                    self.detection_budget = new_budget;
                    self.detector.set_detection_budget(new_budget);
                }
                if let Some(floor) = timing {
                    self.measured_floor = Some(floor);
                    for peer in self.peers.keys().copied() {
                        self.shared.publish(self.disk.generation, Event::Timing(peer));
                    }
                }
                self.disk.submit(
                    (self.saved != Some(history)).then_some(history),
                    std::mem::take(&mut self.state.flush),
                );
                self.saved = Some(history);
                let changes: Vec<Change> = std::mem::take(&mut self.state.changes);
                for change in changes {
                    tracing::info!(target: "kiln.liveness", node = self.me, peer = change.peer(), ?change, "shared node liveness changed");
                    if let Change::Suspected(_) = change
                        && let Some(peer) = self.peers.get_mut(&change.peer())
                    {
                        peer.last = None;
                    }
                    self.shared.publish(self.disk.generation, Event::Change(change));
                }
                if disk_changed {
                    self.shared.publish(self.disk.generation, Event::LocalDisk);
                }
                if self.wake.map(|(w, _)| w) != due {
                    self.wake = due.and_then(|w| {
                        let clock = self.shared.now_ns();
                        Instant::now()
                            .checked_add(Duration::from_nanos(w.saturating_sub(clock)))
                            .map(|i| (w, i))
                    });
                }
            }
        }

        if stop {
            return;
        }

        // Expire timed-out `PingReq` relays at `Ping::due_ns` -> `SwimMessage::Nack`.
        if self.relay_wake.is_some_and(|(deadline, _)| now >= deadline) || !self.relays.is_empty() {
            self.expire_pending_relays(now);
            self.refresh_relay_wake(now);
        }

        // Drive `hyper_swim::Detector` strictly for enrolled `swim_detector_v1 && plane_ready` peers.
        if self.has_detector_peers() {
            let detector_due = self.swim_dirty_drive
                || self.swim_wake.is_none_or(|(deadline, _)| now >= deadline);
            if detector_due {
                self.swim_dirty_drive = false;
                let mut reqs = std::mem::take(&mut self.ping_reqs_buf);
                let ping = self.detector.poll(now, &mut reqs);
                let mut gossip_buf = Vec::new();
                for req in reqs.drain(..) {
                    self.record_sent_ping_req(req);
                    self.detector.gossip_into(MAX_SWIM_GOSSIP_PER_FRAME, &mut gossip_buf);
                    let frame = SwimFrame::Core(SwimMessage::PingReq {
                        from: HostId(self.me),
                        target: req.target,
                        nonce: req.nonce,
                        gossip: GossipBatch::Entries(&gossip_buf),
                    });
                    self.enqueue_swim_frame(req.relay.0, &frame, &[]);
                }
                self.ping_reqs_buf = reqs;
                if let Some(ping) = ping {
                    self.detector.ping_gossip_into(
                        ping.to,
                        MAX_SWIM_GOSSIP_PER_FRAME,
                        &mut gossip_buf,
                    );
                    let frame = SwimFrame::Core(SwimMessage::Ping {
                        from: HostId(self.me),
                        nonce: ping.nonce,
                        boot_nonce: self.disk.run,
                        configuration_version: 0,
                        gossip: GossipBatch::Entries(&gossip_buf),
                    });
                    self.enqueue_swim_frame(ping.to.0, &frame, &[]);
                }
                let mut sync_sent = 0usize;
                while sync_sent < 4 {
                    let Some(chunk) =
                        self.detector.sync_into(MAX_SWIM_GOSSIP_PER_FRAME, &mut gossip_buf)
                    else {
                        break;
                    };
                    sync_sent = sync_sent.saturating_add(1);
                    let frame = SwimFrame::Core(SwimMessage::Sync {
                        from: HostId(self.me),
                        boot_nonce: self.disk.run,
                        digest: chunk.digest,
                        pull: chunk.pull,
                        gossip: GossipBatch::Entries(&gossip_buf),
                    });
                    self.enqueue_swim_frame(chunk.to.0, &frame, &[]);
                }
                for finding in self.detector.findings() {
                    tracing::debug!(target: "kiln.liveness", node = self.me, ?finding, "SWIM detector finding");
                }
            }
            self.maybe_send_extend(now);
            self.refresh_swim_wake(now);
        } else {
            self.swim_wake = None;
        }
    }

    /// Queue pending node-pair liveness heartbeats, SWIM `Detector` / relay / `Extend` frames,
    /// and legacy SWIM peer-address gossip hints directly into `datagram_plane` so they pack
    /// alongside per-conversation Raft control RPCs into ONE AES-256-GCM UDP datagram per peer
    /// per flush.
    ///
    /// Returns `true` if any pending frame was deferred by `Refusal::Busy` and should be retried
    /// on the next flush turn.
    pub(super) fn queue_into_plane(&mut self, datagram_plane: &mut DatagramPlane) -> bool {
        if self.shared.generation() != self.disk.generation {
            return false;
        }
        let mut deferred = VecDeque::new();
        let mut retry_needed = false;
        let mut buf = [0u8; DG_LIVENESS_HEADER_BYTES + hyper_liveness::MAX_BYTES];

        while let Some(id) = self.state.order.pop_front() {
            let Some(msg) = self.state.pending.remove(&id) else {
                continue;
            };
            let attached = self
                .shared
                .with_generation(self.disk.generation, |l| l.trust(id).is_some())
                == Some(true);
            if !attached {
                continue;
            }
            let Some(peer) = self.peers.get(&id) else {
                continue;
            };
            let Some(raw) = msg.bytes.get(..msg.len) else {
                continue;
            };
            let Some(encoded) = encode_liveness_msg(peer.run, raw, &mut buf) else {
                continue;
            };
            match datagram_plane.queue(id, encoded) {
                Ok(()) => {}
                Err(DatagramRefusal::Busy) => {
                    self.state.pending.insert(id, msg);
                    deferred.push_back(id);
                    retry_needed = true;
                }
                Err(DatagramRefusal::UnknownPeer) => {
                    // Peer's QUIC TLS exporter epoch not installed yet; drop beat (hyper-liveness
                    // schedules the next beat automatically once the QUIC path connects).
                }
                Err(_) => {}
            }
        }
        self.state.order = deferred;

        // Drain SWIM `Detector`, `PingReq` relay, and `Extend` frames strictly for
        // `swim_detector_v1 && plane_ready` peers.
        let mut swim_deferred = VecDeque::new();
        while let Some((target, frame)) = self.swim_outbox.pop_front() {
            if !self.is_swim_eligible(target) {
                continue;
            }
            match datagram_plane.queue(target, &frame) {
                Ok(()) => {}
                Err(DatagramRefusal::Busy) => {
                    swim_deferred.push_back((target, frame));
                    retry_needed = true;
                }
                Err(_) => {}
            }
        }
        self.swim_outbox = swim_deferred;

        // Piggyback legacy SWIM `Sync` + `AddrHint`s for `!swim_detector_v1` peers, and `AddrHint`s
        // alone on `Sync` for `swim_detector_v1 && plane_ready` peers.
        if !self.swim_dirty.is_empty() || !self.addr_hints.is_empty() {
            let mut legacy_scratch = Vec::new();
            let mut modern_scratch = Vec::new();
            let legacy_ok = encode_swim_msg(
                self.me,
                self.disk.run,
                self.legacy_swim.digest(),
                &self.swim_dirty,
                &self.addr_hints,
                &mut legacy_scratch,
            );
            let modern_ok = !self.addr_hints.is_empty()
                && encode_swim_msg(
                    self.me,
                    self.disk.run,
                    self.detector.membership().digest(),
                    &[],
                    &self.addr_hints,
                    &mut modern_scratch,
                );
            let mut remaining = VecDeque::new();
            while let Some(target) = self.swim_targets.pop_front() {
                let Some(peer) = self.peers.get(&target) else {
                    continue;
                };
                let bytes = if peer.caps.swim_detector_v1 {
                    if !peer.plane_ready || !modern_ok {
                        continue;
                    }
                    modern_scratch.as_slice()
                } else {
                    if !legacy_ok {
                        continue;
                    }
                    legacy_scratch.as_slice()
                };
                match datagram_plane.queue(target, bytes) {
                    Ok(()) => {}
                    Err(DatagramRefusal::Busy) => remaining.push_back(target),
                    Err(_) => {}
                }
            }
            self.swim_targets = remaining;
            if self.swim_targets.is_empty() {
                self.swim_dirty.clear();
                self.addr_hints.clear();
            } else {
                retry_needed = true;
            }
        }

        retry_needed
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        [self.wake, self.swim_wake, self.relay_wake]
            .into_iter()
            .flatten()
            .map(|(_, i)| i)
            .min()
    }

    #[cfg(test)]
    pub(super) fn swim_digest(&self) -> u64 {
        self.legacy_swim.digest()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reach::e2e::Identity;
    use anyhow::Context as _;
    use hyper_datagram::{AdmitAll, ExporterSecret, PlaneLimits, Role, SECRET_BYTES};
    use hyper_liveness::{Heartbeat, Liveness, Settings, Write};
    use kiln_sim::queue::Queue;

    #[derive(Default)]
    struct Observed {
        changes: Vec<Change>,
    }

    impl Output for Observed {
        fn heartbeat(&mut self, _: u64, _: &[u8]) {}
        fn change(&mut self, c: Change) {
            self.changes.push(c);
        }
        fn flush(&mut self) {}
    }

    struct Pair {
        receiver_id: u64,
        sender_id: u64,
        receiver_plane: DatagramPlane,
        sender_plane: DatagramPlane,
        peers: HashMap<u64, Peer>,
        detector: Liveness,
        seen: Observed,
        wire: Queue<(SocketAddr, Vec<u8>)>,
        clock: u64,
    }

    impl Pair {
        fn new() -> Result<Self> {
            let receiver_id = node_id("a");
            let sender_id = node_id("b");
            let limits = PlaneLimits { max_peers: 8, epochs_per_peer: 2, window_limit: 256 };
            let mut receiver_plane = DatagramPlane::new(receiver_id, limits)?;
            let mut sender_plane = DatagramPlane::new(sender_id, limits)?;
            let secret = ExporterSecret::new([0x42; SECRET_BYTES]);
            sender_plane.install_epoch(receiver_id, 1, &secret, Role::Initiator)?;
            receiver_plane.install_epoch(sender_id, 1, &secret, Role::Acceptor)?;
            sender_plane.set_path(receiver_id, 1200)?;
            receiver_plane.set_path(sender_id, 1200)?;

            let peers = HashMap::from([(
                sender_id,
                Peer {
                    pin: [1; 32],
                    run: 0,
                    listed: true,
                    addresses: vec!["127.0.0.1:1".parse()?],
                    last: None,
                    addr_freshness: (0, 0),
                    caps: PeerCaps::default(),
                    plane_ready: false,
                    last_extend_sent_ns: None,
                    last_extend_witness: None,
                },
            )]);
            let mut detector = Liveness::new(Settings {
                local: receiver_id,
                run: 1,
                history: Exposure::new(),
                max_peers: 1,
                resolution: Duration::from_nanos(1),
            })?;
            detector.set_disk_apart(true);
            detector.attach(sender_id)?;
            let mut seen = Observed::default();
            detector.on_durable(Write::Log, 0, 1);
            detector.poll(2, &mut seen);
            detector.on_durable(Write::Liveness, 2, 3);
            detector.poll(3, &mut seen);
            let wake = detector.wake().context("the attached pair requested no wake")?;
            let clock = wake + 1;
            detector.on_wait(wake, clock);
            detector.poll(clock, &mut seen);
            anyhow::ensure!(detector.granularity().is_some(), "fixture lacks an observed timer wake");
            Ok(Self {
                receiver_id,
                sender_id,
                receiver_plane,
                sender_plane,
                peers,
                detector,
                seen,
                wire: Queue::new(),
                clock,
            })
        }

        fn send(&mut self, custom_plane: Option<&mut DatagramPlane>, run: u64, seq: u64, addr: &str) -> Result<()> {
            self.send_for(custom_plane, run, seq, addr, 1)
        }

        fn send_for(
            &mut self,
            custom_plane: Option<&mut DatagramPlane>,
            run: u64,
            seq: u64,
            addr: &str,
            to_run: u64,
        ) -> Result<()> {
            self.clock += 1;
            let h = Heartbeat {
                run,
                seq,
                interval_ns: 1,
                floor_ns: 1,
                ask_ns: 0,
                sent_ns: self.clock,
                late_ns: 0,
                flushes: seq + 1,
                flush_age_ns: 0,
                apart: true,
                disk_slow: false,
                echo: None,
                stopping: false,
            };
            let mut plain = [0; hyper_liveness::MAX_BYTES];
            let mut msg_buf = [0; DG_LIVENESS_HEADER_BYTES + hyper_liveness::MAX_BYTES];
            let encoded = encode_liveness_msg(to_run, h.encode(&mut plain), &mut msg_buf)
                .context("encoding test liveness message")?;
            let plane = custom_plane.unwrap_or(&mut self.sender_plane);
            plane.queue(self.receiver_id, encoded)?;
            let mut sealed_packet = Vec::new();
            plane.flush(|_, res| {
                if let Ok(bytes) = res {
                    sealed_packet = bytes.to_vec();
                }
            });
            anyhow::ensure!(!sealed_packet.is_empty(), "plane produced no sealed datagram");
            anyhow::ensure!(self.wire.push(Duration::from_nanos(self.clock), (addr.parse()?, sealed_packet)));
            Ok(())
        }

        fn receive(&mut self) -> Result<bool> {
            let (at, (from, mut packet)) = self.wire.pop().context("no packet")?;
            let Ok(opened) = self.receiver_plane.open(&mut packet, &AdmitAll) else {
                return Ok(false);
            };
            let id = opened.sender;
            let mut accepted_any = false;
            for msg in opened.messages() {
                if let Some((&DG_TAG_LIVENESS, body)) = msg.split_first()
                    && let Some((to_run, beat)) = decode_liveness_body(body)
                    && self.peers.get_mut(&id).is_some_and(|p| p.accepts(1, to_run, beat))
                {
                    let accepted = self
                        .detector
                        .on_heartbeat(id, beat, u64::try_from(at.as_nanos())?, &mut self.seen)
                        .is_ok();
                    if accepted && let Some(p) = self.peers.get_mut(&id) {
                        p.last = Some(from);
                        accepted_any = true;
                    }
                }
            }
            Ok(accepted_any)
        }
    }

    #[test]
    fn ad1_a_spoofed_heartbeat_changes_nothing() -> Result<()> {
        let mut p = Pair::new()?;
        let limits = PlaneLimits { max_peers: 8, epochs_per_peer: 2, window_limit: 256 };
        let mut spoof = DatagramPlane::new(p.sender_id, limits)?;
        // Wrong exporter secret!
        spoof.install_epoch(p.receiver_id, 1, &ExporterSecret::new([0x99; SECRET_BYTES]), Role::Initiator)?;
        spoof.set_path(p.receiver_id, 1200)?;

        p.send(Some(&mut spoof), 1, 0, "127.0.0.1:1")?;
        anyhow::ensure!(
            !p.receive()?
                && p.seen.changes.is_empty()
                && p.detector.report(p.sender_id).is_some_and(|r| r.taken == 0)
        );
        p.send(None, 1, 0, "127.0.0.1:1")?;
        anyhow::ensure!(p.receive()?);
        p.send(Some(&mut spoof), 1, 1, "127.0.0.1:2")?;
        anyhow::ensure!(!p.receive()? && p.detector.report(p.sender_id).is_some_and(|r| r.taken == 1));
        Ok(())
    }

    #[test]
    fn ad1_unrelated_socket_drains_do_not_generate_history_writes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let identity = Identity::load_or_create(dir.path(), &crate::util::new_id())?;
        let wake = Arc::new(crate::rt::Notify::new());
        let mut plane = Plane::open(dir.path(), &identity.name, &wake)?;
        plane
            .shared
            .with(|live| -> Result<()> {
                live.attach(node_id("distant-peer"))?;
                live.on_durable(Write::Log, 0, 1_000);
                Ok(())
            })
            .context("detector did not open")??;
        let now = 1_000;
        plane.drive(now, false);
        let deadline = plane.wake.context("detector did not schedule the first pair")?.0;
        anyhow::ensure!(deadline > now + 1);
        let before = plane.shared.with(|live| live.history());
        for stamp in now + 1..deadline.min(now + 1_000) {
            plane.drive(stamp, false);
        }
        anyhow::ensure!(plane.shared.with(|live| live.history()) == before);
        plane.drive(deadline, false);
        anyhow::ensure!(plane.shared.with(|live| live.history()) != before);
        Ok(())
    }

    #[test]
    fn ad1_a_heartbeat_from_an_older_run_is_refused() -> Result<()> {
        let mut p = Pair::new()?;
        p.send(None, 3, 0, "127.0.0.1:1")?;
        anyhow::ensure!(p.receive()?);
        p.send(None, 2, 1, "127.0.0.1:1")?;
        anyhow::ensure!(!p.receive()? && p.detector.report(p.sender_id).is_some_and(|r| r.taken == 1));
        Ok(())
    }

    #[test]
    fn ad1_a_restarted_receiver_requires_a_heartbeat_for_its_run() -> Result<()> {
        let mut p = Pair::new()?;
        p.send_for(None, 5, 10, "127.0.0.1:1", 0)?;
        anyhow::ensure!(!p.receive()? && p.detector.report(p.sender_id).is_some_and(|r| r.taken == 0));
        p.send(None, 4, 11, "127.0.0.1:1")?;
        anyhow::ensure!(!p.receive()? && p.seen.changes.is_empty());
        p.send(None, 5, 12, "127.0.0.1:1")?;
        anyhow::ensure!(p.receive()? && p.detector.report(p.sender_id).is_some_and(|r| r.taken == 1));
        Ok(())
    }

    #[test]
    fn ad1_a_node_changing_address_stays_the_same_peer() -> Result<()> {
        let mut p = Pair::new()?;
        for (seq, address) in [(0, "127.0.0.1:1"), (1, "127.0.0.1:2")] {
            p.send(None, 1, seq, address)?;
            anyhow::ensure!(
                p.receive()? && p.peers.get(&p.sender_id).and_then(|v| v.last) == Some(address.parse()?)
            );
        }
        anyhow::ensure!(p.detector.report(p.sender_id).is_some_and(|r| r.groups == 1 && r.taken == 2));
        Ok(())
    }

    #[test]
    fn w1e_swim_gossip_propagates_peer_address_hints_and_refutes_self_suspicion() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let id_a = Identity::load_or_create(&dir.path().join("a"), "node-a")?;
        let id_b = Identity::load_or_create(&dir.path().join("b"), "node-b")?;
        let id_c = Identity::load_or_create(&dir.path().join("c"), "node-c")?;
        let wake = Arc::new(crate::rt::Notify::new());
        let mut plane_a = Plane::open(&dir.path().join("a"), &id_a.name, &wake)?;
        let entries = vec![
            PeerEntry { name: "node-b".into(), fingerprint: id_b.fingerprint.clone(), addrs: vec!["127.0.0.1:9001".parse()?] },
            PeerEntry { name: "node-c".into(), fingerprint: id_c.fingerprint.clone(), addrs: vec!["127.0.0.1:9002".parse()?] },
        ];
        plane_a.directory(&entries);
        let before = plane_a.swim_digest();

        // Node B gossips a new address for Node C AND falsely suspects Node A -> A adopts C's
        // address AND refutes the false suspicion against itself!
        let mut msg_buf = Vec::new();
        let migrated: SocketAddr = "127.0.0.1:9999".parse()?;
        let ok = encode_swim_msg(
            node_id("node-b"),
            1,
            0,
            &[
                (HostId(node_id("node-c")), MemberState { liveness: SwimLiveness::Alive, incarnation: 2 }),
                (HostId(node_id("node-a")), MemberState { liveness: SwimLiveness::Suspect, incarnation: 0 }),
            ],
            &[AddrHint { peer: node_id("node-c"), run: 2, addr_epoch: 1, addr: migrated }],
            &mut msg_buf,
        );
        anyhow::ensure!(ok);
        let body = msg_buf.get(1..).context("missing tag")?;
        let learned = plane_a.receive_swim(node_id("node-b"), 1_000, body);
        anyhow::ensure!(learned == vec![(node_id("node-c"), migrated)]);
        anyhow::ensure!(plane_a.swim_digest() != before);
        anyhow::ensure!(
            plane_a
                .swim_dirty
                .iter()
                .any(|(m, s)| *m == HostId(node_id("node-a")) && s.liveness == SwimLiveness::Alive && s.incarnation == 1),
            "expected self-refutation queued for gossip"
        );
        Ok(())
    }

    #[test]
    fn w1e_swim_self_refutation_never_dropped_addr_hints_delivered_and_run_fenced() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let id_a = Identity::load_or_create(&dir.path().join("a"), "node-a")?;
        let id_b = Identity::load_or_create(&dir.path().join("b"), "node-b")?;
        let id_c = Identity::load_or_create(&dir.path().join("c"), "node-c")?;
        let wake = Arc::new(crate::rt::Notify::new());
        let mut plane_a = Plane::open(&dir.path().join("a"), &id_a.name, &wake)?;
        let mut entries = vec![
            PeerEntry { name: "node-b".into(), fingerprint: id_b.fingerprint.clone(), addrs: vec!["127.0.0.1:9001".parse()?] },
            PeerEntry { name: "node-c".into(), fingerprint: id_c.fingerprint.clone(), addrs: vec!["127.0.0.1:9002".parse()?] },
        ];
        for i in 0..MAX_ADDR_HINTS_PER_FRAME {
            let id_x = Identity::load_or_create(&dir.path().join(format!("x{i}")), &format!("node-x{i}"))?;
            entries.push(PeerEntry {
                name: format!("node-x{i}"),
                fingerprint: id_x.fingerprint.clone(),
                addrs: vec![format!("127.0.0.1:{}", 9100 + i).parse()?],
            });
        }
        plane_a.directory(&entries);

        // 1. Fill `swim_dirty` to capacity with non-self entries, then trigger self-refutation:
        //    self-refutation MUST evict a non-self entry and never be dropped!
        for i in 0..MAX_ADDR_HINTS_PER_FRAME {
            let pid = node_id(&format!("node-x{i}"));
            plane_a.queue_swim_gossip(HostId(pid), MemberState { liveness: SwimLiveness::Alive, incarnation: 1 });
        }
        anyhow::ensure!(plane_a.swim_dirty.len() == MAX_ADDR_HINTS_PER_FRAME);
        plane_a.queue_swim_gossip(
            HostId(node_id("node-a")),
            MemberState { liveness: SwimLiveness::Alive, incarnation: 2 },
        );
        anyhow::ensure!(
            plane_a.swim_dirty.iter().any(|(m, s)| *m == HostId(node_id("node-a")) && s.incarnation == 2),
            "self-refutation must never be dropped when swim_dirty is at capacity"
        );

        // 2. When `swim.apply` already knows node-c is Alive at a higher incarnation (returns Ok(None)),
        //    `note_peer_plane_addr` must STILL populate `swim_targets` so `addr_hints` is sent rather
        //    than wiped unsent!
        plane_a.swim_dirty.clear();
        plane_a.addr_hints.clear();
        plane_a.swim_targets.clear();
        let c_id = node_id("node-c");
        plane_a.note_peer_run(c_id, 5);
        plane_a.record_legacy_swim_state(HostId(c_id), MemberState { liveness: SwimLiveness::Alive, incarnation: 100 });
        plane_a.swim_dirty.clear();
        plane_a.swim_targets.clear();
        let fresh_addr: SocketAddr = "127.0.0.1:9555".parse()?;
        plane_a.note_peer_plane_addr(c_id, fresh_addr);
        anyhow::ensure!(
            !plane_a.addr_hints.is_empty() && plane_a.swim_targets.contains(&node_id("node-b")),
            "note_peer_plane_addr must populate swim_targets directly so addr_hints are sent"
        );

        // 3. Stale run hint (even with huge addr_epoch from a noisy suspicious observer) MUST NOT
        //    overwrite a fresher authenticated run's address!
        let mut stale_buf = Vec::new();
        let stale_addr: SocketAddr = "127.0.0.1:9444".parse()?;
        anyhow::ensure!(encode_swim_msg(
            node_id("node-b"),
            1,
            0,
            &[],
            &[AddrHint { peer: c_id, run: 4, addr_epoch: 999, addr: stale_addr }],
            &mut stale_buf,
        ));
        let body = stale_buf.get(1..).context("missing tag")?;
        let learned = plane_a.receive_swim(node_id("node-b"), 2_000, body);
        anyhow::ensure!(learned.is_empty(), "stale run hint must be rejected: {learned:?}");
        anyhow::ensure!(plane_a.peers.get(&c_id).and_then(|p| p.last) == Some(fresh_addr));
        Ok(())
    }

    #[test]
    fn k0_set_peer_caps_and_plane_ready_track_peer_state() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let id_a = Identity::load_or_create(&dir.path().join("a"), "node-a")?;
        let id_b = Identity::load_or_create(&dir.path().join("b"), "node-b")?;
        let id_c = Identity::load_or_create(&dir.path().join("c"), "node-c")?;
        let wake = Arc::new(crate::rt::Notify::new());
        let mut lp = Plane::open(&dir.path().join("a"), &id_a.name, &wake)?;
        let entries = vec![
            PeerEntry { name: "node-b".into(), fingerprint: id_b.fingerprint.clone(), addrs: vec!["127.0.0.1:9001".parse()?] },
            PeerEntry { name: "node-c".into(), fingerprint: id_c.fingerprint.clone(), addrs: vec!["127.0.0.1:9002".parse()?] },
        ];
        lp.directory(&entries);

        let b_id = node_id("node-b");
        let c_id = node_id("node-c");
        let b = lp.peers.get(&b_id).context("missing node-b")?;
        anyhow::ensure!(!b.plane_ready && !b.caps.swim_detector_v1 && !b.caps.raft_control_v1);

        let caps = HashMap::from([(
            "node-b".to_owned(),
            PeerCaps { swim_detector_v1: true, raft_control_v1: true, ..PeerCaps::default() },
        )]);
        lp.set_peer_caps(&caps);
        lp.set_peer_plane_ready(b_id, true);
        lp.set_peer_plane_ready(node_id("unknown-peer"), true);

        let b = lp.peers.get(&b_id).context("missing node-b")?;
        let c = lp.peers.get(&c_id).context("missing node-c")?;
        anyhow::ensure!(b.plane_ready && b.caps.swim_detector_v1 && b.caps.raft_control_v1);
        anyhow::ensure!(!c.plane_ready && !c.caps.swim_detector_v1 && !c.caps.raft_control_v1);

        // Clearing caps for node-b resets to default false; clearing plane_ready sets false.
        lp.set_peer_caps(&HashMap::new());
        lp.set_peer_plane_ready(b_id, false);
        let b = lp.peers.get(&b_id).context("missing node-b")?;
        anyhow::ensure!(!b.plane_ready && !b.caps.swim_detector_v1 && !b.caps.raft_control_v1);
        Ok(())
    }

    #[test]
    fn ad1_a_full_plane_coalesces_heartbeats_without_blocking() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let id_a = Identity::load_or_create(&dir.path().join("a"), "node-a")?;
        let id_b = Identity::load_or_create(&dir.path().join("b"), "node-b")?;
        let wake = Arc::new(crate::rt::Notify::new());
        let mut lp = Plane::open(&dir.path().join("a"), &id_a.name, &wake)?;
        let peer_id = node_id("node-b");
        lp.directory(&[PeerEntry {
            name: "node-b".into(),
            fingerprint: id_b.fingerprint.clone(),
            addrs: vec!["127.0.0.1:9001".parse()?],
        }]);
        lp.shared.with(|l| l.attach(peer_id)).context("attach")??;

        let mut dg = DatagramPlane::new(node_id("node-a"), PlaneLimits { max_peers: 4, epochs_per_peer: 2, window_limit: 64 })?;
        dg.install_epoch(peer_id, 1, &ExporterSecret::new([9; SECRET_BYTES]), Role::Initiator)?;
        // Clamp path MTU so only one small beat fits, forcing Busy on the second.
        dg.set_path(peer_id, OVERHEAD_BYTES + LENGTH_BYTES + DG_LIVENESS_HEADER_BYTES + 12)?;

        lp.state.heartbeat(peer_id, b"first-beat");
        let retry1 = lp.queue_into_plane(&mut dg);
        anyhow::ensure!(!retry1 && lp.state.pending.is_empty());

        // Second beat hits Refusal::Busy -> stays pending and coalesces with third beat!
        lp.state.heartbeat(peer_id, b"second");
        let retry2 = lp.queue_into_plane(&mut dg);
        anyhow::ensure!(retry2 && lp.state.pending.len() == 1);
        lp.state.heartbeat(peer_id, b"newest");
        let held = lp.state.pending.get(&peer_id).context("missing held beat")?;
        anyhow::ensure!(held.bytes.get(..held.len) == Some(b"newest".as_slice()));
        Ok(())
    }

    /// Helper: seal and collect all queued `DG_TAG_SWIM` messages from `lp` into `dg`, returning
    /// `(target_peer, raw_dg_swim_body)` pairs opened by the corresponding receiver `DatagramPlane`.
    fn flush_swim_bodies(
        lp: &mut Plane,
        sender_dg: &mut DatagramPlane,
        receivers: &mut HashMap<u64, DatagramPlane>,
    ) -> Result<Vec<(u64, Vec<u8>)>> {
        let _ = lp.queue_into_plane(sender_dg);
        let mut sealed: Vec<(u64, Vec<u8>)> = Vec::new();
        sender_dg.flush(|peer, res| {
            if let Ok(bytes) = res {
                sealed.push((peer, bytes.to_vec()));
            }
        });
        let mut out = Vec::new();
        for (target, mut pkt) in sealed {
            if let Some(rx) = receivers.get_mut(&target)
                && let Ok(opened) = rx.open(&mut pkt, &AdmitAll)
            {
                for msg in opened.messages() {
                    if let Some((&DG_TAG_SWIM, body)) = msg.split_first() {
                        out.push((target, body.to_vec()));
                    }
                }
            }
        }
        Ok(out)
    }

    /// Helper: drive two `hyper-liveness::Liveness` instances inside `Plane::shared` until `a`
    /// reaches a configured `Trust::Trusted { until_ns }` verdict for `b_id`, returning `(now_ns, until_ns)`.
    fn configure_liveness_pair(
        a: &mut Plane,
        b: &mut Plane,
        a_id: u64,
        b_id: u64,
        start_ns: u64,
    ) -> Result<(u64, u64)> {
        a.shared
            .with(|l| -> Result<()> {
                l.attach(b_id)?;
                l.set_election(b_id, Duration::from_millis(20))?;
                Ok(())
            })
            .context("missing shared A")??;
        b.shared
            .with(|l| -> Result<()> {
                l.attach(a_id)?;
                l.set_election(a_id, Duration::from_millis(20))?;
                Ok(())
            })
            .context("missing shared B")??;

        let addr_a: SocketAddr = "127.0.0.1:9101".parse()?;
        let addr_b: SocketAddr = "127.0.0.1:9102".parse()?;
        a.note_peer_run(b_id, b.local_run());
        b.note_peer_run(a_id, a.local_run());

        let mut now = start_ns.max(1_000_000);
        for step in 0..400u64 {
            let wake_a = a.shared.with(|l| l.wake()).flatten();
            let wake_b = b.shared.with(|l| l.wake()).flatten();
            let next = [wake_a, wake_b]
                .into_iter()
                .flatten()
                .min()
                .unwrap_or(now)
                .max(now);
            now = next.saturating_add(50_000);
            if let Some(w) = wake_a
                && now >= w
            {
                let _ = a.shared.with(|l| l.on_wait(w, now));
            }
            if let Some(w) = wake_b
                && now >= w
            {
                let _ = b.shared.with(|l| l.on_wait(w, now));
            }
            let flush = 100_000 + (step % 5) * 10_000;
            a.shared.report_io(1, Some((now, now + flush)), None);
            b.shared.report_io(1, Some((now, now + flush)), None);
            now = now.saturating_add(flush);

            let mut out_a = Sent::default();
            let mut out_b = Sent::default();
            let _ = a.shared.with(|l| l.poll(now, &mut out_a));
            let _ = b.shared.with(|l| l.poll(now, &mut out_b));
            if out_a.flush {
                let _ = a.shared.with(|l| {
                    l.on_durable(Write::Liveness, now, now + flush);
                    l.poll(now + flush, &mut out_a);
                });
            }
            if out_b.flush {
                let _ = b.shared.with(|l| {
                    l.on_durable(Write::Liveness, now, now + flush);
                    l.poll(now + flush, &mut out_b);
                });
            }
            let rtt = 200_000 + (step % 7) * 20_000;
            let mut buf = [0u8; DG_LIVENESS_HEADER_BYTES + hyper_liveness::MAX_BYTES];
            for (peer, beat) in out_a.pending {
                if peer == b_id
                    && let Some(raw) = beat.bytes.get(..beat.len)
                    && let Some(enc) = encode_liveness_msg(b.local_run(), raw, &mut buf)
                    && let Some(body) = enc.get(1..)
                {
                    b.receive_liveness(a_id, addr_a, now + rtt, body);
                }
            }
            for (peer, beat) in out_b.pending {
                if peer == a_id
                    && let Some(raw) = beat.bytes.get(..beat.len)
                    && let Some(enc) = encode_liveness_msg(a.local_run(), raw, &mut buf)
                    && let Some(body) = enc.get(1..)
                {
                    a.receive_liveness(b_id, addr_b, now + rtt, body);
                }
            }
            now = now.saturating_add(rtt);
            if let Some(Some(hyper_timing::Trust::Trusted { until_ns })) =
                a.shared.with(|l| l.configuration(b_id).and_then(|_| l.trust(b_id)))
            {
                return Ok((now, until_ns));
            }
        }
        anyhow::bail!("liveness pair did not configure")
    }

    #[test]
    fn k1_legacy_peer_interop_never_probes_unconnected_or_legacy_and_accepts_sync_hints() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let id_a = Identity::load_or_create(&dir.path().join("a"), "k1-leg-a")?;
        let id_leg = Identity::load_or_create(&dir.path().join("leg"), "k1-leg-b")?;
        let id_unconn = Identity::load_or_create(&dir.path().join("unconn"), "k1-leg-c")?;
        let id_mod = Identity::load_or_create(&dir.path().join("mod"), "k1-leg-d")?;
        let wake = Arc::new(crate::rt::Notify::new());
        let mut plane_a = Plane::open(&dir.path().join("a"), &id_a.name, &wake)?;

        anyhow::ensure!(
            plane_a.detection_budget > Duration::ZERO && plane_a.detector.extension_base() == 4,
            "Detector must use non-zero fallback budget and extension_base(4)"
        );

        let a_id = node_id("k1-leg-a");
        let leg_id = node_id("k1-leg-b");
        let unconn_id = node_id("k1-leg-c");
        let mod_id = node_id("k1-leg-d");
        plane_a.directory(&[
            PeerEntry { name: "k1-leg-b".into(), fingerprint: id_leg.fingerprint.clone(), addrs: vec!["127.0.0.1:9201".parse()?] },
            PeerEntry { name: "k1-leg-c".into(), fingerprint: id_unconn.fingerprint.clone(), addrs: vec!["127.0.0.1:9202".parse()?] },
            PeerEntry { name: "k1-leg-d".into(), fingerprint: id_mod.fingerprint.clone(), addrs: vec!["127.0.0.1:9203".parse()?] },
        ]);
        plane_a.set_peer_caps(&HashMap::from([
            ("k1-leg-b".to_owned(), PeerCaps { swim_detector_v1: false, ..PeerCaps::default() }),
            ("k1-leg-c".to_owned(), PeerCaps { swim_detector_v1: true, ..PeerCaps::default() }),
            ("k1-leg-d".to_owned(), PeerCaps { swim_detector_v1: true, ..PeerCaps::default() }),
        ]));
        // Legacy peer has plane_ready=true, unconnected modern peer has plane_ready=false, modern peer has both true.
        plane_a.set_peer_plane_ready(leg_id, true);
        plane_a.set_peer_plane_ready(unconn_id, false);
        plane_a.set_peer_plane_ready(mod_id, true);

        anyhow::ensure!(
            plane_a.detector.membership().state(HostId(leg_id)).is_none(),
            "legacy !swim_detector_v1 peer must never be enrolled in Detector"
        );
        anyhow::ensure!(
            plane_a.detector.membership().state(HostId(unconn_id)).is_none(),
            "unconnected !plane_ready peer must never be enrolled in Detector"
        );
        anyhow::ensure!(
            plane_a.detector.membership().state(HostId(mod_id)).is_some(),
            "eligible swim_detector_v1 && plane_ready peer must be enrolled in Detector"
        );

        let limits = PlaneLimits { max_peers: 8, epochs_per_peer: 2, window_limit: 128 };
        let mut dg_a = DatagramPlane::new(a_id, limits)?;
        let mut receivers = HashMap::new();
        for (idx, pid) in [leg_id, unconn_id, mod_id].into_iter().enumerate() {
            let secret = ExporterSecret::new([0x10u8.saturating_add(u8::try_from(idx).unwrap_or(0)); SECRET_BYTES]);
            dg_a.install_epoch(pid, 1, &secret, Role::Initiator)?;
            dg_a.set_path(pid, 1200)?;
            let mut rx = DatagramPlane::new(pid, limits)?;
            rx.install_epoch(a_id, 1, &secret, Role::Acceptor)?;
            rx.set_path(a_id, 1200)?;
            receivers.insert(pid, rx);
        }

        // Trigger both Detector polling and Late Homework (witness advance + local jitter).
        crate::liveness::note_local_progress();
        plane_a.wait_jitter = true;
        plane_a.drive(10_000_000, false);

        let sent = flush_swim_bodies(&mut plane_a, &mut dg_a, &mut receivers)?;
        let mut saw_mod_ping = false;
        let mut saw_mod_extend = false;
        for (target, body) in &sent {
            let (frame, hints) = decode_swim_body(body).context("decode outbound swim frame")?;
            anyhow::ensure!(
                *target != leg_id,
                "legacy peer must never receive Detector Ping/Extend frames: {frame:?}"
            );
            anyhow::ensure!(
                *target != unconn_id,
                "unconnected !plane_ready peer must never receive Detector Ping/Extend frames: {frame:?}"
            );
            if *target == mod_id {
                match frame {
                    SwimFrame::Core(SwimMessage::Ping { .. }) => saw_mod_ping = true,
                    SwimFrame::Extend(_) => {
                        anyhow::ensure!(hints.is_empty(), "SwimFrame::Extend must carry empty hints");
                        // Verify exact wire encoding has zero trailing bytes after Extend payload.
                        let (len_bytes, rest) = body.split_first_chunk::<2>().context("missing len")?;
                        let swim_len = usize::from(u16::from_le_bytes(*len_bytes));
                        anyhow::ensure!(
                            rest.len() == swim_len,
                            "SwimFrame::Extend must emit zero trailing bytes: rest={} swim_len={}",
                            rest.len(),
                            swim_len
                        );
                        saw_mod_extend = true;
                    }
                    _ => {}
                }
            }
        }
        anyhow::ensure!(saw_mod_ping, "modern peer must be probed with SwimMessage::Ping");
        anyhow::ensure!(saw_mod_extend, "modern peer must receive SwimFrame::Extend under local stress");

        // Legacy Sync + AddrHint from legacy-b is accepted cleanly AND does NOT enroll unconnected/legacy peers.
        let migrated: SocketAddr = "127.0.0.1:9988".parse()?;
        let mut sync_buf = Vec::new();
        anyhow::ensure!(encode_swim_msg(
            leg_id,
            1,
            0,
            &[(HostId(unconn_id), MemberState { liveness: SwimLiveness::Alive, incarnation: 3 })],
            &[AddrHint { peer: unconn_id, run: 1, addr_epoch: 1, addr: migrated }],
            &mut sync_buf,
        ));
        let learned = plane_a.receive_swim(leg_id, 20_000_000, sync_buf.get(1..).context("body")?);
        anyhow::ensure!(learned == vec![(unconn_id, migrated)]);
        anyhow::ensure!(
            plane_a.detector.membership().state(HostId(unconn_id)).is_none(),
            "gossip about unconnected peer must NOT enroll it into Detector"
        );

        // Address migration queues legacy Sync + AddrHint to legacy-b without fabricating swim_incarnation.
        let mod_migrated: SocketAddr = "127.0.0.1:9777".parse()?;
        plane_a.note_peer_plane_addr(mod_id, mod_migrated);
        let hint_frames = flush_swim_bodies(&mut plane_a, &mut dg_a, &mut receivers)?;
        anyhow::ensure!(
            hint_frames.iter().any(|(target, body)| {
                *target == leg_id
                    && decode_swim_body(body).is_some_and(|(frame, hints)| {
                        matches!(frame, SwimFrame::Core(SwimMessage::Sync { .. }))
                            && hints.iter().any(|h| h.peer == mod_id && h.addr == mod_migrated)
                    })
            }),
            "legacy peer must keep receiving legacy SwimMessage::Sync + AddrHint"
        );
        Ok(())
    }

    #[test]
    fn k1_detector_self_refutation_ping_req_relay_indirect_ack_corroboration_and_timeout_nack() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let id_a = Identity::load_or_create(&dir.path().join("a"), "k1-rel-a")?;
        let id_b = Identity::load_or_create(&dir.path().join("b"), "k1-rel-b")?;
        let id_c = Identity::load_or_create(&dir.path().join("c"), "k1-rel-c")?;
        let wake = Arc::new(crate::rt::Notify::new());
        let mut plane_a = Plane::open(&dir.path().join("a"), &id_a.name, &wake)?;
        let mut plane_b = Plane::open(&dir.path().join("b"), &id_b.name, &wake)?;
        let mut plane_c = Plane::open(&dir.path().join("c"), &id_c.name, &wake)?;

        let a_id = node_id("k1-rel-a");
        let b_id = node_id("k1-rel-b");
        let c_id = node_id("k1-rel-c");
        let entry_a = PeerEntry { name: "k1-rel-a".into(), fingerprint: id_a.fingerprint.clone(), addrs: vec!["127.0.0.1:9301".parse()?] };
        let entry_b = PeerEntry { name: "k1-rel-b".into(), fingerprint: id_b.fingerprint.clone(), addrs: vec!["127.0.0.1:9302".parse()?] };
        let entry_c = PeerEntry { name: "k1-rel-c".into(), fingerprint: id_c.fingerprint.clone(), addrs: vec!["127.0.0.1:9303".parse()?] };
        plane_a.directory(&[entry_b.clone(), entry_c.clone()]);
        plane_b.directory(&[entry_a.clone(), entry_c.clone()]);
        plane_c.directory(&[entry_a, entry_b]);

        let modern = PeerCaps { swim_detector_v1: true, ..PeerCaps::default() };
        let all_caps = HashMap::from([
            ("k1-rel-a".to_owned(), modern),
            ("k1-rel-b".to_owned(), modern),
            ("k1-rel-c".to_owned(), modern),
        ]);
        for p in [&mut plane_a, &mut plane_b, &mut plane_c] {
            p.set_peer_caps(&all_caps);
        }
        plane_a.set_peer_plane_ready(b_id, true);
        plane_a.set_peer_plane_ready(c_id, true);
        plane_b.set_peer_plane_ready(a_id, true);
        plane_b.set_peer_plane_ready(c_id, true);
        plane_c.set_peer_plane_ready(a_id, true);
        plane_c.set_peer_plane_ready(b_id, true);

        let mut now = 1_000_000u64;

        // 1. Self-refutation via Ping gossip: B suspects A -> A increments self incarnation and queues Extend.
        let mut suspect_ping = Vec::new();
        anyhow::ensure!(encode_swim_frame(
            &SwimFrame::Core(SwimMessage::Ping {
                from: HostId(b_id),
                nonce: 77,
                boot_nonce: plane_b.local_run(),
                configuration_version: 0,
                gossip: GossipBatch::Entries(&[(
                    HostId(a_id),
                    MemberState { liveness: SwimLiveness::Suspect, incarnation: 0 },
                )]),
            }),
            &[],
            &mut suspect_ping,
        ));
        let _ = plane_a.receive_swim(b_id, now, suspect_ping.get(1..).context("body")?);
        anyhow::ensure!(
            plane_a.detector.membership().local_incarnation() == 1,
            "Detector must refute self suspicion"
        );
        anyhow::ensure!(plane_a.self_suspected_seen, "self-refutation must arm Late Homework");
        plane_a.drive(now, false);
        anyhow::ensure!(
            plane_a.swim_outbox.iter().any(|(target, raw)| {
                *target == b_id
                    && raw.get(1..).and_then(decode_swim_body).is_some_and(|(f, _)| matches!(f, SwimFrame::Extend(_)))
            }),
            "self-refutation must emit SwimFrame::Extend to eligible peers"
        );

        // 2. Drive A's probe rotation until B answers a Ping (stating `relay_within_ns`) and A then
        //    probes C; drop the direct Ping A -> C and advance past A's expected + direct deadlines
        //    so A emits `PingReq` to relay B for C!
        let mut ping_req_to_b: Option<(u64, Vec<u8>)> = None;
        for _ in 0..16 {
            let out: Vec<(u64, Vec<u8>)> = plane_a.swim_outbox.drain(..).collect();
            for (target, raw) in out {
                let body = raw.get(1..).context("tag")?;
                let (frame, _) = decode_swim_body(body).context("decode A out")?;
                match (target, frame) {
                    (t, SwimFrame::Core(SwimMessage::Ping { .. })) if t == b_id => {
                        let _ = plane_b.receive_swim(a_id, now + 100_000, body);
                        let b_replies: Vec<_> = plane_b.swim_outbox.drain(..).collect();
                        for (bt, braw) in b_replies {
                            if bt == a_id {
                                let _ = plane_a.receive_swim(b_id, now + 200_000, braw.get(1..).context("tag")?);
                            }
                        }
                        now = now.saturating_add(300_000);
                    }
                    (t, SwimFrame::Core(SwimMessage::Ping { .. })) if t == c_id => {
                        if plane_a.detector.report(HostId(b_id)).and_then(|r| r.relay_within).is_some() {
                            // Drop direct Ping A -> C; step through `detector.wake()` (which may fire
                            // at `probe.expected` first to measure G, then at `probe.due_ns()` to
                            // enter `Stage::Indirect`) until A emits `PingReq` to B for C.
                            for _ in 0..4 {
                                let Some(w) = plane_a.detector.wake() else { break };
                                now = now.max(w).saturating_add(1);
                                plane_a.drive(now, false);
                                let after: Vec<_> = plane_a.swim_outbox.drain(..).collect();
                                for (rt, rraw) in after {
                                    if rt == b_id
                                        && let Some((SwimFrame::Core(SwimMessage::PingReq { target: req_t, nonce, .. }), _)) =
                                            rraw.get(1..).and_then(decode_swim_body)
                                        && req_t == HostId(c_id)
                                    {
                                        ping_req_to_b = Some((nonce, rraw));
                                    }
                                }
                                if ping_req_to_b.is_some() {
                                    break;
                                }
                            }
                        } else {
                            // B hasn't stated relay_within yet: deliver C's Ack cleanly so rotation advances to B.
                            let _ = plane_c.receive_swim(a_id, now + 100_000, body);
                            let c_replies: Vec<_> = plane_c.swim_outbox.drain(..).collect();
                            for (ct, craw) in c_replies {
                                if ct == a_id {
                                    let _ = plane_a.receive_swim(c_id, now + 200_000, craw.get(1..).context("tag")?);
                                }
                            }
                            now = now.saturating_add(300_000);
                        }
                    }
                    _ => {}
                }
            }
            if ping_req_to_b.is_some() {
                break;
            }
            if let Some(w) = plane_a.detector.wake() {
                now = now.max(w).saturating_add(1);
            }
            plane_a.drive(now, false);
        }
        let (asker_nonce, ping_req_raw) = ping_req_to_b.context("A never emitted PingReq to relay B for C")?;

        // 3. Deliver PingReq to relay B: B records pending relay, folds deadline into `Plane::deadline()`,
        //    and emits a relayed Ping (nonce counting down from u64::MAX) to C!
        let _ = plane_b.receive_swim(a_id, now, ping_req_raw.get(1..).context("tag")?);
        anyhow::ensure!(
            plane_b.relays.get(&(HostId(c_id), HostId(a_id))).is_some_and(|q| q.len() == 1),
            "relay B must track pending relay for (C, A)"
        );
        anyhow::ensure!(
            plane_b.relay_wake.is_some() && plane_b.deadline().is_some(),
            "Plane::deadline() must fold pending relay deadline"
        );
        let relayed_ping_raw = plane_b
            .swim_outbox
            .drain(..)
            .find_map(|(t, raw)| (t == c_id).then_some(raw))
            .context("relay B did not emit relayed Ping to C")?;
        let (SwimFrame::Core(SwimMessage::Ping { nonce: relay_nonce, .. }), _) =
            decode_swim_body(relayed_ping_raw.get(1..).context("tag")?).context("decode relayed ping")?
        else {
            anyhow::bail!("expected relayed SwimMessage::Ping to C");
        };
        anyhow::ensure!(relay_nonce == u64::MAX, "first relayed nonce must count down from u64::MAX");

        // 4. Deliver relayed Ping to C -> C replies with Ack echoing relay_nonce -> deliver to relay B.
        //    Verify B intercepts relayed Ack, emits IndirectAck to A, and does NOT feed B.detector.on_ack!
        let b_samples_before = plane_b.detector.report(HostId(c_id)).map_or(0, |r| r.timer.samples);
        let b_last_ans_before = plane_b.detector.report(HostId(c_id)).and_then(|r| r.last_answer_ns);
        let _ = plane_c.receive_swim(b_id, now + 50_000, relayed_ping_raw.get(1..).context("tag")?);
        let c_ack_raw = plane_c
            .swim_outbox
            .drain(..)
            .find_map(|(t, raw)| (t == b_id).then_some(raw))
            .context("target C did not emit Ack to relay B")?;
        let _ = plane_b.receive_swim(c_id, now + 100_000, c_ack_raw.get(1..).context("tag")?);
        anyhow::ensure!(
            plane_b.detector.report(HostId(c_id)).map_or(0, |r| r.timer.samples) == b_samples_before
                && plane_b.detector.report(HostId(c_id)).and_then(|r| r.last_answer_ns) == b_last_ans_before,
            "relayed Ack must NOT be forwarded into relay B's detector.on_ack"
        );
        let indirect_ack_raw = plane_b
            .swim_outbox
            .drain(..)
            .find_map(|(t, raw)| (t == a_id).then_some(raw))
            .context("relay B did not emit IndirectAck back to A")?;
        let (SwimFrame::Core(SwimMessage::IndirectAck { from, target, nonce, .. }), _) =
            decode_swim_body(indirect_ack_raw.get(1..).context("tag")?).context("decode indirect ack")?
        else {
            anyhow::bail!("expected SwimMessage::IndirectAck to A");
        };
        anyhow::ensure!(from == HostId(b_id) && target == HostId(c_id) && nonce == asker_nonce);

        // 5. Configure hyper-liveness between A and C right before delivering IndirectAck so C is
        //    actively `Trust::Trusted { until_ns: point_c }` (not already suspected from step 2's
        //    long direct RTO sleep), then deliver IndirectAck shortly before C's freshness point ->
        //    A credits relay B via on_indirect_ack_from AND feeds CorroborationKind::IndirectReachable!
        let (live_now, point_c) = configure_liveness_pair(&mut plane_a, &mut plane_c, a_id, c_id, now)?;
        let margin_ns = plane_a
            .shared
            .with(|l| l.configuration(c_id).map(|cfg| u64::try_from(cfg.current.margin.as_nanos()).unwrap_or(0)))
            .flatten()
            .context("A missing configured liveness margin for C")?;
        anyhow::ensure!(margin_ns > 0 && point_c > live_now);
        let corrob_at = point_c.saturating_sub(margin_ns / 4);
        let _ = plane_a.receive_swim(b_id, corrob_at, indirect_ack_raw.get(1..).context("tag")?);
        let corrob = plane_a.shared.with(|l| l.corroboration(c_id)).flatten();
        anyhow::ensure!(
            matches!(corrob, Some((until, CorroborationKind::IndirectReachable)) if until > point_c),
            "IndirectAck must corroborate hyper-liveness with IndirectReachable: {corrob:?}"
        );
        now = live_now.max(corrob_at);

        // 6. Bounded relay table (`OUTSTANDING = 3` per `(target, asker)`) + timed-out relay -> Nack!
        plane_b.swim_outbox.clear();
        for n in 100..104u64 {
            let mut req_buf = Vec::new();
            anyhow::ensure!(encode_swim_frame(
                &SwimFrame::Core(SwimMessage::PingReq {
                    from: HostId(a_id),
                    target: HostId(c_id),
                    nonce: n,
                    gossip: GossipBatch::Entries(&[]),
                }),
                &[],
                &mut req_buf,
            ));
            let _ = plane_b.receive_swim(a_id, now + n, req_buf.get(1..).context("tag")?);
        }
        let q = plane_b.relays.get(&(HostId(c_id), HostId(a_id))).context("missing relay queue")?;
        anyhow::ensure!(
            q.len() == RELAY_OUTSTANDING,
            "relay table must be bounded to OUTSTANDING={RELAY_OUTSTANDING}, got {}",
            q.len()
        );
        let latest_due = q.iter().map(|e| e.due_ns).max().context("missing due")?;
        plane_b.swim_outbox.clear();
        plane_b.drive(latest_due.saturating_add(1), false);
        let nacks: Vec<u64> = plane_b
            .swim_outbox
            .drain(..)
            .filter_map(|(t, raw)| {
                (t == a_id).then_some(raw).and_then(|r| {
                    match r.get(1..).and_then(decode_swim_body)?.0 {
                        SwimFrame::Core(SwimMessage::Nack { target, nonce, .. }) if target == HostId(c_id) => Some(nonce),
                        _ => None,
                    }
                })
            })
            .collect();
        anyhow::ensure!(
            nacks == vec![101, 102, 103],
            "timed-out relays must emit SwimMessage::Nack for the 3 retained entries: {nacks:?}"
        );
        anyhow::ensure!(
            plane_b.relay_wake.is_none(),
            "relay_wake must clear once all pending relays have NACKed"
        );
        Ok(())
    }

    #[test]
    fn k1_late_homework_extend_busy_progress_and_overloaded_denial() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let id_a = Identity::load_or_create(&dir.path().join("a"), "k1-ext-a")?;
        let id_b = Identity::load_or_create(&dir.path().join("b"), "k1-ext-b")?;
        let id_c = Identity::load_or_create(&dir.path().join("c"), "k1-ext-c")?;
        let id_d = Identity::load_or_create(&dir.path().join("d"), "k1-ext-d")?;
        let wake = Arc::new(crate::rt::Notify::new());
        let mut plane_a = Plane::open(&dir.path().join("a"), &id_a.name, &wake)?;
        let mut plane_b = Plane::open(&dir.path().join("b"), &id_b.name, &wake)?;

        let a_id = node_id("k1-ext-a");
        let b_id = node_id("k1-ext-b");
        let c_id = node_id("k1-ext-c");
        let d_id = node_id("k1-ext-d");
        plane_a.directory(&[
            PeerEntry { name: "k1-ext-b".into(), fingerprint: id_b.fingerprint.clone(), addrs: vec!["127.0.0.1:9401".parse()?] },
            PeerEntry { name: "k1-ext-c".into(), fingerprint: id_c.fingerprint.clone(), addrs: vec!["127.0.0.1:9402".parse()?] },
            PeerEntry { name: "k1-ext-d".into(), fingerprint: id_d.fingerprint.clone(), addrs: vec!["127.0.0.1:9403".parse()?] },
        ]);
        plane_b.directory(&[
            PeerEntry { name: "k1-ext-a".into(), fingerprint: id_a.fingerprint.clone(), addrs: vec!["127.0.0.1:9400".parse()?] },
        ]);
        let modern = PeerCaps { swim_detector_v1: true, ..PeerCaps::default() };
        plane_a.set_peer_caps(&HashMap::from([
            ("k1-ext-b".to_owned(), modern),
            ("k1-ext-c".to_owned(), modern),
            ("k1-ext-d".to_owned(), modern),
        ]));
        plane_b.set_peer_caps(&HashMap::from([("k1-ext-a".to_owned(), modern)]));
        plane_a.set_peer_plane_ready(b_id, true);
        plane_a.set_peer_plane_ready(c_id, true);
        plane_a.set_peer_plane_ready(d_id, true);
        plane_b.set_peer_plane_ready(a_id, true);

        let (now, point_b) = configure_liveness_pair(&mut plane_a, &mut plane_b, a_id, b_id, 1_000_000)?;
        let margin_ns = plane_a
            .shared
            .with(|l| l.configuration(b_id).map(|cfg| u64::try_from(cfg.current.margin.as_nanos()).unwrap_or(0)))
            .flatten()
            .context("missing configured margin for B")?;
        let corrob_at = point_b.saturating_sub(margin_ns / 4);

        // 1. Busy-healthy Extend (`!overloaded`, advancing witness) while B is still `Alive` in
        //    Detector STILL feeds `CorroborationKind::BusyProgress` into `hyper-liveness`!
        let mut ext_ok = Vec::new();
        anyhow::ensure!(encode_swim_frame(
            &SwimFrame::Extend(ExtendMessage { from: HostId(b_id), nonce: 0, witness: 10, overloaded: false }),
            &[],
            &mut ext_ok,
        ));
        let _ = plane_a.receive_swim(b_id, corrob_at, ext_ok.get(1..).context("tag")?);
        let corrob = plane_a.shared.with(|l| l.corroboration(b_id)).flatten();
        anyhow::ensure!(
            matches!(corrob, Some((until, CorroborationKind::BusyProgress)) if until > point_b),
            "busy-healthy Extend must corroborate hyper-liveness even before Suspect: {corrob:?}"
        );

        // 2. When B is suspected in Detector, advancing busy-healthy Extend grants extension (`periods == 2`
        //    for extension_base == 4), whereas `overloaded == true` is denied (`ExtensionDenial::Overloaded`).
        let _ = plane_a.detector.apply(
            HostId(b_id),
            MemberState { liveness: SwimLiveness::Suspect, incarnation: 0 },
        );
        let granted = plane_a.detector.on_extend(ExtendMessage {
            from: HostId(b_id),
            nonce: 0,
            witness: 11,
            overloaded: false,
        });
        anyhow::ensure!(
            granted == hyper_swim::extension::ExtensionDecision::Granted { periods: 2 },
            "expected Granted {{ periods: 2 }} under extension_base=4, got {granted:?}"
        );
        let denied = plane_a.detector.on_extend(ExtendMessage {
            from: HostId(b_id),
            nonce: 0,
            witness: 12,
            overloaded: true,
        });
        anyhow::ensure!(
            denied == hyper_swim::extension::ExtensionDecision::Denied(hyper_swim::extension::ExtensionDenial::Overloaded),
            "overloaded Extend must be denied with Overloaded, got {denied:?}"
        );

        // 3. Overloaded Extend from a peer does NOT feed `BusyProgress` AND marks ONLY that peer
        //    overloaded as a relay so Detector ranks the non-overloaded relay ahead of it!
        let (first_relay, second_relay) = if c_id < d_id { (c_id, d_id) } else { (d_id, c_id) };
        plane_a.shared.with(|l| l.attach(first_relay)).context("attach first_relay")??;
        let _ = plane_a.detector.apply(
            HostId(b_id),
            MemberState { liveness: SwimLiveness::Alive, incarnation: 1 },
        );
        // Give both relays stated `relay_within_ns` via on_ack (with non-matching nonce, still records relay_within_ns).
        plane_a.detector.on_ack(HostId(first_relay), u64::MAX - 10, now, 10_000_000);
        plane_a.detector.on_ack(HostId(second_relay), u64::MAX - 11, now, 10_000_000);
        // Mark `first_relay` (which would otherwise win host-id tie-break!) overloaded via Extend,
        // leaving `second_relay` non-overloaded.
        let mut ov = Vec::new();
        anyhow::ensure!(encode_swim_frame(
            &SwimFrame::Extend(ExtendMessage { from: HostId(first_relay), nonce: 0, witness: 99, overloaded: true }),
            &[],
            &mut ov,
        ));
        let _ = plane_a.receive_swim(first_relay, now + 1, ov.get(1..).context("tag")?);
        anyhow::ensure!(
            plane_a.shared.with(|l| l.corroboration(first_relay)).flatten().is_none(),
            "overloaded Extend must NEVER feed BusyProgress corroboration"
        );
        // Drive A until it probes B and hits indirect stage; with both relays available and low loss
        // (or first miss selecting `relay_count`), the first selected relay MUST be `second_relay`!
        let mut t = now + 1_000;
        let mut picked_first_relay: Option<HostId> = None;
        for _ in 0..12 {
            let mut reqs = Vec::new();
            let ping = plane_a.detector.poll(t, &mut reqs);
            if let Some(first) = reqs.first()
                && first.target == HostId(b_id)
            {
                picked_first_relay = Some(first.relay);
                break;
            }
            if let Some(p) = ping
                && p.to != HostId(b_id)
            {
                plane_a.detector.on_ack(p.to, p.nonce, t + 100_000, 10_000_000);
            }
            if let Some(w) = plane_a.detector.wake() {
                t = t.max(w).saturating_add(1);
            } else {
                t = t.saturating_add(1_000_000);
            }
        }
        anyhow::ensure!(
            picked_first_relay == Some(HostId(second_relay)),
            "Detector must rank non-overloaded relay {second_relay} ahead of overloaded {first_relay}: got {picked_first_relay:?}"
        );

        // 4. Outbound rate limit (`<= 1 / probe_period` per peer) & runner `note_local_progress()` witness!
        plane_b.swim_outbox.clear();
        let t0 = now + 10_000_000;
        crate::liveness::note_local_progress();
        plane_b.wait_jitter = true;
        plane_b.drive(t0, false);
        let period_ns = plane_b.probe_period_ns();
        anyhow::ensure!(period_ns >= 2, "expected non-trivial calibrated probe_period_ns, got {period_ns}");
        let first_extends = plane_b
            .swim_outbox
            .drain(..)
            .filter(|(t, raw)| {
                *t == a_id
                    && raw.get(1..).and_then(decode_swim_body).is_some_and(|(f, _)| {
                        matches!(f, SwimFrame::Extend(ExtendMessage { overloaded: false, .. }))
                    })
            })
            .count();
        anyhow::ensure!(first_extends == 1, "expected 1 busy-healthy Extend, got {first_extends}");

        // Within `probe_period_ns`: rate-limited!
        crate::liveness::note_local_progress();
        plane_b.wait_jitter = true;
        plane_b.drive(t0 + period_ns / 2, false);
        let rate_limited = plane_b
            .swim_outbox
            .drain(..)
            .filter(|(_, raw)| raw.get(1..).and_then(decode_swim_body).is_some_and(|(f, _)| matches!(f, SwimFrame::Extend(_))))
            .count();
        anyhow::ensure!(rate_limited == 0, "Extend must be rate-limited within probe_period: got {rate_limited}");

        // After `probe_period_ns` with real `hyper-liveness` `own_disk_slow == true` (disk-apart
        // stalled pending write past flush tail + freshness): emits `overloaded == true` Extend!
        let after_period_ns = period_ns.max(plane_b.probe_period_ns());
        let stall_ns = after_period_ns.max(200_000_000).saturating_add(1);
        let _ = plane_b.shared.with(|l| l.set_disk_apart(true));
        plane_b.shared.report_io(0, None, Some(t0));
        crate::liveness::note_local_progress();
        plane_b.drive(t0.saturating_add(stall_ns), false);
        anyhow::ensure!(
            plane_b.own_disk_slow,
            "stalled pending write must drive hyper-liveness own_disk_slow == true"
        );
        let second_overloaded = plane_b
            .swim_outbox
            .drain(..)
            .filter(|(t, raw)| {
                *t == a_id
                    && raw.get(1..).and_then(decode_swim_body).is_some_and(|(f, _)| {
                        matches!(f, SwimFrame::Extend(ExtendMessage { overloaded: true, .. }))
                    })
            })
            .count();
        anyhow::ensure!(
            second_overloaded == 1,
            "own_disk_slow must emit overloaded=true Extend after probe_period: got {second_overloaded}"
        );
        Ok(())
    }

    #[test]
    fn k4_fix_ineligible_peer_evicted_from_detector_never_probed_or_faults_exposure() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let id_a = Identity::load_or_create(&dir.path().join("a"), "k4-evict-a")?;
        let id_b = Identity::load_or_create(&dir.path().join("b"), "k4-evict-b")?;
        let id_c = Identity::load_or_create(&dir.path().join("c"), "k4-evict-c")?;
        let wake = Arc::new(crate::rt::Notify::new());
        let mut plane_a = Plane::open(&dir.path().join("a"), &id_a.name, &wake)?;

        let b_id = node_id("k4-evict-b");
        let c_id = node_id("k4-evict-c");
        let entry_b = PeerEntry {
            name: "k4-evict-b".into(),
            fingerprint: id_b.fingerprint.clone(),
            addrs: vec!["127.0.0.1:9451".parse()?],
        };
        let entry_c = PeerEntry {
            name: "k4-evict-c".into(),
            fingerprint: id_c.fingerprint.clone(),
            addrs: vec!["127.0.0.1:9452".parse()?],
        };
        let modern = PeerCaps { swim_detector_v1: true, ..PeerCaps::default() };

        plane_a.directory(&[entry_b.clone(), entry_c.clone()]);
        plane_a.set_peer_caps(&HashMap::from([
            ("k4-evict-b".to_owned(), modern),
            ("k4-evict-c".to_owned(), modern),
        ]));
        plane_a.set_peer_plane_ready(b_id, true);
        plane_a.set_peer_plane_ready(c_id, true);

        // Give A a non-zero self incarnation and C a Suspect state so rebuild preservation is exercised.
        let _ = plane_a.detector.apply(
            HostId(plane_a.me),
            MemberState { liveness: SwimLiveness::Suspect, incarnation: 0 },
        );
        let inc_before_evict = plane_a.detector.membership().local_incarnation();
        anyhow::ensure!(inc_before_evict >= 1);
        let _ = plane_a.detector.apply(
            HostId(c_id),
            MemberState { liveness: SwimLiveness::Suspect, incarnation: 2 },
        );

        let exposures_before = plane_a.detector.exposure().failures();
        anyhow::ensure!(plane_a.detector.membership().state(HostId(b_id)).is_some());
        anyhow::ensure!(plane_a.detector.membership().state(HostId(c_id)).is_some());

        // Seed a pending relay and queued outbox frame involving B to confirm rebuild prunes them.
        plane_a.record_pending_relay(PendingRelay {
            asker: HostId(c_id),
            target: HostId(b_id),
            asker_nonce: 55,
            relay_nonce: u64::MAX,
            due_ns: 2_000_000,
            nacked: false,
        });
        plane_a.refresh_relay_wake(1_000_000);
        plane_a.enqueue_swim_frame(
            b_id,
            &SwimFrame::Core(SwimMessage::Ping {
                from: HostId(plane_a.me),
                nonce: 1,
                boot_nonce: plane_a.local_run(),
                configuration_version: 0,
                gossip: GossipBatch::Entries(&[]),
            }),
            &[],
        );
        anyhow::ensure!(!plane_a.swim_outbox.is_empty() && !plane_a.relays.is_empty());

        // 1. Disconnected (`set_peer_plane_ready(b, false)`): B evicted, Exposure untouched, C & self preserved.
        plane_a.set_peer_plane_ready(b_id, false);
        anyhow::ensure!(
            plane_a.detector.membership().state(HostId(b_id)).is_none(),
            "disconnected B must be immediately evicted from Detector"
        );
        anyhow::ensure!(
            plane_a.detector.membership().state(HostId(c_id))
                == Some(MemberState { liveness: SwimLiveness::Suspect, incarnation: 2 }),
            "healthy eligible peer C must retain non-dead state across rebuild"
        );
        anyhow::ensure!(
            plane_a.detector.membership().local_incarnation() > inc_before_evict,
            "self incarnation must advance strictly monotonically on rebuild"
        );
        anyhow::ensure!(
            plane_a.detector.exposure().failures() == exposures_before,
            "evicting B must NEVER fault Exposure"
        );
        anyhow::ensure!(plane_a.relays.is_empty() && plane_a.relay_wake.is_none());
        anyhow::ensure!(plane_a.swim_outbox.iter().all(|(t, _)| *t != b_id));

        // Stale gossip about disconnected B must NOT re-enroll or update B in Detector.
        plane_a.apply_incoming_gossip(GossipBatch::Entries(&[(
            HostId(b_id),
            MemberState { liveness: SwimLiveness::Alive, incarnation: 9 },
        )]));
        anyhow::ensure!(plane_a.detector.membership().state(HostId(b_id)).is_none());

        let mut now = 5_000_000u64;
        for _ in 0..8 {
            let mut reqs = Vec::new();
            let ping = plane_a.detector.poll(now, &mut reqs);
            anyhow::ensure!(
                reqs.iter().all(|r| r.target != HostId(b_id) && r.relay != HostId(b_id)),
                "detector.poll must NEVER pick evicted B as PingReq target/relay: {reqs:?}"
            );
            anyhow::ensure!(
                ping.is_none_or(|p| p.to != HostId(b_id)),
                "detector.poll must NEVER emit Ping for evicted B: {ping:?}"
            );
            if let Some(p) = ping {
                plane_a.detector.on_ack(p.to, p.nonce, now + 100_000, 10_000_000);
            }
            now = plane_a.detector.wake().unwrap_or(now + 1_000_000).max(now + 1);
        }
        anyhow::ensure!(plane_a.detector.exposure().failures() == exposures_before);

        // 2. Re-enroll B, then downgrade capability (`swim_detector_v1 = false`) -> immediate eviction!
        plane_a.set_peer_plane_ready(b_id, true);
        anyhow::ensure!(plane_a.detector.membership().state(HostId(b_id)).is_some());
        plane_a.set_peer_caps(&HashMap::from([
            ("k4-evict-b".to_owned(), PeerCaps { swim_detector_v1: false, ..PeerCaps::default() }),
            ("k4-evict-c".to_owned(), modern),
        ]));
        anyhow::ensure!(
            plane_a.detector.membership().state(HostId(b_id)).is_none(),
            "downgraded !swim_detector_v1 B must be immediately evicted from Detector"
        );
        anyhow::ensure!(plane_a.detector.membership().state(HostId(c_id)).is_some());
        anyhow::ensure!(plane_a.detector.exposure().failures() == exposures_before);

        // 3. Re-enroll B, then drop B from `directory` -> immediate eviction!
        plane_a.set_peer_caps(&HashMap::from([
            ("k4-evict-b".to_owned(), modern),
            ("k4-evict-c".to_owned(), modern),
        ]));
        anyhow::ensure!(plane_a.detector.membership().state(HostId(b_id)).is_some());
        plane_a.directory(&[entry_c]);
        anyhow::ensure!(
            plane_a.detector.membership().state(HostId(b_id)).is_none(),
            "directory-removed B must be immediately evicted from Detector"
        );
        anyhow::ensure!(plane_a.detector.membership().state(HostId(c_id)).is_some());
        anyhow::ensure!(plane_a.detector.exposure().failures() == exposures_before);

        let mut reqs = Vec::new();
        let ping = plane_a.detector.poll(now + 1_000_000, &mut reqs);
        anyhow::ensure!(ping.is_none_or(|p| p.to == HostId(c_id)));
        anyhow::ensure!(reqs.is_empty());
        anyhow::ensure!(plane_a.detector.exposure().failures() == exposures_before);
        Ok(())
    }
}
