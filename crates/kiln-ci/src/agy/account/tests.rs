use super::*;

// AntigravityAuth.test.ts:27-31.
const LOOPBACK: &str = "https://accounts.google.com/o/oauth2/v2/auth?response_type=code&redirect_uri=http%3A%2F%2F127.0.0.1%3A51234%2F&state=test-state";
const CALLBACK: &str = "http://127.0.0.1:51234/?state=test-state&code=test-code";
const LOGIN: &str = "https://accounts.google.com/o/oauth2/auth?response_type=code&redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback&state=login-state";

const NOW: i64 = 1_800_000_000_000;

fn begun(method: Method) -> Account {
    let mut account = Account::default();
    assert_eq!(account.begin("f1", method, NOW), Ok(Begun::New));
    account
}

fn shown(account: &Account) -> Shown {
    account.shown("f1").unwrap_or_else(|| Shown { id: String::new(), method: String::new(), phase: Phase::Cancelled, url: None, message: String::new(), revision: 0 })
}

fn refused(method: &'static str, code: i64, message: &str) -> Failure {
    Failure::Refused { method, code, message: message.into(), details: None }
}

/// DRV:424-427 and AntigravityAuth.test.ts:194-228: a Google account signs in through `--login`, whose process closes
/// before the helper's opens; every other method through the helper alone, which takes loopback links (AUTH:347-351).
#[test]
fn agy_t3code_a26_a27_a_sign_in_stops_the_account_then_runs_its_processes_in_turn() {
    assert_eq!(sign_in_steps(Method::OauthPersonal), [Step::StopAll, Step::CodeLogin, Step::Helper { takes_links: false }]);
    for method in [Method::OauthBusiness, Method::GeminiApiKey, Method::AgentPlatform] {
        assert_eq!(sign_in_steps(method), [Step::StopAll, Step::Helper { takes_links: true }], "{method:?}");
    }
}

/// DRV:463-474 and probe-1.5.14.md: agy 1.5.14 indents its link by two spaces, after a line and an empty one.
#[test]
fn agy_t3code_a26_the_login_processs_link_is_found_once_trimmed() {
    let lines = ["Open this link in a browser to log in with Google:\r\n", "\r\n", &format!("  {LOGIN}\r\n"), "https://accounts.google.com.evil.test/x\n", "see https://accounts.google.com/\n"];
    assert_eq!(lines.iter().filter_map(|l| login_link(l)).collect::<Vec<_>>(), [LOGIN]);
}

/// antigravityAuthSupport.test.ts:262-299, the same inputs.
#[test]
fn agy_t3code_a26_only_a_code_or_the_callback_page_of_this_sign_in_answers_it() {
    let login = "https://accounts.google.com/o/oauth2/auth?access_type=offline&code_challenge_method=S256&redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback&response_type=code&state=login-state";
    let pending = link::parse(login, Kind::Code).unwrap_or(Link { url: String::new(), redirect: String::new(), state: String::new() });
    let page = "https://antigravity.google/oauth-callback?state=login-state&code=4%2F0Ab-c";
    assert_eq!(login_response(&pending, " 4/0Ab-code_1.x~ ").as_deref(), Some("4/0Ab-code_1.x~"));
    assert_eq!(login_response(&pending, page).as_deref(), Some(page), "the page's URL goes whole");
    for invalid in [
        String::new(),
        "4/0Ab code".to_owned(),
        "4/0Ab\nsecond line".to_owned(),
        page.replace("login-state", "other-state"),
        page.replace("antigravity.google", "evil.example"),
        page.replace("&code=4%2F0Ab-c", ""),
        format!("{page}&code=again"),
        // Past upstream's table: credentials, another scheme or path, an empty code, and a code too long to be one.
        page.replace("https://", "https://me@"),
        page.replace("https:", "http:"),
        page.replace("oauth-callback", "oauth-callback/"),
        page.replace("4%2F0Ab-c", ""),
        format!("{page}&state=login-state"),
        "a".repeat(2049),
        format!("{page}&x={}", "a".repeat(link::MAX_URL)),
    ] {
        assert_eq!(login_response(&pending, &invalid), None, "{invalid:.80}");
    }
    assert_eq!(login_response(&pending, &"a".repeat(2048)).map(|r| r.len()), Some(2048));
}

fn owned() -> Link {
    // antigravityCallback.test.ts:9.
    Link { url: String::new(), redirect: "http://127.0.0.1:51234/".into(), state: "owned-state".into() }
}

