//! What kiln says to a helper process, one a person sees no session of: the one after a sign-in and on a refresh, which
//! learns each model's thinking levels (A46), and the one that signs out (A30). Upstream's is the runtime its driver
//! throws away (DRV:378-420, 496-525) and its sign-out (AUTH:611-620). PROV is upstream's
//! `apps/server/src/provider/AntigravityProvider.ts`; the other short names are the contract's. The kiln crate runs
//! the process: agy's lines come in, the lines to write and what they came to go out.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::Method;
use super::wire::{self, Agent, Open, Opening, Process, RpcError, ask, link, settings, trim};

/// What a helper is started for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Task {
    /// A session in `cwd`, the helper's own temp folder, and each model's thinking levels (A46).
    Catalog { cwd: String },
    /// agy's own `logout`, with no `authenticate` (A23, A30).
    Logout,
}

/// One of the account's models (PROV:78-123).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Model {
    pub id: String,
    pub name: String,
    /// The thinking levels it takes, in agy's order.
    pub levels: Vec<String>,
    /// The one agy has selected.
    pub default: bool,
}

/// Why agy didn't do what it was started for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// kiln's own words for it, whole (upstream's `ProviderSetupError`).
    Said(String),
    /// agy asked for a sign-in none in progress takes (A10, A25).
    SignIn,
    /// agy answered a request with an error: `details` is its data's, where that is a string.
    Refused { method: &'static str, code: i64, message: String, details: Option<String> },
    /// Its process ended first.
    Exited { code: Option<i32>, signal: Option<String> },
    /// Its output isn't ACP, or an answer came too late (upstream's `AcpTransportError`).
    Transport(String),
    /// The whole operation's time was over.
    Late,
}

impl Failure {
    /// A25: the account is signed out (A29; AUTHSUP:170-177).
    pub fn needs_sign_in(&self) -> bool {
        match self {
            Failure::SignIn => true,
            Failure::Refused { code, message, .. } => wire::needs_sign_in(*code, message),
            Failure::Said(_) | Failure::Exited { .. } | Failure::Transport(_) | Failure::Late => false,
        }
    }
}

/// What a helper's step comes to.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// A line for agy's stdin, with its newline.
    Write(String),
    /// agy answered `initialize`.
    Initialized,
    /// A loopback sign-in link agy printed, for the sign-in that takes it (A27).
    Link(String),
    /// Its session opened: the account is signed in (A29), and the session's files go once the process has closed (A35).
    Started { session: String },
    /// It's over: the models, none for a sign-out. `force`: its process is stopped as A59 forces a stop, else it closes.
    Done { result: Result<Vec<Model>, Failure>, force: bool },
}

/// agy without `auth.logout` (AUTH:614-618).
pub const NO_LOGOUT: &str = "This Antigravity version does not support sign-out. Update Antigravity.";

/// The helper's side of one process.
#[derive(Debug)]
pub struct Helper {
    task: Task,
    method: Method,
    version: String,
    takes_links: bool,
    id: u64,
    waiting: Option<Waiting>,
    agent: Agent,
    authenticated_again: bool,
    session: Option<String>,
    /// The last `config_option_update` before the session opened, taken once it has (RT:1820-1838).
    early: Option<(String, Vec<Value>)>,
    config: Vec<Value>,
    /// `session/new`'s `models`, read while nothing newer came (PROV:411, 466).
    legacy: Option<Value>,
    /// The `config_option_update`s taken.
    updates: u64,
    /// Each model's thinking levels as it reported them when selected; none where it has none (PROV:241-251).
    levels: Vec<(String, Option<Vec<String>>)>,
    sweep: VecDeque<String>,
    stderr: link::Stderr,
    over: bool,
}

