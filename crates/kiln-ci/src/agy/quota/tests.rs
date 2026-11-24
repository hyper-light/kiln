//! Upstream's cases are ported from t3code f58085a1c2's
//! `apps/server/src/provider/antigravityUsageLimits.test.ts` (LIMT below),
//! `packages/provider-core/src/server/usageLimits.test.ts` and
//! `apps/server/src/provider/AntigravityProvider.test.ts`. Their fixture reads `acp_token.json`,
//! which kiln ignores (A66), so agy's own token file stands in for it here.

use serde_json::{Value, json};

use super::*;

const PROFILE: &str = "/home/ada/.local/state/kiln/providers/antigravity/ac0a3dfd6dddb20962cecff6ee5fe65e19d3923be20e52c5ab52ff877f7e4c32";
const TOKEN_PATH: &str = "/home/ada/.local/state/kiln/providers/antigravity/ac0a3dfd6dddb20962cecff6ee5fe65e19d3923be20e52c5ab52ff877f7e4c32/antigravity-acp/antigravity-oauth-token";
const UA: &str = "kiln/0.2.0 (os_type=linux; arch=x64)";
/// sha256 of `google-account\0google-user-1` and of `google-account\0google-user-2`.
const USER_1: &str = "1297ef214ded1eeb0d9c1761e311b620516d8935abd9f29eeaa07b18cfe89a5c";
const USER_2: &str = "6647203435077f1aa24954447e74db3973d76bd8d1d79fba8c707faf7b75683d";

fn at(time: &str) -> Result<i64, String> {
    time.parse::<jiff::Timestamp>().map(|t| t.as_millisecond()).map_err(|e| format!("{time}: {e}"))
}

fn spans() -> Spans {
    Spans { trace: "0af7651916cd43dd8448eb211c80319c".into(), read: "b7ad6b7169203331".into(), summary: "c2fb0f5bdd8d4f4a".into(), models: "d7be3a9d6c0f1e2b".into() }
}

fn token(access: &str, refresh: Option<&str>, expiry: Option<&str>) -> String {
    let mut t = serde_json::Map::new();
    t.insert("access_token".into(), json!(access));
    if let Some(r) = refresh {
        t.insert("refresh_token".into(), json!(r));
    }
    if let Some(e) = expiry {
        t.insert("expiry".into(), json!(e));
    }
    json!({ "token": t }).to_string()
}

/// LIMT:20-57.
fn summary() -> Value {
    json!({"groups": [
        {"displayName": "Gemini Models", "buckets": [
            {"bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": 0.96, "resetTime": "2026-10-12T19:41:43Z"},
            {"bucketId": "gemini-5h", "window": "5h", "remainingFraction": 0.91, "resetTime": "2026-10-09T16:06:01Z"},
        ]},
        {"displayName": "Claude and GPT models", "buckets": [
            {"bucketId": "3p-weekly", "window": "weekly", "remainingFraction": 0, "resetTime": "2026-10-10T15:28:22Z"},
            {"bucketId": "3p-5h", "window": "5h", "remainingFraction": 0.44, "resetTime": "2026-10-09T16:06:30Z"},
        ]},
    ]})
}

/// What Google and the machine give a read, as LIMT:59-146's fixture does.
struct Fake {
    google: Google,
    os: Os,
    file: Option<String>,
    keyring: Option<Vec<u8>>,
    /// Userinfo's `id`; None: it answers 403.
    user: Option<&'static str>,
    /// Each host's summary; None: they answer 404.
    summary: Option<Value>,
    /// One host's own; None: it fails.
    by_host: Vec<(&'static str, Option<Value>)>,
    /// The models' answer, as text: a JSON value would sort its keys.
    models: String,
    start: i64,
    /// The clock once userinfo answered (LIMT:71, 133-137).
    authed: Option<i64>,
}

struct Sent {
    method: &'static str,
    url: String,
    body: Option<&'static str>,
    head: Vec<(&'static str, String)>,
}

impl Sent {
    fn header(&self, name: &str) -> Option<&str> {
        self.head.iter().find(|(n, _)| *n == name).map(|(_, v)| v.as_str())
    }
}

/// What a read did, and how it ended.
struct Ran {
    limits: Limits,
    asked: Vec<String>,
    sent: Vec<Sent>,
}

impl Fake {
    fn new() -> Fake {
        Fake {
            google: Google::Account,
            os: Os::Linux,
            file: Some(token("access-token", Some("refresh-a"), Some("2099-01-01T00:00:00Z"))),
            keyring: None,
            user: None,
            summary: Some(summary()),
            by_host: Vec::new(),
            models: json!({"models": {}}).to_string(),
            start: 0,
            authed: None,
        }
    }

    fn run(&self) -> Result<Ran, String> {
        let (mut read, mut step) = Read::start(self.os, PROFILE, self.google, spans(), self.start);
        let (mut asked, mut sent, mut now) = (Vec::new(), Vec::<Sent>::new(), self.start);
        for _ in 0..8 {
            step = match step {
                Step::Done(limits) => return Ok(Ran { limits, asked, sent }),
                Step::File(path) => {
                    asked.push(path);
                    read.file(self.file.clone(), now)
                }
                Step::Keyring => {
                    asked.push("keyring".into());
                    read.keyring(self.keyring.clone(), now)
                }
                Step::Send(calls) => {
                    let mut answers = Vec::new();
                    for call in &calls {
                        let span = format!("{:016x}", sent.len() + 1);
                        sent.push(Sent { method: call.method(), url: call.url.clone(), body: call.body(), head: call.headers(UA, &span) });
                        answers.push(self.answer(call));
                    }
                    if calls.iter().any(|c| c.url.ends_with("/userinfo")) {
                        now = self.authed.unwrap_or(now);
                    }
                    read.answers(&answers, now)
                }
            };
        }
        Err("the read never ended".into())
    }

