//! A runner's agent-session updates and terminal output over the channel (docs/wire.md, plan
//! step 4).
//!
//! Each session's updates are the items of a stream of its own, kept until the server has them;
//! each terminal's output is too (its replay, the picture of it now, starts a stream that starts
//! over).
//! After a reconnect they're sent again from where the server says it has them; the whole session
//! is never sent again. A stream starts with the session's snapshot, so a server that has none of
//! it gets the session whole, once (it restarted, or never knew it). A server that has some gets
//! only what it lacks.
//!
//! A stream's name is its key (`s:<session>`, `t:<terminal>`), this runner process's incarnation
//! and the stream's generation: `s:<session>#<boot>.<gen>`. A new process's streams are new, and
//! a stream that starts over (its backlog grew past [`ROOM`], or the server lost what it had) is
//! new too. The server lets go of the one it replaces.
//!
//! A stream's picture goes whole, however large ([`Updates::picture`]): [`ROOM`] and
//! [`TOTAL_ROOM`] bound only the backlog after it. A long session's snapshot is larger than
//! [`ROOM`]; counted against it, its stream went stale while its picture was pushed, started over
//! at the next frame from the server with the same picture, and so on without end: the server
//! never heard from the session again (a stop, a force stop, its inbox's answers), and the runner
//! built the snapshot again at every frame.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use bytes::Bytes;

use super::channel::{Event, Frame, OutItem, Sender, Seq};

/// What one stream keeps unanswered past its picture, at the most. Past it the stream starts over
/// with its picture once the server is back, rather than keep a backlog without end while the
/// server is away.
pub const ROOM: usize = 8 << 20;
/// What all of a runner's non-terminal streams keep unanswered past their pictures together, at the
/// most: past it, the stream an item is pushed to starts over as one past its own room does. Many
/// busy sessions and a long outage never hold more than this (a stream starts over only while the
/// server is there, so an outage holds no new pictures).
pub const TOTAL_ROOM: usize = 64 << 20;
/// Dedicated total room for terminal output streams (`t:*`), isolated from [`TOTAL_ROOM`] so
/// busy harness sessions filling the 64 MiB harness pool can never force a terminal stream stale.
pub const TERM_TOTAL_ROOM: usize = 16 << 20;
/// How long an update sent on a live link waits for its answer before it goes again, at the least
/// (longer while its answers take longer: the channel's RTO, RFC 6298).
pub const PATIENCE: Duration = Duration::from_secs(15);

/// Whether `key` is a terminal stream's key (`t:<session>`).
pub fn is_terminal_key(key: &str) -> bool {
    key.starts_with("t:")
}

/// A session's key: its updates' stream is named for it.
pub fn session_key(id: &str) -> String {
    format!("s:{id}")
}

/// A terminal's key: its output's stream is named for it.
pub fn terminal_key(id: &str) -> String {
    format!("t:{id}")
}

/// The stream a key's items go on: `<key>#<boot>.<gen>`.
pub fn stream_name(key: &str, boot: &str, generation: u32) -> String {
    format!("{key}#{boot}.{generation}")
}

/// The key a stream's name is of (`s:<session>`, `t:<terminal>`).
pub fn key_of(stream: &str) -> Option<&str> {
    stream.rsplit_once('#').map(|(key, _)| key).filter(|k| k.starts_with("s:") || k.starts_with("t:"))
}

/// The session a stream's name is of (`None`: not a session's).
pub fn session_of(stream: &str) -> Option<&str> {
    key_of(stream)?.strip_prefix("s:")
}

/// A runner's session and terminal streams, by key.
pub struct Updates {
    tx: Sender,
    /// What all its non-terminal streams keep unanswered together, at the most.
    total: usize,
    /// Dedicated total budget for terminal streams (`t:*`), isolated from `total`.
    term_total: usize,
    /// This runner process's incarnation.
    boot: String,
    /// Each key's stream generation, once its stream has started.
    generation: BTreeMap<String, u32>,
    /// Keys whose stream starts over at the next chance (a new generation, its picture first).
    stale: BTreeSet<String>,
    /// Each key's stream's picture: the number of its last item. Until the server has answered it,
    /// on a live link, the stream doesn't start over ([`Updates::take_stale`]).
    pictured: BTreeMap<String, Seq>,
    /// Each stream's newest state not pushed yet, its frames: held while the last one pushed waits
    /// for its answer ([`Updates::push_state`]).
    held: BTreeMap<String, Vec<Bytes>>,
    /// Each stream's last state pushed: the number of its last frame (answered once that is).
    in_flight: BTreeMap<String, Seq>,
    /// Keys whose stream ends once its last items (a `Closed`, a `TermExit`) are answered.
    closing: BTreeSet<String>,
}