/// The one request agy hasn't answered: the start and the model sweep wait for each answer (DRV:520-522).
#[derive(Debug)]
struct Waiting {
    id: u64,
    asked: Asked,
    by: Option<i64>,
    updates: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asked {
    Initialize,
    Authenticate,
    Session,
    Model,
    Logout,
}

impl Asked {
    fn method(self) -> &'static str {
        match self {
            Asked::Initialize => "initialize",
            Asked::Authenticate => "authenticate",
            Asked::Session => "session/new",
            Asked::Model => "session/set_config_option",
            Asked::Logout => "logout",
        }
    }
}

impl Helper {
    /// A helper of kiln `version` for an account that signs in with `method`. `takes_links`: a sign-in takes the
    /// loopback links agy prints (A27); outside one a link ends it (A10).
    pub fn new(task: Task, method: Method, version: &str, takes_links: bool) -> Helper {
        Helper {
            task,
            method,
            version: version.to_owned(),
            takes_links,
            id: 0,
            waiting: None,
            agent: Agent::default(),
            authenticated_again: false,
            session: None,
            early: None,
            config: Vec::new(),
            legacy: None,
            updates: 0,
            levels: Vec::new(),
            sweep: VecDeque::new(),
            stderr: link::Stderr::default(),
            over: false,
        }
    }

    /// Its process started, at `now` (Unix ms).
    pub fn start(&mut self, now: i64) -> Vec<Event> {
        let params = wire::initialize(Process::Helper, &self.version);
        vec![self.ask(Asked::Initialize, &params, now)]
    }

    /// A line of agy's stdout, its line break included (A10, A60).
    pub fn stdout(&mut self, line: &str, now: i64) -> Vec<Event> {
        if self.over {
            return Vec::new();
        }
        match link::stdout(line, self.takes_links) {
            link::Out::Blank => Vec::new(),
            link::Out::Link(url) => vec![Event::Link(url)],
            link::Out::End(link::End::SignIn) => self.done(Err(Failure::SignIn), false),
            link::Out::End(end) => self.done(Err(Failure::Transport(end.words().to_owned())), false),
            link::Out::Messages(messages) => messages.iter().flat_map(|m| self.message(m, now)).collect(),
        }
    }

    /// The next of agy's stderr: a link no sign-in takes stops agy by force (A10; RT:1719-1738).
    pub fn stderr(&mut self, text: &str) -> Vec<Event> {
        if self.over {
            return Vec::new();
        }
        let found = self.stderr.feed(text, self.takes_links);
        if found.contains(&link::ErrLine::SignIn) {
            return self.done(Err(Failure::SignIn), true);
        }
        found.into_iter().filter_map(|l| if let link::ErrLine::Link(url) = l { Some(Event::Link(url)) } else { None }).collect()
    }

    /// Its process ended, with `code` where it wasn't a signal.
    pub fn ended(&mut self, code: Option<i32>) -> Vec<Event> {
        if self.over { Vec::new() } else { self.done(Err(Failure::Exited { code, signal: None }), false) }
    }

    /// When an answer is late (A61), if one is waited for with a limit.
    pub fn due(&self) -> Option<i64> {
        self.waiting.as_ref().and_then(|w| w.by)
    }

    /// The time is `now`.
    pub fn tick(&mut self, now: i64) -> Vec<Event> {
        match self.waiting.as_ref().filter(|w| w.by.is_some_and(|by| by <= now)) {
            Some(w) => {
                let late = wire::timed_out(w.asked.method());
                self.done(Err(Failure::Transport(late)), false)
            }
            None => Vec::new(),
        }
    }

    /// A request in upstream's key order (`.repos/effect/packages/effect/src/rpc/RpcSerialization.ts:497-511`).
    fn ask(&mut self, asked: Asked, params: &Value, now: i64) -> Event {
        self.id += 1;
        let method = asked.method();
        let by = wire::timeout_secs(method, true).and_then(|s| i64::try_from(s).ok()).map(|s| now.saturating_add(s.saturating_mul(1_000)));
        self.waiting = Some(Waiting { id: self.id, asked, by, updates: self.updates });
        Event::Write(format!("{{\"jsonrpc\":\"2.0\",\"method\":\"{method}\",\"params\":{params},\"id\":{}}}\n", self.id))
    }

