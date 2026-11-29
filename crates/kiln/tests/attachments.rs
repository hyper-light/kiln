#![cfg(unix)]

mod common;

use std::io::{Read as _, Write as _};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use common::Options;
use common::agents::{self, Talk};
use serde_json::{Value, json};

struct Viewer {
    to: TcpStream,
    frames: mpsc::Receiver<Value>,
    saw_inline_state_base64: Arc<AtomicBool>,
}

impl Viewer {
    fn attach(port: u16, token: &str, id: &str) -> anyhow::Result<Self> {
        let mut s = agents::socket(port, token, &format!("/api/harness/sessions/{id}/ws"))?;
        agents::until_synced(&mut s)?;
        let to = s.try_clone()?;
        let (tx, frames) = mpsc::channel();
        let saw_inline_state_base64 = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&saw_inline_state_base64);
        std::thread::spawn(move || {
            while let Ok((op, payload)) = agents::frame(&mut s) {
                if op == 1
                    && let Ok(v) = serde_json::from_slice::<Value>(&payload)
                {
                    if v.get("t").and_then(Value::as_str) == Some("state")
                        && state_has_inline_base64(&v)
                    {
                        flag.store(true, Ordering::Release);
                    }
                    if tx.send(v).is_err() {
                        return;
                    }
                }
            }
        });
        Ok(Self { to, frames, saw_inline_state_base64 })
    }

    fn command(&mut self, id: &str, c: &Value) -> anyhow::Result<()> {
        let text = json!({"t": "cmd", "id": id, "c": c}).to_string();
        agents::send_text(&mut self.to, &text)
    }

    fn wait_ack(&self, id: &str, within: Duration) -> Option<Value> {
        let deadline = Instant::now() + within;
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            let Ok(v) = self.frames.recv_timeout(left) else { break };
            let t = v.get("t").and_then(Value::as_str).unwrap_or("");
            if matches!(t, "ack" | "nack" | "error") && v.get("id").and_then(Value::as_str) == Some(id) {
                return Some(v);
            }
        }
        None
    }
}

fn state_has_inline_base64(frame: &Value) -> bool {
    let has_in = |items: Option<&Vec<Value>>| {
        items.into_iter().flatten().any(|q| {
            q.get("attachments")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .any(|a| a.get("data_base64").and_then(Value::as_str).is_some_and(|s| !s.is_empty()))
        })
    };
    if has_in(frame.pointer("/state/queue").and_then(Value::as_array)) {
        return true;
    }
    frame
        .pointer("/state/tasks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|t| has_in(t.get("queue").and_then(Value::as_array)))
}

fn upload_file(port: u16, token: &str, name: &str, mime: &str, data: &[u8]) -> anyhow::Result<(u16, Value)> {
    let mut s = TcpStream::connect(("127.0.0.1", port))?;
    s.set_read_timeout(Some(Duration::from_secs(30)))?;
    s.set_write_timeout(Some(Duration::from_secs(30)))?;
    write!(
        s,
        "POST /api/harness/files?name={name}&mime={mime} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        data.len()
    )?;
    s.write_all(data)?;
    s.flush()?;
    let mut raw = Vec::new();
    s.read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, rest) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status: u16 = head.split(' ').nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    let body = if head.to_ascii_lowercase().contains("transfer-encoding: chunked") { common::dechunk(rest) } else { rest.to_owned() };
    Ok((status, serde_json::from_str(&body).unwrap_or(Value::Null)))
}

struct CpuLoad {
    stop: Arc<AtomicBool>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl CpuLoad {
    fn start(spare_cores: usize) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let cores = std::thread::available_parallelism().map(usize::from).unwrap_or(4);
        let burn = cores.saturating_sub(spare_cores).max(1);
        let mut threads = Vec::new();
        for _ in 0..burn {
            let s = Arc::clone(&stop);
            threads.push(std::thread::spawn(move || {
                let mut x = 1u64;
                while !s.load(Ordering::Relaxed) {
                    for _ in 0..10_000 {
                        x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                    }
                    std::hint::black_box(x);
                }
            }));
        }
        Self { stop, threads }
    }
}

impl Drop for CpuLoad {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

fn synthetic_png(size: usize, fill: u8) -> Vec<u8> {
    let mut data = vec![0x89u8, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
    data.resize(size, fill);
    data
}

/// Regression test: attaching multi-MB photos and multimedia (uploaded or inline) while turns
/// stream on a CPU-loaded runner must neither bloat `State` nor hang subsequent sends, and the
/// harness must receive the exact base64 image blocks and file paths.
#[test]
fn multimedia_and_photo_attachments_under_load_do_not_hang_thread() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let s = common::start_env(dir.path(), &Options { agent: false, ci: "", extra: "" }, false, &[("KILN_CONVERSATIONS", "1"), ("KILN_INBOX", "1")])?;
    let (_runner, log) = agents::runner_with(dir.path(), s.port, "loaded-runner", None, Talk { lines: 20, every_ms: 20 }, &[("KILN_INBOX", "1")])?;
    agents::connected(s.port, &s.admin, "loaded-runner", &log, Duration::from_secs(60))?;
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work)?;
    let messages = work.join(".fake-claude-messages");
    std::fs::write(&messages, "")?;
    let id = agents::open_session(s.port, &s.admin, "loaded-runner", &work, Duration::from_secs(60))?;
    let mut v = Viewer::attach(s.port, &s.admin, &id)?;
    let ready_deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < ready_deadline {
        if let Ok(frame) = v.frames.recv_timeout(Duration::from_millis(200))
            && frame.get("t").and_then(Value::as_str) == Some("state")
            && frame.pointer("/state/status").and_then(Value::as_str) == Some("idle")
        {
            break;
        }
    }

