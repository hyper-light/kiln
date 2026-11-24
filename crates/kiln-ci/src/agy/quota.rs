//! Reading an account's usage limits from Google as t3code does (A52-A55, A66, W8). The short
//! names are the contract's (docs/research/agy-t3code/README.md): LIM is upstream's
//! `apps/server/src/provider/antigravityUsageLimits.ts`, PROV its `AntigravityProvider.ts`, and
//! LIMITS its `packages/provider-core/src/server/usageLimits.ts`.
//!
//! A [`Read`] says what to read or send next, and the kiln crate does it: agy's token from the
//! profile, or for Gemini Enterprise from the OS keyring when the profile has none (A28, W8);
//! userinfo, for the account's key; the quota summary from both hosts at once, then the models'
//! quotas when the summary has no window (A53); and the windows from their answers (A54).
//! [`Reads`] runs one read at a time and keeps the last good result (A55).

use std::time::Duration;

use serde::de::{Deserializer, Error as _, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::http::{self, Request, Trace};
use super::{Method, Os};

/// Each request's time, its answer read whole included (LIM:343-349).
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// The whole read's (LIM:485-488).
pub const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// A token expiring within this of the read's start isn't read with (LIM:376).
const EXPIRY_MARGIN_MS: i64 = 60_000;
/// An untouched bucket's reset falls within this of a whole window after its request (LIM:129-135).
const UNTOUCHED_WITHIN_MS: u64 = 60_000;
/// The summary's windows, in minutes (LIM:32-35).
const FIVE_HOURS: i64 = 5 * 60;
const WEEK: i64 = 7 * 24 * 60;

/// LIM:386.
const USERINFO_HOST: &str = "www.googleapis.com";
const USERINFO: &str = "https://www.googleapis.com/oauth2/v2/userinfo";
/// LIM:24-25.
const DAILY: &str = "daily-cloudcode-pa.googleapis.com";
const PROD: &str = "cloudcode-pa.googleapis.com";

/// A sign-in whose limits Google keeps (A52).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Google {
    /// `oauth-personal`, metered on the daily host.
    Account,
    /// `oauth-business`, Gemini Enterprise, metered on the other (LIM:26-31).
    Enterprise,
}

impl Google {
    /// The sign-in whose limits a read finds: none for an API key (LIM:353-355).
    pub fn of(method: Method) -> Option<Google> {
        match method {
            Method::OauthPersonal => Some(Google::Account),
            Method::OauthBusiness => Some(Google::Enterprise),
            Method::GeminiApiKey | Method::AgentPlatform => None,
        }
    }

    /// The quota hosts, the one whose figures win first (LIM:28-31, 464-468).
    fn hosts(self) -> [&'static str; 2] {
        match self {
            Google::Account => [DAILY, PROD],
            Google::Enterprise => [PROD, DAILY],
        }
    }
}

/// What kind of window it is, in the order windows are listed (LIMITS:7-12).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Kind {
    Session,
    Weekly,
    Other,
}

/// One window of the account's limits (LIM:103-122).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Window {
    /// The bucket's id; from the models' quotas, the family's with `-quota` or `-weekly`.
    pub id: String,
    /// "Gemini · 5-hour", "Claude & GPT (shared) · Weekly".
    pub label: String,
    pub kind: Kind,
    /// How much is used, 0-100.
    pub used_percent: f64,
    /// Unix ms it starts over, where Google said and the bucket was used.
    pub resets_at: Option<i64>,
    /// Its length in minutes, where known.
    pub minutes: Option<i64>,
}

/// Why a read has no window to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Unavailable {
    /// agy keeps no sign-in (LIM:368-374).
    SignedOut,
    /// agy's sign-in expires within the minute; its next turn renews it (LIM:376-383).
    Expired,
    /// Google gave no window (LIM:476-482).
    NoWindows,
    /// The token couldn't be read, or the read ran out of its time (LIM:485-496).
    Failed,
}

impl Unavailable {
    /// Upstream's `probeFailed`, after which the last good result stays; `SignedOut` is its
    /// `unsupported` (LIM:370-381, 477-480, 490-493).
    pub fn failed(self) -> bool {
        self != Unavailable::SignedOut
    }
}