    fn answer(&self, call: &Call) -> Option<Vec<u8>> {
        let host = call.url.strip_prefix("https://")?.split('/').next()?;
        let body = if call.url.ends_with("/userinfo") {
            json!({"id": self.user?, "email": "someone@example.com"})
        } else if call.url.ends_with(":retrieveUserQuotaSummary") {
            match self.by_host.iter().find(|(h, _)| *h == host) {
                Some((_, own)) => own.clone()?,
                None => self.summary.clone()?,
            }
        } else if call.url.ends_with(":fetchAvailableModels") {
            return Some(self.models.clone().into_bytes());
        } else {
            return None;
        };
        Some(body.to_string().into_bytes())
    }
}

fn windows(limits: &Limits) -> Result<&[Window], String> {
    match limits {
        Limits::Read { windows, .. } => Ok(windows),
        other => Err(format!("no windows: {other:?}")),
    }
}

fn find<'a>(windows: &'a [Window], id: &str) -> Result<&'a Window, String> {
    windows.iter().find(|w| w.id == id).ok_or(format!("no window {id}"))
}

/// Vitest's `toBeCloseTo` at its default two digits.
fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 0.005
}

fn ids_and_resets(limits: &Limits) -> Result<Vec<(String, Option<i64>)>, String> {
    Ok(windows(limits)?.iter().map(|w| (w.id.clone(), w.resets_at)).collect())
}

// ---------------------------------------------------------------------- the requests (A53)

#[test]
fn agy_t3code_a53_a_read_asks_userinfo_then_both_quota_hosts_at_once_with_upstreams_heads() -> Result<(), String> {
    // LIM:385-392, 434-470: userinfo with agy's token, then the summary POSTs, daily host first.
    let ran = Fake { user: Some("google-user-1"), ..Fake::new() }.run()?;
    assert_eq!(ran.asked, [TOKEN_PATH]);
    let lines: Vec<(&str, &str, Option<&str>)> = ran.sent.iter().map(|s| (s.method, s.url.as_str(), s.body)).collect();
    assert_eq!(
        lines,
        [
            ("GET", "https://www.googleapis.com/oauth2/v2/userinfo", None),
            ("POST", "https://daily-cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary", Some("{}")),
            ("POST", "https://cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary", Some("{}")),
        ]
    );
    let userinfo = ran.sent.first().ok_or("userinfo")?;
    let names = |s: &Sent| s.head.iter().map(|(n, _)| *n).collect::<Vec<_>>();
    assert_eq!(names(userinfo), ["host", "connection", "authorization", "b3", "traceparent", "accept", "accept-language", "sec-fetch-mode", "user-agent", "accept-encoding"]);
    assert_eq!((userinfo.header("host"), userinfo.header("authorization"), userinfo.header("user-agent")), (Some("www.googleapis.com"), Some("Bearer access-token"), Some(UA)));
    // Userinfo runs in the read's span, and each quota round in a span of its own (A56; LIM:436).
    assert_eq!(userinfo.header("b3"), Some("0af7651916cd43dd8448eb211c80319c-0000000000000001-1-b7ad6b7169203331"));
    for (sent, (host, span)) in ran.sent.iter().skip(1).zip([("daily-cloudcode-pa.googleapis.com", "0000000000000002"), ("cloudcode-pa.googleapis.com", "0000000000000003")]) {
        assert_eq!(names(sent), ["host", "connection", "authorization", "user-agent", "content-type", "b3", "traceparent", "accept", "accept-language", "sec-fetch-mode", "accept-encoding", "content-length"]);
        assert_eq!((sent.header("host"), sent.header("authorization"), sent.header("user-agent")), (Some(host), Some("Bearer access-token"), Some(UA)));
        assert_eq!(sent.header("b3"), Some(format!("0af7651916cd43dd8448eb211c80319c-{span}-1-c2fb0f5bdd8d4f4a").as_str()));
        assert_eq!(sent.header("traceparent"), Some(format!("00-0af7651916cd43dd8448eb211c80319c-{span}-01").as_str()));
        assert_eq!((sent.header("content-type"), sent.header("content-length")), (Some("application/json"), Some("2")));
    }
    assert!(matches!(ran.limits, Limits::Read { .. }));
    Ok(())
}

#[test]
fn agy_t3code_a53_gemini_enterprise_asks_the_host_it_is_metered_on_first() -> Result<(), String> {
    // LIM:28-31.
    let ran = Fake { google: Google::Enterprise, ..Fake::new() }.run()?;
    let urls: Vec<&str> = ran.sent.iter().skip(1).map(|s| s.url.as_str()).collect();
    assert_eq!(urls, ["https://cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary", "https://daily-cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary"]);
    Ok(())
}

#[test]
fn agy_t3code_a53_the_models_are_asked_only_when_the_summary_gives_no_window() -> Result<(), String> {
    // LIM:470-475: the same round to `fetchAvailableModels`, in its own span.
    let ran = Fake { summary: None, models: json!({"models": {"gemini-a": {"quotaInfo": {"remainingFraction": 0.5}}}}).to_string(), ..Fake::new() }.run()?;
    let tail: Vec<(&str, &str, Option<&str>)> = ran.sent.iter().skip(3).map(|s| (s.method, s.url.as_str(), s.body)).collect();
    assert_eq!(
        tail,
        [
            ("POST", "https://daily-cloudcode-pa.googleapis.com/v1internal:fetchAvailableModels", Some("{}")),
            ("POST", "https://cloudcode-pa.googleapis.com/v1internal:fetchAvailableModels", Some("{}")),
        ]
    );
    assert!(ran.sent.iter().skip(3).all(|s| s.header("b3").is_some_and(|b| b.ends_with("-1-d7be3a9d6c0f1e2b"))));
    assert_eq!(windows(&ran.limits)?.len(), 1);
    let summary_only = Fake::new().run()?;
    assert!(summary_only.sent.iter().all(|s| !s.url.ends_with(":fetchAvailableModels")));
    assert_eq!(summary_only.sent.len(), 3, "one userinfo and two summary requests a read (LIMT:452-454)");
    Ok(())
}

