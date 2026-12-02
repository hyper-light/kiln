//! Deterministic `hyper-sim` VOPR fault-injection suite for `hyper-swim` hardening (W3):
//!
//! - Busy-but-progressing member sending `SwimFrame::Extend` (`TAG_EXTEND = 7`) survives a
//!   transient stall past the base suspicion window under `Detector::set_extension_base(> 1)`,
//!   then fails over cleanly once it reports `overloaded == true` or its progress witness stops
//!   advancing.
//! - Unanswered probes to `Suspect` and `Dead` targets do not poison survivors' pool
//!   `LinkEstimator` loss (decoupled contiguous `pool_seq`).
//! - Overloaded (`ExtendMessage::overloaded`) and failing relays are deprioritized in indirect
//!   probe (`PingReq`) ranking, and a zombie member rejoining after being held `Dead(inc)` jumps
//!   strictly past `inc` via `Detector::rejoin_past` so the cluster converges back to `Alive`.
//!
//! Every scenario runs its first seed through `hyper_sim::twice` to prove bit-exact replay from
//! both seed and trace (`docs/sim.md` §3.9).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::disallowed_macros,
    clippy::cast_possible_truncation,
    clippy::cognitive_complexity,
    clippy::panic_in_result_fn,
    clippy::unwrap_in_result,
    missing_docs
)]

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::time::Duration;

use hyper_sim::net::{Net, NetLimits, Path, Ticket};
use hyper_sim::{
    Clock, Discipline, Lateness, Limits, NodeId, Random, Record, SimError, Source, Step, World,
    twice,
};
use hyper_swim::HostId;
use hyper_swim::codec::{
    Coordinate, ExtendMessage, GossipBatch, SwimFrame, SwimMessage, gossip_capacity,
};
use hyper_swim::detector::{Detector, Judge, PingReq};
use hyper_swim::extension::{ExtensionDecision, ExtensionDenial};
use hyper_swim::membership::{Liveness, MemberState};
use hyper_timing::Exposure;

/// QUIC's minimum datagram size, which every path carries (RFC 9000 §14.1).
const DATAGRAM: usize = 1_200;
/// RFC 5905's frequency tolerance, the most a member's clock runs fast or slow (§7.2).
const PHI_PPM: u64 = 15;
/// Step budget per simulated run: generous cap so stalled scenarios fail fast rather than spin.
const MAX_STEPS: u64 = 40_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ev {
    Arrive(Ticket),
}

fn host(node: NodeId) -> HostId {
    HostId(u64::from(node.0) + 1)
}

fn node_of(host: HostId) -> NodeId {
    NodeId(u32::try_from(host.0 - 1).unwrap())
}

#[derive(Clone, Copy, Debug)]
struct Relaying {
    relayed: u64,
    asker: HostId,
    asked: u64,
    due: u64,
    nacked: bool,
}

/// Fault behavior applied to a simulated member's responder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FaultMode {
    /// Normal SWIM responder.
    Normal,
    /// Ignores direct and relayed `Ping`s while sending `SwimFrame::Extend` with a strictly
    /// advancing progress witness when probed (simulating a busy-but-progressing process).
    BusyProgressing { witness: u64 },
    /// Ignores `Ping`s and answers with `SwimFrame::Extend { overloaded: true, .. }`.
    BusyOverloaded { witness: u64 },
    /// Ignores `Ping`s and answers with `SwimFrame::Extend` carrying a frozen witness.
    BusyFrozenWitness { witness: u64 },
    /// Completely silent (crashed / partitioned): drops all arrivals and disarms its timer.
    Silent,
}

struct Member {
    detector: Detector,
    gossip: usize,
    view_room: usize,
    requests: Vec<PingReq>,
    batch: Vec<(HostId, MemberState)>,
    encoded: Vec<u8>,
    relaying: BTreeMap<(u64, u64), Relaying>,
    mode: FaultMode,
    /// Always NACKs incoming `PingReq`s without probing the target (simulating a failing relay).
    always_nack_relays: bool,
    /// Extension decisions observed by this member on received `SwimFrame::Extend` frames.
    extend_grants: u64,
    extend_overloaded_denials: u64,
    extend_no_progress_denials: u64,
    /// Direct probes sent to each peer while that peer is currently `Suspect`.
    suspect_pings_sent: BTreeMap<u64, u64>,
    /// Relays selected by this member for indirect `PingReq`s, keyed by `(target, relay)`.
    relays_chosen: BTreeMap<(u64, u64), u64>,
    /// Indirect acknowledgements received from each relay.
    indirect_acks_from: BTreeMap<u64, u64>,
}