/// antigravityCallback.test.ts:11-19: Google's answer and its denial are both forwarded, as one GET on a connection of
/// its own, byte for byte as Node's `http.request` writes it with `agent: false` (measured on Node 24.21.0).
#[test]
fn agy_t3code_a27_the_exact_redirect_and_an_explicit_denial_are_forwarded() {
    for response in ["code=example-code", "error=access_denied"] {
        let query = format!("?state=owned-state&{response}&iss=https%3A%2F%2Faccounts.google.com");
        let got = callback(&owned(), &format!("http://127.0.0.1:51234/{query}"));
        assert_eq!(got.as_ref().map(Callback::request), Ok(format!("GET /{query} HTTP/1.1\r\nHost: 127.0.0.1:51234\r\nConnection: close\r\n\r\n")));
        assert_eq!(got.map(|c| c.port), Ok(51234));
    }
    // As a person may paste it, space around it and no path, with characters a parsed URL has encoded.
    for pasted in [" http://127.0.0.1:51234?state=owned-state&code=4/0Ab\"c'd é<x>\n", "http://127.0.0.1:51234/?state=owned-state&code=4/0Ab\"c'd é<x>"] {
        let got = callback(&owned(), pasted).map(|c| c.request());
        assert_eq!(got.as_deref(), Ok("GET /?state=owned-state&code=4/0Ab%22c%27d%20%C3%A9%3Cx%3E HTTP/1.1\r\nHost: 127.0.0.1:51234\r\nConnection: close\r\n\r\n"), "{pasted:?}");
    }
}

/// antigravityCallback.ts:83-96: agy took a redirect once it has answered a 2xx whose body has come whole.
#[test]
fn agy_t3code_a27_a_redirect_is_taken_at_the_end_of_a_2xx() {
    for (answer, closed, expected) in [
        ("HTTP/1.1 200 OK\r\nContent-Length: 4\r\n", false, None),
        ("HTTP/1.1 200 OK\r\ncontent-length: 4\r\n\r\nok", false, None),
        ("HTTP/1.1 200 OK\r\ncontent-length: 4\r\n\r\nokay", false, Some(true)),
        ("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nokay\r\n", false, None),
        ("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nokay\r\n0\r\n\r\n", false, Some(true)),
        ("HTTP/1.0 200 OK\r\nServer: SimpleHTTP/0.6\r\n\r\nThe sign-in", false, None),
        ("HTTP/1.0 200 OK\r\nServer: SimpleHTTP/0.6\r\n\r\nThe sign-in", true, Some(true)),
        ("HTTP/1.1 204 No Content\r\n\r\n", false, Some(true)),
        ("HTTP/1.1 302 Found\r\nContent-Length: 0\r\n\r\n", false, Some(false)),
        ("HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n", false, Some(false)),
        ("HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nok", true, Some(false)),
        ("garbage\r\n\r\n", false, Some(false)),
        ("", true, Some(false)),
    ] {
        assert_eq!(taken(answer.as_bytes(), closed), expected, "{answer:?} closed: {closed}");
    }
}

/// antigravityCallback.test.ts:21-48, the same inputs.
#[test]
fn agy_t3code_a27_other_targets_credentials_fragments_and_doubled_fields_are_refused() {
    for pasted in [
        "https://127.0.0.1:51234/?state=owned-state&code=x",
        "http://localhost:51234/?state=owned-state&code=x",
        "http://127.0.0.2:51234/?state=owned-state&code=x",
        "http://127.0.0.1:51235/?state=owned-state&code=x",
        "http://127.0.0.1:51234/other?state=owned-state&code=x",
        "http://user:password@127.0.0.1:51234/?state=owned-state&code=x",
        "http://127.0.0.1:51234/?state=owned-state&code=x#fragment",
        "http://127.0.0.1:51234/?state=wrong-state&code=x",
        "http://127.0.0.1:51234/?state=owned-state&state=owned-state&code=x",
        "http://127.0.0.1:51234/?state=owned-state&code=x&code=y",
        "http://127.0.0.1:51234/?state=owned-state&code=x&error=access_denied",
        "http://127.0.0.1:51234/?state=owned-state&error=access_denied&error=other",
        "http://127.0.0.1:51234/?state=owned-state&code=",
        "http://127.0.0.1:51234/?state=owned-state&iss=https%3A%2F%2Faccounts.google.com",
        "http://127.0.0.1:51234/?state=owned-state&code=x&iss=https%3A%2F%2Fexample.com",
        "http://127.0.0.1:51234/?state=owned-state&code=x&iss=https%3A%2F%2Faccounts.google.com&iss=https%3A%2F%2Faccounts.google.com",
        "4/0Ab-code",
        "",
    ] {
        assert!(callback(&owned(), pasted).is_err(), "{pasted}");
    }
    let long = format!("http://127.0.0.1:51234/?state=owned-state&code={}", "x".repeat(16_384));
    assert_eq!(callback(&owned(), &long), Err(BadCallback::TooLong));
    assert!(callback(&owned(), &long.replace(&"x".repeat(1_000), "")).is_ok(), "one that fits is forwarded");
}

