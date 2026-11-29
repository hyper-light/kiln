//! The owner's side (docs/lb.md "The owner"): the node that asks for a run owns it until its
//! runner says it started, waits or never can, and decides where it goes.
//!
//! Its view of a runner is that runner's last word less what the owner has sent it since and not
//! heard back about (in flight): it deducts what it sends at once, so starts in flight never herd
//! onto one runner. The pick is the next in turn of the highest bucket of the signature's
//! [`Index`]: the member with the most room by the rank key (free whole CPUs until runners measure
//! their speed; docs/lb.md "Rank"), every dimension checked exactly at the view (W05-R23's "least
//! loaded, then most free"). That is O(1); when that member is short of what's asked, the pick
//! walks on, member by member, and counts it ([`Counts::walked`]). Equals take turns from a cursor
//! each owner starts at its own place, so owners sharing runners don't all pick the same one.
//!
//! Off that path: a run no member has room for waits at runners, not here (fair share lives where
//! the contention is): at the two members nearest to fitting, the first to hold its room wins and
//! the other is withdrawn, so it never starts twice. A runner's decline carries its room, so the
//! next pick never repeats the miss, and the loop ends when no member fits (then the run waits):
//! it is bounded by the members. A link that drops leaves the owner unsure of what it had there
//! until the runner says it all again (Synced, with how many of its runs have ended there); a
//! runner that started again (a newer epoch in its word) has lost every run it had.

use super::index::{BUCKETS, Index};
use super::msg::{self, Brief, NO_FAST, Of, Start, ToOwner, ToRunner, Why, Word};
use super::order::Order;
use super::slab::{Handle, Slab};
use super::weights::{FellBack, Weights};
use super::{Amounts, CPU, KindId, NIL, OwnerId, RunnerId, SigId, multi, narrow, rest, rest_fits};

/// How many runners a run that finds no room waits at: two. With two choices the most loaded of
/// n bins holds log log n / ln 2 + O(1) instead of Θ(log n / log log n), and each choice past the
/// second only divides the first term by log d (Azar, Broder, Karlin and Upfal, "Balanced
/// Allocations", SIAM J. Comput. 29(1), 1999); for queues, the second choice is where the
/// exponential gain is (Mitzenmacher, "The Power of Two Choices in Randomized Load Balancing",
/// IEEE TPDS 12(10), 2001); and Sparrow measured two probes per task with late binding, the first
/// worker free taking it, as its best trade of messages for waiting (Ousterhout et al., SOSP 2013).
pub const PLACES: usize = 2;

/// The rank key's multiplier at the reference speed: ceil(2^40 / CPU), so `(view * SCALE) >> 40`
/// is `view / CPU`, whole free CPUs, for every u32 view (the excess, view * 0.224 / 2^40, stays
/// under the 1/1000 a view's fraction keeps below the next whole CPU): a multiply and a shift, no
/// divide. A runner's measured per-core speed over its slowness scales it, folded in when its
/// word says them (core-equivalents under contention; docs/lb.md "Rank").
pub const SCALE: u32 = 1_099_511_628;

/// A runner's speed in its word is in 1/1024 of the reference core's (0: not measured).
pub const SPEED_ONE: u32 = 1024;

/// Spreads owners' cursors over the fleet: floor(2^32 / φ), Fibonacci hashing (Knuth, TAOCP vol.
/// 3, §6.4: successive multiples of it modulo 2^32 fall as evenly as any sequence can).
const SPREAD: u32 = 2_654_435_769;

// A runner's flags at its owner.
const KNOWN: u32 = 1;
/// Its link is up and synced: it is in its indexes' buckets.
const UP: u32 = 2;
/// Its last word had all of its memory, disk and GPUs free.
const WHOLE: u32 = 4;
/// It is a member of more than one index.
const MORE: u32 = 8;
/// Its rise is in the owner's put-off list ([`Owner::ended_batch`]).
const PUT_OFF: u32 = 16;
/// Its key went to or from 0 and its places in the disk, link and network orders haven't
/// followed yet: it is in the owner's `dirty` list, applied before an ask reads those orders
/// (they bear only on asks with those terms, so plain asks don't keep them).
const DIRTY: u32 = 32;

// A run's states at its owner.
const STARTING: u32 = 1;
const STARTED: u32 = 2;
const WAITING: u32 = 3;
const GOING: u32 = 4;
const STATE: u32 = 7;
/// Its runner's link dropped while it was starting, started or going there: what became of it
/// waits for the runner's Synced.
const UNSURE: u32 = 8;
/// Its asker gave up while its start or Go was in flight: told when it starts (the shell ends
/// it there), forgotten if it doesn't, never placed again.
const CANCELLED: u32 = 16;

/// What the owner keeps of each runner, all that a decision or a word reads of it: 32 bytes,
/// aligned, so four share one of Apple silicon's 128-byte cache lines (two an x86 one) and none
/// straddles two. (16 would mean narrowing the counts that must not wrap.)
#[derive(Debug, Clone, Copy)]
#[repr(C, align(32))]
struct Peer {
    /// CPU free as this owner sees it, in thousandths: its last word less `inflight`.
    view: u32,
    /// CPU of the starts sent to it and not heard back about.
    inflight: u32,
    /// Its epoch (the low half) and what a word's stamp must say for the fast paths to take it
    /// ([`msg::stamp`]: its speed when it is known, up and whole; [`NO_FAST`] when it isn't).
    stamp: u64,
    /// How many of this owner's runs it has said ended, this epoch.
    heard: u32,
    /// Its rank key's multiplier: [`SCALE`] times its per-core speed over its slowness, as its
    /// word last said them ([`scale_of`]). Its narrow order and its CPU time read it too.
    scale: u32,
    /// The first index it's a member of (NIL: none); the rest are in `more`.
    sig0: u32,
    flags: u32,
}

impl Peer {
    #[inline(always)]
    fn epoch(&self) -> u32 {
        self.stamp as u32
    }
}

const PEER: Peer = Peer { view: 0, inflight: 0, stamp: (NO_FAST as u64) << 32, heard: 0, scale: SCALE, sig0: NIL, flags: 0 };

/// The runner whose room last rose and that hasn't moved in its buckets for it yet: its view is
/// above its bucket by a move the next pick may undo (`NIL`: none). A run that ends and a pick
/// that goes back to the runner it ended on are the commonest pair of steps (W05-R23's least
/// loaded is then that runner), and when the pick is the only thing to read the buckets between
/// them, the move and its opposite are both left undone: the buckets are written when anything
/// else is about to read them ([`Owner::flush`]).
#[derive(Debug, Clone, Copy)]
struct Pend {
    r: u32,
    /// The bucket it's in.
    from: u32,
    /// The bucket its view says.
    to: u32,
    /// Its view when it was put in the bucket it's in: a pick that brings its view back to this
    /// leaves it there, with no key to work out.
    was: u32,
    /// The kind of work whose good place it is, as the last win said there ([`Owner::won`]; it
    /// may be others' too, which their own records say): a run of that kind goes back to it when
    /// it only ties the most free, read here with no record of the kind's to load. [`NO_KIND`]:
    /// none.
    kind: u32,
}

/// In [`Pend::kind`] and [`Rise::kind`]: no kind. Not [`KindId::NONE`], which an ask that names
/// no kind carries: the two never match.
const NO_KIND: u32 = NIL - 1;

const NO_PEND: Pend = Pend { r: NIL, from: 0, to: 0, was: 0, kind: NO_KIND };

/// What an owner keeps of each kind of work (docs/lb.md "Good places"): two runners, and what
/// its last ends left to settle.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
struct Kind {
    /// The runner its work last went well on, by its shell's judgment ([`Owner::won`]), unless
    /// that runner has let it down since (NIL: none).
    good: u32,
    /// [`SETTLED`], [`DOUBT`] or [`RED`]. Beside `good`, so a win writes the two at once.
    state: u32,
    /// The runner that last let its work down ([`Owner::failed`]), or that it failed on with no
    /// one able to say whose fault it was ([`Owner::unsure`]), unless it has gone well there
    /// since (NIL: none): passed over when the turn comes to it and another is as free.
    shun: u32,
}

/// A kind's state: nothing to settle.
const SETTLED: u32 = 0;
/// A kind's state: its last run failed on `shun` and no one can say whose fault it was. Its next
/// run goes elsewhere, and what becomes of that one settles it ([`Owner::unsure`]).
const DOUBT: u32 = 1;
/// A kind's state: its work fails wherever it runs (it failed on two runners running), so a
/// failure no one can explain is its own, and is held against no runner until it goes well.
const RED: u32 = 2;

const NO_PLACES: Kind = Kind { good: NIL, state: SETTLED, shun: NIL };

#[cfg(test)]
thread_local! {
    /// Tests alone: every move is made as it comes (none is put off past a win or a pick), a
    /// tied pick's two one after the other as before [`Owner::ask_turn`], so the two ways can be
    /// held against each other.
    static TWO_MOVES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Tests alone: how many tied picks swapped, how many went back to the runner put off as
    /// its bucket's turn came to it, and how many went back to it as its kind's good place.
    static TURNS: std::cell::Cell<(u64, u64, u64)> = const { std::cell::Cell::new((0, 0, 0)) };
}

/// Runs `f` with every move made as it comes, a tied pick's two one after the other (tests
/// alone).
#[cfg(test)]
pub(super) fn with_two_moves<T>(f: impl FnOnce() -> T) -> T {
    TWO_MOVES.with(|c| c.set(true));
    let v = f();
    TWO_MOVES.with(|c| c.set(false));
    v
}

/// How many tied picks swapped, how many went back to the runner put off as its bucket's turn
/// came to it, and how many went back to it as its kind's good place, on this thread (tests
/// alone).
#[cfg(test)]
pub(super) fn turns() -> (u64, u64, u64) {
    TURNS.with(std::cell::Cell::get)
}

/// A batch's rise. W05-R26: `turn` records its arrival order before sorting, so an in-place
/// unstable sort preserves equal-key turns without a stable sort's temporary allocation.
/// Recomputed from the live list for each overlay; no lifetime or capacity policy is needed.
#[derive(Debug, Clone, Copy)]
struct Rise {
    r: u32,
    from: u32,
    turn: u32,
    /// The kind of work that last went well there in this batch ([`Owner::won`]; [`NO_KIND`]:
    /// none): a batch's runs of that kind go back to it among its equals.
    kind: u32,
}

/// In [`Pend::r`]: this owner shares its fleet with others and spreads its picks (no move is
/// ever put off then). `NIL - 1`, so the fast paths' test for a runner pending is the one
/// they make anyway (no runner has this number).
const WIDE: u32 = NIL - 1;

/// In [`Pend::r`]: a batch's rises are put off in [`Owner::put_off`] (several runners, so no one
/// of them is "the" move put off). Below `WIDE`, for the same test.
const MANY: u32 = NIL - 2;

/// What the owner keeps of each runner that only a need of memory, disk or GPUs reads.
#[derive(Debug, Clone, Copy, Default)]
struct Cold {
    budget: Amounts,
    /// Memory, disk and GPUs free by its last word (when they weren't all free).
    word_rest: [u64; 3],
    inflight_rest: [u64; 3],
    /// Its per-core speed as its word last said it (0: not measured).
    speed: u32,
    /// Per-core slowness under contention as its word last said it: narrow asks' order.
    slowness: u32,
    /// Its disk's and its own network's rates as its word last said them (0: not measured).
    disk: u64,
    net: u64,
    /// Its measure count as its word last said it ([`Word::measured`]): its stamp's tag.
    measured: u32,
    /// This owner's link to it, as the shell measures its own transfers ([`Owner::set_link`]):
    /// kept when it leaves and joins again.
    link: Link,
    /// Its multipliers for its rates ([`terms::Rates`]).
    rates: terms::Rates,
}

/// W05-R23: six u32 words per owner slot, including its complete generation. Before
/// admission, `body` holds CPU and signature; once STARTED it holds the runner's handle.
/// CPU/signature are never read after admission, and the handle is never read before it.
/// Wider CPU demands remain in Slow until admission, as before. No demand or generation
/// bits are discarded; the state selects which pair of u32 values the word represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
struct Run {
    body: u64,
    generation: u32,
    runner: u32,
    state: u32,
    slow: u32,
}

/// A place a run waits at: the runner, its handle in that runner's line once the runner has said
/// it (`Handle::NONE` until then), and the runner's epoch its Wait went under (a Wait the runner
/// fenced was sent under another, so its decline isn't about a place made since).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Place {
    runner: u32,
    at: Handle,
    epoch: u32,
}

const NO_PLACE: Place = Place { runner: NIL, at: Handle::NONE, epoch: 0 };

mod orders;
mod runs;
use runs::Runs;
pub(crate) mod terms;
pub use orders::Link;
pub use terms::{Terms, Warm};

/// What a run needs of memory, disk and GPUs, and where it waits.
#[derive(Debug, Clone, Copy)]
struct Slow {
    /// Full-width original CPU request; no narrowing on waiting or repeated placement.
    cpu: u64,
    rest: [u64; 3],
    places: [Place; PLACES],
    /// Its neighbours in its signature's waiting runs (run slots), while it is in them.
    prev: u32,
    next: u32,
    listed: bool,
}

/// One signature: its index, and its runs waiting for room, oldest first.
#[derive(Debug, Clone)]
struct Sig {
    ix: Index,
    /// Its orders by measured rates (docs/lb.md "Orders"), once the owner keeps them: by
    /// [`orders::NARROW`], `DISK`, `LINK`, `NET`.
    orders: Vec<Order>,
    wait_head: u32,
    wait_tail: u32,
    waiting: u32,
}

/// What an owner tells the askers of its runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Told {
    /// It started on that runner, by that runner's word.
    Started { run: Handle, runner: RunnerId },
    /// No member has room for it now: it waits for room at the runners its owner chose, or for
    /// a member to come back.
    Waiting { run: Handle },
    /// No member could ever take it: it needs more than any member's whole budget.
    Never { run: Handle },
    /// It ended on its runner.
    Ended { run: Handle },
    /// It is gone, and may or may not have run: its runner started again or left while it ran
    /// there, or while what it said of it was lost. Never run twice: the asker decides.
    Lost { run: Handle },
}

/// A run's state at its owner, as tests and explanations read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Its start went to `runner`, unanswered.
    Starting { runner: RunnerId },
    /// It runs on `runner` (`at` there).
    Started { runner: RunnerId, at: Handle },
    /// It waits at these runners (none: no member is reachable).
    Waiting { at: [Option<RunnerId>; PLACES] },
    /// `runner` holds its room, and the owner said Go.
    Going { runner: RunnerId },
}

/// Why an ask wasn't taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// No such signature at this owner.
    NoSig,
    /// No member could ever take it: it needs more than any member's whole budget.
    Never,
    /// The owner holds 2^32 - 1 runs already.
    Full,
}

/// An ask taken: its run's handle, and the start to send when a member has room for it now
/// (`None`: it waits, and what to send for that is in the [`Out`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Asked {
    pub run: Handle,
    pub send: Option<(RunnerId, ToRunner)>,
}

/// What an owner has to send and to tell, beyond what a call returns.
#[derive(Debug, Clone, Default)]
pub struct Out {
    pub to: Vec<(RunnerId, ToRunner)>,
    pub told: Vec<Told>,
}

impl Out {
    pub fn clear(&mut self) {
        self.to.clear();
        self.told.clear();
    }
}

/// What happened off the fast path, counted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    /// Members a pick passed over: one short of what's asked, or in a bucket whose key didn't
    /// promise the CPU asked.
    pub walked: u64,
    /// Starts and waits runners declined.
    pub declined: u64,
    /// Runs sent to wait.
    pub waited: u64,
    /// Words ignored: from an epoch older than the one known, or about no run of this owner's.
    pub stale: u64,
    /// Members `ask_with`'s threshold read from its orders before it stopped (docs/lb.md
    /// "Per-ask terms"), fitting or not (those that didn't fit are in `walked` too).
    pub read: u64,
}