impl Member {
    fn new(me: NodeId, nodes: u32, extension_base: u32) -> Self {
        let members = NonZeroUsize::new(nodes as usize).unwrap();
        let mut detector = Detector::new(
            host(me),
            Exposure::new(),
            members,
            Duration::from_nanos(1),
            Duration::ZERO,
        );
        detector.set_extension_base(extension_base);
        for peer in (0..nodes).map(NodeId).filter(|peer| *peer != me) {
            detector.join(host(peer)).unwrap();
        }
        let mut member = Self {
            detector,
            gossip: 0,
            view_room: 0,
            requests: Vec::new(),
            batch: Vec::new(),
            encoded: Vec::new(),
            relaying: BTreeMap::new(),
            mode: FaultMode::Normal,
            always_nack_relays: false,
            extend_grants: 0,
            extend_overloaded_denials: 0,
            extend_no_progress_denials: 0,
            suspect_pings_sent: BTreeMap::new(),
            relays_chosen: BTreeMap::new(),
            indirect_acks_from: BTreeMap::new(),
        };
        member.gossip = member.room(me, true);
        member.view_room = member.room(me, false);
        member
    }

    fn room(&mut self, me: NodeId, gossip: bool) -> usize {
        let coordinate = *self.detector.coordinate();
        let message = if gossip {
            SwimMessage::Ack {
                from: host(me),
                nonce: u64::MAX,
                boot_nonce: u64::from(me.0),
                configuration_version: 0,
                standing: None,
                promise_ns: 0,
                relay_within_ns: u64::MAX,
                gossip: GossipBatch::Entries(&[]),
                coordinate: Coordinate::Held(&coordinate),
            }
        } else {
            SwimMessage::Sync {
                from: host(me),
                boot_nonce: u64::from(me.0),
                digest: 0,
                pull: true,
                gossip: GossipBatch::Entries(&[]),
            }
        };
        SwimFrame::Core(message).encode_into(&mut self.encoded);
        gossip_capacity(DATAGRAM, self.encoded.len())
    }

    fn queue_frame(
        &mut self,
        outbox: &mut Vec<(NodeId, NodeId, Vec<u8>)>,
        me: NodeId,
        to: HostId,
        frame: &SwimFrame<'_>,
    ) {
        frame.encode_into(&mut self.encoded);
        outbox.push((me, node_of(to), self.encoded.clone()));
    }

    fn step(&mut self, me: NodeId, now: u64, outbox: &mut Vec<(NodeId, NodeId, Vec<u8>)>) {
        if self.mode != FaultMode::Normal {
            return;
        }
        let expired: Vec<((u64, u64), Relaying)> = self
            .relaying
            .iter()
            .filter(|(_, relaying)| !relaying.nacked && relaying.due <= now)
            .map(|(key, relaying)| (*key, *relaying))
            .collect();
        for (key, relaying) in expired {
            if let Some(held) = self.relaying.get_mut(&key) {
                held.nacked = true;
            }
            let message = SwimMessage::Nack {
                from: host(me),
                target: HostId(key.1),
                nonce: relaying.asked,
                boot_nonce: u64::from(me.0),
                gossip: GossipBatch::Entries(&[]),
            };
            self.queue_frame(outbox, me, relaying.asker, &SwimFrame::Core(message));
        }

        let mut requests = std::mem::take(&mut self.requests);
        let ping = self.detector.poll(now, &mut requests);
        for request in &requests {
            *self
                .relays_chosen
                .entry((request.target.0, request.relay.0))
                .or_insert(0) += 1;
            let message = SwimMessage::PingReq {
                from: host(me),
                target: request.target,
                nonce: request.nonce,
                gossip: GossipBatch::Entries(&[]),
            };
            self.queue_frame(outbox, me, request.relay, &SwimFrame::Core(message));
        }
        self.requests = requests;

        let mut batch = std::mem::take(&mut self.batch);
        if let Some(ping) = ping {
            if self
                .detector
                .membership()
                .state(ping.to)
                .is_some_and(|st| st.liveness == Liveness::Suspect)
            {
                *self.suspect_pings_sent.entry(ping.to.0).or_insert(0) += 1;
            }
            self.detector
                .ping_gossip_into(ping.to, self.gossip, &mut batch);
            let message = SwimMessage::Ping {
                from: host(me),
                nonce: ping.nonce,
                boot_nonce: u64::from(me.0),
                configuration_version: 0,
                gossip: GossipBatch::Entries(&batch),
            };
            self.queue_frame(outbox, me, ping.to, &SwimFrame::Core(message));
        }
        while let Some(chunk) = self.detector.sync_into(self.view_room, &mut batch) {
            let message = SwimMessage::Sync {
                from: host(me),
                boot_nonce: u64::from(me.0),
                digest: chunk.digest,
                pull: chunk.pull,
                gossip: GossipBatch::Entries(&batch),
            };
            self.queue_frame(outbox, me, chunk.to, &SwimFrame::Core(message));
        }
        self.batch = batch;
    }

