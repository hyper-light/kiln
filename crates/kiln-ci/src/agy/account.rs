//! Signing an account in and out (A26-A30), as t3code's `AntigravityAuth.ts` (AUTH), `antigravityCallback.ts` (CB) and
//! `AntigravityProvider.ts` (PROV) do: the sign-in as a person follows it, the answers it takes, what it runs and in
//! what order, and whether the account is signed in. The kiln crate runs the processes and keeps the files. Upstream
//! keeps a sign-in to the client that began it; kiln's people share theirs.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::Method;
use super::helper::Failure;
use super::launch::Auth;
use super::wire::link::{self, Kind, Link, Url, form_pairs};
use super::wire::{is_space, js_len, trim};

/// A sign-in's whole time, its processes' and its catalog's included (AUTH:34, 376-389).
pub const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(300);
/// A sign-out's (AUTH:624-627).
pub const SIGN_OUT_TIMEOUT: Duration = Duration::from_secs(90);
/// A catalog refresh's (DRV:679-680).
pub const REFRESH_TIMEOUT: Duration = Duration::from_secs(90);
/// A redirect's delivery to agy (CB:102-103).
pub const FORWARD_TIMEOUT: Duration = Duration::from_secs(10);

/// A helper that hasn't answered `initialize`, and one that has but gave no link, are said so after these (AUTH:35-39).
const STARTUP_HINT_MS: i64 = 90_000;
const NO_RESPONSE_HINT_MS: i64 = 30_000;

/// Upstream's prefixes are `t3-antigravity-login-` and `t3-antigravity-setup-` (DRV:382, 429).
pub const LOGIN_CWD_PREFIX: &str = "kiln-antigravity-login-";
pub const SETUP_CWD_PREFIX: &str = "kiln-antigravity-setup-";

/// The method's name for a person (AUTHSUP:112-123).
pub fn label(method: Method) -> &'static str {
    match method {
        Method::OauthPersonal => "Google account",
        Method::OauthBusiness => "Gemini Enterprise",
        Method::GeminiApiKey => "Gemini API key",
        Method::AgentPlatform => "Agent Platform",
    }
}

/// Whether it signs in on a page of Google's (AUTHSUP:108-110).
pub fn uses_browser(method: Method) -> bool {
    matches!(method, Method::OauthPersonal | Method::OauthBusiness)
}

// ------------------------------------------------------------------------------- how it signs in

/// How the account signs in, as kiln keeps it on its machine, outside the profile (A28). A key reaches agy through its
/// environment alone (A5).
#[derive(Clone, PartialEq, Eq)]
pub struct Kept {
    pub method: Method,
    key: String,
    project: String,
    location: String,
}

impl Default for Kept {
    /// A Google account (AUTHSUP:101-106).
    fn default() -> Kept {
        Kept { method: Method::OauthPersonal, key: String::new(), project: String::new(), location: String::new() }
    }
}

impl std::fmt::Debug for Kept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Kept").field("method", &self.method).field("project", &self.project).field("location", &self.location).finish_non_exhaustive()
    }
}

impl Kept {
    /// `method` with what it takes of `key`, `project` and `location`: a key, a GCP project and location, or both.
    pub fn new(method: Method, key: &str, project: &str, location: &str) -> Kept {
        let takes_key = matches!(method, Method::GeminiApiKey | Method::AgentPlatform);
        let takes_gcp = matches!(method, Method::OauthBusiness | Method::AgentPlatform);
        let given = |takes: bool, v: &str| if takes { trim(v).to_owned() } else { String::new() };
        Kept { method, key: given(takes_key, key), project: given(takes_gcp, project), location: given(takes_gcp, location) }
    }

    /// As a launch takes it.
    pub fn auth(&self) -> Auth<'_> {
        Auth { method: self.method, key: &self.key, project: &self.project, location: &self.location }
    }

    pub fn project(&self) -> Option<&str> {
        Some(self.project.as_str()).filter(|p| !p.is_empty())
    }

    /// Its file's text.
    pub fn text(&self) -> String {
        json!({"method": self.method.id(), "key": self.key, "project": self.project, "location": self.location}).to_string()
    }

    /// Read back; a Google account where there's no file, or it isn't one of kiln's.
    pub fn read(text: Option<&str>) -> Kept {
        let value = text.and_then(|t| serde_json::from_str::<Value>(t).ok());
        let field = |name: &str| value.as_ref().and_then(|v| v.get(name)).and_then(Value::as_str).unwrap_or_default();
        Method::parse(field("method")).map(|method| Kept::new(method, field("key"), field("project"), field("location"))).unwrap_or_default()
    }
}

