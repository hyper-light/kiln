//! A terminal beside an agent, in its folder on its machine: the machine's shell, for what the
//! agent can't or won't run, or the harness's own terminal interface, for what only that interface
//! does (Claude Code's /permissions editor, /config, /doctor ...). Each is an ordinary kiln
//! terminal, kept off the Terminal page and found again by the agent it belongs to. When the
//! harness's own interface closes, the agent starts again (once it is idle) to load what changed;
//! its conversation continues.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::json;

use super::kinds::Kind;
use super::model::Command;
use crate::hub::Hub;
use crate::termsess::{Info, Input};

/// Marks a terminal beside an agent, in its command line: `kiln-agent:<agent>:<what>[:<command>]`.
pub const MARK: &str = "kiln-agent:";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum What {
    /// The machine's shell, in the agent's folder.
    Shell,
    /// The harness's own terminal interface, in the agent's folder.
    Screen,
}

impl What {
    fn as_str(self) -> &'static str {
        match self {
            Self::Shell => "shell",
            Self::Screen => "screen",
        }
    }
}

/// What to open.
#[derive(Debug, Deserialize)]
pub struct Open {
    pub what: What,
    /// The screen: the slash command to start on ("/permissions"). The shell: a command line to
    /// run in it (typed, as if by you).
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub cols: Option<u16>,
    #[serde(default)]
    pub rows: Option<u16>,
}

/// A terminal beside an agent.
#[derive(Debug, Clone, Serialize)]
pub struct Beside {
    pub terminal: Info,
    pub what: What,
    /// The screen's slash command, when it was opened on one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// That command is for you to type there (the harness can't start on one).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub to_type: bool,
}

/// The terminals beside `agent`, live ones first, newest first.
pub fn list(hub: &Hub, agent: &str) -> Vec<Beside> {
    let starts_on = hub.harness.list().into_iter().find(|i| i.id == agent).and_then(|i| Kind::get(&i.kind)).is_some_and(|k| k.screen_takes_command);
    let mut out: Vec<Beside> = hub.terminals.list().into_iter().filter_map(|t| beside(t, agent, starts_on)).collect();
    out.sort_by_key(|b| (b.terminal.exited, std::cmp::Reverse(b.terminal.created_at)));
    out
}

fn beside(t: Info, agent: &str, starts_on: bool) -> Option<Beside> {
    let mark = t.command.as_deref()?.rsplit_once(MARK)?.1.to_owned();
    let mut parts = mark.splitn(3, ':');
    if parts.next()? != agent {
        return None;
    }
    let what = match parts.next()? {
        "shell" => What::Shell,
        "screen" => What::Screen,
        _ => return None,
    };
    let command = parts.next().map(str::trim).filter(|c| !c.is_empty()).map(str::to_owned);
    let to_type = command.is_some() && !starts_on;
    Some(Beside { terminal: t, what, command, to_type })
}