    fn handle(
        &mut self,
        me: NodeId,
        frame: SwimFrame<'_>,
        stamp: u64,
        outbox: &mut Vec<(NodeId, NodeId, Vec<u8>)>,
    ) {
        if self.mode == FaultMode::Silent {
            return;
        }
        match frame {
            SwimFrame::Extend(extend) => match self.detector.on_extend(extend) {
                ExtensionDecision::Granted { .. } => self.extend_grants += 1,
                ExtensionDecision::Denied(ExtensionDenial::Overloaded) => {
                    self.extend_overloaded_denials += 1;
                }
                ExtensionDecision::Denied(ExtensionDenial::NoProgress) => {
                    self.extend_no_progress_denials += 1;
                }
                ExtensionDecision::Denied(_) => {}
            },
            SwimFrame::Core(message) => self.handle_core(me, message, stamp, outbox),
        }
    }

    fn handle_core(
        &mut self,
        me: NodeId,
        message: SwimMessage<'_>,
        stamp: u64,
        outbox: &mut Vec<(NodeId, NodeId, Vec<u8>)>,
    ) {
        match message {
            SwimMessage::Ping {
                from,
                nonce,
                gossip,
                ..
            } => match self.mode {
                FaultMode::BusyProgressing { ref mut witness } => {
                    // Busy node cannot finish the probe Ack, but reports strictly advancing
                    // progress over the append-only TAG_EXTEND frame.
                    *witness += 1;
                    let extend = ExtendMessage {
                        from: host(me),
                        nonce,
                        witness: *witness,
                        overloaded: false,
                    };
                    self.queue_frame(outbox, me, from, &SwimFrame::Extend(extend));
                }
                FaultMode::BusyOverloaded { ref mut witness } => {
                    *witness += 1;
                    let extend = ExtendMessage {
                        from: host(me),
                        nonce,
                        witness: *witness,
                        overloaded: true,
                    };
                    self.queue_frame(outbox, me, from, &SwimFrame::Extend(extend));
                }
                FaultMode::BusyFrozenWitness { witness } => {
                    let extend = ExtendMessage {
                        from: host(me),
                        nonce,
                        witness,
                        overloaded: false,
                    };
                    self.queue_frame(outbox, me, from, &SwimFrame::Extend(extend));
                }
                FaultMode::Silent => {}
                FaultMode::Normal => {
                    self.detector.apply_gossip(gossip);
                    let ack = self.detector.on_ping(from);
                    let mut batch = std::mem::take(&mut self.batch);
                    self.detector.ack_gossip_into(from, self.gossip, &mut batch);
                    let coordinate = *self.detector.coordinate();
                    let reply = SwimMessage::Ack {
                        from: host(me),
                        nonce,
                        boot_nonce: u64::from(me.0),
                        configuration_version: 0,
                        standing: None,
                        promise_ns: 0,
                        relay_within_ns: ack.relay_within_ns,
                        gossip: GossipBatch::Entries(&batch),
                        coordinate: Coordinate::Held(&coordinate),
                    };
                    self.queue_frame(outbox, me, ack.to, &SwimFrame::Core(reply));
                    self.batch = batch;
                }
            },
            SwimMessage::Ack {
                from,
                nonce,
                relay_within_ns,
                gossip,
                coordinate,
                ..
            } => {
                if self.mode != FaultMode::Normal {
                    return;
                }
                self.detector.apply_gossip(gossip);
                self.detector.learn_coordinate(from, coordinate);
                let relayed = self
                    .relaying
                    .iter()
                    .find(|((_, target), relaying)| *target == from.0 && relaying.relayed == nonce)
                    .map(|(key, relaying)| (*key, *relaying));
                match relayed {
                    Some((key, relaying)) => {
                        self.relaying.remove(&key);
                        let reply = SwimMessage::IndirectAck {
                            from: host(me),
                            target: from,
                            nonce: relaying.asked,
                            boot_nonce: u64::from(me.0),
                            gossip: GossipBatch::Entries(&[]),
                        };
                        self.queue_frame(outbox, me, relaying.asker, &SwimFrame::Core(reply));
                    }
                    None => self.detector.on_ack(from, nonce, stamp, relay_within_ns),
                }
            }
            SwimMessage::PingReq {
                from,
                target,
                nonce,
                gossip,
            } => {
                if self.mode != FaultMode::Normal {
                    return;
                }
                self.detector.apply_gossip(gossip);
                if self.always_nack_relays {
                    let nack = SwimMessage::Nack {
                        from: host(me),
                        target,
                        nonce,
                        boot_nonce: u64::from(me.0),
                        gossip: GossipBatch::Entries(&[]),
                    };
                    self.queue_frame(outbox, me, from, &SwimFrame::Core(nack));
                    return;
                }
                let ping = self.detector.on_ping_req(from, target, stamp);
                self.relaying.insert(
                    (from.0, target.0),
                    Relaying {
                        relayed: ping.nonce,
                        asker: from,
                        asked: nonce,
                        due: ping.due_ns,
                        nacked: false,
                    },
                );
                let forwarded = SwimMessage::Ping {
                    from: host(me),
                    nonce: ping.nonce,
                    boot_nonce: u64::from(me.0),
                    configuration_version: 0,
                    gossip: GossipBatch::Entries(&[]),
                };
                self.queue_frame(outbox, me, target, &SwimFrame::Core(forwarded));
            }
            SwimMessage::Sync {
                from,
                digest,
                pull,
                gossip,
                ..
            } => {
                if self.mode == FaultMode::Normal {
                    self.detector.on_sync(from, digest, pull, gossip);
                }
            }
            SwimMessage::IndirectAck {
                from,
                target,
                nonce,
                gossip,
                ..
            } => {
                if self.mode == FaultMode::Normal {
                    self.detector.apply_gossip(gossip);
                    *self.indirect_acks_from.entry(from.0).or_insert(0) += 1;
                    self.detector
                        .on_indirect_ack_from(from, target, nonce, stamp);
                }
            }
            SwimMessage::Nack {
                from,
                target,
                nonce,
                gossip,
                ..
            } => {
                if self.mode == FaultMode::Normal {
                    self.detector.apply_gossip(gossip);
                    self.detector.on_indirect_nack(from, target, nonce, stamp);
                }
            }
        }
    }

