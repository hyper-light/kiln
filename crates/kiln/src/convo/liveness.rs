//! CP-T3.2. The membership and disk evidence one durable group contributes to the node's
//! shared detector. Only an actual membership change creates or removes a pair reference.
use hyper_durable::{Budget, Driven, EvictionBudget, LogStore, QuorumGuard, Replica, ReplicaError, StateMachine};
use hyper_liveness::{Change, GroupChange, GroupHealth, GroupState};
use hyper_raft::progress::ProgressState;
use hyper_raft::{FlappingDetector, FlappingReport};
use hyper_timing::{PathEstimate, Trust};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

/// Explicit non-zero fallback election span (`TICK * BEAT * 3` = 3 s) used to seed
/// [`QuorumGuard`] and [`FlappingDetector`] before `membership.election()` calibrates.
pub(crate) const FALLBACK_ELECTION_SPAN: Duration = Duration::from_millis(3_000);
/// Multiplier applied to `election_span` for [`QuorumGuard`]'s scaled GCRA eviction window.
pub(crate) const EVICTION_WINDOW_MULTIPLIER: u32 = 6;
/// Maximum automated evictions permitted per [`QuorumGuard`] window.
pub(crate) const EVICTION_MAX_PER_WINDOW: u32 = 1;
/// Fleet-wide concurrent suspect threshold at or above which automated eviction freezes.
pub(crate) const EVICTION_SYSTEMIC_PEERS: Option<usize> = Some(3);
/// Multiplier applied to `election_span` for [`FlappingDetector`]'s sliding telemetry window.
pub(crate) const FLAPPING_SPAN_MULTIPLIER: u32 = 4;
/// Term/leader transitions inside the flapping window that flag churn telemetry.
pub(crate) const FLAPPING_THRESHOLD: usize = 3;

/// Deterministic non-zero `u64` key mapping a 128-bit Raft group id into [`GroupHealth`].
/// Single-group callers passing `0` map deterministically to constant `1`.
pub(crate) const fn group_key(gid: u128) -> u64 {
    if gid == 0 {
        1
    } else {
        let folded = (gid as u64) ^ ((gid >> 64) as u64);
        if folded == 0 { 1 } else { folded }
    }
}

/// Seeds a [`QuorumGuard`] with `forbid_even_quorum_shrink = true` and an explicit non-zero
/// fallback window (`FALLBACK_ELECTION_SPAN * EVICTION_WINDOW_MULTIPLIER`, NEVER `Duration::ZERO`).
pub(crate) fn default_quorum_guard() -> QuorumGuard {
    let budget = EvictionBudget::from_span(
        FALLBACK_ELECTION_SPAN,
        EVICTION_WINDOW_MULTIPLIER,
        EVICTION_MAX_PER_WINDOW,
        EVICTION_SYSTEMIC_PEERS,
    )
    .unwrap_or(EvictionBudget {
        window: FALLBACK_ELECTION_SPAN,
        max_evictions: EVICTION_MAX_PER_WINDOW,
        systemic_peers: EVICTION_SYSTEMIC_PEERS,
    });
    QuorumGuard::new(budget, true)
}

/// Seeds an observability-only [`FlappingDetector`] with the non-zero fallback election window.
pub(crate) fn default_flapping_detector() -> Option<FlappingDetector> {
    FlappingDetector::from_election_span(
        FALLBACK_ELECTION_SPAN,
        FLAPPING_SPAN_MULTIPLIER,
        FLAPPING_THRESHOLD,
    )
}

/// The socket thread only enqueues evidence. Recalibration is read from the latest
/// pair measurements; process verdicts and restarts retain their delivery order.
#[derive(Default)]
pub(crate) struct Inbox {
    events: Vec<crate::liveness::Event>,
    timing: std::collections::HashSet<u64>,
}
impl Inbox {
    pub fn push(&mut self, event: crate::liveness::Event) -> bool {
        if matches!(event,crate::liveness::Event::Timing(peer) if !self.timing.insert(peer)) {
            return false;
        }
        let wake = self.events.is_empty();
        self.events.push(event);
        wake
    }
    pub fn take(&mut self, empty: &mut Vec<crate::liveness::Event>) {
        std::mem::swap(&mut self.events, empty);
        self.timing.clear();
    }
}

pub(crate) struct Membership {
    pub shared: Arc<crate::liveness::Shared>,
    group: u128,
    generation: u64,
    pub revision: u64,
    voters: Vec<u64>,
    outgoing: Vec<u64>,
    executable: bool,
    holding: Option<bool>,
    pub peers: Vec<(u64, u64)>,
    /// Fixed Raft member 1 of kiln.db can have a different authenticated physical peer ID.
    alias: Option<(u64, u64)>,
    pending: Option<u64>,
    election: Option<Duration>,
    /// Observability-only leader/term churn detector (NEVER blocks elections).
    flapping: Option<FlappingDetector>,
    was_flapping: bool,
    /// Bounded per-group wedged-on-live-node overlay, armed ONLY on real unacked leader work.
    health: Option<GroupHealth>,
    peer_progress: BTreeMap<u64, (u64, u64)>,
    health_changes: Vec<GroupChange>,
    was_leader_health: bool,
}

impl Membership {
    pub fn new(
        shared: Arc<crate::liveness::Shared>,
        group: u128,
        alias: Option<(u64, u64)>,
        executable: bool,
    ) -> Self {
        Self::new_with_capacity(shared, group, alias, executable, crate::sync::group::MEMBERS)
    }