/// Opens a terminal beside `agent` (or, for its shell, returns the one already open, running
/// `command` in it).
#[allow(clippy::disallowed_methods)] // (e) waits a picked while for the shell's prompt; its first output could tell
pub async fn open(hub: &Arc<Hub>, agent: &str, o: Open) -> anyhow::Result<Beside> {
    let info = hub.harness.list().into_iter().find(|i| i.id == agent).ok_or_else(|| anyhow::anyhow!("no such agent"))?;
    let kind = Kind::get(&info.kind).ok_or_else(|| anyhow::anyhow!("unknown harness {}", info.kind))?;
    let command = o.command.as_deref().map(str::trim).filter(|c| !c.is_empty()).map(str::to_owned);
    if o.what == What::Shell
        && let Some(b) = list(hub, agent).into_iter().find(|b| b.what == What::Shell && !b.terminal.exited)
    {
        if let (Some(c), Some(s)) = (&command, hub.terminals.get(&b.terminal.id)) {
            s.send(Input::Data(format!("{c}\r").into_bytes()));
        }
        return Ok(b);
    }
    let machine = info.target.strip_prefix("agent:").map(str::to_owned);
    let windows = match &machine {
        None => cfg!(windows),
        Some(m) => {
            let agents = hub.agents.load();
            let Some(a) = agents.get(m).filter(|a| a.connected) else {
                drop(agents);
                anyhow::bail!("{} is not connected", hub.shown(m));
            };
            if !a.terminal {
                anyhow::bail!("{} doesn't open terminals (its runner was started without them)", a.shown());
            }
            a.os == "windows"
        }
    };
    if hub.terminals.live() >= hub.cfg.terminal.max_sessions {
        anyhow::bail!("too many terminals are open on this server");
    }
    // The screen starts on its command when the harness takes one at start; else it's typed there.
    let screen_command = command.clone().filter(|_| o.what == What::Screen);
    let start = screen_command.clone().filter(|_| kind.screen_takes_command);
    let mark = format!("{MARK}{agent}:{}{}", o.what.as_str(), screen_command.as_deref().map(|c| format!(":{c}")).unwrap_or_default());
    // agy's own interface runs on its session's private profile, with the environment the session's agy gets and a run
    // folder of its own, which kiln makes on that machine (`agy_launch::screen_main`; agy-t3code, Decisions, `/screen`):
    // this kiln here, the one its machine's PATH finds there.
    let kiln = match &machine {
        None => crate::os::this_kiln().map_or_else(|_| "kiln".to_owned(), |p| p.to_string_lossy().into_owned()),
        Some(_) => "kiln".to_owned(),
    };
    let program: Vec<&str> = match o.what {
        What::Shell => Vec::new(),
        What::Screen if kind.id == "antigravity" => vec![kiln.as_str(), super::agy_launch::SCREEN_ARG],
        What::Screen => kind.screen.to_vec(),
    };
    if info.isolation.is_some() && o.what == What::Screen {
        anyhow::bail!(
            "{}'s interactive screen (/screen) is not available inside an isolated microVM yet: Hex's exec_member does not expose an interactive PTY and host-side CLIs (including kiln agy-screen) must not run outside the microVM. Open a shell (/terminal) or continue in the conversation.",
            kind.name
        );
    }
    let vm_id = info.runs.as_ref().and_then(|r| match r {
        super::session::Runs::Microvm { vm: Some(vm), .. } => Some(vm.as_str()),
        _ => None,
    });
    let line = if info.isolation.is_some()
        && let Some(vm) = vm_id
    {
        microvm_command_line(windows, vm, &info.kind, &info.cwd, &program, start.as_deref(), &mark)
    } else {
        command_line(windows, &info.cwd, &program, start.as_deref(), &mark)
    };
    let (cols, rows) = (o.cols.unwrap_or(120).clamp(20, 400), o.rows.unwrap_or(32).clamp(6, 200));
    let session = match &machine {
        None => crate::termsess::open_local(hub, Some(line), cols, rows)?,
        Some(m) => crate::termsess::open_agent(hub, m.clone(), Some(line), cols, rows),
    };
    let what = match o.what {
        What::Shell => "a shell".to_owned(),
        What::Screen => format!("{}'s own screen{}", kind.name, command.as_deref().map(|c| format!(" ({c})")).unwrap_or_default()),
    };
    hub.store.audit("admin".into(), "agent.terminal".into(), format!("{what} beside {} ({agent}) on {}", info.name, info.target)).await;
    match o.what {
        What::Shell => {
            if let Some(c) = command.clone() {
                // Typed once the shell has drawn its prompt (or after a moment), so it reads as typed.
                let s = Arc::clone(&session);
                crate::rt::spawn(async move {
                    for _ in 0..60 {
                        if !s.is_empty() {
                            break;
                        }
                        crate::rt::sleep(Duration::from_millis(50)).await;
                    }
                    crate::rt::sleep(Duration::from_millis(150)).await;
                    s.send(Input::Data(format!("{c}\r").into_bytes()));
                });
            }
        }
        // When it ends, `watch` starts the agent again to load what changed.
        What::Screen => {}
    }
    let to_type = screen_command.is_some() && !kind.screen_takes_command;
    Ok(Beside { terminal: session.info(), what: o.what, command: screen_command, to_type })
}