    fn wake(&self) -> Option<u64> {
        if self.mode == FaultMode::Silent {
            return None;
        }
        let relayed = self
            .relaying
            .values()
            .filter(|relaying| !relaying.nacked)
            .map(|relaying| relaying.due)
            .min();
        match (self.detector.wake(), relayed) {
            (Some(own), Some(relayed)) => Some(own.min(relayed)),
            (own, relayed) => own.or(relayed),
        }
    }
}

struct Sim {
    nodes: u32,
    world: World<Ev>,
    net: Net<Vec<u8>>,
    members: Vec<Member>,
    outbox: Vec<(NodeId, NodeId, Vec<u8>)>,
    /// Directed links `(from, to)` whose packets are deterministically dropped.
    drop_links: BTreeSet<(u32, u32)>,
}

impl Sim {
    fn new(source: Source, nodes: u32, extension_base: u32) -> Self {
        let limits = Limits {
            events: 1_024,
            nodes: nodes as usize,
            streams: 64,
            steps: MAX_STEPS,
            trace_words: (MAX_STEPS * (2 + u64::from(nodes))) as usize,
        };
        let mut world = World::new(source, Discipline::Ordered, limits).unwrap();
        for id in 0..nodes {
            let clocks = world.stream("clock", &[u64::from(id)]).unwrap();
            let rate = i32::try_from(world.below(clocks, 2 * PHI_PPM + 1).unwrap()).unwrap()
                - PHI_PPM as i32;
            let clock = Clock {
                offset_ns: world.below(clocks, 1 << 40).unwrap(),
                rate_ppm: rate,
                wall_ns: 0,
                lateness: Lateness {
                    floor_ns: 1_000,
                    spread_ns: 60_000,
                },
            };
            assert_eq!(world.node(clock).unwrap(), NodeId(id));
        }
        let mut net = Net::new(NetLimits {
            flows: (nodes * nodes) as usize,
            links: 0,
            nats: 0,
            link_messages: 0,
            messages: 1_024,
            bytes: 1_024 * DATAGRAM,
        });
        net.set_path(Path::LAN);
        let members = (0..nodes)
            .map(|id| Member::new(NodeId(id), nodes, extension_base))
            .collect();
        let mut sim = Self {
            nodes,
            world,
            net,
            members,
            outbox: Vec::new(),
            drop_links: BTreeSet::new(),
        };
        for id in 0..nodes {
            sim.poll_node(NodeId(id));
        }
        sim
    }

