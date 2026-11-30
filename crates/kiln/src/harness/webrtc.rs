//! Streams to their viewers over WebRTC (docs/previews.md, "WebRTC"). With `[server] webrtc_addr`
//! set, a viewer's socket (`crate::api`'s `stream_view`) offers a peer connection and the server
//! answers it: an ICE-lite peer on per-interface UDP sockets (str0m, sans-IO, driven here). A
//! stream's chunks go out as RTP as its runner encoded them (H.264, VP8, VP9 or AV1; Opus for its
//! sound): nothing is decoded or encoded again. What a viewer loses is sent again (NACK) or, past
//! that, mended by a key frame asked of the runner (PLI). TWCC bandwidth estimation (BWE) paces
//! egress and feeds target bitrate estimates back to the runner's encoder. The socket stays: a
//! stream's events and what's done in it always go over it, and its chunks too until the peer plays
//! (and again if the peer goes).

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use bytes::Bytes;
use futures::FutureExt as _;
use hyper_rt::udp::UdpSocket;
use serde_json::Value;
use str0m::bwe::{Bitrate, BweKind};
use str0m::change::SdpOffer;
use str0m::channel::ChannelId;
use str0m::crypto::CryptoProvider;
use str0m::crypto::dtls::DtlsCert;
use str0m::format::{Codec, PayloadParams};
use str0m::media::{Frequency, MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::rtp::Extension;
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc};

use crate::hub::Hub;
use crate::rcu::Rcu;

/// Peers at once, every viewer's together.
pub const MOST: usize = 1024;
/// Reliable control messages (add/remove peer, Trickle ICE candidates, DataChannel sends) queued
/// ahead of the loop: separated from media chunks so bursts never drop peer lifecycle events.
const CTRL_QUEUED: usize = 4096;
/// Media chunks waiting for peers before one is dropped (the next key frame mends it).
const QUEUED: usize = 4096;
/// What a peer has told its viewer's socket and the socket hasn't taken yet, at the most: as many as the
/// channel it waited in held. Past it what the peer says is dropped, as it was.
const SAID: usize = 16;
/// A peer that hasn't connected by then goes (its viewer can't reach this server's port).
const CONNECT_WITHIN: Duration = Duration::from_secs(30);
/// Grace period after transient `IceConnectionState::Disconnected` for STUN consent freshness or
/// ICE restart before tearing the peer down.
const DISCONNECT_GRACE: Duration = Duration::from_secs(5);
/// Rotate the server's self-signed DTLS certificate periodically so long-running servers never
/// serve an expired certificate to new viewers.
const CERT_ROTATE_EVERY: Duration = Duration::from_secs(12 * 3600);
/// Initial BWE pacing estimate (4 Mb/s) and desired probe ceiling (25 Mb/s, matching encoder cap).
const INITIAL_BWE_BPS: u64 = 4_000_000;
const DESIRED_BWE_BPS: u64 = 25_000_000;
const MIN_BWE_BPS: u64 = 250_000;
/// Minimum interval and relative change before forwarding a new BWE bitrate estimate.
const BITRATE_MIN_INTERVAL: Duration = Duration::from_secs(1);
/// Datagrams taken at a time per ready socket before yielding a turn.
const BATCH: usize = 64;
/// Control commands drained per loop turn.
const CTRL_BATCH: usize = 64;
/// Media chunks drained per loop turn before yielding to check control / sockets / timers.
const MEDIA_BATCH: usize = 32;
/// Packets one peer sends at once before yielding back to the loop.
const MOST_AT_ONCE: u32 = 256;
/// Maximum SCTP DataChannel buffered bytes before applying backpressure (drop outbound message).
const DC_MAX_BUFFERED: usize = 65_536;
/// Maximum accepted inbound SCTP DataChannel message size (bytes).
pub const DC_MAX_INBOUND: usize = 65_536;
/// Maximum reusable reassembly buffer retained on a peer (bytes); larger frames shrink back.
const REASSEMBLE_KEEP_MAX: usize = 4 << 20;
/// Hard ceiling on total bytes accepted for a single multi-part frame reassembly (16 MiB).
const MAX_REASSEMBLE_BYTES: usize = 16 << 20;
/// Maximum age of an incomplete multi-part frame before discarding it.
const REASSEMBLE_TTL: Duration = Duration::from_secs(2);
/// Best-effort OS socket receive/send buffer target for WebRTC UDP sockets.
const UDP_BUF_BYTES: usize = 4 << 20;
/// Maximum distinct remote socket addresses tracked per peer (NAT rebinding cap).
const MAX_REMOTE_ADDRS: usize = 16;

/// str0m's code, behind an unwind boundary: what it panics on (a viewer's offer, a datagram from
/// anyone) ends that peer, and nothing else.
fn contained<R>(op: impl FnOnce() -> R) -> Option<R> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(op)).ok()
}

/// What a peer tells its viewer's socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Said {
    /// Connected: it starts from a key frame (asked of the runner).
    Connected,
    /// Its viewer lost a picture it can't do without: a key frame.
    Keyframe,
    /// Estimated egress bandwidth (bits/sec) from TWCC/REMB BWE, throttled.
    Bitrate(u64),
    /// Incoming message on a viewer-opened reliable ordered SCTP DataChannel.
    DataChannel { binary: bool, data: Bytes },
    /// Incoming DataChannel message exceeded [`DC_MAX_INBOUND`] and was refused.
    DataChannelOversized(usize),
    /// It's gone, and why.
    Gone(String),
}

/// The server's WebRTC: off until [`run`] has its socket(s).
pub struct Webrtc {
    on: OnceLock<On>,
    ctrl_tx: crate::memory::queue::Sender<Ctrl>,
    ctrl_rx: crate::memory::queue::Receiver<Ctrl>,
    media_tx: crate::memory::queue::Sender<MediaCmd>,
    media_rx: crate::memory::queue::Receiver<MediaCmd>,
    next: AtomicU64,
}

/// Active DTLS certificate and when it was generated (rotated via lock-free [`Rcu`]).
struct CertState {
    cert: DtlsCert,
    generated_at: Instant,
}

/// What every peer is made with: where viewers reach it, its rotating certificate, its crypto.
struct On {
    candidates: Vec<SocketAddr>,
    cert: Rcu<CertState>,
    crypto: Arc<CryptoProvider>,
}

impl On {
    fn new(candidates: Vec<SocketAddr>, crypto: Arc<CryptoProvider>, now: Instant) -> anyhow::Result<Self> {
        let cert = crypto.dtls_provider.generate_certificate().ok_or_else(|| anyhow::anyhow!("WebRTC has no DTLS certificate"))?;
        Ok(Self { candidates, cert: Rcu::new(CertState { cert, generated_at: now }), crypto })
    }

    /// Current DTLS certificate, rotating lock-free once older than `rotate_every`.
    fn current_cert(&self, now: Instant, rotate_every: Duration) -> anyhow::Result<DtlsCert> {
        let cur = self.cert.load();
        if now.saturating_duration_since(cur.generated_at) < rotate_every {
            return Ok(cur.cert.clone());
        }
        drop(cur);
        let fresh = self.crypto.dtls_provider.generate_certificate().ok_or_else(|| anyhow::anyhow!("WebRTC failed to rotate DTLS certificate"))?;
        self.cert.set(CertState { cert: fresh.clone(), generated_at: now });
        tracing::info!("rotated WebRTC DTLS certificate");
        Ok(fresh)
    }
}

impl Default for Webrtc {
    fn default() -> Self {
        // Lock-free (`crate::memory::queue`; goal 5, plan 01a1a59c2aae, its top goal): separate
        // reliable control queue (Add/Gone/Candidate/DataSend) from droppable media queue (Chunk)
        // so video bursts can never drop peer teardown or Trickle ICE candidates.
        let (ctrl_tx, ctrl_rx) = crate::memory::queue::places(&crate::memory::owners::CHANNELS, CTRL_QUEUED);
        let (media_tx, media_rx) = crate::memory::queue::places(&crate::memory::owners::CHANNELS, QUEUED);
        Self { on: OnceLock::new(), ctrl_tx, ctrl_rx, media_tx, media_rx, next: AtomicU64::new(1) }
    }
}

enum Ctrl {
    Add(Box<Peering>),
    Candidate { id: u64, candidate: String },
    DataSend { id: u64, binary: bool, data: Bytes },
    Gone(u64),
}

struct MediaCmd {
    id: u64,
    data: Bytes,
    handed: Instant,
}

/// A viewer's peer, as its socket holds it; dropped, it goes.
pub struct Peer {
    id: u64,
    ctrl: crate::memory::queue::Sender<Ctrl>,
    media: crate::memory::queue::Sender<MediaCmd>,
    pub said: crate::memory::queue::Receiver<Said>,
}

impl Peer {
    /// A chunk of its stream (`crate::browser::stream::frame`), to send.
    pub fn chunk(&self, data: &Bytes) {
        let _ = self.media.try_send(MediaCmd { id: self.id, data: data.clone(), handed: Instant::now() });
    }

    /// Trickle ICE: add a remote candidate discovered by the viewer after the initial offer.
    /// Empty candidate strings (browser end-of-candidates) are treated as a clean no-op.
    pub fn add_remote_candidate(&self, sdp_mid: Option<String>, candidate: String) -> bool {
        let _ = sdp_mid; // str0m bundles all media on one ICE transport
        let trimmed = candidate.trim();
        if trimmed.is_empty() {
            return true;
        }
        self.ctrl.try_send(Ctrl::Candidate { id: self.id, candidate: trimmed.to_owned() }).is_ok()
    }

    /// Send an application message over the peer's SCTP DataChannel (if one was opened by the
    /// viewer), subject to strict `buffered_amount() < 65_536` backpressure in the loop.
    pub fn send_data(&self, binary: bool, data: Bytes) -> bool {
        self.ctrl.try_send(Ctrl::DataSend { id: self.id, binary, data }).is_ok()
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.ctrl.try_send(Ctrl::Gone(self.id));
    }
}

impl Webrtc {
    /// Whether viewers may offer peers.
    pub fn on(&self) -> bool {
        self.on.get().is_some()
    }

    /// A viewer's offer (SDP) for a stream whose picture is `codec` (WebCodecs' string): its peer,
    /// and the answer (SDP).
    pub fn offer(&self, codec: &str, sdp: &str) -> anyhow::Result<(Peer, String)> {
        let on = self.on.get().ok_or_else(|| anyhow::anyhow!("WebRTC is off on this server (`[server] webrtc_addr`)"))?;
        let family = family(codec).ok_or_else(|| anyhow::anyhow!("a stream in {codec} doesn't go over WebRTC"))?;
        anyhow::ensure!(offers(sdp, family), "this browser's WebRTC doesn't take {codec}");
        let (video, audio) = mids(sdp);
        anyhow::ensure!(video.is_some(), "its offer takes no picture");
        let now = Instant::now();
        let cert = on.current_cert(now, CERT_ROTATE_EVERY)?;
        let (rtc, answer, local_ufrag) = contained(|| -> anyhow::Result<(Rtc, String, String)> {
            let offer = SdpOffer::from_sdp_string(sdp).map_err(|e| anyhow::anyhow!("its offer: {e}"))?;
            // Its pictures say they're to be shown as they come (playout delay 0, the viewer's offer
            // takes it): a browser otherwise holds one back now and then to smooth a video's pace,
            // which a page that changes when it does hasn't. BWE (TWCC) paces egress bursts and
            // feeds target bitrate estimates back to the runner's encoder.
            let mut rtc = Rtc::builder()
                .set_ice_lite(true)
                .set_dtls_cert(cert)
                .set_crypto_provider(on.crypto.clone())
                .set_extension(5, Extension::PlayoutDelay)
                .enable_bwe(Some(Bitrate::bps(INITIAL_BWE_BPS)))
                .build(now);
            rtc.bwe().set_desired_bitrate(Bitrate::bps(DESIRED_BWE_BPS));
            for at in &on.candidates {
                let c = Candidate::host(*at, "udp").map_err(|e| anyhow::anyhow!("a candidate at {at}: {e}"))?;
                rtc.add_local_candidate(c);
            }
            let answer = rtc.sdp_api().accept_offer(offer).map_err(|e| anyhow::anyhow!("its offer: {e}"))?;
            let local_ufrag = rtc.direct_api().local_ice_credentials().ufrag;
            Ok((rtc, answer.to_sdp_string(), local_ufrag))
        })
        .unwrap_or_else(|| Err(anyhow::anyhow!("its offer couldn't be taken")))?;
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        // Lock-free, as the loop's queues: the loop tells on its shard, the viewer's socket waits on its own.
        let (tell, said) = crate::memory::queue::places(&crate::memory::owners::CHANNELS, SAID);
        self.ctrl_tx
            .try_send(Ctrl::Add(Box::new(Peering::new(id, rtc, local_ufrag, family, (video, audio), tell, now))))
            .map_err(|_| anyhow::anyhow!("WebRTC is busy here"))?;
        Ok((Peer { id, ctrl: self.ctrl_tx.clone(), media: self.media_tx.clone(), said }, answer))
    }
}

/// The codec family of a WebCodecs codec string (`avc1.42E01f`, `vp8`, `vp09.00.10.08`, `av01…`).
fn family(codec: &str) -> Option<Codec> {
    let c = codec.trim().to_ascii_lowercase();
    if c.starts_with("avc1") || c.starts_with("avc3") || c == "h264" {
        Some(Codec::H264)
    } else if c == "vp8" {
        Some(Codec::Vp8)
    } else if c.starts_with("vp09") || c == "vp9" {
        Some(Codec::Vp9)
    } else if c.starts_with("av01") || c == "av1" {
        Some(Codec::Av1)
    } else {
        None
    }
}

