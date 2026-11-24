//! agy's output lines (A10, A60): the sign-in links it prints, taken out before JSON-RPC, and how every other line
//! is read. A link is checked as upstream checks it (AUTHSUP:575-617): parsed as the URL Standard parses `https:`
//! and `http:` URLs, failing closed on forms agy never prints (a host with `%` or past ASCII, slashes left out after
//! the scheme, an IPv6 host).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{is_space, js_len, trim};

/// The line agy's ACP server prints with a sign-in link (AUTHSUP:27-28).
pub const STDOUT_PREFIX: &str = "Open the following link to authenticate the ACP server: ";

/// What kiln's BROWSER helper (A9) writes before a URL as JSON, kiln's own where upstream's is
/// `__T3_ANTIGRAVITY_AUTH_URL__` (AUTHSUP:29). The helper and this reader must share it.
pub const BROWSER_MARKER: &str = "__KILN_ANTIGRAVITY_AUTH_URL__";

/// The longest link (AUTHSUP:33).
pub(in crate::agy) const MAX_URL: usize = 16_384;

/// The longest stderr line read for a link: the longer of the two markers, the link and a line break
/// (AUTHSUP:34-37), in UTF-16 units.
const MAX_STDERR_LINE: usize = if STDOUT_PREFIX.len() > BROWSER_MARKER.len() { STDOUT_PREFIX.len() } else { BROWSER_MARKER.len() } + MAX_URL + 2;

/// Where a link sends its answer (AUTHSUP:578-617).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A link agy prints for a sign-in it answers itself, back on this machine's loopback (A27).
    Loopback,
    /// `agy acp --login`'s link, whose page shows a code to paste back (A26).
    Code,
}

/// A sign-in link that passed the check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub url: String,
    pub redirect: String,
    pub state: String,
}

/// `--login`'s redirect (AUTHSUP:575-576).
const CODE_REDIRECT: &str = "https://antigravity.google/oauth-callback";

/// A10, A26, A27: a Google sign-in link, or none (AUTHSUP:578-617).
pub fn parse(url: &str, kind: Kind) -> Option<Link> {
    if js_len(url) > MAX_URL || url.chars().any(is_space) {
        return None;
    }
    let u = Url::parse(url)?;
    let path = match kind {
        Kind::Loopback => "/o/oauth2/v2/auth",
        Kind::Code => "/o/oauth2/auth",
    };
    if u.scheme != "https" || u.host != "accounts.google.com" || u.port.is_some() || u.path != path || u.fragment {
        return None;
    }
    let params = form_pairs(u.query.unwrap_or(""));
    let one = |name: &str| {
        let mut values = params.iter().filter(|(n, _)| n == name).map(|(_, v)| v.as_str());
        let first = values.next();
        first.filter(|_| values.next().is_none())
    };
    let state = one("state")?;
    let redirect = one("redirect_uri")?;
    if one("response_type")? != "code" || state.is_empty() || js_len(state) > 512 || state.chars().any(is_space) {
        return None;
    }
    let redirect_ok = match kind {
        Kind::Loopback => loopback_port(redirect).is_some_and(|port| port >= 1024),
        Kind::Code => redirect == CODE_REDIRECT,
    };
    redirect_ok.then(|| Link { url: url.to_owned(), redirect: redirect.to_owned(), state: state.to_owned() })
}

/// `^http://127\.0\.0\.1:[1-9][0-9]{0,4}/$`, then the port the URL Standard reads, which fails past 65535 and is empty
/// (so 0) for 80 (AUTHSUP:607-616).
fn loopback_port(redirect: &str) -> Option<u32> {
    let digits = redirect.strip_prefix("http://127.0.0.1:")?.strip_suffix('/')?;
    if digits.is_empty() || digits.len() > 5 || digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port: u32 = digits.parse().ok()?;
    (port <= 65_535).then_some(if port == 80 { 0 } else { port })
}