#[test]
fn agy_t3code_a53_one_google_account_is_keyed_alike_from_every_sign_in() -> Result<(), String> {
    // LIMT:590-602.
    let read = |access: &str, refresh: &str, user: &'static str| Fake { file: Some(token(access, Some(refresh), Some("2099-01-01T00:00:00Z"))), user: Some(user), ..Fake::new() }.run();
    let account = |limits: &Limits| match limits {
        Limits::Read { account, .. } => Ok(account.clone()),
        other => Err(format!("{other:?}")),
    };
    let machine_a = read("access-a", "refresh-a", "google-user-1")?;
    let machine_b = read("access-b", "refresh-b", "google-user-1")?;
    let other = read("access-c", "refresh-c", "google-user-2")?;
    assert_eq!(account(&machine_a.limits)?, USER_1);
    assert_eq!(account(&machine_b.limits)?, USER_1);
    assert_eq!(account(&other.limits)?, USER_2);
    let said = serde_json::to_string(&machine_a.limits).map_err(|e| e.to_string())?;
    assert!(!said.contains("google-user-1") && !said.contains("someone@example.com") && !said.contains("access-a") && !said.contains("refresh-a"), "{said}");
    Ok(())
}

#[test]
fn agy_t3code_a53_without_userinfo_the_account_is_keyed_by_agys_token() -> Result<(), String> {
    // LIM:391: sha256 of `antigravity-cli\0` and the refresh token, else the access token.
    let key = |file: String| -> Result<String, String> {
        match (Fake { file: Some(file), user: None, ..Fake::new() }).run()?.limits {
            Limits::Read { account, .. } => Ok(account),
            other => Err(format!("{other:?}")),
        }
    };
    let by_refresh = "48762c7fb1f6629cdf93cae56bb4816901610cc22564d4c2d6994decf99fc976";
    let by_access = "0b98d7136b497ff4f5f01124dc8116982f397101e9f42836d01cd66d485058ac";
    assert_eq!(key(token("access-token", Some("refresh-a"), Some("2099-01-01T00:00:00Z")))?, by_refresh);
    assert_eq!(key(token("access-token", Some(""), Some("2099-01-01T00:00:00Z")))?, by_access);
    assert_eq!(key(token("access-token", None, Some("2099-01-01T00:00:00Z")))?, by_access);
    Ok(())
}

// ---------------------------------------------------------------------- the token (A28, A52, A66, W8)

#[test]
fn agy_t3code_a28_agys_token_is_the_profiles_file_on_every_platform() {
    let path = |os: Os, profile: &str| match Read::start(os, profile, Google::Account, spans(), 0).1 {
        Step::File(path) => path,
        other => format!("{other:?}"),
    };
    assert_eq!(path(Os::Linux, PROFILE), TOKEN_PATH);
    assert_eq!(path(Os::Macos, "/Users/ada/Library/Application Support/kiln/p"), "/Users/ada/Library/Application Support/kiln/p/antigravity-acp/antigravity-oauth-token");
    assert_eq!(path(Os::Windows, r"C:\Users\ada\AppData\Local\kiln\p"), r"C:\Users\ada\AppData\Local\kiln\p\antigravity-acp\antigravity-oauth-token");
}

#[test]
fn agy_t3code_a28_agys_own_token_file_is_read_with_its_other_fields() -> Result<(), String> {
    // LIMT:666-692: what agy 1.5 writes without a keyring.
    let file = json!({
        "token": {"access_token": "access-token", "token_type": "Bearer", "refresh_token": "refresh-a", "expiry": "2099-01-01T00:00:00Z", "expires_in": 3600},
        "auth_method": "consumer",
        "id_token_email": "someone@example.com",
    });
    let ran = Fake { file: Some(file.to_string()), ..Fake::new() }.run()?;
    assert_eq!(ran.sent.first().and_then(|s| s.header("authorization")), Some("Bearer access-token"));
    assert!(matches!(ran.limits, Limits::Read { .. }), "{:?}", ran.limits);
    Ok(())
}

#[test]
fn agy_t3code_a28_a_token_file_that_doesnt_parse_fails_the_read_and_sends_nothing() -> Result<(), String> {
    for file in [
        "not json".to_owned(),
        json!({"token": {"access_token": "", "expiry": "2099-01-01T00:00:00Z"}}).to_string(),
        json!({"token": {"access_token": "a", "refresh_token": null, "expiry": "2099-01-01T00:00:00Z"}}).to_string(),
        json!({"access_token": "a", "expiry": "2099-01-01T00:00:00Z"}).to_string(),
    ] {
        let ran = Fake { file: Some(file.clone()), start: 7, ..Fake::new() }.run()?;
        assert_eq!(ran.limits, Limits::failed(7), "{file}");
        assert!(ran.sent.is_empty(), "{file}");
    }
    Ok(())
}

