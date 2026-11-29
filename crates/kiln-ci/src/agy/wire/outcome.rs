//! A40: how a prompt ended, by agy's own record. agy answers `end_turn` where its model failed, and its session log
//! (`antigravity-acp/conversations/<session>.db`) ends that turn with an error step: the check reads the steps the
//! prompt added, read-only, from this session's own file (OUTCOME:1-274). Without that only a typed `refusal` fails it.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::files::Files;
use super::records::managed;
use super::{is_space, trim};
use crate::agy::Os;

/// A65: a read of agy's database waits this long for agy's own writes, the database opened read-only and closed right
/// after (OUTCOME:71-84).
pub const BUSY_TIMEOUT_MS: u64 = 100;
/// The database has steps to read (OUTCOME:74-77).
pub const HAS_STEPS: &str = "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'steps'";
/// Whether the `steps` table has a `status` column (OUTCOME:122-124).
pub const HAS_STATUS: &str = "SELECT 1 FROM pragma_table_info('steps') WHERE name = 'status'";
/// The last step's index (OUTCOME:87).
pub const LAST_INDEX: &str = "SELECT max(idx) AS idx FROM steps";
/// The last step after an index when `steps` lacks a `status` column (OUTCOME:125-131).
pub const LAST_STEP: &str = "SELECT step_type AS type, substr(step_payload, 1, ?) AS payload FROM steps WHERE idx > ? ORDER BY idx DESC LIMIT 1";
/// The last step after an index with its `status` column (OUTCOME:125-131).
pub const LAST_STEP_WITH_STATUS: &str = "SELECT step_type AS type, status AS status, substr(step_payload, 1, ?) AS payload FROM steps WHERE idx > ? ORDER BY idx DESC LIMIT 1";
/// Whether a step after an index is of a type (OUTCOME:101-104).
pub const HAS_STEP: &str = "SELECT 1 FROM steps WHERE idx > ? AND step_type = ? LIMIT 1";

/// `CORTEX_STEP_TYPE_ERROR_MESSAGE` (OUTCOME:16-17).
const ERROR_STEP: i64 = 17;
/// `CORTEX_STEP_TYPE_PLANNER_RESPONSE`: the model answered within the turn (OUTCOME:18-19).
pub const MODEL_STEP: i64 = 15;
/// `CORTEX_STEP_STATUS_DONE`: step completed cleanly (OUTCOME:20-21).
pub const DONE_STATUS: i64 = 3;
/// The error's text leads its payload; a stack trace follows (OUTCOME:22-23).
pub const PAYLOAD_MAX: i64 = 16_384;
/// Maximum length of a Google account verification URL (`GoogleAccountVerificationUrl`, orchestrationV2.ts:1748).
const VERIFICATION_URL_MAX: usize = 4_096;

/// The last step of a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub kind: i64,
    /// `steps.status`, when the column is present and integer-valued (OUTCOME:139).
    pub status: Option<i64>,
    /// The payload's first [`PAYLOAD_MAX`], where it's a blob.
    pub payload: Option<Vec<u8>>,
    /// A [`MODEL_STEP`] is among the turn's steps.
    pub reached_model: bool,
}

/// agy's session log on its machine, opened read-only for each read (A65).
pub trait Log {
    /// The last step's index, -1 with no steps; none where the file can't be read.
    fn last_index(&self, path: &str) -> Option<i64>;
    /// The last step after `index`; none with no such step, or where the file can't be read.
    fn last_step(&self, path: &str, index: i64) -> Option<Step>;
}

/// What a failure is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Class {
    UsageLimit,
    Provider,
    Permission,
}

/// What checking a prompt's session log found (OUTCOME:325-369).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    /// No recorded failure and no retired completion.
    None,
    /// A retired silent prompt had already finished with a `DONE` `PLANNER_RESPONSE` step.
    Completed,
    /// The session log (or typed `refusal`) recorded a failure.
    Failed(Failure),
}

/// A prompt's failure agy's answer doesn't say (OUTCOME:207-285).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    pub class: Class,
    pub message: String,
    pub code: Option<String>,
    pub retryable: bool,
    /// When a limit resets, where the error says (Unix ms).
    pub reset_at: Option<i64>,
    /// agy's saved conversation can't be sent again: the next message starts a fresh session.
    pub broken: bool,
    /// A transient failure: this goes as a steer once, and the turn goes on.
    pub resume_with: Option<String>,
    /// Validated Google account verification URL (`VALIDATION_REQUIRED`, OUTCOME:251-262).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_url: Option<String>,
}

/// A session's log as it was before a prompt, which the prompt's outcome is read against.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Watch {
    /// None where the log isn't proven this session's own: the typed stop reason alone tells.
    log: Option<Before>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Before {
    /// The profile's real path.
    root: String,
    session: String,
    /// The device and file it was; none where the prompt creates it.
    identity: Option<(u64, u64)>,
    start: i64,
}

const CONVERSATIONS: [&str; 2] = ["antigravity-acp", "conversations"];

/// A session's log under the profile (OUTCOME:214).
fn log_of(name: &str) -> [&str; 3] {
    let [app, conversations] = CONVERSATIONS;
    [app, conversations, name]
}

