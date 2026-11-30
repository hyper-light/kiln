/**
 * Live pages agents show in the conversation (docs/previews.md, "Streams"): an agent's
 * `show_live` call, drawn as the page itself running on the agent's machine (its dev server, its
 * files, its network), streamed here. Its picture comes as video (the size of this frame at this
 * screen's density), its sound as Opus once you turn it on: over WebRTC when the server has it and
 * it gets through, else over its socket (WebCodecs) as it does until then; in a browser with no
 * WebCodecs (any, on an http:// address other than localhost), its socket's pictures play through
 * the browser's Media Source (`live-source.ts`, no sound) until WebRTC does. What you do in it goes back:
 * taps and the mouse, the wheel, keys by meaning, text from a phone's keyboard, a paste. Out of
 * view it's let go (the stream pauses, nothing is sent) and its last picture stays.
 *
 * A field of the page's that takes text has one of the viewer's own to type in, made like it: its
 * keyboard (a tap on the field brings it up at once), its password manager's autofill, its Enter.
 * What's selected in the page copies to the viewer's clipboard. Record keeps it (its video, a log
 * of what was done in it, and that as a test) on the agent's machine; each recording shows below.
 */
import * as React from "react";
import { ArrowLeft, ArrowRight, Circle, Copy, Keyboard, Plus, RotateCw, Square, Volume2, VolumeX, X } from "lucide-react";
import { readStreamFrame } from "@/api/frames";
import { harnessApi, recordingUrl, type Recording, type StreamUp, type ToolCall, type WebrtcDown } from "@/api/harness";
import type { UnreadFrame } from "@/api/wire";
import { SelectField } from "@/components/ui/misc";
import { sendingProps, useAction } from "@/lib/action";
import { formatBytes } from "@/lib/format";
import { errorMessage } from "@/lib/hooks";
import { apiPath } from "@/lib/peer-base";
import { useSuspenseResource } from "@/lib/resource";
import { copyLater } from "@/views/terminal/clipboard";
import { duration } from "./derive";
import { Beam, PrismLabel } from "./signals";
import { chunkOf, fieldAt, liveOf, modifiers, pagePoint, secret, shapeOf, typedUrl, type FieldPlace, type LiveStream, type PageField } from "./live-of";
import { SourcePlayer, sourcePlays } from "./live-source";
import { shownTitle } from "./page-of";
import "./page.css";
import "./live.css";

type Status = "connecting" | "live" | "still" | "ended" | "unsupported";

const macViewer = typeof navigator !== "undefined" && /Mac|iPhone|iPad/.test(navigator.platform || navigator.userAgent);
const touchViewer = typeof window !== "undefined" && window.matchMedia?.("(pointer: coarse)").matches;
const decodes = typeof window !== "undefined" && "VideoDecoder" in window;
const plays = typeof window !== "undefined" && "AudioDecoder" in window;
const rtcs = typeof window !== "undefined" && "RTCPeerConnection" in window;
/** No WebCodecs (a browser hides them on an http:// address other than localhost): its socket's
 *  pictures play through the browser's Media Source. */
const sources = !decodes && sourcePlays;
/** Nor that (an iPhone before iOS 17.1): WebRTC is the one way its picture comes. */
const rtcOnly = !decodes && !sources && rtcs;
const insecure = typeof window !== "undefined" && window.isSecureContext === false;
/** WebRTC that didn't play here (this server's port out of reach, a codec this browser lacks):
 *  after two, this page doesn't try it again (the socket does). */
let rtcMisses = 0;

/** Why it can't be shown here, and what to do (`rtc`: what became of WebRTC, when it was the one
 *  way left). */
function cantShow(rtc?: "off" | "missed"): string {
  if (!rtcs)
    return insecure
      ? "This browser can't show live pages from kiln at a plain http:// address. Open kiln over https, or at localhost on kiln's own computer."
      : "This browser can't show live pages. Use a current Chrome, Edge, Firefox or Safari.";
  if (!insecure)
    return rtc === "off"
      ? "This browser is too old to show live pages without WebRTC, and this kiln's server doesn't have WebRTC turned on. Use a current browser, or turn WebRTC on for the server (webrtc_addr, docs/previews.md)."
      : "This browser is too old to show live pages without WebRTC, and WebRTC couldn't reach this kiln's server from here. Use a current browser.";
  return rtc === "off"
    ? "At a plain http:// address this browser shows live pages only over WebRTC (an iPhone needs iOS 17.1 or later for more), and this kiln's server doesn't have WebRTC turned on. Open kiln over https, or turn WebRTC on for the server (webrtc_addr, docs/previews.md)."
    : "At a plain http:// address this browser shows live pages only over WebRTC (an iPhone needs iOS 17.1 or later for more), and WebRTC couldn't reach this kiln's server from here: its UDP port may be blocked between you. Open kiln over https, or let that port through (docs/previews.md, “WebRTC”).";
}

/** Build the live stream WebSocket URL, honoring `/.kiln-peer/<slug>/` peer bases via `apiPath`. */
export function streamWsUrl(session: string, id: string, loc: Pick<Location, "protocol" | "host"> = location): string {
  const proto = loc.protocol === "https:" ? "wss:" : "ws:";
  const path = apiPath(`/api/harness/sessions/${encodeURIComponent(session)}/streams/${encodeURIComponent(id)}/ws`);
  return `${proto}//${loc.host}${path}`;
}

const PARTS_MAX_AGE_MS = 2000;
const PARTS_MAX_ENTRIES = 8;

/** Bounded, age-evicting multi-part frame reassembler: drops incomplete frames older than 2s and
 *  caps simultaneous partial frames at 8 so packet loss never leaks memory in `this.parts`. */
export class PartsAssembler {
  private entries = new Map<string, { parts: (Uint8Array | undefined)[]; received: number; bytes: number; at: number }>();

  get size(): number {
    return this.entries.size;
  }

  clear(): void {
    this.entries.clear();
  }

  evict(now = performance.now()): void {
    for (const [k, v] of this.entries) {
      if (now - v.at > PARTS_MAX_AGE_MS) this.entries.delete(k);
    }
  }

  push(kind: string, ts: number, part: number, parts: number, data: Uint8Array, now = performance.now()): Uint8Array | null {
    if (parts <= 1 || part < 0 || part >= parts) return null;
    this.evict(now);
    const key = `${kind}:${ts}`;
    let entry = this.entries.get(key);
    if (!entry || entry.parts.length !== parts) {
      this.entries.delete(key);
      while (this.entries.size >= PARTS_MAX_ENTRIES) {
        const oldest = this.entries.keys().next().value;
        if (oldest === undefined) break;
        this.entries.delete(oldest);
      }
      entry = { parts: new Array<Uint8Array | undefined>(parts), received: 0, bytes: 0, at: now };
      this.entries.set(key, entry);
    }
    const prev = entry.parts[part];
    if (prev) entry.bytes -= prev.length;
    else entry.received++;
    entry.parts[part] = data;
    entry.bytes += data.length;
    entry.at = now;
    if (entry.received < parts) return null;
    this.entries.delete(key);
    const out = new Uint8Array(entry.bytes);
    let offset = 0;
    for (const piece of entry.parts) {
      if (!piece) return null;
      out.set(piece, offset);
      offset += piece.length;
    }
    return out;
  }
}

/** Bounded exponential-backoff delays (ms) for dropped stream WebSockets. */
export const STREAM_RECONNECT_DELAYS_MS = [500, 1000, 2000, 4000, 8000, 15000] as const;
const NO_RECONNECT_CLOSE_CODES = new Set([1000, 1002, 1003, 1008, 1009, 4401, 4403, 4404]);

/** Next reconnect delay (ms) for a dropped stream WebSocket, or `null` when it should stop
 *  (intentional close, server-ended stream, auth/not-found close code, or retry budget exhausted). */
export function nextReconnectDelay(attempt: number, closeCode: number, opts: { closed?: boolean; serverEnded?: boolean; everOpened?: boolean } = {}): number | null {
  if (opts.closed || opts.serverEnded) return null;
  if (NO_RECONNECT_CLOSE_CODES.has(closeCode)) return null;
  // Browsers mask HTTP 401/403/404 WS rejections as 1006 without firing `onopen`: cap unopened tries tightly.
  if (opts.everOpened === false && attempt >= 2) return null;
  if (attempt < 0 || attempt >= STREAM_RECONNECT_DELAYS_MS.length) return null;
  return STREAM_RECONNECT_DELAYS_MS[attempt] ?? null;
}