#[test]
fn agy_t3code_a28_w8_gemini_enterprise_reads_the_keyring_only_without_the_file() -> Result<(), String> {
    // LIMT:694-728.
    let start = at("2026-10-09T12:00:00Z")?;
    let secret = |expiry: &str| Some(token("access-token", Some("r"), Some(expiry)).into_bytes());
    // A Google account keeps its own sign-in; the shared entry belongs to another app.
    let personal = Fake { file: None, keyring: secret("2026-10-09T14:00:00Z"), start, ..Fake::new() }.run()?;
    assert_eq!(personal.limits, Limits::Unavailable { checked_at: start, why: Unavailable::SignedOut });
    assert_eq!(personal.asked, [TOKEN_PATH]);
    assert!(personal.sent.is_empty());

    let signed_in = Fake { google: Google::Enterprise, file: None, keyring: secret("2026-10-09T14:00:00.123456789+01:00"), user: Some("google-user-1"), start, ..Fake::new() }.run()?;
    assert_eq!(signed_in.asked, [TOKEN_PATH, "keyring"]);
    assert_eq!(windows(&signed_in.limits)?.len(), 4);
    assert!(signed_in.sent.iter().all(|s| !s.url.contains("oauth2.googleapis.com/token")));

    let expired = Fake { google: Google::Enterprise, file: None, keyring: secret("2026-10-09T12:00:30Z"), start, ..Fake::new() }.run()?;
    assert_eq!(expired.limits, Limits::Unavailable { checked_at: start, why: Unavailable::Expired });
    assert!(expired.sent.is_empty());

    let from_file = Fake { google: Google::Enterprise, keyring: secret("2026-10-09T14:00:00Z"), start, ..Fake::new() }.run()?;
    assert_eq!(from_file.asked, [TOKEN_PATH]);
    let none = Fake { google: Google::Enterprise, file: None, keyring: None, start, ..Fake::new() }.run()?;
    assert_eq!(none.limits, Limits::Unavailable { checked_at: start, why: Unavailable::SignedOut });
    Ok(())
}

#[test]
fn agy_t3code_w8_go_keyrings_encodings_are_decoded_on_every_platform() {
    // LIMT:765-775.
    let value = r#"{"token":{}}"#;
    assert_eq!(keyring_text(value.as_bytes()).as_deref(), Some(value));
    assert_eq!(keyring_text(b"go-keyring-base64:eyJ0b2tlbiI6e319").as_deref(), Some(value));
    assert_eq!(keyring_text(b"go-keyring-encoded:7b22746f6b656e223a7b7d7d").as_deref(), Some(value));
    assert_eq!(keyring_text(b"go-keyring-encoded:7B22746F6B656E223A7B7D7D").as_deref(), Some(value));
    assert_eq!(keyring_text(b"go-keyring-encoded:7b2"), None);
    assert_eq!(keyring_text(b"go-keyring-base64:!!"), None);
}

#[test]
fn agy_t3code_a52_a_token_must_outlive_the_next_minute() -> Result<(), String> {
    // LIM:376-383: past `now + 60 s`, strictly; one with no expiry or an unreadable one has expired.
    let start = at("2026-10-09T12:00:00Z")?;
    let read = |expiry: Option<&str>| Fake { file: Some(token("access-token", None, expiry)), start, ..Fake::new() }.run();
    let expired = Limits::Unavailable { checked_at: start, why: Unavailable::Expired };
    for expiry in [Some("2026-10-09T12:01:00Z"), Some("2026-10-09T11:00:00Z"), None, Some("soon")] {
        let ran = read(expiry)?;
        assert_eq!(ran.limits, expired, "{expiry:?}");
        assert!(ran.sent.is_empty(), "{expiry:?}");
    }
    assert!(matches!(read(Some("2026-10-09T12:01:00.001Z"))?.limits, Limits::Read { .. }));
    Ok(())
}

#[test]
fn agy_t3code_a52_api_keys_have_no_limits_to_read_and_a_missing_sign_in_sends_nothing() -> Result<(), String> {
    // LIMT:777-785.
    assert_eq!(Method::ALL.map(Google::of), [Some(Google::Account), Some(Google::Enterprise), None, None]);
    let ran = Fake { file: None, ..Fake::new() }.run()?;
    assert_eq!(ran.limits, Limits::Unavailable { checked_at: 0, why: Unavailable::SignedOut });
    assert!(ran.sent.is_empty());
    assert!(!Unavailable::SignedOut.failed());
    Ok(())
}

#[test]
fn agy_t3code_a66_acp_token_json_is_never_read_and_its_project_never_sent() -> Result<(), String> {
    // LIM:331, 393-433, 455: upstream's other token, its refresh and its `{"project"}` body.
    for google in [Google::Account, Google::Enterprise] {
        let ran = Fake { google, summary: None, ..Fake::new() }.run()?;
        assert_eq!(ran.asked, [TOKEN_PATH]);
        assert!(ran.sent.iter().all(|s| !s.url.contains("oauth2.googleapis.com")));
        assert!(ran.sent.iter().filter(|s| s.method == "POST").all(|s| s.body == Some("{}")));
    }
    Ok(())
}

// ---------------------------------------------------------------------- the windows (A54)