/// AntigravityAuth.test.ts:194-228: the code sign-in waits with its link, turns away what isn't an answer, and takes one.
#[test]
fn agy_t3code_a26_a_code_sign_in_waits_for_one_answer() {
    let mut account = begun(Method::OauthPersonal);
    assert_eq!((shown(&account).phase, shown(&account).message.as_str()), (Phase::Starting, "Starting Google sign-in."));
    assert_eq!(account.answer("f1", "4/0Ab-code", NOW), Err("Wait for the Google sign-in link before you send a code."));
    assert_eq!(account.link("f1", LOGIN, Kind::Code), Ok(()));
    assert_eq!((shown(&account).phase, shown(&account).url.as_deref()), (Phase::Waiting, Some(LOGIN)));
    for invalid in [CALLBACK, "two words", ""] {
        assert_eq!(account.answer("f1", invalid, NOW), Err("Paste the code from the Antigravity page, or that page's full URL."), "{invalid}");
    }
    assert_eq!(shown(&account).phase, Phase::Waiting);
    assert_eq!(account.answer("f1", "4/0Ab-code", NOW), Ok(Reply::Code("4/0Ab-code".into())));
    assert_eq!((shown(&account).phase, shown(&account).url), (Phase::Verifying, None));
    assert_eq!(account.answer("f1", "4/0Ab-code", NOW), Err("The sign-in response was already sent. Wait for Google to finish."));
    account.helper_started("f1", NOW);
    account.initialized("f1", NOW);
    account.opened("f1");
    assert_eq!(shown(&account).message, "Checking Antigravity access and models.");
    account.finish("f1", Ok(()));
    assert_eq!((shown(&account).phase, shown(&account).message.as_str()), (Phase::Succeeded, "Signed in with Google."));
    assert_eq!(account.admits(), Ok(()));
}

/// AntigravityAuth.test.ts:176-192, 230-241, and :178: the link again changes nothing, even once it's answered; another
/// is an error, and so is one that isn't Google's.
#[test]
fn agy_t3code_a26_the_same_link_again_is_nothing_and_another_is_an_error() {
    let mut account = begun(Method::OauthBusiness);
    assert_eq!(account.link("f1", LOOPBACK, Kind::Loopback), Ok(()));
    assert!(matches!(account.answer("f1", CALLBACK, NOW), Ok(Reply::Forward(_))));
    let answered = shown(&account);
    assert_eq!(account.link("f1", LOOPBACK, Kind::Loopback), Ok(()));
    assert_eq!(shown(&account), answered);

    let mut account = begun(Method::OauthBusiness);
    assert_eq!(account.link("f1", LOOPBACK, Kind::Loopback), Ok(()));
    let second = account.link("f1", &format!("{LOOPBACK}&scope=another-request"), Kind::Loopback);
    assert!(second.is_err());
    account.finish("f1", second.as_ref().copied());
    assert_eq!((shown(&account).phase, shown(&account).url), (Phase::Failed, None));

    let mut account = begun(Method::OauthBusiness);
    assert!(account.link("f1", LOGIN, Kind::Loopback).is_err(), "a code link isn't a loopback one");
    assert!(account.link("f1", "https://example.com", Kind::Loopback).is_err());
    assert_eq!(account.link("another", LOOPBACK, Kind::Loopback), Ok(()), "a sign-in that's over takes none");
    assert_eq!(shown(&account).url, None);
}

/// AntigravityAuth.test.ts:243-276, 305-322, 457-477: a redirect is checked before anything is sent, and one delivered
/// isn't a sign-in until agy says so.
#[test]
fn agy_t3code_a27_a_delivered_redirect_is_no_sign_in_until_agy_opens_a_session() {
    let mut account = begun(Method::OauthBusiness);
    assert_eq!(account.link("f1", LOOPBACK, Kind::Loopback), Ok(()));
    for invalid in [CALLBACK.replace("51234", "51235"), CALLBACK.replace("test-state", "wrong-state"), CALLBACK.replace("/?", "/other?"), format!("{CALLBACK}&state=test-state")] {
        assert!(account.answer("f1", &invalid, NOW).is_err(), "{invalid}");
    }
    assert_eq!((shown(&account).phase, shown(&account).url.as_deref()), (Phase::Waiting, Some(LOOPBACK)));
    assert!(account.answer("f1", CALLBACK, NOW).is_ok());
    assert_eq!((shown(&account).phase, shown(&account).message.as_str()), (Phase::Verifying, "Waiting for Google to finish sign-in."));
    account.finish("f1", Err(&refused("authenticate", -32603, &format!("access_denied {CALLBACK}"))));
    assert_eq!((shown(&account).phase, shown(&account).message.as_str()), (Phase::Failed, "Google sign-in was not approved. Start sign-in again."));
}