/// An offer's picture and sound (their mids, from its `m=` sections): str0m says them only once
/// its peer has connected.
fn mids(sdp: &str) -> (Option<Mid>, Option<Mid>) {
    let (mut video, mut audio, mut kind) = (None, None, "");
    for l in sdp.lines().map(str::trim) {
        if let Some(m) = l.strip_prefix("m=") {
            kind = m.split(' ').next().unwrap_or("");
        } else if let Some(mid) = l.strip_prefix("a=mid:").map(str::trim).filter(|m| !m.is_empty()) {
            match kind {
                "video" if video.is_none() => video = Some(Mid::from(mid)),
                "audio" if audio.is_none() => audio = Some(Mid::from(mid)),
                _ => {}
            }
        }
    }
    (video, audio)
}

/// Whether an offer (SDP) takes `family` at all.
fn offers(sdp: &str, family: Codec) -> bool {
    let name = match family {
        Codec::H264 => "H264/90000",
        Codec::Vp8 => "VP8/90000",
        Codec::Vp9 => "VP9/90000",
        Codec::Av1 => "AV1/90000",
        _ => return false,
    };
    sdp.lines().any(|l| l.trim().strip_prefix("a=rtpmap:").and_then(|r| r.split_once(' ')).is_some_and(|(_, c)| c.trim().eq_ignore_ascii_case(name)))
}

/// The payload type to send `family` on, of those its viewer takes. H.264 in fragments
/// (packetization mode 1), constrained baseline first (what kiln encodes), else any profile: a
/// baseline, main or high decoder decodes constrained baseline too.
fn pick<'a>(params: impl Iterator<Item = &'a PayloadParams>, family: Codec) -> Option<Pt> {
    let all: Vec<&PayloadParams> = params.filter(|p| p.spec().codec == family).collect();
    if family != Codec::H264 {
        return all.first().map(|p| p.pt());
    }
    let fragments = |p: &PayloadParams| p.spec().format.packetization_mode == Some(1);
    let constrained = |p: &PayloadParams| p.spec().format.profile_level_id.is_some_and(|id| id >> 16 == 0x42 && (id >> 8) & 0x40 != 0);
    all.iter().find(|p| fragments(p) && constrained(p)).or_else(|| all.iter().find(|p| fragments(p))).map(|p| p.pt())
}

/// Extract the local ICE ufrag from an RFC 5389/8489 STUN packet's `USERNAME` (`0x0006`) attribute
/// (`"<local_ufrag>:<remote_ufrag>"`), in O(attributes) with zero allocations.
fn stun_local_ufrag(bytes: &[u8]) -> Option<&str> {
    const STUN_COOKIE: [u8; 4] = [0x21, 0x12, 0xa4, 0x42];
    const ATTR_USERNAME: u16 = 0x0006;
    // RFC 7983 demux: STUN packets have top two bits == 00 and at least 20-byte header.
    if bytes.len() < 20 || (*bytes.first()? & 0xc0) != 0 {
        return None;
    }
    if bytes.get(4..8) != Some(&STUN_COOKIE[..]) {
        return None;
    }
    let msg_len = usize::from(u16::from_be_bytes([*bytes.get(2)?, *bytes.get(3)?]));
    if msg_len % 4 != 0 {
        return None;
    }
    let end = 20usize.checked_add(msg_len)?;
    if end > bytes.len() {
        return None;
    }
    let mut off = 20usize;
    while off.saturating_add(4) <= end {
        let attr_type = u16::from_be_bytes([*bytes.get(off)?, *bytes.get(off + 1)?]);
        let attr_len = usize::from(u16::from_be_bytes([*bytes.get(off + 2)?, *bytes.get(off + 3)?]));
        let val_start = off + 4;
        let val_end = val_start.checked_add(attr_len)?;
        if val_end > end {
            return None;
        }
        if attr_type == ATTR_USERNAME {
            let username = std::str::from_utf8(bytes.get(val_start..val_end)?).ok()?;
            let local = username.split(':').next()?.trim();
            return (!local.is_empty()).then_some(local);
        }
        // STUN attributes are padded to 4-byte boundaries.
        let padded = (attr_len + 3) & !3;
        off = val_start.checked_add(padded)?;
    }
    None
}

/// A chunk as its runner sent it (`crate::browser::stream::frame`).
struct Chunk<'a> {
    kind: u8,
    flags: u8,
    ts: i64,
    part: u8,
    parts: u8,
    bytes: &'a [u8],
}

fn parse(d: &[u8]) -> Option<Chunk<'_>> {
    Some(Chunk {
        kind: *d.first()?,
        flags: *d.get(1)?,
        ts: i64::from_be_bytes(d.get(2..10)?.try_into().ok()?),
        part: *d.get(10)?,
        parts: *d.get(11)?,
        bytes: d.get(12..)?,
    })
}

/// Zero-copy multi-part frame collector: stores ref-counted `Bytes` slices until all parts arrive,
/// then copies once into the peer's reusable pre-sized scratch buffer.
struct Reassembly {
    kind: u8,
    ts: i64,
    started: Instant,
    parts: Vec<Option<Bytes>>,
    received: usize,
    total_len: usize,
}

/// One viewer's peer, as the loop drives it.
struct Peering {
    id: u64,
    rtc: Rtc,
    local_ufrag: String,
    remote_addrs: Vec<SocketAddr>,
    tell: crate::memory::queue::Sender<Said>,
    family: Codec,
    video: Option<Mid>,
    audio: Option<Mid>,
    video_pt: Option<Pt>,
    audio_pt: Option<Pt>,
    /// Open viewer-initiated reliable ordered SCTP DataChannel (optional).
    data_channel: Option<ChannelId>,
    connected: bool,
    /// When `IceConnectionState::Disconnected` began; cleared if ICE recovers within [`DISCONNECT_GRACE`].
    disconnected_at: Option<Instant>,
    /// Until a key frame goes, nothing else of the picture does (its viewer couldn't decode it).
    want_key: bool,
    /// When it's next due (`Output::Timeout`).
    due: Instant,
    began: Instant,
    /// Deduplication bit for the loop's dirty-peer queue.
    dirty: bool,
    /// Generation counter for lazy invalidation in the loop's timer wheel.
    timer_gen: u64,
    /// Last BWE bitrate estimate emitted to the viewer's socket, and when.
    last_bwe: Option<(u64, Instant)>,
    /// The picture's media time (90 kHz) last sent: as it's sent, so a still frame sent again
    /// sharp shows as now, not as when the picture was first sent.
    last_video: u64,
    /// The sound's first timestamp (µs) and its media time (48 kHz), and the last's: its own
    /// clock, gaps (its silences) and all.
    sound: Option<(i64, u64)>,
    last_sound: Option<(i64, u64)>,
    /// A chunk in parts, stored zero-copy as `Bytes` slices until complete.
    pieces: Option<Reassembly>,
    /// Reusable single-pass scratch buffer for multi-part frame reassembly.
    reassemble_buf: Vec<u8>,
    told_gone: bool,
    /// str0m panicked on it: it goes, without another call into it.
    broken: bool,
}

impl Peering {
    fn new(id: u64, rtc: Rtc, local_ufrag: String, family: Codec, (video, audio): (Option<Mid>, Option<Mid>), tell: crate::memory::queue::Sender<Said>, now: Instant) -> Self {
        Self {
            id,
            rtc,
            local_ufrag,
            remote_addrs: Vec::new(),
            tell,
            family,
            video,
            audio,
            video_pt: None,
            audio_pt: None,
            data_channel: None,
            connected: false,
            disconnected_at: None,
            want_key: true,
            due: now,
            began: now,
            dirty: false,
            timer_gen: 0,
            last_bwe: None,
            last_video: 0,
            sound: None,
            last_sound: None,
            pieces: None,
            reassemble_buf: Vec::new(),
            told_gone: false,
            broken: false,
        }
    }

    fn say(&self, s: Said) {
        let _ = self.tell.try_send(s);
    }

    /// Next wake deadline for the timer wheel: str0m's timeout, initial connect timeout, or
    /// ICE disconnect grace deadline.
    fn next_deadline(&self) -> Instant {
        let mut d = self.due;
        if !self.connected {
            d = d.min(self.began + CONNECT_WITHIN);
        }
        if let Some(since) = self.disconnected_at {
            d = d.min(since + DISCONNECT_GRACE);
        }
        d
    }

    fn gone(&mut self, why: &str) {
        if !self.told_gone {
            self.told_gone = true;
            self.say(Said::Gone(why.to_owned()));
        }
        if !self.broken && contained(|| self.rtc.disconnect()).is_none() {
            self.broken = true;
        }
    }

    /// Whether it goes on: connected or still connecting, within disconnect grace, and its
    /// viewer's socket holds it.
    fn alive(&mut self, now: Instant) -> bool {
        if self.broken {
            self.gone("WebRTC failed on this server");
            return false;
        }
        if self.tell.is_closed() {
            self.told_gone = true;
            self.gone("");
            return false;
        }
        if !self.connected && now.saturating_duration_since(self.began) >= CONNECT_WITHIN {
            self.gone("it didn't connect: this server's WebRTC port isn't reachable from the viewer");
            return false;
        }
        if let Some(since) = self.disconnected_at
            && now.saturating_duration_since(since) >= DISCONNECT_GRACE
        {
            self.gone("its viewer went away");
            return false;
        }
        if !contained(|| self.rtc.is_alive()).unwrap_or(false) {
            self.gone("its connection ended");
            return false;
        }
        true
    }

    /// Input for it (a datagram, the time): handled, unless str0m panics on it.
    fn input(&mut self, input: Input<'_>) {
        if self.broken {
            return;
        }
        match contained(|| self.rtc.handle_input(input)) {
            Some(Ok(())) => {}
            Some(Err(e)) => self.gone(&format!("{e}")),
            None => self.broken = true,
        }
    }

    /// Add a trickled remote ICE candidate from the viewer.
    fn add_remote_candidate(&mut self, raw: &str) {
        if self.broken {
            return;
        }
        let clean = raw.trim().strip_prefix("a=").unwrap_or(raw.trim());
        match Candidate::from_sdp_string(clean) {
            Ok(c) => {
                if contained(|| self.rtc.add_remote_candidate(c)).is_none() {
                    self.broken = true;
                }
            }
            Err(e) => {
                // mDNS `.local` or unsupported TCP candidates are normal from browsers; ignore cleanly.
                tracing::debug!(error = %e, candidate = clean, "ignoring unparseable remote ICE candidate");
            }
        }
    }

    /// Send over the viewer's open SCTP DataChannel with strict `< DC_MAX_BUFFERED` backpressure.
    fn send_data(&mut self, binary: bool, data: &[u8]) -> bool {
        if self.broken || !self.connected {
            return false;
        }
        let Some(cid) = self.data_channel else { return false };
        let rtc = &mut self.rtc;
        match contained(|| {
            let mut ch = rtc.channel(cid)?;
            if ch.buffered_amount() >= DC_MAX_BUFFERED {
                return Some(Ok(false));
            }
            Some(ch.write(binary, data))
        }) {
            Some(Some(Ok(accepted))) => accepted,
            Some(Some(Err(e))) => {
                tracing::debug!(error = %e, "DataChannel write failed");
                false
            }
            Some(None) => false,
            None => {
                self.broken = true;
                false
            }
        }
    }

    /// What it has to send, sent over the exact local interface socket `t.source`; what it says,
    /// handled; until it says when it's next due.
    async fn drain(&mut self, sockets: &SocketSet) {
        let (mut sent, mut turns) = (false, 0u32);
        loop {
            if self.broken || !contained(|| self.rtc.is_alive()).unwrap_or(false) {
                return;
            }
            match contained(|| self.rtc.poll_output()) {
                Some(Ok(Output::Timeout(t))) => {
                    let now = Instant::now();
                    if sent && t <= now && turns < MOST_AT_ONCE {
                        (sent, turns) = (false, turns + 1);
                        self.input(Input::Timeout(now));
                        continue;
                    }
                    self.due = t;
                    return;
                }
                Some(Ok(Output::Transmit(t))) => {
                    sent = true;
                    if let Some(socket) = sockets.socket_for(t.source) {
                        // Fast non-blocking send; on transient EAGAIN yield briefly without ever
                        // stalling 1000+ sibling peers behind one wedged route.
                        match socket.try_send_to(&t.contents, t.destination) {
                            Ok(Some(_)) => {}
                            Ok(None) => {
                                let _ = crate::rt::timeout(Duration::from_millis(2), socket.send_to_writable(&t.contents, t.destination)).await;
                            }
                            Err(e) => {
                                tracing::debug!(error = %e, from = %t.source, to = %t.destination, "a WebRTC datagram not sent");
                            }
                        }
                    }
                }
                Some(Ok(Output::Event(e))) => self.event(e, Instant::now()),
                Some(Err(e)) => {
                    self.gone(&format!("{e}"));
                    return;
                }
                None => {
                    self.broken = true;
                    return;
                }
            }
        }
    }

    /// Synchronous best-effort drain used on shutdown (sends close_notify / RTCP BYE without awaiting).
    fn drain_nonblocking(&mut self, sockets: &SocketSet) {
        for _ in 0..32 {
            if self.broken || !contained(|| self.rtc.is_alive()).unwrap_or(false) {
                return;
            }
            match contained(|| self.rtc.poll_output()) {
                Some(Ok(Output::Transmit(t))) => {
                    if let Some(socket) = sockets.socket_for(t.source) {
                        let _ = socket.try_send_to(&t.contents, t.destination);
                    }
                }
                Some(Ok(Output::Event(_))) => {}
                Some(Ok(Output::Timeout(_)) | Err(_)) | None => return,
            }
        }
    }

