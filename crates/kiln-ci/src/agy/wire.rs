//! What kiln sends agy and answers it over ACP, as t3code f58085a1c2 does (docs/research/agy-t3code/README.md:
//! A10, A20-A25, A31-A38, A42-A51, A60-A63). Upstream paths are short names from that file's head. Messages are
//! built in upstream's key order, the order its schemas declare their fields in and not its object literals': Effect
//! encodes every request's params but `initialize`'s through its method's schema
//! (packages/effect-acp/src/rpc.ts:144-280; .repos/effect/packages/effect/src/SchemaAST.ts:3143-3178). kiln's binary
//! keeps the order it's written in (serde_json's `preserve_order`), as this crate's tests do.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::Method;

pub mod ask;
pub mod files;
pub mod flight;
pub mod link;
pub mod outcome;
pub mod prompt;
pub mod reads;
pub mod records;
pub mod settings;
pub mod turn;

/// An error kiln answers one of agy's requests with, or refuses one of its own with: JSON-RPC's code and message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl RpcError {
    /// effect-acp's `invalidParams` (packages/effect-acp/src/errors.ts:386-392).
    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self { code: -32602, message: message.into() }
    }

    /// effect-acp's `resourceNotFound` (packages/effect-acp/src/errors.ts:428-433).
    pub fn not_found(message: impl Into<String>) -> Self {
        Self { code: -32002, message: message.into() }
    }

    /// effect-acp's `internalError` (packages/effect-acp/src/errors.ts:407-418).
    pub fn internal(message: impl Into<String>) -> Self {
        Self { code: -32603, message: message.into() }
    }

    /// A49: what every request kiln doesn't serve gets (packages/effect-acp/src/errors.ts:379-384;
    /// packages/effect-acp/src/_internal/shared.ts:48-50).
    pub fn method_not_found(method: &str) -> Self {
        Self { code: -32601, message: format!("Method not found: {method}") }
    }

    /// Its JSON-RPC form (packages/effect-acp/src/errors.ts:436-442).
    pub fn json(&self) -> Value {
        json!({"code": self.code, "message": self.message})
    }
}

/// A60: a request's frame, `id` last, as Effect's JSON-RPC codec writes it
/// (.repos/effect/packages/effect/src/rpc/RpcSerialization.ts:497-511). kiln sends none of its trace fields and numbers
/// requests from 1 (Decisions).
pub fn request(id: u64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": method, "params": params, "id": id})
}

/// A process kiln runs agy as (A20, A31): one a conversation runs in, or a helper (a sign-in, the model catalog, a
/// sign-out, an install's check), which reads no files for agy and asks no one anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Process {
    Conversation,
    Helper,
}

/// A20: `initialize`'s params. effect-acp sends ACP 2's `info` and `capabilities` beside ACP 1's
/// `clientCapabilities` and `clientInfo` (CLIENT:693-717), the runtime asks for session notices and compaction
/// (RT:1873-1888), and the driver offers file reads to conversations alone (ACP:131-139; ADAPTER:2915-2924). kiln
/// names itself where upstream names t3-code (Decisions, identity; ACP:107-112).
pub fn initialize(process: Process, version: &str) -> Value {
    let info = json!({"name": "kiln", "title": "kiln", "version": version});
    let conversation = process == Process::Conversation;
    let mut client = Map::new();
    client.insert("fs".into(), json!({"readTextFile": conversation, "writeTextFile": false}));
    client.insert("terminal".into(), json!(false));
    client.insert("session".into(), json!({"notices": {}, "compaction": {}}));
    let mut capabilities = Map::new();
    if conversation {
        client.insert("elicitation".into(), json!({"form": {}}));
        capabilities.insert("elicitation".into(), json!({"form": {}}));
    }
    json!({"protocolVersion": 2, "info": info.clone(), "capabilities": capabilities, "clientCapabilities": client, "clientInfo": info})
}

/// One of agy's `authMethods`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthMethod {
    pub id: String,
    /// Its `type`, where it says one.
    pub kind: Option<String>,
}