impl Watch {
    /// Before a prompt or a steer (OUTCOME:207-248; ADAPTER:9881-9884, 9986-9989).
    pub fn before(os: Os, files: &dyn Files, log: &dyn Log, profile: &str, session: &str) -> Watch {
        Watch { log: Before::read(os, files, log, profile, session) }
    }

    /// Once it answered, or was retired by the inactivity watchdog (`retired`): whether it failed,
    /// completed cleanly despite the missing wire reply, or recorded neither (OUTCOME:325-369).
    /// `now` (Unix ms) anchors a reset given as a delay; none for a retired prompt whose error may
    /// have happened long before.
    pub fn check(&self, os: Os, files: &dyn Files, log: &dyn Log, stop: &str, now: Option<i64>, retired: bool) -> Outcome {
        let step = self.log.as_ref().and_then(|before| {
            let (path, at) = managed(os, files, &before.root, &log_of(&format!("{}.db", before.session)), true)?;
            if before.identity.is_some_and(|id| id != at.identity) {
                return None;
            }
            log.last_step(&path, before.start)
        });
        if let Some(f) = failure(stop, step.as_ref(), now) {
            return Outcome::Failed(f);
        }
        if retired && step.is_some_and(|s| s.kind == MODEL_STEP && s.status == Some(DONE_STATUS)) {
            return Outcome::Completed;
        }
        Outcome::None
    }

    /// Once it answered: how it failed, or none. `stop` is its stop reason. `now` (Unix ms) anchors a reset given as a
    /// delay; none for a prompt ended long after its error (A41), whose delay has no anchor (OUTCOME:249-274).
    pub fn after(&self, os: Os, files: &dyn Files, log: &dyn Log, stop: &str, now: Option<i64>) -> Option<Failure> {
        match self.check(os, files, log, stop, now, now.is_none()) {
            Outcome::Failed(f) => Some(f),
            Outcome::None | Outcome::Completed => None,
        }
    }
}

impl Before {
    fn read(os: Os, files: &dyn Files, log: &dyn Log, profile: &str, session: &str) -> Option<Before> {
        // `^[\w-]+$` (OUTCOME:49).
        if session.is_empty() || !session.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
            return None;
        }
        let root = files.real(profile)?;
        managed(os, files, &root, &CONVERSATIONS, false)?;
        let name = format!("{session}.db");
        let segments = log_of(&name);
        let (identity, start) = match managed(os, files, &root, &segments, true) {
            Some((path, at)) => (Some(at.identity), log.last_index(&path)?),
            // What is there but fails the proof is a link, or another's.
            None if files.at(&os.join(&root, &segments)).is_some() => return None,
            None => (None, -1),
        };
        Some(Before { root, session: session.to_owned(), identity, start })
    }
}

/// What a turn's stop reason and last step say of it (OUTCOME:131-197).
pub fn failure(stop: &str, step: Option<&Step>, now: Option<i64>) -> Option<Failure> {
    let error = step.filter(|s| s.kind == ERROR_STEP).map(|s| decoded(s.payload.as_deref().unwrap_or_default()));
    // agy maps the model's QUOTA_EXHAUSTED stop reason alone to `refusal`.
    if error.is_none() && stop != "refusal" {
        return None;
    }
    let text = error.unwrap_or_default();
    let api = api_error(&text).or_else(|| status_error(&text));
    let fails = |class, message: &str, code: Option<&str>, retryable, reset_at| Failure {
        class,
        message: message.to_owned(),
        code: code.map(str::to_owned),
        retryable,
        reset_at,
        broken: false,
        resume_with: None,
        verification_url: None,
    };
    if stop == "refusal" || after_word(&text, "reason:QUOTA_EXHAUSTED").any(|rest| !rest.starts_with(is_word)) {
        let code = api.as_ref().map_or("QUOTA_EXHAUSTED", |e| e.status);
        return Some(fails(Class::UsageLimit, "You have reached your Antigravity quota for this period.", Some(code), true, reset_at(&text, now)));
    }
    if invalid_signature(&text) {
        let words = "Antigravity's saved conversation can no longer be sent to the model. Your next message starts a fresh Antigravity session, given this conversation.";
        return Some(Failure { broken: true, ..fails(Class::Provider, words, Some("INVALID_THINKING_SIGNATURE"), true, None) });
    }
    if let Some(verification_url) = validation_required(&text) {
        return Some(Failure {
            verification_url,
            ..fails(Class::Permission, "Verify your Google account, then retry this turn.", Some("VALIDATION_REQUIRED"), false, None)
        });
    }
    let Some(api) = api else {
        return Some(fails(Class::Provider, "Antigravity stopped this turn because of an error.", None, false, None));
    };
    let limited = api.http == 429 || api.status == "RESOURCE_EXHAUSTED";
    // A 404 before the model answered is a model the account doesn't have; after, one of Google's edges'.
    let transient = api.http == 404 && step.is_some_and(|s| s.reached_model);
    let class = if limited { Class::UsageLimit } else { Class::Provider };
    let failure = fails(class, trim(api.message), Some(api.status), limited || transient || api.http >= 500, reset_at(&text, now));
    Some(Failure { resume_with: transient.then(|| "continue".to_owned()), ..failure })
}