    fn done(&mut self, result: Result<Vec<Model>, Failure>, force: bool) -> Vec<Event> {
        self.over = true;
        self.waiting = None;
        vec![Event::Done { result, force }]
    }

    fn message(&mut self, m: &Value, now: i64) -> Vec<Event> {
        if self.over {
            return Vec::new();
        }
        let params = m.get("params").unwrap_or(&Value::Null);
        match (m.get("method").and_then(Value::as_str), m.get("id").filter(|id| !id.is_null())) {
            (Some(method), Some(id)) => vec![refusal(method, id, params)],
            (Some("session/update"), None) => {
                self.update(params);
                Vec::new()
            }
            (None, Some(id)) => self.answer(id, m, now),
            (Some(_) | None, None) => Vec::new(),
        }
    }

    fn answer(&mut self, id: &Value, m: &Value, now: i64) -> Vec<Event> {
        let Some(w) = self.waiting.take_if(|w| id.as_u64() == Some(w.id)) else { return Vec::new() };
        let null = Value::Null;
        let result = match m.get("error").filter(|e| !e.is_null()) {
            Some(e) => Err(Failure::Refused {
                method: w.asked.method(),
                code: e.get("code").and_then(Value::as_i64).unwrap_or_default(),
                message: e.get("message").and_then(Value::as_str).unwrap_or_default().to_owned(),
                details: e.pointer("/data/details").and_then(Value::as_str).map(str::to_owned),
            }),
            None => Ok(m.get("result").unwrap_or(&null)),
        };
        match (w.asked, result) {
            (Asked::Initialize, Ok(r)) => self.initialized(r, now),
            (Asked::Authenticate, Ok(_)) => vec![self.open(now)],
            (Asked::Session, Ok(r)) => self.opened(r, now),
            (Asked::Session, Err(Failure::Refused { code: -32000, .. })) if !self.authenticated_again => {
                self.authenticated_again = true;
                match wire::reauthenticate(&self.agent, self.method) {
                    Ok(params) => vec![self.ask(Asked::Authenticate, &params, now)],
                    Err(why) => self.done(Err(Failure::Transport(why)), false),
                }
            }
            (Asked::Model, result) => {
                // An update agy sent while the write was under way is newer than its answer (RT:2278-2302).
                if w.updates == self.updates
                    && let Some(options) = result.ok().and_then(|r| r.get("configOptions")).and_then(Value::as_array)
                {
                    self.take(options.clone());
                }
                self.next_model(now)
            }
            (Asked::Logout, Ok(_)) => self.done(Ok(Vec::new()), false),
            (_, Err(why)) => self.done(Err(why), false),
        }
    }

    fn initialized(&mut self, result: &Value, now: i64) -> Vec<Event> {
        self.agent = Agent::read(result);
        let mut out = vec![Event::Initialized];
        match self.task {
            Task::Logout if self.agent.logout => out.push(self.ask(Asked::Logout, &json!({}), now)),
            Task::Logout => out.extend(self.done(Err(Failure::Said(NO_LOGOUT.to_owned())), false)),
            Task::Catalog { .. } => match self.agent.version.as_deref().and_then(wire::refuses) {
                Some(why) => out.extend(self.done(Err(Failure::Said(why)), false)),
                None => out.push(self.ask(Asked::Authenticate, &wire::authenticate(self.method), now)),
            },
        }
        out
    }

    fn open(&mut self, now: i64) -> Event {
        let cwd = match &self.task {
            Task::Catalog { cwd } => cwd.clone(),
            Task::Logout => String::new(),
        };
        let (_, params) = wire::session(&self.agent, Process::Helper, Open::New, &Opening { cwd: &cwd, dirs: &[], mcp: Vec::new(), system_prompt: None });
        self.ask(Asked::Session, &params, now)
    }