/// What agy's answer to `initialize` says (A22), each field read as upstream reads it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Agent {
    /// `agentInfo.version`.
    pub version: Option<String>,
    /// `agentCapabilities._meta.antigravity.systemPrompt.append` is `true` (ACP:86-95).
    pub system_prompt: bool,
    /// `agentCapabilities.loadSession` is `true` (ADAPTER:8099).
    pub load: bool,
    /// `sessionCapabilities.resume`, `.close` and `.additionalDirectories` are there and not null (RT:2378-2384,
    /// 2427; ADAPTER:10129-10130).
    pub resume: bool,
    pub close: bool,
    pub directories: bool,
    /// `promptCapabilities.image`, `.audio` and `.embeddedContext` are `true` (ACP:440-446).
    pub image: bool,
    pub audio: bool,
    pub embedded: bool,
    /// `mcpCapabilities.acp` and `.http` are `true` (RT:2363-2373).
    pub mcp_acp: bool,
    pub mcp_http: bool,
    /// `agentCapabilities.auth.logout` is there (AUTH:614).
    pub logout: bool,
    /// `authMethods`, none where it sends none (RT:2398-2411).
    pub methods: Option<Vec<AuthMethod>>,
}

impl Agent {
    pub fn read(result: &Value) -> Agent {
        let caps = result.get("agentCapabilities");
        let at = |p: &str| caps.and_then(|c| c.pointer(p));
        let is_true = |p: &str| at(p).and_then(Value::as_bool) == Some(true);
        let given = |p: &str| at(p).is_some_and(|v| !v.is_null());
        let truthy = |p: &str| at(p).is_some_and(|v| !matches!(v, Value::Null | Value::Bool(false)) && v.as_f64() != Some(0.0) && v.as_str() != Some(""));
        let methods = result.get("authMethods").and_then(Value::as_array).map(|ms| {
            ms.iter()
                .filter_map(|m| Some(AuthMethod { id: m.get("id")?.as_str()?.to_owned(), kind: m.get("type").and_then(Value::as_str).map(str::to_owned) }))
                .collect()
        });
        Agent {
            version: result.pointer("/agentInfo/version").and_then(Value::as_str).map(str::to_owned),
            system_prompt: is_true("/_meta/antigravity/systemPrompt/append"),
            load: is_true("/loadSession"),
            resume: given("/sessionCapabilities/resume"),
            close: given("/sessionCapabilities/close"),
            directories: given("/sessionCapabilities/additionalDirectories"),
            image: is_true("/promptCapabilities/image"),
            audio: is_true("/promptCapabilities/audio"),
            embedded: is_true("/promptCapabilities/embeddedContext"),
            mcp_acp: is_true("/mcpCapabilities/acp"),
            mcp_http: is_true("/mcpCapabilities/http"),
            logout: truthy("/auth/logout"),
            methods,
        }
    }

    /// A37, A22: agy 1.5.0 and later take a prompt sent during a turn as a steer (ACP:61-84). The version's leading
    /// `X.Y.Z`, after JS's trim, is what's read.
    pub fn steers(&self) -> bool {
        self.version.as_deref().and_then(|v| leading_triple(trim(v))).is_some_and(|v| v >= STEERING)
    }
}

/// `agy acp` 1.5.0 steers a running turn with the next prompt (ACP:76-77).
const STEERING: (u64, u64, u64) = (1, 5, 0);

/// Below this, agy only serves allowlisted editors; 1.5.1 (`OPEN_MODEL_ACCESS_RELEASE`) offers
/// every model to every ACP client (ACP:75-91, DRV:317-342).
const BROKEN_BELOW: (u64, u64, u64) = (1, 5, 1);

/// Upstream's manifest's recommended range, the target its refusal names (MAN:93;
/// packages/provider-core/src/server/compatibility.ts:20-22).
const RECOMMENDED: &str = ">=1.5.12 <2";

/// A22, A12: why a start refuses agy's version, once `initialize` answers (DRV:317-357): one A12 reads as below
/// 1.5.1 (`OPEN_MODEL_ACCESS_RELEASE`). A version A12 can't read is refused by nothing
/// (apps/server/src/provider/providerCompatibility.ts:84-91).
pub fn refuses(version: &str) -> Option<String> {
    let unprefixed = version.strip_prefix('v').unwrap_or(version);
    let stable = manifest_version(unprefixed)?;
    (stable < BROKEN_BELOW).then(|| format!("Antigravity {version} does not work with kiln. Update Antigravity to {RECOMMENDED}, then retry."))
}

