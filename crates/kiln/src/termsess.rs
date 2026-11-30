//! Terminal sessions owned by the server, so a shell outlives any one browser: on the server
//! (`local`) or on a machine's agent (`agent:<name>`). Any number of browsers, on any device, can
//! attach to a session at once; output fans out to all of them and input from any of them reaches
//! the shell. Attaching replays recent output, and while a full-screen program (htop, vim, k9s, an
//! AI coding agent) owns the screen, a snapshot of that screen rendered by a server-side terminal
//! emulator, so a new device picks up exactly where the session is. A session ends when its shell
//! exits, when it is closed, or after it has sat with nobody attached for the idle limit.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::FutureExt as _;
use parking_lot::Mutex;
use serde::Serialize;

use crate::hub::{Hub, TermOut};
use crate::rcu::Rcu;
use crate::proto::{LANE_TERM, ServerMsg};
use crate::rt::Shutdown;

/// Raw output kept per session for replay on attach; and the most of its live frames' bytes kept for
/// a slow viewer (goal 11, plan 01a1a87b2e56 step 3: `crate::memory::owners::TERMINAL_FEEDS`): one that
/// falls further behind is repainted from this backlog, which costs it less than catching up would.
const BACKLOG_BYTES: usize = 256 * 1024;
/// An exited session stays listed this long, so attached devices can show how it ended.
const EXITED_LINGER: Duration = Duration::from_secs(60);
/// Live frames buffered per attached client before a slow one starts losing the oldest (or past
/// [`BACKLOG_BYTES`] of them).
const FANOUT: usize = 1024;

/// What attached clients receive.
#[derive(Clone, Debug)]
pub enum Frame {
    Data(Bytes),
    Exit { code: Option<i32>, error: Option<String> },
    /// The session's size changed. Every view draws at exactly this size, so a program's
    /// cursor-addressed redraws line up on every device.
    Size { cols: u16, rows: u16 },
}

/// A frame's place and its bytes, as its session's ring keeps it for its viewers (goal 11, plan
/// 01a1a87b2e56 step 3).
impl crate::memory::queue::Weigh for Frame {
    fn weight(&self) -> usize {
        size_of::<Self>().saturating_add(match self {
            Frame::Data(d) => d.len(),
            Frame::Exit { error, .. } => error.as_ref().map_or(0, String::capacity),
            Frame::Size { .. } => 0,
        })
    }
}

/// What attached clients send.
#[derive(Debug)]
pub enum Input {
    Data(Vec<u8>),
    Resize { cols: u16, rows: u16 },
}

/// A session as the API lists it.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(rename = "TerminalSessionInfo"))]
pub struct Info {
    pub id: String,
    pub target: String,
    pub command: Option<String>,
    /// The window title the program set (OSC 0/2), if any.
    pub title: String,
    /// The name a person gave it, if any (shown over the title).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub name: Option<String>,
    pub created_at: i64,
    pub attached: usize,
    pub cols: u16,
    pub rows: u16,
    pub idle_seconds: u64,
    pub exited: bool,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
}

/// Bounded timeout for awaiting `TermOpen` / `JobTerminalOpen` ACK from a runner before retrying
/// once or surfacing an explicit error to the viewer (never 30 s, never silently swallowed).
const TERM_OPEN_WITHIN: Duration = Duration::from_secs(10);
/// Bounded timeout for spawning a local PTY shell off-shard.
const LOCAL_SPAWN_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum plain-text backlog size materialized inline on a shard without a blocking-pool hop.
const INLINE_REPLAY_BYTES: usize = 4096;

/// Persistent DEC/xterm input and screen modes tracked across backlog trim boundaries so a
/// trimmed shell or full-screen TUI never loses bracketed paste, app cursor, mouse reporting, or
/// alternate-screen state when reattaching after >256 KiB of output.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct ModeFlags(u16);

impl ModeFlags {
    const ALT_SCREEN: u16 = 1 << 0;
    const APP_CURSOR: u16 = 1 << 1;
    const APP_KEYPAD: u16 = 1 << 2;
    const MOUSE_X10: u16 = 1 << 3;
    const MOUSE_NORMAL: u16 = 1 << 4;
    const MOUSE_BTN: u16 = 1 << 5;
    const MOUSE_ANY: u16 = 1 << 6;
    const MOUSE_UTF8: u16 = 1 << 7;
    const MOUSE_SGR: u16 = 1 << 8;
    const FOCUS_EVENTS: u16 = 1 << 9;
    const BRACKETED_PASTE: u16 = 1 << 10;
    const HIDE_CURSOR: u16 = 1 << 11;

    fn set(&mut self, bit: u16, on: bool) {
        if on {
            self.0 |= bit;
        } else {
            self.0 &= !bit;
        }
    }

    fn has(self, bit: u16) -> bool {
        (self.0 & bit) != 0
    }

    fn alt_screen(self) -> bool {
        self.has(Self::ALT_SCREEN)
    }

    fn apply_private(&mut self, code: u16, set: bool) {
        match code {
            47 | 1047 | 1049 => self.set(Self::ALT_SCREEN, set),
            1 => self.set(Self::APP_CURSOR, set),
            9 => self.set(Self::MOUSE_X10, set),
            1000 => self.set(Self::MOUSE_NORMAL, set),
            1002 => self.set(Self::MOUSE_BTN, set),
            1003 => self.set(Self::MOUSE_ANY, set),
            1004 => self.set(Self::FOCUS_EVENTS, set),
            1005 => self.set(Self::MOUSE_UTF8, set),
            1006 => self.set(Self::MOUSE_SGR, set),
            2004 => self.set(Self::BRACKETED_PASTE, set),
            25 => self.set(Self::HIDE_CURSOR, !set),
            _ => {}
        }
    }

    /// Emits escape sequences that restore all active modes onto a fresh `vt100::Parser`.
    fn emit_prefix(self) -> Vec<u8> {
        let mut out = Vec::new();
        if self.has(Self::ALT_SCREEN) {
            out.extend_from_slice(b"\x1b[?1049h");
        }
        if self.has(Self::APP_CURSOR) {
            out.extend_from_slice(b"\x1b[?1h");
        }
        if self.has(Self::APP_KEYPAD) {
            out.extend_from_slice(b"\x1b=");
        }
        if self.has(Self::MOUSE_X10) {
            out.extend_from_slice(b"\x1b[?9h");
        }
        if self.has(Self::MOUSE_NORMAL) {
            out.extend_from_slice(b"\x1b[?1000h");
        }
        if self.has(Self::MOUSE_BTN) {
            out.extend_from_slice(b"\x1b[?1002h");
        }
        if self.has(Self::MOUSE_ANY) {
            out.extend_from_slice(b"\x1b[?1003h");
        }
        if self.has(Self::MOUSE_UTF8) {
            out.extend_from_slice(b"\x1b[?1005h");
        }
        if self.has(Self::MOUSE_SGR) {
            out.extend_from_slice(b"\x1b[?1006h");
        }
        if self.has(Self::FOCUS_EVENTS) {
            out.extend_from_slice(b"\x1b[?1004h");
        }
        if self.has(Self::BRACKETED_PASTE) {
            out.extend_from_slice(b"\x1b[?2004h");
        }
        if self.has(Self::HIDE_CURSOR) {
            out.extend_from_slice(b"\x1b[?25l");
        }
        out
    }
}

/// Fast SIMD-accelerated streaming scanner for 7-bit ESC (`0x1b`) OSC 0/2 window titles,
/// alternate-screen transitions, and persistent DEC private input modes. Never interprets raw
/// UTF-8 continuation bytes (`0x80..=0xBF`, including `0x9B`/`0x9C`/`0x9D` inside symbols like
/// `✳` or `❯`) as 8-bit C1 controls.
#[derive(Default)]
struct TermScanner {
    state: ScanState,
    title: String,
    modes: ModeFlags,
    saw_esc: bool,
}

#[derive(Default)]
enum ScanState {
    #[default]
    Ground,
    Esc,
    Csi {
        private: bool,
        first: bool,
        param: u16,
        params: [u16; 8],
        len: usize,
    },
    OscCode {
        code: u16,
        saw_digit: bool,
    },
    OscTitle(Vec<u8>),
    OscTitleEsc(Vec<u8>),
    OscIgnore,
    OscIgnoreEsc,
}

impl TermScanner {
    /// Scans `data`, updating `title`, `modes`, and `saw_esc`. Uses SIMD `memchr(0x1b)` in
    /// `Ground` state so plain UTF-8 output scans at memory bandwidth without ever corrupting
    /// multi-byte UTF-8 sequences.
    fn scan(&mut self, data: &[u8]) {
        let mut i = 0;
        while i < data.len() {
            if matches!(self.state, ScanState::Ground) {
                let rest = data.get(i..).unwrap_or_default();
                let Some(rel) = memchr::memchr(0x1b, rest) else {
                    return;
                };
                i = i.saturating_add(rel);
            }
            let Some(&b) = data.get(i) else { break };
            i = i.saturating_add(1);
            self.step(b);
        }
    }

    fn step(&mut self, b: u8) {
        match std::mem::take(&mut self.state) {
            ScanState::Ground => {
                if b == 0x1b {
                    self.saw_esc = true;
                    self.state = ScanState::Esc;
                }
            }
            ScanState::Esc => match b {
                b'[' => self.state = ScanState::Csi { private: false, first: true, param: 0, params: [0; 8], len: 0 },
                b']' => self.state = ScanState::OscCode { code: 0, saw_digit: false },
                b'=' => self.modes.set(ModeFlags::APP_KEYPAD, true),
                b'>' => self.modes.set(ModeFlags::APP_KEYPAD, false),
                b'c' => self.modes = ModeFlags::default(),
                0x1b => self.state = ScanState::Esc,
                _ => {}
            },
            ScanState::Csi { mut private, mut first, mut param, mut params, mut len } => match b {
                b'?' if first => {
                    private = true;
                    first = false;
                    self.state = ScanState::Csi { private, first, param, params, len };
                }
                b'0'..=b'9' => {
                    first = false;
                    param = param.saturating_mul(10).saturating_add(u16::from(b.saturating_sub(b'0')));
                    self.state = ScanState::Csi { private, first, param, params, len };
                }
                b';' => {
                    first = false;
                    if let Some(slot) = params.get_mut(len) {
                        *slot = param;
                        len = len.saturating_add(1);
                    }
                    param = 0;
                    self.state = ScanState::Csi { private, first, param, params, len };
                }
                0x40..=0x7e => {
                    if private && matches!(b, b'h' | b'l') {
                        let set = b == b'h';
                        for p in params.get(..len).unwrap_or_default() {
                            self.modes.apply_private(*p, set);
                        }
                        self.modes.apply_private(param, set);
                    }
                }
                0x1b => self.state = ScanState::Esc,
                0x18 | 0x1a => {}
                _ => {
                    first = false;
                    self.state = ScanState::Csi { private, first, param, params, len };
                }
            },
            ScanState::OscCode { mut code, mut saw_digit } => match b {
                b'0'..=b'9' => {
                    saw_digit = true;
                    code = code.saturating_mul(10).saturating_add(u16::from(b.saturating_sub(b'0')));
                    self.state = ScanState::OscCode { code, saw_digit };
                }
                b';' => {
                    self.state = if saw_digit && (code == 0 || code == 2) { ScanState::OscTitle(Vec::with_capacity(64)) } else { ScanState::OscIgnore };
                }
                0x07 => {}
                0x1b => self.state = ScanState::Esc,
                _ => self.state = ScanState::OscIgnore,
            },
            ScanState::OscTitle(mut buf) => match b {
                0x07 => self.commit_title(&buf),
                0x1b => self.state = ScanState::OscTitleEsc(buf),
                _ => {
                    if buf.len() < 512 {
                        buf.push(b);
                    }
                    self.state = ScanState::OscTitle(buf);
                }
            },
            ScanState::OscTitleEsc(buf) => match b {
                b'\\' => self.commit_title(&buf),
                _ => {
                    self.state = ScanState::Esc;
                    self.step(b);
                }
            },
            ScanState::OscIgnore => match b {
                0x07 => {}
                0x1b => self.state = ScanState::OscIgnoreEsc,
                _ => self.state = ScanState::OscIgnore,
            },
            ScanState::OscIgnoreEsc => match b {
                b'\\' => {}
                _ => {
                    self.state = ScanState::Esc;
                    self.step(b);
                }
            },
        }
    }

    fn commit_title(&mut self, raw: &[u8]) {
        self.title = String::from_utf8_lossy(raw).chars().filter(|c| !c.is_control()).take(120).collect();
    }
}

#[derive(Clone)]
struct Exit {
    code: Option<i32>,
    error: Option<String>,
    at: Instant,
}

#[derive(Clone)]
enum BacklogEntry {
    Data(Bytes),
    Resize { cols: u16, rows: u16 },
}