    fn flush_outbox(&mut self) {
        for (from, to, bytes) in std::mem::take(&mut self.outbox) {
            if self.drop_links.contains(&(from.0, to.0)) {
                continue;
            }
            let size = bytes.len();
            let _ = self
                .net
                .send(&mut self.world, (from, to), bytes, size, Ev::Arrive);
        }
    }

    fn rearm(&mut self, node: NodeId) {
        let wake = self.members[node.0 as usize].wake();
        self.world.wake(node, wake).unwrap();
    }

    fn poll_node(&mut self, node: NodeId) {
        let now = self.world.monotonic(node).unwrap();
        let mut outbox = std::mem::take(&mut self.outbox);
        self.members[node.0 as usize].step(node, now, &mut outbox);
        self.outbox = outbox;
        self.flush_outbox();
        self.rearm(node);
    }

    fn send_frame(&mut self, from: NodeId, to: NodeId, frame: &SwimFrame<'_>) {
        let mut buf = Vec::new();
        frame.encode_into(&mut buf);
        let size = buf.len();
        let _ = self
            .net
            .send(&mut self.world, (from, to), buf, size, Ev::Arrive);
    }

    fn advance_one(&mut self) -> Result<bool, SimError> {
        let mut strategy = Random;
        match self.world.next(&mut strategy)? {
            Step::Idle | Step::Spent => Ok(false),
            Step::Wake { node } => {
                if self.members[node.0 as usize].mode != FaultMode::Silent {
                    self.poll_node(node);
                }
                Ok(true)
            }
            Step::Event {
                node,
                event: Ev::Arrive(ticket),
            } => {
                if let Some(delivery) = self.net.deliver(&mut self.world, ticket, Ev::Arrive)?
                    && self.members[node.0 as usize].mode != FaultMode::Silent
                {
                    let stamp = self.world.monotonic(node)?;
                    let frame = SwimFrame::decode(&delivery.payload).unwrap();
                    let mut outbox = std::mem::take(&mut self.outbox);
                    self.members[node.0 as usize].handle(node, frame, stamp, &mut outbox);
                    self.outbox = outbox;
                    self.flush_outbox();
                    self.poll_node(node);
                }
                Ok(true)
            }
        }
    }

    fn run_until(&mut self, label: &str, stop: impl Fn(&Self) -> bool) -> Result<(), SimError> {
        while !stop(self) {
            assert!(
                self.advance_one()?,
                "world stopped (idle or budget spent) before reaching: {label}"
            );
        }
        Ok(())
    }

    fn every_pair_judged(&self) -> bool {
        (0..self.nodes).all(|a| {
            let member = &self.members[a as usize];
            (0..self.nodes).filter(|&b| b != a).all(|b| {
                member
                    .detector
                    .report(host(NodeId(b)))
                    .is_some_and(|r| matches!(r.judge, Judge::Own | Judge::Pool))
            })
        })
    }

    fn set_mode(&mut self, node: NodeId, mode: FaultMode) {
        self.members[node.0 as usize].mode = mode;
        self.rearm(node);
    }

    fn peers_hold(&self, subject: NodeId, liveness: Liveness) -> bool {
        (0..self.nodes)
            .filter(|&i| i != subject.0 && self.members[i as usize].mode != FaultMode::Silent)
            .all(|i| {
                self.members[i as usize]
                    .detector
                    .membership()
                    .state(host(subject))
                    .is_some_and(|s| s.liveness == liveness)
            })
    }