    pub fn new_with_capacity(
        shared: Arc<crate::liveness::Shared>,
        group: u128,
        alias: Option<(u64, u64)>,
        executable: bool,
        max_health_entries: usize,
    ) -> Self {
        Self {
            shared,
            group,
            generation: 0,
            revision: 0,
            voters: Vec::new(),
            outgoing: Vec::new(),
            executable,
            holding: None,
            alias,
            peers: Vec::new(),
            pending: None,
            election: None,
            flapping: default_flapping_detector(),
            was_flapping: false,
            health: GroupHealth::new(max_health_entries.max(1)).ok(),
            peer_progress: BTreeMap::new(),
            health_changes: Vec::new(),
            was_leader_health: false,
        }
    }

    fn physical(&self, member: u64) -> u64 {
        self.alias
            .filter(|(r, _)| *r == member)
            .map_or(member, |(_, p)| p)
    }

    fn hold<L: LogStore, M: StateMachine, B: Budget>(
        &mut self,
        replica: &mut Replica<L, M, B>,
        held: bool,
    ) -> Result<(), ReplicaError> {
        if self.holding != Some(held) {
            replica.hold_campaigns(held)?;
            self.holding = Some(held);
        }
        Ok(())
    }

    pub fn reconcile<L: LogStore, M: StateMachine, B: Budget>(
        &mut self,
        replica: &mut Replica<L, M, B>,
        force: bool,
    ) -> anyhow::Result<bool> {
        let configuration = replica.configuration();
        let electorate =
            self.voters != configuration.voters || self.outgoing != configuration.voters_outgoing;
        let sole = configuration.voters.as_slice() == [replica.id()]
            && configuration.voters_outgoing.is_empty();
        let unchanged = !electorate
            && replica.peers().count() == self.peers.len()
            && replica
                .peers()
                .all(|m| self.peers.binary_search_by_key(&m, |(r, _)| *r).is_ok());
        if unchanged && self.generation == self.shared.generation() && !force {
            return Ok(false);
        }
        if electorate || self.generation != self.shared.generation() {
            self.hold(replica, !self.executable || !sole)?;
            self.voters.clone_from(&replica.configuration().voters);
            self.outgoing
                .clone_from(&replica.configuration().voters_outgoing);
        }
        let mut next: Vec<_> = replica.peers().map(|m| (m, self.physical(m))).collect();
        next.sort_unstable();
        next.dedup();
        if !unchanged && self.election.take().is_some() {
            // A different electorate may have no measured quorum yet, even when its
            // physical members are unchanged (learners promoted, or old voters removed).
            for &(_, physical) in &self.peers {
                self.shared.set_group_election(self.group, physical, None);
            }
        }
        let attached = self
            .shared
            .with(|l| -> anyhow::Result<bool> {
                let generation = self.shared.generation();
                let replaced = self.generation != generation;
                if replaced {
                    // References belonged to the retired stream, whose pairs no longer exist.
                    self.peers.clear();
                    self.election = None;
                    self.generation = generation;
                }
                for &(raw, physical) in &next {
                    let added = self.peers.binary_search(&(raw, physical)).is_err();
                    if added {
                        l.attach(physical)?;
                        self.peers.push((raw, physical));
                        self.peers.sort_unstable();
                    }
                    if (added || force || replaced) && !(force && self.alias.is_none()) {
                        if raw == physical {
                            replica.believe_of(l, raw)?;
                        } else {
                            if l.disk_slow(physical) == Some(true) {
                                replica.disk_slow(raw)?;
                            } else {
                                replica.disk_caught_up(raw)?;
                            }
                            if l.stopped(physical) {
                                replica.stopped(raw)?;
                            } else if l.trust(physical) == Some(Trust::Suspected) {
                                replica.suspect(raw)?;
                            } else {
                                replica.trust(raw)?;
                            }
                        }
                    }
                }
                self.peers.retain(|pair| {
                    if next.binary_search(pair).is_ok() {
                        true
                    } else {
                        let _ = l.detach(pair.1);
                        self.peer_progress.remove(&pair.1);
                        if let Some(h) = &mut self.health {
                            h.untrack(group_key(self.group), pair.1);
                        }
                        false
                    }
                });
                if force && self.alias.is_none() {
                    replica.believe_all(l)?;
                }
                replica.resign_without_quorum()?;
                Ok(true)
            })
            .transpose()?
            .unwrap_or(false);
        if attached {
            self.revision = self.revision.wrapping_add(1);
            self.measure(replica)?;
            self.shared.changed();
        } else {
            if !unchanged {
                self.peers = next;
                self.revision = self.revision.wrapping_add(1);
            }
            // The running socket can retire before its replacement is initialized.
            // No old timetable or old attachment may start a ballot in that interval.
            self.hold(replica, !self.executable || !sole)?;
            if self.election.take().is_some() {
                for &(_, peer) in &self.peers {
                    self.shared.set_group_election(self.group, peer, None);
                }
            }
        }
        Ok(attached)
    }