/// AntigravityAuth.test.ts:445-455: a browser on the machine itself, or credentials agy has, finish with no answer.
#[test]
fn agy_t3code_a27_a_sign_in_can_finish_without_an_answer() {
    for (method, words) in [(Method::OauthBusiness, "Signed in with Google."), (Method::GeminiApiKey, "Connected to Antigravity."), (Method::AgentPlatform, "Connected to Antigravity.")] {
        let mut account = begun(method);
        account.helper_started("f1", NOW);
        account.initialized("f1", NOW);
        account.opened("f1");
        account.finish("f1", Ok(()));
        assert_eq!((shown(&account).phase, shown(&account).message.as_str()), (Phase::Succeeded, words), "{method:?}");
    }
}

/// AntigravityAuth.test.ts:278-342 and AUTH:140-174: what a person is told, with no word of agy's own.
#[test]
fn agy_t3code_a26_a_failure_says_why_without_agys_words() {
    let failed = |method: Method, failure: Failure| {
        let mut account = begun(method);
        account.finish("f1", Err(&failure));
        let words = shown(&account).message;
        assert!(!words.contains("test-code") && !words.contains("runtime crashed"), "{words}");
        words
    };
    let google = |f: Failure| failed(Method::OauthPersonal, f);
    assert_eq!(google(refused("session/new", -32603, &format!("Internal error {CALLBACK}"))), "Antigravity authenticated, but could not initialize a session or load models.");
    assert_eq!(google(refused("authenticate", -32603, "SUBSCRIPTION_REQUIRED: no plan")), "Google requires an eligible Antigravity subscription for this account.");
    for denied in ["access_denied", "Google DENIED ACCESS", "login cancelled"] {
        assert_eq!(google(refused("authenticate", -32603, denied)), "Google sign-in was not approved. Start sign-in again.", "{denied}");
    }
    assert_eq!(google(Failure::Exited { code: None, signal: Some("SIGILL".into()) }), "Antigravity exited unexpectedly after signal SIGILL. Start sign-in again.");
    assert_eq!(google(Failure::Exited { code: Some(2), signal: None }), "Antigravity exited unexpectedly with code 2. Start sign-in again.");
    assert_eq!(google(Failure::Exited { code: None, signal: None }), "Antigravity exited unexpectedly. Start sign-in again.");
    assert_eq!(google(refused("authenticate", -32602, CALLBACK)), "Google sign-in failed. Start sign-in again.");
    assert_eq!(google(Failure::Transport(format!("runtime crashed {CALLBACK}"))), "Google sign-in failed. Start sign-in again.");
    assert_eq!(google(Failure::Said(BAD_LOGIN_LINK.into())), "Antigravity returned an invalid Google sign-in link.");
    let key = |f: Failure| failed(Method::GeminiApiKey, f);
    assert_eq!(key(refused("authenticate", -32602, CALLBACK)), "Antigravity rejected the configured credentials. Check them and sign in again.");
    assert_eq!(key(refused("authenticate", -32603, CALLBACK)), "Antigravity could not authenticate with the configured credentials.");
    assert_eq!(key(Failure::SignIn), "Antigravity could not authenticate with the configured credentials.");
}

/// AntigravityAuth.test.ts:344-443: a stalled sign-in says what it waits on, blaming the network only once agy has
/// answered `initialize`, and an expired one says how far it got.
#[test]
fn agy_t3code_a26_a_stalled_sign_in_says_what_it_waits_on() {
    let seconds = |s: i64| NOW + s * 1_000;
    let mut account = begun(Method::OauthBusiness);
    account.helper_started("f1", NOW);
    assert_eq!(account.hint_due("f1"), Some(seconds(90)));
    account.tick("f1", seconds(60));
    assert_eq!(shown(&account).message, "Starting Google sign-in.", "a one-file runtime can take a minute to unpack");
    account.initialized("f1", seconds(60));
    account.tick("f1", seconds(89));
    assert_eq!(shown(&account).message, "Starting Google sign-in.");
    account.tick("f1", seconds(90));
    assert!(shown(&account).message.contains("Broken IPv6") && shown(&account).phase == Phase::Starting);
    assert_eq!(account.hint_due("f1"), None, "said once");
    account.finish("f1", Err(&Failure::Late));
    assert!(shown(&account).message.contains("could not reach Google"));

    let mut account = begun(Method::OauthBusiness);
    account.helper_started("f1", NOW);
    account.tick("f1", seconds(90));
    let stalled = shown(&account).message;
    assert!(stalled.contains("has not started") && !stalled.contains("Google") && !stalled.contains("IPv6"), "{stalled}");
    account.finish("f1", Err(&Failure::Late));
    let failed = shown(&account).message;
    assert!(failed.contains("did not respond") && !failed.contains("Google") && !failed.contains("network"), "{failed}");

    // Once the link was shown it expired, and a hint due then isn't said over it.
    let mut account = begun(Method::OauthBusiness);
    account.helper_started("f1", NOW);
    account.initialized("f1", NOW);
    assert_eq!(account.link("f1", LOOPBACK, Kind::Loopback), Ok(()));
    let waiting = shown(&account);
    assert_eq!(account.hint_due("f1"), None);
    account.tick("f1", seconds(60));
    assert_eq!(shown(&account), waiting);
    assert_eq!(account.answer("f1", CALLBACK, seconds(300)), Err("Google sign-in expired. Start sign-in again."));
    account.finish("f1", Err(&Failure::Late));
    assert_eq!(shown(&account).message, "Google sign-in expired. Start sign-in again.");
}