impl Updates {
    pub fn new(boot: impl Into<String>) -> Self {
        Self::with(boot, ROOM, PATIENCE)
    }

    pub fn with(boot: impl Into<String>, room: usize, patience: Duration) -> Self {
        Self::bounded(boot, room, TOTAL_ROOM, patience)
    }

    /// Streams of `room` bytes each, `total` together (and a dedicated terminal budget up to
    /// [`TERM_TOTAL_ROOM`], capped at `total` when a smaller bound is requested).
    pub fn bounded(boot: impl Into<String>, room: usize, total: usize, patience: Duration) -> Self {
        Self {
            tx: Sender::new(room, patience),
            total,
            term_total: total.min(TERM_TOTAL_ROOM),
            boot: boot.into(),
            generation: BTreeMap::new(),
            stale: BTreeSet::new(),
            pictured: BTreeMap::new(),
            held: BTreeMap::new(),
            in_flight: BTreeMap::new(),
            closing: BTreeSet::new(),
        }
    }

    /// Whether `key`'s stream is currently marked stale and waiting to restart with its picture.
    pub fn is_stale(&self, key: &str) -> bool {
        self.stale.contains(key)
    }

    /// Re-marks a started stream as stale (e.g., if an off-shard async replay was aborted by a
    /// disconnect before it could push its picture) so the next reconnect restarts it cleanly.
    pub fn mark_stale(&mut self, key: &str) {
        if self.started(key) {
            self.stale.insert(key.to_owned());
            self.pictured.remove(key);
        }
    }

    /// Whether the dedicated terminal pool (`t:*`) currently has backlog room below `term_total`.
    pub fn term_has_room(&self) -> bool {
        self.tx.backlog_where(is_terminal_key) < self.term_total
    }

    /// The stream `key`'s items go on now.
    pub fn stream(&self, key: &str) -> String {
        stream_name(key, &self.boot, self.generation.get(key).copied().unwrap_or(0))
    }

    /// Whether `key`'s stream has started (its picture went first).
    pub fn started(&self, key: &str) -> bool {
        self.generation.contains_key(key)
    }

    /// Starts `key`'s stream, or starts it over under its next generation: the caller pushes its
    /// picture next (a session's snapshot, a terminal's replay: [`Updates::picture`]), then its
    /// items as they come ([`Updates::push`]).
    pub fn start(&mut self, key: &str) {
        let next = match self.generation.get(key) {
            Some(g) => {
                self.tx.drop_stream(&stream_name(key, &self.boot, *g));
                g.saturating_add(1)
            }
            None => 0,
        };
        self.generation.insert(key.to_owned(), next);
        self.stale.remove(key);
        self.closing.remove(key);
        self.pictured.remove(key);
        // Its picture holds the state as it is now.
        self.held.remove(key);
        self.in_flight.remove(key);
    }

    /// Backlog bytes currently held for `key`'s pool (`t:*` terminals vs non-terminal sessions)
    /// and that pool's total byte limit.
    fn pool_usage(&self, key: &str) -> (usize, usize) {
        if is_terminal_key(key) {
            (self.tx.backlog_where(is_terminal_key), self.term_total)
        } else {
            (self.tx.backlog_where(|s| !is_terminal_key(s)), self.total)
        }
    }

    /// One item of `key` that's kept elsewhere until the server has it (a session's mail flow: its
    /// journal, which a replay sends again), so a stream that has no room for it goes on without
    /// it rather than start over. False when it wasn't taken: not started, starting over, or no
    /// room (its stream's or all of them together). 2026-11-12: a replay of a session's journal
    /// larger than its stream's room filled it before any of it went, the stream started over,
    /// its start asked for the replay again, and so on without end: its snapshot made again and
    /// sent about once a second, for hours.
    pub fn push_kept(&mut self, key: &str, body: impl Into<Bytes>) -> bool {
        let body = body.into();
        let (used, cap) = self.pool_usage(key);
        if !self.started(key) || self.stale.contains(key) || used.saturating_add(body.len()) > cap {
            return false;
        }
        let stream = self.stream(key);
        self.tx.push(&stream, body).is_ok()
    }