    fn event(&mut self, e: Event, now: Instant) {
        match e {
            Event::Connected => {
                self.connected = true;
                self.disconnected_at = None;
                self.want_key = true;
                self.say(Said::Connected);
            }
            Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                // Grace period: STUN consent freshness or browser ICE restart may recover cleanly.
                self.disconnected_at.get_or_insert(now);
            }
            Event::IceConnectionStateChange(IceConnectionState::Connected | IceConnectionState::Completed) => {
                self.disconnected_at = None;
            }
            Event::MediaAdded(m) => match m.kind {
                MediaKind::Video => self.video = Some(m.mid),
                MediaKind::Audio => self.audio = Some(m.mid),
            },
            Event::KeyframeRequest(_) => {
                self.want_key = true;
                self.say(Said::Keyframe);
            }
            Event::EgressBitrateEstimate(kind) => {
                let raw_bps = match kind {
                    BweKind::Twcc { estimate, .. } => estimate.as_u64(),
                    BweKind::Remb { estimate, .. } => estimate.as_u64(),
                    _ => return,
                };
                if raw_bps > 0 {
                    self.maybe_say_bitrate(raw_bps, now);
                }
            }
            Event::ChannelOpen(cid, _label) => {
                if self.data_channel.is_none() {
                    self.data_channel = Some(cid);
                }
            }
            Event::ChannelData(cd) => {
                if cd.data.len() <= DC_MAX_INBOUND {
                    self.say(Said::DataChannel { binary: cd.binary, data: Bytes::from(cd.data) });
                } else {
                    self.say(Said::DataChannelOversized(cd.data.len()));
                }
            }
            Event::ChannelClose(cid) => {
                if self.data_channel == Some(cid) {
                    self.data_channel = None;
                }
            }
            Event::Closed => self.gone("its viewer closed it"),
            _ => {}
        }
    }

    /// Emit `Said::Bitrate(clamped)` at most once per [`BITRATE_MIN_INTERVAL`] and only on a
    /// >= 15% change so BWE updates never flood `SAID`.
    fn maybe_say_bitrate(&mut self, raw_bps: u64, now: Instant) -> bool {
        let bps = raw_bps.clamp(MIN_BWE_BPS, DESIRED_BWE_BPS);
        if let Some((prev, at)) = self.last_bwe {
            if now.saturating_duration_since(at) < BITRATE_MIN_INTERVAL {
                return false;
            }
            let diff = bps.abs_diff(prev);
            if diff.saturating_mul(100) < prev.saturating_mul(15) {
                return false;
            }
        }
        self.last_bwe = Some((bps, now));
        self.say(Said::Bitrate(bps));
        true
    }

    /// A chunk of its stream, sent as media (a configuration only says the codec).
    fn chunk(&mut self, data: Bytes, now: Instant) {
        let Some(c) = parse(&data) else { return };
        let (kind, flags, ts, part, parts) = (c.kind, c.flags, c.ts, c.part, c.parts);
        if parts > 1 {
            if !self.assemble_piece(kind, ts, part, parts, data.slice(12..), now) {
                return;
            }
            // Take scratch temporarily to avoid borrow conflicts while dispatching.
            let assembled = std::mem::take(&mut self.reassemble_buf);
            self.dispatch_payload(kind, flags, ts, &assembled, now);
            self.reassemble_buf = assembled;
            if self.reassemble_buf.capacity() > REASSEMBLE_KEEP_MAX {
                self.reassemble_buf = Vec::new();
            }
        } else {
            // A fresh single-part frame supersedes any stale partial frame of the same kind.
            if self.pieces.as_ref().is_some_and(|r| r.kind == kind) {
                self.pieces = None;
            }
            self.dispatch_payload(kind, flags, ts, c.bytes, now);
        }
    }

    fn dispatch_payload(&mut self, kind: u8, flags: u8, ts: i64, bytes: &[u8], now: Instant) {
        match kind {
            b'c' if flags != b'a' => {
                let codec = serde_json::from_slice::<Value>(bytes).ok().and_then(|v| v.get("codec").and_then(Value::as_str).and_then(family));
                if let Some(f) = codec.filter(|f| *f != self.family) {
                    self.family = f;
                    self.video_pt = None;
                }
            }
            b'v' => self.picture(bytes, flags == b'k', now),
            b'a' => self.sound(bytes, ts, now),
            _ => {}
        }
    }

    /// Collect one part zero-copy as a `Bytes` slice; when every part has arrived, copy once
    /// into `self.reassemble_buf` with exact pre-sized capacity and return `true`. Enforces
    /// [`MAX_REASSEMBLE_BYTES`] and [`REASSEMBLE_TTL`] so stalled/oversized frames cannot grow
    /// memory unboundedly.
    fn assemble_piece(&mut self, kind: u8, ts: i64, part: u8, parts_count: u8, payload: Bytes, now: Instant) -> bool {
        let n = usize::from(parts_count);
        let idx = usize::from(part);
        if idx >= n || n == 0 || payload.len() > MAX_REASSEMBLE_BYTES {
            self.pieces = None;
            return false;
        }
        let same = self
            .pieces
            .as_ref()
            .is_some_and(|r| r.kind == kind && r.ts == ts && r.parts.len() == n && now.saturating_duration_since(r.started) <= REASSEMBLE_TTL);
        if !same {
            self.pieces = Some(Reassembly { kind, ts, started: now, parts: vec![None; n], received: 0, total_len: 0 });
        }
        let Some(r) = self.pieces.as_mut() else { return false };
        let Some(slot) = r.parts.get_mut(idx) else { return false };
        let old_len = slot.as_ref().map_or(0, Bytes::len);
        let next_total = r.total_len.saturating_sub(old_len).saturating_add(payload.len());
        if next_total > MAX_REASSEMBLE_BYTES {
            self.pieces = None;
            return false;
        }
        if slot.replace(payload).is_none() {
            r.received = r.received.saturating_add(1);
        }
        r.total_len = next_total;
        if r.received < n {
            return false;
        }
        let Some(done) = self.pieces.take() else { return false };
        self.reassemble_buf.clear();
        self.reassemble_buf.reserve(done.total_len);
        for p in done.parts.into_iter().flatten() {
            self.reassemble_buf.extend_from_slice(&p);
        }
        true
    }

    fn picture(&mut self, bytes: &[u8], key: bool, now: Instant) {
        if self.broken || !self.connected || (self.want_key && !key) {
            return;
        }
        let (Some(mid), family, known) = (self.video, self.family, self.video_pt) else { return };
        let ticks = u64::try_from(now.saturating_duration_since(self.began).as_micros() * 9 / 100).unwrap_or(u64::MAX).max(self.last_video + 1);
        let rtc = &mut self.rtc;
        // Pass `&[u8]` straight into `Writer::write` (`impl Into<Arc<[u8]>>`) to avoid an extra
        // intermediate `Vec<u8>` allocation and copy on every 60fps video frame.
        let sent = contained(|| {
            let w = rtc.writer(mid)?;
            let pt = known.or_else(|| pick(w.payload_params(), family))?;
            Some(w.playout_delay(MediaTime::ZERO, MediaTime::ZERO).write(pt, now, MediaTime::new(ticks, Frequency::NINETY_KHZ), bytes).map(|()| pt))
        });
        match sent {
            Some(Some(Ok(pt))) => {
                self.video_pt = Some(pt);
                self.last_video = ticks;
                if key {
                    self.want_key = false;
                }
            }
            Some(Some(Err(e))) => tracing::debug!(error = %e, "a picture not sent over WebRTC"),
            Some(None) => {}
            None => self.broken = true,
        }
    }

    fn sound(&mut self, bytes: &[u8], ts: i64, now: Instant) {
        if self.broken || !self.connected {
            return;
        }
        let Some(mid) = self.audio else { return };
        let now48 = u64::try_from(now.saturating_duration_since(self.began).as_micros() * 48 / 1000).unwrap_or(u64::MAX);
        let (t0, m0) = *self.sound.get_or_insert((ts, now48));
        let at = ts.checked_sub(t0).and_then(|d| u64::try_from(d).ok()).map(|d| m0 + d.saturating_mul(48) / 1000).filter(|a| self.last_sound.is_none_or(|(_, last)| *a > last));
        let at = at.unwrap_or_else(|| {
            // Its clock went back (its encoder began again): from now on, after what was sent.
            let from = now48.max(self.last_sound.map_or(0, |(_, last)| last + 960));
            self.sound = Some((ts, from));
            from
        });
        // After a silence (Opus sends nothing then) a talkspurt starts.
        let talk = self.last_sound.is_none_or(|(last_ts, _)| ts.saturating_sub(last_ts) > 60_000);
        let (rtc, known) = (&mut self.rtc, self.audio_pt);
        let sent = contained(|| {
            let w = rtc.writer(mid)?;
            let pt = known.or_else(|| pick(w.payload_params(), Codec::Opus))?;
            Some(w.start_of_talkspurt(talk).write(pt, now, MediaTime::new(at, Frequency::FORTY_EIGHT_KHZ), bytes).map(|()| pt))
        });
        match sent {
            Some(Some(Ok(pt))) => {
                self.audio_pt = Some(pt);
                self.last_sound = Some((ts, at));
            }
            Some(Some(Err(e))) => tracing::debug!(error = %e, "sound not sent over WebRTC"),
            Some(None) => {}
            None => self.broken = true,
        }
    }
}

/// Bind a non-blocking UDP socket with `SIO_UDP_CONNRESET = FALSE` on Windows (via `hyper-rt`'s
/// `UdpSocket::bind` -> `netsys::dgram_socket`), `IPV6_V6ONLY`, `IP_DONTFRAGMENT`, and best-effort
/// 2-4 MiB receive/send buffers across Linux, macOS, and Windows (safe, zero `unsafe`).
fn bind_udp(addr: SocketAddr) -> anyhow::Result<UdpSocket> {
    let udp = UdpSocket::bind(addr).map_err(|e| anyhow::anyhow!("bind {addr} for WebRTC: {e}"))?;
    // Sets SO_RCVBUFFORCE (Linux with CAP_NET_ADMIN) or SO_RCVBUF (Linux/macOS/Windows) with halving.
    let _ = udp.set_recv_buffer_bytes(UDP_BUF_BYTES);
    // Tune SO_SNDBUF on the same OS handle without releasing the port or resetting Windows'
    // SIO_UDP_CONNRESET flag (only fails on the simulation driver, where we re-bind cleanly).
    match udp.into_owned() {
        Ok(owned) => {
            let sock = socket2::SockRef::from(&owned);
            if sock.set_send_buffer_size(UDP_BUF_BYTES).is_err() {
                let _ = sock.set_send_buffer_size(UDP_BUF_BYTES / 2);
            }
            UdpSocket::adopt(owned).map_err(|e| anyhow::anyhow!("adopt {addr} for WebRTC: {e}"))
        }
        Err(_) => UdpSocket::bind(addr).map_err(|e| anyhow::anyhow!("bind {addr} for WebRTC: {e}")),
    }
}

/// One bound UDP socket and the advertised candidate `SocketAddr` packets arriving on it map to.
struct BoundSocket {
    socket: UdpSocket,
    local: SocketAddr,
    candidate: SocketAddr,
}

/// Multi-homed UDP socket set backed by `hyper_rt::readiness::ReadyGroup` for O(ready) waits
/// across all bound local interfaces with exact source/destination `SocketAddr` tracking.
struct SocketSet {
    sockets: Vec<BoundSocket>,
    by_candidate: HashMap<SocketAddr, usize>,
    group: hyper_rt::readiness::ReadyGroup,
    armed: Vec<Option<hyper_rt::readiness::Member>>,
    pending_read: VecDeque<usize>,
    in_pending: Vec<bool>,
}

impl SocketSet {
    fn new(sockets: Vec<BoundSocket>) -> Self {
        let n = sockets.len();
        let mut by_candidate = HashMap::with_capacity(n * 2);
        for (i, b) in sockets.iter().enumerate() {
            by_candidate.insert(b.candidate, i);
            by_candidate.entry(b.local).or_insert(i);
        }
        Self {
            sockets,
            by_candidate,
            group: hyper_rt::readiness::ReadyGroup::new(),
            armed: (0..n).map(|_| None).collect(),
            pending_read: VecDeque::new(),
            in_pending: vec![false; n],
        }
    }

    fn socket_for(&self, source: SocketAddr) -> Option<&UdpSocket> {
        if let Some(&i) = self.by_candidate.get(&source) {
            return self.sockets.get(i).map(|b| &b.socket);
        }
        self.sockets
            .iter()
            .find(|b| b.local.is_ipv4() == source.is_ipv4())
            .or_else(|| self.sockets.first())
            .map(|b| &b.socket)
    }

    /// Mark socket `idx` as still having buffered datagrams after hitting [`BATCH`] so it is
    /// drained on the next turn without losing a readiness edge.
    fn mark_more(&mut self, idx: usize) {
        if let Some(flag) = self.in_pending.get_mut(idx)
            && !*flag
        {
            *flag = true;
            self.pending_read.push_back(idx);
        }
    }

    fn has_pending(&self) -> bool {
        !self.pending_read.is_empty()
    }

    fn take_pending(&mut self) -> Vec<usize> {
        let mut out = Vec::with_capacity(self.pending_read.len());
        while let Some(idx) = self.pending_read.pop_front() {
            if let Some(flag) = self.in_pending.get_mut(idx) {
                *flag = false;
            }
            out.push(idx);
        }
        out
    }

    /// Wait until at least one UDP socket is readable, returning the indices of ready sockets.
    async fn next_readable(&mut self) -> Vec<usize> {
        if !self.pending_read.is_empty() {
            return self.take_pending();
        }
        std::future::poll_fn(|cx| self.poll_ready(cx)).await
    }

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Vec<usize>> {
        let mut ready = Vec::new();
        let drain_fired = |this: &mut Self, ready: &mut Vec<usize>| {
            while let Ok(Some((key, _res))) = this.group.next_fired() {
                if let Ok(idx) = usize::try_from(key)
                    && let Some(slot) = this.armed.get_mut(idx)
                {
                    *slot = None;
                    if !ready.contains(&idx) {
                        ready.push(idx);
                    }
                }
            }
        };
        drain_fired(self, &mut ready);
        for i in 0..self.sockets.len() {
            if self.armed.get(i).is_some_and(Option::is_none) && !ready.contains(&i) {
                let Some(bound) = self.sockets.get(i) else { continue };
                match bound.socket.readable_in(&mut self.group, cx, i as u64) {
                    Ok(member) => {
                        if let Some(slot) = self.armed.get_mut(i) {
                            *slot = Some(member);
                        }
                    }
                    Err(e) => {
                        tracing::debug!(error = %e, local = %bound.local, "failed to arm WebRTC UDP readiness");
                    }
                }
            }
        }
        drain_fired(self, &mut ready);
        if ready.is_empty() { Poll::Pending } else { Poll::Ready(ready) }
    }
}

