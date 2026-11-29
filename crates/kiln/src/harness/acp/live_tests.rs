use std::sync::Arc;
use std::time::Duration;

use crate::harness::core::Core;
use crate::harness::model::{Body, Command, Decision, Delivery, SendMode, Status};
use crate::harness::session::{self, Files, Session, Spec};

struct Running(Arc<Session>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.close();
    }
}

fn open(spec: Spec, dir: &std::path::Path) -> anyhow::Result<Running> {
    let (tx, _rx) = async_channel::unbounded();
    let files = Files { host: None, dir: dir.join("attachments"), take: Arc::new(|_| None), spawn: Arc::new(|_| Err("no host here".into())), release: Arc::new(|_| {}), carried: Arc::new(|_: String| Box::pin(async { Ok(Vec::new()) })), fence: Arc::new(|_: String, _: bool| Box::pin(async { Ok(()) })), settle: Arc::new(|_: String, _: String, _: bool| Box::pin(async { Ok(None) })), room: Arc::new(|| true), work: Arc::new(|_, _| {}) };
    Ok(Running(session::start(crate::util::new_id(), spec, tx, Arc::new(|| {}), files)?))
}

async fn until(s: &Session, label: &str, ready: impl Fn(&Core) -> bool + Send + Sync) -> anyhow::Result<()> {
    crate::rt::timeout(Duration::from_secs(60), async {
        loop {
            {
                let core = s.core.lock();
                if ready(&core) {
                    return Ok(());
                }
                // A harness ended for a switch hasn't exited: the next one starts.
                anyhow::ensure!(core.state.status != Status::Exited || core.state.switching.is_some(), "{} exited before {label}: {:?}", core.harness.as_deref().unwrap_or("the agent"), core.state.exit);
            }
            crate::rt::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("{} timed out before {label}", s.core.lock().harness.clone().unwrap_or_else(|| "the agent".into())))?
}

fn send(s: &Session, id: &str, text: &str) {
    assert!(s.command(Command::Send { id: id.into(), text: text.into(), mode: SendMode::Queue, attachments: Vec::new(), overrides: None, reply_to: None, task: None}));
}

#[test]
#[ignore = "requires an installed, signed-in Devin CLI"]
fn installed_devin_uses_the_existing_session_controls_and_resumes() -> anyhow::Result<()> {
    crate::rt::block_on(async {
        let dir = tempfile::tempdir()?;
        let config = dir.path().join("config/devin");
        std::fs::create_dir_all(&config)?;
        // Imports could launch the user's configured MCP servers.
        std::fs::write(config.join("config.json"), serde_json::json!({
            "auto_update": false, "notify": "never",
            "read_config_from": {"agents_standard": false, "cursor": false, "windsurf": false, "claude": false, "copilot": false, "opencode": false, "zed": false}
        }).to_string())?;
        let spec = Spec {
            kind: "devin".into(), cwd: Some(dir.path().to_string_lossy().into_owned()), mode: Some("ask".into()),
            env: vec![("XDG_CONFIG_HOME".into(), dir.path().join("config").to_string_lossy().into_owned())],
            reach: Some("off".into()), ..Spec::default()
        };
        let running = open(spec, dir.path())?;
        let s = &running.0;
        until(s, "opening the session", |c| c.state.status == Status::Idle && c.state.mode == "ask" && !c.meta.models.is_empty()).await?;
        let model = {
            let core = s.core.lock();
            core.meta.models.iter().find(|m| m.id != core.state.model && m.id != "adaptive").map(|m| m.id.clone()).ok_or_else(|| anyhow::anyhow!("no other Devin model"))?
        };
        assert!(s.command(Command::SetModel { model: model.clone(), kind: None }));
        until(s, "switching models", |c| c.state.model == model).await?;
        let effort = {
            let core = s.core.lock();
            core.meta.efforts.iter().find(|e| e.id != core.state.effort).map(|e| e.id.clone()).ok_or_else(|| anyhow::anyhow!("no other Devin effort"))?
        };
        assert!(s.command(Command::SetEffort { effort: effort.clone() }));
        until(s, "switching effort", |c| c.state.effort == effort).await?;
        assert!(s.command(Command::SetMode { mode: "plan".into() }));
        until(s, "switching modes", |c| c.state.mode == "plan").await?;
        assert!(s.command(Command::SetMode { mode: "ask".into() }));
        until(s, "returning to Ask", |c| c.state.mode == "ask").await?;

        send(s, "cancel", "Reply only KILN_CANCEL_PROBE. Do not use tools or access files.");
        until(s, "starting a cancellable turn", |c| c.state.delivery.get("cancel") == Some(&Delivery::Started)).await?;
        send(s, "queued", "/mcp");
        assert!(s.command(Command::Interrupt));
        until(s, "cancelling and draining the queue", |c| c.state.delivery.get("cancel") == Some(&Delivery::Cancelled) && c.state.delivery.get("queued") == Some(&Delivery::Completed) && c.state.status == Status::Idle).await?;

        send(s, "answer", "Reply with exactly KILN_DEVIN_SMOKE_OK. Do not use tools or access files.");
        until(s, "completing the answer", |c| c.state.delivery.get("answer") == Some(&Delivery::Completed) && c.state.status == Status::Idle).await?;
        assert!(s.core.lock().events().any(|e| matches!(&e.body, Body::Assistant { text, streaming: false } if text.trim() == "KILN_DEVIN_SMOKE_OK")));
        let resumed_spec = s.resume_spec();
        let own = resumed_spec.resume.clone().ok_or_else(|| anyhow::anyhow!("Devin did not supply a session ID"))?;
        s.close();
        until(s, "closing the first process", |c| c.state.status == Status::Exited).await?;

        let resumed = open(resumed_spec, dir.path())?;
        until(&resumed.0, "resuming the conversation", |c| c.state.status == Status::Idle && c.state.harness_session.as_deref() == Some(own.as_str())).await?;
        {
            let core = resumed.0.core.lock();
            assert_eq!(core.state.model, model);
            assert_eq!(core.state.effort, effort);
            assert_eq!(core.events().filter(|e| matches!(&e.body, Body::Assistant { text, .. } if text.trim() == "KILN_DEVIN_SMOKE_OK")).count(), 1);
        }
        resumed.0.close();
        until(&resumed.0, "closing the resumed process", |c| c.state.status == Status::Exited).await?;
        Ok(())
    })
}

#[test]
#[ignore = "requires an installed, signed-in Devin CLI with mid-turn prompts"]
fn installed_devin_steers_running_and_queued_messages_into_one_turn() -> anyhow::Result<()> {
    crate::rt::block_on(async {
        let dir = tempfile::tempdir()?;
        let config = dir.path().join("config/devin");
        std::fs::create_dir_all(&config)?;
        std::fs::write(
            config.join("config.json"),
            serde_json::json!({
                "auto_update": false, "notify": "never",
                "read_config_from": {"agents_standard": false, "cursor": false, "windsurf": false, "claude": false, "copilot": false, "opencode": false, "zed": false}
            })
            .to_string(),
        )?;
        let spec = Spec {
            kind: "devin".into(),
            cwd: Some(dir.path().to_string_lossy().into_owned()),
            mode: Some("ask".into()),
            env: vec![("XDG_CONFIG_HOME".into(), dir.path().join("config").to_string_lossy().into_owned())],
            reach: Some("off".into()),
            ..Spec::default()
        };
        let running = open(spec, dir.path())?;
        let s = &running.0;
        until(s, "opening a session with native steering", |c| c.state.status == Status::Idle && c.meta.features.iter().any(|f| f == "steer") && c.meta.features.iter().any(|f| f == "queue_steer")).await?;
        send(s, "main", "This is a small live steering test. Write the numbers 1 through 80, each on its own line. Do not use tools or access files.");
        until(s, "streaming the original turn", |c| {
            c.state.delivery.get("main") == Some(&Delivery::Started) && c.events().any(|e| matches!(&e.body, Body::Assistant { streaming: true, .. } | Body::Thinking { streaming: true, .. }))
        })
        .await?;
        assert!(s.command(Command::Send {
            id: "steer".into(),
            text: "Steering update: stop listing numbers and reply KILN_NATIVE_STEERING_OK. Do not use tools or access files.".into(),
            mode: SendMode::Steer,
            attachments: Vec::new(),
            overrides: None,
            reply_to: None,
            task: None
        }));
        send(s, "queued-steer", "Another steering update for the same test: your final reply must end with KILN_NATIVE_STEERING_OK. Do not use tools or access files.");
        assert!(s.command(Command::QueueSteer { id: "queued-steer".into() }));
        until(s, "finishing the shared steered turn", |c| ["main", "steer", "queued-steer"].iter().all(|id| c.state.delivery.get(*id) == Some(&Delivery::Completed)) && c.state.status == Status::Idle).await?;
        {
            let core = s.core.lock();
            assert_eq!(core.state.usage.turns, 1);
            assert!(core.state.queue.is_empty());
            assert!(core.events().any(|e| matches!(&e.body, Body::Assistant { text, streaming: false } if text.trim().ends_with("KILN_NATIVE_STEERING_OK"))));
            for id in ["main", "steer", "queued-steer"] {
                assert_eq!(core.events().filter(|e| matches!(&e.body, Body::User { client_id: Some(client), .. } if client == id)).count(), 1);
            }
        }
        s.close();
        until(s, "closing the steered session", |c| c.state.status == Status::Exited).await?;
        Ok(())
    })
}

/// A conversation goes from Claude Code into Devin and back, carried over each way: Devin is given
/// it in words with the first message it gets, and Claude Code a transcript kiln writes from its
/// timeline (Devin's turn in it too); the permission mode at the same latitude.
#[test]
#[ignore = "requires installed, signed-in Claude Code and Devin CLIs"]
fn installed_claude_and_devin_carry_one_conversation_both_ways() -> anyhow::Result<()> {
    crate::rt::block_on(async {
        let dir = tempfile::tempdir()?;
        let config = dir.path().join("config/devin");
        std::fs::create_dir_all(&config)?;
        // Imports could launch the user's configured MCP servers.
        std::fs::write(config.join("config.json"), serde_json::json!({
            "auto_update": false, "notify": "never",
            "read_config_from": {"agents_standard": false, "cursor": false, "windsurf": false, "claude": false, "copilot": false, "opencode": false, "zed": false}
        }).to_string())?;
        let cwd = dir.path().join("work");
        std::fs::create_dir_all(&cwd)?;
        let cwd = cwd.to_string_lossy().into_owned();
        let spec = Spec {
            kind: "claude".into(), model: Some("haiku".into()), mode: Some("default".into()), cwd: Some(cwd.clone()),
            env: vec![("XDG_CONFIG_HOME".into(), dir.path().join("config").to_string_lossy().into_owned())],
            reach: Some("off".into()), ..Spec::default()
        };
        // Claude Code's records of it (its own, and the one kiln writes going back) go with the test.
        let projects = crate::harness::handoff::claude_project_dir(&crate::harness::transcript::config_dir(&spec.env), &cwd);
        let last = |c: &Core| c.events().rev().find_map(|e| match &e.body {
            Body::Assistant { text, streaming: false } => Some((e.by.clone().unwrap_or_default(), text.clone())),
            _ => None,
        });
        let switched = |c: &Core, to: &str| c.events().any(|e| e.id.starts_with("harness-switch:") && matches!(&e.body, Body::Notice { text, .. } if text.starts_with("Now ") && text.contains(to)));
        // Claude Code's process last started: it writes its last records as it ends.
        let claude = parking_lot::Mutex::new(None::<u32>);
        let result = async {
            let running = open(spec, dir.path())?;
            let s = &running.0;
            until(s, "Claude Code starting", |c| c.state.status == Status::Idle).await?;
            *claude.lock() = *s.pid.lock();
            send(s, "remember", "Remember this word for later: PERIWINKLE-42. Reply with only OK. Do not use tools or access files.");
            until(s, "Claude Code's reply", |c| c.state.delivery.get("remember") == Some(&Delivery::Completed) && c.state.status == Status::Idle).await?;
            // Into Devin, with its own default model.
            assert!(s.command(Command::SetModel { model: String::new(), kind: Some("devin".into()) }));
            until(s, "going on in Devin", |c| c.harness.as_deref() == Some("Devin") && c.state.status == Status::Idle && c.state.harness_session.is_some()).await?;
            {
                let c = s.core.lock();
                anyhow::ensure!(switched(&c, "Devin (its default model) — the conversation carried over, in words with the next message"), "no line between the two");
                assert_eq!(c.state.mode, "ask", "Claude Code's default asks, and so does Devin's Ask");
            }
            send(s, "recall", "What word did I ask you to remember? Reply with only that word. Do not use tools or access files.");
            until(s, "Devin's reply", |c| c.state.delivery.get("recall") == Some(&Delivery::Completed) && c.state.status == Status::Idle).await?;
            let (by, text) = last(&s.core.lock()).unwrap_or_default();
            anyhow::ensure!(by == "Devin" && text.contains("PERIWINKLE-42"), "Devin answered {text:?} (by {by:?})");
            // And back into Claude Code, from kiln's timeline.
            assert!(s.command(Command::SetModel { model: "haiku".into(), kind: Some("claude".into()) }));
            until(s, "going on in Claude Code again", |c| c.harness.as_deref() == Some("Claude Code") && c.state.status == Status::Idle && switched(c, "(Claude Code) — the conversation carried over")).await?;
            *claude.lock() = *s.pid.lock();
            send(s, "again", "Say that word once more. Reply with only that word. Do not use tools or access files.");
            until(s, "Claude Code's reply again", |c| c.state.delivery.get("again") == Some(&Delivery::Completed) && c.state.status == Status::Idle).await?;
            let (by, text) = last(&s.core.lock()).unwrap_or_default();
            anyhow::ensure!(by == "Claude Code" && text.contains("PERIWINKLE-42"), "Claude Code answered {text:?} (by {by:?})");
            s.close();
            until(s, "closing", |c| c.state.status == Status::Exited).await
        }
        .await;
        let ending = *claude.lock();
        if let Some(pid) = ending {
            let _ = crate::rt::timeout(Duration::from_secs(10), async {
                while crate::os::pid_alive(pid) {
                    crate::rt::sleep(Duration::from_millis(50)).await;
                }
            })
            .await;
        }
        if projects.file_name().is_some_and(|n| n.to_string_lossy().contains("work")) {
            let _ = std::fs::remove_dir_all(&projects);
        }
        result
    })
}

#[cfg(unix)]
#[test]
#[ignore = "requires an installed, signed-in Devin CLI"]
fn installed_devin_reloads_credentials_without_restarting_or_losing_queued_work() -> anyhow::Result<()> {
    crate::rt::block_on(async {
        anyhow::ensure!(std::env::var_os("WINDSURF_API_KEY").is_none(), "unset WINDSURF_API_KEY for the isolated credential-refresh test");
        let dir = tempfile::tempdir()?;
        let data = dir.path().join("data");
        let config = dir.path().join("config");
        let source = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()).map_or_else(|| crate::os::home_dir().join(".local/share"), std::path::PathBuf::from).join("devin/credentials.toml");
        anyhow::ensure!(source.is_file(), "sign in to the installed Devin CLI first");
        std::fs::create_dir_all(data.join("devin"))?;
        std::fs::create_dir_all(config.join("devin"))?;
        std::fs::write(config.join("devin/config.json"), serde_json::json!({
            "auto_update": false, "notify": "never",
            "read_config_from": {"agents_standard": false, "cursor": false, "windsurf": false, "claude": false, "copilot": false, "opencode": false, "zed": false}
        }).to_string())?;
        let spec = Spec {
            kind: "devin".into(), cwd: Some(dir.path().to_string_lossy().into_owned()), mode: Some("ask".into()),
            env: vec![
                ("XDG_DATA_HOME".into(), data.to_string_lossy().into_owned()),
                ("XDG_CONFIG_HOME".into(), config.to_string_lossy().into_owned()),
                ("XDG_CACHE_HOME".into(), dir.path().join("cache").to_string_lossy().into_owned()),
            ],
            reach: Some("off".into()), ..Spec::default()
        };
        let running = open(spec, dir.path())?;
        let s = &running.0;
        until(s, "opening without credentials", |c| c.state.status == Status::Idle && c.state.mode == "ask" && c.state.harness_session.is_some()).await?;
        assert!(s.core.lock().meta.models.is_empty());
        let pid = s.pid.lock().ok_or_else(|| anyhow::anyhow!("no Devin process"))?;

        std::os::unix::fs::symlink(source, data.join("devin/credentials.toml"))?;
        assert!(s.command(Command::Control { id: "account".into(), value: None }));
        send(s, "after-sign-in", "Reply with exactly KILN_AUTH_REFRESH_OK. Do not use tools or access files.");
        until(s, "refreshing credentials and delivering queued work", |c| c.state.status == Status::Idle && c.state.delivery.get("after-sign-in") == Some(&Delivery::Completed) && !c.meta.models.is_empty()).await?;
        assert_eq!(*s.pid.lock(), Some(pid));
        {
            let c = s.core.lock();
            assert_eq!(c.state.mode, "ask");
            assert!(c.events().any(|e| matches!(&e.body, Body::Assistant { text, streaming: false } if text.trim() == "KILN_AUTH_REFRESH_OK")));
            assert_eq!(c.events().filter(|e| matches!(&e.body, Body::User { client_id: Some(id), .. } if id == "after-sign-in")).count(), 1);
        }
        s.close();
        until(s, "closing after credential refresh", |c| c.state.status == Status::Exited).await?;
        Ok(())
    })
}

/// The Antigravity CLI's own ACP server (`agy acp`) through kiln's session, as kiln starts it: its models its session's
/// own (by their ids, a model and its thinking levels, not its CLI's listing's id for each level), a model, effort and
/// mode chosen over ACP, an edit asked about in its Default and denied (no file made), a turn stopped mid-reply (ACP's
/// cancel), each turn's tokens counted, a stopped one's too (what `Kind::says_tokens` holds a token limit to), a message
/// steered into a turn under way taken into it, and its conversation resumed by its id (`session/resume`, agy-t3code A33), said once.
#[test]
#[ignore = "requires an installed, signed-in Antigravity CLI (agy 1.5 or newer)"]
fn installed_antigravity_runs_over_its_acp_server_says_its_tokens_and_resumes() -> anyhow::Result<()> {
    crate::rt::block_on(async {
        // Its project outside its temporary folder: agy writes there without asking, whatever its mode (agy 1.5.14).
        let outside = crate::os::home_dir().join(".cache");
        std::fs::create_dir_all(&outside)?;
        let dir = tempfile::Builder::new().prefix("kiln-agy-live-").tempdir_in(&outside)?;
        let spec = Spec { kind: "antigravity".into(), cwd: Some(dir.path().to_string_lossy().into_owned()), mode: Some("default".into()), reach: Some("off".into()), ..Spec::default() };
        let running = open(spec, dir.path())?;
        let s = &running.0;
        until(s, "opening the session", |c| c.state.status == Status::Idle && c.state.mode == "default" && !c.meta.models.is_empty()).await?;
        {
            let core = s.core.lock();
            let ids: Vec<&str> = core.meta.models.iter().map(|m| m.id.as_str()).collect();
            assert!(ids.iter().any(|id| id.starts_with("gemini-")) && !ids.iter().any(|id| ["-low", "-high", "-xhigh"].iter().any(|l| id.starts_with("gemini-") && id.ends_with(l))), "{ids:?}");
        }
        // The cheapest a turn can be: a flash model at its lowest level.
        let flash = s.core.lock().meta.models.iter().find(|m| m.id.contains("flash")).map(|m| m.id.clone()).ok_or_else(|| anyhow::anyhow!("no flash model"))?;
        assert!(s.command(Command::SetModel { model: flash.clone(), kind: None }));
        until(s, "switching models", |c| c.state.model == flash).await?;
        assert!(s.command(Command::SetEffort { effort: "low".into() }));
        until(s, "switching effort", |c| c.state.effort == "low").await?;
        assert!(s.command(Command::SetMode { mode: "plan".into() }));
        until(s, "switching modes", |c| c.state.mode == "plan").await?;
        assert!(s.command(Command::SetMode { mode: "default".into() }));
        until(s, "returning to its Default", |c| c.state.mode == "default").await?;

        // Its Default asks before an edit: asked, denied, and nothing written.
        send(s, "edit", "Create a file named kiln_probe.txt in the current folder containing the word hi. Use your file editing tool.");
        if let Err(e) = until(s, "being asked to go ahead", |c| !c.state.approvals.is_empty()).await {
            let core = s.core.lock();
            let said: Vec<String> = core.events().map(|e| format!("{:?}", e.body).chars().take(300).collect()).collect();
            anyhow::bail!("{e:#}: mode {:?}, model {:?}, effort {:?}, status {:?}, edit {:?}, queued {}, said {said:#?}", core.state.mode, core.state.model, core.state.effort, core.state.status, core.state.delivery.get("edit"), core.state.queue.len());
        }
        let asked = s.core.lock().state.approvals.first().map(|a| a.id.clone()).ok_or_else(|| anyhow::anyhow!("no approval"))?;
        assert!(s.command(Command::Approve { id: asked, decision: Decision::Deny, message: Some("Not in this test.".into()), always: None, answers: None, choices: None }));
        until(s, "the denied turn's end", |c| c.state.delivery.get("edit") == Some(&Delivery::Completed) && c.state.status == Status::Idle).await?;
        assert!(!dir.path().join("kiln_probe.txt").exists(), "a denied edit made its file");

        // A turn stopped mid-reply (its reply under way, so its model was called) still says its tokens.
        let before = s.core.lock().state.usage.tokens();
        let replies = |c: &Core| c.events().filter(|e| matches!(e.body, Body::Assistant { .. })).count();
        let replied = replies(&s.core.lock());
        send(s, "stop", "Without using any tools, write the numbers from 1 to 3000, one per line.");
        until(s, "its long reply under way", |c| c.state.delivery.get("stop") == Some(&Delivery::Started) && replies(c) > replied).await?;
        assert!(s.command(Command::Interrupt));
        until(s, "stopping it", |c| c.state.delivery.get("stop") == Some(&Delivery::Cancelled) && c.state.status == Status::Idle).await?;
        let stopped = s.core.lock().state.usage.tokens();
        assert!(stopped > before, "a stopped turn said no tokens: {before}, then {stopped}");

        send(s, "answer", "Reply with exactly KILN_AGY_SMOKE_OK. Do not use tools or access files.");
        until(s, "completing the answer", |c| c.state.delivery.get("answer") == Some(&Delivery::Completed) && c.state.status == Status::Idle).await?;
        assert!(s.core.lock().events().any(|e| matches!(&e.body, Body::Assistant { text, streaming: false } if text.trim() == "KILN_AGY_SMOKE_OK")));
        assert!(s.core.lock().state.usage.tokens() > stopped, "an answered turn said no tokens");

        // A message steered into its turn goes to it at once: the turn goes on with it, its tokens counted once.
        let (before, turns) = { let c = s.core.lock(); (c.state.usage.tokens(), c.state.usage.turns) };
        let replied = replies(&s.core.lock());
        send(s, "long", "Without using any tools, write the numbers from 1 to 3000, one per line.");
        until(s, "a long reply under way", |c| c.state.delivery.get("long") == Some(&Delivery::Started) && replies(c) > replied).await?;
        assert!(s.command(Command::Send { id: "steer".into(), text: "Stop counting now. Reply with just the word KILN_AGY_STEERED and nothing else.".into(), mode: SendMode::Steer, attachments: Vec::new(), overrides: None, reply_to: None, task: None }));
        until(s, "the steered turn's end", |c| c.state.delivery.get("steer") == Some(&Delivery::Completed) && c.state.status == Status::Idle).await?;
        {
            let c = s.core.lock();
            assert!(c.events().any(|e| matches!(&e.body, Body::Assistant { text, .. } if text.contains("KILN_AGY_STEERED"))), "the steered words weren't taken");
            assert_eq!(c.state.delivery.get("long"), Some(&Delivery::Completed));
            assert!(c.state.usage.tokens() > before && c.state.usage.turns == turns + 1, "a steered turn: {} tokens over {before}, {} turns", c.state.usage.tokens(), c.state.usage.turns);
        }
        let resumed_spec = s.resume_spec();
        let own = resumed_spec.resume.clone().ok_or_else(|| anyhow::anyhow!("agy gave no session id"))?;
        s.close();
        until(s, "closing the first process", |c| c.state.status == Status::Exited).await?;

        let resumed = open(resumed_spec, dir.path())?;
        until(&resumed.0, "loading its conversation again", |c| c.state.status == Status::Idle && c.state.harness_session.as_deref() == Some(own.as_str())).await?;
        {
            let core = resumed.0.core.lock();
            assert_eq!(core.events().filter(|e| matches!(&e.body, Body::Assistant { text, .. } if text.trim() == "KILN_AGY_SMOKE_OK")).count(), 1, "its conversation said twice");
        }
        resumed.0.close();
        until(&resumed.0, "closing the resumed process", |c| c.state.status == Status::Exited).await?;
        Ok(())
    })
}