// -------------------------------------------------------------------------- signed in or not (A29)

/// Whether the account is signed in, as its starts say: kiln never starts agy to check (A11, A29; DRV:540-577).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignedIn {
    /// Nothing has started yet.
    #[default]
    Unknown,
    Yes,
    No,
}

/// When a process of the account's started, among the account's sign-outs. By default before this kiln did, which took
/// it over.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Since(Option<u64>);

/// What a start, a sign-in or a sign-out says of the account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Said {
    /// A session opened, a helper's included, in a process that started then (PROV:405-457).
    Started(Since),
    /// A sign-in opened its session: the account may be another (PROV:573-589).
    SignedIn,
    /// agy asked for a sign-in (A25; DRV:366-373, 690-692).
    NeedsSignIn,
    /// agy signed out (A30).
    SignedOut,
}

/// What went with the account as it was: its models, their thinking levels with them, and its usage limits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Gone {
    pub models: bool,
    pub limits: bool,
}

impl Said {
    fn takes(self) -> Gone {
        match self {
            Said::Started(_) => Gone::default(),
            Said::SignedIn => Gone { models: false, limits: true },
            Said::NeedsSignIn | Said::SignedOut => Gone { models: true, limits: true },
        }
    }
}

/// What a helper opens its session for (AUTH:331-372; DRV:663-678).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Errand {
    SignIn { takes_links: bool },
    Refresh,
}

/// What a helper that failed says of the account, its session `opened` first or not. An A25 error is a sign-in lost: of a
/// start, but not where a sign-in takes agy's links (DRV:366-373), and anywhere in a refresh (DRV:690-692).
pub fn lost(errand: Errand, failure: &Failure, opened: bool) -> Option<Said> {
    let counts = match errand {
        Errand::SignIn { takes_links } => !takes_links && !opened,
        Errand::Refresh => true,
    };
    (counts && failure.needs_sign_in()).then_some(Said::NeedsSignIn)
}

/// How often the account's models and its limits had gone when a session last looked.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Seen {
    models: u64,
    limits: u64,
}

/// The account as kiln has heard of it, from when it started (PROV:158-161, 235-238).
#[derive(Debug, Default)]
pub struct Standing {
    signed_in: Option<SignedIn>,
    sign_outs: u64,
    went: Seen,
}

impl Standing {
    /// A process of the account's starts now.
    pub fn since(&self) -> Since {
        Since(Some(self.sign_outs))
    }

    /// As it was heard here; none before anything was.
    pub fn signed_in(&self) -> Option<SignedIn> {
        self.signed_in
    }

    /// What went with `what` (PROV:508-538, 573-591); none where it doesn't count: a start that ends after a sign-out
    /// (PROV:411-421), and one that the kiln before heard, whose word of the account was kept.
    pub fn hears(&mut self, what: Said) -> Option<Gone> {
        match what {
            Said::Started(since) if since != self.since() => return None,
            Said::Started(_) => self.signed_in = Some(SignedIn::Yes),
            Said::SignedIn => {}
            Said::NeedsSignIn => self.signed_in = Some(SignedIn::No),
            Said::SignedOut => {
                self.signed_in = Some(SignedIn::No);
                self.sign_outs += 1;
            }
        }
        let gone = what.takes();
        self.went.models += u64::from(gone.models);
        self.went.limits += u64::from(gone.limits);
        Some(gone)
    }

    /// As a session looks at it now.
    pub fn seen(&self) -> Seen {
        self.went
    }

    /// What has gone since a session looked.
    pub fn gone(&self, seen: Seen) -> Gone {
        Gone { models: self.went.models != seen.models, limits: self.went.limits != seen.limits }
    }

    /// Whether the models a session lists are the account's: only while it's signed in (PROV:462-471).
    pub fn lists_models(&self) -> bool {
        self.signed_in == Some(SignedIn::Yes)
    }

    /// As it was kept past a restart ([`SignedIn::recorded`]), where nothing has been heard since (PROV:332-333).
    pub fn restore(&mut self, kept: SignedIn) -> SignedIn {
        if self.signed_in.is_none() && kept != SignedIn::Unknown {
            self.signed_in = Some(kept);
        }
        self.signed_in.unwrap_or(kept)
    }
}