/// `TextDecoder`'s text: what isn't UTF-8 replaced, a byte-order mark dropped.
fn decoded(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)).into_owned()
}

/// A Google API error as agy's harness writes one.
#[derive(Debug, PartialEq, Eq)]
struct ApiError<'a> {
    http: u16,
    message: &'a str,
    status: &'a str,
}

/// Three digits, and what follows them.
fn digits3(text: &str) -> Option<(u16, &str)> {
    let (head, rest) = text.split_at_checked(3)?;
    (head.bytes().all(|b| b.is_ascii_digit())).then(|| head.parse().ok().map(|n| (n, rest))).flatten()
}

/// `Error NNN, Message: ` at the head of `text`: its code, and what follows.
fn error_head(text: &str) -> Option<(u16, &str)> {
    let (http, rest) = digits3(text.strip_prefix("Error ")?)?;
    Some((http, rest.strip_prefix(", Message: ")?))
}

/// `API_ERROR`: `Error NNN, Message: …, Status: …`, the message ending at the next error, so that each start reads its
/// own span. The status is a gRPC code, or an HTTP status line such as `502 Bad Gateway` (OUTCOME:22-26).
fn api_error(text: &str) -> Option<ApiError<'_>> {
    text.match_indices("Error ").find_map(|(at, _)| {
        let (http, rest) = error_head(text.get(at..)?)?;
        let status_at = rest.find(", Status: ")?;
        let message = rest.get(..status_at)?;
        if message.is_empty() || message.match_indices("Error ").any(|(i, _)| rest.get(i..).and_then(error_head).is_some()) {
            return None;
        }
        let after = rest.get(status_at..)?.strip_prefix(", Status: ")?;
        let code = after.bytes().take_while(|b| b.is_ascii_uppercase() || *b == b'_').count();
        let status = match digits3(after) {
            _ if code > 0 => after.get(..code)?,
            Some(_) => after.get(..after.find([',', '\n']).unwrap_or(after.len()))?,
            None => return None,
        };
        Some(ApiError { http, message, status })
    })
}

/// `STATUS_ERROR`: agy 1.5's `STATUS (code NNN): message` with a Google account (OUTCOME:27-28).
fn status_error(text: &str) -> Option<ApiError<'_>> {
    text.match_indices(" (code ").find_map(|(at, _)| {
        let before = text.get(..at)?;
        let status = before.get(before.trim_end_matches(|c: char| c.is_ascii_uppercase() || c == '_').len()..)?;
        let (http, rest) = digits3(text.get(at..)?.strip_prefix(" (code ")?)?;
        let rest = rest.strip_prefix("): ")?;
        let message = rest.get(..rest.find(char::is_control).unwrap_or(rest.len()))?;
        (!status.is_empty() && !message.is_empty()).then_some(ApiError { http, message, status })
    })
}

/// JS's `\w`.
fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// What follows each `word` that starts where a word does (`\b`).
fn after_word<'a>(text: &'a str, word: &'a str) -> impl Iterator<Item = &'a str> {
    text.match_indices(word).filter_map(move |(at, _)| {
        let starts = !text.get(..at)?.ends_with(is_word);
        starts.then(|| text.get(at + word.len()..)).flatten()
    })
}

/// Claude refuses a saved thinking block without its signature. It's in agy's saved history, so each later prompt of
/// the session fails alike (OUTCOME:30-33).
fn invalid_signature(text: &str) -> bool {
    let number = |rest: &str| {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        (digits > 0).then_some(digits)
    };
    after_word(text, "messages.").any(|rest| {
        let found = || {
            let rest = rest.get(number(rest)?..)?.strip_prefix(".content.")?;
            let rest = rest.get(number(rest)?..)?;
            Some(rest.starts_with(".thinking.signature: Field required") || rest.starts_with(": Invalid `signature` in `thinking` block"))
        };
        found().unwrap_or(false)
    })
}

/// Extracts the balanced `{ ... }` JSON object starting at byte offset `start` in `text`,
/// respecting quoted strings and backslash escapes (OUTCOME:165-191).
fn balanced_json_object(text: &str, start: usize) -> Option<&str> {
    let slice = text.get(start..)?;
    let mut depth: usize = 0;
    let mut in_string = false;
    let mut escaped = false;
    for (rel, ch) in slice.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth = depth.saturating_add(1),
            '}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return slice.get(..=rel);
                }
            }
            _ => {}
        }
    }
    None
}

/// Validates a Google account verification URL (`GoogleAccountVerificationUrl`, orchestrationV2.ts:1747-1752).
fn google_verification_url(raw: &str) -> Option<String> {
    let trimmed = trim(raw);
    if trimmed.is_empty() || trimmed.len() > VERIFICATION_URL_MAX {
        return None;
    }
    let query = trimmed
        .strip_prefix("https://accounts.google.com/v3/signin/continue?")
        .or_else(|| trimmed.strip_prefix("https://accounts.google.com/signin/continue?"))?;
    if query.is_empty() || query.chars().any(|c| c.is_whitespace() || c.is_control() || c == '\\' || c == '#') {
        return None;
    }
    Some(trimmed.to_owned())
}