/// Whether `name` looks like container/hypervisor plumbing rather than a LAN or VPN/Tailscale NIC.
#[cfg(unix)]
fn is_container_plumbing(name: &str) -> bool {
    const SKIP: [&str; 9] = ["docker", "veth", "br-", "cni", "flannel", "virbr", "kube", "podman", "lxc"];
    let n = name.to_ascii_lowercase();
    SKIP.iter().any(|p| n.starts_with(p))
}

/// Enumerate usable local IP addresses for multi-homed WebRTC binding: LAN interfaces,
/// Tailscale / point-to-point VPN interfaces (`100.64.0.0/10`, `tailscale*`, `utun*`, `wg*`),
/// and loopback last so local browser viewing works without leaving the host.
fn local_interface_ips(ipv4: bool) -> Vec<IpAddr> {
    let mut out: Vec<IpAddr> = Vec::new();
    let mut push_unique = |ip: IpAddr| {
        if ip.is_ipv4() != ipv4 || ip.is_unspecified() {
            return;
        }
        match ip {
            IpAddr::V4(v4) if v4.is_link_local() || v4.is_multicast() => return,
            IpAddr::V6(v6) if v6.is_unicast_link_local() || v6.is_multicast() => return,
            _ => {}
        }
        if !out.contains(&ip) {
            out.push(ip);
        }
    };

    // Start with LAN addresses discovered across all OSes.
    let lan = crate::frontdoor::netinfo::lan();
    for ip in crate::frontdoor::netinfo::addresses(&lan) {
        if !ip.is_loopback() {
            push_unique(ip);
        }
    }

    // On Unix, also enumerate UP+RUNNING point-to-point / VPN interfaces (Tailscale, WireGuard, utun).
    #[cfg(unix)]
    {
        use nix::net::if_::InterfaceFlags as F;
        if let Ok(addrs) = nix::ifaddrs::getifaddrs() {
            for ifa in addrs {
                let f = ifa.flags;
                if !f.contains(F::IFF_UP) || !f.contains(F::IFF_RUNNING) || f.contains(F::IFF_LOOPBACK) {
                    continue;
                }
                if is_container_plumbing(&ifa.interface_name) {
                    continue;
                }
                let Some(addr) = ifa.address.as_ref() else { continue };
                if let Some(sin) = addr.as_sockaddr_in() {
                    push_unique(IpAddr::V4(sin.ip()));
                } else if let Some(sin6) = addr.as_sockaddr_in6() {
                    push_unique(IpAddr::V6(sin6.ip()));
                }
            }
        }
    }

    // Cross-platform Tailscale route probe (sends no packets; queries OS routing table for 100.100.100.100).
    if ipv4 && let Some(ts_ip) = crate::discovery::local_address_for(IpAddr::V4(Ipv4Addr::new(100, 100, 100, 100)))
        && !ts_ip.is_loopback()
    {
        push_unique(ts_ip);
    }

    // Include loopback last so local viewers reach the server directly when on the same machine.
    push_unique(if ipv4 { IpAddr::V4(Ipv4Addr::LOCALHOST) } else { IpAddr::V6(Ipv6Addr::LOCALHOST) });
    out
}

/// Resolve `[server] webrtc_advertise` entries, attaching `default_port` to bare IPs.
async fn resolve_advertise(advertise: &[String], default_port: u16) -> Vec<SocketAddr> {
    let mut out: Vec<SocketAddr> = Vec::new();
    for a in advertise.iter().map(|a| a.trim()).filter(|a| !a.is_empty()) {
        let at = match a.parse::<IpAddr>() {
            Ok(ip) => Ok(SocketAddr::new(ip, default_port)),
            Err(_) => crate::rt::resolve(a).await,
        };
        match at {
            Ok(at) if !out.contains(&at) => out.push(at),
            Ok(_) => {}
            Err(e) => tracing::warn!(address = a, error = %format!("{e:#}"), "a WebRTC address that doesn't resolve"),
        }
    }
    out
}

/// Bind one UDP socket per local interface IP when binding wildcard so every incoming datagram
/// knows its exact local destination `SocketAddr`, falling back to a single wildcard socket only
/// when explicit `[server] webrtc_advertise` contains a non-local NAT/forwarded address.
async fn bind_sockets(advertise: &[String], bind: SocketAddr) -> anyhow::Result<(Vec<BoundSocket>, Vec<SocketAddr>)> {
    if !bind.ip().is_unspecified() {
        let socket = bind_udp(bind)?;
        let local = socket.local_addr().map_err(|e| anyhow::anyhow!("{e}"))?;
        let mut cands = resolve_advertise(advertise, local.port()).await;
        if cands.is_empty() {
            cands.push(local);
        }
        let candidate = cands.iter().copied().find(|c| c.is_ipv4() == local.is_ipv4()).or_else(|| cands.first().copied()).unwrap_or(local);
        return Ok((vec![BoundSocket { socket, local, candidate }], cands));
    }

    let explicit = !advertise.iter().all(|a| a.trim().is_empty());
    if explicit {
        // Explicit `webrtc_advertise`: try binding each advertised local IP at `bind.port()` (never
        // the external NAT-mapped port `c.port()`) while keeping `candidate: *c`. If any advertised
        // address is non-local (NAT/public IP) or shares a local IP with multiple external ports,
        // fall back cleanly to a single wildcard socket carrying all advertised candidates.
        if bind.port() != 0 {
            let cands = resolve_advertise(advertise, bind.port()).await;
            anyhow::ensure!(!cands.is_empty(), "WebRTC has no address viewers reach it at: set [server] webrtc_advertise");
            let mut bound = Vec::new();
            let mut all_local = true;
            for c in &cands {
                if c.is_ipv4() != bind.is_ipv4() {
                    all_local = false;
                    break;
                }
                let local_target = SocketAddr::new(c.ip(), bind.port());
                match bind_udp(local_target) {
                    Ok(socket) => {
                        let local = socket.local_addr().map_err(|e| anyhow::anyhow!("{e}"))?;
                        bound.push(BoundSocket { socket, local, candidate: *c });
                    }
                    Err(_) => {
                        all_local = false;
                        break;
                    }
                }
            }
            if all_local && !bound.is_empty() {
                return Ok((bound, cands));
            }
            // Drop any partial binds before binding wildcard on the same port.
            drop(bound);
        }
        let socket = bind_udp(bind)?;
        let local = socket.local_addr().map_err(|e| anyhow::anyhow!("{e}"))?;
        let cands = resolve_advertise(advertise, local.port()).await;
        anyhow::ensure!(!cands.is_empty(), "WebRTC has no address viewers reach it at: set [server] webrtc_advertise");
        let candidate = cands.iter().copied().find(|c| c.is_ipv4() == local.is_ipv4()).or_else(|| cands.first().copied()).unwrap_or(local);
        return Ok((vec![BoundSocket { socket, local, candidate }], cands));
    }

    // Wildcard bind with auto-discovered interfaces: bind one dedicated UDP socket per local IP
    // (LAN + Tailscale/VPN + loopback) so multi-homed ICE sees exact local destination addresses.
    let ips = local_interface_ips(bind.is_ipv4());
    let mut port = bind.port();
    let mut bound = Vec::new();
    for ip in ips {
        let target = SocketAddr::new(ip, port);
        match bind_udp(target) {
            Ok(socket) => {
                let local = socket.local_addr().map_err(|e| anyhow::anyhow!("{e}"))?;
                if port == 0 {
                    port = local.port();
                }
                bound.push(BoundSocket { socket, local, candidate: local });
            }
            Err(e) if bind.port() == 0 && port != 0 => {
                // Ephemeral port already taken on another IP: let OS pick a free port for this IP.
                if let Ok(socket) = bind_udp(SocketAddr::new(ip, 0))
                    && let Ok(local) = socket.local_addr()
                {
                    bound.push(BoundSocket { socket, local, candidate: local });
                } else {
                    tracing::debug!(error = %format!("{e:#}"), %ip, "skipping WebRTC interface bind");
                }
            }
            Err(e) => {
                tracing::debug!(error = %format!("{e:#}"), %target, "skipping WebRTC interface bind");
            }
        }
    }
    if !bound.is_empty() {
        let cands = bound.iter().map(|b| b.candidate).collect();
        return Ok((bound, cands));
    }

    // Fallback if no per-interface bind succeeded.
    let socket = bind_udp(bind)?;
    let local = socket.local_addr().map_err(|e| anyhow::anyhow!("{e}"))?;
    let fallback_ip = if bind.is_ipv4() { IpAddr::V4(Ipv4Addr::LOCALHOST) } else { IpAddr::V6(Ipv6Addr::LOCALHOST) };
    let candidate = SocketAddr::new(fallback_ip, local.port());
    Ok((vec![BoundSocket { socket, local, candidate }], vec![candidate]))
}

/// The server's WebRTC (a child of the server, with `[server] webrtc_addr`): its sockets, and every
/// peer on them.
pub async fn run(hub: Arc<Hub>) -> anyhow::Result<()> {
    let addr = hub.cfg.server.webrtc_addr.clone().unwrap_or_default();
    let bind: SocketAddr = addr.trim().parse().with_context(|| format!("webrtc_addr {addr}"))?;
    let (bound, candidates) = bind_sockets(&hub.cfg.server.webrtc_advertise, bind).await?;
    anyhow::ensure!(!candidates.is_empty(), "WebRTC has no address viewers reach it at: set [server] webrtc_advertise");
    let w = &hub.harness.webrtc;
    if w.on.get().is_none() {
        let crypto = Arc::new(str0m::crypto::from_feature_flags());
        let on = On::new(candidates.clone(), crypto, Instant::now())?;
        let _ = w.on.set(on);
    }
    tracing::info!(%bind, sockets = bound.len(), ?candidates, "WebRTC to streams' viewers");
    Peers::new(bound, MOST).serve(&w.ctrl_rx, &w.media_rx, hub.shutdown.clone()).await
}

/// The loop's own state: multi-homed sockets, O(1) indexed slab of peers, O(1) demux tables,
/// deduplicated dirty-peer queue, and O(log N) timer wheel.
struct Peers {
    sockets: SocketSet,
    max_peers: usize,
    slots: Vec<Option<Peering>>,
    free: Vec<usize>,
    active: usize,
    by_id: HashMap<u64, usize>,
    by_addr: HashMap<SocketAddr, usize>,
    by_ufrag: HashMap<String, usize>,
    dirty: VecDeque<usize>,
    timers: BinaryHeap<Reverse<(Instant, usize, u64)>>,
    /// Global monotonic generation counter so reused slab slots can never collide with stale
    /// tombstones left behind in `timers` by an earlier peer (ABA-free).
    next_timer_gen: u64,
}

enum Next {
    Shutdown,
    Ctrl(Option<Ctrl>),
    Readable(Vec<usize>),
    Due,
    Media(Option<MediaCmd>),
}

impl Peers {
    fn new(bound: Vec<BoundSocket>, max_peers: usize) -> Self {
        Self {
            sockets: SocketSet::new(bound),
            max_peers,
            slots: Vec::new(),
            free: Vec::new(),
            active: 0,
            by_id: HashMap::new(),
            by_addr: HashMap::new(),
            by_ufrag: HashMap::new(),
            dirty: VecDeque::new(),
            timers: BinaryHeap::new(),
            next_timer_gen: 1,
        }
    }

    fn mark_dirty(&mut self, slot: usize) {
        if let Some(p) = self.slots.get_mut(slot).and_then(Option::as_mut)
            && !p.dirty
        {
            p.dirty = true;
            self.dirty.push_back(slot);
        }
    }

    fn schedule_timer(&mut self, slot: usize) {
        let gen_id = self.next_timer_gen;
        self.next_timer_gen = self.next_timer_gen.wrapping_add(1).max(1);
        let Some(p) = self.slots.get_mut(slot).and_then(Option::as_mut) else { return };
        p.timer_gen = gen_id;
        let deadline = p.next_deadline();
        self.timers.push(Reverse((deadline, slot, gen_id)));
        // Compact tombstones whenever the heap exceeds 4x active peers so memory stays O(active).
        if self.timers.len() > self.active.max(16).saturating_mul(4) {
            self.compact_timers();
        }
    }

    fn compact_timers(&mut self) {
        self.timers.clear();
        for (slot, entry) in self.slots.iter().enumerate() {
            if let Some(p) = entry.as_ref() {
                self.timers.push(Reverse((p.next_deadline(), slot, p.timer_gen)));
            }
        }
    }

    /// Earliest live timer deadline, or `None` when 0 peers exist (allowing indefinite idle sleep).
    fn next_timer(&mut self) -> Option<Instant> {
        while let Some(&Reverse((at, slot, gen_id))) = self.timers.peek() {
            let live = self.slots.get(slot).and_then(Option::as_ref).is_some_and(|p| p.timer_gen == gen_id);
            if live {
                return Some(at);
            }
            let _ = self.timers.pop();
        }
        None
    }

    fn add_peer(&mut self, p: Peering) {
        if self.active >= self.max_peers {
            p.say(Said::Gone("this server has as many WebRTC viewers as it takes".into()));
            return;
        }
        let slot = match self.free.pop() {
            Some(s) => s,
            None => {
                let s = self.slots.len();
                self.slots.push(None);
                s
            }
        };
        self.by_id.insert(p.id, slot);
        if !p.local_ufrag.is_empty() {
            self.by_ufrag.insert(p.local_ufrag.clone(), slot);
        }
        if let Some(cell) = self.slots.get_mut(slot) {
            *cell = Some(p);
        }
        self.active = self.active.saturating_add(1);
        self.mark_dirty(slot);
    }