/// What a read found (LIM:476-483).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Limits {
    /// The windows, listed as upstream lists them (LIMITS:18-33), and the account they are
    /// Google's figures for: a hash of its Google id, else of agy's token (LIM:245-247, 385-392).
    Read { checked_at: i64, windows: Vec<Window>, account: String },
    Unavailable { checked_at: i64, why: Unavailable },
}

impl Limits {
    /// A read that failed at `now` (LIM:488-495).
    pub fn failed(now: i64) -> Limits {
        Limits::Unavailable { checked_at: now, why: Unavailable::Failed }
    }
}

/// What's kept once a read ends (PROV:274-280; LIMITS:113-131): a failed read leaves the good
/// result kept, and a good read older than the good result kept takes that result's windows.
pub fn keep(kept: Option<&Limits>, read: Limits) -> Limits {
    match (kept, read) {
        (Some(good @ Limits::Read { .. }), Limits::Unavailable { why, .. }) if why.failed() => good.clone(),
        (Some(Limits::Read { checked_at: kept_at, windows, .. }), Limits::Read { checked_at, account, .. }) if *kept_at > checked_at => {
            Limits::Read { checked_at: *kept_at, windows: windows.clone(), account }
        }
        (_, read) => read,
    }
}

/// An account's reads (A55; PROV:264-303): one at a time, a sign-in or sign-out drops the one under
/// way and what's kept, and a read that ends keeps its result as [`keep`] says.
#[derive(Debug, Default)]
pub struct Reads {
    under_way: Option<u64>,
    started: u64,
    kept: Option<Limits>,
    dropped: u64,
}

impl Reads {
    /// What a session starting takes without a read: a good result (PROV:459).
    pub fn good(&self) -> Option<&Limits> {
        self.kept.as_ref().filter(|l| matches!(l, Limits::Read { .. }))
    }

    /// What's kept.
    pub fn kept(&self) -> Option<&Limits> {
        self.kept.as_ref()
    }

    /// A read may start: its ticket, or None while another is under way (PROV:270-298).
    pub fn begin(&mut self) -> Option<u64> {
        if self.under_way.is_some() {
            return None;
        }
        self.started = self.started.wrapping_add(1);
        self.under_way = Some(self.started);
        self.under_way
    }

    /// The read with `ticket` ended with `read`: what's kept now, or None when a sign-in or
    /// sign-out dropped it.
    pub fn end(&mut self, ticket: u64, read: Limits) -> Option<&Limits> {
        if self.under_way != Some(ticket) {
            return None;
        }
        self.under_way = None;
        self.kept = Some(keep(self.kept.as_ref(), read));
        self.kept.as_ref()
    }

    /// A sign-in or sign-out, or agy asking for one: the account may be another now (PROV:300-303,
    /// 507-531, 573-591).
    pub fn interrupt(&mut self) {
        self.under_way = None;
        self.kept = None;
        self.dropped += 1;
    }

    /// How often it was interrupted: what a session was given before the last time isn't the account's.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }
}

/// The trace a read's requests run in (A56), drawn by the caller: its id, and the spans upstream's
/// tracer opens for them. Userinfo runs in the read's own, and each round of quota requests in its
/// own `AntigravityUsageProbe.fetchWindows` (LIM:436).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spans {
    pub trace: String,
    pub read: String,
    pub summary: String,
    pub models: String,
}

/// One request a read sends (A53).
#[derive(Clone, PartialEq, Eq)]
pub struct Call {
    pub url: String,
    host: &'static str,
    quota: bool,
    token: String,
    trace: String,
    parent: String,
}

impl std::fmt::Debug for Call {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Call").field("method", &self.method()).field("url", &self.url).field("parent", &self.parent).finish_non_exhaustive()
    }
}

impl Call {
    pub fn method(&self) -> &'static str {
        if self.quota { "POST" } else { "GET" }
    }

    /// The quota requests' `{}` (LIM:455).
    pub fn body(&self) -> Option<&'static str> {
        self.quota.then_some("{}")
    }

    /// Its head in wire order (A56), with `span` its own span's id.
    pub fn headers(&self, user_agent: &str, span: &str) -> Vec<(&'static str, String)> {
        let trace = Trace { trace: self.trace.clone(), parent: self.parent.clone(), span: span.to_owned() };
        let request = match self.body() {
            Some(body) => Request::Quota { token: &self.token, body_len: body.len() },
            None => Request::Userinfo { token: &self.token },
        };
        http::headers(request, self.host, user_agent, &trace)
    }
}