struct State {
    backlog: VecDeque<BacklogEntry>,
    backlog_bytes: usize,
    /// Terminal dimensions at the beginning of `backlog`, updated when trimmed past a `Resize`.
    init_cols: u16,
    init_rows: u16,
    /// Persistent streaming scanner at the front (trim frontier) of `backlog` so escape sequences
    /// split across adjacent `BacklogEntry::Data` chunks never lose mode/alt-screen transitions.
    front_scanner: TermScanner,
    /// Allocated lazily ONLY when trimming backlog bytes while `alt_screen` is active, preserving
    /// static rows of long-running full-screen TUIs (`vim`/`htop`/`tmux`/Claude Code) past 256 KiB.
    /// Dropped as soon as the trimmed frontier leaves `alt_screen`.
    alt_front_parser: Option<Box<vt100::Parser>>,
    /// The backlog has dropped its oldest bytes at least once (replay then starts at a line).
    trimmed: bool,
    cols: u16,
    rows: u16,
    scanner: TermScanner,
}

/// Snapshot taken under `Session::state` so lazy `vt100` replay runs lock-free (and off-shard).
struct AttachSnapshot {
    entries: Vec<BacklogEntry>,
    init_cols: u16,
    init_rows: u16,
    cols: u16,
    rows: u16,
    modes_at_front: ModeFlags,
    alt_front_base: Option<Vec<u8>>,
    trimmed: bool,
    saw_esc: bool,
}

/// Synchronous point-in-time replay snapshot (cloned `Bytes` refcounts only, zero `vt100` work on
/// the shard) whose `vt100` replay bytes can be built asynchronously off-shard via [`Self::build_replay`].
pub struct ReplaySnapshot {
    snapshot: AttachSnapshot,
    #[cfg(test)]
    vt100_builds: Arc<std::sync::atomic::AtomicU64>,
}

impl ReplaySnapshot {
    /// Materialises replay bytes inline for small plain-text sessions or off-shard on
    /// `crate::rt::blocking` for escaped / large backlogs.
    pub async fn build_replay(self) -> Vec<u8> {
        let needs_blocking = self.snapshot.needs_blocking();
        let run = move || {
            #[cfg(test)]
            let (replay, _) = self.snapshot.build(false, &self.vt100_builds);
            #[cfg(not(test))]
            let (replay, _) = self.snapshot.build(false);
            replay
        };
        if needs_blocking {
            crate::rt::blocking(run).await.unwrap_or_else(|_| crate::termpart::RESET.to_vec())
        } else {
            run()
        }
    }
}

impl AttachSnapshot {
    fn total_data(&self) -> usize {
        self.entries
            .iter()
            .map(|e| match e {
                BacklogEntry::Data(bytes) => bytes.len(),
                BacklogEntry::Resize { .. } => 0,
            })
            .sum()
    }

    fn needs_blocking(&self) -> bool {
        self.saw_esc || self.alt_front_base.is_some() || self.total_data() > INLINE_REPLAY_BYTES
    }

    /// Materialises replay bytes (and optional `Ahead` range for screen-first viewers) lazily,
    /// running `vt100::Parser` only when escape sequences are present in the backlog.
    fn build(self, screen_first: bool, #[cfg(test)] vt100_builds: &std::sync::atomic::AtomicU64) -> (Vec<u8>, Option<Ahead>) {
        let mut replay = crate::termpart::RESET.to_vec();
        let total_data = self.total_data();
        if total_data == 0 && self.alt_front_base.is_none() {
            return (replay, None);
        }
        if !self.saw_esc && self.modes_at_front == ModeFlags::default() && self.alt_front_base.is_none() {
            let mut bytes = Vec::with_capacity(total_data);
            for e in &self.entries {
                if let BacklogEntry::Data(chunk) = e {
                    bytes.extend_from_slice(chunk);
                }
            }
            if self.trimmed
                && let Some(nl) = bytes.iter().take(8192).position(|b| *b == b'\n')
            {
                bytes.drain(..=nl);
            }
            let output = replay.len()..replay.len().saturating_add(bytes.len());
            replay.extend(bytes);
            let ahead = (screen_first && !output.is_empty()).then_some(Ahead { output, rows: self.rows });
            return (replay, ahead);
        }
        #[cfg(test)]
        vt100_builds.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut parser = vt100::Parser::new(self.init_rows, self.init_cols, 0);
        let prefix = self.modes_at_front.emit_prefix();
        if !prefix.is_empty() {
            parser.process(&prefix);
        }
        if let Some(base) = &self.alt_front_base {
            parser.process(base);
        }
        for e in &self.entries {
            match e {
                BacklogEntry::Data(bytes) => parser.process(bytes),
                BacklogEntry::Resize { cols, rows } => parser.screen_mut().set_size(*rows, *cols),
            }
        }
        if parser.screen().size() != (self.rows, self.cols) {
            parser.screen_mut().set_size(self.rows, self.cols);
        }
        let screen = parser.screen();
        let mut ahead = None;
        if screen.alternate_screen() {
            // A full-screen program owns the display: repaint it from the emulator, including its
            // active input modes (mouse/bracketed-paste/app-cursor).
            replay.extend_from_slice(b"\x1b[?1049h\x1b[H\x1b[2J");
            replay.extend(screen.state_formatted());
            replay.extend(screen.cursor_state_formatted());
            replay.extend(screen.input_mode_formatted());
        } else {
            // The shell's recent output ends in exactly the live state; once trimmed, start it
            // at a line boundary so the replay never opens mid escape sequence.
            let mut bytes = Vec::with_capacity(total_data);
            for e in &self.entries {
                if let BacklogEntry::Data(chunk) = e {
                    bytes.extend_from_slice(chunk);
                }
            }
            if self.trimmed
                && let Some(nl) = bytes.iter().take(8192).position(|b| *b == b'\n')
            {
                bytes.drain(..=nl);
            }
            let output = replay.len()..replay.len().saturating_add(bytes.len());
            replay.extend(bytes);
            replay.extend(screen.input_mode_formatted());
            ahead = (screen_first && !output.is_empty()).then_some(Ahead { output, rows: self.rows });
        }
        (replay, ahead)
    }
}

pub struct Session {
    pub id: String,
    pub target: String,
    pub command: Option<String>,
    pub created_at: i64,
    /// Its screen and backlog: taken by its relay for its output (in order) and by its viewers as they
    /// attach or resize it, so a replay and the live output meet with no byte twice or lost. What its list
    /// shows of it, a keystroke and a detach take no lock (goal 5, plan 01a1a59c2aae step 2): the
    /// figures below are atomics and copies kept beside it.
    state: Mutex<State>,
    /// How many are attached.
    attached: std::sync::atomic::AtomicUsize,
    /// When it was made; and when it last had output, input or a viewer come or go, in nanoseconds after
    /// that (monotonic, as the `Instant` it kept before).
    born: Instant,
    active: std::sync::atomic::AtomicU64,
    /// Its size, columns in the high half ([`pack`]).
    size: std::sync::atomic::AtomicU32,
    /// The window title its program set, a copy swapped in as it sets another.
    title: Rcu<String>,
    /// How it ended, once it has (set under its lock, in order with its output).
    exit: Rcu<Option<Exit>>,
    /// It has had output.
    said: std::sync::atomic::AtomicBool,
    out: crate::memory::ring::Ring<Frame>,
    input: crate::memory::queue::Sender<Input>,
    close: Shutdown,
    /// Output the hub had no room for in this session's relay ([`forward`]): gaps its relay repairs
    /// from the machine's replay of the session. Only rises.
    gaps: std::sync::atomic::AtomicU64,
    /// Rung as `gaps` rises, so a relay with nothing else to do repairs at once.
    gap: crate::rt::Notify,
    /// Its list's sweep ([`Sessions::sweeping`]), told as its idle clock starts (its last viewer
    /// went) and as it ends: what comes due of it (goal 9). Set as it's listed.
    sweep: std::sync::OnceLock<Arc<crate::rt::Changed>>,
    /// Test-only counter verifying `vt100::Parser` is never run during live `output` and only
    /// materialised lazily on attach.
    #[cfg(test)]
    vt100_builds: Arc<std::sync::atomic::AtomicU64>,
}

/// A size as one word: columns in the high half, rows in the low ([`Session::size`]).
fn pack(cols: u16, rows: u16) -> u32 {
    (u32::from(cols) << u16::BITS) | u32::from(rows)
}

/// [`pack`]'s columns and rows.
fn unpack(size: u32) -> (u16, u16) {
    (u16::try_from(size >> u16::BITS).unwrap_or(u16::MAX), u16::try_from(size & u32::from(u16::MAX)).unwrap_or(u16::MAX))
}

/// What a client gets when it attaches.
pub struct Attachment {
    /// For a viewer that asked to be shown the session's screen ahead of its replay
    /// ([`Session::attach_screen_first`], W21-R02): where in the replay the part that draws it is to be
    /// found ([`Ahead::part`]). None where none goes: a viewer that didn't ask, a full-screen program.
    pub ahead: Option<Ahead>,
    /// Bytes that bring a fresh terminal to the session's current state.
    pub replay: Vec<u8>,
    /// Everything after the replay.
    pub live: crate::memory::ring::Subscription<Frame>,
    /// Set when the session had already ended.
    pub ended: Option<(Option<i32>, Option<String>)>,
}

/// A shell's replay as its part is looked for: where in it the session's output is (after the reset it
/// begins with, before the modes it ends with), and the height of the terminal that draws it.
pub struct Ahead {
    output: std::ops::Range<usize>,
    rows: u16,
}

impl Ahead {
    /// The newest part of `replay` (the one this came with), where it has one that stands alone and is
    /// worth sending ahead (`crate::termpart`): drawn on a fresh terminal of the session's size, it's the
    /// screen the whole replay ends on. It reads the replay through, a millisecond of a full backlog:
    /// off a shard.
    pub fn part(self, replay: &[u8]) -> Option<Vec<u8>> {
        crate::termpart::ahead(replay, self.output, self.rows)
    }
}

impl Session {
    /// Replay state only, for a terminal whose PTY someone else drives (an agent's sessions).
    pub fn detached(id: String, target: String, command: Option<String>, cols: u16, rows: u16) -> Arc<Self> {
        Self::with_id(id, target, command, cols, rows).0
    }

    fn new(target: String, command: Option<String>, cols: u16, rows: u16) -> (Arc<Self>, crate::memory::queue::Receiver<Input>) {
        Self::with_id(crate::util::new_id(), target, command, cols, rows)
    }

    fn with_id(id: String, target: String, command: Option<String>, cols: u16, rows: u16) -> (Arc<Self>, crate::memory::queue::Receiver<Input>) {
        let (input, input_rx) = inputs();
        let cols = cols.clamp(2, 1000);
        let rows = rows.clamp(2, 1000);
        let session = Arc::new(Self {
            id,
            target,
            command,
            created_at: crate::util::now_unix(),
            state: Mutex::new(State {
                backlog: VecDeque::with_capacity(64),
                backlog_bytes: 0,
                init_cols: cols,
                init_rows: rows,
                front_scanner: TermScanner::default(),
                alt_front_parser: None,
                trimmed: false,
                cols,
                rows,
                scanner: TermScanner::default(),
            }),
            attached: std::sync::atomic::AtomicUsize::new(0),
            born: Instant::now(),
            active: std::sync::atomic::AtomicU64::new(0),
            size: std::sync::atomic::AtomicU32::new(pack(cols, rows)),
            title: Rcu::default(),
            exit: Rcu::default(),
            said: std::sync::atomic::AtomicBool::new(false),
            out: crate::memory::ring::Ring::new(&crate::memory::owners::TERMINAL_FEEDS, FANOUT, BACKLOG_BYTES),
            input,
            close: Shutdown::new(),
            gaps: std::sync::atomic::AtomicU64::new(0),
            gap: crate::rt::Notify::new(),
            sweep: std::sync::OnceLock::new(),
            #[cfg(test)]
            vt100_builds: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        });
        (session, input_rx)
    }

    /// Output its relay had no room for (goal 3, plan 01a1a59c2a8e step 5): a gap the relay repairs.
    fn lost(&self) {
        self.gaps.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.gap.notify();
    }

    /// The gaps in its output so far ([`forward`]).
    pub fn gaps(&self) -> u64 {
        self.gaps.load(std::sync::atomic::Ordering::Acquire)
    }

    /// As the list shows it, read without its lock.
    pub fn info(&self) -> Info {
        let (cols, rows) = unpack(self.size.load(std::sync::atomic::Ordering::Acquire));
        let exit = self.ended();
        Info {
            id: self.id.clone(),
            target: self.target.clone(),
            command: self.command.clone(),
            title: String::clone(&self.title.load()),
            name: None,
            created_at: self.created_at,
            attached: self.attached.load(std::sync::atomic::Ordering::Acquire),
            cols,
            rows,
            idle_seconds: self.idle().as_secs(),
            exited: exit.is_some(),
            exit_code: exit.as_ref().and_then(|e| e.code),
            error: exit.and_then(|e| e.error),
        }
    }

    /// How it ended, if it has.
    fn ended(&self) -> Option<Exit> {
        Option::<Exit>::clone(&self.exit.load())
    }

    /// How long since it last had output, input or a viewer come or go.
    fn idle(&self) -> Duration {
        self.born.elapsed().saturating_sub(Duration::from_nanos(self.active.load(std::sync::atomic::Ordering::Acquire)))
    }