/// The owner: its runners, signatures and runs.
#[derive(Debug, Clone)]
pub struct Owner {
    id: OwnerId,
    peers: Vec<Peer>,
    cold: Vec<Cold>,
    /// Each runner's indexes past its first.
    more: Vec<Vec<u32>>,
    sigs: Vec<Sig>,
    runs: Runs,
    slow: Slab<Slow>,
    /// How many buckets each index has: the most core-equivalents any runner's whole budget has
    /// at its multiplier, plus one, at most [`BUCKETS`] ([`buckets_for`]).
    buckets: u32,
    /// The highest bucket: `buckets - 1` (kept: every key on the fast paths reads it).
    last: u32,
    /// Runs waiting, over every signature.
    waiting: u32,
    /// A batch's members and the buckets they were taken from, kept to reuse.
    batch: Vec<(u32, u32)>,
    /// The runner whose room rose and whose bucket hasn't moved for it yet.
    pend: Pend,
    /// Each kind of work's good place and the place it passes over ([`Kind`]), by [`KindId`].
    kinds: Vec<Kind>,
    /// A batch's runners whose rises are put off and the buckets they're in (`MANY` in `pend`).
    put_off: Vec<Rise>,
    /// Candidates a pick chooses among when other owners decide over this fleet: 1 is the exact
    /// best (one owner), the rest the expected herd (docs/lb.md "Several owners").
    width: u32,
    /// The generator a wide pick draws from: passed in by [`Owner::set_spread`], advanced one
    /// step a wide pick (SplitMix64: Steele, Lea, Flood, OOPSLA 2014).
    rng: u64,
    /// Some runner's key multiplier isn't the reference's (it measured a per-core speed or
    /// slowness that differs from it): bucket lower bounds don't promise CPUs, and a narrow ask's
    /// order is the narrow one, not the index's (docs/lb.md "Rank").
    ordered: bool,
    /// Which rate orders have actually been requested (one bit per order kind).
    orders_kept: u8,
    /// The runners whose places in the disk, link and network orders are put off ([`DIRTY`]).
    dirty: Vec<u32>,
    /// The candidates an [`Owner::ask_with`] has seen, kept to reuse (a shared owner draws
    /// among them).
    seen: Vec<terms::Seen>,
    pub counts: Counts,
    /// Room tokens' owner side ([`super::tokens`]): waiting places drawn, tokens given back.
    draws: Draws,
    /// Learned wait weights ([`super::weights`]): off until set.
    weights: Weights,
    /// A signature's members with their CPUs, kept to reuse: what a wait's draw and Algorithm 1's
    /// step read.
    eligible: Vec<(u32, u64)>,
    /// [`Owner::ask_batch`] decides by the integer auction ([`super::auction`]), not one at a
    /// time: off until set.
    auction: bool,
    /// What the runners that measured each byte rate take per byte ([`terms::Priors`]): what a runner
    /// not yet measured is expected to take.
    prior: terms::Priors,
}

/// Room tokens at the owner: whether its waiting places are drawn from the signature and the
/// tokens it can't use given back, and the generator the draws take.
#[derive(Debug, Clone, Copy, Default)]
struct Draws {
    on: bool,
    rng: u64,
}

/// The bucket of a view: 0 when it has no whole CPU free, else its core-equivalents under
/// contention (`view * scale >> 40`, whole CPUs at the reference), at least 1 and at most
/// `last`. So a key not 0 is exactly a whole core free, at any multiplier: the orders keep the
/// members whose key isn't 0, and a move within one bucket moves no order.
#[inline(always)]
fn key(view: u32, scale: u32, last: u32) -> u32 {
    let k = ((u64::from(view) * u64::from(scale)) >> 40) as u32;
    if view < CPU as u32 { 0 } else { k.max(1).min(last) }
}

/// A runner's key multiplier: [`SCALE`] times its per-core speed over its per-core slowness under
/// contention (each 1/[`SPEED_ONE`]; 0, not measured, is the reference), so its key is its
/// core-equivalents under contention. Past what a u32 holds (3.9 times the reference) it is
/// that; at least 1, so a CPU time divides by it.
#[inline]
pub(crate) fn scale_of(speed: u32, slowness: u32) -> u32 {
    let s = if speed == 0 { SPEED_ONE } else { speed };
    let w = if slowness == 0 { SPEED_ONE } else { slowness };
    u32::try_from(u64::from(SCALE) * u64::from(s) / u64::from(w)).unwrap_or(u32::MAX).max(1)
}

/// The buckets a runner whose whole budget has `cpu` thousandths needs at multiplier `scale`:
/// its key with all of it free, plus one, at most [`BUCKETS`].
#[inline]
fn buckets_for(cpu: u64, scale: u32) -> u32 {
    let k = ((u64::from(narrow(cpu)) * u64::from(scale)) >> 40).saturating_add(1);
    let whole = (cpu / CPU).saturating_add(1);
    u32::try_from(k.max(whole)).unwrap_or(BUCKETS).min(BUCKETS)
}

/// Marks runner `r` (its `flags`) as having its places in the disk, link and network orders put
/// off, in the owner's `dirty` list once.
#[inline]
fn mark(flags: &mut u32, dirty: &mut Vec<u32>, r: u32) {
    if *flags & DIRTY == 0 {
        *flags |= DIRTY;
        dirty.push(r);
    }
}

impl Owner {
    pub fn new(id: OwnerId) -> Owner {
        Owner { id, peers: Vec::new(), cold: Vec::new(), more: Vec::new(), sigs: Vec::new(), runs: Runs::new(), slow: Slab::new(), buckets: 1, last: 0, waiting: 0, batch: Vec::new(), pend: NO_PEND, kinds: Vec::new(), put_off: Vec::new(), width: 1, rng: 0, ordered: false, orders_kept: 0, dirty: Vec::new(), seen: Vec::new(), counts: Counts::default(), draws: Draws::default(), weights: Weights::default(), eligible: Vec::new(), auction: false, prior: terms::Priors::default() }
    }

    /// Grows every index to `want` buckets when that is more than they have.
    fn grow_buckets(&mut self, want: u32) {
        if want <= self.buckets {
            return;
        }
        self.buckets = want;
        self.last = want.saturating_sub(1);
        let (buckets, runners) = (self.buckets, u32::try_from(self.peers.len()).unwrap_or(NIL));
        for s in &mut self.sigs {
            s.ix.grow(buckets, runners);
        }
    }

    pub fn id(&self) -> OwnerId {
        self.id
    }

    /// Room for `runs` runs before its tables grow (none grows on a decision after that).
    pub fn reserve(&mut self, runs: usize) {
        self.runs = Runs::with_capacity(runs);
    }

    #[inline(always)]
    fn last(&self) -> u32 {
        self.last
    }

    /// Works out what a word's stamp must say to take the fast paths: from its flags and epoch
    /// and, in the [`Cold`] record, its measure count. Call it when any of them change.
    fn restamp(&mut self, r: u32) {
        let measured = self.cold.get(r as usize).map_or(0, |c| c.measured);
        if let Some(p) = self.peers.get_mut(r as usize) {
            let tag = if p.flags & (KNOWN | UP | WHOLE) == KNOWN | UP | WHOLE && measured < NO_FAST { measured } else { NO_FAST };
            p.stamp = u64::from(p.epoch()) | u64::from(tag) << 32;
        }
    }

    /// Takes runner `r` into its fleet with its whole budget and its first word. A runner it knew
    /// already leaves first (its runs there are lost).
    pub fn join(&mut self, r: RunnerId, budget: Amounts, word: Word, out: &mut Out) {
        self.flush();
        let i = r.0 as usize;
        if self.peers.get(i).is_some_and(|p| p.flags & KNOWN != 0) {
            self.leave(r, out);
        }
        if self.peers.len() <= i {
            self.peers.resize(i + 1, PEER);
            self.cold.resize(i + 1, Cold::default());
            self.more.resize(i + 1, Vec::new());
        }
        let runners = u32::try_from(self.peers.len()).unwrap_or(NIL);
        for s in &mut self.sigs {
            s.ix.grow(self.buckets, runners);
        }
        let scale = scale_of(word.speed, word.slowness);
        self.grow_buckets(buckets_for(budget[0], scale));
        if let Some(p) = self.peers.get_mut(i) {
            // A runner still in the dirty list (it left before it was applied) stays marked, so
            // it is never in it twice.
            let dirty = p.flags & DIRTY;
            *p = Peer { view: narrow(word.cpu), inflight: 0, stamp: u64::from(word.epoch), heard: 0, scale, sig0: NIL, flags: KNOWN | UP | dirty | if word.whole { WHOLE } else { 0 } };
        }
        if let Some(c) = self.cold.get_mut(i) {
            *c = Cold { budget, word_rest: word.rest, inflight_rest: [0; 3], speed: word.speed, slowness: word.slowness, disk: word.disk, net: word.net, measured: word.measured, link: c.link, rates: c.rates };
        }
        self.restamp(r.0);
        if word.measured != 0 {
            self.measures_heard(r.0);
        } else {
            self.rerate(r.0);
        }
    }

    /// A new signature, with no members yet. Its cursors start at this owner's place in the fleet.
    pub fn sig(&mut self) -> SigId {
        let id = u32::try_from(self.sigs.len()).unwrap_or(NIL);
        #[allow(unused_mut)]
        let mut start = self.id.0.wrapping_mul(SPREAD).wrapping_add(id.wrapping_mul(SPREAD.rotate_left(16)));
        #[cfg(test)]
        if super::planted(super::Mutant::NoSpread) {
            start = 0;
        }
        let mut ix = Index::new(start);
        ix.grow(self.buckets, u32::try_from(self.peers.len()).unwrap_or(NIL));
        let orders = orders::orders(self.orders_kept);
        self.sigs.push(Sig { ix, orders, wait_head: NIL, wait_tail: NIL, waiting: 0 });
        SigId(id)
    }

    /// Runner `r` meets signature `sig`'s constraints: a member from now on. Runs waiting for it
    /// are tried on it.
    pub fn add(&mut self, sig: SigId, r: RunnerId, out: &mut Out) {
        self.flush();
        let ri = r.0;
        let Some(p) = self.peers.get(ri as usize).copied().filter(|p| p.flags & KNOWN != 0) else { return };
        let budget = self.cold.get(ri as usize).map_or([0; 4], |c| c.budget);
        let last = self.last();
        let Some(s) = self.sigs.get_mut(sig.0 as usize) else { return };
        if !s.ix.join(ri, &budget) {
            return;
        }
        if p.flags & UP != 0 {
            s.ix.push(ri, key(p.view, p.scale, last));
        }
        if p.sig0 == NIL {
            if let Some(p) = self.peers.get_mut(ri as usize) {
                p.sig0 = sig.0;
            }
        } else {
            if let Some(m) = self.more.get_mut(ri as usize) {
                m.push(sig.0);
            }
            if let Some(p) = self.peers.get_mut(ri as usize) {
                p.flags |= MORE;
            }
        }
        if self.orders_kept != 0 {
            self.sync_orders(ri);
        }
        if self.waiting != 0 {
            self.retry(sig.0, out);
            self.unpark(ri, out);
        }
    }

    /// Runner `r` no longer meets signature `sig`'s constraints.
    pub fn remove(&mut self, sig: SigId, r: RunnerId) {
        self.flush();
        let ri = r.0;
        let Some(p) = self.peers.get(ri as usize).copied() else { return };
        let budget = self.cold.get(ri as usize).map_or([0; 4], |c| c.budget);
        let last = self.last();
        let Some(s) = self.sigs.get_mut(sig.0 as usize) else { return };
        if !s.ix.contains(ri) {
            return;
        }
        if p.flags & UP != 0 {
            s.ix.unlink(ri, key(p.view, p.scale, last));
        }
        for o in &mut s.orders {
            o.set(ri, NIL);
        }
        s.ix.part(ri, &budget);
        let more = self.more.get_mut(ri as usize);
        if p.sig0 == sig.0 {
            // Its next index becomes its first.
            let next = more.and_then(|m| (!m.is_empty()).then(|| m.remove(0)));
            if let Some(p) = self.peers.get_mut(ri as usize) {
                p.sig0 = next.unwrap_or(NIL);
            }
        } else if let Some(m) = more {
            m.retain(|s| *s != sig.0);
        }
        let more_left = self.more.get(ri as usize).is_some_and(|m| !m.is_empty());
        if let Some(p) = self.peers.get_mut(ri as usize) {
            if more_left {
                p.flags |= MORE;
            } else {
                p.flags &= !MORE;
            }
        }
    }

    /// Runner `r` is gone: out of every index, its runs lost, and the runs waiting there placed
    /// again.
    pub fn leave(&mut self, r: RunnerId, out: &mut Out) {
        self.flush();
        let ri = r.0;
        let Some(p) = self.peers.get(ri as usize).copied().filter(|p| p.flags & KNOWN != 0) else { return };
        for s in self.sigs_of(ri, &p) {
            self.remove(SigId(s), r);
        }
        if let Some(p) = self.peers.get_mut(ri as usize) {
            *p = Peer { flags: p.flags & DIRTY, ..PEER };
        }
        let mut again = Vec::new();
        for h in self.runs.handles() {
            let Some(x) = self.runs.get(h).copied() else { continue };
            match x.state & STATE {
                STARTED if x.runner == ri => {
                    self.free_run(h);
                    out.told.push(Told::Lost { run: h });
                }
                STARTING | GOING if x.runner == ri => {
                    self.park(h);
                    again.push(h);
                }
                WAITING if self.drop_place(x.slow, ri) == Some(0) => again.push(h),
                _ => {}
            }
        }
        for h in again {
            self.place(h, out);
        }
    }

    /// The indexes runner `r` is a member of.
    fn sigs_of(&self, r: u32, p: &Peer) -> Vec<u32> {
        std::iter::once(p.sig0).chain(self.more.get(r as usize).cloned().unwrap_or_default()).filter(|s| *s != NIL).collect()
    }

    /// Decides where a run needing `need` of signature `sig`'s members goes: the start to send
    /// when one has room for it now, else it waits (what to send for that is in `out`). Refused
    /// when no member could ever take it.
    #[inline(always)]
    pub fn ask(&mut self, sig: SigId, need: Amounts, out: &mut Out) -> Result<Asked, Refused> {
        if !multi(&need)
            && let Ok(cpu) = u32::try_from(need[0])
            && let Some((r, run, epoch)) = self.ask_fast(sig, cpu)
        {
            return Ok(Asked { run, send: Some((RunnerId(r), ToRunner::Start(Start { owner: self.id, run, epoch, need }))) });
        }
        self.ask_general(sig, NIL, need, out)
    }

    /// [`Owner::ask`] for a run of kind `kind` (docs/lb.md "Good places"): between members the
    /// rank can't tell apart it goes back to where that kind's work last went well
    /// ([`Owner::won`]), and passes over the runner that last let it down ([`Owner::failed`])
    /// when another is as free. The rank decides first, and a kind with neither is decided as an
    /// ask that names none.
    #[inline(always)]
    pub fn ask_kind(&mut self, sig: SigId, kind: KindId, need: Amounts, out: &mut Out) -> Result<Asked, Refused> {
        if !multi(&need)
            && let Ok(cpu) = u32::try_from(need[0])
            && let Some((r, run, epoch)) = self.ask_fast_of(sig, kind, cpu)
        {
            return Ok(Asked { run, send: Some((RunnerId(r), ToRunner::Start(Start { owner: self.id, run, epoch, need }))) });
        }
        self.ask_general(sig, kind.0, need, out)
    }

    /// An ask of CPU alone on the fast path: the top bucket's next in turn has the room, in that
    /// one index. It is in that bucket by the index's invariant, so its move starts there. The
    /// runner, the run's handle and the epoch to send under; `None`: nothing done,
    /// [`Owner::ask`]'s general path decides.
    #[inline(always)]
    pub fn ask_fast(&mut self, sig: SigId, cpu: u32) -> Option<(u32, Handle, u32)> {
        if let Some(picked) = self.ask_alone(sig, cpu) {
            return Some(picked);
        }
        self.ask_rest(sig, cpu)
    }

    /// [`Owner::ask_fast`] for a run of kind `kind` ([`Owner::ask_kind`]). The entries that name
    /// a kind are compiled apart from those that name none, which carry none of a kind's checks:
    /// an ask that names no kind is decided in what it took before there were kinds.
    #[inline(always)]
    pub fn ask_fast_of(&mut self, sig: SigId, kind: KindId, cpu: u32) -> Option<(u32, Handle, u32)> {
        if let Some(picked) = self.ask_alone_of(sig, kind, cpu) {
            return Some(picked);
        }
        self.ask_rest_of(sig, kind, cpu)
    }

    /// The first half of [`Owner::ask_fast`], by itself: the pick that goes back to the runner a
    /// run just ended on, when it alone is the most free, or when it only ties the most free and
    /// is the good place of the kind asked (that kind's work just went well there:
    /// [`Owner::won`]). The assignment that is best by rank and by what the node holds for the
    /// work is then also the one that takes the least to decide: nothing looked up, nothing
    /// moved. It calls nothing on its way, so a caller that makes [`Owner::ask_rest`] its last act
    /// when this has no pick keeps no frame for the commonest step (W05-R26). `None`: nothing
    /// done.
    #[inline(always)]
    pub fn ask_alone(&mut self, sig: SigId, cpu: u32) -> Option<(u32, Handle, u32)> {
        self.alone::<false>(sig, NIL, cpu)
    }