/** Decide how to react to a WebRTC ICE / connection state transition. */
export function iceActionForState(
  state: RTCIceConnectionState | RTCPeerConnectionState,
  ctx: { playing: boolean; restarts: number; maxRestarts?: number },
): "clear" | "schedule-restart" | "restart-now" | "fallback" | "none" {
  const max = ctx.maxRestarts ?? 2;
  if (state === "connected" || state === "completed") return "clear";
  if (state === "disconnected") return ctx.playing && ctx.restarts < max ? "schedule-restart" : "none";
  if (state === "failed") return ctx.playing && ctx.restarts < max ? "restart-now" : "fallback";
  if (state === "closed") return "fallback";
  return "none";
}

let nextPresenterOwner = 1;
const canvasOwners = new WeakMap<HTMLCanvasElement, number>();

/** GPU-friendly WebCodecs frame presenter: prefers zero-copy `ImageBitmapRenderingContext`
 *  (`transferFromImageBitmap`) with latest-frame coalescing so the decoder pool never stalls,
 *  falling back cleanly to a cached 2D context for Safari/WebKit edge cases and headless/test DOMs. */
export class FramePresenter {
  private bitmapCtx: ImageBitmapRenderingContext | null = null;
  private ctx2d: CanvasRenderingContext2D | null = null;
  private inFlight = false;
  private pending: { frame: VideoFrame; onDrawn: () => void } | null = null;
  private seq = 0;
  private disposed = false;
  private ownerId: number;

  constructor(private canvas: HTMLCanvasElement) {
    this.ownerId = nextPresenterOwner++;
    canvasOwners.set(canvas, this.ownerId);
    if (typeof createImageBitmap === "function" && typeof ImageBitmapRenderingContext !== "undefined") {
      try {
        const ctx = canvas.getContext("bitmaprenderer");
        if (ctx) this.bitmapCtx = ctx;
      } catch {
        this.bitmapCtx = null;
      }
    }
    if (!this.bitmapCtx) {
      this.ctx2d = canvas.getContext("2d", { desynchronized: true }) ?? canvas.getContext("2d");
    }
  }

  get mode(): "bitmaprenderer" | "2d" | "none" {
    return this.bitmapCtx ? "bitmaprenderer" : this.ctx2d ? "2d" : "none";
  }

  present(frame: VideoFrame, onDrawn: () => void): void {
    if (this.disposed) {
      frame.close();
      return;
    }
    if (!this.bitmapCtx) {
      const c = this.canvas;
      if (c.width !== frame.displayWidth || c.height !== frame.displayHeight) {
        c.width = frame.displayWidth;
        c.height = frame.displayHeight;
      }
      this.ctx2d?.drawImage(frame, 0, 0, c.width, c.height);
      frame.close();
      onDrawn();
      return;
    }
    if (this.inFlight) {
      // Coalesce: keep only the newest decoded frame so hardware decoder pools never stall.
      this.pending?.frame.close();
      this.pending = { frame, onDrawn };
      return;
    }
    this.flushBitmap(frame, onDrawn);
  }

  private flushBitmap(frame: VideoFrame, onDrawn: () => void): void {
    const bitmapCtx = this.bitmapCtx;
    if (!bitmapCtx || this.disposed) {
      frame.close();
      return;
    }
    this.inFlight = true;
    const seq = this.seq;
    const w = frame.displayWidth;
    const h = frame.displayHeight;
    void createImageBitmap(frame)
      .then(
        (bm) => {
          frame.close();
          if (seq === this.seq && !this.disposed) {
            if (this.canvas.width !== w || this.canvas.height !== h) {
              this.canvas.width = w;
              this.canvas.height = h;
            }
            bitmapCtx.transferFromImageBitmap(bm);
            onDrawn();
          } else {
            bm.close();
          }
        },
        () => {
          try {
            frame.close();
          } catch {
            // Already closed.
          }
        },
      )
      .finally(() => {
        this.inFlight = false;
        const next = this.pending;
        this.pending = null;
        if (next && !this.disposed) this.flushBitmap(next.frame, next.onDrawn);
        else if (next) next.frame.close();
      });
  }

  clear(): void {
    this.seq++;
    if (this.pending) {
      this.pending.frame.close();
      this.pending = null;
    }
    if (this.bitmapCtx) this.bitmapCtx.transferFromImageBitmap(null);
    else this.ctx2d?.clearRect(0, 0, this.canvas.width, this.canvas.height);
  }

  private ensureCanvasSize(w: number, h: number): void {
    if (w > 0 && h > 0 && (this.canvas.width === 0 || this.canvas.height === 0)) {
      this.canvas.width = w;
      this.canvas.height = h;
    }
  }

  freezeVideo(v: HTMLVideoElement): void {
    if (v.videoWidth <= 0) return;
    const w = v.videoWidth;
    const h = v.videoHeight;
    if (this.bitmapCtx) {
      const bitmapCtx = this.bitmapCtx;
      const seq = ++this.seq;
      const ownerId = this.ownerId;
      void createImageBitmap(v)
        .then((bm) => {
          if (seq === this.seq && !this.disposed && canvasOwners.get(this.canvas) === ownerId) {
            this.ensureCanvasSize(w, h);
            bitmapCtx.transferFromImageBitmap(bm);
          } else {
            bm.close();
          }
        })
        .catch(() => undefined);
    } else {
      this.ensureCanvasSize(w, h);
      this.ctx2d?.drawImage(v, 0, 0, this.canvas.width, this.canvas.height);
    }
  }

  /** Cancel queued live frames and freeze the last frame of `v` (if provided) onto the canvas even
   *  after disposal, guarding against a newer `Viewing` taking ownership of the same canvas. */
  freezeAndDispose(v: HTMLVideoElement | null): void {
    this.disposed = true;
    const seq = ++this.seq;
    if (this.pending) {
      this.pending.frame.close();
      this.pending = null;
    }
    if (!v || v.videoWidth <= 0) return;
    const w = v.videoWidth;
    const h = v.videoHeight;
    if (this.bitmapCtx) {
      const bitmapCtx = this.bitmapCtx;
      const ownerId = this.ownerId;
      void createImageBitmap(v)
        .then((bm) => {
          if (seq === this.seq && canvasOwners.get(this.canvas) === ownerId) {
            this.ensureCanvasSize(w, h);
            bitmapCtx.transferFromImageBitmap(bm);
          } else {
            bm.close();
          }
        })
        .catch(() => undefined);
    } else {
      this.ensureCanvasSize(w, h);
      this.ctx2d?.drawImage(v, 0, 0, this.canvas.width, this.canvas.height);
    }
  }

  dispose(): void {
    this.freezeAndDispose(null);
  }
}

/** One viewing of a stream: its socket, its decoders, what it draws; its WebRTC peer, when the
 *  server has WebRTC (`rtc`: its picture plays in `player`, under the canvas, which is clear then).
 *  With no WebCodecs, its socket's pictures play in `sourced` (under `player`) through Media Source. */
export class Viewing {
  private ws!: WebSocket;
  private video: VideoDecoder | null = null;
  private source: SourcePlayer | null = null;
  private presenter: FramePresenter;
  /** The size its pictures are coded at (its decoder's configuration says it). */
  private coded = { width: 0, height: 0 };
  /** Whether the canvas has a picture drawn on it (over what plays under it). */
  private painted = false;
  private audio: AudioDecoder | null = null;
  private ctx: AudioContext | null = null;
  private playAt = 0;
  private needKey = true;
  private parts = new PartsAssembler();
  private frames = 0;
  private counted = performance.now();
  private pc: RTCPeerConnection | null = null;
  private rtc = false;
  private rtcWait: ReturnType<typeof setTimeout> | undefined;
  private iceServers: RTCIceServer[] = [];
  private iceRestarts = 0;
  private iceRestarting = false;
  private iceRestartTimer: ReturnType<typeof setTimeout> | undefined;
  private reconnectAttempt = 0;
  private reconnectTimer: ReturnType<typeof setTimeout> | undefined;
  private everOpened = false;
  private serverEnded = false;
  /** Whether anything came yet: a server with WebRTC says so first, before anything else. */
  private heard = false;
  /** With WebRTC the one way: one try again once a peer that played goes. */
  private retried = false;
  private soundOn = false;
  closed = false;

  constructor(
    private url: string,
    private canvas: HTMLCanvasElement,
    private player: HTMLVideoElement | null,
    private sourced: HTMLVideoElement | null,
    private on: {
      open: () => void;
      status: (s: Status, why?: string) => void;
      event: (e: Record<string, unknown>) => void;
      fps: (n: number) => void;
      path: (p: "webrtc" | "socket" | "source") => void;
    },
  ) {
    this.presenter = new FramePresenter(canvas);
    this.openSocket();
  }