    /// Its list's sweep is told: something of it may come due sooner than the sweep waits for.
    fn due_changed(&self) {
        if let Some(s) = self.sweep.get() {
            s.notify();
        }
    }

    /// When its list's sweep ([`Sessions::sweep`]) has something to do with it, with an idle limit
    /// of `idle`: ended, at once with nobody attached, else once its linger is over; running, at its
    /// idle end with nobody attached, once only (closed, it waits for its end). None while it's
    /// watched and running.
    fn due(&self, idle: Duration) -> Option<Instant> {
        let attached = self.attached.load(std::sync::atomic::Ordering::Acquire);
        match self.ended() {
            Some(e) if attached == 0 => Some(e.at),
            Some(e) => e.at.checked_add(EXITED_LINGER * 10),
            None if attached == 0 && !self.close.is_cancelled() => self.born.checked_add(Duration::from_nanos(self.active.load(std::sync::atomic::Ordering::Acquire)))?.checked_add(idle),
            None => None,
        }
    }

    /// It's active now.
    fn touch(&self) {
        let now = u64::try_from(self.born.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.active.fetch_max(now, std::sync::atomic::Ordering::AcqRel);
    }

    /// Nothing has been output yet.
    pub fn is_empty(&self) -> bool {
        !self.said.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn is_exited(&self) -> bool {
        self.exit.load().is_some()
    }

    /// Program output: into the bounded raw `Bytes` backlog (lazy `vt100` on attach), then zero-copy
    /// to every attached client, all under one lock so an attaching client sees each byte exactly
    /// once (in its replay or live).
    pub(crate) fn output(&self, data: &[u8]) {
        self.output_bytes(Bytes::copy_from_slice(data));
    }

    /// Zero-copy [`Session::output`]: shares `data` between the backlog and the live broadcast ring.
    pub(crate) fn output_bytes(&self, data: Bytes) {
        let mut st = self.state.lock();
        st.scanner.scan(&data);
        if !data.is_empty() {
            st.backlog_bytes = st.backlog_bytes.saturating_add(data.len());
            st.backlog.push_back(BacklogEntry::Data(data.clone()));
            let mut excess = st.backlog_bytes.saturating_sub(BACKLOG_BYTES);
            let mut finish_esc = !matches!(st.front_scanner.state, ScanState::Ground);
            let mut esc_budget = if finish_esc { 256usize } else { 0usize };
            while excess > 0 || (finish_esc && esc_budget > 0) {
                match st.backlog.pop_front() {
                    Some(BacklogEntry::Resize { cols, rows }) => {
                        st.init_cols = cols;
                        st.init_rows = rows;
                        if let Some(p) = st.alt_front_parser.as_deref_mut() {
                            p.screen_mut().set_size(rows, cols);
                        }
                    }
                    Some(BacklogEntry::Data(bytes)) => {
                        st.trimmed = true;
                        let prev_modes = st.front_scanner.modes;
                        let mut cut = 0usize;
                        let mut esc_tail_len = 0usize;
                        let mut tail_modes = prev_modes;
                        // If the previous evicted chunk ended mid-escape, finish that escape
                        // sequence first so we know its exact byte boundary (`esc_tail_len`) and
                        // resulting modes (`tail_modes`) before scanning any further bytes.
                        if !matches!(st.front_scanner.state, ScanState::Ground) {
                            let budget = if finish_esc { esc_budget } else { 256 };
                            let limit = bytes.len().min(budget);
                            while cut < limit && !matches!(st.front_scanner.state, ScanState::Ground) {
                                if let Some(&b) = bytes.get(cut) {
                                    st.front_scanner.step(b);
                                    cut = cut.saturating_add(1);
                                } else {
                                    break;
                                }
                            }
                            esc_tail_len = cut;
                            tail_modes = st.front_scanner.modes;
                            excess = excess.saturating_sub(cut);
                            if !matches!(st.front_scanner.state, ScanState::Ground) && cut == bytes.len() {
                                finish_esc = true;
                                esc_budget = budget.saturating_sub(cut);
                            } else {
                                finish_esc = false;
                                esc_budget = 0;
                            }
                        } else {
                            finish_esc = false;
                            esc_budget = 0;
                        }
                        if excess > 0 && cut < bytes.len() {
                            let extra = bytes.len().saturating_sub(cut).min(excess);
                            let start = cut;
                            cut = cut.saturating_add(extra);
                            st.front_scanner.scan(bytes.get(start..cut).unwrap_or_default());
                            excess = excess.saturating_sub(extra);
                            // Advance trim cleanly past any in-progress ESC / CSI / OSC sequence
                            // started inside this chunk so a mode switch like `\x1b[?1049h` is
                            // never bisected across the trim frontier.
                            if !matches!(st.front_scanner.state, ScanState::Ground) {
                                let budget = 256usize;
                                let limit = bytes.len().min(cut.saturating_add(budget));
                                let esc_start = cut;
                                while cut < limit && !matches!(st.front_scanner.state, ScanState::Ground) {
                                    if let Some(&b) = bytes.get(cut) {
                                        st.front_scanner.step(b);
                                        cut = cut.saturating_add(1);
                                    } else {
                                        break;
                                    }
                                }
                                let consumed = cut.saturating_sub(esc_start);
                                if !matches!(st.front_scanner.state, ScanState::Ground) && cut == bytes.len() {
                                    finish_esc = true;
                                    esc_budget = budget.saturating_sub(consumed);
                                }
                            }
                        }
                        let evicted = bytes.get(..cut).unwrap_or_default();
                        let next_modes = st.front_scanner.modes;
                        let mut created_parser = false;
                        if st.alt_front_parser.is_none() && (prev_modes.alt_screen() || tail_modes.alt_screen() || next_modes.alt_screen()) {
                            let mut p = Box::new(vt100::Parser::new(st.init_rows, st.init_cols, 0));
                            // A freshly created parser never saw the prior chunk's opening `\x1b`,
                            // so seed it with `tail_modes` (post-continuation-tail) and skip the
                            // orphan escape tail `evicted[..esc_tail_len]` below so literal tail
                            // bytes (e.g. `"9h"`) are never painted onto row 1.
                            let prefix = tail_modes.emit_prefix();
                            if !prefix.is_empty() {
                                p.process(&prefix);
                            }
                            st.alt_front_parser = Some(p);
                            created_parser = true;
                        }
                        if let Some(p) = st.alt_front_parser.as_deref_mut() {
                            let feed = if created_parser && esc_tail_len > 0 {
                                evicted.get(esc_tail_len..).unwrap_or_default()
                            } else {
                                evicted
                            };
                            if !feed.is_empty() {
                                p.process(feed);
                            }
                        }
                        if !next_modes.alt_screen() {
                            st.alt_front_parser = None;
                        }
                        st.backlog_bytes = st.backlog_bytes.saturating_sub(cut);
                        if cut < bytes.len() {
                            st.backlog.push_front(BacklogEntry::Data(bytes.slice(cut..)));
                        }
                    }
                    None => break,
                }
            }
        }
        // A title the program set anew goes into the list's copy.
        if st.scanner.title != **self.title.load() {
            self.title.set(st.scanner.title.clone());
        }
        self.touch();
        if !data.is_empty() {
            self.said.store(true, std::sync::atomic::Ordering::Release);
        }
        self.out.send(Frame::Data(data));
    }

    fn finish(&self, code: Option<i32>, error: Option<String>) {
        // Under its lock: in order with its output, and with a viewer's attach (its end, or its Exit).
        let _st = self.state.lock();
        if self.exit.load().is_some() {
            return;
        }
        self.exit.set(Some(Exit { code, error: error.clone(), at: Instant::now() }));
        self.touch();
        self.out.send(Frame::Exit { code, error });
        self.due_changed();
    }

    /// Join the session: the replay that reproduces its current state, then live output.
    pub fn attach(&self) -> Attachment {
        self.join(false)
    }

    /// [`Session::attach`], for a viewer that draws the session's screen ahead of its replay (W21-R02):
    /// a shell's replay is its backlog, up to [`BACKLOG_BYTES`], and its screen is drawn by the newest
    /// part of that ([`Ahead::part`]: docs/wire.md, "A terminal's screen first"). The replay is the one
    /// [`Session::attach`] gives, and a viewer that draws it on a terminal it has reset shows what it
    /// would have shown without the part. A full-screen program's replay is its screen already: no
    /// part is looked for.
    pub fn attach_screen_first(&self) -> Attachment {
        self.join(true)
    }

    fn build_snapshot(st: &State) -> AttachSnapshot {
        let alt_front_base = st.alt_front_parser.as_deref().map(|p| {
            let sc = p.screen();
            let mut b = sc.state_formatted();
            b.extend(sc.cursor_state_formatted());
            b
        });
        AttachSnapshot {
            entries: st.backlog.iter().cloned().collect(),
            init_cols: st.init_cols,
            init_rows: st.init_rows,
            cols: st.cols,
            rows: st.rows,
            modes_at_front: st.front_scanner.modes,
            alt_front_base,
            trimmed: st.trimmed,
            saw_esc: st.scanner.saw_esc,
        }
    }

    /// Captures a synchronous point-in-time snapshot (cloning only `Bytes` refcounts, zero `vt100`
    /// work) so the runner control loop can capture an exact boundary before offloading `vt100`
    /// materialisation via [`ReplaySnapshot::build_replay`].
    pub fn snapshot_for_replay(&self) -> ReplaySnapshot {
        let st = self.state.lock();
        let snapshot = Self::build_snapshot(&st);
        ReplaySnapshot {
            snapshot,
            #[cfg(test)]
            vt100_builds: Arc::clone(&self.vt100_builds),
        }
    }

    fn take_snapshot(&self) -> (AttachSnapshot, Option<(Option<i32>, Option<String>)>, crate::memory::ring::Subscription<Frame>) {
        let st = self.state.lock();
        self.attached.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.touch();
        let snapshot = Self::build_snapshot(&st);
        let ended = self.ended().map(|e| (e.code, e.error));
        let live = self.out.subscribe();
        (snapshot, ended, live)
    }

    fn join(&self, screen_first: bool) -> Attachment {
        let (snapshot, ended, live) = self.take_snapshot();
        // Lazy `vt100` materialisation happens completely outside `self.state` lock.
        #[cfg(test)]
        let (replay, ahead) = snapshot.build(screen_first, &self.vt100_builds);
        #[cfg(not(test))]
        let (replay, ahead) = snapshot.build(screen_first);
        Attachment { ahead, replay, live, ended }
    }

    /// Async [`Session::attach`]: takes a lock-free snapshot on the shard and offloads `vt100` /
    /// large replay materialisation onto `crate::rt::blocking` so a 256 KiB backlog never stalls a
    /// `hyper-rt` shard.
    pub async fn attach_async(&self) -> Attachment {
        let (attachment, _) = self.attach_for_ws(false).await;
        attachment
    }

    /// Async attach for WebSocket viewers: materialises `replay` (and optional screen-first `ahead`
    /// part when `screen_first` is true) inline for small plain-text sessions (`<= 4 KiB` without
    /// escapes) or in a single normal-priority `crate::rt::blocking` call for escaped / large
    /// backlogs, keeping `vt100` completely off `hyper-rt` shards.
    pub async fn attach_for_ws(&self, screen_first: bool) -> (Attachment, Option<Vec<u8>>) {
        let (snapshot, ended, live) = self.take_snapshot();
        let needs_blocking = snapshot.needs_blocking();
        #[cfg(test)]
        let builds = Arc::clone(&self.vt100_builds);
        let run = move || {
            #[cfg(test)]
            let (replay, ahead) = snapshot.build(screen_first, &builds);
            #[cfg(not(test))]
            let (replay, ahead) = snapshot.build(screen_first);
            let screen = ahead.and_then(|a| a.part(&replay));
            (replay, screen)
        };
        let (replay, screen) = if needs_blocking {
            match crate::rt::blocking(run).await {
                Ok(pair) => pair,
                Err(_) => (crate::termpart::RESET.to_vec(), None),
            }
        } else {
            run()
        };
        (Attachment { ahead: None, replay, live, ended }, screen)
    }

    pub fn detach(&self) {
        // One fewer, never below none.
        let mut n = self.attached.load(std::sync::atomic::Ordering::Acquire);
        while n > 0 {
            match self.attached.compare_exchange_weak(n, n.saturating_sub(1), std::sync::atomic::Ordering::AcqRel, std::sync::atomic::Ordering::Acquire) {
                Ok(_) => break,
                Err(now) => n = now,
            }
        }
        self.touch();
        // Its last viewer gone: its idle clock starts.
        if n == 1 {
            self.due_changed();
        }
    }

    /// Keystrokes or a resize from an attached client. A resize that changes the size is announced
    /// to every attached client (in order with the output, under the same lock); keystrokes take none.
    pub fn send(&self, input: Input) {
        self.touch();
        let input = match input {
            Input::Resize { cols, rows } => {
                let (cols, rows) = (cols.clamp(2, 1000), rows.clamp(2, 1000));
                let mut st = self.state.lock();
                if (cols, rows) == (st.cols, st.rows) {
                    return;
                }
                st.cols = cols;
                st.rows = rows;
                if st.backlog_bytes == 0 {
                    st.init_cols = cols;
                    st.init_rows = rows;
                } else if let Some(BacklogEntry::Resize { cols: last_c, rows: last_r }) = st.backlog.back_mut() {
                    *last_c = cols;
                    *last_r = rows;
                } else {
                    st.backlog.push_back(BacklogEntry::Resize { cols, rows });
                }
                self.size.store(pack(cols, rows), std::sync::atomic::Ordering::Release);
                self.out.send(Frame::Size { cols, rows });
                Input::Resize { cols, rows }
            }
            data => data,
        };
        if self.input.try_send(input).is_err() {
            tracing::debug!(session = %self.id, "terminal input dropped (session busy or ended)");
        }
    }

    /// End the session: the shell is killed.
    pub fn close(&self) {
        self.close.cancel();
    }
}

/// Every terminal session on this server.
pub struct Sessions {
    /// Read on every terminal's frame and list without a lock, a copy swapped in whole as one opens
    /// or goes (goal 5, plan 01a1a59c2aae step 2: `crate::rcu`), as are the two below.
    map: Rcu<HashMap<String, Arc<Session>>>,
    /// Names people gave sessions, by session id: kept in `names_file`, so they outlive this
    /// server's restarts and a machine's reconnects (its sessions come back under their ids).
    names: Rcu<HashMap<String, String>>,
    names_file: Rcu<Option<std::path::PathBuf>>,
    /// Told as the terminals change, when they're said to the pages (`Hub::emit_terminals`): one opened, ended, gone,
    /// renamed, or its machine's process changed ([`Sessions::changed`]).
    changes: crate::rt::Changed,
    /// Told as one is listed, its idle clock starts or it ends ([`Sessions::sweeping`]; goal 9).
    sweep: Arc<crate::rt::Changed>,
}

/// The longest name a terminal session takes.
const MAX_NAME: usize = 80;

impl Default for Sessions {
    fn default() -> Self {
        Self::new()
    }
}

impl Sessions {
    pub fn new() -> Self {
        Self { map: Rcu::default(), names: Rcu::default(), names_file: Rcu::default(), changes: crate::rt::Changed::new(), sweep: Arc::new(crate::rt::Changed::new()) }
    }

    /// A wait for the terminals' next change, begun now (goal 9, plan 01a1a87b2cec step 5).
    pub fn changed(&self) -> crate::rt::Listen<'_> {
        self.changes.listen()
    }

    /// The terminals changed: what waits on [`Sessions::changed`] is told.
    pub fn told(&self) {
        self.changes.notify();
    }

    /// Keeps sessions' names in `file` (read now, written as they change).
    pub fn keep_names_in(&self, file: std::path::PathBuf) {
        if let Ok(raw) = std::fs::read(&file) {
            match serde_json::from_slice::<HashMap<String, String>>(&raw) {
                Ok(names) => self.names.set(names),
                Err(e) => tracing::warn!(file = %file.display(), error = %e, "unreadable terminal names; starting without them"),
            }
        }
        self.names_file.set(Some(file));
    }

    /// Names a session ("" takes its name away, back to its window title). False when there is
    /// no such session.
    pub fn rename(&self, id: &str, name: &str) -> bool {
        if self.get(id).is_none() {
            return false;
        }
        let name: String = name.trim().chars().filter(|c| !c.is_control()).take(MAX_NAME).collect();
        self.names.update(|names| {
            if name.is_empty() {
                names.remove(id);
            } else {
                names.insert(id.to_owned(), name.clone());
            }
        });
        self.save_names();
        true
    }

    /// Kept off the calling thread (goal 3, plan 01a1a59c2a8e step 5: `crate::keep`): written here, a
    /// rename waited on the disk, on the shard of the request that made it.
    fn save_names(&self) {
        let Some(file) = Option::<std::path::PathBuf>::clone(&self.names_file.load()) else { return };
        let Ok(json) = serde_json::to_vec_pretty(&*self.names.get()) else { return };
        crate::keep::later(file, json);
    }

    pub fn get(&self, id: &str) -> Option<Arc<Session>> {
        self.map.load().get(id).cloned()
    }

    pub fn list(&self) -> Vec<Info> {
        let names = self.names.load();
        let mut v: Vec<Info> = self
            .map
            .load()
            .values()
            .map(|s| {
                let mut i = s.info();
                i.name = names.get(&i.id).cloned();
                i
            })
            .collect();
        v.sort_by(|a, b| a.created_at.cmp(&b.created_at).then_with(|| a.id.cmp(&b.id)));
        v
    }

    /// The sessions people see: not those kiln opens for itself ([`hidden`]).
    pub fn visible(&self) -> Vec<Info> {
        self.list().into_iter().filter(|i| !hidden(i.command.as_deref())).collect()
    }

    /// Sessions whose shell is still running.
    pub fn live(&self) -> usize {
        self.map.load().values().filter(|s| !s.is_exited()).count()
    }

    pub fn remove(&self, id: &str) {
        self.map.update(|m| m.remove(id));
        self.forget_name(id);
    }

    fn forget_name(&self, id: &str) {
        let had = self.names.load().contains_key(id) && self.names.update(|m| m.remove(id)).is_some();
        if had {
            self.save_names();
        }
    }

    pub(crate) fn insert(&self, s: &Arc<Session>) {
        let _ = s.sweep.set(Arc::clone(&self.sweep));
        self.map.update(|m| m.insert(s.id.clone(), Arc::clone(s)));
        self.sweep.notify();
    }

    /// A wait for something of the sessions to come due sooner than [`Sessions::due`] said, begun
    /// now: one listed, its idle clock started, or one ended (goal 9).
    pub fn sweeping(&self) -> crate::rt::Listen<'_> {
        self.sweep.listen()
    }