/// AntigravityAuth.test.ts:479-525, 509-525: a redirect that doesn't reach agy ends the sign-in, and so does a person;
/// nothing else starts until its processes have stopped.
#[test]
fn agy_t3code_a27_an_undelivered_redirect_or_a_cancel_ends_the_sign_in() {
    let mut account = begun(Method::OauthBusiness);
    assert_eq!(account.link("f1", LOOPBACK, Kind::Loopback), Ok(()));
    assert!(account.answer("f1", CALLBACK, NOW).is_ok());
    assert!(account.undelivered("f1"));
    assert_eq!((shown(&account).phase, shown(&account).message.as_str()), (Phase::Failed, "Could not deliver the sign-in response. Start sign-in again."));
    account.finish("f1", Ok(()));
    assert_eq!(shown(&account).phase, Phase::Failed, "it's over already");
    account.stopped();

    let mut account = begun(Method::OauthPersonal);
    assert!(account.cancel("another").is_err(), "only the sign-in under way");
    assert_eq!(account.cancel("f1"), Ok(()));
    assert_eq!((shown(&account).phase, shown(&account).url), (Phase::Cancelled, None));
    assert!(account.admits().is_err() && account.begin("f2", Method::OauthPersonal, NOW).is_err());
    assert_eq!(account.sign_out(), Err("Antigravity setup is already stopping."));
    account.stopped();
    assert_eq!(account.begin("f2", Method::OauthPersonal, NOW), Ok(Begun::New));
}

/// AntigravityAuth.test.ts:527-541: one sign-in at a time. A person who asks for the one under way joins it, as the same
/// client does upstream; a key or another method can't.
#[test]
fn agy_t3code_a26_one_sign_in_runs_at_a_time() {
    let mut account = begun(Method::OauthPersonal);
    assert_eq!(account.begin("f2", Method::OauthPersonal, NOW), Ok(Begun::Joined("f1".into())));
    assert_eq!(account.begin("f2", Method::OauthBusiness, NOW), Err("Antigravity setup is already in progress."));
    let mut account = begun(Method::GeminiApiKey);
    assert!(account.begin("f2", Method::GeminiApiKey, NOW).is_err(), "another key is another sign-in");
}

/// AntigravityAuth.test.ts:543-577, 632-657: a sign-out closes admission first, over a sign-in too, and opens it at its
/// end.
#[test]
fn agy_t3code_a30_nothing_starts_while_the_account_signs_out() {
    let mut account = begun(Method::OauthPersonal);
    assert_eq!(account.admits(), Err("Antigravity sign-in or sign-out is in progress. Try again after it finishes."));
    assert_eq!(account.sign_out(), Ok(Some("f1".into())));
    assert_eq!((shown(&account).phase, shown(&account).message.as_str()), (Phase::Cancelled, "Google sign-in was cancelled by sign-out."));
    account.finish("f1", Ok(()));
    account.stopped();
    assert!(account.admits().is_err(), "the sign-in's end doesn't end the sign-out");
    assert_eq!(account.begin("f2", Method::OauthPersonal, NOW), Err("Antigravity setup is already in progress."));
    assert_eq!(account.sign_out(), Err("Antigravity setup is already stopping."));
    account.signed_out();
    assert_eq!(account.admits(), Ok(()));
    assert_eq!(account.sign_out(), Ok(None));
    assert_eq!(sign_out_words(&Failure::Late), "Antigravity sign-out timed out.");
    assert_eq!(sign_out_words(&refused("logout", -32603, CALLBACK)), "Antigravity sign-out failed. Try again.");
}

/// Whoever follows a sign-in sees each change once.
#[test]
fn agy_t3code_a26_each_change_is_news_to_a_follower() {
    let mut account = begun(Method::OauthPersonal);
    let mut seen = vec![shown(&account).revision];
    let mut next = |account: &Account| seen.push(shown(account).revision);
    assert!(account.link("f1", LOGIN, Kind::Code).is_ok());
    next(&account);
    assert!(account.answer("f1", "4/0Ab", NOW).is_ok());
    next(&account);
    account.opened("f1");
    next(&account);
    account.finish("f1", Ok(()));
    next(&account);
    assert!(seen.is_sorted_by(|a, b| a < b), "{seen:?}");
    let shown = shown(&account);
    assert_eq!(serde_json::from_str::<Shown>(&serde_json::to_string(&shown).unwrap_or_default()).ok(), Some(shown), "as it goes to the server");
}