/// The manifest's `versionPattern`, `^(?:agy_acp_server_)?(\d+\.\d+\.\d+)(?:-[0-9A-Za-z.-]+)?$` (MAN:92).
fn manifest_version(v: &str) -> Option<(u64, u64, u64)> {
    let v = v.strip_prefix("agy_acp_server_").unwrap_or(v);
    let (triple, rest) = v.split_once('-').map_or((v, None), |(t, r)| (t, Some(r)));
    if let Some(rest) = rest
        && (rest.is_empty() || !rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-'))
    {
        return None;
    }
    let mut parts = triple.split('.');
    let mut number = || parts.next().filter(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())).and_then(|p| p.parse::<u64>().ok());
    let read = (number()?, number()?, number()?);
    parts.next().is_none().then_some(read)
}

/// `/^(\d+)\.(\d+)\.(\d+)/` (ACP:61-64): a version's leading triple, digits past `u64` read as its largest.
fn leading_triple(v: &str) -> Option<(u64, u64, u64)> {
    let mut rest = v;
    let mut number = |last: bool| {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        let (head, tail) = rest.split_at_checked(digits)?;
        if head.is_empty() {
            return None;
        }
        rest = if last { tail } else { tail.strip_prefix('.')? };
        Some(head.parse::<u64>().unwrap_or(u64::MAX))
    };
    Some((number(false)?, number(false)?, number(true)?))
}

/// A23: `authenticate` with the account's method, sent right after `initialize` with no time limit by every process
/// that opens a session, whether agy lists the method or not (ACP:124-125; RT:2495-2506).
pub fn authenticate(method: Method) -> Value {
    json!({"methodId": method.id()})
}

/// A24: after `-32000` from the start's `session/new` or `session/resume`, the `authenticate` params to send again
/// before the one retry, or why there is no retry (RT:2393-2437).
pub fn reauthenticate(agent: &Agent, method: Method) -> Result<Value, String> {
    let id = method.id();
    let listed = agent.methods.as_ref().map(|ms| ms.iter().find(|m| m.id == id));
    match listed {
        Some(None) => Err(format!("ACP agent did not advertise configured authentication method \"{id}\"")),
        Some(Some(AuthMethod { kind: Some(kind), .. })) if kind != "agent" => {
            Err(format!("ACP authentication method \"{id}\" requires {kind} authentication, which cannot run inside a headless provider session"))
        }
        _ => Ok(authenticate(method)),
    }
}

/// A25: an error that means agy wants a sign-in: `-32000`, or the `-32603` agy 1.5 answers `authenticate` with when
/// it has neither a sign-in nor a display (AUTHSUP:167-177).
pub fn needs_sign_in(code: i64, message: &str) -> bool {
    code == -32000 || (code == -32603 && message.starts_with("No browser is available here"))
}

/// A25: kiln's words where upstream says "Sign in to Antigravity in Settings before you continue." (AUTHSUP:30-31).
pub const SIGN_IN_REQUIRED: &str = "Sign in to Antigravity with /login before you continue.";

/// A33: a start that finds neither way to open a stored session (RT:2441-2446).
pub const NO_RESUME: &str = "ACP agent does not advertise session/load or session/resume support";

/// How a session opens (A31, A33).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Open<'a> {
    New,
    Resume(&'a str),
    Load(&'a str),
}

/// What a session opens with: its folder, the folders a person added past it, kiln's MCP servers in the form agy
/// takes them ([`mcp_servers`]), and kiln's standing text for agy's system prompt (Decisions: kiln's
/// installed-skills list).
#[derive(Debug, Clone, PartialEq)]
pub struct Opening<'a> {
    pub cwd: &'a str,
    pub dirs: &'a [String],
    pub mcp: Vec<Value>,
    pub system_prompt: Option<&'a str>,
}