/// What to do next for a read.
#[derive(Debug)]
pub enum Step {
    /// Read this file and give its text to [`Read::file`]: agy's token (A28).
    File(String),
    /// Read the OS keyring's `gemini`/`antigravity` entry and give it to [`Read::keyring`] (W8).
    Keyring,
    /// Send these at once, and give their answers to [`Read::answers`] in the same order.
    Send(Vec<Call>),
    /// The read is over.
    Done(Limits),
}

/// One read of an account's limits (LIM:350-484), its token read from the profile: kiln ignores
/// `acp_token.json` (A66).
pub struct Read {
    google: Google,
    spans: Spans,
    started: i64,
    at: At,
}

enum At {
    File,
    Keyring,
    Userinfo(Token),
    Summary { token: Token, account: String, sent: i64 },
    Models { account: String },
    Done,
}

impl Read {
    /// A read of `google`'s limits from the profile at `profile`, started at `now` (Unix ms).
    pub fn start(os: Os, profile: &str, google: Google, spans: Spans, now: i64) -> (Read, Step) {
        let path = os.join(profile, &["antigravity-acp", "antigravity-oauth-token"]);
        (Read { google, spans, started: now, at: At::File }, Step::File(path))
    }

    /// The token file's text, or None where there's none. Gemini Enterprise then reads the
    /// keyring, and a Google account never does: its profile's sign-in is its own (LIM:360-367).
    pub fn file(&mut self, text: Option<String>, now: i64) -> Step {
        if !matches!(self.at, At::File) {
            return self.done(Limits::failed(now));
        }
        if text.is_none() && self.google == Google::Enterprise {
            self.at = At::Keyring;
            return Step::Keyring;
        }
        self.token(text, now)
    }

    /// The keyring entry's bytes, or None where there's none (W8).
    pub fn keyring(&mut self, secret: Option<Vec<u8>>, now: i64) -> Step {
        if !matches!(self.at, At::Keyring) {
            return self.done(Limits::failed(now));
        }
        match secret.map(|s| keyring_text(&s)) {
            None => self.token(None, now),
            Some(Some(text)) => self.token(Some(text), now),
            Some(None) => self.done(Limits::failed(now)),
        }
    }

    /// The answers to the calls the last step sent, in their order: each one's body where it
    /// answered 2xx within [`REQUEST_TIMEOUT`], else None.
    pub fn answers(&mut self, answers: &[Option<Vec<u8>>], now: i64) -> Step {
        match std::mem::replace(&mut self.at, At::Done) {
            At::Userinfo(token) => {
                let account = account_key(answers.first().and_then(Option::as_deref), &token);
                let calls = self.round(&token, "retrieveUserQuotaSummary", &self.spans.summary);
                self.at = At::Summary { token, account, sent: now };
                Step::Send(calls)
            }
            At::Summary { token, account, sent } => {
                let windows = merged(answers.iter().map(|a| a.as_deref().and_then(|body| summary_windows(body, sent))));
                if !windows.is_empty() {
                    return self.done(Limits::Read { checked_at: self.started, windows, account });
                }
                let calls = self.round(&token, "fetchAvailableModels", &self.spans.models);
                self.at = At::Models { account };
                Step::Send(calls)
            }
            At::Models { account } => {
                let windows = merged(answers.iter().map(|a| a.as_deref().and_then(model_windows)));
                if windows.is_empty() {
                    return self.done(Limits::Unavailable { checked_at: self.started, why: Unavailable::NoWindows });
                }
                self.done(Limits::Read { checked_at: self.started, windows, account })
            }
            At::File | At::Keyring | At::Done => self.done(Limits::failed(now)),
        }
    }