#[test]
fn agy_t3code_a54_untouched_resets_are_hidden_and_used_gemini_ones_kept() -> Result<(), String> {
    // LIMT:150-210, the 10:16 UTC payload.
    let fake = Fake {
        start: at("2026-10-21T10:16:04Z")?,
        summary: Some(json!({"groups": [{"buckets": [
            {"bucketId": "3p-5h", "window": "5h", "remainingFraction": 1, "resetTime": "2026-10-21T15:16:05Z"},
            {"bucketId": "3p-weekly", "window": "weekly", "remainingFraction": 1, "resetTime": "2026-10-28T10:16:05Z"},
            {"bucketId": "gemini-5h", "window": "5h", "remainingFraction": 0.848104, "resetTime": "2026-10-21T13:29:53Z",
             "description": "You have used some of your 5-hour limit, it will fully refresh in 3 hours, 13 minutes."},
            {"bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": 0.9620177, "resetTime": "2026-10-28T08:29:53Z",
             "description": "You have used some of your weekly limit, it will fully refresh in 6 days, 22 hours."},
        ]}]})),
        ..Fake::new()
    };
    let limits = fake.run()?.limits;
    let all = windows(&limits)?;
    assert_eq!(find(all, "3p-5h")?, &Window { id: "3p-5h".into(), label: "Claude & GPT (shared) · 5-hour".into(), kind: Kind::Session, used_percent: 0.0, resets_at: None, minutes: Some(300) });
    assert_eq!(find(all, "3p-weekly")?, &Window { id: "3p-weekly".into(), label: "Claude & GPT (shared) · Weekly".into(), kind: Kind::Weekly, used_percent: 0.0, resets_at: None, minutes: Some(10080) });
    assert_eq!(find(all, "gemini-5h")?.resets_at, Some(at("2026-10-21T13:29:53Z")?));
    assert_eq!(find(all, "gemini-weekly")?.resets_at, Some(at("2026-10-28T08:29:53Z")?));
    Ok(())
}

#[test]
fn agy_t3code_a54_the_reset_tolerance_counts_from_the_quota_request_after_userinfo() -> Result<(), String> {
    // LIMT:213-231.
    let fake = Fake {
        start: at("2026-10-21T10:16:02Z")?,
        authed: Some(at("2026-10-21T10:16:04Z")?),
        summary: Some(json!({"buckets": [{"bucketId": "3p-5h", "window": "5h", "remainingFraction": 1, "resetTime": "2026-10-21T15:17:03Z"}]})),
        ..Fake::new()
    };
    assert_eq!(ids_and_resets(&fake.run()?.limits)?, [("3p-5h".to_owned(), None)]);
    Ok(())
}

#[test]
fn agy_t3code_a54_resets_with_a_description_a_distant_reset_or_none_left_are_kept() -> Result<(), String> {
    // LIMT:234-283, in upstream's order: sessions, then weekly windows, each by id.
    let fake = Fake {
        start: at("2026-10-21T10:16:04Z")?,
        summary: Some(json!({"buckets": [
            {"bucketId": "described", "window": "5h", "remainingFraction": 1, "description": "Reported reset", "resetTime": "2026-10-21T15:16:04Z"},
            {"bucketId": "distant", "window": "weekly", "remainingFraction": 1, "resetTime": "2026-10-28T12:16:04Z"},
            {"bucketId": "spent", "window": "5h", "remainingFraction": 0, "resetTime": "2026-10-21T15:16:04Z"},
            {"bucketId": "overfull", "window": "5h", "remainingFraction": 1.01, "resetTime": "2026-10-21T15:16:04Z"},
            {"bucketId": "empty-description", "window": "5h", "remainingFraction": 1, "description": "", "resetTime": "2026-10-21T15:16:04Z"},
        ]})),
        ..Fake::new()
    };
    let reset = Some(at("2026-10-21T15:16:04Z")?);
    assert_eq!(
        ids_and_resets(&fake.run()?.limits)?,
        [
            ("described".to_owned(), reset),
            ("empty-description".to_owned(), reset),
            ("overfull".to_owned(), reset),
            ("spent".to_owned(), reset),
            ("distant".to_owned(), Some(at("2026-10-28T12:16:04Z")?)),
        ]
    );
    Ok(())
}

#[test]
fn agy_t3code_a54_resets_59_seconds_off_a_whole_window_are_hidden_and_61_kept() -> Result<(), String> {
    // LIMT:286-340.
    let bucket = |id: &str, window: &str, reset: &str| json!({"bucketId": id, "window": window, "remainingFraction": 1, "resetTime": reset});
    let fake = Fake {
        start: at("2026-10-21T10:16:04Z")?,
        summary: Some(json!({"buckets": [
            bucket("5h-before", "5h", "2026-10-21T15:15:05Z"),
            bucket("5h-after", "5h", "2026-10-21T15:17:05Z"),
            bucket("5h-edge", "5h", "2026-10-21T15:17:04Z"),
            bucket("weekly-after", "weekly", "2026-10-28T10:17:03Z"),
            bucket("weekly-before", "weekly", "2026-10-28T10:15:03Z"),
            bucket("weekly-edge", "weekly", "2026-10-28T10:15:04Z"),
        ]})),
        ..Fake::new()
    };
    assert_eq!(
        ids_and_resets(&fake.run()?.limits)?,
        [
            ("5h-after".to_owned(), Some(at("2026-10-21T15:17:05Z")?)),
            ("5h-before".to_owned(), None),
            ("5h-edge".to_owned(), None),
            ("weekly-after".to_owned(), None),
            ("weekly-before".to_owned(), Some(at("2026-10-28T10:15:03Z")?)),
            ("weekly-edge".to_owned(), None),
        ]
    );
    Ok(())
}