/// A31, A33: the method and params that open a session, each method's in its own schema's order
/// (packages/effect-acp/src/_generated/schema.gen.ts:5082-5106, 5160-5193;
/// packages/effect-acp/src/_generated/schema-v1.gen.ts:5363-5388). `additionalDirectories` goes only where agy
/// advertises it and there are folders, `_meta.antigravity.systemPrompt.append` only where it advertises that and only
/// for a conversation, and a helper's `mcpServers` is `[]` (RT:2376-2387, 2452-2482; ACP:97-104).
pub fn session(agent: &Agent, process: Process, open: Open<'_>, with: &Opening<'_>) -> (&'static str, Value) {
    let conversation = process == Process::Conversation;
    let cwd = Some(json!(with.cwd));
    let dirs = (conversation && agent.directories && !with.dirs.is_empty()).then(|| json!(with.dirs));
    let mcp = Some(if conversation { Value::Array(with.mcp.clone()) } else { json!([]) });
    let meta = with
        .system_prompt
        .filter(|text| conversation && agent.system_prompt && !text.is_empty())
        .map(|text| json!({"antigravity": {"systemPrompt": {"append": text}}}));
    let (method, fields) = match open {
        Open::New => ("session/new", vec![("cwd", cwd), ("additionalDirectories", dirs), ("mcpServers", mcp), ("_meta", meta)]),
        Open::Resume(id) => ("session/resume", vec![("sessionId", Some(json!(id))), ("cwd", cwd), ("additionalDirectories", dirs), ("mcpServers", mcp), ("_meta", meta)]),
        Open::Load(id) => ("session/load", vec![("mcpServers", mcp), ("cwd", cwd), ("additionalDirectories", dirs), ("sessionId", Some(json!(id))), ("_meta", meta)]),
    };
    let params: Map<String, Value> = fields.into_iter().filter_map(|(key, value)| Some((key.to_owned(), value?))).collect();
    (method, Value::Object(params))
}

/// kiln's MCP server in each form it can give it agy (A32).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct KilnMcp {
    /// kiln serves it over ACP itself (`mcp/connect` and its messages).
    pub acp: bool,
    /// Its endpoint and the `Authorization` value for it, where kiln serves it over HTTP.
    pub http: Option<(String, String)>,
    /// The stdio form, `kiln reach mcp` (`crates/kiln/src/reach/mcp.rs`).
    pub stdio: Vec<Value>,
}

/// A32: the MCP servers a conversation sends, by agy's `mcpCapabilities`: over ACP, else over HTTP, else stdio
/// (RT:2360-2374; ADAPTER:1082-1122, `kiln` where upstream says `t3-code`).
pub fn mcp_servers(agent: &Agent, kiln: &KilnMcp) -> Vec<Value> {
    if agent.mcp_acp && kiln.acp {
        return vec![json!({"type": "acp", "name": "kiln", "serverId": "kiln"})];
    }
    if agent.mcp_http
        && let Some((url, authorization)) = &kiln.http
    {
        return vec![json!({"type": "http", "name": "kiln", "url": url, "headers": [{"name": "Authorization", "value": authorization}]})];
    }
    kiln.stdio.clone()
}

/// A34: `session/close`'s params, sent only at a session's teardown (RT:2767-2777).
pub fn close(session: &str) -> Value {
    json!({"sessionId": session})
}

/// A34: whether a teardown sends `session/close`: where agy advertises it, with no teardown or restart under way and
/// no answer of kiln's to one of agy's requests outstanding. A prompt still open doesn't hold it back
/// (ADAPTER:10103-10108, 10127-10148).
pub fn closes(agent: &Agent, restarting: bool, outstanding: bool) -> bool {
    agent.close && !restarting && !outstanding
}

/// A61: how long kiln waits for agy's answer to a request, in seconds: 90 for `initialize`, `session/new`,
/// `session/load` and a start's `session/resume` (RT:87-89, 1404-1420), 10 for `session/close` (ADAPTER:10141-10143).
/// The rest, `authenticate`, `session/set_config_option`, `session/prompt` and a later `session/resume`, wait as long
/// as it takes.
pub fn timeout_secs(method: &str, starting: bool) -> Option<u64> {
    match method {
        "initialize" | "session/new" | "session/load" => Some(90),
        "session/resume" if starting => Some(90),
        "session/close" => Some(10),
        _ => None,
    }
}

/// A61: what a start says when agy doesn't answer in time (RT:1404-1420).
pub fn timed_out(method: &str) -> String {
    format!("{method} timed out waiting for RPC response")
}

/// A37: agy's answer to a prompt it got while still busy with the last; it's sent again (ADAPTER:161-165).
pub fn busy(message: &str) -> bool {
    message.starts_with("Agent is already processing")
}