/// Watches every screen beside an agent (opened here, or taken back from its machine after a
/// restart): when one ends, its agent starts again, once idle, to load what was changed there. It looks as the
/// terminals change (`Hub::emit_terminals`), and while a screen gone from the list has its machine away, as the runners
/// change too (it's taken back when its machine returns, or it ended); by nothing else (goal 9, plan 01a1a87b2cec step
/// 5: it looked every two seconds, about 0.4 timer wakes a second in the lab, train 34's census).
pub async fn watch(hub: Arc<Hub>) -> anyhow::Result<()> {
    use futures::FutureExt as _;
    // Screens seen running: terminal id -> (agent, machine). Ended ones stay listed for a while
    // (see `crate::termsess`): each is acted on once, even one that came and went between looks.
    let mut running: HashMap<String, (String, Option<String>)> = HashMap::new();
    let mut done: HashSet<String> = HashSet::new();
    loop {
        // Listened for before the terminals are looked at: a change after the look ends the wait.
        let (changed, runners) = (hub.terminals.changed(), hub.runners.listen());
        let now: Vec<(Info, String)> = hub.terminals.list().into_iter().filter_map(|t| screen_of(&t).map(|agent| (t, agent))).collect();
        let mut ended: Vec<String> = Vec::new();
        for (t, agent) in &now {
            if !t.exited {
                running.entry(t.id.clone()).or_insert_with(|| (agent.clone(), t.target.strip_prefix("agent:").map(str::to_owned)));
            } else if done.insert(t.id.clone()) {
                running.remove(&t.id);
                ended.push(agent.clone());
            }
        }
        // Running ones gone from the list (swept) ended too; unless their machine is away: then they
        // run on there, and are taken back when it returns.
        let gone: Vec<String> = running.keys().filter(|id| !now.iter().any(|(t, _)| &t.id == *id)).cloned().collect();
        for id in gone {
            let away = running.get(&id).and_then(|(_, m)| m.as_ref()).is_some_and(|m| !hub.agents.load().get(m).is_some_and(|a| a.connected));
            if !away && let Some((agent, _)) = running.remove(&id) {
                ended.push(agent);
            }
        }
        done.retain(|id| now.iter().any(|(t, _)| &t.id == id));
        for agent in ended {
            let harness = hub.harness.list().into_iter().find(|i| i.id == agent).and_then(|i| Kind::get(&i.kind)).map_or("the harness", |k| k.name);
            let value = json!({"what": format!("What you changed in {harness}'s own screen")});
            let _ = hub.harness.command(&hub, &agent, Command::Control { id: "reload_config".into(), value: Some(value) }).await;
        }
        // Those still listed as running and gone from the list wait for their machines.
        let away = running.keys().any(|id| !now.iter().any(|(t, _)| &t.id == id));
        let runners = async {
            if away {
                runners.await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        futures::select_biased! {
            () = hub.shutdown.cancelled().fuse() => return Ok(()),
            () = changed.fuse() => {}
            () = runners.fuse() => {}
        }
    }
}

/// The agent a terminal is the harness's own screen beside, if it is one.
fn screen_of(t: &Info) -> Option<String> {
    let mark = t.command.as_deref()?.rsplit_once(MARK)?.1;
    let mut parts = mark.splitn(3, ':');
    let agent = parts.next()?;
    (parts.next()? == "screen").then(|| agent.to_owned())
}

/// The terminal's command body without any trailing `# {mark}` comment, so callers wrapping it in
/// compound statements never let a `#` comment swallow closing syntax (`; fi`, `}`).
fn command_body(windows: bool, cwd: &str, program: &[&str], start: Option<&str>) -> String {
    if windows {
        let q = |s: &str| format!("'{}'", s.replace('\'', "''"));
        let cd = if cwd.is_empty() { String::new() } else { format!("Set-Location -LiteralPath {}; ", q(cwd)) };
        let run = if program.is_empty() {
            // Another of the same PowerShell, which stays (this one ends with its command).
            "& (Get-Process -Id $PID).Path -NoLogo".to_owned()
        } else {
            let mut words: Vec<String> = program.iter().map(|w| q(w)).collect();
            // The program, never a script of its name: PowerShell would take npm's `codex.ps1`
            // over `codex.cmd`, and refuse it where it runs no scripts (Windows' default).
            if let Some(exe) = words.first_mut() {
                *exe = format!("(Get-Command -CommandType Application -TotalCount 1 {exe})");
            }
            words.extend(start.map(q));
            format!("& {}", words.join(" "))
        };
        return format!("{cd}{run}");
    }
    let q = |s: &str| format!("'{}'", s.replace('\'', r"'\''"));
    if program.is_empty() {
        let cd = if cwd.is_empty() { String::new() } else { format!("cd -- {} 2>/dev/null; ", q(cwd)) };
        return format!("{cd}exec \"$SHELL\" -l");
    }
    let cd = if cwd.is_empty() { String::new() } else { format!("cd -- {} && ", q(cwd)) };
    let mut words: Vec<String> = program.iter().map(|w| q(w)).collect();
    words.extend(start.map(q));
    format!("{cd}exec {}", words.join(" "))
}

/// The terminal's command line: into the folder, then the shell (or the program, started on
/// `start`), with the mark after it as a comment.
fn command_line(windows: bool, cwd: &str, program: &[&str], start: Option<&str>, mark: &str) -> String {
    format!("{} # {mark}", command_body(windows, cwd, program, start))
}

/// Command line for `/terminal` beside a live microVM session: opens the shell in the session's
/// folder with `KILN_MICROVM_ID`, `KILN_MICROVM_HARNESS`, and `KILN_MICROVM_WORKDIR` exported and
/// the mark appended once at the end (never invoking nonexistent `shards exec --member` or
/// embedding `# {mark}` before closing shell syntax).
fn microvm_command_line(windows: bool, vm: &str, harness: &str, cwd: &str, program: &[&str], start: Option<&str>, mark: &str) -> String {
    let guest_cwd = crate::sandbox::isolated::guest_path(cwd).unwrap_or_else(|_| cwd.to_owned());
    let body = command_body(windows, cwd, program, start);
    if windows {
        let q = |s: &str| format!("'{}'", s.replace('\'', "''"));
        return format!(
            "$env:KILN_MICROVM_ID={}; $env:KILN_MICROVM_HARNESS={}; $env:KILN_MICROVM_WORKDIR={}; {body} # {mark}",
            q(vm),
            q(harness),
            q(&guest_cwd),
        );
    }
    let q = |s: &str| format!("'{}'", s.replace('\'', r"'\''"));
    format!(
        "KILN_MICROVM_ID={} KILN_MICROVM_HARNESS={} KILN_MICROVM_WORKDIR={}; export KILN_MICROVM_ID KILN_MICROVM_HARNESS KILN_MICROVM_WORKDIR; {body} # {mark}",
        q(vm),
        q(harness),
        q(&guest_cwd),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Goal 9, plan 01a1a87b2cec step 5 (train 34's census: the screens' watch, about 0.4 timer wakes a second, every
    /// two seconds whatever changed): with no terminal changing it arms no clock, and a change said to the pages wakes it.
    /// Do: a scratch hub's watch started and settled; two and a half seconds; the terminals said to have changed. Expect:
    /// no poll in the quiet (it woke every two seconds); the change wakes it.
    #[test]
    fn g9_s5_the_screens_watch_arms_no_clock_and_wakes_as_the_terminals_change() -> anyhow::Result<()> {
        use std::sync::atomic::{AtomicU64, Ordering};
        // Each bound here only ends a hang: a loaded machine takes what time it takes.
        let until = std::time::Instant::now() + Duration::from_secs(300);
        crate::rt::block_on(async move {
            let hub = crate::hub::tests::scratch_hub().await?;
            let polls = Arc::new(AtomicU64::new(0));
            drop(crate::rt::spawn(crate::rt::counting_polls(Arc::clone(&polls), watch(Arc::clone(&hub)))));
            let seen = crate::rt::settled(&polls, until).await?;
            crate::rt::sleep(Duration::from_millis(2_500)).await;
            let woke = polls.load(Ordering::Relaxed).saturating_sub(seen);
            anyhow::ensure!(woke == 0, "{woke} polls in 2.5 s with no terminal changing");
            hub.emit_terminals();
            while polls.load(Ordering::Relaxed) == seen {
                anyhow::ensure!(std::time::Instant::now() < until, "a change to the terminals never woke the watch");
                crate::rt::sleep(Duration::from_millis(5)).await;
            }
            hub.shutdown.cancel();
            Ok(())
        })
    }

    #[test]
    fn command_lines_go_into_the_folder_and_carry_the_mark() {
        assert_eq!(command_line(false, "/home/a/it's", &[], None, "kiln-agent:x:shell"), r#"cd -- '/home/a/it'\''s' 2>/dev/null; exec "$SHELL" -l # kiln-agent:x:shell"#);
        assert_eq!(command_line(false, "/w", &["claude"], Some("/permissions"), "m"), "cd -- '/w' && exec 'claude' '/permissions' # m");
        assert_eq!(command_line(false, "", &["goose", "session"], None, "m"), "exec 'goose' 'session' # m");
        assert_eq!(command_line(true, r"C:\it's", &["codex"], None, "m"), r"Set-Location -LiteralPath 'C:\it''s'; & (Get-Command -CommandType Application -TotalCount 1 'codex') # m");
        assert_eq!(command_line(true, "", &["goose", "session"], None, "m"), "& (Get-Command -CommandType Application -TotalCount 1 'goose') 'session' # m");
        assert_eq!(command_line(true, r"C:\w", &[], None, "m"), r"Set-Location -LiteralPath 'C:\w'; & (Get-Process -Id $PID).Path -NoLogo # m");
    }

    #[test]
    fn a_terminal_is_found_by_its_mark() {
        let t = |command: &str| Info {
            id: "t".into(),
            target: "local".into(),
            command: Some(command.into()),
            title: String::new(),
            name: None,
            created_at: 0,
            attached: 0,
            cols: 80,
            rows: 24,
            idle_seconds: 0,
            exited: false,
            exit_code: None,
            error: None,
        };
        let b = beside(t("cd -- '/w' && exec 'codex' # kiln-agent:a1:screen:/experimental"), "a1", false);
        assert_eq!(b.as_ref().map(|b| (b.what, b.command.as_deref(), b.to_type)), Some((What::Screen, Some("/experimental"), true)));
        let b = beside(t("cd -- '/w' && exec 'claude' '/doctor' # kiln-agent:a1:screen:/doctor"), "a1", true);
        assert_eq!(b.as_ref().map(|b| (b.command.as_deref(), b.to_type)), Some((Some("/doctor"), false)));
        assert_eq!(beside(t("exec \"$SHELL\" -l # kiln-agent:a1:shell"), "a1", true).map(|b| b.what), Some(What::Shell));
        assert!(beside(t("exec \"$SHELL\" -l # kiln-agent:a1:shell"), "a2", true).is_none());
        assert!(beside(t("htop"), "a1", true).is_none());
        // What the watcher reloads after: screens only.
        assert_eq!(screen_of(&t("exec 'claude' '/doctor' # kiln-agent:a1:screen:/doctor")).as_deref(), Some("a1"));
        assert_eq!(screen_of(&t("exec \"$SHELL\" -l # kiln-agent:a1:shell")), None);
    }

    /// P1-2: microVM terminal command lines on Linux, macOS, and Windows have valid shell syntax,
    /// carry `# {mark}` exactly once at the very end (never before `; fi` or `}`), and never emit
    /// the nonexistent `shards exec --member` command.
    #[test]
    fn microvm_command_lines_have_valid_shell_syntax_on_all_oses() -> anyhow::Result<()> {
        let unix = microvm_command_line(false, "kiln-r1", "claude", "/home/ada/it's", &[], None, "kiln-agent:a1:shell");
        assert!(!unix.contains("shards exec"), "{unix}");
        assert_eq!(unix.matches(" # kiln-agent:a1:shell").count(), 1, "{unix}");
        assert!(unix.ends_with(" # kiln-agent:a1:shell"), "{unix}");
        let (before_mark, _) = unix.split_once(" # kiln-agent:a1:shell").ok_or_else(|| anyhow::anyhow!("missing mark"))?;
        assert!(!before_mark.contains('#'), "comment before end of POSIX command: {unix}");
        #[cfg(unix)]
        {
            let status = std::process::Command::new("sh").args(["-n", "-c", &unix]).status()?;
            anyhow::ensure!(status.success(), "POSIX sh -n rejected generated command: {unix}");
        }

        let win = microvm_command_line(true, "kiln-r1", "claude", r"C:\Users\ada\it's", &[], None, "kiln-agent:a1:shell");
        assert!(!win.contains("shards exec"), "{win}");
        assert!(win.contains("$env:KILN_MICROVM_WORKDIR='/mnt/c/Users/ada/it''s'"), "{win}");
        assert_eq!(win.matches(" # kiln-agent:a1:shell").count(), 1, "{win}");
        assert!(win.ends_with(" # kiln-agent:a1:shell"), "{win}");
        let (win_before, _) = win.split_once(" # kiln-agent:a1:shell").ok_or_else(|| anyhow::anyhow!("missing mark"))?;
        assert!(!win_before.contains('#'), "comment before end of PowerShell command: {win}");
        Ok(())
    }
}