    fn remove_peer(&mut self, slot: usize) {
        let Some(p) = self.slots.get_mut(slot).and_then(Option::take) else { return };
        self.active = self.active.saturating_sub(1);
        self.by_id.remove(&p.id);
        if !p.local_ufrag.is_empty() && self.by_ufrag.get(&p.local_ufrag) == Some(&slot) {
            self.by_ufrag.remove(&p.local_ufrag);
        }
        for addr in p.remote_addrs {
            if self.by_addr.get(&addr) == Some(&slot) {
                self.by_addr.remove(&addr);
            }
        }
        self.free.push(slot);
    }

    fn bind_remote_addr(&mut self, slot: usize, from: SocketAddr) {
        if self.by_addr.get(&from) == Some(&slot) {
            return;
        }
        // Never allow an address rebind to hijack a socket address currently owned by another
        // live, connected peer.
        if let Some(&old_slot) = self.by_addr.get(&from)
            && old_slot != slot
            && self
                .slots
                .get(old_slot)
                .and_then(Option::as_ref)
                .is_some_and(|old| old.connected && !old.broken && old.disconnected_at.is_none())
        {
            return;
        }
        if let Some(old_slot) = self.by_addr.insert(from, slot)
            && old_slot != slot
            && let Some(old) = self.slots.get_mut(old_slot).and_then(Option::as_mut)
        {
            old.remote_addrs.retain(|a| *a != from);
        }
        if let Some(p) = self.slots.get_mut(slot).and_then(Option::as_mut)
            && !p.remote_addrs.contains(&from)
        {
            if p.remote_addrs.len() >= MAX_REMOTE_ADDRS {
                let evicted = p.remote_addrs.remove(0);
                if self.by_addr.get(&evicted) == Some(&slot) {
                    self.by_addr.remove(&evicted);
                }
            }
            p.remote_addrs.push(from);
        }
    }

    /// Strict O(1) packet demux with zero O(N) fallback scans:
    /// - STUN packets (`bytes[0] < 4`) route via `by_ufrag` and verify `str0m`'s HMAC-SHA1
    ///   `MESSAGE-INTEGRITY` (`rtc.accepts(&input)`); returns `(slot, true)` so the caller binds
    ///   `by_addr` ONLY after `p.input(input)` succeeds on an authenticated STUN packet.
    /// - Non-STUN packets (DTLS/RTP/RTCP) route strictly via `by_addr` (RFC 8445 ICE-lite peers
    ///   must complete an authenticated STUN Binding Request from any 5-tuple before DTLS/SRTP);
    ///   unknown non-STUN junk is dropped in O(1) with zero amplification.
    fn demux_slot(&mut self, bytes: &[u8], from: SocketAddr, input: &Input<'_>) -> Option<(usize, bool)> {
        if bytes.first().is_some_and(|b| b & 0xc0 == 0)
            && let Some(ufrag) = stun_local_ufrag(bytes)
            && let Some(&slot) = self.by_ufrag.get(ufrag)
        {
            let mut accepted = false;
            let mut broke = false;
            if let Some(p) = self.slots.get_mut(slot).and_then(Option::as_mut)
                && !p.broken
            {
                match contained(|| p.rtc.accepts(input)) {
                    Some(true) => accepted = true,
                    Some(false) => {}
                    None => {
                        p.broken = true;
                        broke = true;
                    }
                }
            }
            if accepted {
                return Some((slot, true));
            }
            if broke {
                self.mark_dirty(slot);
            }
            return None;
        }
        // Non-STUN packets (and STUN indications without USERNAME) route strictly via already-authenticated `by_addr`.

        if let Some(&slot) = self.by_addr.get(&from) {
            let mut broke = false;
            if let Some(p) = self.slots.get_mut(slot).and_then(Option::as_mut)
                && !p.broken
            {
                match contained(|| p.rtc.accepts(input)) {
                    Some(true) => return Some((slot, false)),
                    Some(false) => {}
                    None => {
                        p.broken = true;
                        broke = true;
                    }
                }
            }
            if broke {
                self.mark_dirty(slot);
            }
        }
        None
    }

    fn handle_ctrl(&mut self, c: Ctrl) {
        match c {
            Ctrl::Add(p) => self.add_peer(*p),
            Ctrl::Candidate { id, candidate } => {
                if let Some(&slot) = self.by_id.get(&id) {
                    if let Some(p) = self.slots.get_mut(slot).and_then(Option::as_mut) {
                        p.add_remote_candidate(&candidate);
                    }
                    self.mark_dirty(slot);
                }
            }
            Ctrl::DataSend { id, binary, data } => {
                if let Some(&slot) = self.by_id.get(&id) {
                    if let Some(p) = self.slots.get_mut(slot).and_then(Option::as_mut) {
                        let _ = p.send_data(binary, &data);
                    }
                    self.mark_dirty(slot);
                }
            }
            Ctrl::Gone(id) => {
                if let Some(&slot) = self.by_id.get(&id) {
                    if let Some(p) = self.slots.get_mut(slot).and_then(Option::as_mut) {
                        p.told_gone = true;
                        p.gone("");
                        p.drain_nonblocking(&self.sockets);
                    }
                    self.remove_peer(slot);
                }
            }
        }
    }

    fn handle_media(&mut self, m: MediaCmd) {
        let Some(&slot) = self.by_id.get(&m.id) else { return };
        let now = Instant::now();
        let len = m.data.len();
        if let Some(p) = self.slots.get_mut(slot).and_then(Option::as_mut) {
            p.chunk(m.data, now);
            let waited = now.saturating_duration_since(m.handed);
            if waited > Duration::from_millis(50) {
                tracing::debug!(waited_ms = waited.as_millis(), bytes = len, "a chunk waited before entering WebRTC");
            }
        }
        self.mark_dirty(slot);
    }

    /// Feed a datagram arriving on socket `sock_idx` (with exact local destination `candidate`)
    /// into its peer via O(1) demux and queue that peer for immediate drain.
    fn received(&mut self, sock_idx: usize, bytes: &[u8], from: SocketAddr) {
        let Some(to) = self.sockets.sockets.get(sock_idx).map(|b| b.candidate) else { return };
        let now = Instant::now();
        let Ok(r) = Receive::new(Protocol::Udp, from, to, bytes) else { return };
        let input = Input::Receive(now, r);
        let Some((slot, bind_after_auth)) = self.demux_slot(bytes, from, &input) else { return };
        let ok = if let Some(p) = self.slots.get_mut(slot).and_then(Option::as_mut) {
            p.input(input);
            !p.broken && !p.told_gone
        } else {
            false
        };
        if bind_after_auth && ok {
            self.bind_remote_addr(slot, from);
        }
        self.mark_dirty(slot);
    }

    /// Drain at most [`BATCH`] datagrams from one socket; if the socket is still saturated, mark
    /// it for the next fair round-robin service pass without starving timers or media.
    fn drain_socket(&mut self, sock_idx: usize, buf: &mut [u8]) {
        let mut hit_batch = true;
        for _ in 0..BATCH {
            let recv = self.sockets.sockets.get(sock_idx).map(|b| b.socket.try_recv_from(buf));
            match recv {
                Some(Ok(Some((n, from)))) => self.received(sock_idx, buf.get(..n).unwrap_or_default(), from),
                Some(Ok(None)) => {
                    hit_batch = false;
                    break;
                }
                Some(Err(e)) => {
                    tracing::debug!(error = %e, "WebRTC's socket");
                    hit_batch = false;
                    break;
                }
                None => {
                    hit_batch = false;
                    break;
                }
            }
        }
        if hit_batch {
            self.sockets.mark_more(sock_idx);
        }
    }

    /// Drain only peers marked dirty since the last drain, checking liveness, updating timers,
    /// and yielding fairly via [`crate::rt::Turns`] so 1024 active peers never starve the shard.
    async fn drain_dirty(&mut self, turns: &mut crate::rt::Turns) {
        while let Some(slot) = self.dirty.pop_front() {
            let alive = if let Some(p) = self.slots.get_mut(slot).and_then(Option::as_mut) {
                if !p.dirty {
                    continue;
                }
                p.dirty = false;
                p.drain(&self.sockets).await;
                p.alive(Instant::now())
            } else {
                continue;
            };
            if alive {
                self.schedule_timer(slot);
            } else {
                self.remove_peer(slot);
            }
            turns.end().await;
        }
    }

    /// Expire all timers due at or before `now`, feeding `Input::Timeout(now)` only to peers whose
    /// deadline fired and marking them dirty.
    fn fire_due_timers(&mut self, now: Instant) {
        while let Some(&Reverse((at, slot, gen_id))) = self.timers.peek() {
            if at > now {
                break;
            }
            let _ = self.timers.pop();
            let valid = self.slots.get(slot).and_then(Option::as_ref).is_some_and(|p| p.timer_gen == gen_id);
            if !valid {
                continue;
            }
            if let Some(p) = self.slots.get_mut(slot).and_then(Option::as_mut)
                && p.due <= now
            {
                p.input(Input::Timeout(now));
            }
            self.mark_dirty(slot);
        }
    }

    /// Cleanly disconnect every active peer, flush pending close output non-blocking, and release
    /// all tables and sockets.
    fn shutdown_all(&mut self) {
        let live_slots: Vec<usize> = self.slots.iter().enumerate().filter_map(|(i, e)| e.is_some().then_some(i)).collect();
        for slot in live_slots {
            if let Some(p) = self.slots.get_mut(slot).and_then(Option::as_mut) {
                p.gone("WebRTC stopped on this server");
                p.drain_nonblocking(&self.sockets);
            }
            self.remove_peer(slot);
        }
        self.dirty.clear();
        self.timers.clear();
    }

    /// Non-blocking fair progress pass for control, due timers, and media so sustained UDP
    /// saturation can never starve timers or outbound media chunks. Returns `false` if a channel
    /// closed and the loop should shut down.
    fn service_nonblocking(&mut self, ctrl: &crate::memory::queue::Receiver<Ctrl>, media: &crate::memory::queue::Receiver<MediaCmd>) -> bool {
        for _ in 0..CTRL_BATCH {
            match ctrl.try_recv() {
                Ok(c) => self.handle_ctrl(c),
                Err(async_channel::TryRecvError::Empty) => break,
                Err(async_channel::TryRecvError::Closed) => return false,
            }
        }
        let now = Instant::now();
        if self.next_timer().is_some_and(|d| d <= now) {
            self.fire_due_timers(now);
        }
        for _ in 0..MEDIA_BATCH {
            match media.try_recv() {
                Ok(m) => self.handle_media(m),
                Err(async_channel::TryRecvError::Empty) => break,
                Err(async_channel::TryRecvError::Closed) => return false,
            }
        }
        true
    }