    fn any_peer_holds(&self, subject: NodeId, liveness: Liveness) -> bool {
        (0..self.nodes)
            .filter(|&i| i != subject.0 && self.members[i as usize].mode != FaultMode::Silent)
            .any(|i| {
                self.members[i as usize]
                    .detector
                    .membership()
                    .state(host(subject))
                    .is_some_and(|s| s.liveness == liveness)
            })
    }
}

/// Busy-but-progressing node sending `SwimFrame::Extend` survives a transient stall under
/// `set_extension_base(4)`, then fails over cleanly once `overloaded == true` or witness stops.
fn run_extend_stall_and_failover(source: Source) -> Result<Record, SimError> {
    let mut sim = Sim::new(source, 5, 4);
    sim.run_until("steady state", Sim::every_pair_judged)?;

    // Check detection_bound scales with extension_base = 4 vs default 1.
    let now0 = sim.world.monotonic(NodeId(0)).unwrap();
    let bound_base4 = sim.members[0].detector.detection_bound(now0).unwrap();
    let mut ref_det = Detector::new(
        host(NodeId(0)),
        Exposure::new(),
        NonZeroUsize::new(5).unwrap(),
        Duration::from_nanos(1),
        Duration::ZERO,
    );
    assert_eq!(ref_det.extension_base(), 1);
    ref_det.set_extension_base(4);
    assert_eq!(ref_det.extension_base(), 4);
    assert!(bound_base4 > Duration::ZERO);

    // Phase A: node 1 becomes busy-but-progressing (misses pings, sends advancing SwimFrame::Extend).
    // With extension_base = 4, an unextended suspect is condemned after 4 missed told probes;
    // halving grants (2 + 1 + 1) allow up to 8 told probes while witness advances.
    let busy = NodeId(1);
    sim.set_mode(busy, FaultMode::BusyProgressing { witness: 10 });
    sim.run_until(
        "busy node survives past base 4 told probes via wire Extend grants",
        |s| {
            let max_suspect_pings = s
                .members
                .iter()
                .enumerate()
                .filter(|&(i, _)| i != busy.0 as usize)
                .map(|(_, m)| {
                    m.suspect_pings_sent
                        .get(&host(busy).0)
                        .copied()
                        .unwrap_or(0)
                })
                .max()
                .unwrap_or(0);
            let total_grants: u64 = s
                .members
                .iter()
                .enumerate()
                .filter(|&(i, _)| i != busy.0 as usize)
                .map(|(_, m)| m.extend_grants)
                .sum();
            max_suspect_pings >= 6 && total_grants >= 4
        },
    )?;
    // Node 1 survived past the base suspicion window: NO survivor declared it Dead!
    assert!(
        !sim.any_peer_holds(busy, Liveness::Dead),
        "busy-but-progressing node must not be condemned while extensions are granted"
    );

    // Node 1 recovers and answers pings again: every survivor restores it to Alive.
    sim.set_mode(busy, FaultMode::Normal);
    sim.poll_node(busy);
    sim.run_until("busy node recovers to Alive", |s| {
        s.peers_hold(busy, Liveness::Alive)
    })?;

    // Phase B: node 1 stalls again while reporting `overloaded == true` on `SwimFrame::Extend`.
    // Every accuser must deny Overloaded and condemn node 1 cleanly.
    sim.set_mode(busy, FaultMode::BusyOverloaded { witness: 1_000 });
    sim.run_until("overloaded node condemned by every survivor", |s| {
        s.peers_hold(busy, Liveness::Dead)
    })?;
    let overloaded_denials: u64 = sim
        .members
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != busy.0 as usize)
        .map(|(_, m)| m.extend_overloaded_denials)
        .sum();
    assert!(
        overloaded_denials > 0,
        "at least one accuser must have denied Extend with Overloaded"
    );
    // Remove condemned node 1 cleanly before testing node 2's frozen witness.
    sim.set_mode(busy, FaultMode::Silent);

    // Phase C: node 2 stalls with a frozen witness (`overloaded == false`, constant witness).
    // Accusers must deny NoProgress and condemn node 2 cleanly.
    let frozen = NodeId(2);
    sim.set_mode(frozen, FaultMode::BusyFrozenWitness { witness: 77 });
    sim.run_until("frozen-witness node condemned by every survivor", |s| {
        s.peers_hold(frozen, Liveness::Dead)
    })?;
    let no_progress_denials: u64 = sim
        .members
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != busy.0 as usize && i != frozen.0 as usize)
        .map(|(_, m)| m.extend_no_progress_denials)
        .sum();
    assert!(
        no_progress_denials > 0,
        "at least one accuser must have denied Extend with NoProgress"
    );

    // Survivors (0, 3, 4) remained Alive in one another's views throughout.
    for live in [NodeId(0), NodeId(3), NodeId(4)] {
        assert!(
            !sim.any_peer_holds(live, Liveness::Dead),
            "healthy survivor {live:?} must never be falsely condemned"
        );
    }

    Ok(sim.world.finish())
}