/// What's kept of it past a restart, with the method it signed in with.
#[derive(Deserialize)]
struct Record {
    signed_in: SignedIn,
    method: String,
}

impl SignedIn {
    pub fn known(self) -> Option<bool> {
        match self {
            SignedIn::Unknown => None,
            SignedIn::Yes => Some(true),
            SignedIn::No => Some(false),
        }
    }

    /// Its file's text, for an account that signs in with `method` (`provider/providerStatusCache.ts:77-95`).
    pub fn record(self, method: Method) -> String {
        json!({"signed_in": self, "method": method.id()}).to_string()
    }

    /// Its file read back, for one that signs in with `method` now: it says nothing of another method's account, no file
    /// that can't be read says anything, and none is signed in where agy isn't `installed`
    /// (`provider/ProviderRegistry.ts:302-323`; `provider/providerStatusCache.ts:108-133`).
    pub fn recorded(text: Option<&str>, method: Method, installed: bool) -> SignedIn {
        match text.and_then(|t| serde_json::from_str::<Record>(t).ok()) {
            Some(kept) if kept.method == method.id() && (installed || kept.signed_in != SignedIn::Yes) => kept.signed_in,
            _ => SignedIn::Unknown,
        }
    }

    /// What a person reads of it, where it isn't signed in (PROV:50-52, 201-208).
    pub fn words(self, method: Method) -> Option<String> {
        match (self, uses_browser(method)) {
            (SignedIn::Yes, _) => None,
            (SignedIn::Unknown, true) => Some("Antigravity is installed. Google account access is not checked yet.".to_owned()),
            (SignedIn::Unknown, false) => Some(format!("Antigravity is installed. Connect with {} to load models.", label(method))),
            (SignedIn::No, true) => Some("Sign in with Google to use Antigravity.".to_owned()),
            (SignedIn::No, false) => Some(format!("Connect with {} to use Antigravity and load models.", label(method))),
        }
    }
}

// ------------------------------------------------------------------------ links and their answers

/// A line of `--login`'s stdout that is its link, once trimmed; the others are passed over, and stderr is read and
/// ignored (A26; DRV:463-474).
pub fn login_link(line: &str) -> Option<&str> {
    let line = trim(line);
    line.starts_with("https://accounts.google.com/").then_some(line)
}

/// What `agy acp --login` reads after its link: the code its page shows, or that page's URL, whole, which has to
/// answer this sign-in (A26; AUTHSUP:619-644).
pub fn login_response(link: &Link, answer: &str) -> Option<String> {
    let value = trim(answer);
    let bare = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '~' | '-');
    if (1..=2048).contains(&value.len()) && value.chars().all(bare) {
        return Some(value.to_owned());
    }
    if js_len(value) > link::MAX_URL || value.chars().any(is_space) {
        return None;
    }
    let url = Url::parse(value)?;
    let port = url.port.map(|p| format!(":{p}")).unwrap_or_default();
    let at = format!("{}://{}{port}{}", url.scheme, url.host, url.path);
    let params = form_pairs(url.query.unwrap_or(""));
    let answers = at == link.redirect && only(&params, "state") == Some(link.state.as_str()) && only(&params, "code").is_some_and(|c| !c.is_empty());
    answers.then(|| value.to_owned())
}

/// The one value of `name`, none where there are none or several.
fn only<'p>(params: &'p [(String, String)], name: &str) -> Option<&'p str> {
    let mut values = params.iter().filter(|(n, _)| n == name).map(|(_, v)| v.as_str());
    values.next().filter(|_| values.next().is_none())
}

/// A redirect a person pasted, to forward to agy on its machine's loopback (A27).
#[derive(Clone, PartialEq, Eq)]
pub struct Callback {
    pub port: u16,
    target: String,
}

impl std::fmt::Debug for Callback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Callback").field("port", &self.port).finish_non_exhaustive()
    }
}

impl Callback {
    /// The one request, on a connection of its own to 127.0.0.1, as Node's `http.request` writes it with
    /// `agent: false` (CB:76-84; measured on Node 24.21.0 against a local listener).
    pub fn request(&self) -> String {
        format!("GET {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n", self.target, self.port)
    }
}

