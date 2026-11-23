//! What kiln's requests to Google carry (A56): the headers upstream's carry, in the order its Node
//! `fetch` sends them through Effect's HTTP client, with kiln's own User-Agent where upstream's sits.

use super::{Arch, Os};

/// One request kiln makes to Google.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request<'a> {
    /// A53's quota POSTs: agy's token, and the length of the JSON body.
    Quota { token: &'a str, body_len: usize },
    /// A53's userinfo GET, with agy's token.
    Userinfo { token: &'a str },
    /// A13's manifest GET and A14's asset GET.
    Download,
}

/// The trace a request runs in: ids as lowercase hex, the trace's 32 characters and each span's 16.
/// The caller draws them; a read's requests share the trace and the parent, each with its own span.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trace {
    pub trace: String,
    pub parent: String,
    pub span: String,
}

/// kiln's User-Agent on every request to Google (Decisions): `kiln/<version> (os_type=<platform>;
/// arch=<arch>)`, spelled as Node's `process.platform` and `process.arch`.
pub fn user_agent(version: &str, os: Os, arch: Arch) -> String {
    format!("kiln/{version} (os_type={}; arch={})", os.node_platform(), arch.node_arch())
}

/// The headers in wire order, names lowercase as Effect writes them. `host` is the request's host.
pub fn headers(request: Request<'_>, host: &str, user_agent: &str, trace: &Trace) -> Vec<(&'static str, String)> {
    let b3 = format!("{}-{}-1-{}", trace.trace, trace.span, trace.parent);
    let traceparent = format!("00-{}-{}-01", trace.trace, trace.span);
    let mut out = vec![("host", host.to_owned()), ("connection", "keep-alive".to_owned())];
    match request {
        Request::Quota { token, body_len } => {
            out.push(("authorization", format!("Bearer {token}")));
            out.push(("user-agent", user_agent.to_owned()));
            out.push(("content-type", "application/json".to_owned()));
            out.push(("b3", b3));
            out.push(("traceparent", traceparent));
            out.extend(fetch_defaults());
            out.push(("accept-encoding", "gzip, deflate".to_owned()));
            out.push(("content-length", body_len.to_string()));
        }
        Request::Userinfo { .. } | Request::Download => {
            if let Request::Userinfo { token } = request {
                out.push(("authorization", format!("Bearer {token}")));
            }
            out.push(("b3", b3));
            out.push(("traceparent", traceparent));
            out.extend(fetch_defaults());
            out.push(("user-agent", user_agent.to_owned()));
            out.push(("accept-encoding", "gzip, deflate".to_owned()));
        }
    }
    out
}

/// What Node's `fetch` adds after the request's own headers (A56).
fn fetch_defaults() -> [(&'static str, String); 3] {
    [("accept", "*/*".to_owned()), ("accept-language", "*".to_owned()), ("sec-fetch-mode", "cors".to_owned())]
}

/// Whether a request follows redirects: the quota and userinfo requests don't, and the manifest
/// and asset GETs do, as `fetch` does by default (A53, A56).
pub fn follows_redirects(request: Request<'_>) -> bool {
    request == Request::Download
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trace() -> Trace {
        Trace { trace: "0123456789abcdef0123456789abcdef".into(), parent: "1111222233334444".into(), span: "aaaabbbbccccdddd".into() }
    }

    fn names(h: &[(&'static str, String)]) -> Vec<&'static str> {
        h.iter().map(|(n, _)| *n).collect()
    }

    #[test]
    fn agy_t3code_a56_a_quota_post_carries_upstreams_headers_in_its_order_with_kilns_user_agent() {
        let ua = user_agent("0.2.0", Os::Linux, Arch::X64);
        assert_eq!(ua, "kiln/0.2.0 (os_type=linux; arch=x64)");
        let h = headers(Request::Quota { token: "tok", body_len: 2 }, "cloudcode-pa.googleapis.com", &ua, &trace());
        assert_eq!(
            names(&h),
            ["host", "connection", "authorization", "user-agent", "content-type", "b3", "traceparent", "accept", "accept-language", "sec-fetch-mode", "accept-encoding", "content-length"]
        );
        let get = |n: &str| h.iter().find(|(k, _)| *k == n).map(|(_, v)| v.as_str());
        assert_eq!(get("authorization"), Some("Bearer tok"));
        assert_eq!(get("b3"), Some("0123456789abcdef0123456789abcdef-aaaabbbbccccdddd-1-1111222233334444"));
        assert_eq!(get("traceparent"), Some("00-0123456789abcdef0123456789abcdef-aaaabbbbccccdddd-01"));
        assert_eq!((get("accept"), get("accept-language"), get("sec-fetch-mode"), get("accept-encoding"), get("content-length")), (Some("*/*"), Some("*"), Some("cors"), Some("gzip, deflate"), Some("2")));
        assert!(!follows_redirects(Request::Quota { token: "tok", body_len: 2 }));
    }

    #[test]
    fn agy_t3code_a56_gets_put_kilns_user_agent_where_node_puts_its_own() {
        let ua = user_agent("0.2.0", Os::Windows, Arch::Arm64);
        assert_eq!(ua, "kiln/0.2.0 (os_type=win32; arch=arm64)");
        let userinfo = headers(Request::Userinfo { token: "tok" }, "www.googleapis.com", &ua, &trace());
        assert_eq!(names(&userinfo), ["host", "connection", "authorization", "b3", "traceparent", "accept", "accept-language", "sec-fetch-mode", "user-agent", "accept-encoding"]);
        let download = headers(Request::Download, "storage.googleapis.com", &ua, &trace());
        assert_eq!(names(&download), ["host", "connection", "b3", "traceparent", "accept", "accept-language", "sec-fetch-mode", "user-agent", "accept-encoding"]);
        assert!(follows_redirects(Request::Download) && !follows_redirects(Request::Userinfo { token: "tok" }));
        assert_eq!(user_agent("0.2.0", Os::Macos, Arch::Arm64), "kiln/0.2.0 (os_type=darwin; arch=arm64)");
    }
}