  private openSocket() {
    const ws = new WebSocket(this.url);
    ws.binaryType = "arraybuffer";
    this.ws = ws;
    ws.onopen = () => {
      if (this.ws !== ws || this.closed) return;
      this.everOpened = true;
      this.reconnectAttempt = 0;
      this.heard = false;
      this.parts.clear();
      this.needKey = true;
      this.on.open();
    };
    ws.onmessage = (m) => {
      if (this.ws !== ws || this.closed) return;
      // A server with WebRTC says so in its first word, however long its runner takes: anything
      // else first, and it has none (all a browser with no WebCodecs could show it with).
      const first = !this.heard;
      this.heard = true;
      if (first && rtcOnly && !(typeof m.data === "string" && m.data.includes('"can"'))) return this.cant("off");
      if (typeof m.data === "string") this.event(m.data);
      else this.chunk(m.data as ArrayBuffer);
    };
    ws.onclose = (e) => {
      if (this.ws !== ws) return;
      if (this.closed) return;
      this.unpeer(false);
      this.parts.clear();
      const delay = nextReconnectDelay(this.reconnectAttempt, e.code, {
        closed: this.closed,
        serverEnded: this.serverEnded,
        everOpened: this.everOpened,
      });
      if (delay !== null) {
        this.reconnectAttempt++;
        this.on.status("connecting", "");
        this.reconnectTimer = setTimeout(() => {
          this.reconnectTimer = undefined;
          if (!this.closed) this.openSocket();
        }, delay);
        return;
      }
      if (!this.serverEnded) this.on.status("ended", e.code === 1000 ? "" : "The connection to it was lost.");
      this.closed = true;
    };
  }

  send(m: StreamUp) {
    if (this.ws.readyState === WebSocket.OPEN) this.ws.send(JSON.stringify(m));
  }

  /** A frame that came down and couldn't be read: the server, which sent it, is told. */
  private told(f: UnreadFrame) {
    if (this.ws.readyState === WebSocket.OPEN) this.ws.send(JSON.stringify(f));
  }

  sound(on: boolean) {
    this.soundOn = on;
    if (this.player) this.player.muted = !on;
    if (!plays) return;
    if (on && !this.ctx) {
      this.ctx = new AudioContext({ sampleRate: 48000 });
      this.playAt = 0;
    } else if (!on && this.ctx) {
      void this.ctx.close();
      this.ctx = null;
    }
  }

  close() {
    this.closed = true;
    clearTimeout(this.reconnectTimer);
    this.reconnectTimer = undefined;
    this.parts.clear();
    // Snapshot the final video frame BEFORE tearing down `player.srcObject` / `source` so
    // async `createImageBitmap(v)` completes and persists the last picture after disposal.
    const freezeTarget = this.rtc && this.player && this.player.videoWidth > 0 ? this.player : this.source && this.sourced && this.sourced.videoWidth > 0 && !this.painted ? this.sourced : null;
    this.presenter.freezeAndDispose(freezeTarget);
    if (freezeTarget) this.painted = true;
    this.unpeer(false, true);
    this.ws.close(1000);
    for (const d of [this.video, this.audio]) if (d && d.state !== "closed") d.close();
    void this.ctx?.close();
    this.source?.close();
    this.source = null;
  }

  private event(text: string) {
    // Every frame is one of the socket's (`StreamDown`): one key naming it. One that isn't isn't
    // applied, and the server, which sent it, is told.
    const read = readStreamFrame(text);
    if ("unread" in read) return this.told(read.unread);
    const e = read.frame;
    // What the server couldn't read of what this page sent: noted there, on the agent's page.
    if ("refused" in e) return;
    // The server's WebRTC, or what the stream's runner said (one of `StreamSaid`'s kinds).
    const w = (e as { webrtc?: WebrtcDown }).webrtc;
    if (!w) {
      const rec = e as Record<string, unknown>;
      if ("closed" in rec || "error" in rec) this.serverEnded = true;
      return this.on.event(rec);
    }
    if (w.can) {
      if (Array.isArray(w.iceServers)) this.iceServers = w.iceServers;
      void this.offer();
    } else if (typeof w.answer === "string" && this.pc) {
      this.iceRestarting = false;
      this.pc.setRemoteDescription({ type: "answer", sdp: w.answer }).catch(() => this.unpeer(true));
    } else if (w.candidate && this.pc) {
      void this.pc.addIceCandidate(w.candidate).catch(() => undefined);
    } else if (typeof w.error === "string" || typeof w.gone === "string") {
      this.unpeer(false);
    }
  }

  /** A peer offered to the server: the picture and sound come over it once it plays. */
  private async offer(isRestart = false) {
    const player = this.player;
    if (!rtcs || !player || this.pc || this.closed || (!isRestart && rtcMisses >= 2 && !rtcOnly)) return;
    let pc: RTCPeerConnection;
    try {
      const cfg: RTCConfiguration = { bundlePolicy: "max-bundle", rtcpMuxPolicy: "require", ...(this.iceServers.length ? { iceServers: this.iceServers } : {}) };
      pc = new RTCPeerConnection(cfg);
    } catch {
      this.iceRestarting = false;
      return;
    }
    this.pc = pc;
    if (!isRestart) {
      this.iceRestarts = 0;
      this.iceRestarting = false;
    }
    pc.addTransceiver("video", { direction: "recvonly" });
    pc.addTransceiver("audio", { direction: "recvonly" });
    const media = new MediaStream();
    pc.ontrack = (e) => {
      media.addTrack(e.track);
      // Each picture as soon as it comes: there's nothing to smooth (a page changes when it does).
      const r = e.receiver as { jitterBufferTarget?: number | null; playoutDelayHint?: number };
      if ("jitterBufferTarget" in e.receiver) r.jitterBufferTarget = 0;
      else r.playoutDelayHint = 0;
      if (player.srcObject !== media) player.srcObject = media;
      player.muted = true;
      void player
        .play()
        .then(() => {
          if (!this.soundOn) return;
          // A browser that wants a gesture for sound (Safari) pauses it as it's unmuted: the
          // picture goes on without it, until Sound is pressed again.
          const keep = () => {
            player.muted = true;
            void player.play().catch(() => undefined);
          };
          player.addEventListener("pause", keep, { once: true });
          setTimeout(() => player.removeEventListener("pause", keep), 1000);
          player.muted = false;
        })
        .catch(() => undefined);
    };
    pc.onicecandidate = (e) => {
      if (this.pc !== pc || this.closed || !e.candidate?.candidate) return;
      this.send({
        webrtc: {
          candidate: {
            candidate: e.candidate.candidate,
            ...(e.candidate.sdpMid != null ? { sdpMid: e.candidate.sdpMid } : {}),
            ...(e.candidate.sdpMLineIndex != null ? { sdpMLineIndex: e.candidate.sdpMLineIndex } : {}),
          },
        },
      });
    };
    const onState = (state: RTCIceConnectionState | RTCPeerConnectionState) => {
      if (this.pc !== pc || this.closed) return;
      const act = iceActionForState(state, { playing: this.rtc, restarts: this.iceRestarts });
      if (act === "clear") {
        clearTimeout(this.iceRestartTimer);
        this.iceRestartTimer = undefined;
        this.iceRestarts = 0;
        this.iceRestarting = false;
      } else if (act === "schedule-restart") {
        if (!this.iceRestartTimer && !this.iceRestarting) {
          this.iceRestartTimer = setTimeout(() => {
            this.iceRestartTimer = undefined;
            void this.restartIce(pc);
          }, 1500);
        }
      } else if (act === "restart-now") {
        clearTimeout(this.iceRestartTimer);
        this.iceRestartTimer = undefined;
        void this.restartIce(pc);
      } else if (act === "fallback") {
        this.unpeer(true);
      }
    };
    pc.oniceconnectionstatechange = () => onState(pc.iceConnectionState);
    pc.onconnectionstatechange = () => onState(pc.connectionState);
    this.watch(pc, player);
    // It plays soon or not at all (this server's port out of reach): the socket goes on either way.
    this.rtcWait = setTimeout(() => {
      if (this.pc === pc && !this.rtc) {
        this.iceRestarting = false;
        this.unpeer(true);
      }
    }, 10_000);
    try {
      await pc.setLocalDescription(await pc.createOffer());
      if (this.pc === pc) this.send({ webrtc: { offer: pc.localDescription?.sdp } });
    } catch {
      this.iceRestarting = false;
      if (this.pc === pc) this.unpeer(isRestart);
    }
  }