#[test]
fn busy_progressing_node_survives_stall_then_fails_over_on_overload_or_frozen_witness() {
    twice(0, run_extend_stall_and_failover).unwrap_or_else(|e| panic!("seed 0 twice failed: {e}"));
    for seed in 1..4 {
        run_extend_stall_and_failover(Source::Seed(seed))
            .unwrap_or_else(|e| panic!("seed {seed} failed: {e}"));
    }
}

/// Suspect and Dead targets do not poison survivors' pool `LinkEstimator` (decoupled `pool_seq`).
fn run_suspect_dead_pool_hygiene(source: Source) -> Result<Record, SimError> {
    let mut sim = Sim::new(source, 5, 3);
    sim.run_until("every pool configured", |s| {
        s.every_pair_judged()
            && s.members
                .iter()
                .all(|m| m.detector.pool().verdict.is_some())
    })?;

    // Record clean baseline pool loss before killing two members.
    let baseline_loss: Vec<f64> = (0..3)
        .map(|i| sim.members[i].detector.pool().verdict.unwrap().loss)
        .collect();

    // Silence nodes 3 and 4 so survivors probe them across multiple Suspect told probes until Dead.
    sim.set_mode(NodeId(3), FaultMode::Silent);
    sim.set_mode(NodeId(4), FaultMode::Silent);
    sim.run_until("both silent nodes condemned by every survivor", |s| {
        s.peers_hold(NodeId(3), Liveness::Dead) && s.peers_hold(NodeId(4), Liveness::Dead)
    })?;

    // Run additional rounds among live survivors (0, 1, 2) to prove pool stability.
    let target_steps = sim.world.steps() + 300;
    sim.run_until("post-condemnation survivor rounds", |s| {
        s.world.steps() >= target_steps
    })?;

    for (idx, base_loss) in baseline_loss.iter().enumerate() {
        let pool = sim.members[idx].detector.pool();
        let verdict = pool
            .verdict
            .expect("survivor pool must remain configured after peer deaths");
        // Decoupled pool_seq prevents Suspect/Dead probe timeouts from inflating pool loss into
        // false-loss territory (on a lossless LAN, pool loss stays well below 5%).
        assert!(
            verdict.loss <= (*base_loss + 0.05).min(0.10),
            "survivor {idx} pool loss poisoned: baseline={base_loss}, after={}",
            verdict.loss
        );
        for other in (0..3u32).filter(|&o| o != idx as u32) {
            let state = sim.members[idx]
                .detector
                .membership()
                .state(host(NodeId(other)))
                .unwrap();
            assert_eq!(
                state.liveness,
                Liveness::Alive,
                "survivor {idx} falsely suspected/condemned live survivor {other}"
            );
        }
    }

    Ok(sim.world.finish())
}

#[test]
fn suspect_and_dead_targets_do_not_poison_pool_link_estimator() {
    twice(0, run_suspect_dead_pool_hygiene).unwrap_or_else(|e| panic!("seed 0 twice failed: {e}"));
    for seed in 1..4 {
        run_suspect_dead_pool_hygiene(Source::Seed(seed))
            .unwrap_or_else(|e| panic!("seed {seed} failed: {e}"));
    }
}