    /// [`Owner::ask_alone`] for a run of kind `kind` ([`Owner::ask_fast_of`]).
    #[inline(always)]
    pub fn ask_alone_of(&mut self, sig: SigId, kind: KindId, cpu: u32) -> Option<(u32, Handle, u32)> {
        self.alone::<true>(sig, kind.0, cpu)
    }

    /// [`Owner::ask_alone`]; `K`: the ask names a kind.
    #[inline(always)]
    fn alone<const K: bool>(&mut self, sig: SigId, kind: u32, cpu: u32) -> Option<(u32, Handle, u32)> {
        #[cfg(test)]
        if super::any_planted() {
            return None;
        }
        let si = sig.0;
        let Pend { r: pr, from, to: kp, was, kind: its } = self.pend;
        if pr >= MANY {
            return None;
        }
        let s = self.sigs.get_mut(si as usize)?;
        let p = self.peers.get_mut(pr as usize)?;
        // What holds a member from its bucket up: nothing (it alone is the most free), or that
        // bucket alone (it ties the most free), which only its own kind's run is taken from.
        let above = s.ix.upward(kp);
        if p.view < cpu || above > u64::from(K && kind == its) || (p.sig0 != si && !s.ix.contains(pr)) {
            return None;
        }
        // The pick goes back to it, and it needn't have moved.
        let run = self.runs.insert(Run::new(u64::from(cpu), si, pr, STARTING, NIL))?;
        if above == 0 {
            // The only one there: the bucket's turn goes on past it, as its two moves leave it.
            s.ix.took(kp, pr);
        } else {
            // Its kind's good place among its equals: their turn doesn't move.
            #[cfg(test)]
            TURNS.with(|c| c.set((c.get().0, c.get().1, c.get().2 + 1)));
        }
        p.view -= cpu;
        p.inflight = p.inflight.saturating_add(cpu);
        let epoch = p.epoch();
        self.pend.r = NIL;
        // The run takes what the last one gave back, the commonest by far: its view is what it
        // was in the bucket it's in, and no key is worked out for it.
        if p.view != was {
            let to = key(p.view, p.scale, self.last);
            if to != from {
                self.resettle(pr, from, to);
            }
        }
        Some((pr, run, epoch))
    }

    /// The second half of [`Owner::ask_fast`]: every fast pick [`Owner::ask_alone`] doesn't
    /// decide. `None`: nothing done, [`Owner::ask`]'s general path decides.
    #[inline(always)]
    pub fn ask_rest(&mut self, sig: SigId, cpu: u32) -> Option<(u32, Handle, u32)> {
        #[cfg(test)]
        if super::any_planted() {
            return None;
        }
        self.ask_other::<false>(sig.0, NIL, cpu)
    }

    /// [`Owner::ask_rest`] for a run of kind `kind` ([`Owner::ask_fast_of`]).
    #[inline(always)]
    pub fn ask_rest_of(&mut self, sig: SigId, kind: KindId, cpu: u32) -> Option<(u32, Handle, u32)> {
        #[cfg(test)]
        if super::any_planted() {
            return None;
        }
        self.ask_other::<true>(sig.0, kind.0, cpu)
    }

    /// Kind `kind`'s places, when the ask names a kind (`K`); none when it names none, read
    /// from no record.
    #[inline(always)]
    fn places<const K: bool>(&self, kind: u32) -> Kind {
        if K { self.kinds.get(kind as usize).copied().unwrap_or(NO_PLACES) } else { NO_PLACES }
    }

    /// Every pick the put-off move didn't decide, the fast entry's one call off its path (so its
    /// path holds only what it uses): an owner that spreads draws among the top buckets; the
    /// exact best is the top bucket's next in turn.
    #[inline(never)]
    fn ask_other<const K: bool>(&mut self, si: u32, kind: u32, cpu: u32) -> Option<(u32, Handle, u32)> {
        if self.pend.r == WIDE {
            if self.ordered {
                return self.ask_narrow::<K>(si, kind, cpu);
            }
            return self.ask_wide(si, cpu);
        }
        if self.pend.r < MANY {
            // A runner's rise is put off and it isn't alone as the most free: out of this
            // dispatcher, so the picks that have none put off, and a measured or shared fleet's,
            // pay for no frame of its.
            return self.ask_tied::<K>(si, kind, cpu);
        }
        self.flush();
        self.ask_top::<K>(si, kind, cpu)
    }

    /// The pick with a runner's rise put off that [`Owner::ask_fast`] didn't take: tied at the
    /// top ([`Owner::ask_turn`]), or else its move made and the top bucket's next in turn taken.
    #[inline(never)]
    fn ask_tied<const K: bool>(&mut self, si: u32, kind: u32, cpu: u32) -> Option<(u32, Handle, u32)> {
        if let Some(picked) = self.ask_turn::<K>(si, kind, cpu) {
            return Some(picked);
        }
        self.flush();
        self.ask_top::<K>(si, kind, cpu)
    }

    /// The pick when the runner whose rise is put off only ties the most free (its view says the
    /// top bucket, which holds others): what [`Owner::ask_top`] picks of that bucket with it
    /// counted in. That is the good place of the kind asked when it is there with the room (the
    /// runner put off, or another), and no turn moves; else the bucket's next in turn (W05-R04's
    /// turns; W05-R23's most free). When the pick is the runner put off, it goes back to it and
    /// nothing moves, as when it is alone at the top ([`Owner::ask_fast`]). When it is another,
    /// which the run leaves where the first was, the two change places in one write
    /// ([`Index::swap`]): what moving the first up ([`Owner::flush`]) and then taking the other
    /// down leave, without each bucket's count going down and up again. The commonest pick on a
    /// fleet with room to spare, where a run that ends leaves its runner one of many as free.
    /// `None`: nothing done, and the two moves are made one after the other (a run of another
    /// size, a runner in several indexes, orders kept, a top bucket above it, the next in turn
    /// the runner that last let the kind down).
    #[inline(always)]
    fn ask_turn<const K: bool>(&mut self, si: u32, kind: u32, cpu: u32) -> Option<(u32, Handle, u32)> {
        #[cfg(test)]
        if TWO_MOVES.with(std::cell::Cell::get) {
            return None;
        }
        let Pend { r: pr, from, to: kp, .. } = self.pend;
        if pr >= MANY || self.orders_kept != 0 {
            return None;
        }
        let last = self.last();
        let Kind { good, shun, .. } = self.places::<K>(kind);
        let s = self.sigs.get_mut(si as usize)?;
        if from >= kp || s.ix.top() != Some(kp) {
            return None;
        }
        let pp = self.peers.get(pr as usize)?;
        if pp.sig0 != si || pp.flags & MORE != 0 {
            return None;
        }
        let at_good = K && good != NIL && (good == pr || s.ix.holds(kp, good)) && self.peers.get(good as usize).is_some_and(|p| p.view >= cpu);
        let r = if at_good {
            good
        } else {
            // The bucket's own next in turn, unless the runner put off comes before it.
            let w = s.ix.next_in(kp);
            let r = if s.ix.before(kp, pr, w) { pr } else { w };
            if K && r == shun {
                return None;
            }
            r
        };
        let p = self.peers.get_mut(r as usize)?;
        if p.view < cpu || p.flags & MORE != 0 {
            return None;
        }
        let to = key(p.view - cpu, p.scale, last);
        if r != pr && to != from {
            return None;
        }
        let run = self.runs.insert(Run::new(u64::from(cpu), si, r, STARTING, NIL))?;
        if !at_good {
            s.ix.took(kp, r);
        }
        p.view -= cpu;
        p.inflight = p.inflight.saturating_add(cpu);
        let epoch = p.epoch();
        self.pend.r = NIL;
        if r != pr {
            s.ix.swap(pr, r, from, kp);
            #[cfg(test)]
            TURNS.with(|c| c.set((c.get().0 + 1, c.get().1, c.get().2)));
        } else {
            #[cfg(test)]
            TURNS.with(|c| c.set((c.get().0, c.get().1 + 1, c.get().2)));
            if to != from {
                self.resettle(pr, from, to);
            }
        }
        Some((r, run, epoch))
    }

    /// A plain ask on measured runners (narrow: its parallelism is its CPU need) on the fast
    /// path: the narrow order's highest class, its next in turn, or the index's next in turn at
    /// its top when that one is in the same class (as fast a core, the most free), its CPU
    /// checked at the view. Every member of the order has a whole core free (its key isn't 0), so
    /// a need of one core never misses. `None`: [`Owner::ask`]'s general path decides (a shared
    /// owner's draw, a runner in several indexes, a head short of the need).
    #[inline(never)]
    fn ask_narrow<const K: bool>(&mut self, si: u32, kind: u32, cpu: u32) -> Option<(u32, Handle, u32)> {
        if self.width > 1 {
            return None;
        }
        let last = self.last;
        let Kind { good, shun, .. } = self.places::<K>(kind);
        let s = self.sigs.get_mut(si as usize)?;
        let o = s.orders.get_mut(orders::NARROW)?;
        let c = o.top()?;
        let head = o.head(c);
        let top = s.ix.top();
        let w = top.map_or(NIL, |t| s.ix.next_in(t));
        let room = |r: u32| self.peers.get(r as usize).is_some_and(|p| p.view >= cpu);
        // The kind's good place, when its cores are as fast as the fastest with one free: no
        // turn moves for it. Else the turn, passing over the runner that last let the kind down
        // when another of the class is there.
        let at_good = K && good != NIL && o.class(good) == c && room(good);
        let from_ix = !at_good && w != head && w != NIL && !(K && w == shun) && o.class(w) == c && room(w);
        let r = if at_good {
            good
        } else if from_ix {
            w
        } else if K && head == shun {
            o.after(head)
        } else {
            head
        };
        let p = self.peers.get_mut(r as usize)?;
        if p.view < cpu || p.flags & MORE != 0 {
            return None;
        }
        let run = self.runs.insert(Run::new(u64::from(cpu), si, r, STARTING, NIL))?;
        match (at_good, from_ix, top) {
            (true, _, _) => {}
            (_, true, Some(t)) => s.ix.took(t, r),
            _ => o.took(r),
        }
        let from = key(p.view, p.scale, last);
        p.view -= cpu;
        p.inflight = p.inflight.saturating_add(cpu);
        let to = key(p.view, p.scale, last);
        let epoch = p.epoch();
        if to != from {
            s.ix.relink(r, from, to);
            if to == 0 {
                // No whole core left: out of its orders, the narrow one now, the rest when an ask
                // reads them.
                o.set(r, NIL);
                if self.orders_kept & orders::BYTES != 0 {
                    mark(&mut p.flags, &mut self.dirty, r);
                }
            }
        }
        Some((r, run, epoch))
    }

    /// Other owners decide over this fleet from views a word's delay old (Mitzenmacher, "How
    /// Useful Is Old Information?", IEEE TPDS 11(1), 2000: picking the apparent best herds; a
    /// small random choice doesn't). `others_asks_per_s` is the rate other owners decide at (its
    /// measure, passed in) and `rtt_ns` a word's delay; the expected herd is the decisions they
    /// make in that delay, and a pick then chooses uniformly among that many candidates more
    /// than the exact best, from the top buckets down. `seed` starts its generator. Rates of 0
    /// restore the exact best (and the put-off move, for the next ask).
    pub fn set_spread(&mut self, others_asks_per_s: u64, rtt_ns: u64, seed: u64) {
        self.flush();
        let herd = u128::from(others_asks_per_s).saturating_mul(u128::from(rtt_ns)) / 1_000_000_000;
        self.width = u32::try_from(herd).unwrap_or(u32::MAX).saturating_add(1);
        self.rng = seed;
        self.pend.r = if self.width > 1 || self.ordered { WIDE } else { NIL };
    }

    /// A pick spread over the top buckets (only with [`Owner::set_spread`]): one candidate of
    /// `width`, drawn uniformly, in the order the buckets and the turns within them give.
    #[inline(never)]
    fn ask_wide(&mut self, si: u32, cpu: u32) -> Option<(u32, Handle, u32)> {
        if self.ordered {
            // Measured runners: the ask's order is the general path's to choose.
            return None;
        }
        // SplitMix64, one step (Steele, Lea, Flood, OOPSLA 2014); `width` by multiplication,
        // not division (Lemire, "Fast Random Integer Generation in an Interval", TOMACS 2019,
        // less its rejection: a few parts in 2^64 of bias).
        self.rng = self.rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        let z = z ^ (z >> 31);
        let s = self.sigs.get_mut(si as usize)?;
        let w = self.width.min(s.ix.len().max(1));
        let mut u = ((u128::from(z) * u128::from(w)) >> 64) as u32;
        let mut b = s.ix.top()?;
        let (r, bucket) = loop {
            let c = s.ix.count(b);
            if u < c {
                break (s.ix.nth_in(b, u), b);
            }
            u -= c;
            let Some(x) = s.ix.below(b) else { return self.ask_top::<false>(si, NIL, cpu) };
            b = x;
        };
        let Some(p) = self.peers.get_mut(r as usize) else { return self.ask_top::<false>(si, NIL, cpu) };
        if p.view < cpu || p.flags & MORE != 0 {
            return self.ask_top::<false>(si, NIL, cpu);
        }
        let run = self.runs.insert(Run::new(u64::from(cpu), si, r, STARTING, NIL))?;
        s.ix.took(bucket, r);
        p.view -= cpu;
        p.inflight = p.inflight.saturating_add(cpu);
        let to = key(p.view, p.scale, self.last);
        s.ix.relink(r, bucket, to);
        if to == 0 && bucket != 0 && self.orders_kept & orders::BYTES != 0 {
            mark(&mut p.flags, &mut self.dirty, r);
        }
        Some((r, run, p.epoch()))
    }

    /// The pick the put-off move didn't decide: the top bucket's next in turn. Out of line: the
    /// release it follows paid for the rest, and the pick that goes back to its runner is the
    /// hot one.
    #[inline(never)]
    fn ask_top<const K: bool>(&mut self, si: u32, kind: u32, cpu: u32) -> Option<(u32, Handle, u32)> {
        let last = self.last();
        let Kind { good, shun, .. } = self.places::<K>(kind);
        let s = self.sigs.get_mut(si as usize)?;
        let top = s.ix.top()?;
        // The kind's good place when it is as free as the most free and has the room: the
        // bucket's turn doesn't move for it, unless it is the only one there. Else the next in
        // turn, passing over the runner that last let the kind down when another is there.
        let (r, turn) = if K && good != NIL && s.ix.holds(top, good) && self.peers.get(good as usize).is_some_and(|p| p.view >= cpu) {
            (good, s.ix.count(top) == 1)
        } else {
            let r = s.ix.next_in(top);
            (if K && r == shun { s.ix.after_in(top, r) } else { r }, true)
        };
        let p = self.peers.get_mut(r as usize)?;
        if p.view < cpu || p.flags & MORE != 0 {
            return None;
        }
        let run = self.runs.insert(Run::new(u64::from(cpu), si, r, STARTING, NIL))?;
        if turn {
            s.ix.took(top, r);
        }
        p.view -= cpu;
        p.inflight = p.inflight.saturating_add(cpu);
        let to = key(p.view, p.scale, last);
        s.ix.relink(r, top, to);
        let epoch = p.epoch();
        if to == 0 && top != 0 && self.orders_kept != 0 {
            // No whole core left: out of its orders.
            self.gate(r);
        }
        Some((r, run, epoch))
    }

    /// The pick that went back to the runner whose move was put off left it where it wasn't: a
    /// run of another size. Out of line.
    #[cold]
    #[inline(never)]
    fn resettle(&mut self, r: u32, from: u32, to: u32) {
        let Some(p) = self.peers.get(r as usize) else { return };
        let (sig0, more) = (p.sig0, p.flags & MORE != 0);
        self.relink_all(r, sig0, more, from, to);
    }

    /// Moves the runner whose move was put off to the bucket its view says. Everything that
    /// reads or moves buckets, other than the fast paths that know of it, comes here first.
    #[inline(never)]
    fn flush(&mut self) {
        let Pend { r, from, .. } = self.pend;
        if r >= MANY {
            if r == MANY {
                self.apply_put_off();
            }
            return;
        }
        self.pend.r = NIL;
        let last = self.last();
        let Some(p) = self.peers.get(r as usize) else { return };
        let (to, sig0, more) = (key(p.view, p.scale, last), p.sig0, p.flags & MORE != 0);
        if to != from {
            self.relink_all(r, sig0, more, from, to);
        }
    }