/// AUTH:690.
#[test]
fn agy_t3code_a30_only_a_whole_logout_message_signs_out() {
    assert!(is_logout("/logout", 0) && is_logout(" \n/logout\t\u{feff}", 0));
    for other in ["/logout now", "/Logout", "logout", "please /logout", ""] {
        assert!(!is_logout(other, 0), "{other}");
    }
    assert!(!is_logout("/logout", 1));
}

/// CommandPolicy.ts:67-72 and ThreadMessageIntake.ts:99-123: no case of `/logout` is a waiting message's edit an agent
/// may make, though only the lowercase one signs out (AUTH:690).
#[test]
fn agy_t3code_a30_logout_in_any_case_is_a_sign_out_prompt() {
    for text in ["/logout", " /LOGOUT\n", "/LogOut\u{feff}"] {
        assert!(is_sign_out_prompt(text, 0), "{text}");
    }
    assert!(!is_logout("/LOGOUT", 0), "it goes to agy");
    for (text, attachments) in [("/logout", 1), ("/logout now", 0), ("logout", 0), ("please /logout", 0), ("", 0)] {
        assert!(!is_sign_out_prompt(text, attachments), "{text}");
    }
}

/// ProviderAuthService.test.ts:682-706 and ProviderTurnStartService.test.ts:3341-3405: a person's own `/logout` signs
/// out. One an agent, kiln, a goal or a skill sent is refused, and any other message goes to agy whoever sent it.
#[test]
fn agy_t3code_a30_only_a_persons_own_logout_signs_out() {
    let person = Sender { person: Some(true), ..Sender::default() };
    let others = [
        ("an agent or kiln, as the inbox took its sender down", Sender { person: Some(false), ..Sender::default() }),
        ("an agent, kiln or a goal, by its id", Sender { made: true, ..person }),
        ("one of those the inbox took nothing down of", Sender { made: true, ..Sender::default() }),
        ("a skill a person ran", Sender { skill: true, ..person }),
    ];
    for text in ["/logout", "  /logout\n"] {
        assert_eq!(chat(text, 0, person), Chat::SignsOut);
        assert_eq!(chat(text, 0, Sender::default()), Chat::SignsOut, "the inbox took nothing down, and its id is a person's");
        for (who, from) in others {
            assert_eq!(chat(text, 0, from), Chat::Refused(ONLY_A_PERSON), "{who}");
        }
    }
    for (text, attachments) in [("hello", 0), ("/logout now", 0), ("/LOGOUT", 0), ("/logout", 1)] {
        for from in others.map(|(_, from)| from).into_iter().chain([person]) {
            assert_eq!(chat(text, attachments, from), Chat::ToAgy, "{text} {from:?}");
        }
    }
}

/// PROV:405-457, 508-538 and AntigravityProvider.test.ts:324-356, 460-496: unknown until something starts, signed in by
/// a start, and signed out by an A25 error or a sign-out.
#[test]
fn agy_t3code_a29_starts_and_sign_outs_alone_say_whether_the_account_is_signed_in() {
    let mut account = Standing::default();
    assert_eq!((account.signed_in(), SignedIn::default().known()), (None, None));
    for out in [Said::NeedsSignIn, Said::SignedOut] {
        assert!(account.hears(Said::Started(account.since())).is_some());
        assert_eq!(account.signed_in().and_then(SignedIn::known), Some(true));
        assert!(account.hears(out).is_some());
        assert_eq!(account.signed_in().and_then(SignedIn::known), Some(false));
    }
    let words = |s: SignedIn, m: Method| s.words(m).unwrap_or_default();
    assert_eq!(words(SignedIn::Unknown, Method::OauthPersonal), "Antigravity is installed. Google account access is not checked yet.");
    assert_eq!(words(SignedIn::Unknown, Method::AgentPlatform), "Antigravity is installed. Connect with Agent Platform to load models.");
    assert_eq!(words(SignedIn::No, Method::OauthBusiness), "Sign in with Google to use Antigravity.");
    assert_eq!(words(SignedIn::No, Method::GeminiApiKey), "Connect with Gemini API key to use Antigravity and load models.");
    assert_eq!(SignedIn::Yes.words(Method::OauthPersonal), None);
    assert_eq!(serde_json::to_string(&SignedIn::Yes).ok().and_then(|t| serde_json::from_str(&t).ok()), Some(SignedIn::Yes));
}