    /// One item of `key` (its bytes: an encoded `AgentMsg`). False when its stream isn't taking
    /// items: not started, starting over, or full (then it starts over later, its picture first,
    /// and this item is in that picture).
    pub fn push(&mut self, key: &str, body: impl Into<Bytes>) -> bool {
        self.push_seq(key, body.into()).is_some()
    }

    /// [`Updates::push`] of what ends or starts the stream's timeline over (a session closed, a
    /// reset): a state held for it goes first, so no state of it comes after.
    pub fn push_after_state(&mut self, key: &str, body: impl Into<Bytes>) -> bool {
        if let Some(frames) = self.held.remove(key)
            && !self.push_state_now(key, frames)
        {
            return false;
        }
        self.push(key, body)
    }

    /// A state of `key`'s session (its frames, one or more): pushed now, unless the last one pushed
    /// still waits for its answer; then held, a newer taking its place, and pushed once that's
    /// answered ([`Updates::poll`]). A state is the session whole as it stands, so one held for a
    /// newer is never missed; what comes in meanwhile (its events, its words) goes on before it. A
    /// stream behind a slow server holds one state then, not one a flush, a busy session's states
    /// being most of what it sends. False as [`Updates::push`] is.
    pub fn push_state(&mut self, key: &str, frames: Vec<Vec<u8>>) -> bool {
        if !self.started(key) || self.stale.contains(key) {
            return false;
        }
        let frames: Vec<Bytes> = frames.into_iter().map(Bytes::from).collect();
        if self.state_waits(key) {
            self.held.insert(key.to_owned(), frames);
            return true;
        }
        self.push_state_now(key, frames)
    }

    /// Whether `key`'s last state pushed is still waiting for its answer.
    fn state_waits(&self, key: &str) -> bool {
        self.in_flight.get(key).is_some_and(|seq| *seq > self.tx.answered_through(&self.stream(key)))
    }

    fn push_state_now(&mut self, key: &str, frames: Vec<Bytes>) -> bool {
        let mut last = None;
        for body in frames {
            match self.push_seq(key, body) {
                Some(seq) => last = Some(seq),
                None => return false,
            }
        }
        if let Some(seq) = last {
            self.in_flight.insert(key.to_owned(), seq);
        }
        true
    }

    /// [`Updates::push`], with the item's number when it took it.
    fn push_seq(&mut self, key: &str, body: Bytes) -> Option<Seq> {
        if !self.started(key) || self.stale.contains(key) {
            return None;
        }
        let stream = self.stream(key);
        let (used, cap) = self.pool_usage(key);
        let over = used.saturating_add(body.len()) > cap;
        match (!over).then(|| self.tx.push(&stream, body)) {
            Some(Ok(seq)) => Some(seq),
            _ => {
                self.stale.insert(key.to_owned());
                // Kept while the server takes its picture (its answer is what lets it start over);
                // else let go of, as nothing of it will be sent again.
                if !self.picture_waits(key) {
                    self.tx.drop_stream(&stream);
                }
                self.held.remove(key);
                self.in_flight.remove(key);
                None
            }
        }
    }

    /// Whether `key`'s stream waits for the server to answer its picture: the link is up, and the
    /// server hasn't answered through the picture's last item yet.
    fn picture_waits(&self, key: &str) -> bool {
        let stream = self.stream(key);
        self.tx.up() && self.tx.sends(&stream) && self.pictured.get(key).is_some_and(|last| *last > self.tx.answered_through(&stream))
    }

    /// One item of `key`'s picture, pushed after [`Updates::start`] and before its other items: it
    /// goes whatever the stream's room and the total, which bound what comes after the picture (a
    /// picture larger than the room went stale as it was pushed, every time). False when its stream
    /// isn't taking items: not started, or starting over.
    pub fn picture(&mut self, key: &str, body: impl Into<Bytes>) -> bool {
        if !self.started(key) || self.stale.contains(key) {
            return false;
        }
        let stream = self.stream(key);
        let seq = self.tx.push_picture(&stream, body.into());
        self.pictured.insert(key.to_owned(), seq);
        true
    }