    /// The run of kind `kind` this owner last heard end on runner `r` was a successful
    /// assignment: its shell's judgment, made as the run ends and never while deciding (the work
    /// completed there as quickly, efficiently, completely and correctly as it could have; the
    /// kernel knows nothing of how runs end). `r` is that kind's good place from now: its next
    /// run goes back there when `r` is among the best by rank (as free as the most free; on
    /// measured runners, its cores as fast as the fastest with one free), where what the work
    /// left is warm and the node has shown it can do it. The rank decides first; work of other
    /// kinds, or of none, takes its turn as before (docs/lb.md "Good places").
    #[inline(always)]
    pub fn won(&mut self, r: RunnerId, kind: KindId) {
        #[cfg(test)]
        if super::planted(super::Mutant::NoStay) {
            return;
        }
        let Some(k) = self.kinds.get_mut(kind.0 as usize) else { return self.won_new(r, kind) };
        k.good = r.0;
        k.state = SETTLED;
        if k.shun == r.0 {
            k.shun = NIL;
        }
        #[cfg(test)]
        if TWO_MOVES.with(std::cell::Cell::get) {
            // Tests' other way: no move is put off past a win.
            return self.flush();
        }
        if self.pend.r == r.0 {
            self.pend.kind = kind.0;
        } else {
            self.won_slow(r.0, kind.0);
        }
    }

    /// [`Owner::won`] for a kind this owner hasn't heard of: a record for it, then as any.
    #[cold]
    #[inline(never)]
    fn won_new(&mut self, r: RunnerId, kind: KindId) {
        if self.know(kind.0) {
            self.won(r, kind);
        }
    }

    /// Room for the kinds numbered below `kinds`, made as the shell numbers them: none is made
    /// on an end or a decision after that (a kind it wasn't told of gets its record at its
    /// first word).
    pub fn kinds(&mut self, kinds: u32) {
        if kinds > 0 {
            self.know(kinds - 1);
        }
    }

    /// Kind `kind`'s good place now ([`Owner::won`]; `None`: none): for the shell to say why a run
    /// went where it did.
    pub fn good(&self, kind: KindId) -> Option<RunnerId> {
        self.kinds.get(kind.0 as usize).map(|k| k.good).filter(|r| *r != NIL).map(RunnerId)
    }

    /// Makes a record for kind `kind` when there is none. False: it names no kind.
    fn know(&mut self, kind: u32) -> bool {
        if kind >= NO_KIND {
            return false;
        }
        if self.kinds.len() <= kind as usize {
            self.kinds.resize(kind as usize + 1, NO_PLACES);
        }
        true
    }

    /// [`Owner::won`] on a runner whose rise isn't the one put off.
    #[cold]
    #[inline(never)]
    fn won_slow(&mut self, r: u32, kind: u32) {
        // The kind's good place is no longer the runner whose move is put off, if it was.
        if self.pend.kind == kind {
            self.pend.kind = NO_KIND;
        }
        // One of a batch's rises: the batch's picks of this kind go back to it ([`Owner::overlay`]).
        if self.pend.r == MANY
            && let Some(rise) = self.put_off.iter_mut().rev().find(|x| x.r == r)
        {
            rise.kind = kind;
        }
    }

    /// The run of kind `kind` this owner last heard end on runner `r` was not a successful
    /// assignment: its shell's judgment that `r` let the work down (lost, killed, out of room, a
    /// tool missing, far slower than it should have been, a result another node contradicts).
    /// `r` is no longer that kind's good place, and is passed over for it when the turn comes to
    /// `r` while another is as free, until the kind's work goes well there or is let down
    /// elsewhere. A run that failed for its own sake (a test that fails anywhere) is no reason to
    /// say this: the assignment was a good one.
    pub fn failed(&mut self, r: RunnerId, kind: KindId) {
        #[cfg(test)]
        if super::planted(super::Mutant::StaysOnALoser) {
            return;
        }
        if !self.know(kind.0) {
            return;
        }
        if let Some(k) = self.kinds.get_mut(kind.0 as usize) {
            k.shun = r.0;
            k.state = SETTLED;
            if k.good == r.0 {
                k.good = NIL;
            }
        }
        self.left(r.0, kind.0);
    }

    /// Runner `r` is no longer kind `kind`'s good place: not in the move put off, nor in a
    /// batch's rise.
    fn left(&mut self, r: u32, kind: u32) {
        if self.pend.r == r && self.pend.kind == kind {
            self.pend.kind = NO_KIND;
        }
        if self.pend.r == MANY
            && let Some(rise) = self.put_off.iter_mut().rev().find(|x| x.r == r && x.kind == kind)
        {
            rise.kind = NO_KIND;
        }
        #[cfg(test)]
        if TWO_MOVES.with(std::cell::Cell::get) {
            self.flush();
        }
    }

    /// The run of kind `kind` this owner last heard end on runner `r` failed, and its shell
    /// can't say whether the node or the work was at fault (no cause it knows, as
    /// [`Owner::failed`] has). The kernel settles it by comparison, with no rate or count to set:
    /// the kind's next run goes elsewhere once (`r` is passed over for it as a runner that let
    /// it down is). If it goes well there, `r` was at fault and stays passed over; if it fails
    /// there too, the work was: nothing is held against either runner, the kind stays where it
    /// now is, and its further failures are its own until a run of it goes well. So work that is
    /// failing for its own sake moves once and then keeps its place, and a node that fails a kind
    /// of work that passes elsewhere loses it at the first failure.
    pub fn unsure(&mut self, r: RunnerId, kind: KindId) {
        #[cfg(test)]
        if super::planted(super::Mutant::StaysOnALoser) {
            return;
        }
        if !self.know(kind.0) {
            return;
        }
        let Some(k) = self.kinds.get_mut(kind.0 as usize) else { return };
        match k.state {
            // The work is failing wherever it runs: this failure is its own, and it stays here.
            RED => k.good = r.0,
            // It failed on another runner just before: the work's fault, not either runner's.
            DOUBT if k.shun != r.0 => *k = Kind { good: r.0, state: RED, shun: NIL },
            // The same runner again (no other was as free): nothing new is known.
            DOUBT => {}
            // Its first failure after going well, or its first run: it goes elsewhere once.
            _ => {
                k.state = DOUBT;
                k.shun = r.0;
                if k.good == r.0 {
                    k.good = NIL;
                }
            }
        }
        if k.good == r.0 {
            // Its place is here (the work's own failure): as a win leaves it.
            if self.pend.r == r.0 {
                self.pend.kind = kind.0;
            } else {
                self.won_slow(r.0, kind.0);
            }
            #[cfg(test)]
            if TWO_MOVES.with(std::cell::Cell::get) {
                self.flush();
            }
        } else {
            self.left(r.0, kind.0);
        }
    }

    /// A word moved runner `r`'s view from key `from` to key `to`, and neither fast case held:
    /// no runner pending and the view risen, or `r` pending already.
    #[cold]
    #[inline(never)]
    fn moved_slow(&mut self, r: u32, from: u32, to: u32, was: u32) {
        let Some(p) = self.peers.get(r as usize) else { return };
        let (sig0, more, listed) = (p.sig0, p.flags & MORE != 0, p.flags & PUT_OFF != 0);
        if self.pend.r == WIDE {
            self.relink_all(r, sig0, more, from, to);
            return;
        }
        if self.pend.r == MANY {
            // A batch's put-off rises: applied now, one of them this runner's own if it's there.
            self.apply_put_off();
            if listed {
                return;
            }
        }
        if self.pend.r == r {
            let at = self.pend.from;
            if to > at {
                self.pend.to = to;
                return;
            }
            self.pend.r = NIL;
            if to != at {
                self.relink_all(r, sig0, more, at, to);
            }
        } else if to > from {
            self.flush();
            self.pend = Pend { r, from, to, was, kind: NO_KIND };
        } else {
            self.relink_all(r, sig0, more, from, to);
        }
    }

    /// Every other ask: memory, disk or GPUs, a walk, a runner in several indexes, a wait.
    #[cold]
    #[inline(never)]
    fn ask_general(&mut self, sig: SigId, kind: u32, need: Amounts, out: &mut Out) -> Result<Asked, Refused> {
        self.flush();
        let si = sig.0;
        let cpu_only = !multi(&need);
        let r = self.pick_cpu(si, kind, &need, cpu_only);
        if r == NIL {
            return self.ask_waits(si, need, out);
        }
        let slow = if Run::needs_slow(&need) { self.slow_for(&need)? } else { NIL };
        let Some(run) = self.runs.insert(Run::new(need[0], si, r, STARTING, slow)) else {
            self.free_slow(slow);
            return Err(Refused::Full);
        };
        let epoch = self.deduct(r, &need, cpu_only);
        Ok(Asked { run, send: Some((RunnerId(r), ToRunner::Start(Start { owner: self.id, run, epoch, need }))) })
    }

    #[cold]
    #[inline(never)]
    fn slow_for(&mut self, need: &Amounts) -> Result<u32, Refused> {
        Ok(self.slow.insert(Slow::of(need)).ok_or(Refused::Full)?.slot)
    }

    /// W05-R23: Hex's device-aware walk, adapted to kiln's CPU ordering. Only requests
    /// with a GPU term pay for this walk. The callback ranks compatible GPU room; measured
    /// per-core finish, then CPU room and its cursor, break ties. Admission deducts all dimensions.
    pub fn ask_ranked(&mut self, sig: SigId, need: Amounts, mut rank: impl FnMut(RunnerId, Amounts) -> Option<u64>, out: &mut Out) -> Result<Asked, Refused> {
        self.flush();
        let Some(s) = self.sigs.get(sig.0 as usize) else { return Err(Refused::NoSig) };
        let mut b = s.ix.top();
        let mut best: Option<(u64, u32, u32, u32)> = None;
        let mut walked = 0u64;
        while let Some(bucket) = b {
            for r in s.ix.bucket(bucket) {
                walked = walked.saturating_add(1);
                if !self.fits_at(r, &need) { continue; }
                let Some(view) = self.view(RunnerId(r)) else { continue };
                let cpu = self.multiplier(RunnerId(r));
                if let Some(score) = rank(RunnerId(r), view)
                    && best.is_none_or(|(old, old_cpu, _, _)| (score, cpu) > (old, old_cpu))
                {
                    best = Some((score, cpu, r, bucket));
                }
            }
            b = s.ix.below(bucket);
        }
        self.counts.walked = self.counts.walked.saturating_add(walked);
        let Some((_, _, r, bucket)) = best else { return self.ask_waits(sig.0, need, out) };
        let slow = if Run::needs_slow(&need) { self.slow_for(&need)? } else { NIL };
        let Some(run) = self.runs.insert(Run::new(need[0], sig.0, r, STARTING, slow)) else {
            self.free_slow(slow);
            return Err(Refused::Full);
        };
        if let Some(s) = self.sigs.get_mut(sig.0 as usize) { s.ix.took(bucket, r); }
        let epoch = self.deduct(r, &need, !multi(&need));
        Ok(Asked { run, send: Some((RunnerId(r), ToRunner::Start(Start { owner: self.id, run, epoch, need }))) })
    }

    /// The ask found no member with room now: it waits, or never fits.
    #[cold]
    #[inline(never)]
    fn ask_waits(&mut self, si: u32, need: Amounts, out: &mut Out) -> Result<Asked, Refused> {
        let Some(s) = self.sigs.get(si as usize) else { return Err(Refused::NoSig) };
        if !s.ix.could_fit(&need) {
            return Err(Refused::Never);
        }
        let slow = self.slow_for(&need)?;
        let Some(run) = self.runs.insert(Run::new(need[0], si, NIL, WAITING, slow)) else {
            self.free_slow(slow);
            return Err(Refused::Full);
        };
        self.wait(run, out, false);
        // A run's first wait is Algorithm 1's job (a run placed again isn't a new one).
        if self.weights.on {
            self.learn(si, &need);
        }
        Ok(Asked { run, send: None })
    }

    /// Decides `n` runs of the same need at once (a CI push's legs): the same choices as `n` asks
    /// one at a time. For whole CPUs alone, on runners whose keys are whole free CPUs, a member of
    /// bucket b has b CPUs free and goes to bucket b - c, so the index alone decides the batch, in
    /// the order one at a time would; then each member's record is updated in a pass whose steps
    /// touch different runners, so their loads overlap. Anything else: one at a time. The starts
    /// go in `starts`; runs that wait, in `waits` (what to send for them is in `out`). `kind`: the
    /// batch's kind of work ([`KindId::NONE`]: none), whose good places its runs go back to among
    /// their equals ([`Owner::ask_kind`]).
    #[allow(clippy::too_many_arguments)]
    pub fn ask_many(&mut self, sig: SigId, kind: KindId, need: Amounts, n: usize, starts: &mut Vec<(RunnerId, Start)>, waits: &mut Vec<Handle>, out: &mut Out) -> Result<(), Refused> {
        starts.reserve(n);
        let mut left = n;
        #[cfg(test)]
        let planted = super::any_planted();
        #[cfg(not(test))]
        let planted = false;
        let c = need[0] / CPU;
        // A batch of whole CPUs after a batch of ends: the rises put off go first.
        if self.pend.r == MANY && !multi(&need) && c > 0 && need[0].is_multiple_of(CPU) && !self.ordered && self.buckets < BUCKETS && !planted {
            self.overlay(sig.0, kind.0, need, &mut left, starts)?;
        }
        self.flush();
        if !multi(&need) && c > 0 && need[0].is_multiple_of(CPU) && !self.ordered && self.buckets < BUCKETS && !planted {
            let step = u32::try_from(c).unwrap_or(u32::MAX);
            let mut batch = std::mem::take(&mut self.batch);
            batch.clear();
            if let Some(s) = self.sigs.get_mut(sig.0 as usize) {
                while left > 0 {
                    let Some(top) = s.ix.top().filter(|t| *t >= step) else { break };
                    let r = s.ix.next_in(top);
                    s.ix.took(top, r);
                    s.ix.relink(r, top, top - step);
                    batch.push((r, top));
                    left -= 1;
                }
            }
            let cpu = narrow(need[0]);
            for &(r, b) in &batch {
                let Some(run) = self.runs.insert(Run::new(need[0], sig.0, r, STARTING, NIL)) else { return Err(Refused::Full) };
                let Some(p) = self.peers.get_mut(r as usize) else { continue };
                p.view = p.view.saturating_sub(cpu);
                p.inflight = p.inflight.saturating_add(cpu);
                let (epoch, more) = (p.epoch(), p.flags & MORE != 0);
                if b == step && self.orders_kept & orders::BYTES != 0 {
                    // No whole core left: its orders follow when an ask reads them.
                    mark(&mut p.flags, &mut self.dirty, r);
                }
                if more {
                    self.relink_others(r, sig.0, b, b - step);
                }
                starts.push((RunnerId(r), Start { owner: self.id, run, epoch, need }));
            }
            self.batch = batch;
        }
        for _ in 0..left {
            let a = self.ask_kind(sig, kind, need, out)?;
            match a.send {
                Some((r, ToRunner::Start(s))) => starts.push((r, s)),
                _ => waits.push(a.run),
            }
        }
        Ok(())
    }

    /// The member a need goes to: the next in turn of the highest bucket if it fits (CPU at the
    /// view, every other dimension exactly), else a walk (NIL: none fits).
    #[inline(always)]
    fn pick(&mut self, sig: u32, kind: u32, need: &Amounts, cpu_only: bool) -> u32 {
        let Some(s) = self.sigs.get(sig as usize) else { return NIL };
        let Some(top) = s.ix.top() else { return NIL };
        #[cfg(test)]
        if super::planted(super::Mutant::MostLoaded) || super::planted(super::Mutant::Unordered) {
            return self.pick_mutant(sig, need);
        }
        let Kind { good, shun, .. } = self.kinds.get(kind as usize).copied().unwrap_or(NO_PLACES);
        let fits = |r: u32| self.peers.get(r as usize).is_some_and(|p| u64::from(p.view) >= need[0]) && (cpu_only || self.rest_fits_at(r, need));
        // The kind's good place when it is as free as the most free and fits (the bucket's turn
        // moves only when it is the one there), else the next in turn, passing over the runner
        // that last let the kind down when another is there: as [`Owner::ask_top`].
        let (r, turn) = if good != NIL && s.ix.holds(top, good) && fits(good) {
            (good, s.ix.count(top) == 1)
        } else {
            let r = s.ix.next_in(top);
            (if r == shun { s.ix.after_in(top, r) } else { r }, true)
        };
        if fits(r) {
            if turn
                && let Some(s) = self.sigs.get_mut(sig as usize)
            {
                s.ix.took(top, r);
            }
            return r;
        }
        self.walk(sig, need, top)
    }