  /** Replace the peer with a fresh `RTCPeerConnection` on transient disconnect/failure so DTLS
   *  re-handshakes cleanly against the server's new `str0m` peer (`api.rs` replaces the peer and
   *  resets `playing = false` on every offer) and `shown()` re-sends `{ webrtc: { playing: true } }`
   *  once media resumes, preventing duplicate RTP + WS streaming. */
  private async restartIce(pc: RTCPeerConnection) {
    if (this.pc !== pc || this.closed || this.iceRestarting) return;
    if (!this.rtc || this.iceRestarts >= 2) {
      this.unpeer(true);
      return;
    }
    const nextAttempt = this.iceRestarts + 1;
    clearTimeout(this.rtcWait);
    clearTimeout(this.iceRestartTimer);
    this.iceRestartTimer = undefined;
    this.pc = null;
    pc.close();
    this.rtc = false;
    this.needKey = true;
    const v = this.player;
    if (v) {
      if (v.videoWidth > 0) {
        this.presenter.freezeVideo(v);
        this.painted = true;
      }
      v.srcObject = null;
    }
    this.iceRestarts = nextAttempt;
    this.iceRestarting = true;
    await this.offer(true);
  }

  /** Its pictures as they're shown: the first makes it what's seen here; each is counted. */
  private watch(pc: RTCPeerConnection, player: HTMLVideoElement) {
    const v = player as HTMLVideoElement & { requestVideoFrameCallback?: (cb: () => void) => number };
    if (v.requestVideoFrameCallback) {
      const each = () => {
        if (this.pc !== pc || this.closed) return;
        if (player.videoWidth > 0) this.shown(player, 1);
        v.requestVideoFrameCallback?.(each);
      };
      v.requestVideoFrameCallback(each);
      return;
    }
    // No frame callbacks (an older Firefox): its count of pictures, a few times a second.
    let seen = 0;
    const t = setInterval(() => {
      if (this.pc !== pc || this.closed) return clearInterval(t);
      const n = player.getVideoPlaybackQuality?.().totalVideoFrames ?? 0;
      if (n > seen && player.videoWidth > 0) this.shown(player, n - seen);
      seen = n;
    }, 250);
  }

  /** A picture WebRTC showed: the canvas is clear over it (and the size of it, for where taps go). */
  private shown(player: HTMLVideoElement, n: number) {
    const c = this.canvas;
    if (!this.rtc) {
      this.rtc = true;
      this.retried = false;
      this.iceRestarting = false;
      rtcMisses = 0;
      clearTimeout(this.rtcWait);
      this.send({ webrtc: { playing: true } });
      this.presenter.clear();
      this.painted = false;
      this.on.path("webrtc");
    }
    if (c.width !== player.videoWidth || c.height !== player.videoHeight) {
      c.width = player.videoWidth;
      c.height = player.videoHeight;
    }
    this.count(n);
  }

  /** WebRTC gone, or never there: the socket's pictures are drawn here again (`tell`: the server's
   *  told, when it didn't say so itself). */
  private unpeer(tell: boolean, skipFreeze = false) {
    const pc = this.pc;
    if (!pc) return;
    this.pc = null;
    clearTimeout(this.rtcWait);
    clearTimeout(this.iceRestartTimer);
    this.iceRestartTimer = undefined;
    this.iceRestarts = 0;
    this.iceRestarting = false;
    pc.close();
    const was = this.rtc;
    this.rtc = false;
    const v = this.player;
    if (v) {
      // Its last picture stays until the socket's first.
      if (!skipFreeze && was && v.videoWidth > 0) {
        this.presenter.freezeVideo(v);
        this.painted = true;
      }
      v.srcObject = null;
    }
    if (was) {
      this.needKey = true;
      this.on.path(this.source ? "source" : "socket");
    } else rtcMisses++;
    if (tell) this.send({ webrtc: { playing: false, close: true } });
    // With no other way here: a peer that played is tried again once; else it can't be shown.
    if (rtcOnly && !this.closed) {
      if (was && !this.retried) {
        this.retried = true;
        void this.offer();
      } else this.cant("missed");
    }
  }

  /** It can't be shown here: said, and its socket let go (nothing comes that would be shown). */
  private cant(rtc: "off" | "missed") {
    if (this.closed || this.rtc) return;
    this.on.status("unsupported", cantShow(rtc));
    this.close();
  }

  private chunk(buf: ArrayBuffer) {
    const c = chunkOf(buf);
    if (!c) return;
    let data = c.data;
    if (c.parts > 1) {
      const joined = this.parts.push(c.kind, c.ts, c.part, c.parts, data);
      if (!joined) return;
      data = joined;
    }
    if (c.kind === "c") {
      const cfg = JSON.parse(new TextDecoder().decode(data)) as { codec: string; codedWidth?: number; codedHeight?: number; sampleRate?: number; numberOfChannels?: number; description?: string };
      if (c.flags === "a") this.configureAudio(cfg);
      else this.configureVideo(cfg);
      return;
    }
    if (c.kind === "a") {
      if (this.ctx && !this.rtc && this.audio?.state === "configured") this.audio.decode(new EncodedAudioChunk({ type: "key", timestamp: c.ts, data }));
      return;
    }
    if (this.rtc) {
      this.needKey = true;
      return;
    }
    const key = c.flags === "k";
    if (this.source) {
      if (this.needKey && !key) return;
      this.needKey = !this.source.picture(data, key, this.coded.width, this.coded.height);
      return;
    }
    if (!this.video || this.video.state !== "configured") return;
    if (this.needKey && !key) return;
    this.needKey = false;
    this.video.decode(new EncodedVideoChunk({ type: key ? "key" : "delta", timestamp: c.ts, data }));
  }

  /** Its pictures through Media Source: the player made once (with the first H.264 configuration),
   *  each picture it shows counted, the canvas clear over them. */
  private sourceFor(codec: string) {
    const v = this.sourced;
    if (this.source || !v || !sources) return;
    if (!codec.startsWith("avc1")) {
      if (!this.rtc && !this.pc) this.on.status("unsupported", `This browser plays only H.264 at a plain http:// address, and this page's stream is ${codec}. Open kiln over https.`);
      return;
    }
    this.source = new SourcePlayer(v, (why) => {
      if (this.closed || this.rtc) return;
      this.on.status("unsupported", `This browser couldn't play the page's pictures (${why}). Open kiln over https, or try another browser.`);
    });
    this.on.path("source");
    const each = (frames: number) => {
      if (this.closed || !this.source) return;
      if (!this.rtc && v.videoWidth > 0) {
        const c = this.canvas;
        if (this.painted) {
          this.presenter.clear();
          this.painted = false;
        }
        if (c.width !== v.videoWidth || c.height !== v.videoHeight) {
          c.width = v.videoWidth;
          c.height = v.videoHeight;
        }
        this.count(frames);
      }
    };
    const fv = v as HTMLVideoElement & { requestVideoFrameCallback?: (cb: () => void) => number };
    if (fv.requestVideoFrameCallback) {
      const next = () => {
        each(1);
        if (!this.closed && this.source) fv.requestVideoFrameCallback?.(next);
      };
      fv.requestVideoFrameCallback(next);
      return;
    }
    let seen = 0;
    const t = setInterval(() => {
      if (this.closed || !this.source) return clearInterval(t);
      const n = v.getVideoPlaybackQuality?.().totalVideoFrames ?? 0;
      if (n > seen) each(n - seen);
      seen = n;
    }, 250);
  }

  private configureVideo(cfg: { codec: string; codedWidth?: number; codedHeight?: number; description?: string }) {
    this.coded = { width: cfg.codedWidth ?? this.coded.width, height: cfg.codedHeight ?? this.coded.height };
    if (!decodes) {
      this.sourceFor(cfg.codec);
      this.needKey = true;
      return;
    }
    if (this.video && this.video.state !== "closed") this.video.close();
    this.video = new VideoDecoder({
      output: (f) => this.draw(f),
      error: () => {
        this.needKey = true;
        this.send({ control: { keyframe: true } });
      },
    });
    const description = cfg.description ? Uint8Array.from(atob(cfg.description), (ch) => ch.charCodeAt(0)) : undefined;
    this.video.configure({ codec: cfg.codec, codedWidth: cfg.codedWidth, codedHeight: cfg.codedHeight, optimizeForLatency: true, ...(description ? { description } : {}) });
    this.needKey = true;
  }

  private configureAudio(cfg: { codec: string; sampleRate?: number; numberOfChannels?: number }) {
    if (!plays) return;
    if (this.audio && this.audio.state !== "closed") this.audio.close();
    this.audio = new AudioDecoder({ output: (d) => this.play(d), error: () => {} });
    this.audio.configure({ codec: cfg.codec, sampleRate: cfg.sampleRate ?? 48000, numberOfChannels: cfg.numberOfChannels ?? 2 });
  }