/// Matches a Google Cloud Code `403 PERMISSION_DENIED` JSON body containing a `VALIDATION_REQUIRED`
/// `ErrorInfo` for `cloudcode-pa.googleapis.com` (OUTCOME:31-53, 193-205, 251-262).
/// Returns `Some(verification_url)` when matched (`verification_url` is `None` if absent or invalid).
fn validation_required(text: &str) -> Option<Option<String>> {
    for (start, _) in text.match_indices('{') {
        let rest = text.get(start + 1..)?.trim_start_matches(is_space);
        let Some(after_key) = rest.strip_prefix("\"error\"") else { continue };
        if !after_key.trim_start_matches(is_space).starts_with(':') {
            continue;
        }
        let Some(json) = balanced_json_object(text, start) else { continue };
        let Ok(Value::Object(root)) = serde_json::from_str::<Value>(json) else { continue };
        let Some(error) = root.get("error").and_then(Value::as_object) else { continue };
        if error.get("code").and_then(Value::as_i64) != Some(403) {
            continue;
        }
        if error.get("status").and_then(Value::as_str) != Some("PERMISSION_DENIED") {
            continue;
        }
        let Some(details) = error.get("details").and_then(Value::as_array) else { continue };
        for detail in details {
            let Some(info) = detail.as_object() else { continue };
            if info.get("@type").and_then(Value::as_str) != Some("type.googleapis.com/google.rpc.ErrorInfo") {
                continue;
            }
            if info.get("domain").and_then(Value::as_str) != Some("cloudcode-pa.googleapis.com") {
                continue;
            }
            if info.get("reason").and_then(Value::as_str) != Some("VALIDATION_REQUIRED") {
                continue;
            }
            let url = info
                .get("metadata")
                .and_then(Value::as_object)
                .and_then(|m| m.get("validation_url"))
                .and_then(Value::as_str)
                .and_then(google_verification_url);
            return Some(url);
        }
    }
    None
}

/// When the error says its limit resets, in Unix ms: a time, else a delay from `now`. A time that can't be read leaves
/// the delay (OUTCOME:59-75, 145-157).
fn reset_at(text: &str, now: Option<i64>) -> Option<i64> {
    let stamp = after_word(text, "quotaResetTimeStamp:").find_map(|rest| rest.get(..rest.find(|c| is_space(c) || c == ']').unwrap_or(rest.len())).filter(|s| !s.is_empty()));
    if let Some(at) = stamp.and_then(time) {
        return Some(at);
    }
    let delay = after_word(text, "quotaResetDelay:")
        .find_map(|s| go_duration(s, false))
        .or_else(|| after_word(text, "retryDelay:").find_map(|s| go_duration(s, false)))
        .or_else(|| after_word(text, "Resets in ").find_map(|s| go_duration(s, true)))?;
    let now = now?;
    (delay.is_finite() && delay > 0.0 && delay < i64::MAX as f64).then(|| now.saturating_add(delay.ceil() as i64))
}

/// A time as Google writes one (RFC 3339, or its date alone), which JS's `Date` reads alike.
fn time(text: &str) -> Option<i64> {
    let day = || text.parse::<jiff::civil::Date>().ok()?.to_zoned(jiff::tz::TimeZone::UTC).ok().map(|z| z.timestamp());
    text.parse::<jiff::Timestamp>().ok().or_else(day).map(|t| t.as_millisecond())
}

/// A Go duration (`1h30m`, `42s`) at the head of `text`, in ms.
/// When `sentence` is false (`quotaResetDelay:` / `retryDelay:`), requires a blank or `]` right
/// after (`(?=[\s\]])`). When `sentence` is true (`Resets in <duration>`), allows punctuation or
/// end-of-text as long as the next character isn't a word character or `.` followed by a digit
/// (`(?!\w|\.\d)`, OUTCOME:60-64).
fn go_duration(text: &str, sentence: bool) -> Option<f64> {
    let units: BTreeMap<&str, f64> = [("ns", 1e-6), ("us", 1e-3), ("µs", 1e-3), ("μs", 1e-3), ("ms", 1.0), ("h", 3_600_000.0), ("m", 60_000.0), ("s", 1_000.0)].into_iter().collect();
    let mut rest = text;
    let mut total = None;
    while rest.starts_with(|c: char| c.is_ascii_digit()) {
        let whole = rest.bytes().take_while(u8::is_ascii_digit).count();
        let fraction = rest.get(whole..)?.strip_prefix('.').map_or(0, |f| f.bytes().take_while(u8::is_ascii_digit).count());
        let len = if fraction > 0 { whole + 1 + fraction } else { whole };
        let amount: f64 = rest.get(..len)?.parse().ok()?;
        if !amount.is_finite() {
            return None;
        }
        let after = rest.get(len..)?;
        let (unit, ms) = units.iter().filter(|(u, _)| after.starts_with(**u)).max_by_key(|(u, _)| u.len())?;
        let next = total.unwrap_or(0.0) + amount * ms;
        if !next.is_finite() {
            return None;
        }
        total = Some(next);
        rest = after.get(unit.len()..)?;
    }
    let valid_end = if sentence {
        !rest.starts_with(is_word) && !rest.strip_prefix('.').is_some_and(|after| after.starts_with(|c: char| c.is_ascii_digit()))
    } else {
        rest.starts_with(|c: char| is_space(c) || c == ']')
    };
    total.filter(|_| valid_end)
}