    /// When [`Sessions::sweep`] next has something to do, with an idle limit of `idle`: the first of
    /// its sessions' own due times, none while none waits (goal 9: it was swept every 30 s).
    pub fn due(&self, idle: Duration) -> Option<Instant> {
        self.map.load().values().filter_map(|s| s.due(idle)).min()
    }

    /// Close sessions nobody has attached to for `idle`, and forget exited ones nobody watches.
    /// Returns whether anything changed.
    pub fn sweep(&self, idle: Duration) -> bool {
        let mut changed = false;
        let sessions: Vec<Arc<Session>> = self.map.load().values().cloned().collect();
        for s in sessions {
            let (attached, idle_for, exited_for) = (s.attached.load(std::sync::atomic::Ordering::Acquire), s.idle(), s.ended().map(|e| e.at.elapsed()));
            match exited_for {
                Some(gone) if attached == 0 || gone >= EXITED_LINGER * 10 => {
                    if gone >= EXITED_LINGER || attached == 0 {
                        self.map.update(|m| m.remove(&s.id));
                        self.forget_name(&s.id);
                        changed = true;
                    }
                }
                Some(_) => {}
                None if attached == 0 && idle_for >= idle && !s.close.is_cancelled() => {
                    tracing::info!(session = %s.id, target = %s.target, "closing terminal session left idle");
                    s.close();
                    changed = true;
                }
                None => {}
            }
        }
        changed
    }
}

/// Open a shell on this server. Spawns the PTY off-shard via `crate::rt::blocking` with a bounded
/// timeout so a slow `openpty`/`fork`/`exec` never blocks the shard or pre-`Session` handshake.
pub fn open_local(hub: &Arc<Hub>, command: Option<String>, cols: u16, rows: u16) -> anyhow::Result<Arc<Session>> {
    let id = crate::util::new_id();
    // `kiln spawn` in this terminal starts agents on this server, under this terminal.
    let env = hub.harness.terminal_env(&id);
    let shell = hub.cfg.terminal.shell.clone();
    let (session, input) = Session::with_id(id.clone(), "local".to_owned(), command.clone(), cols, rows);
    hub.terminals.insert(&session);
    let s = Arc::clone(&session);
    let h = Arc::clone(hub);
    crate::rt::spawn(async move {
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel_flag = Arc::clone(&cancelled);
        let cmd_owned = command.clone();
        let mut spawn_fut = Box::pin(crate::rt::timeout(
            LOCAL_SPAWN_TIMEOUT,
            crate::rt::blocking_in(crate::rt::SHARE_FS, move || {
                let res = crate::terminal::spawn_with(shell.as_deref(), cmd_owned.as_deref(), cols, rows, &env);
                if cancel_flag.load(std::sync::atomic::Ordering::Acquire) {
                    drop(res);
                    return Err(anyhow::anyhow!("session closed"));
                }
                res
            }),
        ));
        let spawned = futures::select_biased! {
            () = s.close.cancelled().fuse() => {
                cancelled.store(true, std::sync::atomic::Ordering::Release);
                s.finish(None, Some("session closed".to_owned()));
                h.emit_terminals();
                return;
            }
            res = (&mut spawn_fut).fuse() => res,
        };
        let (pty, pty_out) = match spawned {
            Ok(Ok(Ok(pair))) => pair,
            Ok(Ok(Err(e))) => {
                s.finish(None, Some(format!("{e:#}")));
                h.emit_terminals();
                return;
            }
            Ok(Err(e)) => {
                s.finish(None, Some(format!("failed to spawn local terminal: {e:#}")));
                h.emit_terminals();
                return;
            }
            Err(_) => {
                cancelled.store(true, std::sync::atomic::Ordering::Release);
                s.finish(None, Some(format!("timed out starting local shell after {}s", LOCAL_SPAWN_TIMEOUT.as_secs())));
                h.emit_terminals();
                return;
            }
        };
        h.harness.note_shell(&id, pty.pid());
        let mut pty = Some(pty);
        enum Ev {
            Out(Option<crate::terminal::PtyOut>),
            In(Option<Input>),
            Close,
        }
        let mut turns = crate::rt::Turns::new();
        loop {
            turns.end().await;
            let ev = futures::select_biased! {
                () = s.close.cancelled().fuse() => Ev::Close,
                // Keystrokes and Ctrl+C preempt output floods so interactive control always wins.
                i = input.recv().fuse() => Ev::In(i.ok()),
                o = pty_out.recv().fuse() => Ev::Out(o.ok()),
            };
            match ev {
                Ev::Out(Some(crate::terminal::PtyOut::Data(d))) => s.output_bytes(Bytes::from(d)),
                Ev::Out(Some(crate::terminal::PtyOut::Exit(code))) => {
                    s.finish(code, None);
                    break;
                }
                Ev::Out(None) => {
                    s.finish(None, None);
                    break;
                }
                Ev::In(Some(Input::Data(d))) => {
                    if let Some(p) = &pty {
                        p.write(d);
                    }
                }
                Ev::In(Some(Input::Resize { cols, rows })) => {
                    if let Some(p) = &pty {
                        p.resize(cols, rows);
                    }
                }
                Ev::In(None) | Ev::Close => {
                    // Dropping the PTY session kills the shell.
                    drop(pty.take());
                    s.finish(None, Some("session closed".to_owned()));
                    break;
                }
            }
        }
        h.emit_terminals();
    });
    hub.emit_terminals();
    Ok(session)
}

/// A terminal kiln opened for itself, upgrading an older runner ([`crate::updates::HIDDEN_MARK`])
/// or signing a harness in or out ([`crate::accounts::MARK`]), one beside an agent, shown on that
/// agent's page ([`crate::harness::screen::MARK`]), or reading a deployment's log on its host
/// ([`crate::cd::logs::MARK`]): never listed as anyone's terminal.
pub fn hidden(command: Option<&str>) -> bool {
    command.is_some_and(|c| c.contains(crate::updates::HIDDEN_MARK) || c.contains(crate::accounts::MARK) || c.contains(crate::harness::screen::MARK) || c.contains(crate::cd::logs::MARK))
}

/// Open a shell on a machine through its agent.
pub fn open_agent(hub: &Arc<Hub>, machine: String, command: Option<String>, cols: u16, rows: u16) -> Arc<Session> {
    let (session, input) = Session::new(format!("agent:{machine}"), command.clone(), cols, rows);
    run_agent(hub, machine, session.clone(), input, Some(ServerMsg::TermOpen { session: session.id.clone(), cols, rows, command }));
    session
}

/// A terminal inside a CI leg on `machine` (docs/ci.md W17-R01): the runner opens it in the leg's
/// workspace and environment, or its container, while the leg runs or is kept.
pub fn open_leg(hub: &Arc<Hub>, machine: String, job: &str, cols: u16, rows: u16) -> Arc<Session> {
    let (session, input) = Session::new(format!("leg:{job}"), None, cols, rows);
    run_agent(hub, machine, session.clone(), input, Some(ServerMsg::JobTerminalOpen { job: job.to_owned(), session: session.id.clone(), cols, rows }));
    session
}

/// A command in a leg's shell, its output on a session of its own (W17-R05): attach to it before
/// anything can come.
pub fn exec_leg(hub: &Arc<Hub>, machine: String, job: &str, command: &str) -> (Arc<Session>, Attachment) {
    let (session, input) = Session::new(format!("leg:{job}"), Some(command.to_owned()), 200, 50);
    let attached = session.attach();
    run_agent(hub, machine, session.clone(), input, Some(ServerMsg::JobExec { job: job.to_owned(), session: session.id.clone(), command: command.to_owned() }));
    (session, attached)
}