/// A37: how often a prompt agy turned away as busy is sent again, until the turn stops (ADAPTER:153, 195-215).
pub const BUSY_RETRY_SECS: u64 = 1;

/// A51: a turn's tokens, its prompts' together (ADAPTER:340-359, 9296-9300).
pub fn add_usage(total: Option<Value>, usage: &Value) -> Option<Value> {
    let Some(more) = usage.as_object() else { return total };
    let Some(Value::Object(total)) = total else { return Some(usage.clone()) };
    let count = |of: &Map<String, Value>, key: &str| of.get(key).and_then(Value::as_u64);
    let sum = |key: &str| match (count(&total, key), count(more, key)) {
        (None, None) => None,
        (a, b) => Some((key.to_owned(), json!(a.unwrap_or(0).saturating_add(b.unwrap_or(0))))),
    };
    let keys = ["totalTokens", "inputTokens", "outputTokens", "thoughtTokens", "cachedReadTokens", "cachedWriteTokens"];
    Some(Value::Object(keys.into_iter().filter_map(sum).collect()))
}

/// A38: `session/cancel`'s params (RT:2614-2621).
pub fn cancel(session: &str) -> Value {
    json!({"sessionId": session})
}

/// A38: how long a cancel waits for the prompt it stops to be sent, and then for that prompt to end (RT:91,
/// 2622-2655).
pub const CANCEL_SECS: u64 = 15;

/// A38: what Stop says when agy didn't end its prompt in time, and its process was stopped (RT:2645-2653).
pub const CANCEL_FAILED: &str = "The ACP agent did not finish cancellation. Its process was stopped.";

/// A62: a message that compacts: `/compact` alone, with no attachments (ADAPTER:990-992).
pub fn compacts(text: &str, attachments: usize) -> bool {
    trim(text) == "/compact" && attachments == 0
}

/// A62: how long `/compact` waits for the commands agy advertises for its session (ADAPTER:155, 9590-9601).
pub const COMPACT_WAIT_SECS: u64 = 2;

/// A62: what `/compact` does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compact {
    /// agy advertises `compact`: it goes as an ordinary prompt.
    Send,
    /// Its commands haven't come yet: wait, up to [`COMPACT_WAIT_SECS`].
    Wait,
    /// It doesn't advertise `compact` (or didn't in time): refused here.
    Refuse,
}

/// A62: `/compact` given the commands agy advertised for the session, none where they haven't come (ADAPTER:9590-9614).
pub fn compact(commands: Option<&[&str]>) -> Compact {
    match commands {
        None => Compact::Wait,
        Some(names) if names.contains(&"compact") => Compact::Send,
        Some(_) => Compact::Refuse,
    }
}

/// A62: kiln's words where upstream raises `ProviderCompactionUnsupportedError` (ADAPTER:9602-9614).
pub const COMPACT_REFUSED: &str = "Antigravity doesn't offer /compact in this session.";

/// A63: `/goal` as upstream reads a message (packages/contracts/src/orchestrationV2.ts:683-704).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Goal {
    Show,
    Clear,
    Pause,
    Resume,
    Set(String),
}

/// A63: the `/goal` a message is: `/goal` and its argument, trimmed, with no attachments.
pub fn goal(text: &str, attachments: usize) -> Option<Goal> {
    if attachments > 0 {
        return None;
    }
    let rest = trim(text).strip_prefix("/goal")?;
    if !rest.is_empty() && !rest.starts_with(is_space) {
        return None;
    }
    let argument = trim(rest);
    Some(match argument.to_lowercase().as_str() {
        "" | "edit" => Goal::Show,
        "clear" => Goal::Clear,
        "pause" => Goal::Pause,
        "resume" => Goal::Resume,
        _ => Goal::Set(argument.to_owned()),
    })
}

/// A63: why every `/goal` but `/goal <objective>` is refused where agy has its own goal command
/// (apps/server/src/orchestration-v2/Orchestrator.ts:1702-1717).
pub const GOAL_REFUSED: &str = "Antigravity accepts /goal followed by an objective. Interrupt the running turn, then ask Antigravity to stop the current goal.";

/// What a message sent while a turn runs does (A37, A63).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum During {
    /// A second `session/prompt` into the turn, with no cancel.
    Steer,
    /// It waits for the turn's end.
    Wait,
    /// The turn is stopped first (A38), then it goes as a new prompt: `/goal <objective>`.
    StopFirst,
}