  private draw(f: VideoFrame) {
    if (this.rtc) {
      f.close();
      return;
    }
    this.presenter.present(f, () => {
      this.painted = true;
      this.count(1);
    });
  }

  /** Pictures shown, said each second as a rate. */
  private count(n: number) {
    this.frames += n;
    const now = performance.now();
    if (now - this.counted >= 1000) {
      this.on.fps(Math.round((this.frames * 1000) / (now - this.counted)));
      this.frames = 0;
      this.counted = now;
    }
    this.on.status("live");
  }

  /** Sound into a small buffer ahead of now: steady, and late by no more than that. */
  private play(d: AudioData) {
    const ctx = this.ctx;
    if (!ctx) {
      d.close();
      return;
    }
    const buf = ctx.createBuffer(d.numberOfChannels, d.numberOfFrames, d.sampleRate);
    for (let ch = 0; ch < d.numberOfChannels; ch++) d.copyTo(buf.getChannelData(ch), { planeIndex: ch, format: "f32-planar" });
    d.close();
    const src = ctx.createBufferSource();
    src.buffer = buf;
    src.connect(ctx.destination);
    const now = ctx.currentTime;
    if (this.playAt < now + 0.02 || this.playAt > now + 0.4) this.playAt = now + 0.06;
    src.start(this.playAt);
    this.playAt += buf.duration;
  }
}

/** What the viewer's own field keeps in it, so a phone's keyboard has something to delete (its
 *  Backspace says nothing in an empty field). Not in a password's, whose keys say themselves. */
const KEEP = "\u200b";

/** The viewer's field, made like the page's (`shapeOf`): set on the element itself, so it's right
 *  the moment it takes the focus (a phone's keyboard is chosen then), and its type kept (`setType`:
 *  React sets an input's type each time it renders it). */
function shape(el: HTMLInputElement, f: Pick<PageField, "type" | "mode" | "ac" | "hint">, setType: (t: "text" | "password") => void) {
  const s = shapeOf(f);
  if (el.type !== s.type) el.type = s.type;
  setType(s.type);
  el.inputMode = s.inputMode;
  el.autocomplete = s.autocomplete as AutoFill;
  el.enterKeyHint = s.enterKeyHint;
  el.value = s.type === "password" ? "" : KEEP;
}

/** Whether the viewer's field is already like the page's. */
function like(el: HTMLInputElement, f: Pick<PageField, "type" | "mode" | "ac" | "hint">): boolean {
  const s = shapeOf(f);
  return el.type === s.type && el.inputMode === s.inputMode && el.autocomplete === s.autocomplete && el.enterKeyHint === s.enterKeyHint;
}

/** What a field of the page's is, in a word: its label, else its kind. */
function fieldWord(f: PageField | null): string {
  if (f?.label) return f.label;
  const kinds: Record<string, string> = { password: "Password", email: "Email", url: "Address", tel: "Phone", search: "Search", number: "Number" };
  return kinds[f?.type ?? ""] ?? "Text";
}

/** What the agent did, in a few words ("the agent clicked, typed"). */
function agentWords(did: Record<string, unknown>[]): string {
  const verbs: Record<string, string> = {
    click: "clicked",
    tap: "tapped",
    type: "typed",
    key: "pressed a key",
    scroll: "scrolled",
    go: "went to a page",
    back: "went back",
    forward: "went forward",
    reload: "reloaded",
    tab: "changed tabs",
  };
  const said = [
    ...new Set(
      did.flatMap((d) =>
        Object.keys(d)
          .map((k) => verbs[k])
          .filter(Boolean),
      ),
    ),
  ];
  return said.length ? `the agent ${said.join(", ")}` : "";
}

/** What a live page's window can be: this frame's own, at this screen's density (`fit`), or a
 *  screen's, drawn whole in the frame (its pixels, as laid out: 4K is 1920×1080 at 2×). */
const RESOLUTIONS = [
  { value: "fit", label: "Fit", title: "The frame's own size, at this screen's density" },
  { value: "720p", label: "720p", title: "1280×720", width: 1280, height: 720, scale: 1 },
  { value: "1080p", label: "1080p", title: "1920×1080", width: 1920, height: 1080, scale: 1 },
  { value: "1440p", label: "1440p", title: "2560×1440", width: 2560, height: 1440, scale: 1 },
  { value: "4k", label: "4K", title: "3840×2160 (laid out at 1920×1080, 2×)", width: 1920, height: 1080, scale: 2 },
] as const;
type Resolution = (typeof RESOLUTIONS)[number]["value"];

/** A tab of a live page's (a Chromium page's: its runner says them). */
type PageTab = { id: string; url: string; title: string };

/** A tab, as its select says it: its title, else its address, else that it's new. */
function tabWord(t: PageTab): string {
  if (t.title && t.title !== "about:blank") return t.title;
  return t.url && t.url !== "about:blank" ? t.url : "New tab";
}