    let _load = CpuLoad::start(1);

    // 1) Baseline text message
    v.command("m-base", &json!({"type": "send", "id": "m-base", "text": "baseline hello", "mode": "queue", "attachments": []}))?;
    let ack = v.wait_ack("m-base", Duration::from_secs(15));
    anyhow::ensure!(ack.as_ref().and_then(|a| a.get("outcome")) == Some(&json!("accepted")), "baseline failed: {ack:?}");

    // 2) 16 MiB uploaded video
    let mp4 = vec![0x33u8; 16 << 20];
    let (st, up) = upload_file(s.port, &s.admin, "clip.mp4", "video/mp4", &mp4)?;
    anyhow::ensure!(st == 200, "video upload failed: {st} {up}");
    let vfid = up.get("file_id").and_then(Value::as_str).ok_or_else(|| anyhow::anyhow!("no video file_id: {up}"))?.to_owned();
    v.command("m-video", &json!({"type": "send", "id": "m-video", "text": "video attached", "mode": "queue", "attachments": [{"name": "clip.mp4", "mime": "video/mp4", "file_id": vfid}]}))?;
    let ack = v.wait_ack("m-video", Duration::from_secs(15));
    anyhow::ensure!(ack.as_ref().and_then(|a| a.get("outcome")) == Some(&json!("accepted")), "video send failed: {ack:?}");

    // 3) 6 MiB uploaded photo (queued behind the active turn)
    let uploaded_png = synthetic_png(6 << 20, 0x42);
    let (st, up) = upload_file(s.port, &s.admin, "shot.png", "image/png", &uploaded_png)?;
    anyhow::ensure!(st == 200, "photo upload failed: {st} {up}");
    let fid = up.get("file_id").and_then(Value::as_str).ok_or_else(|| anyhow::anyhow!("no photo file_id: {up}"))?.to_owned();
    v.command("m-photo", &json!({"type": "send", "id": "m-photo", "text": "photo attached", "mode": "queue", "attachments": [{"name": "shot.png", "mime": "image/png", "file_id": fid}]}))?;
    let ack = v.wait_ack("m-photo", Duration::from_secs(15));
    anyhow::ensure!(ack.as_ref().and_then(|a| a.get("outcome")) == Some(&json!("accepted")), "photo send failed: {ack:?}");

    // 4) 256 KiB inline base64 photo (WS fallback path within W20's 512 KiB FRAME budget)
    let inline_png = synthetic_png(256 << 10, 0x5A);
    let inline_b64 = base64::engine::general_purpose::STANDARD.encode(&inline_png);
    v.command("m-inline", &json!({"type": "send", "id": "m-inline", "text": "inline photo", "mode": "queue", "attachments": [{"name": "inline.png", "mime": "image/png", "data_base64": inline_b64}]}))?;
    let ack = v.wait_ack("m-inline", Duration::from_secs(15));
    anyhow::ensure!(ack.as_ref().and_then(|a| a.get("outcome")) == Some(&json!("accepted")), "inline photo send failed: {ack:?}");

    // 4b) Oversized inline base64 photo (>512 KiB FRAME budget) must be cleanly refused without hanging subsequent sends.
    let oversized_png = synthetic_png(512 << 10, 0x6B);
    let oversized_b64 = base64::engine::general_purpose::STANDARD.encode(&oversized_png);
    v.command("m-inline-oversized", &json!({"type": "send", "id": "m-inline-oversized", "text": "too large inline", "mode": "queue", "attachments": [{"name": "oversized.png", "mime": "image/png", "data_base64": oversized_b64}]}))?;
    let nack = v.wait_ack("m-inline-oversized", Duration::from_secs(15));
    anyhow::ensure!(
        nack.as_ref().and_then(|a| a.get("t")) == Some(&json!("nack"))
            && nack.as_ref().and_then(|a| a.get("code")) == Some(&json!("mail_refused")),
        "oversized inline photo must be cleanly nacked with mail_refused: {nack:?}"
    );

    // 5) Follow-up plain text message must answer promptly, never hang behind queued photos.
    v.command("m-follow", &json!({"type": "send", "id": "m-follow", "text": "follow-up check", "mode": "queue", "attachments": []}))?;
    let ack = v.wait_ack("m-follow", Duration::from_secs(15));
    anyhow::ensure!(ack.as_ref().and_then(|a| a.get("outcome")) == Some(&json!("accepted")), "follow-up send failed: {ack:?}");