/// The parts of an `http:` or `https:` URL the check reads.
pub(in crate::agy) struct Url<'a> {
    pub scheme: String,
    pub host: String,
    /// None for none, or the scheme's default.
    pub port: Option<u16>,
    /// After dot segments are taken out, `/`-joined.
    pub path: String,
    pub query: Option<&'a str>,
    /// A fragment that isn't empty (`URL.hash` isn't `""`).
    pub fragment: bool,
}

impl<'a> Url<'a> {
    pub fn parse(input: &'a str) -> Option<Url<'a>> {
        if input.chars().any(|c| c.is_control()) {
            return None;
        }
        let (scheme, rest) = input.split_once(':')?;
        if !scheme.starts_with(|c: char| c.is_ascii_alphabetic()) || !scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) {
            return None;
        }
        let scheme = scheme.to_ascii_lowercase();
        let default = match scheme.as_str() {
            "https" => 443,
            "http" => 80,
            _ => return None,
        };
        let rest = rest.strip_prefix("//")?;
        let (rest, fragment) = rest.split_once('#').map_or((rest, None), |(r, f)| (r, Some(f)));
        let (rest, query) = rest.split_once('?').map_or((rest, None), |(r, q)| (r, Some(q)));
        let cut = rest.find(['/', '\\']).unwrap_or(rest.len());
        let (authority, path) = rest.split_at_checked(cut)?;
        let host_port = match authority.rsplit_once('@') {
            Some((userinfo, host)) if userinfo.is_empty() || userinfo == ":" => host,
            Some(_) => return None,
            None => authority,
        };
        let (host, port) = host_port.split_once(':').map_or((host_port, None), |(h, p)| (h, Some(p)));
        if host.is_empty() || host.starts_with('[') || !host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')) {
            return None;
        }
        let port = match port {
            None | Some("") => None,
            Some(p) if p.bytes().all(|b| b.is_ascii_digit()) => {
                let n: u32 = p.parse().ok()?;
                let n = u16::try_from(n).ok()?;
                (n != default).then_some(n)
            }
            Some(_) => return None,
        };
        Some(Url { scheme, host: host.to_ascii_lowercase(), port, path: path_of(path), query, fragment: fragment.is_some_and(|f| !f.is_empty()) })
    }
}

/// A special URL's path with its dot segments taken out, `\` a separator as `/` is (URL Standard, path state).
fn path_of(raw: &str) -> String {
    let dot = |s: &str| s == "." || s.eq_ignore_ascii_case("%2e");
    let dots = |s: &str| matches!(s.to_ascii_lowercase().as_str(), ".." | ".%2e" | "%2e." | "%2e%2e");
    let mut out: Vec<&str> = Vec::new();
    let segments: Vec<&str> = raw.split(['/', '\\']).skip(1).collect();
    let last = segments.len().saturating_sub(1);
    for (i, segment) in segments.iter().enumerate() {
        if dots(segment) {
            out.pop();
            if i == last {
                out.push("");
            }
        } else if dot(segment) {
            if i == last {
                out.push("");
            }
        } else {
            out.push(segment);
        }
    }
    format!("/{}", out.join("/"))
}

/// `application/x-www-form-urlencoded`'s parser, as `URLSearchParams` reads a query (URL Standard).
pub(in crate::agy) fn form_pairs(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (form_decode(name), form_decode(value))
        })
        .collect()
}

fn form_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        let hex = |at: usize| bytes.get(at).and_then(|h| char::from(*h).to_digit(16));
        match (b, hex(i + 1), hex(i + 2)) {
            (b'+', ..) => {
                out.push(b' ');
                i += 1;
            }
            (b'%', Some(hi), Some(lo)) => {
                out.push(u8::try_from(hi * 16 + lo).unwrap_or(b'%'));
                i += 3;
            }
            _ => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Why a line of agy's output ends its session (A10, A60).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// agy asks for a sign-in no sign-in in progress takes (A25).
    SignIn,
    /// Its sign-in line's link failed the check (A10).
    BadLink,
    /// A line that isn't JSON (A60).
    NotJson,
}

