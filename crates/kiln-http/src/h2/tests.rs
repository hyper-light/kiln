//! HTTP/2 over real sockets on the runtime: kiln-http's client against its server, and the server
//! against frames written by hand, for what a peer gets wrong.

use std::net::SocketAddr;
use std::time::Duration;

use bytes::Bytes;
use futures::{AsyncReadExt as _, AsyncWriteExt as _};
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt as _, Full, StreamBody};
use hyper_rt::tcp::{TcpListener, TcpStream};

use super::frame;
use crate::testing::{block_on, spawn};
use crate::{Incoming, TcpIo, service_fn};

type Boxed = http_body_util::combinators::UnsyncBoxBody<Bytes, std::io::Error>;

static DROPPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Marks its handler's end.
struct Guard;

impl Drop for Guard {
    fn drop(&mut self) {
        DROPPED.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

fn full(s: impl Into<Bytes>) -> Boxed {
    Full::new(s.into()).map_err(|never| match never {}).boxed_unsync()
}

async fn handle(req: Request<Incoming>) -> Response<Boxed> {
    let path = req.uri().path().to_owned();
    match path.as_str() {
        "/echo" => match req.into_body().collect().await {
            Ok(c) => {
                let (body, trailers) = (c.trailers().cloned(), c.to_bytes());
                let mut r = Response::new(full(trailers));
                if let Some(t) = body.and_then(|t| t.get("x-sum").cloned()) {
                    r.headers_mut().insert("x-sum-was", t);
                }
                r
            }
            Err(e) => Response::builder().status(StatusCode::BAD_REQUEST).body(full(e.to_string())).unwrap_or_default(),
        },
        "/stream" => {
            let (tx, rx) = futures::channel::mpsc::unbounded::<Result<http_body::Frame<Bytes>, std::io::Error>>();
            spawn(async move {
                for i in 0..3 {
                    let _ = tx.unbounded_send(Ok(http_body::Frame::data(Bytes::from(format!("part{i};")))));
                    let _ = hyper_rt::futures::sleep(5_000_000).await;
                }
            });
            Response::new(StreamBody::new(rx).boxed_unsync())
        }
        "/big" => Response::new(full(vec![b'z'; 3 << 20])),
        "/slow" => {
            let _ = hyper_rt::futures::sleep(30_000_000_000).await;
            Response::new(full("late"))
        }
        "/guarded" => {
            let _guard = Guard;
            let _ = hyper_rt::futures::sleep(30_000_000_000).await;
            Response::new(full("late"))
        }
        _ => Response::builder()
            .header("x-version", format!("{:?}", req.version()))
            .body(full(format!("{} {path} {}", req.method(), req.uri().authority().map_or("-", |a| a.as_str()))))
            .unwrap_or_default(),
    }
}

fn serve(builder: crate::server::http2::Builder) -> Result<SocketAddr, String> {
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)), 64).map_err(|e| e.to_string())?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    spawn(async move {
        while let Ok(stream) = listener.accept().await {
            spawn(async move {
                let _ = builder.serve(TcpIo::new(stream), service_fn(handle)).await;
            });
        }
    });
    Ok(addr)
}

async fn client(addr: SocketAddr) -> Result<crate::client::http2::SendRequest<Boxed>, String> {
    let tcp = TcpStream::connect(addr).await.map_err(|e| e.to_string())?;
    let (send, conn) = crate::client::http2::handshake::<_, Boxed>(TcpIo::new(tcp)).await.map_err(|e| e.to_string())?;
    spawn(async move {
        let _ = conn.await;
    });
    Ok(send)
}

fn get(path: &str) -> Result<Request<Boxed>, String> {
    Request::get(format!("http://kiln.test{path}")).body(full("")).map_err(|e| e.to_string())
}

#[test]
fn requests_and_responses_go_both_ways_many_at_once() -> Result<(), String> {
    block_on(async {
        let addr = serve(crate::server::http2::Builder::new())?;
        let mut send = client(addr).await?;
        let r = send.send_request(get("/hello")?).await.map_err(|e| e.to_string())?;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(r.headers().get("x-version").map(|v| v.as_bytes()), Some(&b"HTTP/2.0"[..]));
        assert!(r.headers().contains_key("date"));
        let body = r.into_body().collect().await.map_err(|e| e.to_string())?.to_bytes();
        assert_eq!(body, "GET /hello kiln.test");
        // Fifty at once on the one connection.
        let many = futures::future::join_all((0..50).map(|i| {
            let mut s = send.clone();
            async move {
                let r = s.send_request(get(&format!("/n{i}"))?).await.map_err(|e| e.to_string())?;
                let b = r.into_body().collect().await.map_err(|e| e.to_string())?.to_bytes();
                Ok::<_, String>((i, b))
            }
        }))
        .await;
        for m in many {
            let (i, b) = m?;
            assert_eq!(b, format!("GET /n{i} kiln.test"));
        }
        Ok(())
    })?
}