/// PROV:411-421: a start overtaken by a sign-out is of an account signed out since. One that ends after another
/// process's A25 error counts, as upstream looks at the account as the start ends (PROV:411).
#[test]
fn agy_t3code_a29_a_start_that_ends_after_a_sign_out_doesnt_count() {
    let mut account = Standing::default();
    let before = account.since();
    assert!(account.hears(Said::SignedOut).is_some());
    assert_eq!(account.hears(Said::Started(before)), None);
    assert_eq!((account.signed_in(), account.lists_models()), (Some(SignedIn::No), false));
    assert!(account.hears(Said::Started(account.since())).is_some(), "one that began after it does");
    assert_eq!(account.signed_in(), Some(SignedIn::Yes));

    let before = account.since();
    assert!(account.hears(Said::NeedsSignIn).is_some());
    assert_eq!(account.signed_in(), Some(SignedIn::No));
    assert!(account.hears(Said::Started(before)).is_some());
    assert_eq!(account.signed_in(), Some(SignedIn::Yes));
}

/// PROV:508-538, 590-591 and AntigravityProvider.test.ts:460-496, 745-798: an account signed out, or one agy asks a
/// sign-in of, has none of its models and limits left, again each time, and what its sessions go on to list is none of
/// its own until a start. The limits half is also `Reads::interrupt`'s (A55).
#[test]
fn agy_t3code_a30_a_sign_out_and_a_lost_sign_in_take_the_models_and_the_limits() {
    let both = Gone { models: true, limits: true };
    let mut account = Standing::default();
    assert!(!account.lists_models(), "not before a start says whose they are");
    for out in [Said::SignedOut, Said::NeedsSignIn, Said::NeedsSignIn, Said::SignedOut] {
        assert_eq!(account.hears(Said::Started(account.since())), Some(Gone::default()));
        assert!(account.lists_models());
        let session = account.seen();
        for _ in 0..2 {
            assert_eq!(account.hears(out), Some(both), "{out:?}");
            assert!(!account.lists_models());
        }
        assert_eq!((account.gone(session), account.gone(account.seen())), (both, Gone::default()), "seen once");
        assert_eq!(account.signed_in().and_then(|s| s.words(Method::GeminiApiKey)).as_deref(), Some("Connect with Gemini API key to use Antigravity and load models."));
    }
}

/// PROV:573-589 and AntigravityProvider.test.ts:563-582, 855-888: a sign-in may be another account's, so the limits go,
/// and the models its session lists take the place of those before.
#[test]
fn agy_t3code_a30_a_new_sign_in_takes_the_limits_alone() {
    let mut account = Standing::default();
    assert!(account.hears(Said::Started(account.since())).is_some());
    let session = account.seen();
    let limits = Gone { models: false, limits: true };
    assert_eq!(account.hears(Said::SignedIn), Some(limits));
    assert_eq!((account.gone(session), account.signed_in()), (limits, Some(SignedIn::Yes)));
    assert_eq!(account.hears(Said::Started(account.since())), Some(Gone::default()));
    assert_eq!(account.gone(session), limits, "a session that was down through it finds so as it looks");
}

/// DRV:366-373, 690-692 and AntigravityDriver.test.ts:574-630: agy asking for a sign-in loses the account in a refresh,
/// and as a sign-in's helper starts, unless that takes agy's links. Every other failure keeps it, its models too.
#[test]
fn agy_t3code_a29_only_an_a25_error_loses_the_account() {
    let asked = [Failure::SignIn, refused("authenticate", -32000, "Authentication required"), refused("authenticate", -32603, "No browser is available here (SSH)")];
    let helper = Errand::SignIn { takes_links: false };
    for failure in &asked {
        assert_eq!(lost(Errand::Refresh, failure, false), Some(Said::NeedsSignIn), "{failure:?}");
        assert_eq!(lost(Errand::Refresh, failure, true), Some(Said::NeedsSignIn), "{failure:?}");
        assert_eq!(lost(helper, failure, false), Some(Said::NeedsSignIn), "{failure:?}");
        assert_eq!(lost(helper, failure, true), None, "its start ended well: {failure:?}");
        assert_eq!(lost(Errand::SignIn { takes_links: true }, failure, false), None, "{failure:?}");
    }
    let kept = [
        Failure::Said("Antigravity is not installed.".into()),
        refused("session/new", -32603, "Internal error"),
        Failure::Exited { code: Some(1), signal: None },
        Failure::Transport("not ACP".into()),
        Failure::Late,
    ];
    for failure in &kept {
        for errand in [helper, Errand::Refresh] {
            assert_eq!(lost(errand, failure, false), None, "{errand:?} {failure:?}");
        }
    }
}