    /// The pick's planted bugs: the most loaded member that fits, or a tie broken by a counter
    /// outside the owner.
    #[cfg(test)]
    fn pick_mutant(&mut self, sig: u32, need: &Amounts) -> u32 {
        use std::sync::atomic::{AtomicU32, Ordering};
        static TURN: AtomicU32 = AtomicU32::new(0);
        let Some(s) = self.sigs.get(sig as usize) else { return NIL };
        let mut fits: Vec<(u32, u32)> = Vec::new();
        let mut b = s.ix.top();
        while let Some(bb) = b {
            for r in s.ix.bucket(bb) {
                if self.peers.get(r as usize).is_some_and(|p| u64::from(p.view) >= need[0]) && self.rest_fits_at(r, need) {
                    fits.push((bb, r));
                }
            }
            b = s.ix.below(bb);
        }
        if super::planted(super::Mutant::MostLoaded) {
            return fits.last().map_or(NIL, |f| f.1);
        }
        let Some(&(top, _)) = fits.first() else { return NIL };
        let ties: Vec<u32> = fits.iter().filter(|f| f.0 == top).map(|f| f.1).collect();
        let turn = TURN.fetch_add(1, Ordering::Relaxed) as usize;
        ties.get(turn % ties.len().max(1)).copied().unwrap_or(NIL)
    }