#[test]
fn bodies_larger_than_every_window_arrive_whole_both_ways() -> Result<(), String> {
    block_on(async {
        let addr = serve(crate::server::http2::Builder::new())?;
        let mut send = client(addr).await?;
        let up = Bytes::from((0..(5u32 << 20)).map(|i| (i % 253) as u8).collect::<Vec<u8>>());
        let req = Request::post("http://kiln.test/echo").body(full(up.clone())).map_err(|e| e.to_string())?;
        let back = send.send_request(req).await.map_err(|e| e.to_string())?.into_body().collect().await.map_err(|e| e.to_string())?.to_bytes();
        assert!(back == up, "echoed {} of {} bytes", back.len(), up.len());
        let big = send.send_request(get("/big")?).await.map_err(|e| e.to_string())?.into_body().collect().await.map_err(|e| e.to_string())?.to_bytes();
        assert_eq!(big.len(), 3 << 20);
        // A streamed request with trailers, and a streamed response.
        let mut trailers = http::HeaderMap::new();
        trailers.insert("x-sum", http::HeaderValue::from_static("42"));
        let frames = futures::stream::iter(vec![
            Ok::<_, std::io::Error>(http_body::Frame::data(Bytes::from_static(b"ab"))),
            Ok(http_body::Frame::data(Bytes::from_static(b"cd"))),
            Ok(http_body::Frame::trailers(trailers)),
        ]);
        let req = Request::post("http://kiln.test/echo").body(StreamBody::new(frames).boxed_unsync()).map_err(|e| e.to_string())?;
        let r = send.send_request(req).await.map_err(|e| e.to_string())?;
        assert_eq!(r.headers().get("x-sum-was").map(|v| v.as_bytes()), Some(&b"42"[..]));
        assert_eq!(r.into_body().collect().await.map_err(|e| e.to_string())?.to_bytes(), "abcd");
        let s = send.send_request(get("/stream")?).await.map_err(|e| e.to_string())?.into_body().collect().await.map_err(|e| e.to_string())?.to_bytes();
        assert_eq!(s, "part0;part1;part2;");
        let head = Request::head("http://kiln.test/x").body(full("")).map_err(|e| e.to_string())?;
        let r = send.send_request(head).await.map_err(|e| e.to_string())?;
        assert!(r.into_body().collect().await.map_err(|e| e.to_string())?.to_bytes().is_empty());
        Ok(())
    })?
}

// ------------------------------------------------------------------------------------------ by hand

/// A raw HTTP/2 conversation: the preface and settings sent, then frames each way.
struct Raw {
    io: TcpIo,
    read: Vec<u8>,
}

impl Raw {
    async fn open(addr: SocketAddr, preface: bool) -> Result<Raw, String> {
        let io = TcpIo::new(TcpStream::connect(addr).await.map_err(|e| e.to_string())?);
        let mut raw = Raw { io, read: Vec::new() };
        if preface {
            let mut out = frame::PREFACE.to_vec();
            frame::put_settings(&mut out, &[]);
            raw.send(&out).await?;
        }
        Ok(raw)
    }

    async fn send(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.io.write_all(bytes).await.map_err(|e| e.to_string())
    }

    /// The next frame from the server (head and payload); `None` once it closed.
    async fn next(&mut self) -> Result<Option<(frame::Head, Vec<u8>)>, String> {
        loop {
            if let Some(h) = frame::head(&self.read)
                && self.read.len() >= 9 + h.len
            {
                let payload = self.read.get(9..9 + h.len).unwrap_or_default().to_vec();
                self.read.drain(..9 + h.len);
                return Ok(Some((h, payload)));
            }
            let mut buf = [0u8; 16 << 10];
            let n = match hyper_rt::futures::within(5_000_000_000, self.io.read(&mut buf)).await {
                Ok(Some(r)) => r.map_err(|e| e.to_string())?,
                _ => return Err("the server said nothing for five seconds".into()),
            };
            if n == 0 {
                return Ok(None);
            }
            self.read.extend_from_slice(buf.get(..n).unwrap_or_default());
        }
    }

    /// Frames until one of `kind` arrives (or the connection ends): that one.
    async fn until(&mut self, kind: u8) -> Result<Option<(frame::Head, Vec<u8>)>, String> {
        while let Some((h, p)) = self.next().await? {
            if h.kind == kind {
                return Ok(Some((h, p)));
            }
        }
        Ok(None)
    }

    /// The GOAWAY's error code, once it comes.
    async fn goaway(&mut self) -> Result<Option<u32>, String> {
        Ok(self.until(frame::GOAWAY).await?.and_then(|(_, p)| frame::u32_at(&p, 4)))
    }
}