impl End {
    /// What the session says: upstream's words, kiln's for a sign-in (AUTHSUP:31, 584-585;
    /// packages/effect-acp/src/protocol.ts:193-230).
    pub fn words(self) -> &'static str {
        match self {
            End::SignIn => super::SIGN_IN_REQUIRED,
            End::BadLink => "Antigravity returned an invalid Google sign-in URL.",
            End::NotJson => "Antigravity sent a line that isn't JSON-RPC.",
        }
    }
}

/// A line of agy's stdout.
#[derive(Debug, Clone, PartialEq)]
pub enum Out {
    /// Blank: skipped.
    Blank,
    /// JSON-RPC messages, each object of a batch in turn.
    Messages(Vec<Value>),
    /// A sign-in link, for the sign-in in progress that takes loopback links (A27).
    Link(String),
    /// The session ends.
    End(End),
}

/// A10, A60: a line of agy's stdout, as kiln splits it, line break included. `takes_links`: a sign-in that takes
/// loopback links is in progress. A sign-in line never reaches the parser; a blank one is skipped; a line JSON can't
/// parse ends the session; one whose JSON is neither an object nor an array is passed over, as upstream's codec
/// passes it (AUTHSUP:646-663; packages/effect-acp/src/protocol.ts:193-221;
/// .repos/effect/packages/effect/src/rpc/RpcSerialization.ts:331-360).
pub fn stdout(line: &str, takes_links: bool) -> Out {
    if let Some(rest) = line.strip_prefix(STDOUT_PREFIX) {
        let url = rest.strip_suffix("\r\n").or_else(|| rest.strip_suffix('\n')).unwrap_or(rest);
        return match parse(url, Kind::Loopback) {
            None => Out::End(End::BadLink),
            Some(link) if takes_links => Out::Link(link.url),
            Some(_) => Out::End(End::SignIn),
        };
    }
    if trim(line).is_empty() {
        return Out::Blank;
    }
    match serde_json::from_str::<Value>(line) {
        Err(_) => Out::End(End::NotJson),
        Ok(Value::Array(items)) => Out::Messages(items.into_iter().filter(Value::is_object).collect()),
        Ok(v @ Value::Object(_)) => Out::Messages(vec![v]),
        Ok(_) => Out::Blank,
    }
}

/// A link on a line of agy's stderr (A10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErrLine {
    /// For the sign-in in progress that takes loopback links.
    Link(String),
    /// agy asks for a sign-in no sign-in takes: the session ends (A25).
    SignIn,
}

/// agy's stderr, read for sign-in links as it comes (AUTHSUP:701-748).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stderr {
    /// The line not yet ended.
    pending: String,
}

impl Stderr {
    /// The links in `text`, the next of agy's stderr. A line past [`MAX_STDERR_LINE`] or with a link that fails the
    /// check is passed over, and so is an unended one that grows past it.
    pub fn feed(&mut self, text: &str, takes_links: bool) -> Vec<ErrLine> {
        let joined = format!("{}{text}", self.pending);
        let mut lines: Vec<&str> = joined.split('\n').collect();
        self.pending = lines.pop().unwrap_or_default().to_owned();
        if js_len(&self.pending) > MAX_STDERR_LINE {
            self.pending.clear();
        }
        lines.into_iter().filter_map(|line| err_line(line, takes_links)).collect()
    }
}