/// Whether agy took a forwarded redirect, which only means it arrived: a 2xx, its body read to its end (CB:86-93).
/// None while `answer`, what agy has answered so far, goes on. `closed`: the connection ended.
pub fn taken(answer: &[u8], closed: bool) -> Option<bool> {
    let cut = closed.then_some(false);
    let Some(end) = answer.windows(4).position(|w| w == b"\r\n\r\n") else { return cut };
    let (head, body) = answer.split_at_checked(end.saturating_add(4))?;
    let head = String::from_utf8_lossy(head);
    let mut lines = head.split("\r\n");
    let Some(status) = lines.next().and_then(|l| l.split(' ').nth(1)?.parse::<u16>().ok()) else { return Some(false) };
    let field = |name: &str| lines.clone().find_map(|l| l.split_once(':').filter(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.trim()));
    let whole = match (field("transfer-encoding"), field("content-length").and_then(|v| v.parse::<usize>().ok())) {
        (Some(_), _) => body.ends_with(b"0\r\n\r\n"),
        (None, Some(length)) => body.len() >= length,
        (None, None) => closed || status == 204,
    };
    if whole { Some((200..300).contains(&status)) } else { cut }
}

/// Why a pasted redirect isn't forwarded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadCallback {
    TooLong,
    NotAUrl,
    Foreign,
    NotOneResponse,
    NotGoogles,
}

impl BadCallback {
    pub fn words(self) -> &'static str {
        match self {
            BadCallback::TooLong => "The sign-in response URL is too long.",
            BadCallback::NotAUrl => "Paste the complete redirect URL from the Google sign-in page.",
            BadCallback::Foreign => "This redirect URL does not belong to the current sign-in.",
            BadCallback::NotOneResponse => "The redirect URL must contain one Google sign-in response.",
            BadCallback::NotGoogles => "The redirect URL is not a Google sign-in response.",
        }
    }
}

/// The redirect `pasted` as `link`'s answer (A27; CB:12-62). An `error` redirect is forwarded too.
pub fn callback(link: &Link, pasted: &str) -> Result<Callback, BadCallback> {
    if js_len(pasted) > link::MAX_URL {
        return Err(BadCallback::TooLong);
    }
    // The URL Standard takes the spaces around a URL and the line breaks in it out.
    let text: String = pasted.trim_matches(|c| c <= ' ').chars().filter(|c| !matches!(c, '\t' | '\n' | '\r')).collect();
    let url = Url::parse(&text).ok_or(BadCallback::NotAUrl)?;
    let expected = Url::parse(&link.redirect).ok_or(BadCallback::Foreign)?;
    let port = url.port.filter(|p| expected.port == Some(*p)).ok_or(BadCallback::Foreign)?;
    if url.scheme != "http" || url.host != "127.0.0.1" || url.path != expected.path || url.fragment {
        return Err(BadCallback::Foreign);
    }
    let params = form_pairs(url.query.unwrap_or(""));
    if only(&params, "state") != Some(link.state.as_str()) {
        return Err(BadCallback::Foreign);
    }
    let values = |name: &str| -> Vec<&str> { params.iter().filter(|(n, _)| n == name).map(|(_, v)| v.as_str()).collect() };
    let one = |v: &[&str]| matches!(v, [value] if !value.is_empty());
    let (codes, errors) = (values("code"), values("error"));
    if !(one(&codes) && errors.is_empty() || one(&errors) && codes.is_empty()) {
        return Err(BadCallback::NotOneResponse);
    }
    if !matches!(values("iss").as_slice(), [] | ["https://accounts.google.com"]) {
        return Err(BadCallback::NotGoogles);
    }
    let query = url.query.filter(|q| !q.is_empty()).map(|q| format!("?{}", query_text(q))).unwrap_or_default();
    Ok(Callback { port, target: format!("{}{query}", url.path) })
}

/// A query as a parsed `http:` URL's `search` has it: the URL Standard's special-query percent-encode set.
fn query_text(query: &str) -> String {
    let mut out = String::with_capacity(query.len());
    for c in query.chars() {
        if c <= ' ' || c > '~' || matches!(c, '"' | '#' | '<' | '>' | '\'') {
            let mut utf8 = [0; 4];
            out.extend(c.encode_utf8(&mut utf8).bytes().map(|b| format!("%{b:02X}")));
        } else {
            out.push(c);
        }
    }
    out
}

