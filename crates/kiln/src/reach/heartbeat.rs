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
use hyper_liveness::{Change, Output};
use hyper_swim::HostId;
use hyper_swim::codec::{GossipBatch, SwimMessage};
use hyper_swim::membership::{Change as SwimChange, Liveness as SwimLiveness, MemberState, Membership};
use hyper_timing::Exposure;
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
    /// SWIM membership incarnation counter (independent of `AddrHint` freshness).
    swim_incarnation: u64,
    /// Negotiated capabilities from the authenticated directory (read by K1 SWIM Detector gating).
    #[allow(dead_code)]
    caps: PeerCaps,
    /// Whether this peer currently has a live keyed UDP datagram plane (read by K1 SWIM Detector gating).
    #[allow(dead_code)]
    plane_ready: bool,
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
            swim_incarnation: 0,
            caps: PeerCaps::default(),
            plane_ready: false,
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
        self.run = beat.run;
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

/// Encode a `DG_TAG_SWIM` gossip frame:
/// `[DG_TAG_SWIM, swim_len_le(2), hyper_swim::SwimMessage::Sync.., postcard(Vec<AddrHint>)..]`.
fn encode_swim_msg(
    local: u64,
    run: u64,
    digest: u64,
    entries: &[(HostId, MemberState)],
    hints: &[AddrHint],
    out: &mut Vec<u8>,
) -> bool {
    let mut swim_buf = Vec::new();
    let msg = SwimMessage::Sync {
        from: HostId(local),
        boot_nonce: run,
        digest,
        pull: false,
        gossip: GossipBatch::Entries(entries),
    };
    msg.encode_into(&mut swim_buf);
    let Ok(swim_len) = u16::try_from(swim_buf.len()) else {
        return false;
    };
    let Ok(hint_bytes) = postcard::to_allocvec(hints) else {
        return false;
    };
    out.clear();
    out.reserve(1 + 2 + swim_buf.len() + hint_bytes.len());
    out.push(DG_TAG_SWIM);
    out.extend_from_slice(&swim_len.to_le_bytes());
    out.extend_from_slice(&swim_buf);
    out.extend_from_slice(&hint_bytes);
    true
}

/// Decode a `DG_TAG_SWIM` payload (after the leading tag byte has been stripped).
fn decode_swim_body(body: &[u8]) -> Option<(SwimMessage<'_>, Vec<AddrHint>)> {
    let (len_bytes, rest) = body.split_first_chunk::<2>()?;
    let swim_len = usize::from(u16::from_le_bytes(*len_bytes));
    let (swim_raw, hints_raw) = rest.split_at_checked(swim_len)?;
    let msg = SwimMessage::decode(swim_raw).ok()?;
    let hints = if hints_raw.is_empty() {
        Vec::new()
    } else {
        postcard::from_bytes::<Vec<AddrHint>>(hints_raw).ok()?
    };
    Some((msg, hints))
}

/// Liveness + SWIM gossip state feeding `hyper-datagram::Plane`.
pub(super) struct Plane {
    me: u64,
    shared: Arc<Shared>,
    peers: HashMap<u64, Peer>,
    disk: Disk,
    state: Sent,
    swim: Membership,
    /// Pending SWIM `(member, state)` changes to piggyback on outgoing peer datagrams.
    swim_dirty: Vec<(HostId, MemberState)>,
    /// Pending peer UDP address hints to piggyback on outgoing peer datagrams.
    addr_hints: Vec<AddrHint>,
    /// Peers that still need the current SWIM gossip batch.
    swim_targets: VecDeque<u64>,
    saved: Option<Exposure>,
    measured_floor: Option<Duration>,
    observed_revision: Option<u64>,
    received: bool,
    wake: Option<(u64, Instant)>,
}

impl Plane {
    pub(super) fn open(dir: &Path, name: &str, wake: &Arc<crate::rt::Notify>) -> Result<Self> {
        let me = node_id(name);
        let shared = Shared::get(me);
        let disk = Disk::open(dir, &shared, wake)?;
        let cap = NonZeroUsize::new(SWIM_CAPACITY).unwrap_or(NonZeroUsize::MIN);
        let swim = Membership::new(HostId(me), cap);
        Ok(Self {
            me,
            shared,
            peers: HashMap::new(),
            disk,
            state: Sent::default(),
            swim,
            swim_dirty: Vec::new(),
            addr_hints: Vec::new(),
            swim_targets: VecDeque::new(),
            saved: None,
            measured_floor: None,
            observed_revision: None,
            received: false,
            wake: None,
        })
    }

    pub(super) fn incarnation(&self) -> (std::sync::Weak<Shared>, u64) {
        (Arc::downgrade(&self.shared), self.disk.generation)
    }

    pub(super) fn local_run(&self) -> u64 {
        self.disk.run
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
    }

    /// Update per-peer negotiated capabilities (`PeerCaps`) from the authenticated directory.
    pub(super) fn set_peer_caps(&mut self, caps: &HashMap<String, PeerCaps>) {
        for peer in self.peers.values_mut() {
            peer.caps = PeerCaps::default();
        }
        for (name, &peer_caps) in caps {
            if let Some(peer) = self.peers.get_mut(&node_id(name)) {
                peer.caps = peer_caps;
            }
        }
    }