/// A GET's header block for `path` (HPACK with no table use).
fn block(path: &str, extra: &[(&str, &str)]) -> Vec<u8> {
    let mut b = vec![0x82, 0x86];
    b.push(0x04);
    b.push(path.len() as u8);
    b.extend_from_slice(path.as_bytes());
    b.extend_from_slice(&[0x01, 9]);
    b.extend_from_slice(b"kiln.test");
    for (n, v) in extra {
        b.push(0x00);
        b.push(n.len() as u8);
        b.extend_from_slice(n.as_bytes());
        b.push(v.len() as u8);
        b.extend_from_slice(v.as_bytes());
    }
    b
}

fn headers(out: &mut Vec<u8>, stream: u32, flags: u8, block: &[u8]) {
    frame::put_head(out, block.len(), frame::HEADERS, flags, stream);
    out.extend_from_slice(block);
}

#[test]
fn a_bad_start_is_refused() -> Result<(), String> {
    block_on(async {
        let addr = serve(crate::server::http2::Builder::new())?;
        // Not the preface: the connection just ends.
        let mut raw = Raw::open(addr, false).await?;
        raw.send(b"PRI * HTTP/2.0\r\n\r\nXX\r\n\r\n").await?;
        while raw.next().await?.is_some() {}
        // The preface, then something other than SETTINGS.
        let mut raw = Raw::open(addr, false).await?;
        let mut out = frame::PREFACE.to_vec();
        frame::put_ping(&mut out, false, [0; 8]);
        raw.send(&out).await?;
        assert_eq!(raw.goaway().await?, Some(frame::PROTOCOL_ERROR));
        Ok(())
    })?
}

#[test]
fn pings_and_settings_are_answered() -> Result<(), String> {
    block_on(async {
        let addr = serve(crate::server::http2::Builder::new())?;
        let mut raw = Raw::open(addr, true).await?;
        let (h, _) = raw.until(frame::SETTINGS).await?.ok_or("no settings")?;
        assert_eq!(h.flags & frame::ACK, 0);
        let mut out = Vec::new();
        frame::put_ping(&mut out, false, *b"12345678");
        raw.send(&out).await?;
        let (h, p) = raw.until(frame::PING).await?.ok_or("no pong")?;
        assert_eq!((h.flags & frame::ACK, p.as_slice()), (frame::ACK, &b"12345678"[..]));
        Ok(())
    })?
}