/// A message that is exactly `/logout`, which signs out instead of being sent (A30; AUTH:690).
pub fn is_logout(text: &str, attachments: usize) -> bool {
    attachments == 0 && trim(text) == "/logout"
}

/// A message that is `/logout` in any case, which an agent may not edit a waiting message into, though only
/// [`is_logout`]'s signs out (A30; `orchestration-v2/CommandPolicy.ts:67-72`).
pub fn is_sign_out_prompt(text: &str, attachments: usize) -> bool {
    attachments == 0 && trim(text).to_lowercase() == "/logout"
}

/// Who a message is from, as kiln knows it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Sender {
    /// Whether it's a person, as the session's inbox took it down; none where it took nothing down.
    pub person: Option<bool>,
    /// Its id is one kiln gives words of its own, a goal's, an agent's or its children's news.
    pub made: bool,
    /// It's a skill's run, whoever asked for that.
    pub skill: bool,
}

impl Sender {
    /// Upstream's `sentByPerson`: a person, and neither an agent, kiln itself nor a task a person scheduled
    /// (`orchestration-v2/ProviderTurnStartService.ts:774-777`).
    fn is_a_person(self) -> bool {
        !self.made && !self.skill && self.person != Some(false)
    }
}

/// What becomes of a message as its turn starts, before any session of agy's (A30).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chat {
    ToAgy,
    SignsOut,
    Refused(&'static str),
}

/// A person's own `/logout` signs out, and anyone else's is refused (`provider/ProviderAuthService.ts:308-330`;
/// `orchestration-v2/ProviderTurnStartService.ts:734-833`).
pub fn chat(text: &str, attachments: usize, from: Sender) -> Chat {
    match (is_logout(text, attachments), from.is_a_person()) {
        (false, _) => Chat::ToAgy,
        (true, true) => Chat::SignsOut,
        (true, false) => Chat::Refused(ONLY_A_PERSON),
    }
}

// --------------------------------------------------------------------------------- one sign-in

/// What a sign-in runs, in order (A26, A27; AUTH:331-372).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The account's sessions and other processes stop.
    StopAll,
    /// `agy acp --login`, its process closed once it has the sign-in.
    CodeLogin,
    /// The helper: `initialize`, `authenticate`, `session/new` and the catalog, with loopback links where it takes them.
    Helper { takes_links: bool },
}

pub fn sign_in_steps(method: Method) -> &'static [Step] {
    match method {
        Method::OauthPersonal => &[Step::StopAll, Step::CodeLogin, Step::Helper { takes_links: false }],
        Method::OauthBusiness | Method::GeminiApiKey | Method::AgentPlatform => &[Step::StopAll, Step::Helper { takes_links: true }],
    }
}

/// Where a sign-in stands (AUTH:188-193, 466-480).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Starting,
    /// It has its link, and waits for the person.
    Waiting,
    Verifying,
    Succeeded,
    Failed,
    Cancelled,
}

impl Phase {
    pub fn ended(self) -> bool {
        matches!(self, Phase::Succeeded | Phase::Failed | Phase::Cancelled)
    }
}

/// A sign-in, as its machine says it to whoever follows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shown {
    pub id: String,
    pub method: String,
    pub phase: Phase,
    /// The link to open, while it waits for the person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub message: String,
    /// Counts the account's changes: one more than the last its follower saw is news.
    pub revision: u64,
}

/// What a person's answer does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// Written to `--login`'s stdin with a newline, and stdin closed (DRV:455-462).
    Code(String),
    /// Forwarded to agy (A27).
    Forward(Callback),
}

#[derive(Debug, Clone)]
struct Flow {
    id: String,
    method: Method,
    phase: Phase,
    began: i64,
    link: Option<(Link, Kind)>,
    answered: bool,
    initialized: bool,
    /// What it says next, and when, if it's still starting then (AUTH:318-329).
    hint: Option<(i64, &'static str)>,
    message: String,
}

/// What the account is doing (AUTH:200).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Doing {
    #[default]
    Nothing,
    SigningIn,
    /// A sign-in was cancelled, and its processes are stopping.
    Cancelling,
    SigningOut,
}

/// A sign-in begun.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Begun {
    New,
    /// One under way with the same method, by its id.
    Joined(String),
}

