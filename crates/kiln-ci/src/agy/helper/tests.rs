use super::*;

const CWD: &str = "/tmp/kiln-antigravity-setup-AbC123";
const SESSION: &str = "6864b004-19c4-4928-96df-1b74bc36383b";
const KILN: &str = "0.2.0";

/// agy 1.5.14's answer to `initialize` (docs/research/agy-acp/live-1.5.14-macos-arm64.log:10).
fn initialize_answer(version: &str) -> Value {
    json!({
        "protocolVersion": 1,
        "agentCapabilities": {"loadSession": true, "sessionCapabilities": {"resume": {}}, "auth": {"logout": {}}},
        "agentInfo": {"name": "Antigravity ACP Server", "version": version},
        "authMethods": [{"id": "oauth-personal", "name": "Log in with Google"}, {"id": "oauth-business", "name": "Log in with Gemini Enterprise"}, {"id": "gemini-api-key", "name": "Gemini API key"}, {"id": "agent-platform", "name": "Gemini Enterprise Agent Platform"}]
    })
}

fn named(ids: &[(&str, &str)]) -> Vec<Value> {
    ids.iter().map(|(value, name)| json!({"value": value, "name": name})).collect()
}

const MODELS: [(&str, &str); 4] = [("gemini-4-neon", "Gemini 4 Neon"), ("gemini-pro-orchestrator", "Orchestrator (Carbon)"), ("gemini-3.8-flash", "Gemini 3.8 Flash"), ("gpt-oss-120b-medium", "GPT-OSS 120B (Medium)")];

/// The thinking levels agy 1.5.14 gives each model (the same log, lines 12 and 14), and none for the rest.
fn levels_of(model: &str) -> &'static [(&'static str, &'static str)] {
    match model {
        "gemini-4-neon" => &[("low", "Low"), ("medium", "Medium"), ("high", "High"), ("xhigh", "Extra")],
        "gemini-3.8-flash" => &[("low", "Low"), ("medium", "Medium"), ("high", "High")],
        _ => &[],
    }
}

/// agy's config options with `model` selected.
fn options(model: &str) -> Value {
    let mut out = vec![json!({"id": "model", "name": "Model", "category": "model", "type": "select", "currentValue": model, "options": named(&MODELS)})];
    if !levels_of(model).is_empty() {
        out.push(json!({"id": "thought_level", "name": "Thinking Level", "category": "thought_level", "type": "select", "currentValue": "high", "options": named(levels_of(model))}));
    }
    out.push(json!({"id": "mode", "name": "Mode", "category": "mode", "type": "select", "currentValue": "default", "options": named(&[("default", "Default"), ("plan", "Plan")])}));
    Value::Array(out)
}

fn new_session(model: &str) -> Value {
    json!({"sessionId": SESSION, "models": {"currentModelId": "gemini-4-neon-high", "availableModels": [{"modelId": "gemini-4-neon-high", "name": "Gemini 4 Neon (High)"}]}, "configOptions": options(model)})
}

/// agy at the other end of a helper: each line kiln writes, and what it answers.
struct Agy {
    helper: Helper,
    wrote: Vec<Value>,
    events: Vec<Event>,
}

impl Agy {
    fn start(task: Task, method: Method, takes_links: bool) -> Agy {
        let mut agy = Agy { helper: Helper::new(task, method, KILN, takes_links), wrote: Vec::new(), events: Vec::new() };
        let events = agy.helper.start(0);
        agy.took(events);
        agy
    }

    fn catalog() -> Agy {
        Agy::start(Task::Catalog { cwd: CWD.to_owned() }, Method::OauthPersonal, false)
    }

    fn took(&mut self, events: Vec<Event>) {
        for e in events {
            match e {
                Event::Write(line) => {
                    assert!(line.ends_with('\n') && line.lines().count() == 1, "{line:?}");
                    self.wrote.push(serde_json::from_str(&line).unwrap_or_default());
                }
                e => self.events.push(e),
            }
        }
    }