#[test]
fn agy_t3code_a54_gemini_enterprise_takes_the_figures_of_the_host_it_is_metered_on() -> Result<(), String> {
    // LIMT:343-401: even where that host's are the less used.
    let fake = Fake {
        google: Google::Enterprise,
        start: at("2026-10-21T10:16:04Z")?,
        by_host: vec![
            (
                "daily-cloudcode-pa.googleapis.com",
                Some(json!({"buckets": [
                    {"bucketId": "3p-5h", "window": "5h", "remainingFraction": 1, "resetTime": "2026-10-21T15:16:04Z"},
                    {"bucketId": "3p-weekly", "window": "weekly", "remainingFraction": 0.5, "resetTime": "2026-10-27T10:16:04Z"},
                ]})),
            ),
            (
                "cloudcode-pa.googleapis.com",
                Some(json!({"buckets": [
                    {"bucketId": "3p-5h", "window": "5h", "remainingFraction": 0.5, "resetTime": "2026-10-21T13:16:04Z"},
                    {"bucketId": "3p-weekly", "window": "weekly", "remainingFraction": 1, "resetTime": "2026-10-28T10:16:04Z"},
                ]})),
            ),
        ],
        ..Fake::new()
    };
    assert_eq!(
        windows(&fake.run()?.limits)?,
        [
            Window { id: "3p-5h".into(), label: "Claude & GPT (shared) · 5-hour".into(), kind: Kind::Session, used_percent: 50.0, resets_at: Some(at("2026-10-21T13:16:04Z")?), minutes: Some(300) },
            Window { id: "3p-weekly".into(), label: "Claude & GPT (shared) · Weekly".into(), kind: Kind::Weekly, used_percent: 0.0, resets_at: None, minutes: Some(10080) },
        ]
    );
    Ok(())
}

#[test]
fn agy_t3code_a54_model_quotas_keep_their_resets_even_a_whole_window_away() -> Result<(), String> {
    // LIMT:404-429: the untouched rule is the summary's alone.
    let fake = Fake {
        start: at("2026-10-21T10:16:04Z")?,
        summary: None,
        models: json!({"models": {"gemini-a": {
            "quotaInfo": {"remainingFraction": 1, "resetTime": "2026-10-21T15:16:04Z"},
            "weeklyQuotaInfo": {"remainingFraction": 1, "resetTime": "2026-10-28T10:16:04Z"},
        }}})
        .to_string(),
        ..Fake::new()
    };
    let limits = fake.run()?.limits;
    let got: Vec<(&str, Option<i64>, Option<i64>)> = windows(&limits)?.iter().map(|w| (w.id.as_str(), w.resets_at, w.minutes)).collect();
    assert_eq!(got, [("gemini-weekly", Some(at("2026-10-28T10:16:04Z")?), Some(10080)), ("gemini-quota", Some(at("2026-10-21T15:16:04Z")?), None)]);
    Ok(())
}

#[test]
fn agy_t3code_a54_gemini_and_the_shared_claude_and_gpt_windows_apart() -> Result<(), String> {
    // LIMT:431-456.
    let limits = Fake::new().run()?.limits;
    let all = windows(&limits)?;
    assert_eq!(all.len(), 4);
    assert!(close(find(all, "gemini-weekly")?.used_percent, 4.0) && close(find(all, "gemini-5h")?.used_percent, 9.0));
    assert_eq!(
        find(all, "3p-weekly")?,
        &Window { id: "3p-weekly".into(), label: "Claude & GPT (shared) · Weekly".into(), kind: Kind::Weekly, used_percent: 100.0, resets_at: Some(at("2026-10-10T15:28:22Z")?), minutes: Some(10080) }
    );
    let five_hours = find(all, "3p-5h")?;
    assert!(five_hours.kind == Kind::Session && five_hours.minutes == Some(300) && close(five_hours.used_percent, 56.0));
    let Limits::Read { account, .. } = &limits else { return Err("no account".into()) };
    assert!(account.len() == 64 && account.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()), "{account}");
    Ok(())
}