/// An account's sign-ins and sign-outs, one at a time, and what starts meanwhile (AUTH:198-266).
#[derive(Debug, Default)]
pub struct Account {
    doing: Doing,
    /// The one under way, else the last.
    flow: Option<Flow>,
    revision: u64,
}

/// What a process that may not start is told (AUTH:230-243).
pub const IN_PROGRESS: &str = "Antigravity sign-in or sign-out is in progress. Try again after it finishes.";
const ALREADY: &str = "Antigravity setup is already in progress.";
const STOPPING: &str = "Antigravity setup is already stopping.";
/// What whoever follows or answers a sign-in that is over is told (AUTH:425-439).
pub const NOT_ACTIVE: &str = "This sign-in is no longer active.";
const EXPIRED: &str = "Google sign-in expired. Start sign-in again.";
const ALREADY_SENT: &str = "The sign-in response was already sent. Wait for Google to finish.";
const NO_LINK_YET: &str = "Wait for the Google sign-in link before you send a code.";
const BAD_CODE: &str = "Paste the code from the Antigravity page, or that page's full URL.";
const NOT_STARTED: &str = "Antigravity has not started after 90 seconds. Its runtime may be stuck starting on this machine.";
const NOT_RESPONDING: &str = "Antigravity did not respond. Its runtime may not run on this machine.";
const NO_RESPONSE: &str = "Antigravity has not reached Google after 30 seconds. Check this machine's network connection. Broken IPv6 is a common cause.";
const UNREACHABLE: &str = "Antigravity could not reach Google. Check this machine's network connection, then start sign-in again.";
const UNDELIVERED: &str = "Could not deliver the sign-in response. Start sign-in again.";

/// `--login` gave a link that isn't Google's code sign-in, or a second one (DRV:478-483; AUTH:295-301).
pub const BAD_LOGIN_LINK: &str = "Antigravity returned an invalid Google sign-in link.";
/// `--login` ended without the sign-in (DRV:484-491).
pub const LOGIN_FAILED: &str = "Antigravity could not finish Google sign-in. Start sign-in again.";
/// `--login` couldn't start (DRV:454).
pub const LOGIN_UNSTARTED: &str = "Could not start Antigravity sign-in.";
/// A helper's or `--login`'s temp folder couldn't be made (DRV:386-390, 433-437).
pub const NO_WORKSPACE: &str = "Could not create an Antigravity setup workspace.";
/// A sign-out that ran out of time, and one that failed otherwise (AUTH:624-627, 645-649).
pub const SIGN_OUT_LATE: &str = "Antigravity sign-out timed out.";
pub const SIGN_OUT_FAILED: &str = "Antigravity sign-out failed. Try again.";
/// Only a person's `/logout` signs out (`apps/server/src/provider/ProviderAuthService.ts:314-320`).
pub const ONLY_A_PERSON: &str = "Only a person can sign out of Antigravity from chat.";