    pub fn measure<L: LogStore, M: StateMachine, B: Budget>(
        &mut self,
        replica: &mut Replica<L, M, B>,
    ) -> anyhow::Result<()> {
        let span = self
            .shared
            .with(|l| -> anyhow::Result<Option<Duration>> {
                let conf = replica.configuration();
                if conf.voters_outgoing.is_empty()
                    && let Some(span) = replica.measure(l)?
                {
                    return Ok(Some(span.election));
                }
                // kiln.db member 1 names the original server in its WAL; the detector knows its
                // physical identity. A sole voter needs no election, but its replication retries to
                // learners use their measured paths (the core arms those only with work in flight).
                let conf = replica.configuration();
                let Some(granularity) = l.granularity() else {
                    return Ok(None);
                };
                let individual = |voters: &[u64], learners: bool| {
                    let paths = self
                        .peers
                        .iter()
                        .filter(|(raw, _)| learners || voters.contains(raw))
                        .filter_map(|(_, p)| l.round_trip(*p));
                    let count = if learners {
                        self.peers.len().saturating_add(1)
                    } else {
                        voters.len()
                    };
                    let durable = l.flush_mean().unwrap_or_default();
                    let outside = !learners && !voters.contains(&replica.id());
                    let mut ballot = hyper_timing::Ballot::measure(
                        paths.clone(),
                        count.max(2),
                        durable,
                        granularity,
                    )?;
                    if outside {
                        // An outgoing half may exclude this candidate. Find the
                        // first measured arrival at which its actual majority can vote.
                        let means = paths.filter(|p| p.samples() > 0).map(|p| p.mean_ns());
                        let arrival = means
                            .clone()
                            .filter(|&t| means.clone().filter(|&x| x <= t).count() > count / 2)
                            .min()?;
                        ballot.round = Duration::from_nanos(arrival).saturating_add(durable);
                    }
                    Some(hyper_raft::Timing::of(&ballot, &ballot.span(granularity)?))
                };
                let mut timing: Option<hyper_raft::Timing> = None;
                let joint = !conf.voters_outgoing.is_empty();
                for voters in [&conf.voters, &conf.voters_outgoing] {
                    if voters.is_empty() || (joint && voters.as_slice() == [replica.id()]) {
                        continue;
                    }
                    let Some(half) = individual(voters, !joint && voters.len() == 1) else {
                        return Ok(None);
                    };
                    let t = timing.get_or_insert(half);
                    t.span = t.span.max(half.span);
                    t.round = t.round.max(half.round);
                    t.election = t.election.max(half.election);
                }
                if let Some(timing) = timing {
                    replica.set_timing(timing)?;
                    return Ok(Some(timing.election));
                }
                Ok(None)
            })
            .transpose()?
            .flatten();
        let sole = replica.configuration().voters.as_slice() == [replica.id()]
            && replica.configuration().voters_outgoing.is_empty();
        self.hold(replica, !self.executable || (!sole && span.is_none()))?;
        if span.is_none() && self.election.take().is_some() {
            for &(_, p) in &self.peers {
                self.shared.set_group_election(self.group, p, None);
            }
        }
        if let Some(span) = span
            && self.election != Some(span)
        {
            for &(_, peer) in &self.peers {
                self.shared.set_group_election(self.group, peer, Some(span));
            }
            if let Some(flapping) = &mut self.flapping {
                flapping.set_window(span.saturating_mul(FLAPPING_SPAN_MULTIPLIER));
            }
            self.election = Some(span);
        }
        Ok(())
    }

    /// Counts suspect or stopped voters (excluding `me`) and fleet-wide suspect/stopped peers
    /// (excluding `me`) directly via `self.shared.with(|l| ...)`, resolving Raft member aliases.
    pub fn suspect_counts(
        &self,
        voters: impl IntoIterator<Item = u64>,
        me: u64,
        fleet_peers: impl IntoIterator<Item = u64>,
    ) -> (usize, usize) {
        let voter_phys: BTreeSet<u64> = voters
            .into_iter()
            .filter(|&id| id != me)
            .map(|id| self.physical(id))
            .collect();
        let fleet_phys: BTreeSet<u64> = fleet_peers
            .into_iter()
            .filter(|&id| id != me)
            .map(|id| self.physical(id))
            .collect();
        self.shared
            .with(|l| {
                let is_suspect = |p: u64| l.stopped(p) || l.trust(p) == Some(Trust::Suspected);
                let suspect_voters = voter_phys.iter().copied().filter(|&p| is_suspect(p)).count();
                let suspect_peers = fleet_phys.iter().copied().filter(|&p| is_suspect(p)).count();
                (suspect_voters, suspect_peers)
            })
            .unwrap_or((0, 0))
    }

    /// Records `(term, leader)` churn telemetry in [`FlappingDetector`] (observability only —
    /// NEVER blocks or delays elections).
    pub fn observe_flapping(&mut self, term: u64, leader: u64) -> Option<FlappingReport> {
        let now_ns = self.shared.now_ns();
        let report = self.flapping.as_mut()?.observe(now_ns, term, leader);
        if report.flapping && !self.was_flapping {
            tracing::warn!(
                group = group_key(self.group),
                transitions_in_window = report.transitions_in_window,
                total_transitions = report.total_transitions,
                term = report.last_term,
                leader = report.last_leader,
                "raft group leader/term flapping detected"
            );
        } else if !report.flapping && self.was_flapping {
            tracing::info!(
                group = group_key(self.group),
                total_transitions = report.total_transitions,
                term = report.last_term,
                leader = report.last_leader,
                "raft group leader/term flapping cleared"
            );
        }
        self.was_flapping = report.flapping;
        Some(report)
    }