#[test]
fn agy_t3code_a54_windows_only_one_host_gives_are_merged_in() -> Result<(), String> {
    // LIMT:458-488: the daily host can leave Gemini out while the other gives every group.
    let fake = Fake {
        by_host: vec![(
            "daily-cloudcode-pa.googleapis.com",
            Some(json!({"groups": [{"displayName": "Claude and GPT models", "buckets": [
                {"bucketId": "3p-weekly", "window": "weekly", "remainingFraction": 0.5},
                {"bucketId": "3p-5h", "window": "5h", "remainingFraction": 0.3},
            ]}]})),
        )],
        ..Fake::new()
    };
    let limits = fake.run()?.limits;
    let all = windows(&limits)?;
    let mut ids: Vec<&str> = all.iter().map(|w| w.id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(ids, ["3p-5h", "3p-weekly", "gemini-5h", "gemini-weekly"]);
    assert_eq!(find(all, "gemini-weekly")?.label, "Gemini · Weekly");
    assert!(close(find(all, "3p-5h")?.used_percent, 70.0));
    assert_eq!(find(all, "3p-weekly")?.used_percent, 50.0);
    Ok(())
}

#[test]
fn agy_t3code_a54_a_google_account_takes_the_daily_hosts_figures() -> Result<(), String> {
    // LIMT:491-524.
    let argon = |left: f64, reset: &str| json!({"groups": [{"displayName": "Gemini 4 Argon", "buckets": [{"bucketId": "gemini-argon-wtu-weekly", "window": "weekly", "remainingFraction": left, "resetTime": reset}]}]});
    let fake = Fake {
        start: at("2026-11-07T12:00:00Z")?,
        by_host: vec![("daily-cloudcode-pa.googleapis.com", Some(argon(0.8623059, "2026-11-14T08:41:35Z"))), ("cloudcode-pa.googleapis.com", Some(argon(0.0, "2026-11-08T18:27:14Z")))],
        ..Fake::new()
    };
    let limits = fake.run()?.limits;
    let all = windows(&limits)?;
    assert_eq!(all.len(), 1);
    let w = find(all, "gemini-argon-wtu-weekly")?;
    assert!(close(w.used_percent, 13.77) && w.resets_at == Some(at("2026-11-14T08:41:35Z")?), "{w:?}");
    Ok(())
}

#[test]
fn agy_t3code_a54_argon_and_carbon_are_labelled_apart_from_gemini() -> Result<(), String> {
    // LIMT:526-558.
    let mut groups = summary().get("groups").and_then(Value::as_array).cloned().unwrap_or_default();
    groups.extend([
        json!({"displayName": "Gemini 4 Argon", "buckets": [{"bucketId": "gemini-argon-wtu-weekly", "window": "weekly", "remainingFraction": 0.6}]}),
        json!({"displayName": "Gemini 4 Carbon", "buckets": [{"bucketId": "gemini-carbon-wtu-weekly", "window": "weekly", "remainingFraction": 0.4}]}),
        json!({"displayName": " ", "buckets": [{"bucketId": "gemini-carbon-5h", "window": "5h", "remainingFraction": 0.8}]}),
    ]);
    let limits = Fake { summary: Some(json!({ "groups": groups })), ..Fake::new() }.run()?.limits;
    let all = windows(&limits)?;
    assert_eq!(find(all, "gemini-weekly")?.label, "Gemini · Weekly");
    assert_eq!(find(all, "gemini-argon-wtu-weekly")?.label, "Gemini 4 Argon · Weekly");
    assert_eq!(find(all, "gemini-carbon-wtu-weekly")?.label, "Gemini 4 Carbon · Weekly");
    assert_eq!(find(all, "gemini-carbon-5h")?.label, "Gemini Carbon · 5-hour");
    Ok(())
}

#[test]
fn agy_t3code_a54_one_hosts_windows_do_when_the_other_fails() -> Result<(), String> {
    // LIMT:560-569.
    let limits = Fake { by_host: vec![("daily-cloudcode-pa.googleapis.com", None)], ..Fake::new() }.run()?.limits;
    assert_eq!(windows(&limits)?.len(), 4);
    Ok(())
}

#[test]
fn agy_t3code_a54_model_quotas_take_the_most_used_model_and_make_up_no_window_length() -> Result<(), String> {
    // LIMT:604-631.
    let fake = Fake {
        summary: None,
        models: json!({"models": {
            "gemini-a": {"modelProvider": "MODEL_PROVIDER_GOOGLE", "quotaInfo": {"remainingFraction": 0.8, "resetTime": "2026-10-10T12:00:00Z"}},
            "gemini-b": {"modelProvider": "MODEL_PROVIDER_GOOGLE", "quotaInfo": {"remainingFraction": 0.6, "resetTime": "2026-10-10T12:00:00Z"}},
            "claude-a": {"quotaInfo": {"remainingFraction": 0.2}},
        }})
        .to_string(),
        ..Fake::new()
    };
    let limits = fake.run()?.limits;
    let all = windows(&limits)?;
    assert_eq!(all.len(), 2);
    assert_eq!(find(all, "gemini-quota")?.used_percent, 40.0);
    assert_eq!(find(all, "claude-quota")?.label, "Claude · Reported quota");
    assert!(all.iter().all(|w| w.kind == Kind::Other && w.minutes.is_none()));
    Ok(())
}

#[test]
fn agy_t3code_a54_the_most_used_model_wins_wherever_it_comes_and_a_tie_keeps_the_first() -> Result<(), String> {
    // LIM:290, 313-314: `Object.entries` walks the answer's order, and only a higher use replaces.
    let fake = Fake {
        summary: None,
        models: r#"{"models": {
            "gemini-z": {"quotaInfo": {"remainingFraction": 0.6, "resetTime": "2026-10-10T12:00:00Z"}},
            "gemini-y": {"quotaInfo": {"remainingFraction": 0.8, "resetTime": "2026-10-11T12:00:00Z"}},
            "gemini-a": {"quotaInfo": {"remainingFraction": 0.6, "resetTime": "2026-10-12T12:00:00Z"}}
        }}"#
        .to_owned(),
        ..Fake::new()
    };
    let limits = fake.run()?.limits;
    let quota = find(windows(&limits)?, "gemini-quota")?;
    assert_eq!((quota.used_percent, quota.resets_at), (40.0, Some(at("2026-10-10T12:00:00Z")?)));
    Ok(())
}

#[test]
fn agy_t3code_a54_disabled_and_fractionless_buckets_are_skipped_and_use_clamped() -> Result<(), String> {
    // LIMT:633-654.
    let fake = Fake {
        summary: Some(json!({"buckets": [
            {"bucketId": "disabled", "remainingFraction": 0, "disabled": true},
            {"bucketId": "missing", "resetTime": "2026-10-10T12:00:00Z"},
            {"bucketId": "gemini-5h", "window": "5h", "remainingFraction": 2, "resetTime": "invalid"},
        ]})),
        ..Fake::new()
    };
    assert_eq!(windows(&fake.run()?.limits)?, [Window { id: "gemini-5h".into(), label: "Gemini · 5-hour".into(), kind: Kind::Session, used_percent: 0.0, resets_at: None, minutes: Some(300) }]);
    Ok(())
}