impl Account {
    /// Whether a process of the account's may start now (AUTH:230-243).
    pub fn admits(&self) -> Result<(), &'static str> {
        if self.doing == Doing::Nothing { Ok(()) } else { Err(IN_PROGRESS) }
    }

    /// A sign-in with `method`, under `id` unless one is under way (AUTH:442-489).
    pub fn begin(&mut self, id: &str, method: Method, now: i64) -> Result<Begun, &'static str> {
        match (self.doing, &self.flow) {
            (Doing::Nothing, _) => {}
            (Doing::SigningIn, Some(flow)) if flow.method == method && uses_browser(method) => return Ok(Begun::Joined(flow.id.clone())),
            _ => return Err(ALREADY),
        }
        self.doing = Doing::SigningIn;
        self.flow = Some(Flow {
            id: id.to_owned(),
            method,
            phase: Phase::Starting,
            began: now,
            link: None,
            answered: false,
            initialized: false,
            hint: None,
            message: if uses_browser(method) { "Starting Google sign-in." } else { "Checking credentials." }.to_owned(),
        });
        self.revision += 1;
        Ok(Begun::New)
    }

    /// Sign-in `id` as it stands.
    pub fn shown(&self, id: &str) -> Option<Shown> {
        let flow = self.flow.as_ref().filter(|f| f.id == id)?;
        let url = flow.link.as_ref().filter(|_| flow.phase == Phase::Waiting).map(|(l, _)| l.url.clone());
        Some(Shown { id: flow.id.clone(), method: flow.method.id().to_owned(), phase: flow.phase, url, message: flow.message.clone(), revision: self.revision })
    }

    /// The sign-in under way, where it's `id`.
    fn active(&mut self, id: &str) -> Option<&mut Flow> {
        self.flow.as_mut().filter(|f| self.doing == Doing::SigningIn && f.id == id)
    }

    fn says(&mut self, id: &str, phase: Phase, message: &str) {
        if let Some(flow) = self.active(id) {
            flow.phase = phase;
            message.clone_into(&mut flow.message);
            self.revision += 1;
        }
    }

    /// agy gave it a link (AUTH:289-316): the same again changes nothing, and another is an error.
    pub fn link(&mut self, id: &str, url: &str, kind: Kind) -> Result<(), Failure> {
        let invalid = || Failure::Transport(link::End::BadLink.words().to_owned());
        let parsed = link::parse(url, kind).ok_or_else(invalid)?;
        let Some(flow) = self.active(id) else { return Ok(()) };
        match &flow.link {
            Some((pending, _)) if pending.url == parsed.url => return Ok(()),
            Some(_) => return Err(Failure::Transport("Antigravity started more than one Google sign-in request.".to_owned())),
            None => flow.link = Some((parsed, kind)),
        }
        self.says(
            id,
            Phase::Waiting,
            match kind {
                Kind::Loopback => "Open the Google sign-in link. If you are remote, paste the redirect URL here.",
                Kind::Code => "Open the Google sign-in link, then paste the code from the Antigravity page here.",
            },
        );
        Ok(())
    }

    /// The person's answer to its link (AUTH:425-439, 491-574), or why it isn't one; the sign-in then waits on.
    pub fn answer(&mut self, id: &str, text: &str, now: i64) -> Result<Reply, &'static str> {
        let flow = self.active(id).ok_or(NOT_ACTIVE)?;
        if now >= flow.began.saturating_add(ms(SIGN_IN_TIMEOUT)) {
            return Err(EXPIRED);
        }
        if flow.answered {
            return Err(ALREADY_SENT);
        }
        let (link, kind) = flow.link.as_ref().ok_or(NO_LINK_YET)?;
        let reply = match kind {
            Kind::Code => Reply::Code(login_response(link, text).ok_or(BAD_CODE)?),
            Kind::Loopback => Reply::Forward(callback(link, text).map_err(BadCallback::words)?),
        };
        flow.answered = true;
        self.says(id, Phase::Verifying, "Waiting for Google to finish sign-in.");
        Ok(reply)
    }

    /// Its helper started (AUTH:347-352).
    pub fn helper_started(&mut self, id: &str, now: i64) {
        if let Some(flow) = self.active(id) {
            flow.hint = Some((now.saturating_add(STARTUP_HINT_MS), NOT_STARTED));
        }
    }

    /// Its helper answered `initialize` (AUTH:353-357).
    pub fn initialized(&mut self, id: &str, now: i64) {
        if let Some(flow) = self.active(id) {
            flow.initialized = true;
            flow.hint = Some((now.saturating_add(NO_RESPONSE_HINT_MS), NO_RESPONSE));
        }
    }

    /// When it says it's slow, if it's still starting then (AUTH:318-329).
    pub fn hint_due(&self, id: &str) -> Option<i64> {
        let flow = self.flow.as_ref().filter(|f| f.id == id && f.phase == Phase::Starting)?;
        flow.hint.map(|(at, _)| at)
    }

    /// The time is `now`.
    pub fn tick(&mut self, id: &str, now: i64) {
        let due = self.active(id).filter(|f| f.phase == Phase::Starting).and_then(|f| f.hint.take_if(|(at, _)| *at <= now));
        if let Some((_, words)) = due {
            self.says(id, Phase::Starting, words);
        }
    }

    /// Its helper's session opened (AUTH:358-370).
    pub fn opened(&mut self, id: &str) {
        if let Some(flow) = self.active(id) {
            flow.link = None;
        }
        self.says(id, Phase::Verifying, "Checking Antigravity access and models.");
    }

    /// It ended, its processes closed (AUTH:268-287). One cancelled, or signed out over, has ended already.
    pub fn finish(&mut self, id: &str, result: Result<(), &Failure>) {
        let Some(flow) = self.active(id) else { return };
        let (phase, words) = match result {
            Ok(()) => (Phase::Succeeded, if uses_browser(flow.method) { "Signed in with Google." } else { "Connected to Antigravity." }.to_owned()),
            Err(why) => (Phase::Failed, flow.failure_words(why)),
        };
        self.says(id, phase, &words);
        self.doing = Doing::Nothing;
    }

    /// The person cancelled it (AUTH:575-579, 395-423): its processes stop, then [`Account::stopped`].
    pub fn cancel(&mut self, id: &str) -> Result<(), &'static str> {
        self.stop(id, Phase::Cancelled, "Google sign-in was cancelled.").then_some(()).ok_or(NOT_ACTIVE)
    }

    /// A pasted redirect didn't reach agy (AUTH:515-527): the sign-in is over, its processes stopping.
    pub fn undelivered(&mut self, id: &str) -> bool {
        self.stop(id, Phase::Failed, UNDELIVERED)
    }

    fn stop(&mut self, id: &str, phase: Phase, message: &str) -> bool {
        if self.active(id).is_none() {
            return false;
        }
        self.says(id, phase, message);
        self.doing = Doing::Cancelling;
        true
    }

    /// The processes of a sign-in that was stopped have ended.
    pub fn stopped(&mut self) {
        if self.doing == Doing::Cancelling {
            self.doing = Doing::Nothing;
        }
    }

    /// A sign-out begins, over the sign-in under way if there's one, whose id comes back (AUTH:580-603).
    pub fn sign_out(&mut self) -> Result<Option<String>, &'static str> {
        let over = match self.doing {
            Doing::Nothing => None,
            Doing::SigningIn => self.flow.as_ref().map(|f| f.id.clone()),
            Doing::Cancelling | Doing::SigningOut => return Err(STOPPING),
        };
        if let Some(id) = &over {
            self.says(id, Phase::Cancelled, "Google sign-in was cancelled by sign-out.");
        }
        self.doing = Doing::SigningOut;
        Ok(over)
    }

    /// The sign-out ended, whichever way (AUTH:630-644).
    pub fn signed_out(&mut self) {
        self.doing = Doing::Nothing;
        self.revision += 1;
    }
}