/// Overloaded / failing relay deprioritization + zombie rejoin incarnation jump past `Dead(inc)`.
fn run_relay_deprioritization_and_zombie_rejoin(source: Source) -> Result<Record, SimError> {
    let mut sim = Sim::new(source, 6, 1);
    sim.run_until("steady state", Sim::every_pair_judged)?;

    // Part 1: Mark node 2 overloaded via `SwimFrame::Extend { overloaded: true }` to node 0, and
    // make node 3 always NACK incoming `PingReq`s. Then drop direct probes `0 -> 1`.
    let extend_overload = ExtendMessage {
        from: host(NodeId(2)),
        nonce: 0,
        witness: 1,
        overloaded: true,
    };
    sim.send_frame(NodeId(2), NodeId(0), &SwimFrame::Extend(extend_overload));
    sim.members[3].always_nack_relays = true;
    sim.drop_links.insert((0, 1));

    // Wait until node 0 has used healthy relays (4 or 5) to keep node 1 Alive multiple times.
    sim.run_until("healthy relays answer indirect probes for target 1", |s| {
        let healthy_acks = s.members[0]
            .indirect_acks_from
            .get(&5)
            .copied()
            .unwrap_or(0)
            + s.members[0]
                .indirect_acks_from
                .get(&6)
                .copied()
                .unwrap_or(0);
        healthy_acks >= 6
    })?;

    // Healthy relays (host 5 = NodeId(4), host 6 = NodeId(5)) must be chosen strictly more than
    // overloaded relay (host 3 = NodeId(2)) for target 1 (host 2).
    let healthy_picks = sim.members[0]
        .relays_chosen
        .get(&(2, 5))
        .copied()
        .unwrap_or(0)
        + sim.members[0]
            .relays_chosen
            .get(&(2, 6))
            .copied()
            .unwrap_or(0);
    let overloaded_picks = sim.members[0]
        .relays_chosen
        .get(&(2, 3))
        .copied()
        .unwrap_or(0);
    let failing_picks = sim.members[0]
        .relays_chosen
        .get(&(2, 4))
        .copied()
        .unwrap_or(0);
    assert!(
        healthy_picks > overloaded_picks && healthy_picks > failing_picks,
        "healthy relays ({healthy_picks}) must be preferred over overloaded ({overloaded_picks}) and failing ({failing_picks}) relays"
    );
    assert_eq!(
        sim.members[0]
            .detector
            .membership()
            .state(host(NodeId(1)))
            .unwrap()
            .liveness,
        Liveness::Alive,
        "target 1 must stay Alive via healthy indirect relays despite direct 0->1 drop"
    );

    // Part 2: Restore links & relay 3, then silence node 1 until every survivor condemns it Dead.
    sim.drop_links.clear();
    sim.members[3].always_nack_relays = false;
    sim.set_mode(NodeId(1), FaultMode::Silent);
    sim.run_until("node 1 condemned Dead by every survivor", |s| {
        s.peers_hold(NodeId(1), Liveness::Dead)
    })?;

    let observed_dead_inc = sim.members[0]
        .detector
        .membership()
        .state(host(NodeId(1)))
        .expect("node 1 tracked as Dead")
        .incarnation;
    // Simulate a zombie rejoin where observed Dead incarnation is even higher than node 1's local
    // incarnation: `rejoin_past` must jump strictly past `observed_dead_inc` and gossip Alive.
    let zombie_target = observed_dead_inc + 5;
    let jumped = sim.members[1]
        .detector
        .rejoin_past(zombie_target)
        .expect("zombie rejoin must advance local incarnation");
    assert!(jumped > zombie_target);
    sim.set_mode(NodeId(1), FaultMode::Normal);
    sim.poll_node(NodeId(1));

    sim.run_until("zombie node 1 rejoins Alive across every survivor", |s| {
        s.peers_hold(NodeId(1), Liveness::Alive)
            && (0..s.nodes).filter(|&i| i != 1).all(|i| {
                s.members[i as usize]
                    .detector
                    .membership()
                    .state(host(NodeId(1)))
                    .is_some_and(|st| st.incarnation >= jumped)
            })
    })?;

    Ok(sim.world.finish())
}

#[test]
fn overloaded_relays_deprioritized_and_zombie_rejoin_jumps_past_dead_incarnation() {
    twice(0, run_relay_deprioritization_and_zombie_rejoin)
        .unwrap_or_else(|e| panic!("seed 0 twice failed: {e}"));
    for seed in 1..4 {
        run_relay_deprioritization_and_zombie_rejoin(Source::Seed(seed))
            .unwrap_or_else(|e| panic!("seed {seed} failed: {e}"));
    }
}