    /// The session closed, the terminal exited: its stream ends immediately if nothing waits to be
    /// answered, else once what it has left is answered.
    pub fn closing(&mut self, key: &str) {
        if !self.started(key) {
            return;
        }
        self.stale.remove(key);
        if self.tx.pending(&self.stream(key)).is_empty() {
            self.tx.drop_stream(&self.stream(key));
            self.closing.remove(key);
            self.generation.remove(key);
            self.pictured.remove(key);
            self.held.remove(key);
            self.in_flight.remove(key);
        } else {
            self.closing.insert(key.to_owned());
        }
    }

    /// Keys whose stream has to start over now, each to be started (and its picture pushed) by the
    /// caller. One whose picture the server hasn't answered yet, on a live link, waits for that
    /// answer, and stays stale meanwhile: a stream that keeps overflowing its room (a server slow to
    /// take a busy session) starts over at the pace the server takes its pictures (the session
    /// whole, megabytes), never with two of them on their way at once, rather than at every frame
    /// from the server, each making the server slower. What it takes in meanwhile is in the picture
    /// it starts with.
    pub fn take_stale(&mut self) -> Vec<String> {
        let (due, waiting): (Vec<String>, Vec<String>) = std::mem::take(&mut self.stale).into_iter().partition(|key| !self.picture_waits(key));
        self.stale = waiting.into_iter().collect();
        due
    }

    /// A frame from the server for this side's streams: its answers, its wants, what it has.
    pub fn on_frame(&mut self, frame: Frame) -> Vec<Event> {
        let events = self.tx.on_frame(frame);
        for e in &events {
            // The server has less of a stream than it had answered: it lost it (a restart). The
            // session starts over, whole, once.
            if let Event::Regressed { stream, .. } = e
                && let Some(key) = key_of(stream)
                && self.stream(key) == *stream
            {
                self.stale.insert(key.to_owned());
                self.pictured.remove(key);
            }
        }
        // A closed session's stream, an exited terminal's, all answered, is done with.
        let done: Vec<String> = self.closing.iter().filter(|k| self.tx.pending(&self.stream(k)).is_empty()).cloned().collect();
        for key in done {
            self.tx.drop_stream(&self.stream(&key));
            self.closing.remove(&key);
            self.generation.remove(&key);
            self.pictured.remove(&key);
            self.held.remove(&key);
            self.in_flight.remove(&key);
        }
        events
    }

    /// The items to send now, carrying zero-copy [`Bytes`]: a state held behind one answered since goes first.
    pub fn poll_items(&mut self, now: Instant) -> Vec<OutItem> {
        let ready: Vec<String> = self.held.keys().filter(|k| !self.state_waits(k)).cloned().collect();
        for key in ready {
            if let Some(frames) = self.held.remove(&key) {
                self.push_state_now(&key, frames);
            }
        }
        self.tx.poll_items(now)
    }

    /// The frames to send now: a state held behind one answered since goes first.
    pub fn poll(&mut self, now: Instant) -> Vec<Frame> {
        self.poll_items(now).into_iter().map(OutItem::into_frame).collect()
    }

    /// When [`Updates::poll`] next has something to send on its own clock: a held state free to go
    /// (now), else what its channel's sender next has due (`channel::Sender::due`). The runner's
    /// loop arms this, never a tick (goal 9).
    pub fn due(&self, now: Instant) -> Option<Instant> {
        if self.held.keys().any(|k| !self.state_waits(k)) {
            return Some(now);
        }
        self.tx.due(now)
    }

    /// The link went down: what was on it goes again once the server says what it has. A stale
    /// stream kept while its picture went lets go of it: it starts over once the server is back.
    pub fn down(&mut self) {
        self.tx.down();
        for key in &self.stale {
            self.tx.drop_stream(&stream_name(key, &self.boot, self.generation.get(key).copied().unwrap_or(0)));
        }
    }

    /// Updates sent and not yet answered, over every stream.
    pub fn unanswered(&self) -> usize {
        self.tx.unanswered()
    }
}

#[cfg(test)]
mod tests {
    use super::super::channel::{Arrival, Receiver};
    use super::*;

    /// The server's side, as `crate::wire::link` keeps it: what it has of each stream, and the
    /// mirror the items build (the bodies in the order they were taken).
    struct Server {
        rx: Receiver,
        mirror: BTreeMap<String, Vec<Vec<u8>>>,
        taken_bytes: usize,
    }

    impl Server {
        fn new() -> Self {
            Self { rx: Receiver::new(), mirror: BTreeMap::new(), taken_bytes: 0 }
        }