#[cfg(test)]
mod tests {
    use super::super::files::tests::Fake;
    use super::*;
    use std::cell::RefCell;

    const USER_INPUT: i64 = 14;
    const PLANNER_RESPONSE: i64 = 15;
    const TOOL: i64 = 8;
    const ERROR_MESSAGE: i64 = 17;
    const OWN: &str = "e6aba774-5472-4277-b6ee-27b2e05570a7";
    const DB: &str = "/p/antigravity-acp/conversations/e6aba774-5472-4277-b6ee-27b2e05570a7.db";

    /// Error-step payloads, as apps/server/src/provider/acp/AntigravityTurnOutcome.test.ts:18-70 trims agy 1.4.5's.
    fn payload(error: &str) -> Vec<u8> {
        let mut bytes = vec![0x0a, 0x24];
        bytes.extend(format!("Agent execution terminated due to error.\u{12}agent executor error: {error}: {error}\n(1) attached stack trace\n  -- stack trace:").into_bytes());
        bytes
    }

    fn quota() -> Vec<u8> {
        payload("Error 429, Message: Quota exhausted for test model., Status: RESOURCE_EXHAUSTED, Details: [map[@type:type.googleapis.com/google.rpc.RetryInfo retryDelay:42s] map[@type:type.googleapis.com/google.rpc.ErrorInfo domain:googleapis.com metadata:map[quotaResetDelay:3600s quotaResetTimeStamp:soon] reason:QUOTA_EXHAUSTED]]")
    }

    fn rate_limit() -> Vec<u8> {
        payload("Error 429, Message: Resource has been exhausted (e.g. check quota)., Status: RESOURCE_EXHAUSTED, Details: [map[@type:type.googleapis.com/google.rpc.ErrorInfo domain:cloudcode-pa.googleapis.com reason:RATE_LIMIT_EXCEEDED] map[@type:type.googleapis.com/google.rpc.RetryInfo retryDelay:42s]]")
    }

    fn retired_quota() -> Vec<u8> {
        payload("Error 429, Message: Quota exhausted for test model., Status: RESOURCE_EXHAUSTED, Details: [map[@type:type.googleapis.com/google.rpc.ErrorInfo domain:googleapis.com metadata:map[quotaResetDelay:3600s quotaResetTimeStamp:2026-11-09T01:05:00Z] reason:QUOTA_EXHAUSTED]]")
    }

    fn bad_gateway() -> Vec<u8> {
        let mut bytes = payload("Error 502, Message: Bad Gateway: Failed to connect to backend API, Status: 502 Bad Gateway, Details: []");
        bytes.extend(b"\nThe model is currently unreachable.");
        bytes
    }

