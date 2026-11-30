//! Legacy CI v1 open upload and source endpoints (`/api/jobs/:id/artifacts/upload`,
//! `/api/jobs/:id/source`) are retired with v1 (CI-W1-D / Bugbash #10). Unified Kiln CI
//! uses signed artifact blobs under `/api/ci/runs/:id/artifacts/*`.

mod common;

use std::io::{Read as _, Write as _};
use std::net::TcpStream;
use std::time::Duration;

fn send(port: u16, method: &str, path: &str, token: Option<&str>, body: &[u8]) -> anyhow::Result<u16> {
    let mut s = TcpStream::connect(("127.0.0.1", port))?;
    s.set_read_timeout(Some(Duration::from_secs(15)))?;
    let auth = token.map(|t| format!("Authorization: Bearer {t}\r\n")).unwrap_or_default();
    write!(s, "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{auth}Content-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len())?;
    s.write_all(body)?;
    let mut raw = Vec::new();
    s.read_to_end(&mut raw)?;
    let at = raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or_else(|| anyhow::anyhow!("no headers"))?;
    let head = String::from_utf8_lossy(raw.get(..at).unwrap_or_default()).to_ascii_lowercase();
    let status: u16 = head.split(' ').nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    Ok(status)
}

#[test]
fn legacy_v1_open_artifact_and_source_upload_routes_are_retired() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let server = common::start(dir.path(), &common::Options::default())?;
    let (port, admin) = (server.port, server.admin.clone());
    for (method, path) in [
        ("GET", "/api/jobs/j1/artifacts/upload"),
        ("PUT", "/api/jobs/j1/artifacts/upload"),
        ("POST", "/api/jobs/j1/artifacts/upload?size=1&sha256=00"),
        ("GET", "/api/jobs/j1/source"),
    ] {
        let st_unauth = send(port, method, path, None, b"x")?;
        assert!(st_unauth == 401 || st_unauth == 404, "{method} {path} without auth must not be open: {st_unauth}");
        let st_admin = send(port, method, path, Some(&admin), b"x")?;
        assert_eq!(st_admin, 404, "{method} {path} must be retired (404), got {st_admin}");
    }
    Ok(())
}