        fn take(&mut self, frames: Vec<Frame>) -> Vec<Frame> {
            let mut back = Vec::new();
            for f in frames {
                let Frame::Item { stream, seq, low, body } = f else { continue };
                match self.rx.on_item(&stream, seq, low, Instant::now()) {
                    Arrival::Take(_) => {
                        self.taken_bytes += body.len();
                        let session = session_of(&stream).unwrap_or_default().to_owned();
                        // A stream's first item is its snapshot's: the mirror starts over.
                        if seq == 1 {
                            self.mirror.insert(session.clone(), Vec::new());
                        }
                        self.mirror.entry(session).or_default().push(body);
                        back.push(self.rx.took(&stream, seq));
                    }
                    Arrival::Answered(Some(a)) | Arrival::Gap(a) => back.push(a),
                    Arrival::Answered(None) => {}
                }
            }
            back
        }
    }

    fn update(n: usize) -> Vec<u8> {
        format!("{{\"type\":\"events\",\"n\":{n}}}").into_bytes()
    }

    /// The runner: a session streaming `count` updates, its snapshot (`snapshot` updates) first.
    fn start(u: &mut Updates, key: &str, snapshot: usize) {
        u.start(key);
        for n in 0..snapshot {
            assert!(u.picture(key, format!("snap {n}").into_bytes()));
        }
    }

    #[test]
    fn a_cut_link_sends_only_the_gap_after_it() {
        let base = Instant::now();
        let mut u = Updates::with("boot1", ROOM, PATIENCE);
        let mut s = Server::new();
        start(&mut u, "s:x", 50);
        for a in s.take(Vec::new()) {
            u.on_frame(a);
        }
        u.on_frame(s.rx.have());
        let mut session: Vec<Vec<u8>> = (0..50).map(|n| format!("snap {n}").into_bytes()).collect();
        // Streaming, the link up.
        for n in 0..100 {
            assert!(u.push("s:x", update(n)));
            session.push(update(n));
        }
        for a in s.take(u.poll(base)) {
            u.on_frame(a);
        }
        assert_eq!(s.mirror.get("x"), Some(&session));
        // The link drops for thirty seconds while it goes on streaming; what was in flight is lost.
        for n in 100..130 {
            u.push("s:x", update(n));
            session.push(update(n));
        }
        let _lost = u.poll(base + Duration::from_secs(1));
        u.down();
        for n in 130..400 {
            u.push("s:x", update(n));
            session.push(update(n));
        }
        let before = s.taken_bytes;
        // Back: the server says what it has; only what it lacks comes, once.
        u.on_frame(s.rx.have());
        let sent = u.poll(base + Duration::from_secs(31));
        let sent_bytes: usize = sent.iter().map(|f| if let Frame::Item { body, .. } = f { body.len() } else { 0 }).sum();
        for a in s.take(sent) {
            u.on_frame(a);
        }
        assert_eq!(s.mirror.get("x"), Some(&session), "the mirror equals the session");
        let gap: usize = (100..400).map(|n| update(n).len()).sum();
        assert_eq!(s.taken_bytes - before, gap, "the server took only the gap");
        assert!(sent_bytes <= gap + 1024, "sent {sent_bytes} bytes after the reconnect for a gap of {gap}");
        assert_eq!(u.unanswered(), 0);
    }

    #[test]
    fn a_server_that_restarted_gets_the_session_whole_once() {
        let base = Instant::now();
        let mut u = Updates::with("boot1", ROOM, PATIENCE);
        let mut s = Server::new();
        start(&mut u, "s:x", 3);
        u.on_frame(s.rx.have());
        for n in 0..5 {
            u.push("s:x", update(n));
        }
        for a in s.take(u.poll(base)) {
            u.on_frame(a);
        }
        // The server restarts: it has nothing of the stream, short of what it had answered.
        let mut fresh = Server::new();
        u.down();
        u.on_frame(fresh.rx.have());
        let stale = u.take_stale();
        assert_eq!(stale, vec!["s:x".to_owned()]);
        // Its next generation starts with the snapshot, which holds what the session is now.
        start(&mut u, "s:x", 8);
        assert_eq!(u.stream("s:x"), "s:x#boot1.1");
        for a in fresh.take(u.poll(base)) {
            u.on_frame(a);
        }
        assert_eq!(fresh.mirror.get("x").map(Vec::len), Some(8));
        assert_eq!(u.unanswered(), 0);
    }