    /// The pick's walk: bucket by bucket from `top` down to the lowest that could hold a fit (the
    /// one whose range holds the need: an exact fit there counts), member by member in turn, each
    /// checked exactly.
    #[cold]
    #[inline(never)]
    fn walk(&mut self, sig: u32, need: &Amounts, top: u32) -> u32 {
        let floor = if self.ordered { u32::from(need[0] >= CPU) } else { u32::try_from(need[0] / CPU).unwrap_or(u32::MAX) };
        let mut walked = 0u64;
        let mut found = (NIL, 0u32);
        if let Some(s) = self.sigs.get(sig as usize) {
            let mut b = top;
            'buckets: while b >= floor {
                for r in s.ix.bucket(b) {
                    if self.peers.get(r as usize).is_some_and(|p| u64::from(p.view) >= need[0]) && (!multi(need) || self.rest_fits_at(r, need)) {
                        found = (r, b);
                        break 'buckets;
                    }
                    walked += 1;
                }
                match s.ix.below(b) {
                    Some(n) => b = n,
                    None => break,
                }
            }
        }
        self.counts.walked = self.counts.walked.saturating_add(walked);
        if found.0 != NIL
            && let Some(s) = self.sigs.get_mut(sig as usize)
        {
            s.ix.took(found.1, found.0);
        }
        found.0
    }

    /// Whether `need`'s memory, disk and GPUs fit runner `r` at this owner's view.
    #[inline]
    fn rest_fits_at(&self, r: u32, need: &Amounts) -> bool {
        let (Some(p), Some(c)) = (self.peers.get(r as usize), self.cold.get(r as usize)) else { return false };
        let free = if p.flags & WHOLE != 0 { rest(&c.budget) } else { c.word_rest };
        let [a, b, d] = free;
        let [ia, ib, id] = c.inflight_rest;
        rest_fits(&rest(need), &[a.saturating_sub(ia), b.saturating_sub(ib), d.saturating_sub(id)])
    }

    /// Takes what it sends runner `r` out of its view at once, and moves `r` to its new bucket.
    /// The epoch to send under.
    #[inline(always)]
    fn deduct(&mut self, r: u32, need: &Amounts, cpu_only: bool) -> u32 {
        let last = self.last();
        let Some(p) = self.peers.get_mut(r as usize) else { return 0 };
        #[cfg(test)]
        if super::planted(super::Mutant::NoDeduct) {
            return p.epoch();
        }
        let cpu = narrow(need[0]);
        let from = key(p.view, p.scale, last);
        p.view = p.view.saturating_sub(cpu);
        p.inflight = p.inflight.saturating_add(cpu);
        let (epoch, to, sig0, more) = (p.epoch(), key(p.view, p.scale, last), p.sig0, p.flags & MORE != 0);
        if !cpu_only {
            self.deduct_rest(r, need);
        }
        if from != to {
            self.relink_all(r, sig0, more, from, to);
        }
        epoch
    }

    #[cold]
    #[inline(never)]
    fn deduct_rest(&mut self, r: u32, need: &Amounts) {
        if let Some(c) = self.cold.get_mut(r as usize) {
            for (f, n) in c.inflight_rest.iter_mut().zip(rest(need)) {
                *f = f.saturating_add(n);
            }
        }
    }

    /// Moves `r` from bucket `from` to bucket `to` in every index it's in, and into or out of its
    /// orders when its key goes from or to 0.
    #[inline(always)]
    fn relink_all(&mut self, r: u32, sig0: u32, more: bool, from: u32, to: u32) {
        if let Some(s) = self.sigs.get_mut(sig0 as usize) {
            s.ix.relink(r, from, to);
        }
        if more {
            self.relink_more(r, from, to);
        }
        if self.orders_kept != 0 && (from == 0) != (to == 0) {
            self.gate(r);
        }
    }

    /// Moves `r` from `from` to `to` in every index it's in but `except` (moved already).
    #[cold]
    #[inline(never)]
    fn relink_others(&mut self, r: u32, except: u32, from: u32, to: u32) {
        let Some(p) = self.peers.get(r as usize).copied() else { return };
        for o in self.sigs_of(r, &p) {
            if o != except
                && let Some(s) = self.sigs.get_mut(o as usize)
            {
                s.ix.relink(r, from, to);
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn relink_more(&mut self, r: u32, from: u32, to: u32) {
        let list = self.more.get(r as usize).map_or(&[][..], |v| v.as_slice());
        for &o in list {
            if let Some(s) = self.sigs.get_mut(o as usize) {
                s.ix.relink(r, from, to);
            }
        }
    }

    /// Takes runner `r`'s word into its view: its room less what is in flight there; and moves
    /// it if its bucket changed (a rise tries the runs waiting for its signatures).
    #[inline(always)]
    fn apply(&mut self, r: u32, word: &Word, out: &mut Out) {
        let last = self.last();
        let Some(p) = self.peers.get_mut(r as usize) else { return };
        let from = key(p.view, p.scale, last);
        p.view = narrow(word.cpu).saturating_sub(p.inflight);
        // Memory, disk, GPUs and what it measured are read only when they aren't as they were.
        if (p.stamp >> 32) as u32 != msg::tag(word.whole, word.measured) {
            self.apply_rest(r, word);
        }
        let Some(p) = self.peers.get(r as usize) else { return };
        if p.flags & UP == 0 {
            return;
        }
        // A new multiplier may have grown the buckets.
        let to = key(p.view, p.scale, self.last);
        if from == to {
            return;
        }
        let (sig0, more) = (p.sig0, p.flags & MORE != 0);
        self.relink_all(r, sig0, more, from, to);
        if to > from && self.waiting != 0 {
            self.rise(r, out);
        }
    }

    /// The part of a word that only measured or mixed fleets change: memory, disk and GPUs not
    /// all free, a new speed, slowness or rate.
    #[cold]
    #[inline(never)]
    fn apply_rest(&mut self, r: u32, word: &Word) {
        let Some(p) = self.peers.get_mut(r as usize) else { return };
        if word.whole {
            p.flags |= WHOLE;
        } else {
            p.flags &= !WHOLE;
        }
        let Some(c) = self.cold.get_mut(r as usize) else { return };
        let rates = (c.speed, c.slowness, c.disk, c.net) != (word.speed, word.slowness, word.disk, word.net);
        #[allow(unused_mut)]
        let mut fold = (word.speed, word.slowness) != (c.speed, c.slowness);
        #[cfg(test)]
        if super::planted(super::Mutant::StaleKey) {
            fold = false;
        }
        let budget = c.budget[0];
        c.speed = word.speed;
        c.slowness = word.slowness;
        c.word_rest = word.rest;
        c.disk = word.disk;
        c.net = word.net;
        c.measured = word.measured;
        if fold {
            // Speed and slowness folded into a new multiplier: the caller moves it from its old
            // bucket to the one it gives.
            p.scale = scale_of(word.speed, word.slowness);
            let want = buckets_for(budget, p.scale);
            self.grow_buckets(want);
        }
        self.restamp(r);
        if rates {
            self.measures_heard(r);
        }
    }

    /// A word from runner `r`: false when it is to be ignored (an unknown runner, or an epoch
    /// older than the one known). A newer epoch means the runner started again, and lost every
    /// run it had.
    #[inline(always)]
    fn fresh(&mut self, r: u32, word: &Word, out: &mut Out) -> bool {
        let Some(p) = self.peers.get(r as usize) else { return self.stale() };
        if p.flags & KNOWN == 0 || word.epoch < p.epoch() {
            return self.stale();
        }
        if word.epoch > p.epoch() {
            self.restarted(r, word.epoch, out);
        }
        true
    }

    #[cold]
    #[inline(never)]
    fn stale(&mut self) -> bool {
        self.counts.stale = self.counts.stale.saturating_add(1);
        false
    }

    /// Runner `r` started again under `epoch`: what ran there is lost, and what waited there
    /// waits elsewhere. Starts and Gos sent under the old epoch come back declined.
    #[cold]
    #[inline(never)]
    fn restarted(&mut self, r: u32, epoch: u32, out: &mut Out) {
        if let Some(p) = self.peers.get_mut(r as usize) {
            p.stamp = (p.stamp & !u64::from(u32::MAX)) | u64::from(epoch);
            // Its ends are counted again from the first.
            p.heard = 0;
        }
        let mut again = Vec::new();
        for h in self.runs.handles() {
            let Some(x) = self.runs.get(h).copied() else { continue };
            // Unsure of a start or a Go there (its answer went with the link): the runner before
            // may have run it, and nothing is left to say. At most once: lost, never run again.
            let unsure = x.state & UNSURE != 0 && matches!(x.state & STATE, STARTING | GOING);
            if x.runner == r && unsure {
                if x.state & STATE == STARTING {
                    self.answered(r, x.cpu(), x.slow);
                }
                self.free_run(h);
                if x.state & CANCELLED == 0 {
                    out.told.push(Told::Lost { run: h });
                }
                continue;
            }
            match x.state & STATE {
                STARTED if x.runner == r => {
                    self.free_run(h);
                    out.told.push(Told::Lost { run: h });
                }
                WAITING if self.drop_place(x.slow, r) == Some(0) => again.push(h),
                _ => {}
            }
        }
        for h in again {
            self.place(h, out);
        }
    }

    /// Hears a runner's word. What it says to the asker of the run it is about, if anything;
    /// news of other runs, and what to send, go in `out`.
    #[inline(always)]
    pub fn hear(&mut self, msg: ToOwner, out: &mut Out) -> Option<Told> {
        match msg {
            ToOwner::Started { runner, run, at, word } => {
                if self.started_fast(runner.0, run, at, word.brief()) {
                    return Some(Told::Started { run, runner });
                }
                if word.wants {
                    return self.hear_wanted(msg, out);
                }
                self.started(runner.0, run, at, &word, out)
            }
            ToOwner::Ended { runner, run, word } => {
                if self.ended_fast(runner.0, run, word.brief()) {
                    return Some(Told::Ended { run });
                }
                if word.wants {
                    return self.hear_wanted(msg, out);
                }
                self.ended(runner.0, run, &word, out)
            }
            other if other.word().wants => self.hear_wanted(other, out),
            other => self.hear_other(other, out),
        }
    }

    /// A start answered on the fast path: its epoch, the run starting there with CPU alone, and
    /// the word leaving the runner in the bucket it is in (as it does when this owner deducted
    /// what it sent). False: nothing done, [`Owner::hear`]'s general path decides.
    #[inline(always)]
    pub fn started_fast(&mut self, r: u32, run: Handle, at: Handle, b: Brief) -> bool {
        #[cfg(test)]
        if super::any_planted() {
            return false;
        }
        let Some(p) = self.peers.get_mut(r as usize) else { return false };
        if p.stamp != b.stamp {
            return false;
        }
        let Some(x) = self.runs.get_mut(run) else { return false };
        if x.runner != r || x.state != STARTING || x.slow != NIL {
            return false;
        }
        let inflight = p.inflight.saturating_sub(x.cpu());
        let view = b.cpu.saturating_sub(inflight);
        if view != p.view {
            // Commonest by far when the owner alone changes this runner's room: the view is what
            // it deducted, and no key need be worked out for it. Otherwise it may move within its
            // bucket alone.
            let last = self.last;
            if key(view, p.scale, last) != key(p.view, p.scale, last) {
                return false;
            }
            p.view = view;
        }
        x.started_at(at);
        p.inflight = inflight;
        true
    }

    /// An end on the fast path: its epoch, a run of CPU alone started there, the runner in one
    /// index, nothing waiting to try on it. False: nothing done, [`Owner::hear`]'s general path
    /// decides.
    #[inline(always)]
    pub fn ended_fast(&mut self, r: u32, run: Handle, b: Brief) -> bool {
        self.ended_of::<false>(r, run, b, NIL)
    }

    /// [`Owner::ended_fast`] for an end whose shell says with it that the run's kind of work went
    /// well there: the end heard and [`Owner::won`] said, in one, as they arrive (its judgment is
    /// made as the run ends). Nothing is come back to between the two, and the move it puts off
    /// is written once, with its kind. False: nothing done, neither heard nor said: the caller
    /// hears the end on the general path and says [`Owner::won`] after it.
    #[inline(always)]
    pub fn ended_won(&mut self, r: u32, run: Handle, b: Brief, kind: KindId) -> bool {
        self.ended_of::<true>(r, run, b, kind.0)
    }

    /// [`Owner::ended_fast`]; `W`: and its kind `kind`'s work went well there ([`Owner::ended_won`]).
    #[inline(always)]
    fn ended_of<const W: bool>(&mut self, r: u32, run: Handle, b: Brief, kind: u32) -> bool {
        #[cfg(test)]
        if super::any_planted() {
            return false;
        }
        #[cfg(test)]
        if W && TWO_MOVES.with(std::cell::Cell::get) {
            // Tests' other way: the end, then the win, each as it comes.
            let heard = self.ended_of::<false>(r, run, b, NIL);
            if heard {
                self.won(RunnerId(r), KindId(kind));
            }
            return heard;
        }
        if self.waiting != 0 {
            return false;
        }
        let last = self.last();
        let Some(p) = self.peers.get_mut(r as usize) else { return false };
        if p.stamp != b.stamp {
            return false;
        }
        if self.runs.take_if(run, |x| x.runner == r && x.state == STARTED && x.slow == NIL).is_none() {
            return false;
        }
        p.heard = p.heard.wrapping_add(1);
        let was = p.view;
        let from = key(was, p.scale, last);
        p.view = b.cpu.saturating_sub(p.inflight);
        let to = key(p.view, p.scale, last);
        if W {
            // The kind's good place first, then the move put off with its kind, written once.
            // What isn't the short case is one call made last, with nothing to come back to: a
            // caller that does nothing after this keeps no frame for it (W05-R26).
            let Some(k) = self.kinds.get_mut(kind as usize) else {
                self.ended_won_new(r, from, to, was, kind);
                return true;
            };
            k.good = r;
            k.state = SETTLED;
            if k.shun == r {
                k.shun = NIL;
            }
            if to != from {
                if self.pend.r == NIL && to > from {
                    self.pend = Pend { r, from, to, was, kind };
                } else {
                    self.moved_won(r, from, to, was, kind);
                }
            } else if self.pend.r == r {
                self.pend.kind = kind;
            } else {
                self.won_slow(r, kind);
            }
            return true;
        }
        if to != from {
            // Its move is put off: nothing reads its bucket before the next pick looks at it.
            if self.pend.r == NIL && to > from {
                self.pend = Pend { r, from, to, was, kind: NO_KIND };
            } else {
                self.moved_slow(r, from, to, was);
            }
        }
        true
    }

    /// [`Owner::ended_won`] past its short case: the runner's move as [`Owner::moved_slow`] makes
    /// or puts it off, then the win's part in it.
    #[cold]
    #[inline(never)]
    fn moved_won(&mut self, r: u32, from: u32, to: u32, was: u32, kind: u32) {
        self.moved_slow(r, from, to, was);
        if self.pend.r == r {
            self.pend.kind = kind;
        } else {
            self.won_slow(r, kind);
        }
    }

    /// [`Owner::ended_won`] for a kind this owner hasn't heard of, or none: the end, then
    /// [`Owner::won`] as for any.
    #[cold]
    #[inline(never)]
    fn ended_won_new(&mut self, r: u32, from: u32, to: u32, was: u32, kind: u32) {
        if to != from {
            if self.pend.r == NIL && to > from {
                self.pend = Pend { r, from, to, was, kind: NO_KIND };
            } else {
                self.moved_slow(r, from, to, was);
            }
        }
        self.won_new(RunnerId(r), KindId(kind));
    }

    /// [`Owner::ended_fast`] for a burst of ends: the rise a word brings is put off to the
    /// batch's end: a pick of the batch that goes back to that runner leaves it where it is, and
    /// each runner's net change moves its bucket once (the pair of moves a single step cancels by
    /// [`Pend`], done for a whole batch). End the burst with [`Owner::ask_many`] or any other
    /// call that reads the buckets; [`Owner::settle`] applies what's put off without deciding.
    pub fn ended_batch(&mut self, r: u32, run: Handle, b: Brief) -> bool {
        #[cfg(test)]
        if super::any_planted() {
            return false;
        }
        if self.pend.r != MANY && self.pend.r != NIL {
            return self.ended_fast(r, run, b);
        }
        if self.waiting != 0 {
            return false;
        }
        let last = self.last();
        let Some(p) = self.peers.get_mut(r as usize) else { return false };
        if p.stamp != b.stamp {
            return false;
        }
        if self.runs.take_if(run, |x| x.runner == r && x.state == STARTED && x.slow == NIL).is_none() {
            return false;
        }
        p.heard = p.heard.wrapping_add(1);
        let was = p.view;
        let from = key(was, p.scale, last);
        p.view = b.cpu.saturating_sub(p.inflight);
        let to = key(p.view, p.scale, last);
        if to > from && p.flags & PUT_OFF == 0 {
            p.flags |= PUT_OFF;
            self.put_off.push(Rise { r, from, turn: 0, kind: NO_KIND });
            self.pend.r = MANY;
        } else if to < from && p.flags & PUT_OFF == 0 {
            self.moved_slow(r, from, to, was);
        }
        true
    }

    /// Applies what [`Owner::ended_batch`] has put off.
    pub fn settle(&mut self) {
        self.flush();
    }

    /// Moves every runner on the put-off list to the bucket its view says.
    #[cold]
    #[inline(never)]
    fn apply_put_off(&mut self) {
        self.pend.r = NIL;
        let mut list = std::mem::take(&mut self.put_off);
        let last = self.last;
        for rise in &list {
            let (r, from) = (rise.r, rise.from);
            let Some(p) = self.peers.get_mut(r as usize) else { continue };
            p.flags &= !PUT_OFF;
            let (to, sig0, more) = (key(p.view, p.scale, last), p.sig0, p.flags & MORE != 0);
            if to != from {
                self.relink_all(r, sig0, more, from, to);
            }
        }
        list.clear();
        self.put_off = list;
    }

    /// A batch's picks of the runners whose rises are put off and on which work of the batch's
    /// kind just went well ([`Owner::won`]): while one of them is at least as free as anything in
    /// the index, it takes the next run, and its bucket is written once, with its net change. Each
    /// pick goes to the highest bucket, as one at a time; between equals (one bucket) they go to
    /// those runners first, in the order their ends came, and the bucket's turn doesn't move: that
    /// order is the only way the choices differ from one at a time. Every other rise is made
    /// first: its runner takes its turn among its equals as any member does.
    fn overlay(&mut self, sig: u32, kind: u32, need: Amounts, left: &mut usize, starts: &mut Vec<(RunnerId, Start)>) -> Result<(), Refused> {
        let last = self.last;
        let mut list = std::mem::take(&mut self.put_off);
        list.retain(|rise| {
            if kind < NO_KIND && rise.kind == kind {
                return true;
            }
            let Some(p) = self.peers.get_mut(rise.r as usize) else { return false };
            p.flags &= !PUT_OFF;
            let (to, sig0, more) = (key(p.view, p.scale, last), p.sig0, p.flags & MORE != 0);
            if to != rise.from {
                self.relink_all(rise.r, sig0, more, rise.from, to);
            }
            false
        });
        let peers = &self.peers;
        let key_of = |r: u32| peers.get(r as usize).map_or(0, |p| key(p.view, p.scale, last));
        for (i, rise) in list.iter_mut().enumerate() {
            // There is at most one rise per dense u32 runner id (PUT_OFF).
            rise.turn = u32::try_from(i).unwrap_or(u32::MAX);
        }
        list.sort_unstable_by_key(|rise| (std::cmp::Reverse(key_of(rise.r)), rise.turn));
        let Some(s) = self.sigs.get_mut(sig as usize) else {
            self.put_off = list;
            return Ok(());
        };
        let top = s.ix.top();
        let cpu = narrow(need[0]);
        let mut i = 0usize;
        while i < list.len() && *left > 0 {
            let Some(rise) = list.get(i).copied() else { break };
            let (r, from) = (rise.r, rise.from);
            // The next rise belongs to a different runner, not yet changed by this overlay.
            // Read its key directly instead of constructing a temporary vector of keys.
            let next = list.get(i + 1).and_then(|x| self.peers.get(x.r as usize)).map_or(0, |p| key(p.view, p.scale, last));
            let Some(p) = self.peers.get_mut(r as usize) else { break };
            let k = key(p.view, p.scale, last);
            if top.is_some_and(|t| k < t) || p.view < cpu || p.sig0 != sig || p.flags & MORE != 0 {
                break;
            }
            let Some(run) = self.runs.insert(Run::new(need[0], sig, r, STARTING, NIL)) else {
                list.drain(..i);
                self.put_off = list;
                return Err(Refused::Full);
            };
            p.view -= cpu;
            p.inflight = p.inflight.saturating_add(cpu);
            starts.push((RunnerId(r), Start { owner: self.id, run, epoch: p.epoch(), need }));
            *left -= 1;
            let now = key(p.view, p.scale, last);
            if *left == 0 || now < next || top.is_some_and(|t| now < t) || p.view < cpu {
                // Done with this runner: its bucket moves once, by its net change.
                p.flags &= !PUT_OFF;
                if now != from {
                    s.ix.relink(r, from, now);
                    if self.orders_kept & orders::BYTES != 0 && (from == 0) != (now == 0) {
                        mark(&mut p.flags, &mut self.dirty, r);
                    }
                }
                i += 1;
            }
        }
        // Those it didn't reach stay put off: the caller applies them.
        // W05-R26: retain the original allocation even when every rise was consumed. split_off
        // discarded its capacity, forcing the next batch of ends to allocate and grow again.
        list.drain(..i);
        self.put_off = list;
        if self.put_off.is_empty() {
            self.pend.r = NIL;
        }
        Ok(())
    }

    /// Every word but Started and Ended: off the fast path.
    #[cold]
    #[inline(never)]
    fn hear_other(&mut self, msg: ToOwner, out: &mut Out) -> Option<Told> {
        self.flush();
        match msg {
            ToOwner::Declined { runner, run, word, why, of } => self.declined(runner.0, run, &word, why, of, out),
            ToOwner::Queued { runner, run, at, word } => self.queued(runner.0, run, at, &word, out),
            ToOwner::Ready { runner, run, at, word } => self.ready(runner.0, run, at, &word, out),
            ToOwner::Hint { runner, word } => {
                if self.fresh(runner.0, &word, out) {
                    self.apply(runner.0, &word, out);
                }
            }
            ToOwner::Synced { runner, word, ended } => self.synced(runner.0, &word, ended, out),
            ToOwner::Started { runner, run, at, word } => return self.started(runner.0, run, at, &word, out),
            ToOwner::Ended { runner, run, word } => return self.ended(runner.0, run, &word, out),
        }
        None
    }

    #[cold]
    #[inline(never)]
    fn started(&mut self, r: u32, run: Handle, at: Handle, word: &Word, out: &mut Out) -> Option<Told> {
        self.flush();
        if !self.fresh(r, word, out) {
            return None;
        }
        let told = match self.runs.get_mut(run) {
            Some(x) if x.runner == r && x.state & STATE == STARTING && x.slow == NIL => {
                // The fast path: a start answered, CPU alone.
                let cpu = x.cpu();
                x.started_at(at);
                if let Some(p) = self.peers.get_mut(r as usize) {
                    p.inflight = p.inflight.saturating_sub(cpu);
                }
                Some(Told::Started { run, runner: RunnerId(r) })
            }
            _ => self.started_slow(r, run, at),
        };
        self.apply(r, word, out);
        told
    }

    /// Started for a run with a slow record, a Go, a run said again, or a stale one.
    #[cold]
    #[inline(never)]
    fn started_slow(&mut self, r: u32, run: Handle, at: Handle) -> Option<Told> {
        let x = self.runs.get(run).copied().filter(|x| x.runner == r)?;
        match x.state & STATE {
            STARTING | GOING => {
                if x.state & STATE == STARTING {
                    self.answered(r, x.cpu(), x.slow);
                }
                if let Some(y) = self.runs.get_mut(run) {
                    y.started_at(at);
                }
                self.free_slow(x.slow);
                Some(Told::Started { run, runner: RunnerId(r) })
            }
            // Said again as its link came back: no longer unsure.
            STARTED if x.at() == at => {
                if let Some(y) = self.runs.get_mut(run) {
                    y.state = STARTED;
                }
                None
            }
            _ => {
                self.stale();
                None
            }
        }
    }

    /// A start sent to `r` is answered: what it asked is no longer in flight there.
    #[inline]
    fn answered(&mut self, r: u32, cpu: u32, slow: u32) {
        if let Some(p) = self.peers.get_mut(r as usize) {
            p.inflight = p.inflight.saturating_sub(cpu);
        }
        if let Some(rest) = self.slow.at(slow).map(|s| s.rest)
            && let Some(c) = self.cold.get_mut(r as usize)
        {
            for (f, n) in c.inflight_rest.iter_mut().zip(rest) {
                *f = f.saturating_sub(n);
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn ended(&mut self, r: u32, run: Handle, word: &Word, out: &mut Out) -> Option<Told> {
        self.flush();
        if !self.fresh(r, word, out) {
            return None;
        }
        if let Some(p) = self.peers.get_mut(r as usize) {
            p.heard = p.heard.wrapping_add(1);
        }
        let told = match self.runs.get(run) {
            Some(x) if x.runner == r && x.state == STARTED && x.slow == NIL => {
                let _ = self.runs.remove(run);
                Some(Told::Ended { run })
            }
            _ => self.ended_slow(r, run),
        };
        self.apply(r, word, out);
        told
    }

    #[cold]
    #[inline(never)]
    fn ended_slow(&mut self, r: u32, run: Handle) -> Option<Told> {
        let x = self.runs.get(run).copied().filter(|x| x.runner == r);
        match x {
            Some(x) if x.state & STATE == STARTED => {
                self.free_run(run);
                Some(Told::Ended { run })
            }
            _ => {
                self.stale();
                None
            }
        }
    }

    fn declined(&mut self, r: u32, run: Handle, word: &Word, why: Why, of: Of, out: &mut Out) {
        if !self.fresh(r, word, out) {
            return;
        }
        self.counts.declined = self.counts.declined.saturating_add(1);
        let Some(x) = self.runs.get(run).copied() else {
            self.stale();
            self.apply(r, word, out);
            return;
        };
        match (x.state & STATE, of) {
            (STARTING, Of::Start) if x.runner == r => {
                self.answered(r, x.cpu(), x.slow);
                self.park(run);
                self.apply(r, word, out);
                #[cfg(test)]
                if why == Why::Room && super::planted(super::Mutant::DropDeclined) {
                    self.free_run(run);
                    return;
                }
                self.place(run, out);
            }
            (GOING, Of::Go) if x.runner == r => {
                self.park(run);
                self.apply(r, word, out);
                self.place(run, out);
            }
            (WAITING, Of::Wait) => {
                let left = if why == Why::Epoch { self.drop_place_before(x.slow, r, word.epoch) } else { self.drop_place(x.slow, r) };
                self.apply(r, word, out);
                if left == Some(0) {
                    self.place(run, out);
                }
            }
            _ => {
                self.stale();
                self.apply(r, word, out);
            }
        }
    }

    fn queued(&mut self, r: u32, run: Handle, at: Handle, word: &Word, out: &mut Out) {
        if !self.fresh(r, word, out) {
            return;
        }
        let wanted = match self.runs.get(run) {
            Some(x) if x.state & STATE == WAITING => self.set_place(x.slow, r, at),
            _ => false,
        };
        if !wanted {
            out.to.push((RunnerId(r), ToRunner::Withdraw { owner: self.id, run, at }));
        }
        self.apply(r, word, out);
    }

    fn ready(&mut self, r: u32, run: Handle, at: Handle, word: &Word, out: &mut Out) {
        if !self.fresh(r, word, out) {
            return;
        }
        let x = self.runs.get(run).copied();
        #[allow(unused_mut)]
        let mut take = x.is_some_and(|x| x.state & STATE == WAITING && self.set_place(x.slow, r, at));
        #[cfg(test)]
        if x.is_some_and(|x| x.state & STATE == GOING && x.runner != r) && super::planted(super::Mutant::GoTwice) {
            take = true;
        }
        let epoch = self.peers.get(r as usize).map_or(0, |p| p.epoch());
        if take {
            self.unwait(run, out, r);
            if let Some(y) = self.runs.get_mut(run) {
                y.state = GOING;
                y.runner = r;
                // GOING still needs its CPU/signature if Go is refused. The Ready handle
                // travels directly in Go; the admitted handle comes back in Started.
            }
            out.to.push((RunnerId(r), ToRunner::Go { owner: self.id, run, at, epoch }));
        } else {
            out.to.push((RunnerId(r), ToRunner::Withdraw { owner: self.id, run, at }));
        }
        self.apply(r, word, out);
    }

    /// Runner `r`'s link is back: it has said every live run of this owner's there again, and how
    /// many of this owner's runs have ended there (`ended`). What this owner was unsure of there
    /// is settled by that count, and the runner is in its buckets again.
    fn synced(&mut self, r: u32, word: &Word, ended: u32, out: &mut Out) {
        if !self.fresh(r, word, out) {
            return;
        }
        // Unsure now: runs that started there (it ended: it wasn't said again), and starts or Gos
        // whose answers went with the link (each never reached it, or ran and ended there).
        let (mut gone, mut unknown) = (Vec::new(), Vec::new());
        for h in self.runs.handles() {
            let Some(x) = self.runs.get(h).copied() else { continue };
            if x.runner != r || x.state & UNSURE == 0 {
                continue;
            }
            if x.state & STATE == STARTED { gone.push(h) } else { unknown.push(h) }
        }
        let heard = self.peers.get(r as usize).map_or(0, |p| p.heard);
        // Ends it said that never reached this owner: each a run of `gone`, or one of `unknown`
        // that ran and ended.
        let missed = ended.wrapping_sub(heard) as usize;
        let ran = missed.saturating_sub(gone.len());
        for h in gone {
            self.free_run(h);
            out.told.push(Told::Ended { run: h });
        }
        let mut again = Vec::new();
        let all_ran = ran == unknown.len();
        for h in unknown {
            let Some(x) = self.runs.get(h).copied() else { continue };
            if x.state & STATE == STARTING {
                self.answered(r, x.cpu(), x.slow);
            }
            if ran == 0 {
                // None of them ran: placed again.
                self.park(h);
                again.push(h);
            } else {
                // Every one ran and ended; or some did, and which isn't known: at most once, each
                // is lost, never run again.
                self.free_run(h);
                out.told.push(if all_ran { Told::Ended { run: h } } else { Told::Lost { run: h } });
            }
        }
        let last = self.last();
        let Some(p) = self.peers.get_mut(r as usize) else { return };
        let was_up = p.flags & UP != 0;
        let from = key(p.view, p.scale, last);
        p.heard = ended;
        p.flags |= UP;
        p.view = narrow(word.cpu).saturating_sub(p.inflight);
        if word.whole {
            p.flags |= WHOLE;
        } else {
            p.flags &= !WHOLE;
        }
        let pc = *p;
        self.restamp(r);
        let to = key(pc.view, pc.scale, last);
        if let Some(c) = self.cold.get_mut(r as usize) {
            c.word_rest = word.rest;
        }
        for s in self.sigs_of(r, &pc) {
            if let Some(s) = self.sigs.get_mut(s as usize) {
                if was_up {
                    s.ix.relink(r, from, to);
                } else {
                    s.ix.push(r, to);
                }
            }
        }
        if self.orders_kept != 0 {
            self.sync_orders(r);
        }
        for h in again {
            self.place(h, out);
        }
        if self.waiting != 0 {
            self.rise(r, out);
            self.unpark(r, out);
        }
    }

    /// Runner `r`'s link dropped: what was on it is lost. It leaves its buckets; what was
    /// starting, started or going there is unsure until it syncs; what waited there waits
    /// elsewhere.
    pub fn link_down(&mut self, r: RunnerId, out: &mut Out) {
        self.flush();
        let ri = r.0;
        let last = self.last();
        let Some(p) = self.peers.get_mut(ri as usize) else { return };
        let was_up = p.flags & UP != 0;
        p.flags &= !UP;
        let pc = *p;
        self.restamp(ri);
        // Out of its buckets if it was in them. A drop while it was still syncing (its Synced
        // lost with the link) still makes what it had unsure: a run said again before the drop,
        // whose end the drop then lost, would otherwise stay started for ever.
        if was_up {
            let b = key(pc.view, pc.scale, last);
            for s in self.sigs_of(ri, &pc) {
                if let Some(s) = self.sigs.get_mut(s as usize) {
                    s.ix.unlink(ri, b);
                }
            }
            if self.orders_kept != 0 {
                self.sync_orders(ri);
            }
        }
        let mut again = Vec::new();
        for h in self.runs.handles() {
            let Some(x) = self.runs.get(h).copied() else { continue };
            match x.state & STATE {
                STARTING | STARTED | GOING if x.runner == ri => {
                    if let Some(y) = self.runs.get_mut(h) {
                        y.state |= UNSURE;
                    }
                }
                WAITING if self.drop_place(x.slow, ri) == Some(0) => again.push(h),
                _ => {}
            }
        }
        for h in again {
            self.place(h, out);
        }
    }

    /// Places a run again (its start was declined, or its runner's link came back without it):
    /// a member with room now, else it waits.
    fn place(&mut self, run: Handle, out: &mut Out) {
        let Some(x) = self.runs.get(run).copied() else { return };
        // Its asker gave up: it isn't placed again.
        if x.state & CANCELLED != 0 {
            self.free_run(run);
            return;
        }
        // Only a run parked here moves: one starting, going, running or waiting at runners is in
        // hand already, so a second call (its state changed under the first) does nothing.
        if !self.is_parked(&x) {
            return;
        }
        let need = self.need_of(&x);
        let cpu_only = !multi(&need);
        let r = self.pick_cpu(x.sig(), NIL, &need, cpu_only);
        if r == NIL {
            self.wait(run, out, true);
            return;
        }
        self.unlist(x.sig(), run.slot, x.slow);
        let epoch = self.deduct(r, &need, cpu_only);
        if let Some(y) = self.runs.get_mut(run) {
            y.state = STARTING;
            y.runner = r;
            // Its CPU/signature remain live until a Started response.
        }
        out.to.push((RunnerId(r), ToRunner::Start(Start { owner: self.id, run, epoch, need })));
    }

    /// Sends a run to wait at the [`PLACES`] members nearest to fitting it (the most free, first
    /// in first out among equals) whose budget covers it; none reachable, it waits here until a
    /// member comes back. Never, when no member could ever take it.
    fn wait(&mut self, run: Handle, out: &mut Out, tell: bool) {
        let Some(x) = self.runs.get(run).copied() else { return };
        let need = self.need_of(&x);
        let Some(s) = self.sigs.get(x.sig() as usize) else { return };
        if !s.ix.could_fit(&need) {
            self.free_run(run);
            out.told.push(Told::Never { run });
            return;
        }
        let mut places = [NO_PLACE; PLACES];
        let mut n = 0usize;
        let mut b = s.ix.top();
        'find: while let Some(bb) = b {
            for r in s.ix.bucket(bb) {
                if self.cold.get(r as usize).is_some_and(|c| need.iter().zip(&c.budget).all(|(n, b)| n <= b)) {
                    if let Some(p) = places.get_mut(n) {
                        *p = Place { runner: r, at: Handle::NONE, epoch: self.peers.get(r as usize).map_or(0, |q| q.epoch()) };
                    }
                    n += 1;
                    if n == PLACES {
                        break 'find;
                    }
                }
            }
            b = s.ix.below(bb);
        }
        // Drawn under tokens, or by learned weights while they help; else (and once they fell
        // back) the nearest to fitting, as before them.
        if self.draws.on || self.weights.drawing() {
            places = self.drawn(x.sig(), &need, places);
        }
        let slow = if x.slow == NIL {
            match self.slow.insert(Slow::of(&need)) {
                Some(h) => h.slot,
                None => return,
            }
        } else {
            x.slow
        };
        if let Some(sl) = self.slow.at_mut(slow) {
            // Places it had are withdrawn (those whose answer hasn't come are withdrawn as it
            // comes, finding no place that wants it), so none is left behind in a line.
            for p in sl.places {
                if p.runner != NIL && p.at != Handle::NONE {
                    out.to.push((RunnerId(p.runner), ToRunner::Withdraw { owner: self.id, run, at: p.at }));
                }
            }
            sl.places = places;
        }
        if let Some(y) = self.runs.get_mut(run) {
            y.state = WAITING;
            y.runner = NIL;
            // Its CPU/signature remain live while waiting.
            y.slow = slow;
        }
        self.list(x.sig(), run.slot, slow);
        for p in places.iter().filter(|p| p.runner != NIL) {
            let epoch = self.peers.get(p.runner as usize).map_or(0, |q| q.epoch());
            out.to.push((RunnerId(p.runner), ToRunner::Wait(Start { owner: self.id, run, epoch, need })));
        }
        self.counts.waited = self.counts.waited.saturating_add(1);
        if tell {
            out.told.push(Told::Waiting { run });
        }
    }

    /// Takes a run out of waiting (it goes to `keep`, or elsewhere): its places are withdrawn,
    /// those whose line handle is known now, the rest as their runners answer.
    fn unwait(&mut self, run: Handle, out: &mut Out, keep: u32) {
        let Some(x) = self.runs.get(run).copied() else { return };
        if let Some(sl) = self.slow.at_mut(x.slow) {
            for p in &mut sl.places {
                if p.runner != NIL && p.runner != keep && p.at != Handle::NONE {
                    out.to.push((RunnerId(p.runner), ToRunner::Withdraw { owner: self.id, run, at: p.at }));
                }
                *p = NO_PLACE;
            }
        }
        self.unlist(x.sig(), run.slot, x.slow);
    }

    /// Tries the oldest runs waiting for signature `sig`'s members while one has room for them.
    fn retry(&mut self, sig: u32, out: &mut Out) {
        loop {
            let Some(head) = self.sigs.get(sig as usize).map(|s| s.wait_head) else { return };
            let Some(run) = self.runs.handle(head) else { return };
            let Some(x) = self.runs.get(run).copied() else { return };
            let need = self.need_of(&x);
            let cpu_only = !multi(&need);
            let r = self.pick(sig, NIL, &need, cpu_only);
            if r == NIL {
                return;
            }
            self.unwait(run, out, NIL);
            let epoch = self.deduct(r, &need, cpu_only);
            if let Some(y) = self.runs.get_mut(run) {
                y.state = STARTING;
                y.runner = r;
            }
            out.to.push((RunnerId(r), ToRunner::Start(Start { owner: self.id, run, epoch, need })));
        }
    }

    /// Runner `r`'s room rose: the runs waiting for its signatures are tried.
    fn rise(&mut self, r: u32, out: &mut Out) {
        let Some(p) = self.peers.get(r as usize).copied() else { return };
        let list: Vec<u32> = std::iter::once(p.sig0).chain(self.more.get(r as usize).cloned().unwrap_or_default()).filter(|s| *s != NIL).collect();
        for s in list {
            if self.sigs.get(s as usize).is_some_and(|s| s.waiting != 0) {
                self.retry(s, out);
            }
        }
    }

    /// Runner `r` is reachable again (its link came back, or it joined a signature): runs of its
    /// signatures that wait nowhere (no member was reachable) are sent to wait.
    fn unpark(&mut self, r: u32, out: &mut Out) {
        let Some(p) = self.peers.get(r as usize).copied() else { return };
        let list: Vec<u32> = std::iter::once(p.sig0).chain(self.more.get(r as usize).cloned().unwrap_or_default()).filter(|s| *s != NIL).collect();
        for s in list {
            let mut slot = self.sigs.get(s as usize).map_or(NIL, |s| s.wait_head);
            let mut parked = Vec::new();
            while let Some(x) = self.runs.at(slot).copied() {
                let sl = self.slow.at(x.slow).copied();
                if sl.is_some_and(|sl| sl.places.iter().all(|p| p.runner == NIL)) {
                    parked.extend(self.runs.handle(slot));
                }
                slot = sl.map_or(NIL, |sl| sl.next);
            }
            for h in parked {
                self.wait(h, out, false);
            }
        }
    }

    /// Whether a run waits nowhere: parked here, to be placed.
    fn is_parked(&self, x: &Run) -> bool {
        x.state & STATE == WAITING && self.slow.at(x.slow).is_none_or(|sl| sl.places.iter().all(|p| p.runner == NIL))
    }

    /// Parks a run here (its start, Go or places came to nothing): waiting nowhere, to be placed.
    fn park(&mut self, run: Handle) {
        if let Some(x) = self.runs.get_mut(run) {
            x.state = WAITING | (x.state & CANCELLED);
            x.runner = NIL;
            // Its before-admission CPU/signature remain live while parked.
        }
    }

    /// Drops a run's place at `r` if its Wait went under an epoch other than `epoch` (the runner
    /// fenced that one); how many places it has left (`None`: none dropped).
    fn drop_place_before(&mut self, slow: u32, r: u32, epoch: u32) -> Option<usize> {
        let sl = self.slow.at_mut(slow)?;
        let p = sl.places.iter_mut().find(|p| p.runner == r && p.epoch != epoch)?;
        *p = NO_PLACE;
        Some(sl.places.iter().filter(|p| p.runner != NIL).count())
    }

    /// Sets the line handle of a run's place at `r` (false: it has none there, or one already).
    fn set_place(&mut self, slow: u32, r: u32, at: Handle) -> bool {
        let Some(sl) = self.slow.at_mut(slow) else { return false };
        match sl.places.iter_mut().find(|p| p.runner == r) {
            Some(p) if p.at == Handle::NONE || p.at == at => {
                p.at = at;
                true
            }
            _ => false,
        }
    }

    /// Drops a run's place at `r`; how many places it has left (`None`: it had none there).
    fn drop_place(&mut self, slow: u32, r: u32) -> Option<usize> {
        let sl = self.slow.at_mut(slow)?;
        let p = sl.places.iter_mut().find(|p| p.runner == r)?;
        *p = NO_PLACE;
        Some(sl.places.iter().filter(|p| p.runner != NIL).count())
    }

    /// Puts a run (by slot) at the tail of its signature's waiting runs, unless it's there.
    fn list(&mut self, sig: u32, run: u32, slow: u32) {
        let Some(sl) = self.slow.at(slow).copied() else { return };
        if sl.listed {
            return;
        }
        let Some(s) = self.sigs.get_mut(sig as usize) else { return };
        let tail = s.wait_tail;
        s.wait_tail = run;
        if tail == NIL {
            s.wait_head = run;
        }
        s.waiting = s.waiting.saturating_add(1);
        self.waiting = self.waiting.saturating_add(1);
        if let Some(t) = self.runs.at(tail).map(|t| t.slow)
            && let Some(ts) = self.slow.at_mut(t)
        {
            ts.next = run;
        }
        if let Some(sl) = self.slow.at_mut(slow) {
            sl.prev = tail;
            sl.next = NIL;
            sl.listed = true;
        }
    }

    /// Takes a run out of its signature's waiting runs, if it's there.
    fn unlist(&mut self, sig: u32, run: u32, slow: u32) {
        let Some(sl) = self.slow.at(slow).copied() else { return };
        if !sl.listed {
            return;
        }
        let _ = run;
        let Some(s) = self.sigs.get_mut(sig as usize) else { return };
        if sl.prev == NIL {
            s.wait_head = sl.next;
        }
        if sl.next == NIL {
            s.wait_tail = sl.prev;
        }
        s.waiting = s.waiting.saturating_sub(1);
        self.waiting = self.waiting.saturating_sub(1);
        if let Some(p) = self.runs.at(sl.prev).map(|p| p.slow)
            && let Some(ps) = self.slow.at_mut(p)
        {
            ps.next = sl.next;
        }
        if let Some(n) = self.runs.at(sl.next).map(|n| n.slow)
            && let Some(ns) = self.slow.at_mut(n)
        {
            ns.prev = sl.prev;
        }
        if let Some(sl) = self.slow.at_mut(slow) {
            sl.listed = false;
            sl.prev = NIL;
            sl.next = NIL;
        }
    }

    /// A run's whole need.
    fn need_of(&self, x: &Run) -> Amounts {
        self.slow.at(x.slow).map_or([u64::from(x.cpu()), 0, 0, 0], |s| {
            let [m, d, g] = s.rest;
            [s.cpu, m, d, g]
        })
    }

    /// Forgets a run.
    fn free_run(&mut self, run: Handle) {
        let Some(x) = self.runs.get(run).copied() else { return };
        if x.slow != NIL {
            self.unlist(x.sig(), run.slot, x.slow);
            self.free_slow(x.slow);
        }
        let _ = self.runs.remove(run);
    }

    fn free_slow(&mut self, slow: u32) {
        if let Some(h) = self.slow.handle(slow) {
            let _ = self.slow.remove(h);
        }
    }

    /// A start this owner decided and its shell never sent (the place core's adoption, docs/lb.md
    /// "Adopted": its asker gave up while its tree was being copied, or the run was taken back):
    /// its room goes back to the view at once and the run is forgotten, as a decline would. True
    /// when it was starting; false (nothing done) otherwise.
    pub fn unsent(&mut self, run: Handle) -> bool {
        self.flush();
        let Some(x) = self.runs.get(run).copied() else { return false };
        if x.state & STATE != STARTING {
            return false;
        }
        let r = x.runner;
        self.answered(r, x.cpu(), x.slow);
        let last = self.last();
        if let Some(p) = self.peers.get_mut(r as usize) {
            let from = key(p.view, p.scale, last);
            p.view = p.view.saturating_add(x.cpu());
            let (to, sig0, more, up) = (key(p.view, p.scale, last), p.sig0, p.flags & MORE != 0, p.flags & UP != 0);
            if up && to != from {
                self.relink_all(r, sig0, more, from, to);
            }
        }
        self.free_run(run);
        true
    }

    /// The asker gave up on a run (lb/wire's ask 1). Waiting, it is forgotten at once: its places
    /// are withdrawn (those whose line handle isn't known yet, as their answers come) and nothing
    /// is told; true. Starting or going, it is marked: its Started is still told, so the shell can
    /// end it at its runner, but a decline is never placed again; false. Started or gone: false
    /// (the shell ends a started run at its runner).
    pub fn cancel(&mut self, run: Handle, out: &mut Out) -> bool {
        let Some(x) = self.runs.get(run).copied() else { return false };
        match x.state & STATE {
            WAITING => {
                self.unwait(run, out, NIL);
                self.free_run(run);
                true
            }
            STARTING | GOING => {
                if let Some(y) = self.runs.get_mut(run) {
                    y.state |= CANCELLED;
                }
                false
            }
            _ => false,
        }
    }

    /// Runner `r`'s whole budget changed (lb/wire's ask 2: GPUs and disk probed after it started,
    /// memory on a VM): what could ever fit its signatures follows. The shell tells the runner too.
    pub fn set_budget(&mut self, r: RunnerId, budget: Amounts) {
        self.flush();
        let ri = r.0;
        let Some(c) = self.cold.get_mut(ri as usize) else { return };
        let old = std::mem::replace(&mut c.budget, budget);
        let Some(p) = self.peers.get(ri as usize).copied() else { return };
        self.grow_buckets(buckets_for(budget[0], p.scale));
        for s in self.sigs_of(ri, &p) {
            if let Some(s) = self.sigs.get_mut(s as usize) {
                s.ix.reshape(&old, &budget);
            }
        }
    }

    /// Where an ask would go now, without deciding it (nothing deducted, no turn taken): the
    /// member the pick would choose, in the pick's order with its exact fit (lb/wire's ask 4,
    /// for `kiln run --reuse`). `None`: no member has room now.
    pub fn peek(&self, sig: SigId, need: &Amounts) -> Option<RunnerId> {
        let s = self.sigs.get(sig.0 as usize)?;
        let floor = if self.ordered { u32::from(need[0] >= CPU) } else { u32::try_from(need[0] / CPU).unwrap_or(u32::MAX) };
        let moved = self.put_off(sig.0);
        let mut b = Self::top_of(&s.ix, moved);
        while let Some(bb) = b.filter(|bb| *bb >= floor) {
            for r in s.ix.bucket_as(bb, moved) {
                if self.peers.get(r as usize).is_some_and(|p| u64::from(p.view) >= need[0]) && (!multi(need) || self.rest_fits_at(r, need)) {
                    return Some(RunnerId(r));
                }
            }
            b = s.ix.below_as(bb, moved);
        }
        None
    }

    /// The move put off in signature `sig`'s index, if any: its runner, the bucket it's in and
    /// the bucket its view says.
    fn put_off(&self, sig: u32) -> Option<(u32, u32, u32)> {
        let Pend { r, from, .. } = self.pend;
        if r >= MANY || !self.sigs.get(sig as usize).is_some_and(|s| s.ix.contains(r)) {
            return None;
        }
        let p = self.peers.get(r as usize)?;
        Some((r, from, key(p.view, p.scale, self.last())))
    }

    /// The highest bucket that holds a member, with the move put off.
    fn top_of(ix: &Index, moved: Option<(u32, u32, u32)>) -> Option<u32> {
        match (ix.top(), moved) {
            (Some(t), Some((_, _, to))) => Some(t.max(to)),
            (t, None) => t,
            (None, Some((_, _, to))) => Some(to),
        }
    }

    /// Its view of runner `r`: what it takes `r` to have free for a new run (`None`: not known,
    /// or its link is down).
    pub fn view(&self, r: RunnerId) -> Option<Amounts> {
        let p = self.peers.get(r.0 as usize).filter(|p| p.flags & UP != 0)?;
        let c = self.cold.get(r.0 as usize)?;
        let free = if p.flags & WHOLE != 0 { rest(&c.budget) } else { c.word_rest };
        let [a, b, d] = free;
        let [ia, ib, id] = c.inflight_rest;
        Some([u64::from(p.view), a.saturating_sub(ia), b.saturating_sub(ib), d.saturating_sub(id)])
    }

    /// A run's state (`None`: it's gone, or never was).
    pub fn state(&self, run: Handle) -> Option<State> {
        let x = self.runs.get(run)?;
        Some(match x.state & STATE {
            STARTING => State::Starting { runner: RunnerId(x.runner) },
            STARTED => State::Started { runner: RunnerId(x.runner), at: x.at() },
            GOING => State::Going { runner: RunnerId(x.runner) },
            _ => {
                let places = self.slow.at(x.slow).map_or([NO_PLACE; PLACES], |s| s.places);
                State::Waiting { at: places.map(|p| (p.runner != NIL).then_some(RunnerId(p.runner))) }
            }
        })
    }

    /// Every run it holds, with its state.
    pub fn runs(&self) -> Vec<(Handle, State)> {
        self.runs.iter().filter_map(|(h, _)| Some((h, self.state(h)?))).collect()
    }

    /// Whether runner `r` is in signature `sig`'s buckets (a member whose link is up).
    pub fn bucketed(&self, sig: SigId, r: RunnerId) -> bool {
        self.sigs.get(sig.0 as usize).is_some_and(|s| s.ix.contains(r.0)) && self.peers.get(r.0 as usize).is_some_and(|p| p.flags & UP != 0)
    }

    /// Signature `sig`'s members, each bucket's first to last, highest bucket first: the order its
    /// picks take them in.
    pub fn order(&self, sig: SigId) -> Vec<RunnerId> {
        let Some(s) = self.sigs.get(sig.0 as usize) else { return Vec::new() };
        let moved = self.put_off(sig.0);
        let mut v = Vec::new();
        let mut b = Self::top_of(&s.ix, moved);
        while let Some(bb) = b {
            v.extend(s.ix.bucket_as(bb, moved).into_iter().map(RunnerId));
            b = s.ix.below_as(bb, moved);
        }
        v
    }
}

impl Slow {
    fn of(need: &Amounts) -> Slow {
        Slow { cpu: need[0], rest: rest(need), places: [NO_PLACE; PLACES], prev: NIL, next: NIL, listed: false }
    }
}

// Room tokens at the owner (docs/lb.md "Room tokens", src/lb/tokens.rs): off the fast paths,
// which a word that wants never takes.
impl Owner {
    /// Room tokens on or off at this owner: its waiting places drawn from each signature's
    /// members (after those whose view covers part of the need), uniformly, from `seed`'s
    /// generator; and a token it can't use given back when its runner says another owner's run
    /// waited there. Its runners say tokens with [`super::Runner::set_tokens`].
    pub fn set_tokens(&mut self, on: bool, seed: u64) {
        self.draws = Draws { on, rng: seed };
    }

    /// The places a run of signature `sig` needing `need` waits at with tokens or learned weights
    /// on: under tokens, members whose view covers part of it (of `walked`, the nearest to
    /// fitting) first; then members drawn, uniformly or in proportion to their learned weights
    /// while those help (the fractional assignment rounded by sampling); then the rest of `walked`
    /// if draws found too few.
    fn drawn(&mut self, sig: u32, need: &Amounts, walked: [Place; PLACES]) -> [Place; PLACES] {
        let weighted = self.weights.drawing();
        if weighted {
            self.eligible_of(sig);
        }
        let Some(s) = self.sigs.get(sig as usize) else { return walked };
        let first: Vec<u32> = if self.draws.on { walked.iter().filter(|p| p.runner != NIL && self.peers.get(p.runner as usize).is_some_and(|q| q.view > 0)).map(|p| p.runner).collect() } else { Vec::new() };
        let (cold, weights) = (&self.cold, &self.weights);
        let cpu_of = |r: u32| cold.get(r as usize).map_or(0, |c| c.budget[0]);
        let max = if weighted { weights.heaviest(&self.eligible) } else { 0 };
        #[cfg(test)]
        let unweighted = super::planted(super::Mutant::Unweighted);
        #[cfg(not(test))]
        let unweighted = false;
        let mut rng = self.draws.rng;
        let got: [u32; PLACES] = super::tokens::draw(&s.ix, &first, &mut rng, |r, st| {
            let fits = cold.get(r as usize).is_some_and(|c| need.iter().zip(&c.budget).all(|(n, b)| n <= b));
            fits && (!weighted || unweighted || super::tokens::below64(st, max.max(1)) < weights.weight(r, cpu_of(r)))
        });
        self.draws.rng = rng;
        let mut places = [NO_PLACE; PLACES];
        let mut n = 0usize;
        for r in got.into_iter().chain(walked.iter().map(|p| p.runner)).filter(|r| *r != NIL) {
            if places.iter().any(|p| p.runner == r) {
                continue;
            }
            let epoch = self.peers.get(r as usize).map_or(0, |q| q.epoch());
            if let Some(p) = places.get_mut(n) {
                *p = Place { runner: r, at: Handle::NONE, epoch };
                n += 1;
            }
        }
        places
    }

    /// A word saying another owner's run waited at its runner: heard as any other, then a token
    /// this owner can't use there is given back.
    #[cold]
    #[inline(never)]
    fn hear_wanted(&mut self, msg: ToOwner, out: &mut Out) -> Option<Told> {
        let r = msg.runner().0;
        let told = self.hear_other(msg, out);
        self.offer_back(r, out);
        told
    }

    /// What this owner's view of runner `r` holds goes back to it, to be forwarded once, when no
    /// run of this owner's waits for any of `r`'s signatures: its view of `r` is then what is in
    /// flight there, nothing more.
    fn offer_back(&mut self, r: u32, out: &mut Out) {
        if !self.draws.on {
            return;
        }
        let Some(p) = self.peers.get(r as usize).copied() else { return };
        if p.flags & UP == 0 || self.sigs_of(r, &p).iter().any(|s| self.sigs.get(*s as usize).is_some_and(|x| x.waiting != 0)) {
            return;
        }
        let Some(view) = self.view(RunnerId(r)) else { return };
        if view.iter().all(|v| *v == 0) {
            return;
        }
        let c = self.cold.get(r as usize).copied().unwrap_or_default();
        let word = Word { epoch: p.epoch(), whole: false, cpu: u64::from(p.inflight), rest: c.inflight_rest, speed: c.speed, slowness: c.slowness, disk: c.disk, net: c.net, measured: c.measured, wants: false };
        self.apply(r, &word, out);
        out.to.push((RunnerId(r), ToRunner::Release { owner: self.id, epoch: p.epoch(), amount: view }));
    }
}

// Learned wait weights at the owner (docs/lb.md "Learned wait weights", src/lb/weights.rs).
impl Owner {
    /// Learned wait weights on or off (off until set): a run that finds no room waits at members
    /// drawn in proportion to one weight per runner, learned as runs wait (Lattanzi et al.,
    /// SODA 2020, Algorithm 1), from `seed`'s generator; learning starts again from the weights
    /// as they are.
    pub fn set_weights(&mut self, on: bool, seed: u64) {
        self.weights.on = on;
        self.weights.begin();
        if !self.draws.on {
            self.draws.rng = seed;
        }
    }

    /// Runner `r`'s weight is predicted to be `w` (the shell's, from history): its phase starts
    /// again.
    pub fn set_weight(&mut self, r: RunnerId, w: u64) {
        self.weights.set(r.0, w);
    }

    /// Runner `r`'s weight now (its CPU budget until one is set or learned).
    pub fn weight(&self, r: RunnerId) -> u64 {
        self.weights.weight(r.0, self.cold.get(r.0 as usize).map_or(0, |c| c.budget[0]))
    }

    /// Why this owner stopped drawing by its weights in this epoch, if it did: the predictions
    /// weren't helping, and its places are the nearest to fitting again (drawn uniformly under
    /// tokens) until T next doubles.
    pub fn fell_back(&self) -> Option<FellBack> {
        self.weights.fell_back
    }

    /// Learning's T now, and how many times it doubled ([`super::weights`]).
    pub fn weights_t(&self) -> (u64, u32) {
        self.weights.t()
    }

    /// Signature `sig`'s members, each with its CPU budget, in `eligible`. O(members).
    fn eligible_of(&mut self, sig: u32) {
        self.eligible.clear();
        let Some(s) = self.sigs.get(sig as usize) else { return };
        let cold = &self.cold;
        self.eligible.extend(s.ix.members().map(|r| (r, cold.get(r as usize).map_or(0, |c| c.budget[0]))));
    }

    /// A run needing `need` of signature `sig` waits for the first time: Algorithm 1's step for
    /// it, its size its CPU need, its eligible machines the signature's members, in a fleet of
    /// the runners this owner knows. O(runners).
    fn learn(&mut self, sig: u32, need: &Amounts) {
        self.eligible_of(sig);
        let (mut m, mut fleet) = (0u32, 0u64);
        for (p, c) in self.peers.iter().zip(&self.cold) {
            if p.flags & KNOWN != 0 {
                m = m.saturating_add(1);
                fleet = fleet.saturating_add(c.budget[0]);
            }
        }
        self.weights.waited(sig, need[0], &self.eligible, fleet, m);
    }
}

// Joint placements at the owner (docs/lb.md "The auction", src/lb/auction.rs).
impl Owner {
    /// The integer auction on or off for [`Owner::ask_batch`] (off: one at a time, each run to
    /// its cheapest member that holds it, the rule it is measured against).
    pub fn set_auction(&mut self, on: bool) {
        self.auction = on;
    }

    /// Runner `r`'s per-core speed as its word last said it (0: not measured), for the costs
    /// joint placements are given ([`super::auction::expected_finish_ms`]).
    pub fn speed_of(&self, r: RunnerId) -> u32 {
        self.cold.get(r.0 as usize).map_or(0, |c| c.speed)
    }

    /// Runner `r`'s advertised slowness in `1/1024` units ([`SPEED_ONE`]: `0` = unmeasured/1.0x,
    /// `1024` = calm measured 1.0x, `> 1024` = slowed or over local headroom budget), read lock-free
    /// from its newest word.
    pub fn slowness_of(&self, r: RunnerId) -> u32 {
        self.cold.get(r.0 as usize).map_or(0, |c| c.slowness)
    }

    /// Runner `r`'s key multiplier as the kernel keeps it: [`SCALE`] times its per-core speed
    /// over its per-core slowness under contention, folded in as its word said them (each
    /// measured by its `Runner::measure`; [`SCALE`], the reference's, while neither is or it isn't
    /// known). Its key, its narrow order and its CPU time read it, and the costs joint
    /// placements are given ([`super::auction::finish_at`]).
    pub fn multiplier(&self, r: RunnerId) -> u32 {
        self.peers.get(r.0 as usize).filter(|p| p.flags & KNOWN != 0).map_or(SCALE, |p| p.scale)
    }

    /// Signature `sig`'s members whose view holds `need` now, each with how many whole needs it
    /// holds (at most `n`).
    fn slots_for(&self, sig: u32, need: &Amounts, n: usize) -> Vec<(u32, u32)> {
        let Some(s) = self.sigs.get(sig as usize) else { return Vec::new() };
        let cap = u32::try_from(n).unwrap_or(u32::MAX);
        let mut v = Vec::new();
        for r in s.ix.members() {
            let Some(view) = self.view(RunnerId(r)) else { continue };
            let k = view.iter().zip(need).map(|(v, n)| if *n == 0 { u64::MAX } else { v / n }).min().unwrap_or(0);
            let k = u32::try_from(k).unwrap_or(u32::MAX).min(cap);
            if k > 0 {
                v.push((r, k));
            }
        }
        v
    }

    /// Where `n` runs of `need` of signature `sig` would go together, at the least total `cost`
    /// (run `i`'s expected finish at a runner, an integer; none: not there), over what members'
    /// views hold now: all of them or none (a gang starts whole or not at all). Decides nothing:
    /// holding each member's room and starting them together is the caller's.
    pub fn place_jointly(&self, sig: SigId, need: &Amounts, n: usize, cost: impl Fn(usize, RunnerId) -> Option<u64>) -> Option<Vec<RunnerId>> {
        let slots = self.slots_for(sig.0, need, n);
        let ks: Vec<u32> = slots.iter().map(|(_, k)| *k).collect();
        let at = |c: usize| slots.get(c).map(|(r, _)| RunnerId(*r));
        let a = if self.auction { super::auction::assign(n, &ks, |i, c| at(c).and_then(|r| cost(i, r))) } else { super::auction::greedy(n, &ks, |i, c| at(c).and_then(|r| cost(i, r))) }?;
        a.of.iter().map(|c| at(*c)).collect()
    }

    /// Decides `n` runs of `need` of signature `sig` together: with the auction on, the least
    /// total `cost` over what members' views hold; off, one at a time, each to its cheapest member
    /// that holds it. As many as the views hold start (the first in the batch's order); the rest
    /// are asked one at a time, and wait. Starts go in `starts`, runs that wait in `waits`.
    #[allow(clippy::too_many_arguments)]
    pub fn ask_batch(&mut self, sig: SigId, need: Amounts, n: usize, cost: impl Fn(usize, RunnerId) -> Option<u64>, starts: &mut Vec<(RunnerId, Start)>, waits: &mut Vec<Handle>, out: &mut Out) -> Result<(), Refused> {
        self.flush();
        let slots = self.slots_for(sig.0, &need, n);
        let ks: Vec<u32> = slots.iter().map(|(_, k)| *k).collect();
        let fit = usize::try_from(ks.iter().map(|k| u64::from(*k)).sum::<u64>()).unwrap_or(usize::MAX).min(n);
        let at = |c: usize| slots.get(c).map(|(r, _)| *r);
        let placed = if self.auction { super::auction::assign(fit, &ks, |i, c| at(c).and_then(|r| cost(i, RunnerId(r)))) } else { super::auction::greedy(fit, &ks, |i, c| at(c).and_then(|r| cost(i, RunnerId(r)))) };
        let mut done = 0usize;
        if let Some(a) = placed {
            let cpu_only = !multi(&need);
            for c in a.of {
                let Some(r) = at(c) else { continue };
                let slow = if Run::needs_slow(&need) { self.slow_for(&need)? } else { NIL };
                let Some(run) = self.runs.insert(Run::new(need[0], sig.0, r, STARTING, slow)) else {
                    self.free_slow(slow);
                    return Err(Refused::Full);
                };
                let epoch = self.deduct(r, &need, cpu_only);
                starts.push((RunnerId(r), Start { owner: self.id, run, epoch, need }));
                done += 1;
            }
        }
        for _ in done..n {
            let a = self.ask(sig, need, out)?;
            match a.send {
                Some((r, ToRunner::Start(s))) => starts.push((r, s)),
                _ => waits.push(a.run),
            }
        }
        Ok(())
    }
}