    fn opened(&mut self, result: &Value, now: i64) -> Vec<Event> {
        let Some(session) = result.get("sessionId").and_then(Value::as_str).map(str::to_owned) else {
            return self.done(Err(Failure::Transport("Antigravity answered session/new without a session.".to_owned())), false);
        };
        let options = result.get("configOptions").and_then(Value::as_array).cloned().unwrap_or_default();
        self.take(options.clone());
        self.legacy = result.get("models").cloned();
        self.session = Some(session.clone());
        if let Some((_, newer)) = self.early.take().filter(|(of, _)| *of == session) {
            self.take(newer);
            self.updates += 1;
        }
        // Thinking levels differ per model, and agy reports them for the selected one alone (DRV:516-522).
        let current = options.iter().find(|o| o.get("id").and_then(Value::as_str) == Some("model")).and_then(|o| o.get("currentValue")).and_then(Value::as_str);
        if let Some(current) = current.filter(|_| settings::thinking(&options).is_some()) {
            self.sweep = settings::models(&options).into_iter().chain([current.to_owned()]).collect();
        }
        let mut out = vec![Event::Started { session }];
        out.extend(self.next_model(now));
        out
    }

    /// The next of the sweep's writes: a value already current is skipped, and one agy doesn't take ignored
    /// (DRV:520-522; RT:2248-2266).
    fn next_model(&mut self, now: i64) -> Vec<Event> {
        let Some(session) = self.session.clone() else { return Vec::new() };
        while let Some(model) = self.sweep.pop_front() {
            if let Ok(settings::Step::Write(write)) = settings::step(&self.config, None, &settings::Want::Model(model)) {
                let (_, params) = write.request(&session);
                return vec![self.ask(Asked::Model, &params, now)];
            }
        }
        let models = catalog(&self.config, self.legacy.as_ref(), &self.levels);
        self.done(Ok(models), false)
    }

    fn update(&mut self, params: &Value) {
        let kind = params.pointer("/update/sessionUpdate").and_then(Value::as_str);
        if kind != Some("config_option_update") || !wire::takes_update(params, self.session.as_deref(), None) {
            return;
        }
        let Some(options) = params.pointer("/update/configOptions").and_then(Value::as_array).cloned() else { return };
        if self.session.is_some() {
            self.take(options);
            self.updates += 1;
        } else if let Some(session) = params.get("sessionId").and_then(Value::as_str) {
            self.early = Some((session.to_owned(), options));
        }
    }

    /// The session's options now, and the selected model's thinking levels (PROV:241-251).
    fn take(&mut self, options: Vec<Value>) {
        self.config = options;
        self.legacy = None;
        let Some(model) = model_option(&self.config).filter(|o| select(o)).and_then(|o| o.get("currentValue")).and_then(Value::as_str).filter(|m| !m.is_empty()) else { return };
        let levels = settings::thinking(&self.config).map(level_ids);
        match self.levels.iter_mut().find(|(m, _)| m == model) {
            Some((_, kept)) => *kept = levels,
            None => self.levels.push((model.to_owned(), levels)),
        }
    }
}

/// kiln's answer to a request of agy's, in upstream's key order
/// (`.repos/effect/packages/effect/src/rpc/RpcSerialization.ts:529-553`): a helper serves none (A49, A50).
fn refusal(method: &str, id: &Value, params: &Value) -> Event {
    let error = match ask::elicitation(Process::Helper, method, params) {
        ask::Elicit::Refuse(error) if ask::elicits(method) => error,
        _ => RpcError::method_not_found(method),
    };
    Event::Write(format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{}}}\n", error.json()))
}

fn model_option(config: &[Value]) -> Option<&Value> {
    config.iter().find(|o| [o.get("id"), o.get("category")].into_iter().flatten().any(|v| v.as_str() == Some("model")))
}