    fn missing_signature() -> Vec<u8> {
        payload(r#"Error 400, Message: {"type":"error","error":{"type":"invalid_request_error","message":"messages.1.content.0.thinking.signature: Field required"},"request_id":"req_vrtx_test"}, Status: INVALID_ARGUMENT, Details: []"#)
    }

    fn invalid_signature_error() -> Vec<u8> {
        payload(r#"Error 400, Message: {"type":"error","error":{"type":"invalid_request_error","message":"messages.3.content.0: Invalid `signature` in `thinking` block"}}, Status: INVALID_ARGUMENT, Details: []"#)
    }

    fn not_found() -> Vec<u8> {
        payload("Error 404, Message: Requested entity was not found., Status: NOT_FOUND, Details: []")
    }

    fn status_not_found() -> Vec<u8> {
        let mut bytes = vec![0x12, 0x37];
        bytes.extend("NOT_FOUND (code 404): Requested entity was not found.\u{1a}\u{80}\u{1}HTTP 404 Not Found\n\n{\"error\":{\"code\":404,\"message\":\"Requested entity was not found.\",\"status\":\"NOT_FOUND\"}}".as_bytes());
        bytes
    }

    /// A session log as data, its steps by index, and how often each read was made.
    #[derive(Default)]
    struct Steps {
        steps: RefCell<Vec<(i64, Option<i64>, Vec<u8>)>>,
        unreadable: bool,
        paths: RefCell<Vec<String>>,
    }

    impl Log for Steps {
        fn last_index(&self, path: &str) -> Option<i64> {
            self.paths.borrow_mut().push(path.to_owned());
            (!self.unreadable).then(|| i64::try_from(self.steps.borrow().len()).unwrap_or(0) - 1)
        }
        fn last_step(&self, path: &str, index: i64) -> Option<Step> {
            self.paths.borrow_mut().push(path.to_owned());
            if self.unreadable {
                return None;
            }
            let steps = self.steps.borrow();
            let after: Vec<&(i64, Option<i64>, Vec<u8>)> = steps.iter().skip(usize::try_from(index + 1).ok()?).collect();
            let (kind, status, bytes) = after.last()?;
            let most = usize::try_from(PAYLOAD_MAX).ok()?;
            Some(Step { kind: *kind, status: *status, payload: Some(bytes.iter().take(most).copied().collect()), reached_model: after.iter().any(|(k, _, _)| *k == MODEL_STEP) })
        }
    }

    fn profile(with_db: bool) -> Fake {
        let mut fake = Fake::default();
        fake.folders.push("/p".into());
        fake.folders.push("/p/antigravity-acp".into());
        fake.folders.push("/p/antigravity-acp/conversations".into());
        if with_db {
            fake.files.insert(DB.into(), b"db".to_vec());
        }
        fake
    }

    /// One turn: the log is watched, `steps` are added, and the answer is checked.
    fn turn(log: &Steps, steps: &[(i64, Vec<u8>)], stop: &str, retired: bool) -> Option<Failure> {
        let fake = profile(true);
        let watch = Watch::before(Os::Linux, &fake, log, "/p", OWN);
        log.steps.borrow_mut().extend(steps.iter().map(|(k, b)| (*k, None, b.clone())));
        watch.after(Os::Linux, &fake, log, stop, (!retired).then_some(0))
    }

    fn fails(class: Class, message: &str, code: &str, retryable: bool, reset_at: Option<i64>) -> Option<Failure> {
        Some(Failure { class, message: message.into(), code: Some(code.into()), retryable, reset_at, broken: false, resume_with: None, verification_url: None })
    }

    #[test]
    fn agy_t3code_a40_only_turns_whose_own_steps_end_in_an_upstream_error_fail() {
        // apps/server/src/provider/acp/AntigravityTurnOutcome.test.ts:71-267, each turn in its order.
        let log = Steps::default();
        let (input, reply) = (b"Run the fixture.".to_vec(), b"FIXTURE_OK".to_vec());
        let ask = |answer: (i64, Vec<u8>)| turn(&log, &[(USER_INPUT, input.clone()), answer], "end_turn", false);
        assert_eq!(ask((PLANNER_RESPONSE, reply.clone())), None);
        assert_eq!(ask((ERROR_MESSAGE, quota())), fails(Class::UsageLimit, "You have reached your Antigravity quota for this period.", "RESOURCE_EXHAUSTED", true, Some(3_600_000)));
        let notice = b"Usage Limit Reached\n\nYou have reached your current quota for this period. Your limit will reset in 1 hour.".to_vec();
        assert_eq!(ask((PLANNER_RESPONSE, notice)), None, "the earlier error step is outside this turn");
        assert_eq!(ask((ERROR_MESSAGE, rate_limit())), fails(Class::UsageLimit, "Resource has been exhausted (e.g. check quota).", "RESOURCE_EXHAUSTED", true, Some(42_000)));
        let invalid = payload("Error 400, Message: Request contains an invalid argument., Status: INVALID_ARGUMENT, Details: []");
        assert_eq!(ask((ERROR_MESSAGE, invalid)), fails(Class::Provider, "Request contains an invalid argument.", "INVALID_ARGUMENT", false, None));
        assert_eq!(ask((ERROR_MESSAGE, bad_gateway())), fails(Class::Provider, "Bad Gateway: Failed to connect to backend API", "502 Bad Gateway", true, None));
        // A prompt ended long after its error keeps an absolute reset and drops a relative one.
        let retired = |error: Vec<u8>| turn(&log, &[(USER_INPUT, input.clone()), (ERROR_MESSAGE, error)], "end_turn", true).and_then(|f| f.reset_at);
        assert_eq!(retired(rate_limit()), None);
        assert_eq!(retired(retired_quota()), Some(1_794_186_300_000));
        for error in [not_found(), status_not_found()] {
            let got = turn(&log, &[(USER_INPUT, input.clone()), (PLANNER_RESPONSE, reply.clone()), (TOOL, reply.clone()), (ERROR_MESSAGE, error)], "end_turn", false);
            let expected = fails(Class::Provider, "Requested entity was not found.", "NOT_FOUND", true, None).map(|f| Failure { resume_with: Some("continue".into()), ..f });
            assert_eq!(got, expected, "a 404 after the model answered is transient");
        }
        assert_eq!(ask((ERROR_MESSAGE, status_not_found())).map(|f| (f.retryable, f.resume_with)), Some((false, None)), "before, it's a model the account doesn't have");
        for error in [missing_signature(), invalid_signature_error()] {
            assert_eq!(ask((ERROR_MESSAGE, error)).map(|f| (f.code, f.broken)), Some((Some("INVALID_THINKING_SIGNATURE".into()), true)));
        }
        let after_a_tool = turn(&log, &[(USER_INPUT, input.clone()), (PLANNER_RESPONSE, reply.clone()), (TOOL, reply.clone()), (ERROR_MESSAGE, quota())], "end_turn", false);
        assert_eq!(after_a_tool.map(|f| f.class), Some(Class::UsageLimit));
        assert_eq!(ask((PLANNER_RESPONSE, reply)), None);
        assert_eq!(turn(&log, &[], "refusal", false), fails(Class::UsageLimit, "You have reached your Antigravity quota for this period.", "QUOTA_EXHAUSTED", true, None));
        assert!(log.paths.borrow().iter().all(|p| p == DB));
    }

    #[test]
    fn agy_t3code_a40_only_this_sessions_own_unlinked_log_is_read_and_a_typed_refusal_still_fails() {
        // AntigravityTurnOutcome.test.ts:269-318.
        let log = Steps::default();
        let mut linked = profile(false);
        linked.files.insert("/p/antigravity-acp/conversations/peer.db".into(), b"db".to_vec());
        linked.links.insert(DB.into(), "/p/antigravity-acp/conversations/peer.db".into());
        let watch = Watch::before(Os::Linux, &linked, &log, "/p", OWN);
        log.steps.borrow_mut().push((ERROR_MESSAGE, None, quota()));
        let after = |watch: &Watch, files: &Fake, log: &Steps, stop: &str| watch.after(Os::Linux, files, log, stop, Some(0)).map(|f| f.class);
        assert_eq!(after(&watch, &linked, &log, "end_turn"), None);
        assert_eq!(after(&watch, &linked, &log, "refusal"), Some(Class::UsageLimit));
        assert!(log.paths.borrow().is_empty(), "nothing was opened");
        let corrupt = Steps { unreadable: true, ..Steps::default() };
        let watch = Watch::before(Os::Linux, &profile(true), &corrupt, "/p", OWN);
        assert_eq!(after(&watch, &profile(true), &corrupt, "end_turn"), None);
        assert_eq!(after(&watch, &profile(true), &corrupt, "refusal"), Some(Class::UsageLimit));
        // A session id that could leave the folder, and a profile with no such folder, read nothing.
        for (profile_dir, session) in [("/p", "../peer"), ("/p", ""), ("/nowhere", OWN)] {
            assert_eq!(Watch::before(Os::Linux, &profile(true), &Steps::default(), profile_dir, session), Watch::default(), "{session}");
        }
    }

    #[test]
    fn agy_t3code_a40_the_same_file_or_one_the_prompt_created() {
        // OUTCOME:253-269.
        let log = Steps::default();
        let watch = Watch::before(Os::Linux, &profile(true), &log, "/p", OWN);
        log.steps.borrow_mut().push((ERROR_MESSAGE, None, quota()));
        let mut replaced = profile(true);
        replaced.moved.insert(DB.into(), (1, 99));
        assert_eq!(watch.after(Os::Linux, &replaced, &log, "end_turn", Some(0)), None, "another file in its place");
        assert!(watch.after(Os::Linux, &profile(true), &log, "end_turn", Some(0)).is_some());
        let first = Watch::before(Os::Linux, &profile(false), &log, "/p", OWN);
        assert!(first.after(Os::Linux, &profile(true), &log, "end_turn", Some(0)).is_some(), "one the prompt created");
    }

    #[test]
    fn agy_t3code_a40_the_errors_texts_as_agy_writes_them() {
        // OUTCOME:22-48: a message stops at the next error, and each start reads its own span.
        assert_eq!(api_error("Error 500, Message: a Error 503, Message: b, Status: UNAVAILABLE"), Some(ApiError { http: 503, message: "b", status: "UNAVAILABLE" }));
        assert_eq!(api_error("Error 500, Message: , Status: INTERNAL"), None, "a message has a character");
        assert_eq!(api_error("Error 500, Message: x, Status: lower"), None);
        assert_eq!(api_error("Error 50, Message: x, Status: INTERNAL"), None);
        assert_eq!(status_error("xPERMISSION_DENIED (code 403): no\u{7f}rest"), Some(ApiError { http: 403, message: "no", status: "PERMISSION_DENIED" }));
        assert_eq!(status_error("denied (code 403): no"), None);
        assert_eq!(status_error("NOT_FOUND (code 404): \u{1}"), None);
        let reset = |text: &str| reset_at(text, Some(1_000));
        assert_eq!(reset("[quotaResetDelay:1h2m3.5s]"), Some(1_000 + 3_600_000 + 120_000 + 3_500));
        assert_eq!(reset("[quotaResetDelay:5ms x]"), Some(1_005));
        assert_eq!(reset("[quotaResetDelay:1.5µs x]"), Some(1_001));
        assert_eq!(reset("Resets in 500us"), Some(1_001), "sub-ms delay rounds up to at least now + 1");
        assert_eq!(reset("Resets in 99999999999999999999h"), None, "finite delay overflowing i64::MAX is rejected");
        let huge = format!("Resets in {}h", "9".repeat(320));
        assert_eq!(reset(&huge), None, "infinite f64 delay is rejected");
        assert_eq!(reset("retryDelay:2s]"), Some(3_000));
        assert_eq!([reset("quotaResetDelay:5s"), reset("quotaResetDelay:0s]"), reset("xquotaResetDelay:5s]"), reset("quotaResetDelay:5d]")], [None; 4]);
        assert_eq!(reset("quotaResetTimeStamp:2026-11-09] quotaResetDelay:5s]"), Some(1_794_182_400_000));
        assert_eq!(reset_at("quotaResetDelay:5s]", None), None, "a delay with nothing to count from");
        assert_eq!(reset("Rate limit exceeded. Resets in 4m42s."), Some(1_000 + 4 * 60_000 + 42_000));
        assert_eq!(reset("Resets in 1h30m"), Some(1_000 + 5_400_000));
        assert_eq!(reset("Resets in 5s.2"), None, "decimal after unit does not match (?!\\w|\\.\\d)");
        assert_eq!(reset("Resets in 5sx"), None, "word char after unit does not match");
        assert_eq!(failure("end_turn", Some(&Step { kind: ERROR_STEP, status: None, payload: None, reached_model: true }), None).map(|f| (f.message, f.code, f.retryable)), Some(("Antigravity stopped this turn because of an error.".into(), None, false)));
        // `\breason:QUOTA_EXHAUSTED\b`.
        let quota_word = |text: &str| failure("end_turn", Some(&Step { kind: ERROR_STEP, status: None, payload: Some(text.as_bytes().to_vec()), reached_model: false }), None).map(|f| f.class);
        assert_eq!(quota_word("reason:QUOTA_EXHAUSTED]"), Some(Class::UsageLimit));
        assert_eq!([quota_word("reason:QUOTA_EXHAUSTED_X"), quota_word("xreason:QUOTA_EXHAUSTED")], [Some(Class::Provider); 2]);
    }

    #[test]
    fn agy_t3code_a40_validation_required_and_retired_completion() {
        // AntigravityTurnOutcome.test.ts: VALIDATION_REQUIRED JSON parsing & URL validation.
        let verify_body = |url: Option<&str>| {
            let meta = match url {
                Some(u) => serde_json::json!({"validation_url": u}),
                None => serde_json::json!({}),
            };
            let body = serde_json::json!({
                "error": {
                    "code": 403,
                    "message": "Verify your account to continue.",
                    "status": "PERMISSION_DENIED",
                    "details": [{
                        "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                        "reason": "VALIDATION_REQUIRED",
                        "domain": "cloudcode-pa.googleapis.com",
                        "metadata": meta,
                    }]
                }
            });
            format!("PERMISSION_DENIED (code 403): Verify your account\n\n{body}")
        };
        let check_body = |text: String| failure("end_turn", Some(&Step { kind: ERROR_STEP, status: None, payload: Some(text.into_bytes()), reached_model: false }), Some(0));
        let v3 = "https://accounts.google.com/v3/signin/continue?dsh=S123&continue=https%3A%2F%2Fcode.google.com";
        let got = check_body(verify_body(Some(v3)));
        assert_eq!(
            got,
            Some(Failure {
                class: Class::Permission,
                message: "Verify your Google account, then retry this turn.".into(),
                code: Some("VALIDATION_REQUIRED".into()),
                retryable: false,
                reset_at: None,
                broken: false,
                resume_with: None,
                verification_url: Some(v3.into()),
            })
        );
        let legacy = "https://accounts.google.com/signin/continue?sarp=1";
        assert_eq!(check_body(verify_body(Some(legacy))).and_then(|f| f.verification_url), Some(legacy.into()));
        // Spoofed host, control char, or fragment drops the URL while still reporting VALIDATION_REQUIRED.
        for bad in [
            "https://accounts.google.com.example.invalid/v3/signin/continue?x=1",
            "https://accounts.google.com/v3/signin/continue?x=\u{0007}",
            "https://accounts.google.com/v3/signin/continue?x=1#frag",
            "http://accounts.google.com/v3/signin/continue?x=1",
        ] {
            let f = check_body(verify_body(Some(bad)));
            assert_eq!(f.as_ref().map(|f| (f.class, f.code.as_deref(), f.verification_url.as_deref())), Some((Class::Permission, Some("VALIDATION_REQUIRED"), None)), "{bad}");
        }
        assert_eq!(check_body(verify_body(None)).map(|f| (f.class, f.verification_url)), Some((Class::Permission, None)));

        // Retired silent prompt with DONE PLANNER_RESPONSE reports Outcome::Completed.
        let log = Steps::default();
        let fake = profile(true);
        let watch = Watch::before(Os::Linux, &fake, &log, "/p", OWN);
        log.steps.borrow_mut().push((USER_INPUT, Some(DONE_STATUS), b"Hi".to_vec()));
        log.steps.borrow_mut().push((PLANNER_RESPONSE, Some(DONE_STATUS), b"Done.".to_vec()));
        assert_eq!(watch.check(Os::Linux, &fake, &log, "end_turn", None, true), Outcome::Completed);
        assert_eq!(watch.check(Os::Linux, &fake, &log, "end_turn", Some(0), false), Outcome::None, "non-retired prompt returns None");
        let watch2 = Watch::before(Os::Linux, &fake, &log, "/p", OWN);
        log.steps.borrow_mut().push((PLANNER_RESPONSE, Some(2), b"Running...".to_vec()));
        assert_eq!(watch2.check(Os::Linux, &fake, &log, "end_turn", None, true), Outcome::None, "non-DONE planner response is not completed");
    }

    #[test]
    fn agy_t3code_a65_the_reads_are_upstreams_queries_and_limits() {
        // OUTCOME:68-110, 20-21.
        assert_eq!((BUSY_TIMEOUT_MS, PAYLOAD_MAX, MODEL_STEP, DONE_STATUS), (100, 16_384, 15, 3));
        assert!(HAS_STATUS.contains("pragma_table_info('steps')") && HAS_STATUS.contains("status"));
        assert!(LAST_STEP.contains("substr(step_payload, 1, ?)") && LAST_STEP.ends_with("WHERE idx > ? ORDER BY idx DESC LIMIT 1"));
        assert!(LAST_STEP_WITH_STATUS.contains("status AS status") && LAST_STEP_WITH_STATUS.ends_with("WHERE idx > ? ORDER BY idx DESC LIMIT 1"));
        assert!(HAS_STEP.ends_with("LIMIT 1"));
    }
}