/** The live page, its controls above it (`onClose`: it may be closed from here). */
export function Live({ stream: first, ev, onClose }: { stream: LiveStream; ev: string; onClose?: () => void }) {
  const [stream, setStream] = React.useState(first);
  const [status, setStatus] = React.useState<Status>(decodes || sources || rtcs ? "connecting" : "unsupported");
  const [why, setWhy] = React.useState("");
  const [address, setAddress] = React.useState(first.url);
  const [editing, setEditing] = React.useState<string | null>(null);
  const addressEl = React.useRef<HTMLInputElement | null>(null);
  /** Its tabs and the shown one's, once its runner says them (a Chromium page's). */
  const [tabs, setTabs] = React.useState<{ list: PageTab[]; shown: string } | null>(null);
  const tabsSeq = React.useRef(0);
  const [title, setTitle] = React.useState(first.title);
  const [fps, setFps] = React.useState(0);
  const [sound, setSound] = React.useState(false);
  const [macPage, setMacPage] = React.useState(false);
  /** What the agent just did in it, said for a moment, and where it touched. */
  const [agentDid, setAgentDid] = React.useState("");
  const [marks, setMarks] = React.useState<{ n: number; x: number; y: number }[]>([]);
  const quiet = React.useRef<ReturnType<typeof setTimeout> | undefined>(undefined);
  const canvas = React.useRef<HTMLCanvasElement | null>(null);
  /** WebRTC's picture, and the socket's through Media Source (with no WebCodecs here); which is
   *  what's seen (else the socket's, drawn on the canvas). */
  const player = React.useRef<HTMLVideoElement | null>(null);
  const sourced = React.useRef<HTMLVideoElement | null>(null);
  const [path, setPath] = React.useState<"webrtc" | "socket" | "source">("socket");
  /** The page's field that has the focus, and where its fields are; text selected in it. */
  const [field, setField] = React.useState<PageField | null>(null);
  const places = React.useRef<FieldPlace[]>([]);
  const [selected, setSelected] = React.useState(false);
  /** The viewer's own field (`shape`), typed in for the page's; whether it has the focus. */
  const mirror = React.useRef<HTMLInputElement | null>(null);
  const [mirrorType, setMirrorType] = React.useState<"text" | "password">("text");
  const [typing, setTyping] = React.useState(false);
  const mirrorRef = React.useCallback((el: HTMLInputElement | null) => {
    mirror.current = el;
    if (el) el.value = KEEP;
  }, []);
  const tapped = React.useRef(0);
  /** Recording it since (ms), and the recordings made while this was shown. */
  const [recording, setRecording] = React.useState<number | null>(null);
  const [recorded, setRecorded] = React.useState<Recording[]>([]);
  /** A copy asked of the page, answered by its `copied`. */
  const copying = React.useRef<((text: string) => void) | null>(null);
  const boxEl = React.useRef<HTMLDivElement | null>(null);
  const viewing = React.useRef<Viewing | null>(null);
  const size = React.useRef({ width: 0, height: 0 });
  /** Its engine, and the device it's held to (its window the device's: drawn whole in this frame). */
  const [engine, setEngine] = React.useState("chromium");
  const [held, setHeld] = React.useState<{ name: string; width: number; height: number } | null>(null);
  /** Its window out of sight where it runs (Safari's, its Mac locked or asleep): Safari slows it. */
  const [hidden, setHidden] = React.useState(false);
  const live = React.useRef({ stream, sound, macPage, held });
  live.current = { stream, sound, macPage, held };
  const moved = React.useRef<Record<string, unknown> | null>(null);
  /** Its resolution: this frame's own (`fit`), or a screen's (its window fixed, drawn whole). */
  const [resolution, setResolution] = React.useState<Resolution>("fit");
  const fixed = React.useRef<{ width: number; height: number; scale: number } | null>(null);
  const fixedName = React.useRef("");

  const send = React.useCallback((m: StreamUp) => viewing.current?.send(m), []);
  const input = React.useCallback((events: Record<string, unknown>[]) => send({ input: events }), [send]);
  const resize = React.useCallback(() => {
    const f = fixed.current;
    if (f) return send({ control: { resize: { ...f, mobile: false } } });
    const { width, height } = size.current;
    if (width > 0 && height > 0) send({ control: { resize: { width, height, scale: Math.min(2, Math.max(1, window.devicePixelRatio || 1)), mobile: touchViewer } } });
  }, [send]);
  const resolve = (value: Resolution) => {
    const r = RESOLUTIONS.find((x) => x.value === value);
    setResolution(value);
    fixed.current = r && "width" in r ? { width: r.width, height: r.height, scale: r.scale } : null;
    fixedName.current = r?.label ?? "";
    setHeld(r && "width" in r ? { name: r.label, width: r.width, height: r.height } : null);
    resize();
  };

  const connect = React.useCallback(() => {
    const c = canvas.current;
    if (!c || !(decodes || sources || rtcs) || viewing.current) return;
    const s = live.current.stream;
    const v = new Viewing(streamWsUrl(s.session, s.id), c, player.current, sourced.current, {
      // Its size first, before anything done in it: the page lays out at this frame's.
      open: () => {
        resize();
        // Still, its socket's pictures having come (over WebRTC alone, it's live once one shows).
        setTimeout(() => setStatus((st) => (st === "connecting" && !rtcOnly ? "still" : st)), 1500);
      },
      status: (st, w) => {
        setStatus(st);
        if (w !== undefined) setWhy(w);
        if ((st === "ended" || st === "unsupported") && viewing.current === v) viewing.current = null;
      },
      fps: setFps,
      path: setPath,
      event: (e) => {
        const opened = e.opened as { platform?: string; engine?: string; device?: { name: string; width: number; height: number } | null } | undefined;
        if (opened) {
          setMacPage(opened.platform === "macos");
          setEngine(opened.engine ?? "chromium");
          const f = fixed.current;
          setHeld(opened.device ? { name: opened.device.name, width: opened.device.width, height: opened.device.height } : f ? { name: fixedName.current, width: f.width, height: f.height } : null);
        }
        const nav = e.navigated as { url?: string } | undefined;
        if (nav?.url) setAddress(nav.url === "about:blank" ? "" : nav.url);
        // Its tabs, unless these are older than the last (said first, come later).
        const t = e.tabs as { list?: PageTab[]; shown?: string; seq?: number } | undefined;
        if (t && Array.isArray(t.list) && (t.seq ?? 0) >= tabsSeq.current) {
          tabsSeq.current = t.seq ?? 0;
          setTabs({ list: t.list, shown: t.shown ?? "" });
        }
        if (typeof e.hidden === "boolean") setHidden(e.hidden);
        const loaded = e.loaded as { title?: string } | undefined;
        if (loaded?.title) setTitle(loaded.title);
        const closed = e.closed as { why?: string } | undefined;
        if (closed) {
          setStatus("ended");
          setWhy(closed.why ?? "");
        }
        if (e.error) {
          setStatus("ended");
          setWhy(String(e.error));
        }
        const focus = e.focus as PageField | undefined;
        if (focus) {
          setField(focus.editable ? focus : null);
          const m = mirror.current;
          if (m && focus.editable) {
            // The viewer's field is made like the page's (as it is, unless it's being typed in).
            const typingIn = document.activeElement === m;
            if (!typingIn || !like(m, focus)) shape(m, focus, setMirrorType);
            // Just tapped into it: the keyboard comes up (where the tap's gesture still lets it).
            if (!typingIn && touchViewer && performance.now() - tapped.current < 1500) m.focus({ preventScroll: true });
          } else if (m && document.activeElement === m) m.blur();
        }
        if (Array.isArray(e.fields)) places.current = e.fields as FieldPlace[];
        if (typeof e.selected === "boolean") setSelected(e.selected);
        const rec = e.recording as { on?: boolean; at?: number } | undefined;
        if (rec) setRecording(rec.on ? (rec.at ?? Date.now()) : null);
        const done = e.recorded as Recording | undefined;
        if (done?.id) setRecorded((l) => (l.some((r) => r.id === done.id) ? l : [...l, { ...done, stream: live.current.stream.id }]));
        const copied = e.copied as { text?: string } | undefined;
        if (copied && copying.current) {
          copying.current(copied.text ?? "");
          copying.current = null;
        }
        const agent = e.agent as { did?: Record<string, unknown>[] } | undefined;
        if (agent?.did?.length) {
          setAgentDid(agentWords(agent.did));
          const points = agent.did.flatMap((d) => {
            const p = (d.click ?? d.tap) as number[] | undefined;
            return Array.isArray(p) && p.length === 2 ? [{ n: Math.random(), x: Number(p[0]), y: Number(p[1]) }] : [];
          });
          if (points.length) setMarks(points);
          clearTimeout(quiet.current);
          quiet.current = setTimeout(() => {
            setAgentDid("");
            setMarks([]);
          }, 3000);
        }
      },
    });
    viewing.current = v;
    v.sound(live.current.sound);
  }, [resize]);

  const disconnect = React.useCallback(() => {
    viewing.current?.close();
    viewing.current = null;
  }, []);

  // The frame: its size is the page's window; in view it's live, out of view let go.
  const box = React.useCallback(
    (el: HTMLDivElement | null) => {
      boxEl.current = el;
      if (!el) return;
      const root = el.closest<HTMLElement>(".hx-timeline");
      let pending: ReturnType<typeof setTimeout> | undefined;
      const ro = new ResizeObserver((entries) => {
        for (const e of entries) {
          if (e.target === root) {
            // As tall as the conversation shows, less its own controls: all of it in reach.
            el.style.setProperty("--lv-h", `${Math.round(e.contentRect.height) - 96}px`);
            continue;
          }
          size.current = { width: Math.round(e.contentRect.width), height: Math.round(e.contentRect.height) };
          clearTimeout(pending);
          pending = setTimeout(resize, 150);
        }
      });
      ro.observe(el);
      if (root) ro.observe(root);
      const io = new IntersectionObserver(
        ([e]) => {
          if (e?.isIntersecting) connect();
          else disconnect();
        },
        { root, rootMargin: "50% 0px" },
      );
      io.observe(el);
      return () => {
        ro.disconnect();
        io.disconnect();
        clearTimeout(pending);
        disconnect();
      };
    },
    [connect, disconnect, resize],
  );

  // Where in the page: the frame's own point, or (held to a device, drawn whole in it) the page's.
  const at = (e: { clientX: number; clientY: number; currentTarget: EventTarget | null }) => {
    const c = e.currentTarget as HTMLCanvasElement;
    const r = c.getBoundingClientRect();
    const p = { x: e.clientX - r.left, y: e.clientY - r.top };
    const h = live.current.held;
    return h ? pagePoint(p, r, { width: c.width, height: c.height }, h) : { x: Math.round(p.x), y: Math.round(p.y) };
  };
  const mods = (e: { altKey: boolean; ctrlKey: boolean; metaKey: boolean; shiftKey: boolean; key?: string }) => modifiers(e, macViewer, live.current.macPage);
  // The wheel (a mouse's, a trackpad's, a pinch as a ctrl-wheel) is the page's, not the
  // conversation's around it: React's wheel listener is passive and can't keep it, so the frame
  // has one of its own. What comes within a frame goes as one, its deltas summed (in pixels: a
  // line is 40, a page the frame's height).
  const wheeled = React.useRef<{ x: number; y: number; dx: number; dy: number; mods: number } | null>(null);
  const canvasEl = React.useCallback(
    (c: HTMLCanvasElement | null) => {
      canvas.current = c;
      if (!c) return;
      const on = (e: WheelEvent) => {
        e.preventDefault();
        const k = e.deltaMode === 1 ? 40 : e.deltaMode === 2 ? c.clientHeight || 800 : 1;
        const p = at({ clientX: e.clientX, clientY: e.clientY, currentTarget: c });
        const w = wheeled.current;
        if (w) {
          Object.assign(w, p, { dx: w.dx + e.deltaX * k, dy: w.dy + e.deltaY * k, mods: mods(e) });
          return;
        }
        wheeled.current = { ...p, dx: e.deltaX * k, dy: e.deltaY * k, mods: mods(e) };
        requestAnimationFrame(() => {
          const w = wheeled.current;
          wheeled.current = null;
          if (w) input([{ t: "w", ...w }]);
        });
      };
      c.addEventListener("wheel", on, { passive: false });
      return () => c.removeEventListener("wheel", on);
    },
    [input],
  );
  const pointer = (k: "down" | "move" | "up" | "cancel") => (e: React.PointerEvent<HTMLCanvasElement>) => {
    const p = { t: "p", k, ...at(e), button: e.button, buttons: e.buttons, pt: e.pointerType, id: e.pointerId, mods: mods(e), clicks: k === "move" ? 0 : Math.max(1, e.detail || 1) };
    if (k === "down") {
      e.currentTarget.setPointerCapture(e.pointerId);
      e.currentTarget.focus({ preventScroll: true });
    }
    if (k === "move") {
      // Moves at most once a frame: the last one.
      const first = !moved.current;
      moved.current = p;
      if (first)
        requestAnimationFrame(() => {
          if (moved.current) input([moved.current]);
          moved.current = null;
        });
      return;
    }
    if (moved.current) {
      input([moved.current, p]);
      moved.current = null;
    } else input([p]);
    if (e.pointerType === "touch") e.preventDefault();
    if (k === "up" && e.pointerType !== "mouse") {
      tapped.current = performance.now();
      // A tap on one of the page's fields: the keyboard comes up now, in the tap's own gesture
      // (a phone only lets it then), made for that field.
      const f = fieldAt(places.current, p.x, p.y);
      const m = mirror.current;
      if (f && m) {
        shape(m, f, setMirrorType);
        m.focus({ preventScroll: true });
      }
    }
  };
  // A key by name, down and up.
  const press = (name: string, text = "") =>
    input([
      { t: "k", k: "down", key: name, code: name, text },
      { t: "k", k: "up", key: name, code: name },
    ]);
  // What's selected in the page, to the viewer's clipboard: asked of the page now, written as it
  // answers (copyLater). Nothing came: nothing's written (the clipboard keeps what it had).
  const copyOut = () => {
    const text = new Promise<string>((resolve) => {
      copying.current = resolve;
      setTimeout(() => resolve(""), 3000);
    });
    send({ control: { copy: true } });
    void copyLater(text);
  };
  const key = (k: "down" | "up") => (e: React.KeyboardEvent) => {
    // A paste comes as its text (the page's own clipboard isn't the viewer's).
    if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "v") return;
    e.preventDefault();
    // A copy (or a cut) of what's selected comes to the viewer's clipboard; the page has the key too.
    if (k === "down" && (e.metaKey || e.ctrlKey) && ["c", "x"].includes(e.key.toLowerCase()) && selected) copyOut();
    const text = k === "down" && e.key.length === 1 && !e.ctrlKey && !e.metaKey ? e.key : "";
    input([{ t: "k", k, key: e.key, code: e.code, text, mods: mods(e), rep: e.repeat, loc: e.location }]);
  };

  // The viewer's own field: what's typed in it (a key, a word from a phone's keyboard, a password
  // its password manager filled, a paste) goes to the page's, and it's emptied again.
  const typed = (e: React.FormEvent<HTMLInputElement>) => {
    const ev = e.nativeEvent as InputEvent;
    // A composition goes as it's made, and whole as it ends.
    if (ev.isComposing || ev.inputType === "insertCompositionText") return;
    const t = e.currentTarget;
    const text = t.value.replaceAll(KEEP, "");
    if (ev.inputType === "deleteContentBackward" || (t.type !== "password" && !t.value.includes(KEEP) && !text)) press("Backspace");
    else if (ev.inputType === "insertLineBreak" || ev.inputType === "insertParagraph") press("Enter", "\r");
    else if (text) input([{ t: "x", text }]);
    t.value = t.type === "password" ? "" : KEEP;
  };
  const typedKey = (e: React.KeyboardEvent<HTMLInputElement>) => {
    const t = e.currentTarget;
    // Keys that type nothing go to the page's field as keys: moving in it, its Enter, Tab to the next.
    if (["Enter", "Tab", "Escape", "ArrowLeft", "ArrowRight", "ArrowUp", "ArrowDown", "Home", "End", "Delete"].includes(e.key) || (e.key === "Backspace" && !t.value)) {
      e.preventDefault();
      press(e.key, e.key === "Enter" ? "\r" : "");
      if (e.key === "Escape") t.blur();
    }
  };
  // While it has the focus and a phone's keyboard takes part of the screen, the page's window is
  // what's left above it (the page then keeps its field in sight).
  const fit = React.useCallback(() => {
    const el = boxEl.current;
    const vv = window.visualViewport;
    if (!el || !vv) return;
    if (document.activeElement === mirror.current && vv.height < window.innerHeight * 0.85)
      el.style.setProperty("--lv-kb-h", `${Math.max(160, Math.round(vv.offsetTop + vv.height - el.getBoundingClientRect().top - 8))}px`);
    else el.style.removeProperty("--lv-kb-h");
  }, []);

  const go = (typed: string) => {
    const u = typedUrl(typed);
    if (!u) return;
    send({ control: { go: u } });
    setAddress(u);
    setEditing(null);
  };
  // A blank tab, its address to type in.
  const newTab = () => {
    send({ control: { tab: { new: "" } } });
    setEditing("");
    addressEl.current?.focus();
  };
  // Start it again says it's on its way (W21-R15); not reaching the server says so where the page was.
  const [startAgain, startingAgain] = useAction(
    async () => {
      const r = await fetch(apiPath(`/api/harness/sessions/${encodeURIComponent(stream.session)}/streams`), {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({
          url: address || stream.url,
          width: size.current.width || 390,
          height: size.current.height || 600,
          profile: stream.profile,
          engine: stream.engine,
          device: stream.device,
        }),
      });
      if (!r.ok) {
        setWhy((await r.text()) || "It couldn't start again.");
        return;
      }
      const v = (await r.json()) as { id: string };
      disconnect();
      setStream({ ...stream, id: v.id });
      live.current.stream = { ...stream, id: v.id };
      setStatus("connecting");
      setWhy("");
      connect();
    },
    (e) => setWhy(`It couldn't start again: ${errorMessage(e)}`),
  );

  // The viewer's own field shows while it's typed in, or (on a phone; anywhere, for what a password
  // manager fills) while the page's field has the focus.
  const shown = typing || (field !== null && (touchViewer || secret(field)));
  // Its engine and device, when they're not Chromium as this screen is.
  const what = [engine !== "chromium" ? engine : "", held?.name ?? ""].filter(Boolean).join(" · ");
  const seenThere = !hidden || status === "ended" || status === "unsupported";
  const word =
    (what ? `${what} · ` : "") +
    (!seenThere
      ? "its Mac is locked or asleep: its pictures come slowly"
      : status === "live" && fps > 0
        ? `live · ${fps} fps`
        : status === "live" || status === "still"
          ? "live · still"
          : status === "connecting"
            ? "connecting"
            : status === "unsupported"
              ? "this browser can't show it"
              : "ended");
  return (
    <div className="pg lv" data-ev={ev} data-ev-live={stream.id} data-status={status} data-path={path}>
      <div className="pg-head">
        <PrismLabel live={status === "live"} className="pg-title">
          {title}
        </PrismLabel>
        <span className="pg-said" role="status">
          {recording !== null ? <Since at={recording} /> : agentDid || word}
        </span>
        <span className="pg-actions">
          {/* Its resolution (a device it's held to has its own). */}
          {!stream.device && (
            <SelectField
              label="Resolution"
              hideLabel
              className="lv-res"
              value={resolution}
              onChange={(v) => resolve(v as Resolution)}
              options={RESOLUTIONS.map((r) => ({ value: r.value, label: r.label }))}
            />
          )}
          {/* Its sound comes over WebRTC, or over its socket where WebCodecs' AudioDecoder plays it. */}
          {(plays || path === "webrtc") && (
            <button
              type="button"
              className="pg-action"
              aria-pressed={sound}
              onClick={() => {
                const on = !sound;
                setSound(on);
                viewing.current?.sound(on);
              }}
            >
              {sound ? <Volume2 size={12} aria-hidden="true" /> : <VolumeX size={12} aria-hidden="true" />}
              Sound
            </button>
          )}
          <button type="button" className="pg-action" aria-pressed={recording !== null} onClick={() => send({ control: { record: recording === null } })}>
            {recording === null ? <Circle size={12} aria-hidden="true" /> : <Square size={12} aria-hidden="true" />}
            {recording === null ? "Record" : "Stop"}
          </button>
          {selected && (
            <button type="button" className="pg-action" onClick={copyOut}>
              <Copy size={12} aria-hidden="true" />
              Copy
            </button>
          )}
          <button
            type="button"
            className="pg-action"
            onClick={() => {
              const m = mirror.current;
              if (!m) return;
              shape(m, field ?? { type: "text" }, setMirrorType);
              m.focus({ preventScroll: true });
            }}
          >
            <Keyboard size={12} aria-hidden="true" />
            Type
          </button>
          {onClose && (
            <button type="button" className="pg-action" onClick={onClose}>
              <X size={12} aria-hidden="true" />
              Close
            </button>
          )}
        </span>
      </div>
      {/* Its tabs, as a browser's (a link to a new tab, a sign-in's popup, one of yours). */}
      {tabs && tabs.list.length > 1 && (
        <div className="lv-tabs">
          <SelectField
            label="Tab"
            hideLabel
            className="lv-tab"
            value={tabs.shown}
            onChange={(id) => send({ control: { tab: { show: id } } })}
            options={tabs.list.map((t, i) => ({ value: t.id, label: `${i + 1}. ${tabWord(t)}` }))}
          />
          <button type="button" className="pg-action" onClick={() => send({ control: { tab: { close: tabs.shown } } })}>
            <X size={12} aria-hidden="true" />
            Close tab
          </button>
        </div>
      )}
      <div className="lv-bar">
        <button type="button" className="pg-action" aria-label="Back" title="Back" onClick={() => send({ control: { back: true } })}>
          <ArrowLeft size={12} aria-hidden="true" />
        </button>
        <button type="button" className="pg-action" aria-label="Forward" title="Forward" onClick={() => send({ control: { forward: true } })}>
          <ArrowRight size={12} aria-hidden="true" />
        </button>
        <button type="button" className="pg-action" aria-label="Reload" title="Reload" onClick={() => send({ control: { reload: true } })}>
          <RotateCw size={12} aria-hidden="true" />
        </button>
        {tabs && (
          <button type="button" className="pg-action" aria-label="New tab" title="New tab" onClick={newTab}>
            <Plus size={12} aria-hidden="true" />
          </button>
        )}
        {/* While a field of the page's takes text, the viewer's own for it (`shape`) is here; the
            page's address otherwise. It's always there, so a tap can give it the focus at once. */}
        {shown && <span className="lv-typing-what">{fieldWord(field)}</span>}
        <input
          ref={mirrorRef}
          type={mirrorType}
          className={`hx-input lv-mirror${shown ? "" : " lv-mirror-off"}`}
          aria-label={`Type into the page's ${fieldWord(field).toLowerCase()} field`}
          spellCheck={false}
          autoCapitalize="off"
          autoCorrect="off"
          tabIndex={shown ? 0 : -1}
          onInput={typed}
          onKeyDown={typedKey}
          onCompositionUpdate={(e) => input([{ t: "i", text: e.data, start: e.data.length, end: e.data.length }])}
          onCompositionEnd={(e) => {
            input([{ t: "x", text: e.data }]);
            const t = e.currentTarget;
            setTimeout(() => (t.value = t.type === "password" ? "" : KEEP), 0);
          }}
          onFocus={() => {
            setTyping(true);
            window.visualViewport?.addEventListener("resize", fit);
            fit();
          }}
          onBlur={() => {
            setTyping(false);
            window.visualViewport?.removeEventListener("resize", fit);
            boxEl.current?.style.removeProperty("--lv-kb-h");
          }}
        />
        <input
          ref={addressEl}
          className="hx-input lv-address"
          hidden={shown}
          value={editing ?? address}
          placeholder="Search or type an address"
          spellCheck={false}
          autoCapitalize="off"
          autoCorrect="off"
          inputMode="url"
          enterKeyHint="go"
          aria-label="Address"
          onChange={(e) => setEditing(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter" && editing) go(editing);
            if (e.key === "Escape") setEditing(null);
          }}
          onBlur={() => setEditing(null)}
        />
      </div>
      <div className="pg-box lv-box" ref={box}>
        {/* The socket's pictures through Media Source (no WebCodecs here), and WebRTC's over them
            once it plays: under the canvas, which takes what's done in the page and is clear then. */}
        <video ref={sourced} className="lv-video lv-source" muted playsInline autoPlay aria-hidden="true" tabIndex={-1} />
        <video ref={player} className="lv-video lv-rtc" muted playsInline autoPlay aria-hidden="true" tabIndex={-1} />
        <canvas
          ref={canvasEl}
          className="lv-canvas"
          tabIndex={0}
          aria-label={`${title}, live`}
          onPointerDown={pointer("down")}
          onPointerMove={pointer("move")}
          onPointerUp={pointer("up")}
          onPointerCancel={pointer("cancel")}
          onKeyDown={key("down")}
          onKeyUp={key("up")}
          onPaste={(e) => {
            const text = e.clipboardData.getData("text");
            if (text) input([{ t: "x", text }]);
            e.preventDefault();
          }}
          onContextMenu={(e) => e.preventDefault()}
        />
        {marks.map((m) => (
          <span key={m.n} className="lv-mark" style={{ left: m.x, top: m.y }} aria-hidden="true" />
        ))}
        {(status === "ended" || status === "unsupported") && (
          <div className="lv-over">
            <p>{status === "unsupported" ? why || cantShow() : why || "This live page ended."}</p>
            {status === "ended" && (
              <button type="button" className="pg-action" {...sendingProps(startingAgain)} onClick={startAgain}>
                Start it again
              </button>
            )}
            {status === "unsupported" && rtcOnly && (
              <button
                type="button"
                className="pg-action"
                onClick={() => {
                  setStatus("connecting");
                  setWhy("");
                  connect();
                }}
              >
                Try again
              </button>
            )}
          </div>
        )}
      </div>
      <React.Suspense fallback={null}>
        <Recordings session={stream.session} stream={stream.id} more={recorded} />
      </React.Suspense>
    </div>
  );
}

