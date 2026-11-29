use super::*;

/// agy 1.5.14's answer to `initialize` (docs/research/agy-acp/live-1.5.14-macos-arm64.log:10).
fn agy_1_5_14() -> Value {
    json!({
        "protocolVersion": 1,
        "agentCapabilities": {
            "loadSession": true, "load_session": true,
            "promptCapabilities": {"image": true, "audio": false, "embeddedContext": true},
            "sessionCapabilities": {"resume": {}, "close": {}, "load": {}, "list": {}, "additionalDirectories": {}},
            "auth": {"logout": {}},
            "_meta": {"antigravity": {"tier": true, "systemPrompt": {"append": true}}}
        },
        "agentInfo": {"name": "Antigravity ACP Server", "version": "1.5.14"},
        "authMethods": [{"id": "oauth-personal", "name": "Log in with Google"}, {"id": "oauth-business", "name": "Log in with Gemini Enterprise"}, {"id": "gemini-api-key", "name": "Gemini API key"}, {"id": "agent-platform", "name": "Gemini Enterprise Agent Platform"}]
    })
}

#[test]
fn agy_t3code_a20_initialize_for_a_conversation_and_for_a_helper() {
    let info = json!({"name": "kiln", "title": "kiln", "version": "0.2.0"});
    assert_eq!(
        initialize(Process::Conversation, "0.2.0"),
        json!({
            "protocolVersion": 2,
            "info": info,
            "capabilities": {"elicitation": {"form": {}}},
            "clientCapabilities": {"fs": {"readTextFile": true, "writeTextFile": false}, "terminal": false, "session": {"notices": {}, "compaction": {}}, "elicitation": {"form": {}}},
            "clientInfo": info
        })
    );
    assert_eq!(
        initialize(Process::Helper, "0.2.0"),
        json!({
            "protocolVersion": 2,
            "info": info,
            "capabilities": {},
            "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false, "session": {"notices": {}, "compaction": {}}},
            "clientInfo": info
        })
    );
    assert!(initialize(Process::Conversation, "0.2.0").get("_meta").is_none(), "no _meta");
}

/// A request's line, as kiln writes it to agy.
fn line((method, params): (&str, Value)) -> String {
    request(3, method, params).to_string()
}