/// Take back a session an agent reports after a reconnect (it outlived the connection or this
/// server): register it and fetch its replay. A no-op when the session is already known.
pub fn adopt_agent(hub: &Arc<Hub>, machine: &str, info: &crate::proto::TermInfo) {
    if hub.terminals.get(&info.session).is_some() {
        return;
    }
    let (session, input) = Session::with_id(info.session.clone(), format!("agent:{machine}"), info.command.clone(), info.cols, info.rows);
    run_agent(hub, machine.to_owned(), session, input, Some(ServerMsg::TermAttach { session: info.session.clone() }));
}

/// A terminal's keystrokes and resizes waiting for its relay, at the most: as many as the channel it was held
/// ([`inputs`]). Past it one is dropped, said in the log, as it always was: a person typing that far ahead of
/// their machine is told nothing else either way.
const INPUTS: usize = 1024;

/// A remote terminal's output waiting for its relay, at the most: as many as the channel it was held
/// ([`relay`]). Past it output is a gap its relay repairs ([`forward`]).
const RELAY: usize = 4096;

/// A terminal's input queue: [`INPUTS`] of them whatever each carries (a keystroke or a paste), lock-free
/// (`crate::memory::queue`; goal 4, plan 01a1a59c2a9c step 5: an async-channel's wait took event-listener's
/// `Mutex`, its viewers' sockets sending on their shards and its relay waiting on its own).
fn inputs() -> (crate::memory::queue::Sender<Input>, crate::memory::queue::Receiver<Input>) {
    crate::memory::queue::places(&crate::memory::owners::CHANNELS, INPUTS)
}

/// A remote terminal's relay queue: [`RELAY`] outputs whatever each carries, lock-free, the hub's loop sending
/// (without waiting, [`forward`]) and the relay taking (goal 4, plan 01a1a59c2a9c step 5, as [`inputs`]).
fn relay() -> (crate::memory::queue::Sender<TermOut>, crate::memory::queue::Receiver<TermOut>) {
    crate::memory::queue::places(&crate::memory::owners::CHANNELS, RELAY)
}

/// Hands `out` to a terminal's relay without waiting (goal 3, plan 01a1a59c2a8e step 5): the hub's
/// loop takes every runner's messages, and it waited for room in one terminal's relay, every runner's
/// messages behind it. Output with no room is a gap in `session`, which its relay repairs from the
/// machine's replay of the session (the relay asks for it, and sets aside what comes until it does);
/// an end (`Exit`, `Gone`) with no room goes on its own once there is, after what came before it, as
/// its relay's sender is taken from the hub's map with it and nothing follows it.
pub fn forward(tx: &crate::memory::queue::Sender<TermOut>, session: Option<&Session>, out: TermOut) {
    match tx.try_send(out) {
        Ok(()) | Err(async_channel::TrySendError::Closed(_)) => {}
        Err(async_channel::TrySendError::Full(TermOut::Data(_) | TermOut::Replay(_))) => {
            if let Some(s) = session {
                s.lost();
            }
        }
        Err(async_channel::TrySendError::Full(end)) => {
            let tx = tx.clone();
            crate::rt::spawn(async move {
                let _ = tx.send(end).await;
            });
        }
    }
}

/// A relay's repair of the gaps the hub left in its output ([`forward`]): the gaps it has asked a
/// replay for, and whether one is on its way (the output before it set aside: the replay holds it).
#[derive(Debug, Default)]
struct Repair {
    seen: u64,
    waiting: bool,
}

impl Repair {
    /// The session's gaps now: whether one is new, to ask the machine for its replay.
    fn gap(&mut self, gaps: u64) -> bool {
        if gaps <= self.seen {
            return false;
        }
        self.seen = gaps;
        self.waiting = true;
        true
    }
}

/// Asks `machine` for `session`'s replay: its picture of the session now, live output after it.
async fn ask_replay(hub: &Arc<Hub>, machine: &str, session: &str) {
    if !hub.send_to_agent(machine, LANE_TERM, &ServerMsg::TermAttach { session: session.to_owned() }).await {
        tracing::debug!(%machine, session, "a terminal's replay couldn't be asked for: its machine is away");
    }
}

type OpenFut = futures::future::BoxFuture<'static, crate::wire::commands::Answer>;

async fn next_open(open: &mut Option<OpenFut>) -> crate::wire::commands::Answer {
    match open.as_mut() {
        Some(fut) => fut.await,
        None => std::future::pending().await,
    }
}

/// Decision made when a `TermOpen` / `JobTerminalOpen` command resolves.
#[derive(Debug, Clone, PartialEq, Eq)]
enum OpenDecision {
    Done,
    RetryOnce,
    Fail(String),
}

fn decide_open_answer(answer: crate::wire::commands::Answer, received_output: bool, can_retry: bool, shown_machine: &str) -> OpenDecision {
    match answer {
        crate::wire::commands::Answer::Taken | crate::wire::commands::Answer::Sent | crate::wire::commands::Answer::Parked => OpenDecision::Done,
        a @ (crate::wire::commands::Answer::Refused { .. } | crate::wire::commands::Answer::Unreachable { .. }) => OpenDecision::Fail(a.words()),
        crate::wire::commands::Answer::Unanswered { why } => {
            if received_output {
                OpenDecision::Done
            } else if can_retry {
                OpenDecision::RetryOnce
            } else {
                OpenDecision::Fail(format!("machine {shown_machine} did not answer terminal open after retry ({why})"))
            }
        }
    }
}

/// Core remote terminal relay loop: drives `input`, `out_rx`, `s.gap`, `s.close`, and bounded
/// `TermOpen` acknowledgement concurrently so output and keystrokes are never blocked behind a
/// slow ACK and an `Answer::Unanswered` is retried once or surfaced as an explicit error.
#[allow(clippy::too_many_arguments)]
async fn drive_remote_relay<S, I, A, IF, AF>(
    s: Arc<Session>,
    shown_machine: String,
    out_rx: crate::memory::queue::Receiver<TermOut>,
    input: crate::memory::queue::Receiver<Input>,
    mut open_fut: Option<OpenFut>,
    mut retry_msg: Option<ServerMsg>,
    mut start_open: S,
    mut send_input: I,
    mut ask_replay_fn: A,
    on_gone: impl FnOnce(&Session),
) where
    S: FnMut(ServerMsg) -> OpenFut,
    I: FnMut(ServerMsg) -> IF,
    IF: Future<Output = ()>,
    A: FnMut() -> AF,
    AF: Future<Output = ()>,
{
    enum Ev {
        Out(Option<TermOut>),
        In(Option<Input>),
        Open(crate::wire::commands::Answer),
        Gap,
        Close,
    }
    let mut repair = Repair::default();
    // Its turns on its shard (goal 3, plan 01a1a59c2a8e step 3): a burst of output gives the shard
    // up by its step quantum.
    let mut turns = crate::rt::Turns::new();
    loop {
        turns.end().await;
        let ev = futures::select_biased! {
            () = s.close.cancelled().fuse() => Ev::Close,
            () = s.gap.notified().fuse() => Ev::Gap,
            // Keystrokes and Ctrl+C preempt output floods so interactive control always wins.
            i = input.recv().fuse() => Ev::In(i.ok()),
            ans = next_open(&mut open_fut).fuse() => Ev::Open(ans),
            o = out_rx.recv().fuse() => Ev::Out(o.ok()),
        };
        match ev {
            Ev::Open(answer) => {
                open_fut = None;
                match decide_open_answer(answer, !s.is_empty(), retry_msg.is_some(), &shown_machine) {
                    OpenDecision::Done => {
                        retry_msg = None;
                    }
                    OpenDecision::RetryOnce => {
                        if let Some(msg) = retry_msg.take() {
                            tracing::warn!(machine = %shown_machine, session = %s.id, "terminal open unanswered; retrying once with idempotent session id");
                            open_fut = Some(start_open(msg));
                        }
                    }
                    OpenDecision::Fail(why) => {
                        // Notify the runner to close the session so a late-spawning PTY is never orphaned.
                        send_input(ServerMsg::TermClose { session: s.id.clone() }).await;
                        s.finish(None, Some(why));
                        break;
                    }
                }
            }
            Ev::Gap => {
                if repair.gap(s.gaps()) {
                    ask_replay_fn().await;
                }
            }
            Ev::Out(Some(TermOut::Data(d))) => {
                // Output arrived from the runner: the terminal is open, no need to wait on open ACK.
                open_fut = None;
                retry_msg = None;
                if repair.gap(s.gaps()) {
                    ask_replay_fn().await;
                }
                if !repair.waiting {
                    s.output_bytes(Bytes::from(d));
                }
            }
            Ev::Out(Some(TermOut::Replay(d))) => {
                open_fut = None;
                retry_msg = None;
                if repair.gap(s.gaps()) {
                    // A gap since this replay came: it's older than what was lost, so another
                    // is asked for.
                    ask_replay_fn().await;
                } else {
                    repair.waiting = false;
                    // An adopted session starts from the agent's picture of it. One that has a
                    // picture already (its machine's output stream started over, docs/wire.md,
                    // or a gap the hub left) is repainted from the new one.
                    if !s.is_empty() {
                        s.output_bytes(Bytes::from_static(b"\x1bc"));
                    }
                    s.output_bytes(Bytes::from(d));
                }
            }
            Ev::Out(Some(TermOut::Exit { code, error })) => {
                s.finish(code, error);
                break;
            }
            Ev::Out(Some(TermOut::Gone) | None) => {
                on_gone(&s);
                break;
            }
            // Commands (`crate::wire::commands`), in order, each answered, none waited for:
            // keystrokes follow one another closely. Keystrokes are live (refused at once while
            // the machine is away, never typed later); a size is its newest, and a close waits
            // for the machine to come back.
            Ev::In(Some(Input::Data(data))) => {
                send_input(ServerMsg::TermInput { session: s.id.clone(), data }).await;
            }
            Ev::In(Some(Input::Resize { cols, rows })) => {
                send_input(ServerMsg::TermResize { session: s.id.clone(), cols, rows }).await;
            }
            Ev::In(None) | Ev::Close => {
                send_input(ServerMsg::TermClose { session: s.id.clone() }).await;
                s.finish(None, Some("session closed".to_owned()));
                break;
            }
        }
    }
}