#[test]
fn agy_t3code_a54_an_answer_off_upstreams_schema_counts_for_nothing() -> Result<(), String> {
    // LIM:57-79, 457-459: a field of another type, `null` among them, fails that host's whole answer.
    let fake = Fake {
        by_host: vec![
            ("daily-cloudcode-pa.googleapis.com", Some(json!({"buckets": [{"bucketId": "gemini-5h", "window": "5h", "remainingFraction": null}, {"bucketId": "3p-5h", "window": "5h", "remainingFraction": 0.5}]}))),
            ("cloudcode-pa.googleapis.com", Some(json!({"buckets": [{"bucketId": "3p-5h", "window": "5h", "remainingFraction": 0.25}, {"bucketId": "", "remainingFraction": 0.5}]}))),
        ],
        ..Fake::new()
    };
    let ran = fake.run()?;
    assert!(ran.sent.iter().any(|s| s.url.ends_with(":fetchAvailableModels")), "neither summary counted");
    assert_eq!(ran.limits, Limits::Unavailable { checked_at: 0, why: Unavailable::NoWindows });
    let one = Fake { by_host: vec![("daily-cloudcode-pa.googleapis.com", Some(json!({"buckets": [{"bucketId": "3p-5h", "window": "5h", "remainingFraction": "half"}]})))], ..Fake::new() }.run()?;
    assert!(close(find(windows(&one.limits)?, "3p-5h")?.used_percent, 56.0), "the other host's figures");
    Ok(())
}

// ---------------------------------------------------------------------- what's kept (A55)

fn read_at(checked_at: i64, used: f64, account: &str) -> Limits {
    let w = Window { id: "gemini-5h".into(), label: "Gemini · 5-hour".into(), kind: Kind::Session, used_percent: used, resets_at: None, minutes: Some(300) };
    Limits::Read { checked_at, windows: vec![w], account: account.into() }
}

#[test]
fn agy_t3code_a55_a_failed_read_keeps_the_last_good_one_and_a_signed_out_one_does_not() {
    // usageLimits.test.ts:139-145.
    let good = read_at(1, 40.0, "a");
    for why in [Unavailable::Expired, Unavailable::NoWindows, Unavailable::Failed] {
        assert_eq!(keep(Some(&good), Limits::Unavailable { checked_at: 2, why }), good, "{why:?}");
        assert_eq!(keep(None, Limits::Unavailable { checked_at: 2, why }), Limits::Unavailable { checked_at: 2, why });
    }
    let signed_out = Limits::Unavailable { checked_at: 2, why: Unavailable::SignedOut };
    assert_eq!(keep(Some(&good), signed_out.clone()), signed_out);
}

#[test]
fn agy_t3code_a55_a_read_older_than_what_is_kept_takes_its_windows() {
    // usageLimits.test.ts:110-137.
    let live = read_at(5, 95.0, "a");
    assert_eq!(keep(Some(&live), read_at(0, 0.0, "b")), read_at(5, 95.0, "b"));
    assert_eq!(keep(Some(&live), read_at(5, 0.0, "b")), read_at(5, 0.0, "b"));
    assert_eq!(keep(Some(&live), read_at(6, 0.0, "b")), read_at(6, 0.0, "b"));
}

#[test]
fn agy_t3code_a55_sessions_starting_share_the_one_read_under_way() -> Result<(), String> {
    // AntigravityProvider.test.ts:826-853.
    let mut reads = Reads::default();
    let first = reads.begin().ok_or("the first read starts")?;
    assert_eq!(reads.begin(), None, "a second waits on the first");
    assert_eq!(reads.good(), None);
    let limits = read_at(1, 10.0, "a");
    assert_eq!(reads.end(first, limits.clone()), Some(&limits));
    assert_eq!(reads.good(), Some(&limits));
    assert!(reads.begin().is_some(), "the next starts once it ended");
    Ok(())
}

#[test]
fn agy_t3code_a55_a_read_ending_after_a_sign_in_or_sign_out_lands_nothing() -> Result<(), String> {
    // AntigravityProvider.test.ts:800-824 and 855-890.
    let mut reads = Reads::default();
    let old = reads.begin().ok_or("a read starts")?;
    reads.interrupt();
    assert_eq!(reads.end(old, read_at(1, 10.0, "a")), None);
    assert_eq!(reads.kept(), None);

    let old = reads.begin().ok_or("a read starts")?;
    reads.interrupt();
    let new = reads.begin().ok_or("the new account's read starts")?;
    let new_limits = read_at(2, 40.0, "b");
    assert_eq!(reads.end(new, new_limits.clone()), Some(&new_limits));
    assert_eq!(reads.end(old, read_at(1, 10.0, "a")), None);
    assert_eq!(reads.kept(), Some(&new_limits));

    // What a session was given and hasn't taken is told from what the next read gives it.
    let given = reads.dropped();
    // Switching again never brings the previous account's back, even when the read fails.
    reads.interrupt();
    assert_ne!(reads.dropped(), given);
    let next = reads.begin().ok_or("a read starts")?;
    let failed = Limits::failed(3);
    assert_eq!(reads.end(next, failed.clone()), Some(&failed));
    Ok(())
}

#[test]
fn agy_t3code_a55_a_good_read_outlasts_a_failed_one_until_a_sign_out() -> Result<(), String> {
    // AntigravityProvider.test.ts:745-797.
    let mut reads = Reads::default();
    let good = read_at(1, 75.0, "a");
    let t = reads.begin().ok_or("a read starts")?;
    reads.end(t, good.clone());
    let t = reads.begin().ok_or("a read starts")?;
    assert_eq!(reads.end(t, Limits::failed(2)), Some(&good));
    reads.interrupt();
    assert_eq!(reads.kept(), None);
    let t = reads.begin().ok_or("a read starts")?;
    let signed_out = Limits::Unavailable { checked_at: 3, why: Unavailable::SignedOut };
    assert_eq!(reads.end(t, signed_out.clone()), Some(&signed_out));
    assert_eq!(reads.good(), None);
    Ok(())
}