#[test]
fn agy_t3code_a60_a_request_puts_its_id_last() {
    // .repos/effect/packages/effect/src/rpc/RpcSerialization.ts:497-511, without the trace fields (Decisions).
    assert_eq!(line(("authenticate", authenticate(Method::OauthPersonal))), r#"{"jsonrpc":"2.0","method":"authenticate","params":{"methodId":"oauth-personal"},"id":3}"#);
    assert_eq!(
        line(("session/prompt", json!({"sessionId": "s1", "prompt": [{"type": "text", "text": "hi"}]}))),
        r#"{"jsonrpc":"2.0","method":"session/prompt","params":{"sessionId":"s1","prompt":[{"type":"text","text":"hi"}]},"id":3}"#
    );
}

#[test]
fn agy_t3code_a20_initialize_is_the_one_request_in_its_literals_order() {
    // Its payload schema is `Schema.Unknown` (packages/effect-acp/src/rpc.ts:144-148), so it goes as CLIENT:697-716
    // builds it.
    let info = r#"{"name":"kiln","title":"kiln","version":"0.2.0"}"#;
    assert_eq!(
        line(("initialize", initialize(Process::Conversation, "0.2.0"))),
        format!(
            r#"{{"jsonrpc":"2.0","method":"initialize","params":{{"protocolVersion":2,"info":{info},"capabilities":{{"elicitation":{{"form":{{}}}}}},"clientCapabilities":{{"fs":{{"readTextFile":true,"writeTextFile":false}},"terminal":false,"session":{{"notices":{{}},"compaction":{{}}}},"elicitation":{{"form":{{}}}}}},"clientInfo":{info}}},"id":3}}"#
        )
    );
    assert_eq!(
        line(("initialize", initialize(Process::Helper, "0.2.0"))),
        format!(
            r#"{{"jsonrpc":"2.0","method":"initialize","params":{{"protocolVersion":2,"info":{info},"capabilities":{{}},"clientCapabilities":{{"fs":{{"readTextFile":false,"writeTextFile":false}},"terminal":false,"session":{{"notices":{{}},"compaction":{{}}}}}},"clientInfo":{info}}},"id":3}}"#
        )
    );
}

#[test]
fn agy_t3code_a22_reads_what_agy_1_5_14_says() {
    let agent = Agent::read(&agy_1_5_14());
    assert_eq!(
        agent,
        Agent {
            version: Some("1.5.14".into()),
            system_prompt: true,
            load: true,
            resume: true,
            close: true,
            directories: true,
            image: true,
            audio: false,
            embedded: true,
            mcp_acp: false,
            mcp_http: false,
            logout: true,
            methods: Some(["oauth-personal", "oauth-business", "gemini-api-key", "agent-platform"].map(|id| AuthMethod { id: id.into(), kind: None }).to_vec()),
        }
    );
    assert!(agent.steers());
    // `false` is there and not null, as upstream's `!= null` reads it.
    let flags = Agent::read(&json!({"agentCapabilities": {"sessionCapabilities": {"resume": false, "close": null}, "auth": {"logout": false}}}));
    assert_eq!((flags.resume, flags.close, flags.logout, flags.methods), (true, false, false, None));
}

#[test]
fn agy_t3code_a37_steering_needs_1_5_0_read_from_the_versions_head() {
    // ACP:61-84: a leading `X.Y.Z` after trim; a suffix doesn't matter.
    let steers = |v: Option<&str>| Agent { version: v.map(str::to_owned), ..Agent::default() }.steers();
    assert_eq!(["1.5.0", " 1.5.14-beta ", "2.0.0", "99999999999999999999.0.0"].map(|v| steers(Some(v))), [true; 4]);
    assert_eq!([Some("1.4.9"), Some("v1.5.0"), Some("1.5"), Some("unknown"), None].map(steers), [false; 5]);
}

#[test]
fn agy_t3code_a22_a_start_refuses_a_version_below_1_5_1_as_a12_reads_it() {
    // MAN:89-98; ACP:75-91 (`OPEN_MODEL_ACCESS_RELEASE = 1.5.1`); providerCompatibility.ts:73-91.
    assert_eq!(refuses("1.4.9"), Some("Antigravity 1.4.9 does not work with kiln. Update Antigravity to >=1.5.12 <2, then retry.".into()));
    for broken in ["v1.4.0", "agy_acp_server_1.3.0", "1.1.1-rc.1", "1.5.0", "v1.5.0", "agy_acp_server_1.5.0"] {
        assert!(refuses(broken).is_some(), "{broken}");
    }
    for fine in ["1.5.1", "1.5.14", "2.0.0", "1.4", "1.4.9+build", "1.4.9-", "unknown", ""] {
        assert_eq!(refuses(fine), None, "{fine}");
    }
}

#[test]
fn agy_t3code_a23_authenticate_names_the_accounts_method() {
    assert_eq!(authenticate(Method::OauthPersonal), json!({"methodId": "oauth-personal"}));
    assert_eq!(authenticate(Method::GeminiApiKey), json!({"methodId": "gemini-api-key"}));
}

#[test]
fn agy_t3code_a24_the_retry_after_32000_checks_the_method_agy_listed() {
    let agent = Agent::read(&agy_1_5_14());
    assert_eq!(reauthenticate(&agent, Method::AgentPlatform), Ok(json!({"methodId": "agent-platform"})));
    let unlisted = Agent { methods: Some(vec![AuthMethod { id: "oauth-personal".into(), kind: None }]), ..Agent::default() };
    assert_eq!(reauthenticate(&unlisted, Method::GeminiApiKey), Err("ACP agent did not advertise configured authentication method \"gemini-api-key\"".into()));
    assert!(reauthenticate(&Agent { methods: Some(Vec::new()), ..Agent::default() }, Method::OauthPersonal).is_err(), "an empty list lists nothing");
    assert_eq!(reauthenticate(&Agent::default(), Method::OauthBusiness), Ok(json!({"methodId": "oauth-business"})), "with no list the method goes unchecked");
    let terminal = Agent { methods: Some(vec![AuthMethod { id: "oauth-personal".into(), kind: Some("terminal".into()) }]), ..Agent::default() };
    assert_eq!(reauthenticate(&terminal, Method::OauthPersonal), Err("ACP authentication method \"oauth-personal\" requires terminal authentication, which cannot run inside a headless provider session".into()));
    let agent_typed = Agent { methods: Some(vec![AuthMethod { id: "oauth-personal".into(), kind: Some("agent".into()) }]), ..Agent::default() };
    assert!(reauthenticate(&agent_typed, Method::OauthPersonal).is_ok());
}

#[test]
fn agy_t3code_a25_sign_in_required_by_code_and_words() {
    // apps/server/src/provider/antigravityAuthSupport.test.ts:301-333, and agy 1.5.14 signed out (probe-1.5.14.md).
    assert!(needs_sign_in(-32000, "Authentication required"));
    assert!(needs_sign_in(-32603, "No browser is available here (this is a remote (SSH) session, ...)"));
    assert!(!needs_sign_in(-32603, "Sign in to Antigravity in Settings before you continue."));
    assert!(!needs_sign_in(-32602, "No browser is available here"));
}

fn opening<'a>(dirs: &'a [String], prompt: Option<&'a str>) -> Opening<'a> {
    Opening { cwd: "/w", dirs, mcp: vec![json!({"name": "kiln", "command": "kiln", "args": ["reach", "mcp"], "env": []})], system_prompt: prompt }
}

#[test]
fn agy_t3code_a31_session_new_carries_the_system_prompt_and_folders_where_advertised() {
    let agent = Agent::read(&agy_1_5_14());
    let dirs = vec!["/other".to_owned()];
    let mcp = json!([{"name": "kiln", "command": "kiln", "args": ["reach", "mcp"], "env": []}]);
    assert_eq!(
        session(&agent, Process::Conversation, Open::New, &opening(&dirs, Some("<kiln_installed_skills/>"))),
        ("session/new", json!({"cwd": "/w", "mcpServers": mcp, "additionalDirectories": ["/other"], "_meta": {"antigravity": {"systemPrompt": {"append": "<kiln_installed_skills/>"}}}}))
    );
    // ACP test :61-90: helpers send no append, and nothing goes where agy doesn't advertise it.
    assert_eq!(session(&agent, Process::Helper, Open::New, &opening(&dirs, Some("x"))), ("session/new", json!({"cwd": "/w", "mcpServers": []})));
    let plain = Agent::default();
    assert_eq!(session(&plain, Process::Conversation, Open::New, &opening(&dirs, Some("x"))), ("session/new", json!({"cwd": "/w", "mcpServers": mcp})));
    assert_eq!(session(&agent, Process::Conversation, Open::New, &opening(&[], None)), ("session/new", json!({"cwd": "/w", "mcpServers": mcp})));
}

#[test]
fn agy_t3code_a33_resume_and_load_name_the_session_with_the_same_fields() {
    // packages/effect-acp/src/client.test.ts:880-882: resume and load carry `{sessionId, cwd, mcpServers}`.
    let agent = Agent::read(&agy_1_5_14());
    let mcp = json!([{"name": "kiln", "command": "kiln", "args": ["reach", "mcp"], "env": []}]);
    for (open, method) in [(Open::Resume("s0"), "session/resume"), (Open::Load("s0"), "session/load")] {
        assert_eq!(session(&agent, Process::Conversation, open, &opening(&[], None)), (method, json!({"sessionId": "s0", "cwd": "/w", "mcpServers": mcp})));
        let (_, params) = session(&agent, Process::Conversation, open, &opening(&["/x".to_owned()], Some("skills")));
        assert_eq!(params, json!({"sessionId": "s0", "cwd": "/w", "additionalDirectories": ["/x"], "_meta": {"antigravity": {"systemPrompt": {"append": "skills"}}}, "mcpServers": mcp}));
    }
}

#[test]
fn agy_t3code_a31_a33_a_session_opens_with_its_methods_keys_in_order() {
    let agent = Agent::read(&agy_1_5_14());
    let dirs = vec!["/other".to_owned()];
    let opened = |open, with: &Opening<'_>| line(session(&agent, Process::Conversation, open, with));
    let (full, bare) = (opening(&dirs, Some("skills")), opening(&[], None));
    let mcp = r#""mcpServers":[{"name":"kiln","command":"kiln","args":["reach","mcp"],"env":[]}]"#;
    let meta = r#""_meta":{"antigravity":{"systemPrompt":{"append":"skills"}}}"#;
    // packages/effect-acp/src/_generated/schema.gen.ts:5082-5106.
    assert_eq!(opened(Open::New, &full), format!(r#"{{"jsonrpc":"2.0","method":"session/new","params":{{"cwd":"/w","additionalDirectories":["/other"],{mcp},{meta}}},"id":3}}"#));
    assert_eq!(opened(Open::New, &bare), format!(r#"{{"jsonrpc":"2.0","method":"session/new","params":{{"cwd":"/w",{mcp}}},"id":3}}"#));
    // schema.gen.ts:5160-5193.
    assert_eq!(opened(Open::Resume("s0"), &full), format!(r#"{{"jsonrpc":"2.0","method":"session/resume","params":{{"sessionId":"s0","cwd":"/w","additionalDirectories":["/other"],{mcp},{meta}}},"id":3}}"#));
    assert_eq!(opened(Open::Resume("s0"), &bare), format!(r#"{{"jsonrpc":"2.0","method":"session/resume","params":{{"sessionId":"s0","cwd":"/w",{mcp}}},"id":3}}"#));
    // packages/effect-acp/src/_generated/schema-v1.gen.ts:5363-5388.
    assert_eq!(opened(Open::Load("s0"), &full), format!(r#"{{"jsonrpc":"2.0","method":"session/load","params":{{{mcp},"cwd":"/w","additionalDirectories":["/other"],"sessionId":"s0",{meta}}},"id":3}}"#));
    assert_eq!(opened(Open::Load("s0"), &bare), format!(r#"{{"jsonrpc":"2.0","method":"session/load","params":{{{mcp},"cwd":"/w","sessionId":"s0"}},"id":3}}"#));
}

#[test]
fn agy_t3code_a32_kilns_mcp_server_in_the_form_agy_takes() {
    let stdio = vec![json!({"name": "kiln", "command": "/bin/kiln", "args": ["reach", "mcp"], "env": []})];
    let kiln = KilnMcp { acp: true, http: Some(("http://127.0.0.1:7/mcp".into(), "Bearer t".into())), stdio: stdio.clone() };
    let agent = |acp: bool, http: bool| Agent { mcp_acp: acp, mcp_http: http, ..Agent::default() };
    assert_eq!(mcp_servers(&agent(true, true), &kiln), vec![json!({"type": "acp", "name": "kiln", "serverId": "kiln"})]);
    assert_eq!(mcp_servers(&agent(false, true), &kiln), vec![json!({"type": "http", "name": "kiln", "url": "http://127.0.0.1:7/mcp", "headers": [{"name": "Authorization", "value": "Bearer t"}]})]);
    // agy 1.5.14 advertises no mcpCapabilities: stdio.
    assert_eq!(mcp_servers(&Agent::read(&agy_1_5_14()), &kiln), stdio);
    assert_eq!(mcp_servers(&agent(true, true), &KilnMcp { stdio: stdio.clone(), ..KilnMcp::default() }), stdio, "a form kiln doesn't serve isn't sent");
}

#[test]
fn agy_t3code_a34_close_only_at_a_clean_teardown_where_advertised() {
    let agent = Agent::read(&agy_1_5_14());
    assert_eq!(close("s1"), json!({"sessionId": "s1"}));
    assert!(closes(&agent, false, false));
    assert!(!closes(&agent, true, false) && !closes(&agent, false, true) && !closes(&Agent::default(), false, false));
}

#[test]
fn agy_t3code_a61_the_requests_that_wait_and_those_that_dont() {
    assert_eq!(["initialize", "session/new", "session/load"].map(|m| timeout_secs(m, false)), [Some(90); 3]);
    assert_eq!((timeout_secs("session/resume", true), timeout_secs("session/resume", false)), (Some(90), None));
    assert_eq!(["authenticate", "session/set_config_option", "session/prompt"].map(|m| timeout_secs(m, true)), [None; 3]);
    assert_eq!(timeout_secs("session/close", false), Some(10));
    assert_eq!(timed_out("session/new"), "session/new timed out waiting for RPC response");
}

#[test]
fn agy_t3code_a37_a_new_message_steers_or_waits_and_never_cancels() {
    // apps/server/src/orchestration-v2/Adapters/AntigravityAdapterV2.test.ts:2104-2108: a new message cancels nothing.
    assert_eq!(during(true, true, false, false), During::Steer);
    assert_eq!(during(true, false, false, false), During::Wait);
    assert_eq!(during(false, true, false, false), During::Wait, "below 1.5.0 it waits");
    assert_eq!([during(true, true, true, false), during(false, false, true, true)], [During::StopFirst; 2]);
    assert!(busy("Agent is already processing a prompt") && !busy("agent is already processing"));
    assert_eq!(cancel("s1"), json!({"sessionId": "s1"}));
}

#[test]
fn agy_t3code_a37_a_slash_command_waits_for_the_turn_and_compaction_takes_no_steers() {
    // apps/server/src/orchestration-v2/CommandPolicy.test.ts:256-277.
    for (text, command) in [("/compact", true), ("/context", true), (" /context all\n", true), ("/plugin:review-pr 12", true), ("/home/me/x.ts fails", false), ("/ context", false), ("$skill /context", false), ("/", false), ("", false)] {
        assert_eq!(slash_command(text, 0), command, "{text}");
        assert_eq!(during(true, true, false, slash_command(text, 0)), if command { During::Wait } else { During::Steer }, "{text}");
    }
    assert!(!slash_command("/context", 1), "with an attachment it's an ordinary message");
    // CommandPolicy.test.ts:279-301: a running `/compact` or `/logout` takes no steers.
    assert!(["/compact", " /LOGOUT "].into_iter().all(|t| maintenance(t, 0) && during(true, true, false, maintenance(t, 0)) == During::Wait));
    assert!(!maintenance("/compact now", 0) && !maintenance("/compact", 1) && !maintenance("/goal ship", 0));
}

#[test]
fn agy_t3code_a62_a63_a_turns_own_text_goes_trimmed() {
    // ADAPTER:9176, by JS's trim: agy then reads `/compact` and `/goal` as its commands.
    assert_eq!(["  /compact ", "\u{feff}/goal ship it\n", "\u{a0}x\u{85}"].map(turn_text), ["/compact", "/goal ship it", "x\u{85}"]);
}

#[test]
fn agy_t3code_a51_a_turns_tokens_are_its_prompts_together() {
    // ADAPTER:340-359.
    let first = json!({"totalTokens": 10, "inputTokens": 7, "outputTokens": 3, "cachedReadTokens": 2});
    let last = json!({"totalTokens": 5, "inputTokens": 4, "outputTokens": 1, "thoughtTokens": 1, "cachedWriteTokens": null});
    assert_eq!(add_usage(None, &first), Some(first.clone()));
    assert_eq!(add_usage(Some(first.clone()), &Value::Null), Some(first.clone()), "a steered prompt's answer gives none");
    assert_eq!(add_usage(Some(first), &last), Some(json!({"totalTokens": 15, "inputTokens": 11, "outputTokens": 4, "thoughtTokens": 1, "cachedReadTokens": 2})));
}

#[test]
fn agy_t3code_a62_compact_goes_only_where_agy_advertises_it() {
    assert!(compacts("  /compact ", 0) && !compacts("/compact", 1) && !compacts("/compact now", 0));
    assert_eq!(compact(None), Compact::Wait);
    assert_eq!(compact(Some(&["goal", "compact"])), Compact::Send);
    assert_eq!(compact(Some(&["goal"])), Compact::Refuse);
}

#[test]
fn agy_t3code_a63_goal_forms_as_upstream_reads_them() {
    // packages/contracts/src/orchestrationV2.ts:683-704.
    assert_eq!(goal("/goal", 0), Some(Goal::Show));
    assert_eq!(goal(" /goal  EDIT ", 0), Some(Goal::Show));
    assert_eq!([goal("/goal clear", 0), goal("/goal Pause", 0), goal("/goal resume", 0)], [Some(Goal::Clear), Some(Goal::Pause), Some(Goal::Resume)]);
    assert_eq!(goal("/goal  ship the release\nthen tag it ", 0), Some(Goal::Set("ship the release\nthen tag it".into())));
    assert_eq!([goal("/goalx", 0), goal("/goal ship", 1), goal("goal ship", 0)], [None, None, None]);
}

#[test]
fn agy_t3code_a51_updates_for_other_sessions_replays_and_loads_are_dropped() {
    let update = |session: &str, kind: &str| json!({"sessionId": session, "update": {"sessionUpdate": kind}});
    assert!(takes_update(&update("s1", "agent_message_chunk"), Some("s1"), None));
    assert!(!takes_update(&update("s2", "agent_message_chunk"), Some("s1"), None), "another session's");
    assert!(!takes_update(&update("s1", "user_message_chunk"), Some("s1"), None), "a user's own chunk outside loaded history");
    let mut replay = update("s1", "agent_message_chunk");
    if let Some(o) = replay.as_object_mut() {
        o.insert("_meta".into(), json!({"isReplay": true}));
    }
    assert!(!takes_update(&replay, Some("s1"), None));
    // A33: while `session/load` runs, the loaded session's updates are dropped; another's still count.
    assert!(!takes_update(&update("old", "tool_call"), Some("new"), Some("old")));
    assert!(takes_update(&update("new", "tool_call"), Some("new"), Some("old")));
    // While a session starts, only its settings and commands.
    assert!(takes_update(&update("s1", "available_commands_update"), None, None));
    assert!(!takes_update(&update("s1", "agent_message_chunk"), None, None));
}

#[test]
fn agy_t3code_text_is_bounded_in_utf16_units_without_splitting_a_character() {
    assert_eq!(bound("abc", 3), "abc");
    assert_eq!(bound("abcdef", 5), "ab...");
    // Nine units, cut to five then `...`: the fifth is the pair's first half.
    assert_eq!(bound(&format!("{}\u{1f9ea}xxx", "a".repeat(4)), 8), "aaaa...", "a pair the cut would split is left out");
    assert_eq!(js_len("\u{1f680}"), 2);
    assert_eq!(trim("\u{feff} x \u{a0}"), "x");
}