    #[test]
    fn a_backlog_past_its_room_starts_over_with_a_snapshot() {
        let mut u = Updates::with("boot1", 64, PATIENCE);
        start(&mut u, "s:x", 1);
        // Away, the backlog grows past the room: the stream gives up, keeping nothing.
        let mut taken = 0;
        while u.push("s:x", vec![0; 16]) {
            taken += 1;
        }
        assert!(taken < 10);
        assert!(!u.push("s:x", vec![0; 16]), "a stale stream takes nothing more");
        assert_eq!(u.take_stale(), vec!["s:x".to_owned()]);
        assert_eq!(u.unanswered(), 0, "what it kept went with it");
        start(&mut u, "s:x", 1);
        assert!(u.push("s:x", vec![0; 16]));
    }

    /// 2026-11-12: a session's mail journal replayed into a stream without room for it made the
    /// stream start over, and its start asked for the replay again, without end. What's kept
    /// elsewhere (`push_kept`) is refused when there's no room, its stream going on: it takes no
    /// more until answers make room, never starts over for it, and takes its other items as before.
    #[test]
    fn kept_items_past_the_room_leave_the_stream_going() {
        let base = Instant::now();
        let mut u = Updates::with("boot1", 64, PATIENCE);
        let mut s = Server::new();
        start(&mut u, "s:x", 1);
        u.on_frame(s.rx.have());
        for a in s.take(u.poll(base)) {
            u.on_frame(a);
        }
        let stream = u.stream("s:x");
        let mut kept = 0;
        while u.push_kept("s:x", vec![0; 16]) {
            kept += 1;
            assert!(kept < 10, "the room bounds what's kept");
        }
        assert!(kept > 0);
        assert!(u.take_stale().is_empty(), "no room for a kept item starts nothing over");
        assert_eq!(u.stream("s:x"), stream, "the same stream goes on");
        // Answered, there's room again.
        for a in s.take(u.poll(base)) {
            u.on_frame(a);
        }
        assert!(u.push_kept("s:x", vec![0; 16]));
        assert!(u.take_stale().is_empty());
    }

    /// A session whose snapshot is larger than a stream's room (a long Codex session's was 10 to
    /// 16 MB against 8 MiB): its stream starts over with all of it, and the server gets it whole.
    /// Counted against the room, the picture went stale as it was pushed, and the stream started
    /// over at each frame from the server with the same picture, the server never hearing from the
    /// session again.
    #[test]
    fn a_snapshot_larger_than_the_room_starts_its_stream_over_once() {
        let base = Instant::now();
        let mut u = Updates::with("boot1", 64, PATIENCE);
        let mut s = Server::new();
        start(&mut u, "s:x", 1);
        u.on_frame(s.rx.have());
        // The server has its picture; then its backlog passes its room while the server doesn't
        // answer: it starts over.
        for a in s.take(u.poll(base)) {
            u.on_frame(a);
        }
        while u.push("s:x", vec![0; 16]) {}
        assert_eq!(u.take_stale(), vec!["s:x".to_owned()]);
        // Its snapshot now is ten times the room.
        let mut session: Vec<Vec<u8>> = (0..40).map(|n| format!("snapshot part {n:02}").into_bytes()).collect();
        u.start("s:x");
        for part in &session {
            assert!(u.picture("s:x", part.clone()), "a picture always goes");
        }
        // What follows the picture has the room to itself, the picture not answered yet.
        assert!(u.push("s:x", update(0)));
        session.push(update(0));
        for a in s.take(u.poll(base)) {
            u.on_frame(a);
        }
        assert!(u.take_stale().is_empty(), "it doesn't start over again");
        assert_eq!(s.mirror.get("x"), Some(&session), "the server has the session whole");
        assert_eq!(u.unanswered(), 0);
    }

    /// Other streams' pictures don't count against the total: only backlogs do.
    #[test]
    fn the_total_bounds_backlogs_not_pictures() {
        let mut u = Updates::bounded("boot1", 1 << 20, 100, PATIENCE);
        u.start("s:a");
        assert!(u.picture("s:a", vec![0; 500]));
        start(&mut u, "s:b", 0);
        assert!(u.push("s:b", vec![0; 60]), "a's picture leaves b the total");
        assert!(u.push("s:a", vec![0; 30]));
        // Together past the total: the one pushed to starts over.
        assert!(!u.push("s:b", vec![0; 30]));
        assert_eq!(u.take_stale(), vec!["s:b".to_owned()]);
    }