    /// Read-only snapshot of [`FlappingDetector`] telemetry at `self.shared.now_ns()`.
    pub fn flapping_report(&self) -> Option<FlappingReport> {
        let now_ns = self.shared.now_ns();
        self.flapping.as_ref().map(|f| f.report(now_ns))
    }

    /// Whether this group currently has leader-side health tracking active (so `Event::Timing`
    /// only polls groups that are actively leading/tracking pending work).
    pub fn has_pending_health(&self) -> bool {
        self.was_leader_health || !self.peer_progress.is_empty()
    }

    /// Current [`GroupState`] for Raft member `member`, if tracked.
    #[cfg(test)]
    pub fn group_health_state(&self, member: u64) -> Option<GroupState> {
        let physical = self.physical(member);
        self.health.as_ref()?.state(group_key(self.group), physical)
    }

    /// Physical peer IDs currently flagged [`GroupState::Wedged`] for this group.
    pub fn wedged_peers(&self) -> Vec<u64> {
        let key = group_key(self.group);
        self.health
            .as_ref()
            .map(|h| h.wedged().filter(|&(g, _)| g == key).map(|(_, p)| p).collect())
            .unwrap_or_default()
    }

    /// Updates [`GroupHealth`] from live leader replication progress and polls transitions against
    /// the shared [`Liveness`] stream at `self.shared.now_ns()`.
    ///
    /// Arms `note_pending` ONLY on real unacked work (`progress.matched < last_index`, in-flight
    /// snapshot, or unconfirmed joint conf change), calls `note_progress` when progress advances,
    /// and clears pending waits on catch-up, idle, or leadership step-down (ZERO idle false positives).
    pub fn poll_group_health<L: LogStore, M: StateMachine, B: Budget>(
        &mut self,
        replica: &Replica<L, M, B>,
    ) -> &[GroupChange] {
        self.health_changes.clear();
        let Some(health) = self.health.as_mut() else {
            return &self.health_changes;
        };
        let now_ns = self.shared.now_ns();
        let key = group_key(self.group);

        if !replica.is_leader() {
            if self.was_leader_health || !self.peer_progress.is_empty() {
                let tracked: Vec<u64> = self.peer_progress.keys().copied().collect();
                for physical in tracked {
                    if let Some(state) = health.clear_pending(key, physical) {
                        self.health_changes.push(GroupChange { group: key, peer: physical, state, at_ns: now_ns });
                    }
                }
                let wedged: Vec<u64> = health
                    .wedged()
                    .filter(|&(g, _)| g == key)
                    .map(|(_, p)| p)
                    .collect();
                for physical in wedged {
                    if let Some(state) = health.clear_pending(key, physical) {
                        self.health_changes.push(GroupChange { group: key, peer: physical, state, at_ns: now_ns });
                    }
                }
                self.peer_progress.clear();
                self.was_leader_health = false;
            }
            for change in &self.health_changes {
                if change.state == GroupState::Healthy {
                    tracing::info!(group = change.group, peer = change.peer, "raft group health cleared on step-down");
                }
            }
            return &self.health_changes;
        }

        self.was_leader_health = true;
        let me = replica.id();
        let last_index = replica.core().raft.log().last_index().unwrap_or(0);
        let conf = replica.configuration();
        let in_flight_conf = !conf.voters_outgoing.is_empty();
        let tracker = replica.core().raft.tracker();

        let current_physical: BTreeSet<u64> = self.peers.iter().map(|&(_, p)| p).collect();
        let stale: Vec<u64> = self
            .peer_progress
            .keys()
            .copied()
            .filter(|p| !current_physical.contains(p))
            .collect();
        for p in stale {
            self.peer_progress.remove(&p);
            health.untrack(key, p);
        }

        let mut immediate_recoveries: Vec<GroupChange> = Vec::new();
        self.shared.with(|l| {
            for &(raw, physical) in &self.peers {
                if raw == me {
                    continue;
                }
                let Some(progress) = tracker.get(raw) else {
                    if let Some(state) = health.clear_pending(key, physical) {
                        immediate_recoveries.push(GroupChange { group: key, peer: physical, state, at_ns: now_ns });
                    }
                    self.peer_progress.remove(&physical);
                    continue;
                };
                let matched = progress.matched;
                let committed = progress.committed_index;
                let prev = self.peer_progress.insert(physical, (matched, committed));
                let advanced = prev.is_some_and(|(pm, pc)| {
                    matched > pm || (in_flight_conf && committed > pc)
                });
                let snapshot_in_flight = progress.state == ProgressState::Snapshot;
                let has_unacked_work = matched < last_index
                    || snapshot_in_flight
                    || (in_flight_conf && committed < last_index);

                if advanced && let Some(state) = health.note_progress(key, physical, now_ns) {
                    immediate_recoveries.push(GroupChange { group: key, peer: physical, state, at_ns: now_ns });
                }
                if has_unacked_work {
                    let _ = health.note_pending(key, physical, now_ns, l);
                } else if let Some(state) = health.clear_pending(key, physical) {
                    immediate_recoveries.push(GroupChange { group: key, peer: physical, state, at_ns: now_ns });
                }
            }
            health.poll(now_ns, l, &mut self.health_changes);
        });

        if !immediate_recoveries.is_empty() {
            immediate_recoveries.append(&mut self.health_changes);
            self.health_changes = immediate_recoveries;
        }
        for change in &self.health_changes {
            match change.state {
                GroupState::Wedged => {
                    tracing::warn!(
                        group = change.group,
                        peer = change.peer,
                        at_ns = change.at_ns,
                        "raft group wedged on live peer (node heartbeats healthy while group replication stalled)"
                    );
                }
                GroupState::Healthy => {
                    tracing::info!(
                        group = change.group,
                        peer = change.peer,
                        at_ns = change.at_ns,
                        "raft group recovered to healthy on live peer"
                    );
                }
            }
        }
        &self.health_changes
    }