fn err_line(line: &str, takes_links: bool) -> Option<ErrLine> {
    let message = line.strip_suffix('\r').unwrap_or(line);
    if js_len(message) > MAX_STDERR_LINE {
        return None;
    }
    let url = if let Some(rest) = message.strip_prefix(STDOUT_PREFIX) {
        rest.to_owned()
    } else {
        serde_json::from_str::<String>(message.strip_prefix(BROWSER_MARKER)?).ok()?
    };
    let link = parse(&url, Kind::Loopback)?;
    Some(if takes_links { ErrLine::Link(link.url) } else { ErrLine::SignIn })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // AUTHSUP's test link (apps/server/src/provider/antigravityAuthSupport.test.ts:39-42).
    const LINK: &str = "https://accounts.google.com/o/oauth2/v2/auth?response_type=code&client_id=test-client&redirect_uri=http%3A%2F%2F127.0.0.1%3A46353%2F&state=test-opaque-state&code_challenge=test-challenge&code_challenge_method=S256";

    #[test]
    fn agy_t3code_a10_a_loopback_link_passes_and_its_variants_fail_as_upstreams_test_has_them() {
        let link = parse(LINK, Kind::Loopback);
        assert_eq!(link.as_ref().map(|l| (l.redirect.as_str(), l.state.as_str())), Some(("http://127.0.0.1:46353/", "test-opaque-state")));
        // apps/server/src/provider/antigravityAuthSupport.test.ts:231-247.
        let invalid = [
            LINK.replace("https:", "http:"),
            LINK.replace("accounts.google.com", "accounts.google.com.example.invalid"),
            LINK.replace("accounts.google.com", "secret@accounts.google.com"),
            LINK.replace("/o/oauth2/v2/auth", "/another-path"),
            format!("{LINK}#secret-fragment"),
            format!("{LINK}&state=another-state"),
            LINK.replace("test-opaque-state", ""),
            LINK.replace("test-opaque-state", "opaque%0astate"),
            LINK.replace("127.0.0.1", "localhost"),
            LINK.replace("127.0.0.1", "169.254.169.254"),
            LINK.replace("46353", "80"),
            LINK.replace("46353", "70000"),
            LINK.replace("46353%2F", "46353%2Fother"),
            LINK.replace("response_type=code", "response_type=token"),
            "not a URL containing secret-code".to_owned(),
        ];
        for url in &invalid {
            assert_eq!(parse(url, Kind::Loopback), None, "{url}");
        }
    }

    #[test]
    fn agy_t3code_a10_the_url_standard_forms_a_link_may_take() {
        // Its host's case, its default port, an empty fragment and a dot segment are the URL Standard's.
        for url in [
            LINK.replace("accounts.google.com", "Accounts.Google.COM"),
            LINK.replace("accounts.google.com", "accounts.google.com:443"),
            format!("{LINK}#"),
            LINK.replace("/o/oauth2/v2/auth", "/o/oauth2/x/../v2/./auth"),
            LINK.replace("state=test-opaque-state", "st%61te=test-opaque-state"),
        ] {
            assert!(parse(&url, Kind::Loopback).is_some(), "{url}");
        }
        for url in [LINK.replace("accounts.google.com", "accounts.google.com:444"), LINK.replace("state=test-opaque-state", "state=a+b"), LINK.replace("46353", "1023")] {
            assert_eq!(parse(&url, Kind::Loopback), None, "{url}");
        }
    }

    #[test]
    fn agy_t3code_a26_the_code_sign_in_link_is_the_logins_own() {
        // apps/server/src/provider/antigravityAuthSupport.test.ts:262-283.
        let login = "https://accounts.google.com/o/oauth2/auth?access_type=offline&code_challenge_method=S256&redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback&response_type=code&state=login-state";
        assert_eq!(parse(login, Kind::Code).map(|l| l.redirect), Some("https://antigravity.google/oauth-callback".to_owned()));
        for other in [login.replace("antigravity.google", "antigravity.google.example.invalid"), login.replace("/o/oauth2/auth", "/o/oauth2/v2/auth")] {
            assert_eq!(parse(&other, Kind::Code), None, "{other}");
        }
        assert_eq!(parse(login, Kind::Loopback), None);
    }

    #[test]
    fn agy_t3code_a10_a_sign_in_line_on_stdout_never_reaches_the_parser() {
        let line = format!("{STDOUT_PREFIX}{LINK}\r\n");
        assert_eq!(stdout(&line, true), Out::Link(LINK.to_owned()));
        // apps/server/src/provider/antigravityAuthSupport.test.ts:358-373: outside a sign-in it ends the session.
        assert_eq!(stdout(&line, false), Out::End(End::SignIn));
        assert_eq!(stdout(&format!("{STDOUT_PREFIX}https://example.com\n"), true), Out::End(End::BadLink));
        assert_eq!(End::SignIn.words(), "Sign in to Antigravity with /login before you continue.");
    }

    #[test]
    fn agy_t3code_a60_other_lines_are_json_rpc_blank_or_the_end() {
        // apps/server/src/provider/antigravityAuthSupport.test.ts:390-412: lookalikes reach the parser, which ends.
        for line in ["this is not JSON\n".to_owned(), format!("{}{LINK}\n", STDOUT_PREFIX.to_lowercase()), format!(" {STDOUT_PREFIX}{LINK}\n")] {
            assert_eq!(stdout(&line, true), Out::End(End::NotJson), "{line}");
        }
        assert_eq!(stdout("{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\r\n", false), Out::Messages(vec![json!({"jsonrpc": "2.0", "id": 1, "result": {}})]));
        assert_eq!(stdout(" \t\r\n", false), Out::Blank);
        assert_eq!(stdout("\u{feff}\n", false), Out::Blank, "JS's trim takes U+FEFF");
        assert_eq!(stdout("\u{85}\n", false), Out::End(End::NotJson), "and not U+0085");
        assert_eq!(stdout("[{\"id\":1,\"result\":{}},2,{\"method\":\"m\"}]\n", false), Out::Messages(vec![json!({"id": 1, "result": {}}), json!({"method": "m"})]));
        assert_eq!(stdout("42\n", false), Out::Blank);
    }

    #[test]
    fn agy_t3code_a10_stderr_links_come_in_pieces_and_lookalikes_pass_over() {
        let mut err = Stderr::default();
        let line = format!("{STDOUT_PREFIX}{LINK}\r\n");
        // apps/server/src/provider/antigravityAuthSupport.test.ts:430-442, the pieces cut where upstream cuts them.
        let (a, b, c) = (line.get(..40).unwrap_or(""), line.get(40..90).unwrap_or(""), line.get(90..).unwrap_or(""));
        let mut got = err.feed(&format!("native log\n{a}"), true);
        got.extend(err.feed(b, true));
        got.extend(err.feed(&format!("{c}another native log\n"), true));
        assert_eq!(got, vec![ErrLine::Link(LINK.to_owned())]);
        // :444-452: outside a sign-in it ends the session.
        assert_eq!(Stderr::default().feed(&line, false), vec![ErrLine::SignIn]);
        // :454-469: the helper's URL as JSON, past 8 KiB.
        let long = format!("{LINK}&scope={}", "a".repeat(9_000));
        assert_eq!(Stderr::default().feed(&format!("{BROWSER_MARKER}{}\n", json!(long)), true), vec![ErrLine::Link(long)]);
        // :487-505.
        let mut err = Stderr::default();
        for lookalike in [
            format!(" {BROWSER_MARKER}{}\n", json!(LINK)),
            format!("{BROWSER_MARKER}{LINK}\n"),
            format!("{BROWSER_MARKER}{}\n", json!("https://example.com")),
            format!("{STDOUT_PREFIX}https://example.com\n"),
            format!(" {STDOUT_PREFIX}{LINK}\n"),
        ] {
            assert_eq!(err.feed(&lookalike, true), Vec::new(), "{lookalike}");
        }
    }

    #[test]
    fn agy_t3code_a10_a_stderr_line_past_16442_units_is_passed_over() {
        assert_eq!(MAX_STDERR_LINE, 16_442);
        let mut err = Stderr::default();
        let long = format!("{BROWSER_MARKER}{}\n", json!(format!("{LINK}&scope={}", "a".repeat(16_442))));
        assert_eq!(err.feed(&long, true), Vec::new());
        assert_eq!(err.feed(&"x".repeat(16_443), true), Vec::new());
        assert!(err.pending.is_empty(), "an unended line past the limit is dropped");
    }
}