/** How long it's been recording, said each second ("recording · 0:12"). */
function Since({ at }: { at: number }) {
  const tick = React.useCallback(
    (el: HTMLSpanElement | null) => {
      if (!el) return;
      const say = () => (el.textContent = `recording · ${duration(Math.max(0, Date.now() - at))}`);
      say();
      const t = setInterval(say, 1000);
      return () => clearInterval(t);
    },
    [at],
  );
  return <span ref={tick} className="lv-recording" />;
}

/** The recordings of a stream: each its length and size, to watch here, and its test and log to keep. */
function Recordings({ session, stream, more }: { session: string; stream: string; more: Recording[] }) {
  const listed = useSuspenseResource(`harness/recordings/${session}`, () => harnessApi.recordings(session).catch((): Recording[] => []), { pollMs: 60_000 });
  const [watching, setWatching] = React.useState<string | null>(null);
  const all = [...listed.data.filter((r) => r.stream === stream), ...more.filter((m) => !listed.data.some((r) => r.id === m.id))];
  if (!all.length) return null;
  return (
    <ul className="lv-recs" aria-label="Recordings">
      {all.map((r) => (
        <li key={r.id}>
          <div className="lv-rec">
            <span className="lv-rec-what">
              Recorded {duration(r.seconds * 1000)} · {formatBytes(r.bytes)}
            </span>
            <button type="button" className="pg-action" aria-pressed={watching === r.id} onClick={() => setWatching(watching === r.id ? null : r.id)}>
              {watching === r.id ? "Hide" : "Watch"}
            </button>
            <a className="pg-action" href={recordingUrl(session, r.id, "test")} download>
              Test
            </a>
            <a className="pg-action" href={recordingUrl(session, r.id, "inputs")} download>
              Log
            </a>
          </div>
          {watching === r.id && <video className="lv-rec-video" src={recordingUrl(session, r.id, "video")} controls playsInline preload="metadata" />}
        </li>
      ))}
    </ul>
  );
}

/** An agent's `show_live` call: the live page, or (while it's being opened) where it'll be. */
export function LiveView({ call }: { call: ToolCall & { id: string } }) {
  const s = liveOf(call);
  if (s) return <Live stream={s} ev={call.id} />;
  const running = call.status === "running" || call.status === "pending";
  return (
    <div className="pg pg-coming" data-ev={call.id}>
      <div className="pg-head">
        <Beam status={running ? "running" : "error"} className="pg-beam" />
        <PrismLabel live={running} className="pg-title">
          {shownTitle(call, "A live page")}
        </PrismLabel>
        <span className="pg-said">{running ? "Opening it on the agent's machine" : ""}</span>
      </div>
    </div>
  );
}