/// Why a sign-out failed, for a person (AUTH:645-650).
pub fn sign_out_words(failure: &Failure) -> String {
    match failure {
        Failure::Said(words) => words.clone(),
        Failure::Late => SIGN_OUT_LATE.to_owned(),
        Failure::SignIn | Failure::Refused { .. } | Failure::Exited { .. } | Failure::Transport(_) => SIGN_OUT_FAILED.to_owned(),
    }
}

impl Flow {
    /// Why it failed, for a person (AUTH:140-174, 376-389). agy's own words never reach them, as they may carry the
    /// sign-in's code.
    fn failure_words(&self, failure: &Failure) -> String {
        let browser = uses_browser(self.method);
        match failure {
            Failure::Said(words) => words.clone(),
            Failure::Late if self.phase != Phase::Starting => EXPIRED.to_owned(),
            Failure::Late if self.initialized => UNREACHABLE.to_owned(),
            Failure::Late => NOT_RESPONDING.to_owned(),
            Failure::Exited { code, signal } => {
                let reason = match (signal, code) {
                    (Some(signal), _) => format!(" after signal {signal}"),
                    (None, Some(code)) => format!(" with code {code}"),
                    (None, None) => String::new(),
                };
                format!("Antigravity exited unexpectedly{reason}. Start sign-in again.")
            }
            Failure::Refused { message, .. } if message.contains("SUBSCRIPTION_REQUIRED") => "Google requires an eligible Antigravity subscription for this account.".to_owned(),
            Failure::Refused { message, .. } if ["access_denied", "denied access", "cancelled"].iter().any(|w| message.to_lowercase().contains(w)) => "Google sign-in was not approved. Start sign-in again.".to_owned(),
            Failure::Refused { method: "session/new", code: -32603, .. } => "Antigravity authenticated, but could not initialize a session or load models.".to_owned(),
            Failure::Refused { code: -32602, .. } if !browser => "Antigravity rejected the configured credentials. Check them and sign in again.".to_owned(),
            Failure::SignIn | Failure::Refused { .. } | Failure::Transport(_) if browser => "Google sign-in failed. Start sign-in again.".to_owned(),
            Failure::SignIn | Failure::Refused { .. } | Failure::Transport(_) => "Antigravity could not authenticate with the configured credentials.".to_owned(),
        }
    }
}

fn ms(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests;