#[test]
fn framing_errors_end_the_connection() -> Result<(), String> {
    block_on(async {
        let addr = serve(crate::server::http2::Builder::new())?;
        type Case = (&'static str, fn(&mut Vec<u8>), u32);
        let cases: [Case; 5] = [
            ("a frame over 16 KiB", |o| frame::put_head(o, 20_000, frame::DATA, 0, 1), frame::FRAME_SIZE_ERROR),
            ("HEADERS on an even stream", |o| headers(o, 2, frame::END_HEADERS | frame::END_STREAM, &block("/", &[])), frame::PROTOCOL_ERROR),
            (
                "a frame between a block's pieces",
                |o| {
                    headers(o, 1, frame::END_STREAM, &block("/", &[]));
                    frame::put_ping(o, false, [0; 8]);
                },
                frame::PROTOCOL_ERROR,
            ),
            ("a connection window opened by nothing", |o| frame::put_window_update(o, 0, 0), frame::PROTOCOL_ERROR),
            ("a header block that isn't HPACK", |o| headers(o, 1, frame::END_HEADERS | frame::END_STREAM, &[0x80]), frame::COMPRESSION_ERROR),
        ];
        for (what, write, code) in cases {
            let mut raw = Raw::open(addr, true).await?;
            let mut out = Vec::new();
            write(&mut out);
            raw.send(&out).await?;
            assert_eq!(raw.goaway().await?, Some(code), "{what}");
        }
        Ok(())
    })?
}

#[test]
fn malformed_and_excess_requests_are_refused_their_stream_only() -> Result<(), String> {
    block_on(async {
        let mut b = crate::server::http2::Builder::new();
        b.max_concurrent_streams(2).max_header_list_size(1024);
        let addr = serve(b)?;
        let mut raw = Raw::open(addr, true).await?;
        let mut out = Vec::new();
        // An uppercase header name, and a connection-specific header: malformed.
        headers(&mut out, 1, frame::END_HEADERS | frame::END_STREAM, &block("/a", &[("X-Upper", "1")]));
        headers(&mut out, 3, frame::END_HEADERS | frame::END_STREAM, &block("/b", &[("connection", "close")]));
        raw.send(&out).await?;
        for want in [1, 3] {
            let (h, p) = raw.until(frame::RST_STREAM).await?.ok_or("no reset")?;
            assert_eq!((h.stream, frame::u32_at(&p, 0)), (want, Some(frame::PROTOCOL_ERROR)));
        }
        // Past the concurrency limit (two slow ones open): refused.
        let mut out = Vec::new();
        for id in [5, 7, 9] {
            headers(&mut out, id, frame::END_HEADERS | frame::END_STREAM, &block("/slow", &[]));
        }
        raw.send(&out).await?;
        let (h, p) = raw.until(frame::RST_STREAM).await?.ok_or("no refusal")?;
        assert_eq!((h.stream, frame::u32_at(&p, 0)), (9, Some(frame::REFUSED_STREAM)));
        // A header list past the limit: answered 431.
        let mut raw = Raw::open(addr, true).await?;
        let mut out = Vec::new();
        let mut big = block("/", &[]);
        big.extend_from_slice(&[0x00, 0x01, b'x']);
        super::hpack::put_int(&mut big, 0, 7, 1500);
        big.extend_from_slice("v".repeat(1500).as_bytes());
        headers(&mut out, 1, frame::END_HEADERS | frame::END_STREAM, &big);
        raw.send(&out).await?;
        let (h, p) = raw.until(frame::HEADERS).await?.ok_or("no answer")?;
        assert_eq!(h.stream, 1);
        let mut d = super::hpack::Decoder::new(4096);
        let mut fields = Vec::new();
        d.decode(&Bytes::from(p), 1 << 16, &mut fields).map_err(|_| "hpack")?;
        assert_eq!(fields.first().map(|f| f.value.clone()), Some(Bytes::from_static(b"431")));
        Ok(())
    })?
}

#[test]
fn flow_control_is_enforced_and_resets_are_bounded() -> Result<(), String> {
    block_on(async {
        let mut b = crate::server::http2::Builder::new();
        b.initial_stream_window_size(1024);
        let addr = serve(b)?;
        let mut raw = Raw::open(addr, true).await?;
        // The smaller window holds once the client has taken it (acknowledged the settings).
        raw.until(frame::SETTINGS).await?.ok_or("no settings")?;
        let mut out = Vec::new();
        frame::put_head(&mut out, 0, frame::SETTINGS, frame::ACK, 0);
        headers(&mut out, 1, frame::END_HEADERS, &block("/echo", &[]));
        frame::put_head(&mut out, 2000, frame::DATA, 0, 1);
        out.extend_from_slice(&[0u8; 2000]);
        raw.send(&out).await?;
        let (h, p) = raw.until(frame::RST_STREAM).await?.ok_or("no reset")?;
        assert_eq!((h.stream, frame::u32_at(&p, 0)), (1, Some(frame::FLOW_CONTROL_ERROR)));
        // Opening and resetting streams as fast as it can: told to calm down.
        let addr = serve(crate::server::http2::Builder::new())?;
        let mut raw = Raw::open(addr, true).await?;
        let mut out = Vec::new();
        for i in 0..600u32 {
            let id = 1 + 2 * i;
            headers(&mut out, id, frame::END_HEADERS | frame::END_STREAM, &block("/slow", &[]));
            frame::put_rst(&mut out, id, frame::CANCEL);
        }
        raw.send(&out).await?;
        assert_eq!(raw.goaway().await?, Some(frame::ENHANCE_YOUR_CALM));
        Ok(())
    })?
}

#[test]
fn a_quiet_connection_is_pinged_and_one_that_never_answers_is_closed() -> Result<(), String> {
    block_on(async {
        let mut b = crate::server::http2::Builder::new();
        b.keep_alive_interval(Some(Duration::from_millis(50))).keep_alive_timeout(Duration::from_millis(100));
        let addr = serve(b)?;
        let mut raw = Raw::open(addr, true).await?;
        let (h, _) = raw.until(frame::PING).await?.ok_or("no ping")?;
        assert_eq!(h.flags & frame::ACK, 0);
        // Never answered: the connection ends.
        while raw.next().await?.is_some() {}
        Ok(())
    })?
}

#[test]
fn a_client_that_goes_away_ends_its_requests() -> Result<(), String> {
    block_on(async {
        let addr = serve(crate::server::http2::Builder::new())?;
        let mut raw = Raw::open(addr, true).await?;
        let mut out = Vec::new();
        headers(&mut out, 1, frame::END_HEADERS | frame::END_STREAM, &block("/guarded", &[]));
        raw.send(&out).await?;
        hyper_rt::futures::sleep(20_000_000).await.map_err(|e| e.to_string())?;
        drop(raw);
        for _ in 0..200 {
            if DROPPED.load(std::sync::atomic::Ordering::SeqCst) {
                return Ok(());
            }
            hyper_rt::futures::sleep(5_000_000).await.map_err(|e| e.to_string())?;
        }
        Err("the handler outlived its client".into())
    })?
}

/// Deterministic in-memory transport for exercising `HIGH_WATER` backpressure without wall-clock sleeps.
#[derive(Clone)]
struct ControlledIo {
    state: std::rc::Rc<std::cell::RefCell<ControlledState>>,
}

struct ControlledState {
    read_buf: std::collections::VecDeque<u8>,
    written: Vec<u8>,
    write_budget: usize,
}

impl ControlledIo {
    fn new(initial_read: &[u8]) -> Self {
        Self {
            state: std::rc::Rc::new(std::cell::RefCell::new(ControlledState {
                read_buf: initial_read.iter().copied().collect(),
                written: Vec::new(),
                write_budget: 0,
            })),
        }
    }

    fn set_write_budget(&self, budget: usize) {
        self.state.borrow_mut().write_budget = budget;
    }

    fn skip_preface(&self) -> bool {
        let mut s = self.state.borrow_mut();
        if s.written.starts_with(frame::PREFACE) {
            s.written.drain(..frame::PREFACE.len());
            true
        } else {
            false
        }
    }

    fn take_frames(&self) -> Vec<(frame::Head, Vec<u8>)> {
        let mut s = self.state.borrow_mut();
        let mut out = Vec::new();
        while let Some(h) = frame::head(&s.written) {
            if s.written.len() < 9 + h.len {
                break;
            }
            let payload = s.written.get(9..9 + h.len).unwrap_or_default().to_vec();
            s.written.drain(..9 + h.len);
            out.push((h, payload));
        }
        out
    }
}

impl futures_io::AsyncRead for ControlledIo {
    fn poll_read(self: std::pin::Pin<&mut Self>, _cx: &mut std::task::Context<'_>, buf: &mut [u8]) -> std::task::Poll<std::io::Result<usize>> {
        let mut s = self.state.borrow_mut();
        if s.read_buf.is_empty() {
            return std::task::Poll::Pending;
        }
        let n = buf.len().min(s.read_buf.len());
        for slot in buf.iter_mut().take(n) {
            if let Some(b) = s.read_buf.pop_front() {
                *slot = b;
            }
        }
        std::task::Poll::Ready(Ok(n))
    }
}

impl futures_io::AsyncWrite for ControlledIo {
    fn poll_write(self: std::pin::Pin<&mut Self>, _cx: &mut std::task::Context<'_>, buf: &[u8]) -> std::task::Poll<std::io::Result<usize>> {
        let mut s = self.state.borrow_mut();
        if s.write_budget == 0 {
            return std::task::Poll::Pending;
        }
        let n = buf.len().min(s.write_budget);
        s.written.extend_from_slice(buf.get(..n).unwrap_or_default());
        s.write_budget -= n;
        std::task::Poll::Ready(Ok(n))
    }

    fn poll_flush(self: std::pin::Pin<&mut Self>, _cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_close(self: std::pin::Pin<&mut Self>, _cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

/// Regression: draining `wbuf` from `>= HIGH_WATER` (full or partial below `HIGH_WATER`) must
/// immediately resume pumping paused response bodies and reading remaining `rbuf` frames instead
/// of returning `Poll::Pending` until keep-alive fires.
#[test]
fn high_water_drain_resumes_paused_bodies_and_queued_frames_immediately() -> Result<(), String> {
    use std::future::Future as _;
    use std::task::{Context, Poll, Waker};

    let chunk_size = 64 << 10;
    let total_chunks = 6; // 384 KiB > HIGH_WATER (256 KiB)
    let expected_s1 = chunk_size * total_chunks;

    for partial_first in [false, true] {
        let mut client_bytes = frame::PREFACE.to_vec();
        // Give the server plenty of stream & connection send window so HIGH_WATER (not flow control) pauses output.
        frame::put_settings(&mut client_bytes, &[(frame::INITIAL_WINDOW_SIZE, 2 << 20)]);
        frame::put_window_update(&mut client_bytes, 0, 2 << 20);
        // Stream 1 yields >256 KiB across multiple frames; Stream 3 sits behind it in the same read buffer.
        headers(&mut client_bytes, 1, frame::END_HEADERS | frame::END_STREAM, &block("/chunked", &[]));
        headers(&mut client_bytes, 3, frame::END_HEADERS | frame::END_STREAM, &block("/tail", &[]));

        let io = ControlledIo::new(&client_bytes);
        let svc = service_fn(move |req: Request<Incoming>| async move {
            match req.uri().path() {
                "/chunked" => {
                    let parts = (0..total_chunks).map(move |i| Ok::<_, std::io::Error>(http_body::Frame::data(Bytes::from(vec![b'a' + (i as u8); chunk_size]))));
                    Response::new(StreamBody::new(futures::stream::iter(parts)).boxed_unsync())
                }
                _ => Response::new(full("tail-ok")),
            }
        });
        let mut fut = std::pin::pin!(crate::server::http2::Builder::new().serve(io.clone(), svc));
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);

        // Pass 1: write_budget == 0 forces wbuf >= HIGH_WATER and poll_flush -> Poll::Pending.
        assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
        assert!(io.take_frames().is_empty(), "nothing written while write_budget is 0");

        let mut s1_bytes = 0usize;
        let mut s1_done = false;
        let mut s3_data = Vec::new();
        let mut s3_done = false;

        if partial_first {
            // Drain enough bytes (128 KiB) to drop wbuf from >=256 KiB below HIGH_WATER while still returning Poll::Pending.
            io.set_write_budget(128 << 10);
            assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
            for (h, p) in io.take_frames() {
                if h.stream == 1 && h.kind == frame::DATA {
                    s1_bytes += p.len();
                    if h.flags & frame::END_STREAM != 0 {
                        s1_done = true;
                    }
                } else if h.stream == 3 && h.kind == frame::DATA {
                    s3_data.extend_from_slice(&p);
                    if h.flags & frame::END_STREAM != 0 {
                        s3_done = true;
                    }
                }
            }
        }

        // Unblock writes completely: a SINGLE poll must flush the paused body AND process Stream 3
        // without waiting for another client read or keep-alive timer.
        io.set_write_budget(usize::MAX);
        assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
        for (h, p) in io.take_frames() {
            if h.stream == 1 && h.kind == frame::DATA {
                s1_bytes += p.len();
                if h.flags & frame::END_STREAM != 0 {
                    s1_done = true;
                }
            } else if h.stream == 3 && h.kind == frame::DATA {
                s3_data.extend_from_slice(&p);
                if h.flags & frame::END_STREAM != 0 {
                    s3_done = true;
                }
            }
        }
        assert_eq!(s1_bytes, expected_s1, "partial_first={partial_first}: stream 1 body stalled after HIGH_WATER drain");
        assert!(s1_done, "partial_first={partial_first}: stream 1 missing END_STREAM");
        assert_eq!(s3_data, b"tail-ok", "partial_first={partial_first}: queued stream 3 frame stalled in rbuf after HIGH_WATER drain");
        assert!(s3_done, "partial_first={partial_first}: stream 3 missing END_STREAM");
    }
    Ok(())
}

/// Transport whose writes always succeed immediately (`Ready`) after burning `ns_per_byte` on the
/// shard thread so `WriteBuf::poll_flush` learns the cost and yields via `gave_up`.
struct QuotaIo {
    read_buf: std::collections::VecDeque<u8>,
    written: Vec<u8>,
    ns_per_byte: u64,
    s1_bytes: usize,
    s1_done: bool,
    s3_data: Vec<u8>,
    s3_done: bool,
    summary: std::sync::mpsc::Sender<(usize, bool, Vec<u8>, bool)>,
    reported: bool,
}

impl QuotaIo {
    fn new(initial_read: &[u8], ns_per_byte: u64, summary: std::sync::mpsc::Sender<(usize, bool, Vec<u8>, bool)>) -> Self {
        Self {
            read_buf: initial_read.iter().copied().collect(),
            written: Vec::new(),
            ns_per_byte,
            s1_bytes: 0,
            s1_done: false,
            s3_data: Vec::new(),
            s3_done: false,
            summary,
            reported: false,
        }
    }

    fn drain_frames(&mut self) {
        while let Some(h) = frame::head(&self.written) {
            if self.written.len() < 9 + h.len {
                break;
            }
            let payload = self.written.get(9..9 + h.len).unwrap_or_default();
            if h.stream == 1 && h.kind == frame::DATA {
                self.s1_bytes += payload.len();
                if h.flags & frame::END_STREAM != 0 {
                    self.s1_done = true;
                }
            } else if h.stream == 3 && h.kind == frame::DATA {
                self.s3_data.extend_from_slice(payload);
                if h.flags & frame::END_STREAM != 0 {
                    self.s3_done = true;
                }
            }
            self.written.drain(..9 + h.len);
        }
    }
}

impl futures_io::AsyncRead for QuotaIo {
    fn poll_read(mut self: std::pin::Pin<&mut Self>, _cx: &mut std::task::Context<'_>, buf: &mut [u8]) -> std::task::Poll<std::io::Result<usize>> {
        if !self.read_buf.is_empty() {
            let n = buf.len().min(self.read_buf.len());
            for slot in buf.iter_mut().take(n) {
                if let Some(b) = self.read_buf.pop_front() {
                    *slot = b;
                }
            }
            return std::task::Poll::Ready(Ok(n));
        }
        if self.s1_done && self.s3_done {
            if !self.reported {
                self.reported = true;
                let s3 = std::mem::take(&mut self.s3_data);
                let _ = self.summary.send((self.s1_bytes, self.s1_done, s3, self.s3_done));
            }
            return std::task::Poll::Ready(Ok(0));
        }
        std::task::Poll::Pending
    }
}

impl futures_io::AsyncWrite for QuotaIo {
    fn poll_write(mut self: std::pin::Pin<&mut Self>, _cx: &mut std::task::Context<'_>, buf: &[u8]) -> std::task::Poll<std::io::Result<usize>> {
        let until = std::time::Instant::now() + Duration::from_nanos(self.ns_per_byte.saturating_mul(u64::try_from(buf.len()).unwrap_or(u64::MAX)));
        while std::time::Instant::now() < until {
            std::hint::spin_loop();
        }
        self.written.extend_from_slice(buf);
        self.drain_frames();
        std::task::Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: std::pin::Pin<&mut Self>, _cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_close(self: std::pin::Pin<&mut Self>, _cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

/// Regression: when `WriteBuf::poll_flush` exhausts the shard's turn quantum (`gave_up`), `poll_drive`
/// must yield `Poll::Pending` immediately so sibling tasks on the shard run between turns (never
/// looping in place to reset the quantum), and must still finish paused bodies and queued frames
/// promptly on subsequent turns without stalling.
#[test]
fn high_water_poll_drive_yields_on_shard_quantum_and_completes_promptly() -> Result<(), String> {
    use std::future::Future as _;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let chunk_size = 64 << 10;
    let total_chunks = 8; // 512 KiB > HIGH_WATER (256 KiB)
    let expected_s1 = chunk_size * total_chunks;

    let (polls, peer_ticks_during, summary) = crate::testing::block_on(async move {
        // Teach this shard's write cost model with realistic slow writes (4 ns/byte -> ~62 KiB per 250 us quantum).
        struct WarmIo;
        impl futures_io::AsyncWrite for WarmIo {
            fn poll_write(self: std::pin::Pin<&mut Self>, _cx: &mut std::task::Context<'_>, buf: &[u8]) -> std::task::Poll<std::io::Result<usize>> {
                let until = std::time::Instant::now() + Duration::from_nanos(4u64.saturating_mul(u64::try_from(buf.len()).unwrap_or(u64::MAX)));
                while std::time::Instant::now() < until {
                    std::hint::spin_loop();
                }
                std::task::Poll::Ready(Ok(buf.len()))
            }
            fn poll_flush(self: std::pin::Pin<&mut Self>, _cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Ready(Ok(()))
            }
            fn poll_close(self: std::pin::Pin<&mut Self>, _cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Ready(Ok(()))
            }
        }
        let mut warm_io = WarmIo;
        let mut warm_buf = crate::buf::WriteBuf::default();
        for _ in 0..8 {
            warm_buf.push(Bytes::from(vec![1u8; 32 << 10]));
            std::future::poll_fn(|cx| warm_buf.poll_flush(&mut warm_io, cx)).await.map_err(|e| e.to_string())?;
            hyper_rt::futures::yield_now().await;
        }

        let mut client_bytes = frame::PREFACE.to_vec();
        frame::put_settings(&mut client_bytes, &[(frame::INITIAL_WINDOW_SIZE, 2 << 20)]);
        frame::put_window_update(&mut client_bytes, 0, 2 << 20);
        headers(&mut client_bytes, 1, frame::END_HEADERS | frame::END_STREAM, &block("/chunked", &[]));
        headers(&mut client_bytes, 3, frame::END_HEADERS | frame::END_STREAM, &block("/tail", &[]));

        let (tx, rx) = std::sync::mpsc::channel();
        let io = QuotaIo::new(&client_bytes, 4, tx);
        let svc = service_fn(move |req: Request<Incoming>| async move {
            match req.uri().path() {
                "/chunked" => {
                    let parts = (0..total_chunks).map(move |i| Ok::<_, std::io::Error>(http_body::Frame::data(Bytes::from(vec![b'a' + (i as u8); chunk_size]))));
                    Response::new(StreamBody::new(futures::stream::iter(parts)).boxed_unsync())
                }
                _ => Response::new(full("tail-ok")),
            }
        });

        let done = Arc::new(AtomicBool::new(false));
        let peer_ticks = Arc::new(AtomicUsize::new(0));
        let done_peer = Arc::clone(&done);
        let ticks_peer = Arc::clone(&peer_ticks);
        crate::testing::spawn(async move {
            while !done_peer.load(Ordering::Acquire) {
                ticks_peer.fetch_add(1, Ordering::AcqRel);
                hyper_rt::futures::yield_now().await;
            }
        });

        // Start on a clean shard turn after the sibling task is registered.
        hyper_rt::futures::yield_now().await;
        let mut serve_fut = std::pin::pin!(crate::server::http2::Builder::new().serve(io, svc));
        let mut polls = 0usize;
        let mut ticks_before_ready = 0usize;
        std::future::poll_fn(|cx| {
            polls += 1;
            match serve_fut.as_mut().poll(cx) {
                std::task::Poll::Ready(res) => {
                    ticks_before_ready = peer_ticks.load(Ordering::Acquire);
                    done.store(true, Ordering::Release);
                    std::task::Poll::Ready(res)
                }
                std::task::Poll::Pending => std::task::Poll::Pending,
            }
        })
        .await
        .map_err(|e| e.to_string())?;
        let summary = rx.recv().map_err(|e| e.to_string())?;
        Ok::<_, String>((polls, ticks_before_ready, summary))
    })??;

    assert!(polls > 1, "poll_drive bypassed shard quantum preemption and finished 512 KiB in {polls} poll");
    assert!(peer_ticks_during > 0, "sibling shard task never ran before H2 response completed (polls={polls})");
    assert_eq!(summary.0, expected_s1, "stream 1 body incomplete after shard-quantum yields");
    assert!(summary.1, "stream 1 missing END_STREAM");
    assert_eq!(summary.2, b"tail-ok", "queued stream 3 stalled after shard-quantum yields");
    assert!(summary.3, "stream 3 missing END_STREAM");
    Ok(())
}

/// Regression: HTTP/2 client `pump()` must stop before exceeding `HIGH_WATER` and `poll_drive`
/// must resume pumping when `wbuf` drains below `HIGH_WATER` without stalling.
#[test]
fn high_water_client_backpressure_and_drain_resumes_body() -> Result<(), String> {
    use std::future::Future as _;
    use std::task::{Context, Poll, Waker};

    let chunk_size = 64 << 10;
    let total_chunks = 6; // 384 KiB > HIGH_WATER (256 KiB)
    let expected = chunk_size * total_chunks;

    let mut server_bytes = Vec::new();
    frame::put_settings(&mut server_bytes, &[(frame::INITIAL_WINDOW_SIZE, 2 << 20)]);
    frame::put_window_update(&mut server_bytes, 0, 2 << 20);

    let io = ControlledIo::new(&server_bytes);
    let mut hs = std::pin::pin!(crate::client::http2::handshake(io.clone()));
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    let (mut send, conn) = match hs.as_mut().poll(&mut cx) {
        Poll::Ready(Ok(pair)) => pair,
        Poll::Ready(Err(e)) => return Err(e.to_string()),
        Poll::Pending => return Err("handshake pending".into()),
    };
    let mut conn = std::pin::pin!(conn);

    let parts = (0..total_chunks).map(move |i| Ok::<_, std::io::Error>(http_body::Frame::data(Bytes::from(vec![b'a' + (i as u8); chunk_size]))));
    let req = Request::builder()
        .method(http::Method::POST)
        .uri("http://localhost/upload")
        .body(StreamBody::new(futures::stream::iter(parts)).boxed_unsync())
        .map_err(|e| e.to_string())?;
    let _resp = send.send_request(req);

    // Poll 1 with write_budget == 0: client buffers up to HIGH_WATER and yields Poll::Pending.
    assert!(matches!(conn.as_mut().poll(&mut cx), Poll::Pending));
    assert!(io.take_frames().is_empty(), "nothing written while write_budget is 0");

    // Partial drain (128 KiB) drops wbuf below HIGH_WATER while still hitting Pending; then unblock completely.
    io.set_write_budget(128 << 10);
    assert!(matches!(conn.as_mut().poll(&mut cx), Poll::Pending));
    assert!(io.skip_preface(), "client must send HTTP/2 preface first");
    let mut sent_bytes = 0usize;
    let mut sent_end = false;
    for (h, p) in io.take_frames() {
        if h.stream == 1 && h.kind == frame::DATA {
            sent_bytes += p.len();
            if h.flags & frame::END_STREAM != 0 {
                sent_end = true;
            }
        }
    }
    assert!(sent_bytes > 0 && sent_bytes < expected, "partial drain should send part of the body: {sent_bytes}");

    io.set_write_budget(usize::MAX);
    assert!(matches!(conn.as_mut().poll(&mut cx), Poll::Pending));
    for (h, p) in io.take_frames() {
        if h.stream == 1 && h.kind == frame::DATA {
            sent_bytes += p.len();
            if h.flags & frame::END_STREAM != 0 {
                sent_end = true;
            }
        }
    }
    assert_eq!(sent_bytes, expected, "client request body stalled after HIGH_WATER drain");
    assert!(sent_end, "client request body missing END_STREAM");
    Ok(())
}