    #[test]
    fn all_streams_together_keep_no_more_than_their_total() {
        let mut u = Updates::bounded("boot1", 1 << 20, 100, PATIENCE);
        start(&mut u, "s:a", 0);
        start(&mut u, "s:b", 0);
        assert!(u.push("s:a", vec![0; 60]));
        // b's own room is ample, but together they'd pass the total: b starts over.
        assert!(!u.push("s:b", vec![0; 60]));
        assert_eq!(u.take_stale(), vec!["s:b".to_owned()]);
        assert!(u.push("s:a", vec![0; 30]), "a goes on within the total");
    }

    /// A state waits behind the last one pushed until that's answered, a newer taking its place:
    /// what comes meanwhile goes on before it, the server gets the newest state once the last is
    /// answered, and none of those in between. What ends the stream sends the one held first.
    #[test]
    fn a_state_waits_behind_its_last_and_only_the_newest_goes() {
        let base = Instant::now();
        let mut u = Updates::with("boot1", ROOM, PATIENCE);
        let mut s = Server::new();
        let state = |n: u32| format!("state {n}").into_bytes();
        start(&mut u, "s:x", 1);
        u.on_frame(s.rx.have());
        assert!(u.push_state("s:x", vec![state(1)]));
        let sent = u.poll(base);
        // While it waits for its answer: an event, two states (the second in the first's place),
        // another event.
        assert!(u.push("s:x", update(10)));
        assert!(u.push_state("s:x", vec![state(2)]));
        assert!(u.push_state("s:x", vec![state(3), state(30)]));
        assert!(u.push("s:x", update(11)));
        let sent: Vec<Frame> = sent.into_iter().chain(u.poll(base)).collect();
        for a in s.take(sent) {
            u.on_frame(a);
        }
        // Answered: the newest state goes, whole.
        for a in s.take(u.poll(base)) {
            u.on_frame(a);
        }
        let want = vec![b"snap 0".to_vec(), state(1), update(10), update(11), state(3), state(30)];
        assert_eq!(s.mirror.get("x"), Some(&want));
        // One pushed with nothing waiting goes at once; one behind it, before what ends the stream.
        assert!(u.push_state("s:x", vec![state(4)]));
        assert!(u.push_state("s:x", vec![state(5)]));
        assert!(u.push_after_state("s:x", b"closed".to_vec()));
        for a in s.take(u.poll(base)) {
            u.on_frame(a);
        }
        let got = s.mirror.get("x").cloned().unwrap_or_default();
        assert_eq!(got.get(want.len()..), Some([state(4), state(5), b"closed".to_vec()].as_slice()));
        assert_eq!(u.unanswered(), 0);
    }

    /// A stream that goes stale again before the server has answered the picture it started with
    /// (a server slow to take a busy session) starts over once it has: never two of a session's
    /// pictures (the session whole, megabytes) on their way to a slow server at once. Gone stale
    /// while its link is down, it starts over as soon as the server is back.
    #[test]
    fn a_stream_starts_over_again_only_once_the_server_has_its_last_picture() {
        let base = Instant::now();
        let mut u = Updates::with("boot1", 64, PATIENCE);
        let mut s = Server::new();
        start(&mut u, "s:x", 1);
        u.on_frame(s.rx.have());
        let picture = u.poll(base);
        while u.push("s:x", vec![0; 16]) {}
        assert!(u.take_stale().is_empty(), "its picture isn't answered yet");
        assert!(u.unanswered() > 0, "it goes on taking its picture");
        for a in s.take(picture) {
            u.on_frame(a);
        }
        assert_eq!(u.take_stale(), vec!["s:x".to_owned()], "answered: it starts over");
        start(&mut u, "s:x", 1);
        u.down();
        while u.push("s:x", vec![0; 16]) {}
        assert_eq!(u.unanswered(), 0, "away, what it kept went with it");
        u.on_frame(s.rx.have());
        assert_eq!(u.take_stale(), vec!["s:x".to_owned()], "back: at once");
    }