    async fn serve(mut self, ctrl: &crate::memory::queue::Receiver<Ctrl>, media: &crate::memory::queue::Receiver<MediaCmd>, shutdown: crate::rt::Shutdown) -> anyhow::Result<()> {
        let mut buf = vec![0u8; 2048];
        let mut turns = crate::rt::Turns::new();
        loop {
            self.drain_dirty(&mut turns).await;
            // Saturated UDP burst mode: never re-enter `select_biased!` with `pending_read`
            // non-empty (which would starve timers and media). Service control, due timers, and
            // media fairly alongside one bounded UDP batch per pending socket, then yield.
            if self.sockets.has_pending() {
                if shutdown.is_cancelled() || !self.service_nonblocking(ctrl, media) {
                    self.shutdown_all();
                    return Ok(());
                }
                for sock_idx in self.sockets.take_pending() {
                    self.drain_socket(sock_idx, &mut buf);
                    turns.end().await;
                }
                continue;
            }
            let due = self.next_timer();
            let next = {
                let sd = shutdown.cancelled().fuse();
                let c = ctrl.recv().fuse();
                let readable = self.sockets.next_readable().fuse();
                let wake = async {
                    match due {
                        Some(at) => crate::rt::sleep_until(at).await,
                        None => futures::future::pending().await,
                    }
                }
                .fuse();
                let m = media.recv().fuse();
                futures::pin_mut!(sd, c, readable, wake, m);
                futures::select_biased! {
                    () = sd => Next::Shutdown,
                    item = c => Next::Ctrl(item.ok()),
                    idxs = readable => Next::Readable(idxs),
                    () = wake => Next::Due,
                    item = m => Next::Media(item.ok()),
                }
            };
            // Fresh yield budget after blocking in select_biased! so idle waits never count as busy CPU.
            turns = crate::rt::Turns::new();
            match next {
                Next::Shutdown => {
                    self.shutdown_all();
                    return Ok(());
                }
                Next::Ctrl(None) => {
                    self.shutdown_all();
                    return Ok(());
                }
                Next::Ctrl(Some(first)) => {
                    self.handle_ctrl(first);
                    for _ in 1..CTRL_BATCH {
                        match ctrl.try_recv() {
                            Ok(c) => self.handle_ctrl(c),
                            Err(_) => break,
                        }
                    }
                }
                Next::Readable(idxs) => {
                    for sock_idx in idxs {
                        self.drain_socket(sock_idx, &mut buf);
                        turns.end().await;
                    }
                    // Ensure timers and media still make forward progress under continuous UDP arrivals.
                    if !self.service_nonblocking(ctrl, media) {
                        self.shutdown_all();
                        return Ok(());
                    }
                }
                Next::Due => {
                    self.fire_due_timers(Instant::now());
                }
                Next::Media(None) => {
                    self.shutdown_all();
                    return Ok(());
                }
                Next::Media(Some(first)) => {
                    self.handle_media(first);
                    for _ in 1..MEDIA_BATCH {
                        // Prioritize any control command that arrived during a media burst.
                        if let Ok(c) = ctrl.try_recv() {
                            self.handle_ctrl(c);
                        }
                        match media.try_recv() {
                            Ok(m) => self.handle_media(m),
                            Err(_) => break,
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Goal 5, plan 01a1a59c2aae (its top goal): WebRTC's loop takes its peers' chunks on a lock-free queue now.
    /// Peers' viewers' sockets on every shard at once: each chunk reaches the loop once, each peer's in the
    /// order handed over, and control messages (`Ctrl::Gone` / `Ctrl::Candidate`) travel on their own reliable
    /// lock-free queue so media bursts never drop peer lifecycle events.
    #[test]
    fn g5_the_loop_takes_each_peers_chunks_once_in_order_and_drops_past_its_bound() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let w = std::sync::Arc::new(Webrtc::default());
            let (peers, per) = (8u64, 400usize);
            let mut handing = Vec::new();
            for id in 1..=peers {
                let w = std::sync::Arc::clone(&w);
                handing.push(crate::rt::spawn_spread_joined(async move {
                    let (_tell, said) = crate::memory::queue::places(&crate::memory::owners::CHANNELS, SAID);
                    let peer = Peer { id, ctrl: w.ctrl_tx.clone(), media: w.media_tx.clone(), said };
                    for n in 0..per {
                        peer.chunk(&Bytes::from(n.to_le_bytes().to_vec()));
                    }
                }));
            }
            for h in handing {
                h.await.map_err(|_| anyhow::anyhow!("a peer ended before its chunks"))?;
            }
            let mut got: Vec<(Vec<usize>, bool)> = vec![(Vec::new(), false); usize::try_from(peers)?];
            while let Ok(m) = w.media_rx.try_recv() {
                let n = usize::from_le_bytes(m.data.as_ref().try_into()?);
                let (theirs, _) = got.get_mut(usize::try_from(m.id)?.wrapping_sub(1)).ok_or_else(|| anyhow::anyhow!("no peer {}", m.id))?;
                theirs.push(n);
            }
            while let Ok(c) = w.ctrl_rx.try_recv() {
                match c {
                    Ctrl::Gone(id) => {
                        let (_, gone) = got.get_mut(usize::try_from(id)?.wrapping_sub(1)).ok_or_else(|| anyhow::anyhow!("no peer {id}"))?;
                        *gone = true;
                    }
                    _ => anyhow::bail!("unexpected control command"),
                }
            }
            for (i, (theirs, gone)) in got.iter().enumerate() {
                anyhow::ensure!(theirs.iter().copied().eq(0..per) && *gone, "peer {}'s: {} of {per}, in order: {}, gone: {gone}", i + 1, theirs.len(), theirs.windows(2).all(|x| x.first() < x.get(1)));
            }
            // Media bound: [`QUEUED`] chunks wait, the next is dropped — yet control messages
            // (Candidate / Gone) STILL succeed on the separate reliable control queue!
            let (_tell, said) = crate::memory::queue::places(&crate::memory::owners::CHANNELS, SAID);
            let peer = Peer { id: 99, ctrl: w.ctrl_tx.clone(), media: w.media_tx.clone(), said };
            for _ in 0..=QUEUED {
                peer.chunk(&Bytes::from_static(b"x"));
            }
            anyhow::ensure!(w.media_rx.len() == QUEUED, "{} chunks waiting, of {QUEUED}", w.media_rx.len());
            anyhow::ensure!(
                peer.add_remote_candidate(Some("0".into()), "candidate:1 1 udp 1 127.0.0.1 9 typ host".into()),
                "Trickle ICE candidate must not be dropped behind a full media burst"
            );
            drop(peer);
            let mut saw_cand = false;
            let mut saw_gone = false;
            while let Ok(c) = w.ctrl_rx.try_recv() {
                match c {
                    Ctrl::Candidate { id: 99, .. } => saw_cand = true,
                    Ctrl::Gone(99) => saw_gone = true,
                    _ => {}
                }
            }
            anyhow::ensure!(saw_cand && saw_gone, "control messages survived full media queue: cand={saw_cand} gone={saw_gone}");
            // What a peer tells its socket: [`SAID`] wait, the next is refused (dropped, as it was).
            let (tell, said) = crate::memory::queue::places::<Said>(&crate::memory::owners::CHANNELS, SAID);
            for _ in 0..SAID {
                anyhow::ensure!(tell.try_send(Said::Keyframe).is_ok(), "a word within its places had no room");
            }
            anyhow::ensure!(tell.try_send(Said::Connected).is_err() && said.len() == SAID, "{} words waiting, of {SAID}", said.len());
            Ok(())
        })
    }

    #[test]
    fn a_streams_codec_finds_its_family_and_an_offer_that_takes_it() {
        assert_eq!(family("avc1.42E01f"), Some(Codec::H264));
        assert_eq!(family("vp8"), Some(Codec::Vp8));
        assert_eq!(family("vp09.00.10.08"), Some(Codec::Vp9));
        assert_eq!(family("av01.0.04M.08"), Some(Codec::Av1));
        assert_eq!(family("theora"), None);
        let sdp = "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 96 102\r\na=rtpmap:96 VP8/90000\r\na=rtpmap:102 H264/90000\r\na=rtpmap:111 opus/48000/2\r\n";
        assert!(offers(sdp, Codec::H264) && offers(sdp, Codec::Vp8));
        assert!(!offers(sdp, Codec::Vp9) && !offers(sdp, Codec::Av1));
    }

    #[test]
    fn a_chunk_reads_as_it_was_framed() {
        let f = crate::browser::stream::frame(b'v', b'k', 1_234_567, 1, 3, b"abc");
        let c = parse(&f);
        assert!(c.as_ref().is_some_and(|c| (c.kind, c.flags, c.ts, c.part, c.parts, c.bytes) == (b'v', b'k', 1_234_567, 1, 3, &b"abc"[..])));
        assert!(f.get(..11).and_then(parse).is_none());
    }

    /// An offer as Chrome makes one (recvonly video and audio), answered: the peer sends H.264 on
    /// the constrained baseline payload type in fragments, with TWCC BWE enabled.
    #[test]
    fn a_browsers_offer_is_answered_and_its_payload_type_picked() -> anyhow::Result<()> {
        let w = Webrtc::default();
        let crypto = Arc::new(str0m::crypto::from_feature_flags());
        assert!(w.offer("avc1.42E01f", OFFER).is_err(), "off until its socket is there");
        let on = On::new(vec![SocketAddr::from(([192, 168, 1, 10], 7072))], crypto, Instant::now())?;
        let _ = w.on.set(on);
        let (peer, answer) = w.offer("avc1.42E01f", OFFER)?;
        assert!(answer.contains("a=ice-lite") && answer.contains("192.168.1.10 7072"), "{answer}");
        assert!(answer.contains("a=sendonly") && answer.contains("H264/90000"), "{answer}");
        assert!(answer.contains("a=extmap:5 http://www.webrtc.org/experiments/rtp-hdrext/playout-delay"), "{answer}");
        let Ok(Ctrl::Add(mut p)) = w.ctrl_rx.try_recv() else { anyhow::bail!("no peer for the loop") };
        anyhow::ensure!(!p.local_ufrag.is_empty(), "local ufrag extracted for O(1) STUN demux");
        let (Some(video), Some(audio)) = (p.video, p.audio) else { anyhow::bail!("its media weren't found in its offer") };
        assert_eq!((video.to_string(), audio.to_string()), ("0".to_owned(), "1".to_owned()));
        let pt = p.rtc.writer(video).and_then(|w| pick(w.payload_params(), Codec::H264));
        let params = p.rtc.codec_config().params().iter().find(|x| Some(x.pt()) == pt).map(|x| x.spec().format);
        assert!(params.is_some_and(|f| f.packetization_mode == Some(1) && f.profile_level_id == Some(0x42e01f)), "{params:?}");
        // A stream in a codec this browser doesn't take isn't offered a peer.
        assert!(w.offer("vp09.00.10.08", OFFER.replace("VP9", "VPX").as_str()).is_err());
        drop(peer);
        assert!(matches!(w.ctrl_rx.try_recv(), Ok(Ctrl::Gone(_))));
        Ok(())
    }

    /// Build a minimal valid RFC 5389 STUN Binding Request carrying a `USERNAME` attribute.
    fn stun_binding_with_username(username: &str) -> Vec<u8> {
        let ubytes = username.as_bytes();
        let padded = (ubytes.len() + 3) & !3;
        let msg_len = 4 + padded;
        let mut pkt = Vec::with_capacity(20 + msg_len);
        pkt.extend_from_slice(&0x0001u16.to_be_bytes()); // Binding Request
        pkt.extend_from_slice(&(u16::try_from(msg_len).unwrap_or(0)).to_be_bytes());
        pkt.extend_from_slice(&[0x21, 0x12, 0xa4, 0x42]); // magic cookie
        pkt.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]); // txid
        pkt.extend_from_slice(&0x0006u16.to_be_bytes()); // USERNAME
        pkt.extend_from_slice(&(u16::try_from(ubytes.len()).unwrap_or(0)).to_be_bytes());
        pkt.extend_from_slice(ubytes);
        pkt.resize(20 + msg_len, 0);
        pkt
    }

    #[test]
    fn stun_username_local_ufrag_parses_cleanly_and_rejects_non_stun() {
        let pkt = stun_binding_with_username("srvUfrag:cliUfrag");
        assert_eq!(stun_local_ufrag(&pkt), Some("srvUfrag"));
        // DTLS record (first byte 22) and RTP packet (first byte 0x80) are rejected in O(1).
        assert_eq!(stun_local_ufrag(&[22u8; 32]), None);
        assert_eq!(stun_local_ufrag(&[0x80u8; 32]), None);
        // Truncated / bad cookie packets never panic.
        assert_eq!(stun_local_ufrag(pkt.get(..10).unwrap_or_default()), None);
        let mut bad_cookie = pkt.clone();
        if let Some(b) = bad_cookie.get_mut(4) {
            *b = 0xff;
        }
        assert_eq!(stun_local_ufrag(&bad_cookie), None);
    }

    #[test]
    fn dtls_certificate_rotates_after_max_age_and_stays_stable_before() -> anyhow::Result<()> {
        let crypto = Arc::new(str0m::crypto::from_feature_flags());
        let t0 = Instant::now();
        let on = On::new(vec![SocketAddr::from(([127, 0, 0, 1], 7072))], crypto, t0)?;
        let c1 = on.current_cert(t0 + Duration::from_secs(60), Duration::from_secs(3600))?;
        let c2 = on.current_cert(t0 + Duration::from_secs(120), Duration::from_secs(3600))?;
        anyhow::ensure!(c1.fingerprint() == c2.fingerprint(), "cert should not rotate before max_age");
        let c3 = on.current_cert(t0 + Duration::from_secs(3601), Duration::from_secs(3600))?;
        anyhow::ensure!(c1.fingerprint() != c3.fingerprint(), "cert must rotate once max_age elapses");
        Ok(())
    }

    #[test]
    fn zero_copy_reassembly_handles_out_of_order_and_single_pass_join() -> anyhow::Result<()> {
        let crypto = Arc::new(str0m::crypto::from_feature_flags());
        let t0 = Instant::now();
        let on = On::new(vec![SocketAddr::from(([127, 0, 0, 1], 7072))], crypto, t0)?;
        let w = Webrtc::default();
        let _ = w.on.set(on);
        let (_peer, _) = w.offer("avc1.42E01f", OFFER)?;
        let Ok(Ctrl::Add(mut p)) = w.ctrl_rx.try_recv() else { anyhow::bail!("missing peer") };
        let f2 = Bytes::from(crate::browser::stream::frame(b'v', b'k', 42, 2, 3, b"CCC"));
        let f0 = Bytes::from(crate::browser::stream::frame(b'v', b'k', 42, 0, 3, b"AAAA"));
        let f1 = Bytes::from(crate::browser::stream::frame(b'v', b'k', 42, 1, 3, b"BB"));
        assert!(!p.assemble_piece(b'v', 42, 2, 3, f2.slice(12..), t0));
        assert!(!p.assemble_piece(b'v', 42, 0, 3, f0.slice(12..), t0));
        assert!(p.assemble_piece(b'v', 42, 1, 3, f1.slice(12..), t0));
        assert_eq!(p.reassemble_buf.as_slice(), b"AAAABBCCC");
        // Duplicate part before completion does not double-count.
        assert!(!p.assemble_piece(b'v', 99, 0, 2, Bytes::from_static(b"11"), t0));
        assert!(!p.assemble_piece(b'v', 99, 0, 2, Bytes::from_static(b"11"), t0));
        assert!(p.assemble_piece(b'v', 99, 1, 2, Bytes::from_static(b"222"), t0));
        assert_eq!(p.reassemble_buf.as_slice(), b"11222");
        // TTL expiration resets stale incomplete reassembly cleanly.
        assert!(!p.assemble_piece(b'v', 100, 0, 2, Bytes::from_static(b"stale"), t0));
        assert!(!p.assemble_piece(b'v', 100, 1, 2, Bytes::from_static(b"late"), t0 + REASSEMBLE_TTL + Duration::from_millis(1)));
        // Single-part frame of the same kind clears lingering partial reassembly.
        assert!(p.pieces.is_some());
        p.chunk(Bytes::from(crate::browser::stream::frame(b'v', b'k', 101, 0, 1, b"single")), t0 + REASSEMBLE_TTL + Duration::from_millis(2));
        assert!(p.pieces.is_none());
        // Oversized reassembly past MAX_REASSEMBLE_BYTES is rejected and cleared.
        let big = Bytes::from(vec![0u8; MAX_REASSEMBLE_BYTES / 2 + 16]);
        assert!(!p.assemble_piece(b'v', 102, 0, 2, big.clone(), t0));
        assert!(!p.assemble_piece(b'v', 102, 1, 2, big, t0));
        assert!(p.pieces.is_none());
        Ok(())
    }

    #[test]
    fn ice_disconnect_grace_recovers_within_window_and_closes_after_grace() -> anyhow::Result<()> {
        let crypto = Arc::new(str0m::crypto::from_feature_flags());
        let on = On::new(vec![SocketAddr::from(([127, 0, 0, 1], 7072))], crypto, Instant::now())?;
        let w = Webrtc::default();
        let _ = w.on.set(on);
        let (peer, _) = w.offer("avc1.42E01f", OFFER)?;
        let Ok(Ctrl::Add(mut p)) = w.ctrl_rx.try_recv() else { anyhow::bail!("missing peer") };
        let t0 = Instant::now();
        p.event(Event::Connected, t0);
        assert_eq!(peer.said.try_recv().ok(), Some(Said::Connected));
        // Transient disconnect does NOT kill peer immediately.
        p.event(Event::IceConnectionStateChange(IceConnectionState::Disconnected), t0);
        assert!(p.alive(t0 + Duration::from_secs(2)), "peer must survive transient disconnect within 5s grace");
        assert!(peer.said.try_recv().is_err(), "no premature Gone emitted");
        // Recovery clears the grace timer.
        p.event(Event::IceConnectionStateChange(IceConnectionState::Connected), t0 + Duration::from_secs(3));
        assert!(p.disconnected_at.is_none());
        assert!(p.alive(t0 + Duration::from_secs(10)), "recovered peer stays alive past original grace window");
        // Sustained disconnect past DISCONNECT_GRACE closes cleanly.
        let t1 = t0 + Duration::from_secs(11);
        p.event(Event::IceConnectionStateChange(IceConnectionState::Disconnected), t1);
        assert!(!p.alive(t1 + DISCONNECT_GRACE), "peer must close once 5s grace elapses");
        assert!(matches!(peer.said.try_recv(), Ok(Said::Gone(_))));
        Ok(())
    }

    #[test]
    fn bwe_bitrate_feedback_throttles_interval_and_15_percent_delta() -> anyhow::Result<()> {
        let crypto = Arc::new(str0m::crypto::from_feature_flags());
        let on = On::new(vec![SocketAddr::from(([127, 0, 0, 1], 7072))], crypto, Instant::now())?;
        let w = Webrtc::default();
        let _ = w.on.set(on);
        let (peer, _) = w.offer("avc1.42E01f", OFFER)?;
        let Ok(Ctrl::Add(mut p)) = w.ctrl_rx.try_recv() else { anyhow::bail!("missing peer") };
        let t0 = Instant::now();
        // First estimate emits immediately (clamped to encoder range).
        assert!(p.maybe_say_bitrate(4_000_000, t0));
        assert_eq!(peer.said.try_recv().ok(), Some(Said::Bitrate(4_000_000)));
        // Within 1s: suppressed even for big delta.
        assert!(!p.maybe_say_bitrate(8_000_000, t0 + Duration::from_millis(500)));
        // Past 1s, <15% delta: suppressed.
        assert!(!p.maybe_say_bitrate(4_400_000, t0 + Duration::from_millis(1200)));
        // Past 1s, >=15% delta: emitted!
        assert!(p.maybe_say_bitrate(2_000_000, t0 + Duration::from_millis(1500)));
        assert_eq!(peer.said.try_recv().ok(), Some(Said::Bitrate(2_000_000)));
        // Clamped at floor and ceiling.
        assert!(p.maybe_say_bitrate(10_000, t0 + Duration::from_secs(3)));
        assert_eq!(peer.said.try_recv().ok(), Some(Said::Bitrate(MIN_BWE_BPS)));
        assert!(p.maybe_say_bitrate(100_000_000, t0 + Duration::from_secs(5)));
        assert_eq!(peer.said.try_recv().ok(), Some(Said::Bitrate(DESIRED_BWE_BPS)));
        Ok(())
    }

    #[test]
    fn trickle_ice_accepts_valid_candidate_and_ignores_mdns_cleanly() -> anyhow::Result<()> {
        let crypto = Arc::new(str0m::crypto::from_feature_flags());
        let on = On::new(vec![SocketAddr::from(([127, 0, 0, 1], 7072))], crypto, Instant::now())?;
        let w = Webrtc::default();
        let _ = w.on.set(on);
        let (_peer, _) = w.offer("avc1.42E01f", OFFER)?;
        let Ok(Ctrl::Add(mut p)) = w.ctrl_rx.try_recv() else { anyhow::bail!("missing peer") };
        p.add_remote_candidate("a=candidate:1 1 udp 2122260223 192.168.1.50 54321 typ host");
        p.add_remote_candidate("candidate:2 1 udp 2122260223 abcdef.local 54322 typ host");
        p.add_remote_candidate("");
        assert!(!p.broken, "trickle ICE candidates (valid, mDNS, empty) must never break the peer");
        Ok(())
    }

    /// Drive 128 concurrent str0m peers in-process through `Peers`: verify O(1) STUN ufrag and
    /// SocketAddr routing, dirty-queue drain, idle sleep with 0 peers (no timer armed), and zero
    /// leaked peers or map entries on teardown / shutdown.
    #[test]
    fn scale_128_concurrent_peers_o1_demux_timer_wheel_and_clean_shutdown() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let server_sock = bind_udp(SocketAddr::from(([127, 0, 0, 1], 0)))?;
            let server_addr = server_sock.local_addr()?;
            let crypto = Arc::new(str0m::crypto::from_feature_flags());
            let w = Arc::new(Webrtc::default());
            let _ = w.on.set(On::new(vec![server_addr], crypto.clone(), Instant::now())?);

            let mut peers = Peers::new(vec![BoundSocket { socket: server_sock, local: server_addr, candidate: server_addr }], MOST);
            // Idle with 0 peers: timer wheel has no deadline (sleeps indefinitely with 0 wakeups).
            anyhow::ensure!(peers.next_timer().is_none(), "0 peers must arm no timer");

            // Add 128 concurrent real str0m peers via offer/answer + verify real STUN demux & ICE!
            let mut client_handles = Vec::with_capacity(128);
            let mut client_rtcs = Vec::with_capacity(128);
            let mut turns = crate::rt::Turns::new();
            for i in 0..128usize {
                let mut cli = Rtc::builder().set_crypto_provider(crypto.clone()).build(Instant::now());
                let cli_addr = SocketAddr::from(([127, 0, 0, 1], 40_000 + u16::try_from(i)?));
                cli.add_local_candidate(Candidate::host(cli_addr, "udp")?);
                let mut ch = cli.sdp_api();
                ch.add_media(MediaKind::Video, str0m::media::Direction::RecvOnly, None, None, None);
                let (offer, pending) = ch.apply().ok_or_else(|| anyhow::anyhow!("no offer"))?;
                let (handle, answer_sdp) = w.offer("avc1.42E01f", &offer.to_sdp_string())?;
                cli.sdp_api().accept_answer(pending, str0m::change::SdpAnswer::from_sdp_string(&answer_sdp)?)?;
                let Ok(Ctrl::Add(p)) = w.ctrl_rx.try_recv() else { anyhow::bail!("missing Add for peer {i}") };
                peers.add_peer(*p);
                client_handles.push(handle);
                client_rtcs.push((cli, cli_addr));
            }
            anyhow::ensure!(peers.active == 128 && peers.by_id.len() == 128 && peers.by_ufrag.len() == 128);
            peers.drain_dirty(&mut turns).await;
            anyhow::ensure!(peers.dirty.is_empty() && peers.next_timer().is_some(), "active peers scheduled in timer wheel");

            // Pump first STUN Binding Request from each of the 128 clients into `peers.received`:
            // every packet hits O(1) STUN USERNAME ufrag lookup, caches `by_addr`, and pairs!
            for (cli, cli_addr) in &mut client_rtcs {
                cli.handle_input(Input::Timeout(Instant::now()))?;
                while let Ok(out) = cli.poll_output() {
                    match out {
                        Output::Transmit(t) => {
                            peers.received(0, &t.contents, *cli_addr);
                        }
                        Output::Timeout(_) => break,
                        Output::Event(_) => {}
                    }
                }
            }
            anyhow::ensure!(peers.by_addr.len() == 128, "all 128 peers cached in O(1) by_addr map: {}", peers.by_addr.len());
            peers.drain_dirty(&mut turns).await;

            // Tear down first 64 peers via Drop -> Ctrl::Gone and verify slot reuse + zero leaks.
            client_handles.drain(..64);
            while let Ok(c) = w.ctrl_rx.try_recv() {
                peers.handle_ctrl(c);
            }
            anyhow::ensure!(peers.active == 64 && peers.by_id.len() == 64 && peers.by_addr.len() == 64 && peers.by_ufrag.len() == 64 && peers.free.len() == 64);

            // Shutdown remaining 64 peers cleanly.
            peers.shutdown_all();
            anyhow::ensure!(
                peers.active == 0 && peers.by_id.is_empty() && peers.by_addr.is_empty() && peers.by_ufrag.is_empty() && peers.next_timer().is_none(),
                "shutdown must leave zero leaked peers or timers"
            );
            Ok(())
        })
    }

    /// Multi-homed exact destination test: two distinct bound local sockets (distinct ports on
    /// loopback representing two local interfaces) feed exact destination `SocketAddr` into str0m
    /// and transmit replies from the matching interface socket.
    #[test]
    fn multihomed_sockets_preserve_exact_local_destination() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let s0 = bind_udp(SocketAddr::from(([127, 0, 0, 1], 0)))?;
            let a0 = s0.local_addr()?;
            let s1 = bind_udp(SocketAddr::from(([127, 0, 0, 1], 0)))?;
            let a1 = s1.local_addr()?;
            anyhow::ensure!(a0 != a1);
            let crypto = Arc::new(str0m::crypto::from_feature_flags());
            let w = Webrtc::default();
            let _ = w.on.set(On::new(vec![a0, a1], crypto.clone(), Instant::now())?);

            // Client connects specifically to the SECOND candidate `a1` (which old `destination()`
            // broke by hardcoding the first candidate `a0`!).
            let mut cli = Rtc::builder().set_crypto_provider(crypto).build(Instant::now());
            let cli_sock = bind_udp(SocketAddr::from(([127, 0, 0, 1], 0)))?;
            let cli_addr = cli_sock.local_addr()?;
            cli.add_local_candidate(Candidate::host(cli_addr, "udp")?);
            let mut ch = cli.sdp_api();
            ch.add_media(MediaKind::Video, str0m::media::Direction::RecvOnly, None, None, None);
            let (offer, pending) = ch.apply().ok_or_else(|| anyhow::anyhow!("no offer"))?;
            let (_peer, answer_sdp) = w.offer("avc1.42E01f", &offer.to_sdp_string())?;
            anyhow::ensure!(answer_sdp.contains(&a0.port().to_string()) && answer_sdp.contains(&a1.port().to_string()), "both interface candidates advertised");
            cli.sdp_api().accept_answer(pending, str0m::change::SdpAnswer::from_sdp_string(&answer_sdp)?)?;
            let Ok(Ctrl::Add(p)) = w.ctrl_rx.try_recv() else { anyhow::bail!("missing peer") };

            let mut peers = Peers::new(
                vec![
                    BoundSocket { socket: s0, local: a0, candidate: a0 },
                    BoundSocket { socket: s1, local: a1, candidate: a1 },
                ],
                MOST,
            );
            let mut turns = crate::rt::Turns::new();
            peers.add_peer(*p);
            peers.drain_dirty(&mut turns).await;

            // Advance client ICE pacing clock so it probes BOTH candidates `a0` and `a1`,
            // then deliver only the probe targeting `a1` into socket index 1!
            let mut sent_to_a1 = 0usize;
            let mut sim_now = Instant::now();
            for _ in 0..16 {
                cli.handle_input(Input::Timeout(sim_now))?;
                let mut next_t = sim_now + Duration::from_millis(50);
                while let Ok(out) = cli.poll_output() {
                    match out {
                        Output::Transmit(t) => {
                            if t.destination == a1 {
                                sent_to_a1 += 1;
                                peers.received(1, &t.contents, cli_addr);
                            }
                        }
                        Output::Timeout(t) => {
                            next_t = t;
                            break;
                        }
                        Output::Event(_) => {}
                    }
                }
                if sent_to_a1 > 0 {
                    break;
                }
                sim_now = next_t.max(sim_now + Duration::from_millis(25));
            }
            anyhow::ensure!(sent_to_a1 > 0, "client probed second interface {a1}");
            peers.drain_dirty(&mut turns).await;

            // Verify the reply arrived at `cli_sock` FROM exact source `a1` (not `a0`)!
            let mut buf = [0u8; 2048];
            let (_, from) = crate::rt::timeout(Duration::from_secs(2), cli_sock.recv_from(&mut buf)).await??;
            anyhow::ensure!(from == a1, "reply must originate from exact matched interface {a1}, got {from}");
            peers.shutdown_all();
            Ok(())
        })
    }

    /// Server `serve` loop honors `Shutdown` cleanly when idle (0 peers) and with active peers.
    #[test]
    fn serve_loop_shuts_down_cleanly_on_hub_shutdown() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let sock = bind_udp(SocketAddr::from(([127, 0, 0, 1], 0)))?;
            let addr = sock.local_addr()?;
            let w = Arc::new(Webrtc::default());
            let sd = crate::rt::Shutdown::new();
            let peers = Peers::new(vec![BoundSocket { socket: sock, local: addr, candidate: addr }], MOST);
            let w_loop = Arc::clone(&w);
            let sd_loop = sd.clone();
            let task = crate::rt::spawn_spread_joined(async move { peers.serve(&w_loop.ctrl_rx, &w_loop.media_rx, sd_loop).await });
            sd.cancel();
            let res = crate::rt::timeout(Duration::from_secs(2), task).await?;
            res.map_err(|_| anyhow::anyhow!("serve task panicked"))??;
            Ok(())
        })
    }

    /// Regression test for slab slot-reuse ABA in the timer wheel: Peer A schedules an early
    /// deadline on slot 0 and is removed, leaving a tombstone; Peer B reuses slot 0 with a later
    /// deadline; monotonic `next_timer_gen` guarantees Peer A's tombstone never matches Peer B.
    #[test]
    fn slab_slot_reuse_aba_ignores_removed_peer_tombstones() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let sock = bind_udp(SocketAddr::from(([127, 0, 0, 1], 0)))?;
            let addr = sock.local_addr()?;
            let crypto = Arc::new(str0m::crypto::from_feature_flags());
            let t0 = Instant::now();
            let w = Webrtc::default();
            let _ = w.on.set(On::new(vec![addr], crypto, t0)?);
            let mut peers = Peers::new(vec![BoundSocket { socket: sock, local: addr, candidate: addr }], MOST);

            // Peer A gets slot 0 and schedules an already-expired deadline (gen 1).
            let (_pa, _) = w.offer("avc1.42E01f", OFFER)?;
            let Ok(Ctrl::Add(mut pa)) = w.ctrl_rx.try_recv() else { anyhow::bail!("missing peer A") };
            pa.due = t0;
            peers.add_peer(*pa);
            peers.schedule_timer(0);
            let gen_a = peers.slots.first().and_then(Option::as_ref).map(|p| p.timer_gen).unwrap_or(0);
            // Remove Peer A: leaves `(t0, 0, gen_a)` as a tombstone in `peers.timers`.
            peers.remove_peer(0);

            // Peer B reuses slot 0 with a far-future deadline and gets a strictly newer generation.
            let (_pb, _) = w.offer("avc1.42E01f", OFFER)?;
            let Ok(Ctrl::Add(mut pb)) = w.ctrl_rx.try_recv() else { anyhow::bail!("missing peer B") };
            let later = t0 + Duration::from_secs(10);
            pb.due = later;
            pb.connected = true;
            peers.add_peer(*pb);
            peers.dirty.clear();
            if let Some(p) = peers.slots.first_mut().and_then(Option::as_mut) {
                p.dirty = false;
            }
            peers.schedule_timer(0);
            let gen_b = peers.slots.first().and_then(Option::as_ref).map(|p| p.timer_gen).unwrap_or(0);
            anyhow::ensure!(gen_b != gen_a, "reused slot must never collide with old timer_gen ({gen_a} vs {gen_b})");

            // `next_timer()` must pop Peer A's stale tombstone and report Peer B's `later` deadline.
            anyhow::ensure!(peers.next_timer() == Some(later), "next_timer must skip Peer A's tombstone");
            // `fire_due_timers(t0 + 1s)` must NOT wake or mark Peer B dirty.
            peers.fire_due_timers(t0 + Duration::from_secs(1));
            anyhow::ensure!(peers.dirty.is_empty(), "Peer B must not be woken by Peer A's expired tombstone");
            peers.shutdown_all();
            Ok(())
        })
    }

    /// Sustained UDP bursts past `BATCH` must never starve due timers or outbound media chunks.
    #[test]
    fn sustained_udp_traffic_does_not_starve_timers_or_media() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let srv_sock = bind_udp(SocketAddr::from(([127, 0, 0, 1], 0)))?;
            let srv_addr = srv_sock.local_addr()?;
            let flood_sock = bind_udp(SocketAddr::from(([127, 0, 0, 1], 0)))?;
            let crypto = Arc::new(str0m::crypto::from_feature_flags());
            let w = Arc::new(Webrtc::default());
            let _ = w.on.set(On::new(vec![srv_addr], crypto, Instant::now())?);
            let sd = crate::rt::Shutdown::new();
            let peers = Peers::new(vec![BoundSocket { socket: srv_sock, local: srv_addr, candidate: srv_addr }], MOST);

            let w_loop = Arc::clone(&w);
            let sd_loop = sd.clone();
            let srv_task = crate::rt::spawn_spread_joined(async move { peers.serve(&w_loop.ctrl_rx, &w_loop.media_rx, sd_loop).await });

            // Pre-saturate the server UDP socket past `BATCH` and keep blasting continuously.
            let junk = [0x80u8; 64];
            for _ in 0..(BATCH * 2) {
                let _ = flood_sock.try_send_to(&junk, srv_addr);
            }
            let stop_flood = crate::rt::Shutdown::new();
            let sf = stop_flood.clone();
            let flood_task = crate::rt::spawn_spread_joined(async move {
                while !sf.is_cancelled() {
                    for _ in 0..(BATCH * 2) {
                        let _ = flood_sock.try_send_to(&junk, srv_addr);
                    }
                    crate::rt::maybe_yield().await;
                }
            });

            // Now add a peer whose connect deadline expires in 300ms and queue 64 media chunks
            // right into the active UDP flood: BOTH media draining and timer expiration must make
            // prompt progress without starvation.
            let (peer, _) = w.offer("avc1.42E01f", OFFER)?;
            let Ok(Ctrl::Add(mut p)) = w.ctrl_rx.try_recv() else { anyhow::bail!("missing peer") };
            p.began = Instant::now() - (CONNECT_WITHIN - Duration::from_millis(300));
            let _ = w.ctrl_tx.try_send(Ctrl::Add(p));
            for i in 0..64i64 {
                peer.chunk(&Bytes::from(crate::browser::stream::frame(b'v', b'k', i, 0, 1, b"frame")));
            }

            let got = crate::rt::timeout(Duration::from_secs(3), peer.said.recv()).await??;
            anyhow::ensure!(matches!(got, Said::Gone(_)), "expected timer-driven Gone under UDP flood, got {got:?}");
            let drain_deadline = Instant::now() + Duration::from_secs(2);
            while !w.media_rx.is_empty() && Instant::now() < drain_deadline {
                crate::rt::sleep_until(Instant::now() + Duration::from_millis(10)).await;
            }
            anyhow::ensure!(w.media_rx.is_empty(), "media queue must not be starved under sustained UDP bursts");

            stop_flood.cancel();
            sd.cancel();
            let _ = crate::rt::timeout(Duration::from_secs(2), flood_task).await;
            let _ = crate::rt::timeout(Duration::from_secs(2), srv_task).await;
            Ok(())
        })
    }

    /// Explicit `webrtc_advertise` with an external NAT-mapped port must still bind `bind.port()`
    /// locally while advertising the external candidate address.
    #[test]
    fn bind_sockets_binds_local_port_while_advertising_external_port() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            // Try a small non-ephemeral port range so we never race with parallel tests' port-0 binds.
            let mut bound_pair = None;
            for local_port in 27_072u16..27_172 {
                let external_port = local_port.saturating_add(10_000);
                let adv = vec![format!("127.0.0.1:{external_port}")];
                if let Ok((bound, cands)) = bind_sockets(&adv, SocketAddr::from(([0, 0, 0, 0], local_port))).await {
                    bound_pair = Some((local_port, external_port, bound, cands));
                    break;
                }
            }
            let (local_port, external_port, bound, cands) = bound_pair.ok_or_else(|| anyhow::anyhow!("no free test port in 27072..27172"))?;
            anyhow::ensure!(bound.len() == 1, "expected 1 bound socket, got {}", bound.len());
            let first = bound.first().ok_or_else(|| anyhow::anyhow!("missing bound socket"))?;
            anyhow::ensure!(first.local.port() == local_port, "must bind local port {local_port}, got {}", first.local);
            anyhow::ensure!(first.candidate == SocketAddr::from(([127, 0, 0, 1], external_port)), "candidate must advertise external port, got {}", first.candidate);
            anyhow::ensure!(cands == vec![SocketAddr::from(([127, 0, 0, 1], external_port))]);
            Ok(())
        })
    }

    /// Forged STUN packets (valid local_ufrag, invalid MESSAGE-INTEGRITY) and unknown non-STUN UDP
    /// junk must be dropped in O(1) without inserting into `by_addr` or hijacking a live peer.
    #[test]
    fn unknown_non_stun_and_forged_stun_never_scan_or_hijack_by_addr() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let sock = bind_udp(SocketAddr::from(([127, 0, 0, 1], 0)))?;
            let addr = sock.local_addr()?;
            let crypto = Arc::new(str0m::crypto::from_feature_flags());
            let w = Webrtc::default();
            let _ = w.on.set(On::new(vec![addr], crypto, Instant::now())?);
            let mut peers = Peers::new(vec![BoundSocket { socket: sock, local: addr, candidate: addr }], MOST);

            let (_p0, _) = w.offer("avc1.42E01f", OFFER)?;
            let Ok(Ctrl::Add(mut p0)) = w.ctrl_rx.try_recv() else { anyhow::bail!("missing peer 0") };
            let ufrag0 = p0.local_ufrag.clone();
            p0.connected = true;
            peers.add_peer(*p0);
            let legit_from = SocketAddr::from(([127, 0, 0, 1], 40001));
            peers.bind_remote_addr(0, legit_from);

            let (_p1, _) = w.offer("avc1.42E01f", OFFER)?;
            let Ok(Ctrl::Add(p1)) = w.ctrl_rx.try_recv() else { anyhow::bail!("missing peer 1") };
            let ufrag1 = p1.local_ufrag.clone();
            peers.add_peer(*p1);

            // 1. Unknown non-STUN RTP/DTLS junk from an attacker IP is dropped in O(1).
            let attacker = SocketAddr::from(([127, 0, 0, 1], 49999));
            peers.received(0, &[0x80u8; 48], attacker);
            peers.received(0, &[22u8; 48], attacker);
            anyhow::ensure!(!peers.by_addr.contains_key(&attacker), "unknown non-STUN junk must never bind by_addr");

            // 2. Forged STUN Binding Request carrying valid local_ufrag0/ufrag1 without valid HMAC-SHA1
            //    MESSAGE-INTEGRITY is rejected and never populates or overwrites `by_addr`.
            let forged_for_p0 = stun_binding_with_username(&format!("{ufrag0}:abcd"));
            peers.received(0, &forged_for_p0, attacker);
            anyhow::ensure!(!peers.by_addr.contains_key(&attacker), "forged STUN must never bind by_addr");

            let forged_for_p1 = stun_binding_with_username(&format!("{ufrag1}:abcd"));
            peers.received(0, &forged_for_p1, legit_from);
            anyhow::ensure!(peers.by_addr.get(&legit_from) == Some(&0), "forged STUN must never hijack live peer 0's by_addr");

            // 3. Even direct `bind_remote_addr` cannot steal an active connected peer's address.
            peers.bind_remote_addr(1, legit_from);
            anyhow::ensure!(peers.by_addr.get(&legit_from) == Some(&0), "live connected peer must not lose by_addr ownership");

            peers.shutdown_all();
            Ok(())
        })
    }

    /// A recvonly offer, as Chrome 13x makes it.
    const OFFER: &str = "v=0\r\n\
o=- 4611731400430051336 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0 1\r\n\
a=extmap-allow-mixed\r\n\
a=msid-semantic: WMS\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96 97 102 103 108 109\r\n\
c=IN IP4 0.0.0.0\r\n\
a=rtcp:9 IN IP4 0.0.0.0\r\n\
a=ice-ufrag:abcd\r\n\
a=ice-pwd:abcdefghijklmnopqrstuvwx\r\n\
a=ice-options:trickle\r\n\
a=fingerprint:sha-256 7B:8B:F0:65:5F:78:E2:51:3B:AC:6F:F3:3F:46:1B:35:DC:B8:5F:64:1A:24:C2:43:F0:A1:58:D0:A1:2C:19:08\r\n\
a=setup:actpass\r\n\
a=mid:0\r\n\
a=extmap:1 urn:ietf:params:rtp-hdrext:toffset\r\n\
a=extmap:2 http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time\r\n\
a=extmap:3 urn:3gpp:video-orientation\r\n\
a=extmap:4 http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01\r\n\
a=extmap:5 http://www.webrtc.org/experiments/rtp-hdrext/playout-delay\r\n\
a=extmap:9 urn:ietf:params:rtp-hdrext:sdes:mid\r\n\
a=recvonly\r\n\
a=rtcp-mux\r\n\
a=rtcp-rsize\r\n\
a=rtpmap:96 VP8/90000\r\n\
a=rtcp-fb:96 goog-remb\r\n\
a=rtcp-fb:96 transport-cc\r\n\
a=rtcp-fb:96 ccm fir\r\n\
a=rtcp-fb:96 nack\r\n\
a=rtcp-fb:96 nack pli\r\n\
a=rtpmap:97 rtx/90000\r\n\
a=fmtp:97 apt=96\r\n\
a=rtpmap:102 H264/90000\r\n\
a=rtcp-fb:102 goog-remb\r\n\
a=rtcp-fb:102 transport-cc\r\n\
a=rtcp-fb:102 ccm fir\r\n\
a=rtcp-fb:102 nack\r\n\
a=rtcp-fb:102 nack pli\r\n\
a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n\
a=rtpmap:103 rtx/90000\r\n\
a=fmtp:103 apt=102\r\n\
a=rtpmap:108 VP9/90000\r\n\
a=rtcp-fb:108 goog-remb\r\n\
a=rtcp-fb:108 transport-cc\r\n\
a=rtcp-fb:108 ccm fir\r\n\
a=rtcp-fb:108 nack\r\n\
a=rtcp-fb:108 nack pli\r\n\
a=fmtp:108 profile-id=0\r\n\
a=rtpmap:109 rtx/90000\r\n\
a=fmtp:109 apt=108\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
c=IN IP4 0.0.0.0\r\n\
a=rtcp:9 IN IP4 0.0.0.0\r\n\
a=ice-ufrag:abcd\r\n\
a=ice-pwd:abcdefghijklmnopqrstuvwx\r\n\
a=ice-options:trickle\r\n\
a=fingerprint:sha-256 7B:8B:F0:65:5F:78:E2:51:3B:AC:6F:F3:3F:46:1B:35:DC:B8:5F:64:1A:24:C2:43:F0:A1:58:D0:A1:2C:19:08\r\n\
a=setup:actpass\r\n\
a=mid:1\r\n\
a=extmap:1 urn:ietf:params:rtp-hdrext:ssrc-audio-level\r\n\
a=extmap:9 urn:ietf:params:rtp-hdrext:sdes:mid\r\n\
a=recvonly\r\n\
a=rtcp-mux\r\n\
a=rtcp-rsize\r\n\
a=rtpmap:111 opus/48000/2\r\n\
a=rtcp-fb:111 transport-cc\r\n\
a=fmtp:111 minptime=10;useinbandfec=1\r\n";
}