    fn says(&mut self, message: &Value) {
        let events = self.helper.stdout(&format!("{message}\n"), 0);
        self.took(events);
    }

    fn last(&self) -> Value {
        self.wrote.last().cloned().unwrap_or_default()
    }

    fn answers(&mut self, result: &Value) {
        let id = self.last().get("id").cloned();
        self.says(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    fn refuses(&mut self, error: &Value) {
        let id = self.last().get("id").cloned();
        self.says(&json!({"jsonrpc": "2.0", "id": id, "error": error}));
    }

    fn methods(&self) -> Vec<&str> {
        self.wrote.iter().filter_map(|w| w.get("method").and_then(Value::as_str)).collect()
    }

    fn done(&self) -> Option<&Result<Vec<Model>, Failure>> {
        self.events.iter().find_map(|e| if let Event::Done { result, .. } = e { Some(result) } else { None })
    }

    fn failed(&self) -> Option<&Failure> {
        self.done().and_then(|d| d.as_ref().err())
    }

    fn opens(&mut self) {
        self.answers(&initialize_answer("1.5.14"));
        self.answers(&json!({}));
        self.answers(&new_session("gemini-4-neon"));
    }
}

fn model(id: &str, name: &str, levels: &[&str], default: bool) -> Model {
    Model { id: id.into(), name: name.into(), levels: levels.iter().map(|l| (*l).to_owned()).collect(), default }
}

/// DRV:378-420, 496-525 and AntigravityDriver.test.ts:340-385: the helper's `initialize`, `authenticate` with the
/// account's method, `session/new` with no MCP servers, then every listed model set in turn and the current one again.
#[test]
fn agy_t3code_a46_the_catalog_helper_sets_every_model_in_turn_then_the_current_one_again() {
    let mut agy = Agy::catalog();
    assert_eq!(agy.last().get("params"), Some(&wire::initialize(Process::Helper, KILN)));
    agy.answers(&initialize_answer("1.5.14"));
    assert_eq!((agy.last().get("method").cloned(), agy.last().get("params").cloned()), (Some(json!("authenticate")), Some(json!({"methodId": "oauth-personal"}))));
    agy.answers(&json!({"_meta": {"antigravity": {"tier": {"name": "Google AI Ultra"}}}}));
    assert_eq!((agy.last().get("method").cloned(), agy.last().get("params").cloned()), (Some(json!("session/new")), Some(json!({"cwd": CWD, "mcpServers": []}))));
    agy.answers(&new_session("gemini-4-neon"));
    assert_eq!(agy.events, [Event::Initialized, Event::Started { session: SESSION.to_owned() }]);
    for (set, _) in MODELS.iter().skip(1) {
        assert_eq!(agy.last().get("params"), Some(&json!({"sessionId": SESSION, "configId": "model", "value": set})));
        agy.answers(&json!({"configOptions": options(set)}));
    }
    assert_eq!(agy.last().get("params"), Some(&json!({"sessionId": SESSION, "configId": "model", "value": "gemini-4-neon"})), "the selected model again, its own write skipped while it was current");
    assert!(agy.done().is_none());
    agy.answers(&json!({"configOptions": options("gemini-4-neon")}));
    assert_eq!(
        agy.done(),
        Some(&Ok(vec![
            model("gemini-4-neon", "Gemini 4 Neon", &["low", "medium", "high", "xhigh"], true),
            model("gemini-pro-orchestrator", "Orchestrator (Carbon)", &[], false),
            model("gemini-3.8-flash", "Gemini 3.8 Flash", &["low", "medium", "high"], false),
            model("gpt-oss-120b-medium", "GPT-OSS 120B (Medium)", &[], false),
        ]))
    );
    assert_eq!(agy.methods(), ["initialize", "authenticate", "session/new", "session/set_config_option", "session/set_config_option", "session/set_config_option", "session/set_config_option"]);
    assert_eq!(agy.wrote.iter().filter_map(|w| w.get("id").and_then(Value::as_u64)).collect::<Vec<_>>(), [1, 2, 3, 4, 5, 6, 7]);
}

/// The request frame and its order are upstream's (`RpcSerialization.ts:497-511`), without Effect's trace fields.
#[test]
fn agy_t3code_a60_a_helpers_request_is_one_line_in_upstreams_order() {
    let mut helper = Helper::new(Task::Logout, Method::OauthPersonal, KILN, false);
    let Some(Event::Write(line)) = helper.start(0).pop() else { return assert_eq!("nothing", "a line") };
    assert!(line.starts_with("{\"jsonrpc\":\"2.0\",\"method\":\"initialize\",\"params\":{") && line.ends_with("},\"id\":1}\n"), "{line}");
}

/// DRV:520-522: a write agy turns away is passed over, and its model keeps the selected one's levels (PROV:106-119).
#[test]
fn agy_t3code_a46_a_model_agy_wont_set_is_passed_over() {
    let mut agy = Agy::catalog();
    agy.opens();
    for _ in 0..3 {
        agy.refuses(&json!({"code": -32602, "message": "unknown model"}));
    }
    // Nothing was set, so the selected one needs no write.
    assert_eq!(agy.methods().len(), 6);
    let levels: Vec<usize> = agy.done().and_then(|d| d.as_ref().ok()).into_iter().flatten().map(|m| m.levels.len()).collect();
    assert_eq!(levels, [4, 4, 4, 4]);
}

/// DRV:517-519: without a thinking level option there is nothing to learn, so nothing is written.
#[test]
fn agy_t3code_a46_no_model_is_set_without_a_thinking_level_option() {
    let mut agy = Agy::catalog();
    agy.answers(&initialize_answer("1.5.14"));
    agy.answers(&json!({}));
    agy.answers(&new_session("gpt-oss-120b-medium"));
    assert_eq!(agy.methods(), ["initialize", "authenticate", "session/new"]);
    assert_eq!(agy.done().and_then(|d| d.as_ref().ok()).map(Vec::len), Some(4));
}

/// RT:2278-2302 and 1820-1838: an update agy sends while a write is under way is newer than its answer, and one sent
/// before the session opened counts once it has, for that session alone.
#[test]
fn agy_t3code_a46_agys_own_updates_are_newer_than_the_answers_they_come_before() {
    let mut agy = Agy::catalog();
    agy.answers(&initialize_answer("1.5.14"));
    agy.answers(&json!({}));
    let update = |session: &str, options: Value| json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": session, "update": {"sessionUpdate": "config_option_update", "configOptions": options}}});
    agy.says(&update("another", options("gpt-oss-120b-medium")));
    agy.answers(&new_session("gemini-4-neon"));
    assert_eq!(agy.last().pointer("/params/value"), Some(&json!("gemini-pro-orchestrator")), "another session's update changes nothing");
    // agy moved to another model than the one kiln wrote before it answered: the next write is judged against that.
    agy.says(&update(SESSION, options("gemini-3.8-flash")));
    agy.answers(&json!({"configOptions": options("gemini-pro-orchestrator")}));
    assert_eq!(agy.last().pointer("/params/value"), Some(&json!("gpt-oss-120b-medium")), "gemini-3.8-flash is already current");

    let mut agy = Agy::catalog();
    agy.answers(&initialize_answer("1.5.14"));
    agy.answers(&json!({}));
    agy.says(&update(SESSION, options("gemini-3.8-flash")));
    agy.answers(&new_session("gemini-4-neon"));
    assert_eq!(agy.last().pointer("/params/value"), Some(&json!("gemini-4-neon")), "its own, sent before it opened, says gemini-3.8-flash is current");
}

/// RT:2393-2437, 2507-2513: `-32000` from `session/new` is answered with one more `authenticate` and one more try.
#[test]
fn agy_t3code_a24_a_helper_authenticates_again_once_when_session_new_asks() {
    let mut agy = Agy::catalog();
    agy.answers(&initialize_answer("1.5.14"));
    agy.answers(&json!({}));
    agy.refuses(&json!({"code": -32000, "message": "Authentication required"}));
    agy.answers(&json!({}));
    agy.refuses(&json!({"code": -32000, "message": "Authentication required"}));
    assert_eq!(agy.methods(), ["initialize", "authenticate", "session/new", "authenticate", "session/new"]);
    assert!(agy.failed().is_some_and(Failure::needs_sign_in), "{:?}", agy.failed());
}

/// AUTHSUP:167-177; agy 1.5.14 signed out (probe-1.5.14.md): `authenticate`'s "No browser is available here" ends the
/// helper as signed out, and so does a sign-in link no sign-in takes.
#[test]
fn agy_t3code_a25_a_signed_out_helper_says_so() {
    let mut agy = Agy::catalog();
    agy.answers(&initialize_answer("1.5.14"));
    agy.refuses(&json!({"code": -32603, "message": "No browser is available here (this is a remote (SSH) session, ...)"}));
    assert!(agy.failed().is_some_and(Failure::needs_sign_in));
    assert_eq!(agy.methods(), ["initialize", "authenticate"], "nothing more is sent");

    let link = "https://accounts.google.com/o/oauth2/v2/auth?response_type=code&redirect_uri=http%3A%2F%2F127.0.0.1%3A51234%2F&state=test-state";
    let stdout = format!("{}{link}\n", link::STDOUT_PREFIX);
    let stderr = format!("{}{}\n", link::BROWSER_MARKER, json!(link));
    let mut agy = Agy::catalog();
    let events = agy.helper.stdout(&stdout, 0);
    assert_eq!(events, [Event::Done { result: Err(Failure::SignIn), force: false }]);
    let mut agy = Agy::catalog();
    let events = agy.helper.stderr(&stderr);
    assert_eq!(events, [Event::Done { result: Err(Failure::SignIn), force: true }], "a stderr link stops agy by force (RT:1719-1738)");
    assert!(Failure::SignIn.needs_sign_in());
    // A sign-in that takes loopback links gets it, from either (DRV:347-351).
    let mut agy = Agy::start(Task::Catalog { cwd: CWD.to_owned() }, Method::OauthBusiness, true);
    assert_eq!(agy.helper.stdout(&stdout, 0), [Event::Link(link.to_owned())]);
    assert_eq!(agy.helper.stderr(&stderr), [Event::Link(link.to_owned())]);
    assert!(agy.done().is_none());
}

/// CLIENT:869-893, 956-1006: a helper serves nothing agy asks of it, in upstream's frame (`RpcSerialization.ts:529-553`).
#[test]
fn agy_t3code_a49_a50_a_helper_serves_no_request_of_agys() {
    let mut agy = Agy::catalog();
    let ask = |method: &str, params: Value| json!({"jsonrpc": "2.0", "id": "a-7", "method": method, "params": params});
    for method in ["fs/read_text_file", "fs/write_text_file", "session/request_permission", "terminal/create", "mcp/connect", "session/elicitation", "anything"] {
        agy.says(&ask(method, json!({"mode": "form"})));
        assert_eq!(agy.last(), json!({"jsonrpc": "2.0", "id": "a-7", "error": {"code": -32601, "message": format!("Method not found: {method}")}}), "{method}");
    }
    for mode in ["form", "url"] {
        agy.says(&ask("elicitation/create", json!({"mode": mode})));
        assert_eq!(agy.last().pointer("/error/message"), Some(&json!(format!("Elicitation mode '{mode}' was not advertised by the client."))));
        assert_eq!(agy.last().pointer("/error/code"), Some(&json!(-32602)));
    }
    let Some(Event::Write(line)) = agy.helper.stdout("{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"x\"}\n", 0).pop() else { return assert_eq!("nothing", "an answer") };
    assert!(line.starts_with("{\"jsonrpc\":\"2.0\",\"id\":7,\"error\":{"), "{line}");
    let before = agy.wrote.len();
    agy.says(&json!({"jsonrpc": "2.0", "method": "$/cancel_request", "params": {"id": 1}}));
    assert_eq!(agy.wrote.len(), before, "a notification gets no answer");
}

/// AUTH:611-620 and AntigravityAuth.test.ts:543-577, 659-667: `initialize`, then `logout {}` with no `authenticate`,
/// and nothing where agy doesn't offer it.
#[test]
fn agy_t3code_a30_a_sign_out_sends_logout_after_initialize_and_only_where_agy_offers_it() {
    let mut agy = Agy::start(Task::Logout, Method::OauthPersonal, false);
    agy.answers(&initialize_answer("1.5.14"));
    assert_eq!((agy.last().get("method").cloned(), agy.last().get("params").cloned()), (Some(json!("logout")), Some(json!({}))));
    assert!(agy.done().is_none(), "it waits for agy's answer");
    agy.answers(&json!({}));
    assert_eq!(agy.done(), Some(&Ok(Vec::new())));
    assert_eq!(agy.methods(), ["initialize", "logout"]);

    let mut agy = Agy::start(Task::Logout, Method::OauthPersonal, false);
    let mut without = initialize_answer("1.5.14");
    if let Some(caps) = without.get_mut("agentCapabilities") {
        *caps = json!({});
    }
    agy.answers(&without);
    assert_eq!(agy.methods(), ["initialize"]);
    assert_eq!(agy.failed(), Some(&Failure::Said(NO_LOGOUT.to_owned())));

    // A sign-out isn't refused for agy's version, which only a start is (DRV:337-357).
    let mut agy = Agy::start(Task::Logout, Method::OauthPersonal, false);
    agy.answers(&initialize_answer("1.4.5"));
    assert_eq!(agy.methods(), ["initialize", "logout"]);
    agy.refuses(&json!({"code": -32603, "message": "no"}));
    assert_eq!(agy.failed(), Some(&Failure::Refused { method: "logout", code: -32603, message: "no".into(), details: None }));
}

/// AntigravityDriver.test.ts:538-571: a version below 1.5 stops after `initialize`, its refusal what a person reads.
#[test]
fn agy_t3code_a22_a_broken_version_gets_nothing_past_initialize() {
    let mut agy = Agy::catalog();
    agy.answers(&initialize_answer("1.4.5"));
    assert_eq!(agy.methods(), ["initialize"]);
    let Some(failure @ Failure::Said(_)) = agy.failed() else { return assert_eq!(agy.failed(), None) };
    assert!(refresh_words(failure).contains("1.4.5 does not work with kiln"), "{failure:?}");
}

/// RT:87-89, 1404-1420: `initialize` and `session/new` have 90 s, and `authenticate` waits as long as it takes.
#[test]
fn agy_t3code_a61_a_helpers_start_requests_have_90_seconds() {
    let mut agy = Agy::catalog();
    assert_eq!(agy.helper.due(), Some(90_000));
    assert!(agy.helper.tick(89_999).is_empty());
    assert_eq!(agy.helper.tick(90_000), [Event::Done { result: Err(Failure::Transport("initialize timed out waiting for RPC response".into())), force: false }]);
    assert!(agy.helper.tick(100_000).is_empty() && agy.helper.ended(Some(0)).is_empty(), "it's over once");

    let mut agy = Agy::catalog();
    agy.answers(&initialize_answer("1.5.14"));
    assert_eq!(agy.helper.due(), None, "authenticate has no limit");
    agy.answers(&json!({}));
    assert_eq!(agy.helper.due(), Some(90_000));
}

/// WIRE:193-230; RT:1754-1759: a line that isn't JSON ends it, and so does agy's own end.
#[test]
fn agy_t3code_a60_garbage_or_an_exit_ends_a_helper() {
    let mut agy = Agy::catalog();
    let events = agy.helper.stdout("panic: boom\n", 0);
    assert!(matches!(events.as_slice(), [Event::Done { result: Err(Failure::Transport(_)), force: false }]), "{events:?}");
    let mut agy = Agy::catalog();
    assert_eq!(agy.helper.ended(Some(3)), [Event::Done { result: Err(Failure::Exited { code: Some(3), signal: None }), force: false }]);
    let mut agy = Agy::catalog();
    agy.answers(&initialize_answer("1.5.14"));
    agy.answers(&json!({}));
    agy.answers(&json!({"models": {}}));
    assert!(matches!(agy.failed(), Some(Failure::Transport(_))), "session/new without a session: {:?}", agy.failed());
}

// AntigravityProvider.test.ts:55-82's models.
fn upstream_models() -> Vec<(&'static str, &'static str)> {
    vec![("gemini-3.7-flash-high", "Gemini 3.7 Flash (High)"), ("gemini-3.7-flash-medium", "Gemini 3.7 Flash (Medium)"), ("gemini-pro-agent", "Gemini 3.1 Pro (High)")]
}

fn model_config(current: &str, options: Vec<Value>) -> Value {
    json!({"id": "model", "name": "Model", "category": "model", "type": "select", "currentValue": current, "options": options})
}

fn ids(models: &[Model]) -> Vec<&str> {
    models.iter().map(|m| m.id.as_str()).collect()
}

/// AntigravityProvider.test.ts:202-213.
#[test]
fn agy_t3code_a45_sessions_own_models_are_read_only_where_there_is_no_model_option() {
    let legacy = json!({"currentModelId": "gemini-3.7-flash-high", "availableModels": upstream_models().iter().map(|(id, name)| json!({"modelId": id, "name": name})).collect::<Vec<_>>()});
    let config = [model_config("gemini-3.7-flash-high", named(&upstream_models()))];
    assert_eq!(catalog(&[], Some(&legacy), &[]), catalog(&config, Some(&legacy), &[]));
    assert_eq!(ids(&catalog(&[], Some(&legacy), &[])), ["gemini-3.7-flash-high", "gemini-3.7-flash-medium", "gemini-pro-agent"]);
    assert!(catalog(&[model_config("gemini-3.7-flash-high", Vec::new())], Some(&legacy), &[]).is_empty());
    assert!(catalog(&[], None, &[]).is_empty());
}

/// AntigravityProvider.test.ts:215-237: groups flattened, an id once, agy's selected one the default.
#[test]
fn agy_t3code_a45_groups_are_flattened_and_an_id_is_listed_once() {
    let [a, b, c] = [("gemini-3.7-flash-high", "Gemini 3.7 Flash (High)"), ("gemini-3.7-flash-medium", "Gemini 3.7 Flash (Medium)"), ("gemini-pro-agent", "Gemini 3.1 Pro (High)")];
    let config = [model_config("gemini-pro-agent", vec![json!({"groupId": "Flash", "name": "Flash", "options": named(&[a, b])}), json!({"groupId": "Pro", "name": "Pro", "options": named(&[c, a])})])];
    let models = catalog(&config, None, &[]);
    assert_eq!(ids(&models), ["gemini-3.7-flash-high", "gemini-3.7-flash-medium", "gemini-pro-agent"]);
    assert_eq!(models.iter().filter(|m| m.default).map(|m| m.id.as_str()).collect::<Vec<_>>(), ["gemini-pro-agent"]);
}

/// AntigravityProvider.test.ts:239-256, and blank ids and names (PROV:101-103).
#[test]
fn agy_t3code_a45_models_that_share_a_name_are_told_apart_by_id() {
    let config = [model_config("gemini-3.8-flash", named(&[("gemini-3.8-flash", "Gemini 3.8 Flash"), ("gemini-3.8-flash-preview", "Gemini 3.8 Flash"), (" ", "Blank"), ("unnamed", " ")]))];
    let names: Vec<String> = catalog(&config, None, &[]).into_iter().map(|m| m.name).collect();
    assert_eq!(names, ["Gemini 3.8 Flash", "Gemini 3.8 Flash (gemini-3.8-flash-preview)", "unnamed"]);
}

/// AntigravityProvider.test.ts:258-300.
#[test]
fn agy_t3code_a46_each_model_has_the_levels_it_reported_when_selected() {
    let thinking = json!({"id": "thinking_level", "name": "Thinking Level", "category": "thought_level", "type": "select", "currentValue": "high", "options": named(&[("low", "Low"), ("high", "High")])});
    let config = [model_config("gemini", named(&[("gemini", "Gemini"), ("claude", "Claude"), ("plain", "Plain"), ("unseen", "Unseen")])), thinking];
    let seen = [("claude".to_owned(), Some(vec!["low".to_owned(), "max".to_owned()])), ("plain".to_owned(), None)];
    let levels: Vec<(String, Vec<String>)> = catalog(&config, None, &seen).into_iter().map(|m| (m.id, m.levels)).collect();
    let of = |l: &[&str]| l.iter().map(|l| (*l).to_owned()).collect::<Vec<_>>();
    assert_eq!(levels, [("gemini".to_owned(), of(&["low", "high"])), ("claude".to_owned(), of(&["low", "max"])), ("plain".to_owned(), of(&[])), ("unseen".to_owned(), of(&["low", "high"]))]);
}

/// AntigravityDriver.test.ts:573-689 and DRV:676-711: what a failed refresh tells a person. agy's own words never
/// reach them but for the one fixed text.
#[test]
fn agy_t3code_a46_a_failed_refresh_says_only_kilns_own_words() {
    const GENERIC: &str = "Could not refresh Antigravity models. The previous model list is unchanged.";
    let refused = |code: i64, message: &str, details: Option<&str>| Failure::Refused { method: "session/new", code, message: message.into(), details: details.map(str::to_owned) };
    assert_eq!(refresh_words(&Failure::SignIn), "Sign in to Antigravity with /login before refreshing models.");
    assert_eq!(refresh_words(&refused(-32000, "Authentication required", None)), "Sign in to Antigravity with /login before refreshing models.");
    assert_eq!(refresh_words(&Failure::Late), "Antigravity model refresh timed out. Try again or check Google sign-in.");
    let secret = "https://accounts.example.test/o/oauth2?code=sk-secret-123";
    let traceback = format!("Traceback (most recent call last):\n  proxy {secret}\npython-socks is required to use a SOCKS proxy");
    assert_eq!(refresh_words(&refused(-32603, "Internal error", Some(&traceback))), format!("{GENERIC} Antigravity reported: python-socks is required to use a SOCKS proxy"));
    for unknown in [refused(-32603, "Internal error", Some(&format!("Token refresh failed for {secret}"))), refused(-32603, secret, None), Failure::Exited { code: Some(1), signal: None }, Failure::Transport(secret.into())] {
        assert_eq!(refresh_words(&unknown), GENERIC, "{unknown:?}");
    }
    // `details` counts only as a string in the error's data.
    let mut agy = Agy::catalog();
    agy.answers(&initialize_answer("1.5.14"));
    agy.answers(&json!({}));
    agy.refuses(&json!({"code": -32603, "message": "Internal error", "data": ["python-socks is required to use a SOCKS proxy"]}));
    assert_eq!(agy.failed().map(refresh_words).as_deref(), Some(GENERIC));
}