    fn token(&mut self, text: Option<String>, now: i64) -> Step {
        let Some(text) = text else {
            return self.done(Limits::Unavailable { checked_at: self.started, why: Unavailable::SignedOut });
        };
        let Some(token) = Token::parse(&text) else {
            return self.done(Limits::failed(now));
        };
        if !token.fresh(self.started) {
            return self.done(Limits::Unavailable { checked_at: self.started, why: Unavailable::Expired });
        }
        let call = Call { url: USERINFO.to_owned(), host: USERINFO_HOST, quota: false, token: token.access.clone(), trace: self.spans.trace.clone(), parent: self.spans.read.clone() };
        self.at = At::Userinfo(token);
        Step::Send(vec![call])
    }

    /// One `fetchWindows`: `operation` asked of both hosts at once (LIM:436-469).
    fn round(&self, token: &Token, operation: &str, parent: &str) -> Vec<Call> {
        let call = |host: &'static str| Call {
            url: format!("https://{host}/v1internal:{operation}"),
            host,
            quota: true,
            token: token.access.clone(),
            trace: self.spans.trace.clone(),
            parent: parent.to_owned(),
        };
        self.google.hosts().into_iter().map(call).collect()
    }

    fn done(&mut self, limits: Limits) -> Step {
        self.at = At::Done;
        Step::Done(limits)
    }
}

/// agy's sign-in as it keeps it, in its profile's file or the keyring (A28; LIM:43-51).
struct Token {
    access: String,
    refresh: Option<String>,
    expiry: Option<String>,
}

impl Token {
    fn parse(text: &str) -> Option<Token> {
        #[derive(Deserialize)]
        struct Stored {
            token: Fields,
        }
        #[derive(Deserialize)]
        struct Fields {
            #[serde(deserialize_with = "non_empty")]
            access_token: String,
            #[serde(default, deserialize_with = "present")]
            refresh_token: Option<String>,
            #[serde(default, deserialize_with = "present")]
            expiry: Option<String>,
        }
        let t = serde_json::from_str::<Stored>(text).ok()?.token;
        Some(Token { access: t.access_token, refresh: t.refresh_token, expiry: t.expiry })
    }

    /// Whether it outlives the minute after `now` (A52; LIM:376): one without an expiry doesn't.
    fn fresh(&self, now: i64) -> bool {
        self.expiry.as_deref().and_then(ms).is_some_and(|at| at > now.saturating_add(EXPIRY_MARGIN_MS))
    }
}

/// The keyring entry's text (W8; LIM:147-158): go-keyring prefixes it and encodes it, as base64 or as
/// hex, on macOS. None where the encoding doesn't decode.
pub fn keyring_text(secret: &[u8]) -> Option<String> {
    use base64::Engine as _;
    const BASE64: base64::engine::GeneralPurpose = base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::GeneralPurposeConfig::new().with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent),
    );
    let text = String::from_utf8_lossy(secret);
    let bytes = if let Some(b64) = text.strip_prefix("go-keyring-base64:") {
        BASE64.decode(b64).ok()?
    } else if let Some(hex) = text.strip_prefix("go-keyring-encoded:") {
        unhex(hex)?
    } else {
        return Some(text.into_owned());
    };
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    let (pairs, rest) = text.as_bytes().as_chunks::<2>();
    if !rest.is_empty() {
        return None;
    }
    let nibble = |d: u8| char::from(d).to_digit(16).and_then(|n| u8::try_from(n).ok());
    pairs.iter().map(|&[high, low]| Some((nibble(high)? << 4) | nibble(low)?)).collect()
}

/// The account's key (LIM:245-247, 385-392): its Google id's hash where userinfo answered with one,
/// which names it alike from every sign-in; else agy's token's.
fn account_key(userinfo: Option<&[u8]>, token: &Token) -> String {
    #[derive(Deserialize)]
    struct UserInfo {
        #[serde(deserialize_with = "non_empty")]
        id: String,
    }
    match userinfo.and_then(|body| serde_json::from_slice::<UserInfo>(body).ok()) {
        Some(info) => sha256_hex(&format!("google-account\0{}", info.id)),
        None => sha256_hex(&format!("antigravity-cli\0{}", token.refresh.as_deref().filter(|r| !r.is_empty()).unwrap_or(&token.access))),
    }
}

fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// Unix ms of a time as Google writes them (RFC 3339), which `Date.parse` reads alike.
fn ms(text: &str) -> Option<i64> {
    text.parse::<jiff::Timestamp>().ok().map(|t| t.as_millisecond())
}

/// The windows of both hosts' answers, the first host's winning each window and the other's only
/// adding those it lacks (LIM:464-468), listed by kind and then id (LIMITS:18-26). Upstream
/// compares ids with `localeCompare`, which orders Google's (lowercase letters, digits, hyphens)
/// as their bytes do.
fn merged(per_host: impl Iterator<Item = Option<Vec<Window>>>) -> Vec<Window> {
    let mut out: Vec<Window> = Vec::new();
    for window in per_host.flatten().flatten() {
        if !out.iter().any(|w| w.id == window.id) {
            out.push(window);
        }
    }
    out.sort_by(|a, b| a.kind.cmp(&b.kind).then_with(|| a.id.cmp(&b.id)));
    out
}

/// A window, where its fraction left is a number (LIM:103-122).
fn window(id: String, label: String, kind: Kind, minutes: Option<i64>, left: Option<f64>, reset: Option<&str>) -> Option<Window> {
    let left = left.filter(|f| f.is_finite())?;
    Some(Window { id, label, kind, used_percent: (1.0 - left.clamp(0.0, 1.0)) * 100.0, resets_at: reset.and_then(ms), minutes })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Bucket {
    #[serde(deserialize_with = "non_empty")]
    bucket_id: String,
    #[serde(default, deserialize_with = "present")]
    remaining_fraction: Option<f64>,
    #[serde(default, deserialize_with = "present")]
    reset_time: Option<String>,
    #[serde(default, deserialize_with = "present")]
    window: Option<String>,
    #[serde(default, deserialize_with = "present")]
    display_name: Option<String>,
    #[serde(default, deserialize_with = "present")]
    description: Option<String>,
    #[serde(default, deserialize_with = "present")]
    disabled: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Group {
    #[serde(default, deserialize_with = "present")]
    display_name: Option<String>,
    #[serde(default, deserialize_with = "present")]
    buckets: Option<Vec<Bucket>>,
}

/// A `retrieveUserQuotaSummary` answer's windows, its request sent at `requested_at` (LIM:249-285).
fn summary_windows(body: &[u8], requested_at: i64) -> Option<Vec<Window>> {
    #[derive(Deserialize)]
    struct Summary {
        #[serde(default, deserialize_with = "present")]
        groups: Option<Vec<Group>>,
        #[serde(default, deserialize_with = "present")]
        buckets: Option<Vec<Bucket>>,
    }
    let summary = serde_json::from_slice::<Summary>(body).ok()?;
    let groups = match summary.groups {
        Some(groups) if groups.iter().any(|g| g.buckets.as_ref().is_some_and(|b| !b.is_empty())) => groups,
        _ => vec![Group { display_name: None, buckets: summary.buckets }],
    };
    let mut windows: Vec<Window> = Vec::new();
    for group in groups {
        let named = group.display_name.as_deref().map(str::trim).filter(|n| !n.is_empty());
        for bucket in group.buckets.unwrap_or_default() {
            if bucket.disabled == Some(true) {
                continue;
            }
            let id = bucket.bucket_id.as_str();
            // Argon and Carbon are metered apart from the default Gemini buckets.
            let family = if id.starts_with("gemini-argon-") {
                named.unwrap_or("Gemini Argon")
            } else if id.starts_with("gemini-carbon-") {
                named.unwrap_or("Gemini Carbon")
            } else if id.starts_with("gemini-") {
                "Gemini"
            } else if id.starts_with("3p-") {
                "Claude & GPT (shared)"
            } else {
                named.unwrap_or(id)
            };
            let (kind, name, minutes) = match bucket.window.as_deref() {
                Some("weekly") => (Kind::Weekly, "Weekly", Some(WEEK)),
                Some("5h") => (Kind::Session, "5-hour", Some(FIVE_HOURS)),
                _ => (Kind::Other, bucket.display_name.as_deref().map(str::trim).filter(|n| !n.is_empty()).unwrap_or("Quota"), None),
            };
            let reset = summary_reset(&bucket, minutes, requested_at);
            if let Some(w) = window(bucket.bucket_id.clone(), format!("{family} · {name}"), kind, minutes, bucket.remaining_fraction, reset) {
                match windows.iter_mut().find(|o| o.id == w.id) {
                    Some(o) => *o = w,
                    None => windows.push(w),
                }
            }
        }
    }
    Some(windows)
}

/// A bucket's reset, but none for an untouched one, which reports a whole window from the request
/// (LIM:124-137).
fn summary_reset(bucket: &Bucket, minutes: Option<i64>, requested_at: i64) -> Option<&str> {
    let whole = |m: i64| m.saturating_mul(60_000);
    let untouched = bucket.remaining_fraction == Some(1.0)
        && bucket.description.is_none()
        && minutes.is_some_and(|m| bucket.reset_time.as_deref().and_then(ms).is_some_and(|r| r.saturating_sub(requested_at).abs_diff(whole(m)) <= UNTOUCHED_WITHIN_MS));
    if untouched { None } else { bucket.reset_time.as_deref() }
}

/// A `fetchAvailableModels` answer's windows, by family; within it the most used of a family's
/// models wins. Older accounts give no window length, and none is made up (LIM:287-318).
fn model_windows(body: &[u8]) -> Option<Vec<Window>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Quota {
        #[serde(default, deserialize_with = "present")]
        remaining_fraction: Option<f64>,
        #[serde(default, deserialize_with = "present")]
        reset_time: Option<String>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Model {
        #[serde(default, deserialize_with = "present")]
        model_provider: Option<String>,
        #[serde(default, deserialize_with = "present")]
        quota_info: Option<Quota>,
        #[serde(default, deserialize_with = "present")]
        weekly_quota_info: Option<Quota>,
    }
    #[derive(Deserialize)]
    struct Models {
        models: InOrder<Model>,
    }
    let models = serde_json::from_slice::<Models>(body).ok()?;
    let mut windows: Vec<Window> = Vec::new();
    for (id, model) in models.models.0 {
        let provider = model.model_provider.as_deref();
        let family = if provider == Some("MODEL_PROVIDER_GOOGLE") || id.starts_with("gemini-") {
            "Gemini"
        } else if provider == Some("MODEL_PROVIDER_ANTHROPIC") || id.starts_with("claude-") {
            "Claude"
        } else if provider == Some("MODEL_PROVIDER_OPENAI") || id.starts_with("gpt-") {
            "GPT"
        } else {
            continue;
        };
        for (weekly, quota) in [(false, model.quota_info), (true, model.weekly_quota_info)] {
            let Some(quota) = quota else { continue };
            let (suffix, name, kind, minutes) = if weekly { ("weekly", "Weekly", Kind::Weekly, Some(WEEK)) } else { ("quota", "Reported quota", Kind::Other, None) };
            let Some(w) = window(format!("{}-{suffix}", family.to_lowercase()), format!("{family} · {name}"), kind, minutes, quota.remaining_fraction, quota.reset_time.as_deref()) else {
                continue;
            };
            match windows.iter_mut().find(|o| o.id == w.id) {
                Some(o) if w.used_percent > o.used_percent => *o = w,
                Some(_) => {}
                None => windows.push(w),
            }
        }
    }
    Some(windows)
}

/// An optional field as upstream's schemas take one (`Schema.optional`): absent, or of its type.
/// A `null` is neither, and fails the whole answer as it does upstream (LIM:37-89).
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// `Schema.NonEmptyString`.
fn non_empty<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let s = String::deserialize(d)?;
    if s.is_empty() {
        return Err(D::Error::custom("an empty string"));
    }
    Ok(s)
}

/// A JSON object's entries in the answer's order, as `Object.entries` walks them (LIM:290).
struct InOrder<T>(Vec<(String, T)>);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for InOrder<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Entries<T>(std::marker::PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for Entries<T> {
            type Value = InOrder<T>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<InOrder<T>, A::Error> {
                let mut entries = Vec::new();
                while let Some(entry) = map.next_entry()? {
                    entries.push(entry);
                }
                Ok(InOrder(entries))
            }
        }
        d.deserialize_map(Entries(std::marker::PhantomData))
    }
}

#[cfg(test)]
mod tests;