    /// Record whether `peer` currently has an active keyed UDP datagram plane (`PlaneHello`
    /// installed and `datagram_v1` enabled) so SWIM probing only targets connected peers.
    pub(super) fn set_peer_plane_ready(&mut self, peer: PeerId, ready: bool) {
        if let Some(p) = self.peers.get_mut(&peer) {
            p.plane_ready = ready;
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
        peer.swim_incarnation = peer.swim_incarnation.saturating_add(1);
        let swim_inc = peer.swim_incarnation;
        let hint = AddrHint { peer: peer_id, run: hint_run, addr_epoch: next_epoch, addr };
        if let Some(slot) = self.addr_hints.iter_mut().find(|h| h.peer == peer_id) {
            *slot = hint;
        } else if self.addr_hints.len() < MAX_ADDR_HINTS_PER_FRAME {
            self.addr_hints.push(hint);
        }
        // Always schedule peer targets for the queued `AddrHint` even if SWIM membership already
        // considers `peer_id` Alive at an equal/higher incarnation (`swim.apply` returning Ok(None)).
        self.enqueue_swim_targets(peer_id);
        self.record_swim_state(
            HostId(peer_id),
            MemberState { liveness: SwimLiveness::Alive, incarnation: swim_inc },
        );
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
    /// `hyper_datagram::Plane::open`. Merges membership updates into `hyper_swim::Membership`
    /// (with SWIM self-refutation) and returns validated peer-address hints for already-pinned peers.
    pub(super) fn receive_swim(&mut self, from: u64, _stamp: u64, body: &[u8]) -> Vec<(u64, SocketAddr)> {
        if !self.peers.contains_key(&from) {
            return Vec::new();
        }
        let Some((msg, hints)) = decode_swim_body(body) else {
            return Vec::new();
        };
        if let SwimMessage::Sync { gossip, .. } = msg {
            for (member, state) in gossip {
                if member.0 != self.me && !self.peers.contains_key(&member.0) {
                    continue;
                }
                if let Ok(Some(change)) = self.swim.apply(member, state) {
                    match change {
                        SwimChange::Adopted { member, state } => {
                            self.queue_swim_gossip(member, state);
                        }
                        SwimChange::Refuted { incarnation } => {
                            self.queue_swim_gossip(
                                HostId(self.me),
                                MemberState { liveness: SwimLiveness::Alive, incarnation },
                            );
                        }
                    }
                }
            }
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

    fn record_swim_state(&mut self, member: HostId, state: MemberState) {
        if let Ok(Some(change)) = self.swim.apply(member, state) {
            match change {
                SwimChange::Adopted { member, state } => self.queue_swim_gossip(member, state),
                SwimChange::Refuted { incarnation } => self.queue_swim_gossip(
                    HostId(self.me),
                    MemberState { liveness: SwimLiveness::Alive, incarnation },
                ),
            }
        }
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
        if !stop
            && !self.received
            && self.observed_revision == Some(revision)
            && self.wake.is_none_or(|(deadline, _)| now < deadline)
        {
            return;
        }
        self.received = false;
        self.observed_revision = Some(revision);
        let Some((due, history, disk_changed, timing)) =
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
                (l.wake(), l.history(), l.own_disk_slow() != disk, timing)
            })
        else {
            return;
        };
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
            let peer_id = change.peer();
            let swim_liveness = match change {
                Change::Trusted { .. } | Change::Restarted { .. } => Some(SwimLiveness::Alive),
                Change::Suspected(_) => {
                    if let Some(peer) = self.peers.get_mut(&peer_id) {
                        peer.last = None;
                    }
                    Some(SwimLiveness::Suspect)
                }
                Change::Stopped { .. } => Some(SwimLiveness::Dead),
                _ => None,
            };
            if let Some(liveness) = swim_liveness {
                let inc = self
                    .peers
                    .get_mut(&peer_id)
                    .map(|p| {
                        p.swim_incarnation = p.swim_incarnation.saturating_add(1);
                        p.swim_incarnation
                    })
                    .unwrap_or(1);
                self.record_swim_state(
                    HostId(peer_id),
                    MemberState { liveness, incarnation: inc },
                );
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

    /// Queue pending node-pair liveness heartbeats and SWIM peer-address gossip hints directly
    /// into `datagram_plane` so they pack alongside per-conversation Raft control RPCs into ONE
    /// AES-256-GCM UDP datagram per peer per flush.
    ///
    /// Returns `true` if any pending heartbeat was deferred by `Refusal::Busy` and should be
    /// retried on the next flush turn.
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

        // Piggyback pending SWIM membership + address hints into the same datagram flush when room
        // permits.
        if !self.swim_dirty.is_empty() || !self.addr_hints.is_empty() {
            let mut scratch = Vec::new();
            let mut remaining = VecDeque::new();
            let encoded_ok = encode_swim_msg(
                self.me,
                self.disk.run,
                self.swim.digest(),
                &self.swim_dirty,
                &self.addr_hints,
                &mut scratch,
            );
            if encoded_ok {
                while let Some(target) = self.swim_targets.pop_front() {
                    if !self.peers.contains_key(&target) {
                        continue;
                    }
                    match datagram_plane.queue(target, &scratch) {
                        Ok(()) => {}
                        Err(DatagramRefusal::Busy) => remaining.push_back(target),
                        Err(_) => {}
                    }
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
        self.wake.map(|(_, i)| i)
    }

    #[cfg(test)]
    pub(super) fn swim_digest(&self) -> u64 {
        self.swim.digest()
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
                    swim_incarnation: 0,
                    caps: PeerCaps::default(),
                    plane_ready: false,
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
        plane_a.record_swim_state(HostId(c_id), MemberState { liveness: SwimLiveness::Alive, incarnation: 100 });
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
}