    pub fn timed(&self) -> bool {
        self.election.is_some()
    }
    pub fn election(&self) -> Option<Duration> {
        self.election
    }

    pub fn belief<L: LogStore, M: StateMachine, B: Budget>(
        &self,
        replica: &mut Replica<L, M, B>,
        change: Change,
    ) -> Result<(), ReplicaError> {
        let peer = change.peer();
        let Some(&(member, _)) = self.peers.iter().find(|p| p.1 == peer) else {
            return Ok(());
        };
        match change {
            Change::Suspected(_) => {
                replica.suspect(member)?;
                replica.resign_without_quorum()
            }
            Change::Trusted { .. } => replica.trust(member),
            Change::Restarted { .. } => replica.restarted(member),
            Change::Stopped { .. } => {
                replica.stopped(member)?;
                replica.resign_without_quorum()
            }
            Change::DiskSlow { .. } => replica.disk_slow(member),
            Change::DiskCaughtUp { .. } => replica.disk_caught_up(member),
            Change::ModeDiffers { .. } | Change::ModeAgrees { .. } => Ok(()),
        }
    }

    pub fn has_detector(&self) -> bool {
        self.shared.with(|_| ()).is_some()
    }

    pub fn can_receive_lead(&self, member: u64) -> bool {
        let p = self.physical(member);
        self.shared.with(|l| {
            !l.stopped(p)
                && matches!(l.trust(p), Some(Trust::Trusted { .. }))
                && l.disk_slow(p) != Some(true)
        }) == Some(true)
    }

    /// CP-T3.2. The detector's verdict that `member` can't take the lead: it's gone ([`lost`](Self::lost))
    /// or its disk is slow. A link with no verdict yet is none of these: its first verdict comes as
    /// an event.
    pub fn refuses_lead(&self, member: u64) -> bool {
        let p = self.physical(member);
        self.lost(member) || self.shared.with(|l| l.disk_slow(p) == Some(true)) == Some(true)
    }

    /// The detector's verdict that `member` is gone: it stopped or it's suspected. A link with no
    /// verdict yet is neither.
    pub fn lost(&self, member: u64) -> bool {
        let p = self.physical(member);
        self.shared.with(|l| l.stopped(p) || l.trust(p) == Some(Trust::Suspected)) == Some(true)
    }

    /// AD-1 P1.2. A log with a slow local device can hand its lead to an up-to-date
    /// voter whose disk has room. The execution owner is an independent committed field.
    pub fn yield_stalled_log<L: LogStore, M: StateMachine, B: Budget>(
        &self,
        replica: &mut Replica<L, M, B>,
        eligible: impl Fn(u64) -> bool,
    ) -> Result<bool, ReplicaError> {
        if !replica.is_leader() || self.shared.with(|l| l.own_disk_slow()) != Some(true) {
            return Ok(false);
        }
        let heir = replica.configuration().voters.iter().copied().find(|peer| {
            *peer != replica.id()
                && eligible(*peer)
                && !replica.disk_is_slow(*peer)
                && replica.caught_up(*peer)
                && self.can_receive_lead(*peer)
        });
        if let Some(heir) = heir {
            replica.transfer(heir)?;
            return Ok(true);
        }
        Ok(false)
    }

    pub fn io(&mut self, driven: &Driven) {
        if driven.flushed.is_some() || self.pending != driven.out_since {
            self.shared
                .report_io(self.group, driven.flushed, driven.out_since);
            self.pending = driven.out_since;
        }
    }
}