/// ProviderRegistry.test.ts:2126-2140, 2170-2176 and providerStatusCache.test.ts:35-94: the account a restart finds is
/// the one it was, each time it's looked at, with no start of agy (A11).
#[test]
fn agy_t3code_a29_the_signed_in_state_outlives_a_restart() {
    for method in Method::ALL {
        for was in [SignedIn::Yes, SignedIn::No] {
            let kept = was.record(method);
            let mut restarted = Standing::default();
            for _ in 0..2 {
                assert_eq!(restarted.restore(SignedIn::recorded(Some(&kept), method, true)), was, "{method:?}");
            }
            assert_eq!(restarted.signed_in().unwrap_or_default().words(method), was.words(method), "{method:?}");
        }
    }
}

/// ProviderRegistry.test.ts:2142-2177 and providerStatusCache.ts:108-133: none is invented of another method's account,
/// where agy isn't installed, of one not checked, or from a file that can't be read.
#[test]
fn agy_t3code_a29_a_restart_invents_no_account() {
    let kept = SignedIn::Yes.record(Method::OauthPersonal);
    assert_eq!(SignedIn::recorded(Some(&kept), Method::GeminiApiKey, true), SignedIn::Unknown);
    assert_eq!(SignedIn::recorded(Some(&kept), Method::OauthPersonal, false), SignedIn::Unknown);
    let unchecked = SignedIn::Unknown.record(Method::OauthPersonal);
    let unread = ["", "not json", "{}", r#"{"signed_in":"yes"}"#, r#"{"signed_in":"maybe","method":"oauth-personal"}"#];
    for file in unread.into_iter().chain([unchecked.as_str()]).map(Some).chain([None]) {
        assert_eq!(SignedIn::recorded(file, Method::OauthPersonal, true), SignedIn::Unknown, "{file:?}");
    }
    let mut account = Standing::default();
    assert_eq!((account.restore(SignedIn::Unknown), account.signed_in()), (SignedIn::Unknown, None), "looked at again once agy is installed");
    assert_eq!(account.restore(SignedIn::Yes), SignedIn::Yes);
}

/// providerStatusCache.ts:77-95: a process that went on through a restart was heard as it started, so what was kept of
/// the account stands, an A25 error since that start too.
#[test]
fn agy_t3code_a29_a_process_taken_over_is_no_start() {
    for was in [SignedIn::Unknown, SignedIn::Yes, SignedIn::No] {
        let mut account = Standing::default();
        let over = Said::Started(Since::default());
        assert_eq!((account.hears(over), account.signed_in()), (None, None));
        assert_eq!((account.restore(was), account.hears(over)), (was, None));
        assert_eq!(account.signed_in().unwrap_or_default(), was);
        assert!(account.hears(Said::Started(account.since())).is_some(), "one that starts now is");
        assert_eq!(account.signed_in(), Some(SignedIn::Yes));
    }
}

/// AntigravityProvider.test.ts:655-679: what was read of the account before a sign-out doesn't bring it back.
#[test]
fn agy_t3code_a29_what_a_restart_kept_never_outranks_what_was_heard_since() {
    let mut account = Standing::default();
    assert!(account.hears(Said::SignedOut).is_some());
    assert_eq!((account.restore(SignedIn::Yes), account.signed_in()), (SignedIn::No, Some(SignedIn::No)));
    let mut account = Standing::default();
    assert!(account.hears(Said::Started(account.since())).is_some());
    assert_eq!(account.restore(SignedIn::No), SignedIn::Yes);
}

/// A28, A5, A7: a method keeps only what it takes, its file reads back, and nothing prints its key.
#[test]
fn agy_t3code_a28_the_kept_sign_in_is_what_its_method_takes() {
    let kept = Kept::new(Method::AgentPlatform, " AIza-synthetic ", "my-project", "us-central1");
    assert_eq!(kept.auth(), Auth { method: Method::AgentPlatform, key: "AIza-synthetic", project: "my-project", location: "us-central1" });
    assert_eq!(Kept::read(Some(&kept.text())), kept);
    assert!(!format!("{kept:?}").contains("synthetic"));
    assert_eq!(Kept::new(Method::OauthBusiness, "AIza", "p", "global").auth(), Auth { method: Method::OauthBusiness, key: "", project: "p", location: "global" });
    assert_eq!(Kept::new(Method::GeminiApiKey, "AIza", "p", "global").auth(), Auth { method: Method::GeminiApiKey, key: "AIza", project: "", location: "" });
    assert_eq!(Kept::new(Method::OauthPersonal, "AIza", "p", "global").auth(), Auth::PERSONAL);
    for other in [None, Some(""), Some("not json"), Some("{}"), Some(r#"{"method":"adc"}"#)] {
        assert_eq!(Kept::read(other), Kept::default(), "{other:?}");
    }
    assert_eq!((kept.project(), Kept::default().project()), (Some("my-project"), None));
}