    // Wait for all 5 user messages (plus the initial opening prompt if recorded) to reach fake-claude.
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut received: Vec<Value> = Vec::new();
    while Instant::now() < deadline {
        let got = std::fs::read_to_string(&messages).unwrap_or_default();
        received = got.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()).collect();
        let has_all = ["m-base", "m-video", "m-photo", "m-inline", "m-follow"]
            .iter()
            .all(|want| received.iter().any(|r| r.get("uuid").and_then(Value::as_str) == Some(*want)));
        if has_all {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    let find = |uuid: &str| received.iter().find(|r| r.get("uuid").and_then(Value::as_str) == Some(uuid));
    anyhow::ensure!(find("m-follow").is_some(), "fake-claude did not receive all messages");
    anyhow::ensure!(find("m-inline-oversized").is_none(), "oversized inline photo must not reach harness");

    // Verify uploaded and inline photos arrived as exact base64 image blocks on Claude's stdin.
    let b64 = base64::engine::general_purpose::STANDARD;
    for (uuid, expected) in [("m-photo", &uploaded_png), ("m-inline", &inline_png)] {
        let msg = find(uuid).ok_or_else(|| anyhow::anyhow!("missing {uuid} in fake-claude log"))?;
        let data = msg
            .pointer("/message/content/0/source/data")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("{uuid} missing image block data"))?;
        anyhow::ensure!(msg.pointer("/message/content/0/type").and_then(Value::as_str) == Some("image"), "{uuid} block was not image");
        let decoded = b64.decode(data.as_bytes())?;
        anyhow::ensure!(decoded == *expected, "{uuid} decoded image bytes differed ({} vs {})", decoded.len(), expected.len());
    }

    // Verify video arrived by path (never inlined as image).
    let vid = find("m-video").ok_or_else(|| anyhow::anyhow!("missing m-video in fake-claude log"))?;
    let vid_text = vid.pointer("/message/content/0/text").and_then(Value::as_str).unwrap_or("");
    anyhow::ensure!(vid_text.contains("clip.mp4") && vid_text.contains("video/mp4"), "video path missing from text block: {vid_text}");

    // Verify no State frame ever carried inline base64.
    anyhow::ensure!(!v.saw_inline_state_base64.load(Ordering::Acquire), "Update::State leaked non-empty attachment data_base64");
    Ok(())
}

/// Regression test: queueing a 6 MiB photo while a turn is actively streaming 150 lines under CPU
/// load must not starve the runner shard or hang follow-up messages.
#[test]
fn queued_photo_during_busy_stream_under_load_answers_promptly() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let s = common::start_env(dir.path(), &Options { agent: false, ci: "", extra: "" }, false, &[("KILN_CONVERSATIONS", "1"), ("KILN_INBOX", "1")])?;
    let (_runner, log) = agents::runner_with(dir.path(), s.port, "busy-runner", None, Talk { lines: 150, every_ms: 20 }, &[("KILN_INBOX", "1")])?;
    agents::connected(s.port, &s.admin, "busy-runner", &log, Duration::from_secs(60))?;
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work)?;
    let id = agents::open_session(s.port, &s.admin, "busy-runner", &work, Duration::from_secs(60))?;
    let mut v = Viewer::attach(s.port, &s.admin, &id)?;
    let ready_deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < ready_deadline {
        if let Ok(frame) = v.frames.recv_timeout(Duration::from_millis(100))
            && frame.get("t").and_then(Value::as_str) == Some("events")
        {
            break;
        }
    }
    let _load = CpuLoad::start(1);
    let png = synthetic_png(6 << 20, 0x77);
    let (st, up) = upload_file(s.port, &s.admin, "queued.png", "image/png", &png)?;
    anyhow::ensure!(st == 200, "upload failed: {st} {up}");
    let fid = up.get("file_id").and_then(Value::as_str).ok_or_else(|| anyhow::anyhow!("no file_id: {up}"))?.to_owned();

    v.command("m-qphoto", &json!({"type": "send", "id": "m-qphoto", "text": "queued photo", "mode": "queue", "attachments": [{"name": "queued.png", "mime": "image/png", "file_id": fid}]}))?;
    let ack1 = v.wait_ack("m-qphoto", Duration::from_secs(15));
    v.command("m-qfollow", &json!({"type": "send", "id": "m-qfollow", "text": "follow-up during stream", "mode": "queue", "attachments": []}))?;
    let ack2 = v.wait_ack("m-qfollow", Duration::from_secs(15));

    anyhow::ensure!(
        ack1.as_ref().and_then(|a| a.get("outcome")) == Some(&json!("accepted"))
            && ack2.as_ref().and_then(|a| a.get("outcome")) == Some(&json!("accepted")),
        "busy queued photo failed: ack1={ack1:?} ack2={ack2:?}"
    );
    anyhow::ensure!(!v.saw_inline_state_base64.load(Ordering::Acquire), "Update::State leaked non-empty attachment data_base64");
    Ok(())
}