/// A37, A63: a message sent during a turn. `now`: the person asked for it to go now rather than wait. `goal`: the
/// message is `/goal <objective>` and agy has its own goal command. `alone`: it's a slash command ([`slash_command`]),
/// or the running turn's message takes no steers ([`maintenance`]). A new message never cancels the turn
/// (ADAPT:254-258; ADAPTER:9957-10093); `/goal <objective>` never steers it
/// (apps/server/src/orchestration-v2/Orchestrator.ts:7527-7534, 7648-7670); agy would run a steered command in place of
/// the turn's task, so commands wait (apps/server/src/orchestration-v2/CommandPolicy.ts:117-136).
pub fn during(steers: bool, now: bool, goal: bool, alone: bool) -> During {
    if goal {
        During::StopFirst
    } else if now && steers && !alone {
        During::Steer
    } else {
        During::Wait
    }
}

/// A36, A62, A63: a turn's own message as it goes to agy, before its attachments' lines: trimmed, as upstream's flavor
/// with attachment blocks of its own sends it (ADAPTER:9176; ADAPT:228). A steer's goes as it is (ADAPTER:10024-10031).
pub fn turn_text(text: &str) -> &str {
    trim(text)
}

/// A37: a message that only invokes a slash command, such as `/context all`, and isn't a path such as `/src/a.ts`:
/// `/^\/[\w:-]+(?:\s|$)/u` on its trimmed text, with no attachments (packages/shared/src/composerTrigger.ts:164-170).
pub fn slash_command(text: &str, attachments: usize) -> bool {
    let Some(rest) = trim(text).strip_prefix('/') else { return false };
    let mut after = rest.chars().skip_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '-'));
    let named = rest.starts_with(|c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '-'));
    attachments == 0 && named && after.next().is_none_or(is_space)
}

/// A37, A62: a message whose turn takes no steers: `/compact` or `/logout` alone, in any case, with no attachments
/// (apps/server/src/orchestration-v2/CommandPolicy.ts:74-83, 131-136).
pub fn maintenance(text: &str, attachments: usize) -> bool {
    attachments == 0 && matches!(trim(text).to_lowercase().as_str(), "/compact" | "/logout")
}

/// The updates agy sends while its session starts that upstream keeps (RT:1823-1838, 3042-3051).
const STARTUP_UPDATES: [&str; 3] = ["current_mode_update", "config_option_update", "available_commands_update"];

/// A33, A51: whether kiln takes a `session/update`: none marked `_meta.isReplay`, none for the session being loaded,
/// while a session starts only its settings and commands, and after that only its own session's. A user's own chunk
/// is taken only in loaded history, which kiln doesn't take (RT:1800-1857;
/// packages/provider-acp/src/server/runtimeModel.ts:1322-1325).
pub fn takes_update(params: &Value, session: Option<&str>, loading: Option<&str>) -> bool {
    if params.pointer("/_meta/isReplay").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    let of = params.get("sessionId").and_then(Value::as_str);
    if loading.is_some() && of == loading {
        return false;
    }
    let kind = params.pointer("/update/sessionUpdate").and_then(Value::as_str).unwrap_or("");
    match session {
        None => STARTUP_UPDATES.contains(&kind),
        Some(own) => of == Some(own) && kind != "user_message_chunk",
    }
}

/// JS's whitespace (`String.prototype.trim`, regexes' `\s`): Unicode's but U+0085, and U+FEFF.
pub(crate) fn is_space(c: char) -> bool {
    c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}')
}

/// JS's `trim()`.
pub(crate) fn trim(s: &str) -> &str {
    s.trim_matches(is_space)
}

/// JS's `.length`: UTF-16 code units.
pub(crate) fn js_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// `text` cut to `limit` UTF-16 units with `...`, a character a cut would split left out whole
/// (PROTO:124-136).
pub(crate) fn bound(text: &str, limit: usize) -> String {
    if js_len(text) <= limit {
        return text.to_owned();
    }
    let keep = limit.saturating_sub(3);
    let mut used = 0;
    let mut out: String = text
        .chars()
        .take_while(|c| {
            used += c.len_utf16();
            used <= keep
        })
        .collect();
    out.push_str("...");
    out
}

#[cfg(test)]
mod tests;