    #[test]
    fn a_closed_sessions_stream_ends_once_answered() {
        let base = Instant::now();
        let mut u = Updates::with("boot1", ROOM, PATIENCE);
        let mut s = Server::new();
        start(&mut u, "s:x", 1);
        u.on_frame(s.rx.have());
        u.push("s:x", b"closed".to_vec());
        u.closing("s:x");
        for a in s.take(u.poll(base)) {
            u.on_frame(a);
        }
        assert!(!u.started("s:x"), "its stream is done with");
    }

    #[test]
    fn stream_names_say_their_session() {
        assert_eq!(stream_name(&session_key("01ab"), "f00d", 2), "s:01ab#f00d.2");
        assert_eq!(session_of("s:01ab#f00d.2"), Some("01ab"));
        assert_eq!(key_of("t:7#f00d.0"), Some("t:7"));
        assert_eq!(session_of("t:7#f00d.0"), None);
        assert_eq!(key_of("cmd"), None);
    }

    /// Regression: saturating the harness `s:*` `Updates` pool must NEVER starve or mark `t:*`
    /// terminal streams stale, because terminal streams have an isolated `term_total` budget.
    #[test]
    fn terminal_updates_room_is_isolated_from_saturated_harness_pool() {
        let base = Instant::now();
        let mut u = Updates::bounded("boot1", 1 << 20, 100, PATIENCE);
        let s = Server::new();
        start(&mut u, "s:noisy", 0);
        start(&mut u, "t:shell-1", 0);
        u.on_frame(s.rx.have());

        // Saturate the harness total budget completely (60 B queued, next 60 B overflows 100 B cap).
        assert!(u.push("s:noisy", vec![b'h'; 60]));
        assert!(!u.push("s:noisy", vec![b'h'; 60]), "harness pool saturates at its 100 B cap");
        assert!(u.is_stale("s:noisy"));

        // Terminal stream `t:shell-1` has its own isolated 100 B pool (completely separate from the
        // 60 B held by `s:noisy`) and accepts 4 x 25 B = 100 B without ever going stale.
        assert!(!u.is_stale("t:shell-1"), "saturated harness pool must not mark terminal stale");
        for i in 0..4u8 {
            assert!(u.push("t:shell-1", bytes::Bytes::from(vec![i; 25])), "terminal push {i} must succeed");
        }
        assert!(!u.is_stale("t:shell-1"));
        assert_eq!(u.take_stale(), vec!["s:noisy".to_owned()]);
        let items = u.poll_items(base);
        assert_eq!(items.iter().filter(|it| it.stream.starts_with("t:shell-1#")).count(), 4);
    }

    /// Regression: when a terminal stream's own room fills, `push` returns `false`, `is_stale`
    /// reports true, and restarting the stream with a `TermReplay` picture restores live output
    /// (never leaving `t:*` permanently stuck dropping bytes).
    #[test]
    fn terminal_stream_past_its_own_room_marks_stale_and_recovers_with_picture() {
        let base = Instant::now();
        let mut u = Updates::with("boot1", 64, PATIENCE);
        let mut s = Server::new();
        start(&mut u, "t:shell-2", 0);
        u.on_frame(s.rx.have());
        for a in s.take(u.poll(base)) {
            u.on_frame(a);
        }

        // Fill `t:shell-2`'s own 64 B room while unanswered.
        while u.push("t:shell-2", bytes::Bytes::from_static(b"0123456789abcdef")) {}
        assert!(u.is_stale("t:shell-2"));
        assert!(!u.push("t:shell-2", bytes::Bytes::from_static(b"dropped")));
        assert_eq!(u.take_stale(), vec!["t:shell-2".to_owned()]);

        // Caller detects `push == false` / `take_stale`, restarts stream with TermReplay picture.
        u.start("t:shell-2");
        assert!(u.picture("t:shell-2", bytes::Bytes::from_static(b"REPLAY-SCREEN")));
        assert!(!u.is_stale("t:shell-2"));
        assert!(u.push("t:shell-2", bytes::Bytes::from_static(b"live-after-recovery")));
        for a in s.take(u.poll(base)) {
            u.on_frame(a);
        }
        assert_eq!(u.unanswered(), 0);
        assert!(u.term_has_room(), "room restored after server ACKs");

        // Closing an idle terminal (`ServerMsg::TermClose`) frees its stream immediately without leaking.
        u.closing("t:shell-2");
        assert!(!u.started("t:shell-2"), "idle closed terminal stream must be dropped immediately");
    }
}