fn select(option: &Value) -> bool {
    option.get("type").and_then(Value::as_str) == Some("select")
}

/// A select's choices, its groups' among them, as (value, name).
fn choices(option: &Value) -> Vec<(&str, &str)> {
    let entries = option.get("options").and_then(Value::as_array).into_iter().flatten();
    entries
        .flat_map(|e| match e.get("options").and_then(Value::as_array) {
            Some(group) if e.get("value").is_none() => group.as_slice(),
            _ => std::slice::from_ref(e),
        })
        .filter_map(|e| Some((e.get("value")?.as_str()?, e.get("name").and_then(Value::as_str).unwrap_or_default())))
        .collect()
}

fn level_ids(option: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (value, _) in choices(option) {
        if !trim(value).is_empty() && !out.iter().any(|l| l == value) {
            out.push(value.to_owned());
        }
    }
    out
}

/// A session's models (PROV:78-123): its model option's choices, groups flattened, each once and by its name, or with
/// its id where another has that name. Each has the levels it reported when selected; one never selected, those of
/// the selected model. `legacy` is `session/new`'s `models`, for a session with no model option.
pub fn catalog(config: &[Value], legacy: Option<&Value>, seen: &[(String, Option<Vec<String>>)]) -> Vec<Model> {
    let option = model_option(config);
    let (current, entries): (Option<&str>, Vec<(&str, &str)>) = match option {
        Some(o) if select(o) => (o.get("currentValue").and_then(Value::as_str), choices(o)),
        Some(_) => (None, Vec::new()),
        None => {
            let listed = legacy.and_then(|l| l.get("availableModels")).and_then(Value::as_array);
            let entries = listed.into_iter().flatten().filter_map(|m| Some((m.get("modelId")?.as_str()?, m.get("name").and_then(Value::as_str).unwrap_or_default()))).collect();
            (legacy.and_then(|l| l.get("currentModelId")).and_then(Value::as_str), entries)
        }
    };
    let thinking = settings::thinking(config).map(level_ids);
    let mut out: Vec<Model> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    for (id, name) in entries {
        if trim(id).is_empty() || out.iter().any(|m| m.id == id) {
            continue;
        }
        let name = if trim(name).is_empty() { id } else { name };
        let shown = if names.iter().any(|n| n == name) { format!("{name} ({id})") } else { name.to_owned() };
        names.push(name.to_owned());
        let default = current == Some(id);
        let levels = match seen.iter().find(|(m, _)| m == id) {
            Some((_, levels)) if !default => levels.clone(),
            _ => thinking.clone(),
        };
        out.push(Model { id: id.to_owned(), name: shown, levels: levels.unwrap_or_default(), default });
    }
    out
}

/// A refresh that failed for no reason it can name (DRV:97-109).
const REFRESH_FAILED: &str = "Could not refresh Antigravity models. The previous model list is unchanged.";

/// The one detail of agy's that reaches a person, because it is fixed text (DRV:99-109).
const PYTHON_SOCKS: &str = "python-socks is required to use a SOCKS proxy";

/// What a person is told of a refresh that failed (DRV:676-711).
pub fn refresh_words(failure: &Failure) -> String {
    match failure {
        f if f.needs_sign_in() => "Sign in to Antigravity with /login before refreshing models.".to_owned(),
        Failure::Said(words) => words.clone(),
        Failure::Late => "Antigravity model refresh timed out. Try again or check Google sign-in.".to_owned(),
        Failure::Refused { details: Some(details), .. } if details.contains(PYTHON_SOCKS) => format!("{REFRESH_FAILED} Antigravity reported: {PYTHON_SOCKS}"),
        Failure::SignIn | Failure::Refused { .. } | Failure::Exited { .. } | Failure::Transport(_) => REFRESH_FAILED.to_owned(),
    }
}

#[cfg(test)]
mod tests;