impl Drop for Membership {
    fn drop(&mut self) {
        for &(_, peer) in &self.peers {
            self.shared.set_group_election(self.group, peer, None);
        }
        self.shared.with(|l| {
            if self.generation != self.shared.generation() {
                return;
            }
            for (_, peer) in self.peers.drain(..) {
                let _ = l.detach(peer);
            }
        });
        self.shared.forget_group_io(self.group);
        self.shared.changed();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyper_durable::{EntryRef, EvictionDecision, Fatal, Output as DurableOutput, Point, RamStore, ShrinkDecision, Unbounded};
    use hyper_liveness::{Output as LivenessOutput, Settings as LivenessSettings, Write};
    use hyper_raft::proto::{ConfChangeV2, ConfState};
    use hyper_timing::Exposure;
    use std::task::Waker;

    const MS: u64 = 1_000_000;

    #[derive(Default)]
    struct Sink {
        beats: Vec<(u64, Vec<u8>)>,
        changes: Vec<Change>,
        flushes: usize,
    }

    impl LivenessOutput for Sink {
        fn heartbeat(&mut self, peer: u64, message: &[u8]) {
            self.beats.push((peer, message.to_vec()));
        }
        fn flush(&mut self) {
            self.flushes += 1;
        }
        fn change(&mut self, change: Change) {
            self.changes.push(change);
        }
    }

    struct DummyMachine {
        applied: Point,
        conf: ConfState,
    }

    impl DummyMachine {
        fn new(voters: Vec<u64>) -> Self {
            Self {
                applied: Point { index: 0, term: 0 },
                conf: ConfState { voters, ..ConfState::default() },
            }
        }
    }

    impl StateMachine for DummyMachine {
        type Answer = ();
        fn apply(&mut self, entry: &EntryRef<'_>, _answers: &mut Vec<()>) -> Result<(), Fatal> {
            self.applied = Point { index: entry.index, term: entry.term };
            Ok(())
        }
        fn apply_change(&mut self, at: Point, _change: &ConfChangeV2, configuration: &ConfState) -> Result<(), Fatal> {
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
        fn install(&mut self, _image: &[u8], at: Point, configuration: &ConfState) -> Result<(), Fatal> {
            self.applied = at;
            self.conf = configuration.clone();
            Ok(())
        }
        fn install_configuration(&mut self, at: Point, configuration: &ConfState) -> Result<(), Fatal> {
            self.applied = at;
            self.conf = configuration.clone();
            Ok(())
        }
        fn persist(&mut self) -> Result<(), Fatal> {
            Ok(())
        }
    }

    fn pump_liveness_links(nodes: &mut [(u64, Arc<crate::liveness::Shared>)], now: &mut u64, steps: u64, cut_peer: Option<u64>) {
        let mut sinks: Vec<(u64, Sink)> = nodes.iter().map(|(id, _)| (*id, Sink::default())).collect();
        for step in 0..steps {
            let mut next = *now + 2 * MS;
            for (_, sh) in nodes.iter() {
                if let Some(Some(w)) = sh.with(|l| l.wake()) {
                    next = next.min(w.max(*now));
                }
            }
            for (_, sh) in nodes.iter() {
                sh.with(|l| {
                    if let Some(w) = l.wake()
                        && next >= w
                    {
                        l.on_wait(w, next + 50_000);
                    }
                });
            }
            *now = next + 50_000;
            let flush = 100_000 + (step % 5) * 10_000;
            for ((_, sh), (_, sink)) in nodes.iter().zip(sinks.iter_mut()) {
                sink.beats.clear();
                sink.flushes = 0;
                sh.set_test_clock(*now + flush);
                sh.with(|l| {
                    l.on_durable(Write::Log, *now, *now + flush);
                    l.poll(*now + flush, sink);
                    if sink.flushes > 0 {
                        l.on_durable(Write::Liveness, *now, *now + flush);
                        l.poll(*now + flush, sink);
                    }
                });
            }
            *now += flush;
            let rtt = 200_000 + (step % 7) * 20_000;
            let delivered: Vec<(u64, u64, Vec<u8>)> = sinks
                .iter_mut()
                .flat_map(|(from, sink)| {
                    let from = *from;
                    sink.beats.drain(..).map(move |(to, msg)| (from, to, msg))
                })
                .collect();
            for (from, to, msg) in delivered {
                if cut_peer.is_some_and(|c| c == from || c == to) {
                    continue;
                }
                if let Some((_, dst)) = nodes.iter().find(|(id, _)| *id == to) {
                    let mut sink = Sink::default();
                    dst.with(|l| {
                        let _ = l.on_heartbeat(from, &msg, *now + rtt, &mut sink);
                    });
                }
            }
            *now += rtt;
            for (_, sh) in nodes.iter() {
                sh.set_test_clock(*now);
            }
        }
    }

    #[test]
    fn k3_quorum_guard_default_has_nonzero_window_and_forbids_even_shrink() -> anyhow::Result<()> {
        let mut guard = default_quorum_guard();
        assert!(
            !guard.limiter().window().is_zero(),
            "fallback eviction window must never be Duration::ZERO"
        );
        assert_eq!(
            guard.limiter().window(),
            FALLBACK_ELECTION_SPAN.saturating_mul(EVICTION_WINDOW_MULTIPLIER)
        );
        assert_eq!(
            guard.check_shrink(3, 2, false),
            ShrinkDecision::EvenQuorumCliff { before: 3, after: 2 },
            "3 -> 2 shrink must be rejected"
        );
        assert_eq!(guard.check_shrink(3, 1, false), ShrinkDecision::Allow, "3 -> 1 atomic shrink allowed");
        assert_eq!(guard.check_shrink(3, 3, false), ShrinkDecision::Allow, "3 -> 3 swap allowed");

        let t0 = 1_000 * MS;
        // Pre-checking never burns eviction budget.
        for _ in 0..5 {
            assert_eq!(guard.check_eviction(t0, 3, 1, 1), EvictionDecision::Allow);
        }
        // Systemic suspects freeze automated eviction.
        assert_eq!(guard.check_eviction(t0, 3, 2, 2), EvictionDecision::FrozenSystemic);
        assert_eq!(guard.check_eviction(t0, 3, 1, 3), EvictionDecision::FrozenSystemic);

        // Charging try_evict ONCE consumes the 1-per-window budget; second check freezes until window elapses.
        assert_eq!(guard.try_evict(t0, 3, 1, 1), EvictionDecision::Allow);
        assert_eq!(guard.check_eviction(t0 + MS, 3, 1, 1), EvictionDecision::FrozenBudget);
        let next = guard.limiter().next_budget_ns().ok_or_else(|| anyhow::anyhow!("missing budget expiry timestamp"))?;
        assert!(next > t0);
        assert_eq!(guard.check_eviction(next, 3, 1, 1), EvictionDecision::Allow);

        // Calibration updates window dynamically.
        let calibrated = Duration::from_secs(12);
        guard.limiter_mut().set_window(calibrated);
        assert_eq!(guard.limiter().window(), calibrated);
        Ok(())
    }

    #[test]
    fn k3_flapping_detector_flags_churn_and_calibrates_window() -> anyhow::Result<()> {
        let sh = crate::liveness::Shared::isolated(1);
        sh.initialize_for_test(LivenessSettings {
            local: 1,
            run: 1,
            max_peers: 8,
            history: Exposure::new(),
            resolution: Duration::from_nanos(1),
        })?;
        sh.set_test_clock(10 * MS);
        let mut m = Membership::new(sh.clone(), 42, None, true);
        assert_eq!(group_key(0), 1);
        assert_ne!(group_key(42), 0);

        // Baseline observation does not flag flapping.
        let r0 = m.observe_flapping(1, 1).ok_or_else(|| anyhow::anyhow!("flapping detector should be enabled"))?;
        assert!(!r0.flapping);

        // Rapid term/leader churn inside the fallback window triggers flapping telemetry.
        let mut flagged = false;
        for step in 0..5u64 {
            sh.set_test_clock((20 + step * 50) * MS);
            let rep = m.observe_flapping(2 + step, (step % 3) + 1).ok_or_else(|| anyhow::anyhow!("missing flapping report"))?;
            if rep.flapping {
                flagged = true;
            }
        }
        assert!(flagged, "rapid term/leader churn must flag FlappingDetector");
        assert!(m.flapping_report().is_some_and(|r| r.flapping && r.total_transitions >= 3));

        // Advancing well past the flapping window clears the flapping flag cleanly.
        let past_window = (20 + 5 * 50) * MS
            + u64::try_from(FALLBACK_ELECTION_SPAN.saturating_mul(FLAPPING_SPAN_MULTIPLIER + 2).as_nanos())
                .unwrap_or(u64::MAX);
        sh.set_test_clock(past_window);
        let settled = m.observe_flapping(6, 1).ok_or_else(|| anyhow::anyhow!("missing settled flapping report"))?;
        assert!(!settled.flapping, "flapping must clear once churn ages out of the window");
        Ok(())
    }

    #[test]
    fn k3_group_health_detects_wedged_live_peer_with_zero_idle_false_positives() -> anyhow::Result<()> {
        let mut history = Exposure::new();
        history.on_exposure(Duration::from_secs(3_600));
        let make_shared = |id: u64| -> anyhow::Result<Arc<crate::liveness::Shared>> {
            let sh = crate::liveness::Shared::isolated(id);
            sh.initialize_for_test(LivenessSettings {
                local: id,
                run: 1,
                max_peers: 8,
                history,
                resolution: Duration::from_nanos(1),
            })?;
            sh.with(|l| l.on_durable(Write::Log, 1_000, 101_000));
            Ok(sh)
        };
        let (sh1, sh2, sh3) = (make_shared(1)?, make_shared(2)?, make_shared(3)?);
        let mut nodes = vec![(1, sh1.clone()), (2, sh2.clone()), (3, sh3.clone())];
        let mut now = MS;
        for (_, sh) in &nodes {
            sh.set_test_clock(now);
        }

        // Open a 3-voter RamStore replica cluster; elect node 1 and catch up nodes 2 & 3.
        let make_replica = |id: u64| -> anyhow::Result<Replica<RamStore, DummyMachine, Unbounded>> {
            let s = crate::convo::raft::raft_settings(id, 4)?;
            Replica::open(&s, RamStore::new(), DummyMachine::new(vec![1, 2, 3]), Unbounded)
                .map_err(|e| anyhow::anyhow!("{e:?}"))
        };
        let (mut r1, mut r2, mut r3) = (make_replica(1)?, make_replica(2)?, make_replica(3)?);
        let waker = Waker::noop();
        r1.campaign().map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let deliver = |r1: &mut Replica<RamStore, DummyMachine, Unbounded>,
                       r2: &mut Replica<RamStore, DummyMachine, Unbounded>,
                       r3: &mut Replica<RamStore, DummyMachine, Unbounded>,
                       now: u64,
                       drop_peer3: bool|
         -> anyhow::Result<()> {
            let mut out = DurableOutput::default();
            for _ in 0..32 {
                let mut msgs = Vec::new();
                for r in [&mut *r1, &mut *r2, &mut *r3] {
                    crate::sync::group::pump(r, now, waker, &mut out, &mut msgs)
                        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
                }
                let in_flight = r1.in_flight() + r2.in_flight() + r3.in_flight();
                if msgs.is_empty() && in_flight == 0 {
                    break;
                }
                for m in msgs {
                    if drop_peer3 && (m.to == 3 || m.from == 3) {
                        continue;
                    }
                    match m.to {
                        1 => { let _ = r1.step(m); }
                        2 => { let _ = r2.step(m); }
                        3 => { let _ = r3.step(m); }
                        _ => {}
                    }
                }
            }
            Ok(())
        };
        deliver(&mut r1, &mut r2, &mut r3, now, false)?;
        assert!(r1.is_leader(), "node 1 must win election");

        // Attach Membership on node 1 and calibrate liveness links with nodes 2 & 3.
        let mut m1 = Membership::new(sh1.clone(), 99, None, true);
        m1.reconcile(&mut r1, true)?;
        sh2.with(|l| { let _ = l.attach(1); let _ = l.set_election(1, Duration::from_millis(5)); });
        sh3.with(|l| { let _ = l.attach(1); let _ = l.set_election(1, Duration::from_millis(5)); });
        sh1.with(|l| {
            let _ = l.set_election(2, Duration::from_millis(5));
            let _ = l.set_election(3, Duration::from_millis(5));
        });
        pump_liveness_links(&mut nodes, &mut now, 400, None);
        assert!(m1.can_receive_lead(2) && m1.can_receive_lead(3), "both peers must be Trusted on node liveness");
        let _ = m1.measure(&mut r1);

        // Phase 1: Idle / caught-up — advance node heartbeats across many rounds -> ZERO false positives!
        for _ in 0..20 {
            pump_liveness_links(&mut nodes, &mut now, 25, None);
            let changes = m1.poll_group_health(&r1);
            assert!(
                changes.iter().all(|c| c.state != GroupState::Wedged),
                "idle caught-up peers must NEVER trigger GroupState::Wedged: {changes:?}"
            );
            assert!(m1.wedged_peers().is_empty());
        }

        // Phase 2: Propose real unacked work while dropping Raft frames to peer 3 ONLY, keeping
        // node-level liveness heartbeats healthy for peer 3 -> GroupHealth flags peer 3 Wedged!
        r1.propose(Vec::new(), b"work-1".to_vec()).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        deliver(&mut r1, &mut r2, &mut r3, now, true)?;
        let mut saw_wedged = false;
        for _ in 0..40 {
            pump_liveness_links(&mut nodes, &mut now, 25, None);
            let changes = m1.poll_group_health(&r1);
            if changes.iter().any(|c| c.peer == 3 && c.state == GroupState::Wedged) {
                saw_wedged = true;
                break;
            }
        }
        assert!(saw_wedged, "live peer with stalled Raft group replication must be flagged Wedged");
        assert_eq!(m1.wedged_peers(), vec![3]);
        assert_eq!(m1.group_health_state(3), Some(GroupState::Wedged));
        assert_ne!(m1.group_health_state(2), Some(GroupState::Wedged), "caught-up peer 2 must stay Healthy");

        // Phase 3: Restore Raft delivery to peer 3 -> `matched` advances -> recovers to Healthy!
        deliver(&mut r1, &mut r2, &mut r3, now, false)?;
        let changes = m1.poll_group_health(&r1);
        assert!(
            changes.iter().any(|c| c.peer == 3 && c.state == GroupState::Healthy),
            "progress advance must recover peer 3 to Healthy: {changes:?}"
        );
        assert!(m1.wedged_peers().is_empty());

        // Phase 4: Node crash / Suspected does NOT falsely wedge: cut peer 2's node liveness +
        // propose unacked work to peer 2 -> once suspected, peer 2 is NOT flagged Wedged!
        r1.propose(Vec::new(), b"work-2".to_vec()).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        let mut msgs = Vec::new();
        let mut out = DurableOutput::default();
        for _ in 0..4 {
            crate::sync::group::pump(&mut r1, now, waker, &mut out, &mut msgs).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            if r1.in_flight() == 0 && !msgs.is_empty() {
                break;
            }
        }
        msgs.append(&mut out.messages);
        for m in msgs {
            if m.to == 3 {
                let _ = r3.step(m);
            }
        }
        // Cut node-level liveness for peer 2 so peer 2 becomes Suspected.
        for _ in 0..80 {
            pump_liveness_links(&mut nodes, &mut now, 10, Some(2));
            let _ = m1.poll_group_health(&r1);
            if sh1.with(|l| l.trust(2) == Some(Trust::Suspected)) == Some(true) {
                break;
            }
        }
        assert_eq!(sh1.with(|l| l.trust(2)), Some(Some(Trust::Suspected)));
        assert!(!m1.wedged_peers().contains(&2), "suspected/crashed node must NOT be flagged Wedged");

        // Phase 5: Step-down clears all pending & wedged state cleanly.
        deliver(&mut r1, &mut r2, &mut r3, now, true)?;
        r1.propose(Vec::new(), b"work-3".to_vec()).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        deliver(&mut r1, &mut r2, &mut r3, now, true)?;
        for _ in 0..40 {
            pump_liveness_links(&mut nodes, &mut now, 25, None);
            let _ = m1.poll_group_health(&r1);
            if m1.wedged_peers().contains(&3) {
                break;
            }
        }
        assert!(m1.wedged_peers().contains(&3));
        // Force leader step-down by stepping a higher-term heartbeat from peer 2.
        let mut hb = hyper_raft::proto::message(1, hyper_raft::proto::MessageType::MsgHeartbeat);
        hb.from = 2;
        hb.term = r1.term() + 5;
        let _ = r1.step(hb);
        assert!(!r1.is_leader());
        let cleared = m1.poll_group_health(&r1);
        assert!(cleared.iter().any(|c| c.peer == 3 && c.state == GroupState::Healthy));
        assert!(m1.wedged_peers().is_empty());
        assert!(!m1.has_pending_health());
        Ok(())
    }
}