fn run_agent(hub: &Arc<Hub>, machine: String, s: Arc<Session>, input: crate::memory::queue::Receiver<Input>, first: Option<ServerMsg>) {
    hub.terminals.insert(&s);
    let h = Arc::clone(hub);
    crate::rt::spawn(async move {
        let key = format!("{machine}/{}", s.id);
        let (out_tx, out_rx) = relay();
        h.terms.update(|m| m.insert(key.clone(), out_tx.clone()));
        // A terminal to open is a live command (`crate::wire::commands`): dispatched now and
        // awaited concurrently inside the relay loop (bounded to `TERM_OPEN_WITHIN`) so early
        // output and keystrokes are never blocked for 30 s and `Unanswered` is retried once or
        // surfaced as an explicit error.
        let (open_fut, retry_msg) = match first {
            Some(msg) if matches!(crate::wire::server_class(&msg), crate::wire::Class::Command(_)) => {
                let pending = h.command_start(&machine, &msg).await;
                let fut: OpenFut = Box::pin(async move { pending.answer(TERM_OPEN_WITHIN).await });
                (Some(fut), Some(msg))
            }
            Some(msg) => {
                if !h.send_to_agent(&machine, LANE_TERM, &msg).await {
                    h.terms.update(|m| m.remove(&key));
                    s.finish(None, Some(format!("machine {} is not connected", h.shown(&machine))));
                    h.emit_terminals();
                    return;
                }
                (None, None)
            }
            None => (None, None),
        };
        crate::metrics::global().terminal_sessions.add(1);
        let shown = h.shown(&machine);
        let (h_open, m_open) = (Arc::clone(&h), machine.clone());
        let (h_in, m_in) = (Arc::clone(&h), machine.clone());
        let (h_rep, m_rep, id_rep) = (Arc::clone(&h), machine.clone(), s.id.clone());
        let h_gone = Arc::clone(&h);
        drive_remote_relay(
            Arc::clone(&s),
            shown,
            out_rx,
            input,
            open_fut,
            retry_msg,
            move |msg| {
                let (h, m) = (Arc::clone(&h_open), m_open.clone());
                Box::pin(async move {
                    let pending = h.command_start(&m, &msg).await;
                    pending.answer(TERM_OPEN_WITHIN).await
                })
            },
            move |msg| {
                let (h, m) = (Arc::clone(&h_in), m_in.clone());
                async move {
                    h.command_start(&m, &msg).await.log_when_answered(crate::hub::LOG_WITHIN);
                }
            },
            move || {
                let (h, m, id) = (Arc::clone(&h_rep), m_rep.clone(), id_rep.clone());
                async move { ask_replay(&h, &m, &id).await }
            },
            move |sess| {
                // The machine went away; the shell keeps running there and is adopted again
                // when it reconnects. Attached browsers reconnect by session id.
                h_gone.terminals.remove(&sess.id);
                sess.out.send(Frame::Exit { code: None, error: Some("__reconnect__".to_owned()) });
            },
        )
        .await;
        h.terms.update(|m| m.remove(&key));
        crate::metrics::global().terminal_sessions.add(-1);
        h.emit_terminals();
    });
    hub.emit_terminals();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_outlives_restarts_and_goes_with_its_session() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("terminal-names.json");
        let reg = Sessions::new();
        reg.keep_names_in(file.clone());
        reg.insert(&Session::detached("t1".into(), "local".into(), None, 80, 24));
        assert!(!reg.rename("nope", "x"), "no such session");
        assert!(reg.rename("t1", "  builds\u{7}  "));
        assert_eq!(reg.list().first().and_then(|i| i.name.clone()).as_deref(), Some("builds"));
        // Kept off the calling thread, soon after (goal 3, plan 01a1a59c2a8e step 5): read once it's written.
        let settled = |done: &dyn Fn(&str) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !std::fs::read_to_string(&file).is_ok_and(|t| done(&t)) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        settled(&|t| t.contains("builds"));
        // Another server reads it back when the session comes back under its id.
        let again = Sessions::new();
        again.keep_names_in(file.clone());
        again.insert(&Session::detached("t1".into(), "local".into(), None, 80, 24));
        assert_eq!(again.list().first().and_then(|i| i.name.clone()).as_deref(), Some("builds"));
        // Emptied, it shows its title again; the session gone, so is its name.
        assert!(again.rename("t1", ""));
        assert_eq!(again.list().first().and_then(|i| i.name.clone()), None);
        assert!(again.rename("t1", "deploys"));
        settled(&|t| t.contains("deploys"));
        again.remove("t1");
        settled(&|t| !t.contains("deploys"));
        let third = Sessions::new();
        third.keep_names_in(file);
        assert!(third.names.load().is_empty());
        Ok(())
    }

    fn feed(s: &Session, b: &[u8]) {
        s.output(b);
    }

    #[test]
    fn replay_is_exact_for_shells_and_snapshots_full_screen_programs() {
        let (s, _input) = Session::new("local".into(), None, 80, 24);
        feed(&s, b"$ echo hi\r\nhi\r\n$ ");
        let a = s.attach();
        assert!(a.replay.ends_with(b"$ echo hi\r\nhi\r\n$ ") || a.replay.windows(5).any(|w| w == b"hi\r\n$"));
        assert!(a.ended.is_none());

        // A full-screen program: the replay repaints its screen instead of replaying history.
        feed(&s, b"\x1b[?1049h\x1b[H\x1b[2JTOP 1\r\nload 0.5");
        let b = s.attach();
        assert!(b.replay.starts_with(b"\x1b[0m\x1b[?1049h"));
        let text = String::from_utf8_lossy(&b.replay);
        assert!(text.contains("TOP 1") && text.contains("load 0.5"), "{text}");
        assert!(!text.contains("echo hi"), "{text}");
        assert_eq!(s.info().attached, 2);
        s.detach();
        assert_eq!(s.info().attached, 1);
    }

    /// What a terminal of `rows` by `cols` shows once it has drawn `bytes`: every cell and its colours, the
    /// cursor, and the modes its input goes by.
    fn drawn(bytes: &[u8], rows: u16, cols: u16) -> Vec<u8> {
        let mut term = vt100::Parser::new(rows, cols, 0);
        term.process(bytes);
        term.screen().state_formatted()
    }

    /// A shell's output of `lines` lines: coloured ones, ones longer than the terminal is wide, wide
    /// characters, a tab, a progress bar drawn over itself on its line; then a prompt being typed at.
    fn shell_output(lines: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for i in 0..lines {
            out.extend(match i % 5 {
                0 => format!("\x1b[32m   Compiling\x1b[0m crate-{i} v0.{i}.0\r\n"),
                1 => format!("line {i}: {}\r\n", "the retry loop reads the header and sleeps for what it says. ".repeat(3)),
                2 => format!("\x1b[1;38;5;208mwarning\x1b[0m: 名前 {i} is never read \x1b[2m(dim)\x1b[0m\r\n"),
                3 => format!("building {i} [=>  ]\r\x1b[K\x1b[48;2;10;40;20;38;2;10;200;120mbuilt {i}\x1b[0m\r\n"),
                _ => format!("\x1b[7m {i} \x1b[0m\x1b[4munderlined\x1b[24m\ttabbed\r\n"),
            }
            .into_bytes());
        }
        out.extend_from_slice(b"\x1b[?2004h\x1b[1;34m~/kiln\x1b[0m $ cargo te");
        out
    }

    /// W21-R02: the part a viewer is sent ahead of a shell's replay is the replay's own newest lines, a
    /// screen of them, which draw the screen the replay ends on; whether the session's backlog still holds
    /// all it has said or has let its oldest go. And the replay is the one a viewer that didn't ask is sent.
    #[test]
    fn w21_r02_the_newest_part_of_a_shells_replay_draws_the_screen_it_ends_on() {
        for (lines, trimmed) in [(400, false), (6000, true)] {
            let (s, _input) = Session::new("local".into(), None, 80, 24);
            let said = shell_output(lines);
            // As a shell's output comes: in pieces that end anywhere.
            for piece in said.chunks(1021) {
                feed(&s, piece);
            }
            assert_eq!(said.len() > BACKLOG_BYTES, trimmed, "{} bytes said", said.len());
            let asked = s.attach_screen_first();
            let part = asked.ahead.and_then(|ahead| ahead.part(&asked.replay)).unwrap_or_default();
            assert!(!part.is_empty(), "{lines} lines: no part of a replay of {} bytes", asked.replay.len());
            assert_eq!(drawn(&part, 24, 80), drawn(&asked.replay, 24, 80), "{lines} lines: the part doesn't draw the screen the replay ends on");
            // Its bytes are the replay's last, after the reset and where it puts the cursor: the last row.
            let ends = part.strip_prefix(b"\x1b[0m\x1b[24;1H".as_slice()).unwrap_or_default();
            assert!(asked.replay.ends_with(ends) && String::from_utf8_lossy(ends).contains("~/kiln\x1b[0m $ cargo te"), "{lines} lines: {}", String::from_utf8_lossy(&part));
            // A screen of lines, however much the session has said.
            assert_eq!(ends.iter().filter(|b| **b == b'\n').count(), 24, "{lines} lines");
            assert_eq!(s.attach().replay, asked.replay, "{lines} lines: the replay behind a part is the replay");
            assert!(s.attach().ahead.is_none(), "a viewer that didn't ask is sent no part");
        }
    }

    /// W21-R02: no part goes ahead of a replay it wouldn't gain on (one short beside it), of a full-screen
    /// program's, which is its screen already, or of one whose latest lines don't stand alone (a display
    /// that redraws the lines above its last).
    #[test]
    fn w21_r02_no_part_goes_ahead_where_it_gains_nothing_or_doesnt_stand_alone() {
        let part = |s: &Session| {
            let asked = s.attach_screen_first();
            asked.ahead.and_then(|ahead| ahead.part(&asked.replay))
        };
        let (s, _input) = Session::new("local".into(), None, 80, 24);
        feed(&s, b"$ echo hi\r\nhi\r\n$ ");
        assert_eq!(part(&s), None, "a replay of a few lines");
        // Said line by line until a part goes ahead: from then its replay is more than twice the part.
        let mut ahead = None;
        for i in 0..200 {
            feed(&s, format!("line {i} of a build's output, as long as a line of one is\r\n").as_bytes());
            let replay = s.attach().replay.len();
            match part(&s) {
                Some(part) => {
                    assert!(replay - part.len() > part.len(), "line {i}: a part of {} bytes ahead of a replay of {replay}", part.len());
                    ahead.get_or_insert(i);
                }
                None => assert!(ahead.is_none(), "line {i}: no part of a replay longer than one that had it"),
            }
        }
        assert!(ahead.is_some_and(|i| i > 24), "a part went ahead from line {ahead:?}");
        // Lines redrawn above the last, as a pull's progress is: none of them stands alone.
        let (redrawn, _input) = Session::new("local".into(), None, 80, 24);
        for i in 0..400 {
            feed(&redrawn, format!("pulling layer {i}\r\n\x1b[1A\x1b[2Kpulled layer {i}\r\n").as_bytes());
        }
        assert_eq!(part(&redrawn), None);
        // A full-screen program: its replay is its screen.
        feed(&s, b"\x1b[?1049h\x1b[H\x1b[2JTOP 1\r\nload 0.5");
        let full = s.attach_screen_first();
        assert!(full.ahead.is_none() && full.replay.starts_with(b"\x1b[0m\x1b[?1049h"));
    }

    /// Goal 3, plan 01a1a59c2a8e step 5: a relay asks for one replay a gap, sets the output aside until
    /// it comes, and asks again for a gap after the one it asked for.
    #[test]
    fn g3_s5_a_relay_asks_for_a_replay_once_a_gap() {
        let mut r = Repair::default();
        assert!(!r.gap(0) && !r.waiting, "no gap, nothing asked");
        assert!(r.gap(1) && r.waiting, "a gap: a replay asked for, the output set aside");
        assert!(!r.gap(1), "the same gap: asked once");
        r.waiting = false;
        assert!(r.gap(3) && r.waiting, "gaps since: asked again");
    }

    #[test]
    fn backlog_is_bounded_and_replay_starts_at_a_line() {
        let (s, _input) = Session::new("local".into(), None, 80, 24);
        let line = b"0123456789abcdefghijklmnopqrstuvwxyz\r\n";
        for _ in 0..(BACKLOG_BYTES / line.len() + 500) {
            feed(&s, line);
        }
        let a = s.attach();
        assert!(a.replay.len() <= BACKLOG_BYTES + 64);
        // After the reset prefix the replay begins with a whole line.
        assert!(a.replay.get(4..).is_some_and(|r| r.starts_with(b"0123")));
    }

    /// Goal 11, plan 01a1a87b2e56 step 3: a slow viewer's frames are kept up to the session's backlog in
    /// bytes (its count of frames too), counted as the terminals' feeds' on `/metrics`; past it the viewer
    /// is told it fell behind, and goes on from after what it missed (goal 4, plan 01a1a59c2a9c step 5: the
    /// frames it held from before are let go of, so none older than the gap follows the repaint), and the
    /// repaint it's sent then holds the session's state.
    #[test]
    fn g11_s3_a_slow_viewers_frames_are_kept_up_to_the_backlog_in_bytes() {
        let (s, _input) = Session::new("local".into(), None, 80, 24);
        let mut slow = s.attach();
        let bound = FANOUT * crate::memory::ring::place::<Frame>() + BACKLOG_BYTES;
        assert_eq!(s.out.bound(), bound);
        assert!(crate::memory::owners::TERMINAL_FEEDS.bound().is_some_and(|b| b >= bound));
        let chunk = [b'x'; 32 * 1024];
        for _ in 0..(2 * BACKLOG_BYTES / chunk.len()) {
            feed(&s, &chunk);
            assert!(s.out.held() <= bound, "{} past {bound}", s.out.held());
        }
        assert!(matches!(slow.live.try_recv(), Err(async_broadcast::TryRecvError::Overflowed(n)) if n > 0), "told it fell behind");
        let mut kept = 0;
        while let Ok(Frame::Data(d)) = slow.live.try_recv() {
            kept += d.len();
        }
        assert_eq!(kept, 0, "nothing from before what it missed");
        feed(&s, b"after");
        assert!(matches!(slow.live.try_recv(), Ok(Frame::Data(d)) if &d[..] == b"after"), "it goes on from after the gap");
        assert!(s.attach().replay.len() >= BACKLOG_BYTES - 8192, "the repaint holds the backlog");
    }

    #[test]
    fn resizes_are_announced_once_and_clamped() {
        let (s, input) = Session::new("local".into(), None, 80, 24);
        let mut a = s.attach();
        s.send(Input::Resize { cols: 120, rows: 40 });
        s.send(Input::Resize { cols: 120, rows: 40 }); // unchanged: no frame, nothing to the PTY
        s.send(Input::Resize { cols: 1, rows: 5000 });
        let mut sizes = Vec::new();
        while let Ok(f) = a.live.try_recv() {
            if let Frame::Size { cols, rows } = f {
                sizes.push((cols, rows));
            }
        }
        assert_eq!(sizes, vec![(120, 40), (2, 1000)]);
        assert_eq!((s.info().cols, s.info().rows), (2, 1000));
        let mut sent = Vec::new();
        while let Ok(Input::Resize { cols, rows }) = input.try_recv() {
            sent.push((cols, rows));
        }
        assert_eq!(sent, vec![(120, 40), (2, 1000)]);
    }

    /// Goal 4, plan 01a1a59c2a9c step 5: a terminal's input queue (lock-free now, `inputs`) holds [`INPUTS`]
    /// keystrokes and pastes whatever each carries, as the channel it was did, in the order they came; one past
    /// them is dropped, as it was.
    #[test]
    fn g4_s5_a_terminals_input_holds_its_places_in_order_whatever_each_carries() {
        let (s, input) = Session::new("local".into(), None, 80, 24);
        let paste = |n: usize| n.is_multiple_of(256);
        for n in 0..INPUTS {
            s.send(Input::Data(if paste(n) { vec![b'p'; 1 << 20] } else { n.to_string().into_bytes() }));
        }
        s.send(Input::Data(b"one past".to_vec()));
        let mut got = 0;
        while let Ok(Input::Data(d)) = input.try_recv() {
            assert!(if paste(got) { d.len() == 1 << 20 } else { d == got.to_string().into_bytes() }, "input {got} out of order");
            got += 1;
        }
        assert_eq!(got, INPUTS, "as many as its places, the one past them dropped");
    }

    /// Goal 4, plan 01a1a59c2a9c step 5: a remote terminal's relay (lock-free now, `relay`) holds [`RELAY`]
    /// outputs whatever each carries, in order; output past them is a gap to repair (goal 3's), and its end
    /// waits for room on its own, after what came before it.
    #[test]
    fn g4_s5_a_terminals_relay_holds_its_places_and_its_end_comes_last() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let s = Session::detached("t1".into(), "agent:box".into(), None, 80, 24);
            let (tx, rx) = relay();
            let large = |n: usize| n.is_multiple_of(1024);
            for n in 0..RELAY {
                forward(&tx, Some(&s), TermOut::Data(if large(n) { vec![b'x'; 1 << 20] } else { n.to_le_bytes().to_vec() }));
            }
            anyhow::ensure!(s.gaps() == 0, "{} gaps within its places", s.gaps());
            forward(&tx, Some(&s), TermOut::Data(b"past".to_vec()));
            anyhow::ensure!(s.gaps() == 1, "output past its places is a gap: {}", s.gaps());
            forward(&tx, None, TermOut::Exit { code: Some(0), error: None });
            for n in 0..RELAY {
                match rx.recv().await {
                    Ok(TermOut::Data(d)) if large(n) => anyhow::ensure!(d.len() == 1 << 20, "output {n}"),
                    Ok(TermOut::Data(d)) => anyhow::ensure!(d == n.to_le_bytes(), "output {n} out of order"),
                    other => anyhow::bail!("output {n}: {other:?}"),
                }
            }
            let end = crate::rt::timeout(Duration::from_secs(5), rx.recv()).await;
            anyhow::ensure!(matches!(end, Ok(Ok(TermOut::Exit { code: Some(0), .. }))), "its end, last: {end:?}");
            Ok(())
        })
    }

    #[test]
    fn titles_exits_and_sweeping() {
        let sessions = Sessions::new();
        let (s, _input) = Session::new("local".into(), None, 80, 24);
        sessions.insert(&s);
        feed(&s, b"\x1b]0;claude: fixing tests\x07ready");
        assert_eq!(s.info().title, "claude: fixing tests");
        // Attached and live: never swept.
        let _a = s.attach();
        assert!(!sessions.sweep(Duration::ZERO));
        // Detached for longer than the idle limit: closed.
        s.detach();
        assert!(sessions.sweep(Duration::ZERO));
        assert!(s.close.is_cancelled());
        // Exited with nobody attached: forgotten.
        s.finish(Some(0), None);
        assert!(sessions.sweep(Duration::from_secs(3600)));
        assert!(sessions.get(&s.id).is_none());
        let late = s.attach();
        assert_eq!(late.ended, Some((Some(0), None)));
    }

    /// Goal 9: the sweep's due times are each session's own, and what moves one sooner tells it. Do:
    /// a session listed and watched, then its last viewer gone, then closed, then ended watched and
    /// unwatched. Expect: its listing tells; none due while watched; its viewer's going tells, and
    /// it's due at its idle end, which the sweep keeps to (nothing before, closed at it); closed, none
    /// (it waits for its end); its end tells, due its linger later while watched, at once unwatched.
    #[test]
    fn g9_a_sessions_sweep_is_due_at_its_own_times() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let idle = Duration::from_secs(600);
            let sessions = Sessions::new();
            let (s, _input) = Session::new("local".into(), None, 80, 24);
            async fn told(w: crate::rt::Listen<'_>) -> bool {
                crate::rt::timeout(Duration::from_millis(500), w).await.is_ok()
            }
            let w = sessions.sweeping();
            sessions.insert(&s);
            anyhow::ensure!(told(w).await, "a session listed tells the sweep");
            let a = s.attach();
            anyhow::ensure!(sessions.due(idle).is_none(), "watched and running: nothing due");
            let w = sessions.sweeping();
            s.detach();
            anyhow::ensure!(told(w).await, "its last viewer going tells the sweep");
            let due = sessions.due(idle).ok_or_else(|| anyhow::anyhow!("nothing due once unwatched"))?;
            let end = s.born + Duration::from_nanos(s.active.load(std::sync::atomic::Ordering::Acquire)) + idle;
            anyhow::ensure!(due == end, "due at its idle end: {due:?} {end:?}");
            anyhow::ensure!(!sessions.sweep(idle) && !s.close.is_cancelled(), "not before its idle end");
            anyhow::ensure!(sessions.sweep(Duration::ZERO) && s.close.is_cancelled(), "closed at its idle end");
            anyhow::ensure!(sessions.due(Duration::ZERO).is_none() && !sessions.sweep(Duration::ZERO), "closed: nothing more until it ends");
            let _again = s.attach();
            let w = sessions.sweeping();
            s.finish(Some(0), None);
            anyhow::ensure!(told(w).await, "its end tells the sweep");
            let ended = s.ended().map(|e| e.at).ok_or_else(|| anyhow::anyhow!("not ended"))?;
            anyhow::ensure!(sessions.due(idle) == Some(ended + EXITED_LINGER * 10), "ended and watched: due its linger later");
            s.detach();
            drop(a);
            anyhow::ensure!(sessions.due(idle) == Some(ended), "ended and unwatched: due at once");
            anyhow::ensure!(sessions.sweep(idle) && sessions.get(&s.id).is_none(), "and gone at it");
            Ok(())
        })
    }

    /// Regression: `Answer::Unanswered` on `TermOpen` must retry once with the same idempotent
    /// session ID and surface an explicit error if the retry also goes unanswered (never silently
    /// leaving a black terminal), while succeeding if the retry is `Taken` or runner output arrives
    /// concurrently.
    #[test]
    fn term_open_unanswered_retries_once_and_surfaces_explicit_error() -> anyhow::Result<()> {
        use crate::wire::commands::Answer;
        use std::sync::OnceLock;
        use std::sync::atomic::{AtomicUsize, Ordering};

        crate::rt::block_on(async {
            // Case 1: initial Unanswered -> retries once with same session ID -> second Unanswered fails cleanly.
            let (s, input) = Session::new("agent:box".into(), None, 80, 24);
            let (_out_tx, out_rx) = relay();
            let retry_count = Arc::new(AtomicUsize::new(0));
            let retry_id = Arc::new(OnceLock::<String>::new());
            let close_sent = Arc::new(OnceLock::<String>::new());
            let retry_count_cb = Arc::clone(&retry_count);
            let retry_id_cb = Arc::clone(&retry_id);
            let close_sent_cb = Arc::clone(&close_sent);
            let open_msg = ServerMsg::TermOpen { session: s.id.clone(), cols: 80, rows: 24, command: None };
            let initial: OpenFut = Box::pin(async { Answer::Unanswered { why: "first timeout".into() } });
            drive_remote_relay(
                Arc::clone(&s),
                "box".to_owned(),
                out_rx,
                input,
                Some(initial),
                Some(open_msg),
                move |msg| {
                    retry_count_cb.fetch_add(1, Ordering::Relaxed);
                    if let ServerMsg::TermOpen { session, .. } = msg {
                        let _ = retry_id_cb.set(session);
                    }
                    Box::pin(async { Answer::Unanswered { why: "second timeout".into() } })
                },
                move |msg| {
                    let close_cb = Arc::clone(&close_sent_cb);
                    async move {
                        if let ServerMsg::TermClose { session } = msg {
                            let _ = close_cb.set(session);
                        }
                    }
                },
                || async {},
                |_| {},
            )
            .await;
            anyhow::ensure!(retry_count.load(Ordering::Relaxed) == 1, "expected exactly one retry, got {}", retry_count.load(Ordering::Relaxed));
            anyhow::ensure!(retry_id.get().map(String::as_str) == Some(s.id.as_str()), "retry must reuse idempotent session id, got {:?}", retry_id.get());
            anyhow::ensure!(close_sent.get().map(String::as_str) == Some(s.id.as_str()), "OpenDecision::Fail must send ServerMsg::TermClose to prevent orphaned runner PTY");
            let ended = s.ended().ok_or_else(|| anyhow::anyhow!("session must end with explicit error on repeated Unanswered"))?;
            anyhow::ensure!(
                ended.error.as_deref().is_some_and(|e| e.contains("did not answer") && e.contains("second timeout")),
                "expected explicit unanswered error, got {:?}",
                ended.error
            );

            // Case 2: initial Unanswered -> retry returns Taken -> live output flows and session completes cleanly.
            let (s2, input2) = Session::new("agent:box".into(), None, 80, 24);
            let (out_tx2, out_rx2) = relay();
            let retries2 = Arc::new(AtomicUsize::new(0));
            let retries2_seen = Arc::clone(&retries2);
            let out_tx2_feed = out_tx2.clone();
            let open_msg2 = ServerMsg::TermOpen { session: s2.id.clone(), cols: 80, rows: 24, command: None };
            let initial2: OpenFut = Box::pin(async { Answer::Unanswered { why: "transient".into() } });
            drive_remote_relay(
                Arc::clone(&s2),
                "box".to_owned(),
                out_rx2,
                input2,
                Some(initial2),
                Some(open_msg2),
                move |_| {
                    retries2_seen.fetch_add(1, Ordering::Relaxed);
                    let tx = out_tx2_feed.clone();
                    Box::pin(async move {
                        let _ = tx.try_send(TermOut::Data(b"prompt$ ".to_vec()));
                        let _ = tx.try_send(TermOut::Exit { code: Some(0), error: None });
                        Answer::Taken
                    })
                },
                |_| async {},
                || async {},
                |_| {},
            )
            .await;
            anyhow::ensure!(retries2.load(Ordering::Relaxed) == 1, "expected 1 retry");
            let ended2 = s2.ended().ok_or_else(|| anyhow::anyhow!("session2 should finish on Exit"))?;
            anyhow::ensure!(ended2.code == Some(0) && ended2.error.is_none(), "expected clean exit after retry, got code={:?} error={:?}", ended2.code, ended2.error);
            let snap = s2.attach();
            anyhow::ensure!(String::from_utf8_lossy(&snap.replay).contains("prompt$ "), "output lost after retry");
            Ok(())
        })
    }

    /// Performance + correctness: live terminal output must NEVER run `vt100::Parser::process`
    /// synchronously (`vt100_builds == 0` while streaming 512 KiB of ANSI/OSC/resize traffic), while
    /// still updating OSC title live and materializing an accurate screen on attach.
    #[test]
    fn lazy_vt100_skips_parse_on_live_output_and_materializes_accurate_screen_on_attach() {
        let (s, _input) = Session::new("local".into(), None, 80, 24);
        let chunk = Bytes::from(format!("\x1b[32m{}\x1b[0m\r\n", "A".repeat(4000)));
        for _ in 0..130 {
            s.output_bytes(chunk.clone());
        }
        s.output_bytes(Bytes::from_static(b"\x1b]0;build: 100%\x07"));
        s.send(Input::Resize { cols: 100, rows: 30 });
        s.output_bytes(Bytes::from_static(b"\x1b[2J\x1b[HREADY-LAZY-SCREEN\r\n"));
        assert_eq!(s.vt100_builds.load(std::sync::atomic::Ordering::Relaxed), 0, "live terminal output must not construct vt100::Parser");
        assert_eq!(s.info().title, "build: 100%", "SIMD scanner must still extract OSC title live");

        let attached = s.attach_screen_first();
        assert_eq!(s.vt100_builds.load(std::sync::atomic::Ordering::Relaxed), 1, "vt100::Parser must be built lazily on attach only");
        let replay_str = String::from_utf8_lossy(&attached.replay);
        assert!(replay_str.contains("READY-LAZY-SCREEN"), "lazy vt100 replay missing final visible line: {replay_str:?}");
        if let Some(ahead) = attached.ahead
            && let Some(part) = ahead.part(&attached.replay)
        {
            assert!(String::from_utf8_lossy(&part).contains("READY-LAZY-SCREEN"));
        }

        // Alt-screen transition is tracked accurately and materialized on attach.
        s.output_bytes(Bytes::from_static(b"\x1b[?1049h\x1b[HALT-PANE"));
        assert_eq!(s.vt100_builds.load(std::sync::atomic::Ordering::Relaxed), 1, "alt-screen live output still does not run vt100");
        let alt_attached = s.attach_screen_first();
        assert_eq!(s.vt100_builds.load(std::sync::atomic::Ordering::Relaxed), 2);
        let alt_str = String::from_utf8_lossy(&alt_attached.replay);
        assert!(alt_str.contains("ALT-PANE"), "lazy alt-screen missing content: {alt_str:?}");
        assert!(alt_attached.ahead.is_none(), "full-screen alt-screen replay is already the screen");

        // Brand-new small plain-text terminal replay (<= 4096 B) skips vt100 entirely and works inline.
        let (small, _) = Session::new("local".into(), None, 80, 24);
        small.output_bytes(Bytes::from_static(b"hello$ "));
        let small_attached = small.attach_screen_first();
        assert_eq!(small.vt100_builds.load(std::sync::atomic::Ordering::Relaxed), 0, "plain-text replay needs zero vt100 builds");
        assert!(small_attached.replay.len() <= 4096);
        assert!(String::from_utf8_lossy(&small_attached.replay).contains("hello$ "));
    }

    /// Preemption: Ctrl+C / keystrokes must preempt queued output floods in `drive_remote_relay` so
    /// interactive cancellation is never trapped behind thousands of output frames.
    #[test]
    fn ctrl_c_input_preempts_output_flood_in_remote_relay() -> anyhow::Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        crate::rt::block_on(async {
            let (s, input) = Session::new("agent:box".into(), None, 80, 24);
            let (out_tx, out_rx) = relay();
            for i in 0..500u32 {
                let _ = out_tx.try_send(TermOut::Data(format!("flood-{i}\r\n").into_bytes()));
            }
            s.send(Input::Data(vec![0x03]));
            let hits = Arc::new(AtomicUsize::new(0));
            let bytes_before = Arc::new(AtomicUsize::new(usize::MAX));
            let hits_in = Arc::clone(&hits);
            let bytes_before_in = Arc::clone(&bytes_before);
            let s_in = Arc::clone(&s);
            let s_close = Arc::clone(&s);
            drive_remote_relay(
                Arc::clone(&s),
                "box".to_owned(),
                out_rx,
                input,
                None,
                None,
                |_| Box::pin(async { crate::wire::commands::Answer::Taken }),
                move |msg| {
                    let h = Arc::clone(&hits_in);
                    let b = Arc::clone(&bytes_before_in);
                    let sess = Arc::clone(&s_in);
                    let closer = Arc::clone(&s_close);
                    async move {
                        if let ServerMsg::TermInput { data, .. } = msg
                            && data == [0x03]
                        {
                            h.fetch_add(1, Ordering::Relaxed);
                            b.store(if sess.is_empty() { 0 } else { sess.attach().replay.len() }, Ordering::Relaxed);
                            closer.close.cancel();
                        }
                    }
                },
                || async {},
                |_| {},
            )
            .await;
            anyhow::ensure!(hits.load(Ordering::Relaxed) == 1, "Ctrl+C must be delivered, got {}", hits.load(Ordering::Relaxed));
            let seen = bytes_before.load(Ordering::Relaxed);
            anyhow::ensure!(
                seen == 0,
                "Ctrl+C must preempt queued output flood (0 output bytes processed before Ctrl+C), got {seen}"
            );
            Ok(())
        })
    }

    /// Regression (P1 #2): UTF-8 continuation bytes `0x9B`, `0x9C`, `0x9D` (e.g. Claude Code's
    /// `✳` = `0xE2 0x9C 0xB3`, Starship's `❯` = `0xE2 0x9D 0xAF`, `⛔` = `0xE2 0x9B 0x94`) must
    /// NEVER be treated as 8-bit C1 controls! Titles must be preserved verbatim and plain UTF-8
    /// prompts must not trigger `saw_esc` or trap `TermScanner` in `OscIgnore`.
    #[test]
    fn term_scanner_preserves_utf8_titles_and_prompts_without_c1_corruption() {
        // Plain UTF-8 symbols containing 0x9B / 0x9C / 0x9D must not trigger saw_esc or trap state.
        let mut scanner = TermScanner::default();
        scanner.scan("❯ ".as_bytes()); // U+276F = E2 9D AF (contains 0x9D)
        assert!(!scanner.saw_esc, "Starship prompt ❯ must not set saw_esc");
        assert!(matches!(scanner.state, ScanState::Ground), "❯ must leave scanner in Ground");

        scanner.scan("⛔ ".as_bytes()); // U+26D4 = E2 9B 94 (contains 0x9B)
        assert!(!scanner.saw_esc, "⛔ (0x9B) must not set saw_esc");
        assert!(matches!(scanner.state, ScanState::Ground));

        // Claude Code OSC 0 title containing ✳ (U+2733 = E2 9C B3, containing 0x9C!).
        scanner.scan("\x1b]0;✳ Claude Code\x07".as_bytes());
        assert_eq!(scanner.title, "✳ Claude Code", "0x9C inside UTF-8 ✳ must not prematurely terminate OSC title");
        assert!(matches!(scanner.state, ScanState::Ground));

        // ST-terminated OSC 2 title containing both ✳ and ❯.
        scanner.scan("\x1b]2;✳ ❯ build\x1b\\".as_bytes());
        assert_eq!(scanner.title, "✳ ❯ build");
        assert!(matches!(scanner.state, ScanState::Ground));

        // Plain prompt session containing ❯ stays on the zero-vt100 fast path.
        let (s, _in) = Session::new("local".into(), None, 80, 24);
        s.output("❯ ls\r\n".as_bytes());
        let att = s.attach();
        assert_eq!(s.vt100_builds.load(std::sync::atomic::Ordering::Relaxed), 0, "UTF-8 prompt without ESC must not invoke vt100");
        assert!(String::from_utf8_lossy(&att.replay).contains("❯ ls"));
    }

    /// Regression (P2 #6b): trimming past 256 KiB must preserve persistent shell input modes
    /// (bracketed paste `?2004h`, app cursor `?1h`), advance cleanly past any bisected escape
    /// sequence (never splitting `\x1b[?1049h`), and preserve top rows of full-screen alt-screen
    /// TUIs drawn >256 KiB ago.
    #[test]
    fn alt_screen_tui_and_input_modes_survive_past_256kib_trim_and_escape_boundary() -> anyhow::Result<()> {
        // 1. Shell enables bracketed paste + app cursor, then outputs > 300 KiB of plain lines.
        let (shell, _in) = Session::new("local".into(), None, 80, 24);
        shell.output(b"\x1b[?2004h\x1b[?1h");
        let line = Bytes::from(format!("{}\r\n", "x".repeat(1000)));
        for _ in 0..320 {
            shell.output_bytes(line.clone());
        }
        let att = shell.attach();
        let replay_str = String::from_utf8_lossy(&att.replay);
        assert!(replay_str.contains("\x1b[?2004h"), "bracketed paste mode must survive >256 KiB trim");
        assert!(replay_str.contains("\x1b[?1h"), "app cursor mode must survive >256 KiB trim");

        // 2. Full-screen alt-screen TUI draws a static row 1 banner, then > 300 KiB of partial row-20 updates.
        let (tui, _in2) = Session::new("local".into(), None, 80, 24);
        tui.output(b"\x1b[?1049h\x1b[?2004h\x1b[1;1HTOP-BANNER-AT-ROW-1\x1b[20;1Hinitial");
        let update = Bytes::from(format!("\x1b[20;1H{}\x1b[K", "y".repeat(60)));
        for _ in 0..5000 {
            tui.output_bytes(update.clone());
        }
        tui.output(b"\x1b[20;1HBOTTOM-LATEST");
        crate::rt::block_on(async move {
            let (att_ws, screen) = tui.attach_for_ws(true).await;
            anyhow::ensure!(screen.is_none(), "alt-screen TUI replay is already the screen");
            let mut verify = vt100::Parser::new(24, 80, 0);
            verify.process(&att_ws.replay);
            let contents = verify.screen().contents();
            anyhow::ensure!(verify.screen().alternate_screen(), "TUI must still be in alt-screen after >256 KiB");
            anyhow::ensure!(contents.contains("TOP-BANNER-AT-ROW-1"), "static TUI top row lost past 256 KiB trim:\n{contents}");
            anyhow::ensure!(contents.contains("BOTTOM-LATEST"), "latest TUI row missing:\n{contents}");
            anyhow::ensure!(String::from_utf8_lossy(&att_ws.replay).contains("\x1b[?2004h"), "TUI bracketed paste mode lost");
            Ok(())
        })?;

        // 3. Trim boundary landing inside `\x1b[?1049h` advances cleanly without bisecting it.
        let (bisect, _in3) = Session::new("local".into(), None, 80, 24);
        let mut chunk = vec![b'a'; 100];
        chunk.extend_from_slice(b"\x1b[?1049h\x1b[1;1HBISECT-SAFE");
        chunk.extend_from_slice(&[b'b'; 100]);
        let chunk_len = chunk.len(); // 225 bytes; `\x1b[?1049h` sits at bytes 100..108.
        bisect.output_bytes(Bytes::from(chunk));
        // Push exact `BACKLOG_BYTES - chunk_len + 103` bytes of row-20 cursor-addressed updates
        // so the trim excess is EXACTLY 103 (right in the middle of `\x1b[?1049h`) without scrolling row 1.
        let need = BACKLOG_BYTES - chunk_len + 103;
        let mut filler = Vec::with_capacity(need);
        let row20 = format!("\x1b[20;1H{}", " ".repeat(57)); // 64 bytes, stays on row 20.
        while filler.len() + row20.len() <= need {
            filler.extend_from_slice(row20.as_bytes());
        }
        let rem = need.saturating_sub(filler.len());
        filler.extend(std::iter::repeat_n(b' ', rem));
        assert_eq!(filler.len(), need);
        bisect.output_bytes(Bytes::from(filler));
        let att3 = bisect.attach();
        let mut v3 = vt100::Parser::new(24, 80, 0);
        v3.process(&att3.replay);
        assert!(v3.screen().alternate_screen(), "bisected \\x1b[?1049h at trim cut must keep alt_screen intact");
        assert!(v3.screen().contents().contains("BISECT-SAFE"), "content after bisected escape must survive:\n{}", v3.screen().contents());

        // 4. Escape sequence split across TWO separate `BacklogEntry::Data` chunks right at the
        // 256 KiB trim frontier still preserves `alt_screen` via persistent `front_scanner` AND
        // never leaks the partial continuation tail `"9h"` onto row 1 (write `SPLIT-OK` on row 2
        // so any leaked `"9h"` on row 1 remains visible and fails the assertion).
        let (split, _in4) = Session::new("local".into(), None, 80, 24);
        let mut c1 = vec![b'a'; 100];
        c1.extend_from_slice(b"\x1b[?104"); // 6 bytes, ends mid-CSI!
        let c1_len = c1.len(); // 106 bytes
        let c2 = Bytes::from_static(b"9h\x1b[2;1HSPLIT-OK"); // completes `\x1b[?1049h`, paints row 2!
        let c2_len = c2.len();
        split.output_bytes(Bytes::from(c1.clone()));
        split.output_bytes(c2.clone());
        let need4 = BACKLOG_BYTES - (c1_len + c2_len) + c1_len; // exact excess == c1_len (106)!
        let mut filler4 = Vec::with_capacity(need4);
        while filler4.len() + row20.len() <= need4 {
            filler4.extend_from_slice(row20.as_bytes());
        }
        let rem4 = need4.saturating_sub(filler4.len());
        filler4.extend(std::iter::repeat_n(b' ', rem4));
        split.output_bytes(Bytes::from(filler4));
        let att4 = split.attach();
        let mut v4 = vt100::Parser::new(24, 80, 0);
        v4.process(&att4.replay);
        let contents4 = v4.screen().contents();
        assert!(v4.screen().alternate_screen(), "escape split across two chunks at trim frontier must keep alt_screen intact");
        assert!(contents4.contains("SPLIT-OK"), "content after split escape must survive:\n{contents4}");
        assert!(!contents4.contains("9h"), "split-escape continuation tail must never leak onto row 1:\n{contents4}");

        // 5. Same split escape where trim excess ALSO evicts part of chunk 2 (`9h\x1b[2;1HSPLIT-OK`)
        // into `alt_front_parser` in the same trim pass: row 2 banner survives and `"9h"` never leaks.
        let (split_deep, _in5) = Session::new("local".into(), None, 80, 24);
        split_deep.output_bytes(Bytes::from(c1));
        split_deep.output_bytes(c2);
        let need5 = BACKLOG_BYTES + 128; // evicts all of c1 AND all of c2 into alt_front_parser!
        let mut filler5 = Vec::with_capacity(need5);
        while filler5.len() + row20.len() <= need5 {
            filler5.extend_from_slice(row20.as_bytes());
        }
        let rem5 = need5.saturating_sub(filler5.len());
        filler5.extend(std::iter::repeat_n(b' ', rem5));
        split_deep.output_bytes(Bytes::from(filler5));
        let att5 = split_deep.attach();
        let mut v5 = vt100::Parser::new(24, 80, 0);
        v5.process(&att5.replay);
        let contents5 = v5.screen().contents();
        assert!(v5.screen().alternate_screen(), "deep-trimmed split escape must stay in alt_screen");
        assert!(contents5.contains("SPLIT-OK"), "content evicted from chunk 2 after split escape must survive:\n{contents5}");
        assert!(!contents5.contains("9h"), "split-escape tail must never leak when chunk 2 is also evicted:\n{contents5}");
        Ok(())
    }
}
